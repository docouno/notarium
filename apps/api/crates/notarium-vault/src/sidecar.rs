//! The local process contract for desktop hosts.

#[cfg(feature = "test-support")]
pub mod fixture;
mod perimeter;
mod process;

use std::{future::Future, io, net::Ipv4Addr, pin::pin, sync::Arc, time::Duration};

use axum::{
    Router,
    extract::Request,
    http::StatusCode,
    middleware::{Next, from_fn},
    response::IntoResponse,
};
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use notarium_core::{error::PortError, ports::Cancellation};
use serde::Serialize;
use tokio::{
    net::TcpListener,
    sync::{RwLock, Semaphore},
    task::JoinSet,
};

use crate::filesystem::ValidatedRoots;
use process::ProcessInput;

pub use perimeter::{
    COLLAB_PROTOCOL, LaunchToken, PreflightRule, SidecarPerimeter, SidecarService,
    TICKET_PROTOCOL_PREFIX, WS_COLLAB_PATH, WS_TICKET_PATH, WS_TICKET_TTL_SECS, WsTicketRequest,
    WsTicketVerifier,
};

pub const TOKEN_STDIN_FLAG: &str = "--token-stdin";
pub const ALLOWED_ORIGIN_FLAG: &str = "--allowed-origin";

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);
// Leave time for the final checkpoint within the desktop quit budget.
const HANDLER_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const SOCKET_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);
const MAX_CONNECTIONS: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum SidecarError {
    #[error("unsupported sidecar origin")]
    Origin,
    #[error("invalid sidecar launch frame")]
    LaunchFrame,
    #[error("unexpected data on the sidecar lifecycle pipe")]
    LifecyclePipe,
    #[error("the sidecar host stopped before readiness")]
    StoppedBeforeReady,
    #[error("the sidecar process input is already in use")]
    ProcessAlreadyStarted,
    #[error("sidecar process transport failed")]
    Io(#[from] io::Error),
    #[error("sidecar root validation or lock failed")]
    Filesystem(#[source] io::Error),
    #[error("sidecar storage failed")]
    Storage(#[from] PortError),
    #[error("sidecar HTTP handlers did not drain before shutdown")]
    DrainTimeout,
    #[error("sidecar task failed")]
    Task(#[from] tokio::task::JoinError),
    #[error("sidecar host initialization or shutdown failed")]
    Host(#[source] Box<dyn std::error::Error + Send + Sync>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SidecarOrigin {
    App,
    NativeDevelopment,
}

impl SidecarOrigin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app://local",
            Self::NativeDevelopment => "http://localhost:5173",
        }
    }
}

impl TryFrom<&str> for SidecarOrigin {
    type Error = SidecarError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "app://local" => Ok(Self::App),
            "http://localhost:5173" => Ok(Self::NativeDevelopment),
            _ => Err(SidecarError::Origin),
        }
    }
}

/// The validated filesystem capabilities and idempotent quit request for the host.
pub struct SidecarStart {
    pub roots: Arc<ValidatedRoots>,
    pub shutdown_requested: Cancellation,
}

pub struct SidecarApplication<L> {
    pub router: Router,
    pub preflight: Vec<PreflightRule>,
    pub tickets: Option<Arc<dyn WsTicketVerifier>>,
    pub lifecycle: L,
}

/// One host shutdown sequence. The runtime stops new HTTP admission alongside
/// `stop_event_intake`, then drains the accepted requests before checkpointing.
/// Handlers have two seconds to finish. A timeout fails shutdown, but the
/// host must still drain accepted mutations and close storage. Implementations
/// own upgraded connections and must stop their mutation intake too.
pub trait SidecarLifecycle {
    fn stop_event_intake(&mut self) -> impl Future<Output = Result<(), SidecarError>> + Send;
    fn checkpoint_rooms(&mut self) -> impl Future<Output = Result<(), SidecarError>> + Send;

    /// Finish storage shutdown, including the confirmed final WAL truncate.
    fn close(self) -> impl Future<Output = Result<(), SidecarError>> + Send;
}

/// Run once from the sidecar entry point after selecting the stdin-token mode.
/// Startup owns its own partial-initialization cleanup if it returns an error.
/// An EOF or signal during startup prevents readiness and requests cleanup.
/// The host requests programmatic shutdown through the quit token and awaits
/// this process entry until cleanup finishes.
pub async fn run_sidecar<L, F>(
    roots: ValidatedRoots,
    origin: SidecarOrigin,
    start: impl FnOnce(SidecarStart) -> F,
) -> Result<(), SidecarError>
where
    L: SidecarLifecycle,
    F: Future<Output = Result<SidecarApplication<L>, SidecarError>>,
{
    let roots = Arc::new(roots);
    let _lock = roots
        .acquire_sidecar_lock()
        .map_err(SidecarError::Filesystem)?;
    let mut process = ProcessInput::open()?;
    let token = process.take_token().await?;
    let listener = Arc::new(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?);
    let port = listener.local_addr()?.port();

    roots.verify_current().map_err(SidecarError::Filesystem)?;
    let application = start(SidecarStart {
        roots: roots.clone(),
        shutdown_requested: process.stop.clone(),
    })
    .await?;
    let SidecarApplication {
        router,
        preflight,
        tickets,
        mut lifecycle,
    } = application;
    let perimeter = SidecarPerimeter::new(port, origin, token, preflight, tickets);
    let router = router.layer(perimeter);
    let readiness = roots
        .verify_current()
        .map_err(SidecarError::Filesystem)
        .and_then(|()| process.check_readiness())
        .and_then(|()| publish_ready(port));

    let outcome = if readiness.is_ok() {
        let stopped = process.stop.clone();
        let server_listener = Arc::clone(&listener);
        let mut server = tokio::spawn(serve_sidecar(server_listener, router, stopped));
        let (exit, serve) = tokio::select! {
            exit = process.wait() => (Some(exit), None),
            serve = &mut server => (None, Some(serve)),
        };
        process.stop.cancel();
        let stopped_intake = lifecycle.stop_event_intake().await;
        let exit = match exit {
            Some(exit) => exit,
            None => process.wait().await,
        };
        let drained = match serve {
            Some(serve) => serve,
            None => server.await,
        }
        .map_err(SidecarError::from)
        .and_then(|result| result);
        exit.and(stopped_intake).and(drained)
    } else {
        drop(router);
        process.stop.cancel();
        let stopped_intake = lifecycle.stop_event_intake().await;
        readiness.and(stopped_intake)
    };

    let checkpoint = lifecycle.checkpoint_rooms().await;
    let closed = lifecycle.close().await;
    // Keep the loopback listener bound through checkpointing and WAL close so no
    // local peer can reclaim the announced port while shutdown is still running.
    drop(listener);
    outcome.and(checkpoint).and(closed)
}

async fn serve_sidecar(
    listener: Arc<TcpListener>,
    router: Router,
    stopped: Cancellation,
) -> Result<(), SidecarError> {
    // The connection set also contains peers still sending headers or not
    // reading responses. Only dispatched requests hold a handler guard.
    let active = Arc::new(RwLock::new(()));
    let handlers = active.clone();
    let admission = stopped.clone();
    let router = router.layer(from_fn(move |request: Request, next: Next| {
        let active = handlers.clone();
        let stopped = admission.clone();
        async move {
            let _guard = active.read().await;
            if stopped.is_cancelled() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            next.run(request).await
        }
    }));
    let mut http1 = http1::Builder::new();
    http1
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .keep_alive(true);

    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();

    loop {
        let accepted = tokio::select! {
            biased;
            () = stopped.cancelled() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => continue,
            accepted = listener.accept() => accepted,
        };
        let (stream, _) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                if is_connection_error(&error) {
                    continue;
                }
                tracing::debug!(?error, "sidecar listener accept failed");
                tokio::select! {
                    biased;
                    () = stopped.cancelled() => break,
                    () = tokio::time::sleep(ACCEPT_ERROR_BACKOFF) => continue,
                }
            }
        };
        let _ = stream.set_nodelay(true);
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            tracing::debug!("sidecar connection limit reached; rejecting incoming socket");
            drop(stream);
            continue;
        };

        let http1 = http1.clone();
        let service = TowerToHyperService::new(router.clone());
        let conn_stop = stopped.clone();
        connections.spawn(async move {
            let _permit = permit;
            let io = TokioIo::new(stream);
            let mut conn = pin!(http1.serve_connection(io, service).with_upgrades());
            let mut graceful_sent = false;
            loop {
                tokio::select! {
                    result = conn.as_mut() => {
                        if let Err(error) = result {
                            tracing::debug!(?error, "sidecar HTTP/1 connection ended");
                        }
                        break;
                    }
                    () = conn_stop.cancelled(), if !graceful_sent => {
                        conn.as_mut().graceful_shutdown();
                        graceful_sent = true;
                    }
                }
            }
        });
    }

    let timed_out = tokio::time::timeout(HANDLER_DRAIN_TIMEOUT, active.write())
        .await
        .is_err();
    if timed_out {
        connections.shutdown().await;
        return Err(SidecarError::DrainTimeout);
    }

    let drain = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(SOCKET_DRAIN_TIMEOUT, drain)
        .await
        .is_err()
    {
        tracing::debug!(
            remaining = connections.len(),
            "closing stalled sidecar connections"
        );
        connections.shutdown().await;
    }
    Ok(())
}

fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::Interrupted
    )
}

fn publish_ready(port: u16) -> Result<(), SidecarError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ReadyFrame {
        schema_version: u8,
        status: &'static str,
        port: u16,
        base_url: String,
        pid: u32,
    }

    use io::Write as _;
    let mut output = io::stdout().lock();
    serde_json::to_writer(
        &mut output,
        &ReadyFrame {
            schema_version: 1,
            status: "ready",
            port,
            base_url: format!("http://127.0.0.1:{port}"),
            pid: std::process::id(),
        },
    )
    .map_err(io::Error::other)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::routing::get;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpStream,
        sync::oneshot,
    };

    use super::*;

    #[tokio::test]
    async fn serve_sidecar_drains_inflight_keepalive_connection_on_cancellation() {
        exercise_handler_drain(true).await;
    }

    #[tokio::test]
    async fn an_unfinished_handler_cannot_report_successful_shutdown() {
        exercise_handler_drain(false).await;
    }

    async fn exercise_handler_drain(release: bool) {
        let listener = Arc::new(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        let addr = listener.local_addr().unwrap();
        let stopped = Cancellation::default();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));

        let router = Router::new().route(
            "/slow",
            get(move || {
                let started_tx = Arc::clone(&started_tx);
                let release_rx = Arc::clone(&release_rx);
                async move {
                    if let Some(tx) = started_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let rx = release_rx.lock().unwrap().take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                    "done"
                }
            }),
        );

        let server = tokio::spawn(serve_sidecar(listener, router, stopped.clone()));

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET /slow HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n")
            .await
            .unwrap();
        started_rx.await.unwrap();

        stopped.cancel();
        if !release {
            let result = tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(result, Err(SidecarError::DrainTimeout)));
            assert!(release_tx.is_closed());
            return;
        }
        let _ = release_tx.send(());

        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut response))
            .await
            .expect("keep-alive connection should close after graceful shutdown")
            .unwrap();
        let text = String::from_utf8(response).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(text.ends_with("\r\n\r\ndone"), "{text}");

        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("serve_sidecar should exit after draining connections")
            .unwrap()
            .unwrap();
    }
}
