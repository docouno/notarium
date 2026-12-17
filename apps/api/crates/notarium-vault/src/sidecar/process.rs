use std::{
    io::{self, Read},
    sync::atomic::{AtomicBool, Ordering},
};

use notarium_core::ports::Cancellation;
use serde::Deserialize;
use tokio::{sync::oneshot, task::JoinHandle};
use zeroize::Zeroizing;

use super::{LaunchToken, SidecarError};

#[cfg(windows)]
mod windows;

const MAX_LAUNCH_FRAME: usize = 1024;
static STARTED: AtomicBool = AtomicBool::new(false);

pub(super) struct ProcessInput {
    token: Option<oneshot::Receiver<Result<LaunchToken, SidecarError>>>,
    pub stop: Cancellation,
    watch: JoinHandle<Result<(), SidecarError>>,
}

impl ProcessInput {
    pub fn open() -> Result<Self, SidecarError> {
        if STARTED.swap(true, Ordering::AcqRel) {
            return Err(SidecarError::ProcessAlreadyStarted);
        }

        let mut signal = TerminationSignal::open()?;
        let stop = Cancellation::default();
        let watch_stop = stop.clone();
        let (token_tx, token) = oneshot::channel();
        let (closed_tx, closed) = oneshot::channel();
        // tokio::io::stdin owns a blocking task which the runtime waits for on
        // shutdown. A managed signal can arrive while the parent pipe is open.
        // The process owns this one detached reader until EOF or process exit.
        std::thread::Builder::new()
            .name("sidecar-stdin".into())
            .spawn(move || {
                #[cfg(unix)]
                let mut input = FdReader(io::stdin());
                #[cfg(not(unix))]
                let mut input = io::stdin();
                let launch = read_token(&mut input);
                #[cfg(unix)]
                let launch = launch.and_then(|token| {
                    if stdin_peer_open()? {
                        Ok(token)
                    } else {
                        Err(SidecarError::StoppedBeforeReady)
                    }
                });
                let accepted = launch.is_ok();
                if token_tx.send(launch).is_err() || !accepted {
                    return;
                }
                let result = wait_for_eof(&mut input);
                let _ = closed_tx.send(result);
            })?;
        let watch = tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                closed = closed => closed.unwrap_or(Ok(())),
                () = signal.wait() => Ok(()),
                () = watch_stop.cancelled() => Ok(()),
            };
            watch_stop.cancel();
            result
        });
        Ok(Self {
            token: Some(token),
            stop,
            watch,
        })
    }

    pub async fn take_token(&mut self) -> Result<LaunchToken, SidecarError> {
        let token = self.token.take().expect("launch token awaited once");
        tokio::select! {
            biased;
            value = token => value.map_err(|_| SidecarError::LaunchFrame)?,
            () = self.stop.cancelled() => Err(SidecarError::StoppedBeforeReady),
        }
    }

    pub async fn wait(&mut self) -> Result<(), SidecarError> {
        (&mut self.watch).await?
    }

    pub fn check_readiness(&self) -> Result<(), SidecarError> {
        if self.stop.is_cancelled() {
            return Err(SidecarError::StoppedBeforeReady);
        }
        // POSIX poll observes a hangup even when the reader thread has not
        // yet been scheduled.
        #[cfg(unix)]
        if !stdin_peer_open()? {
            return Err(SidecarError::StoppedBeforeReady);
        }
        Ok(())
    }
}

impl Drop for ProcessInput {
    fn drop(&mut self) {
        self.stop.cancel();
        self.watch.abort();
    }
}

#[cfg(unix)]
struct FdReader<F>(F);

#[cfg(unix)]
impl<F: std::os::fd::AsFd> Read for FdReader<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        rustix::io::read(&self.0, buf).map_err(io::Error::from)
    }
}

fn read_token(input: &mut impl Read) -> Result<LaunchToken, SidecarError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LaunchFrame<'a> {
        token: &'a str,
    }

    let mut frame = Zeroizing::new([0u8; MAX_LAUNCH_FRAME]);
    let mut len = 0;
    loop {
        if len == MAX_LAUNCH_FRAME {
            return Err(SidecarError::LaunchFrame);
        }
        match input.read(&mut frame[len..len + 1]) {
            Ok(0) => return Err(SidecarError::LaunchFrame),
            Ok(_) => {
                let byte = frame[len];
                len += 1;
                if byte == b'\n' {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let parsed: LaunchFrame<'_> =
        serde_json::from_slice(&frame[..len]).map_err(|_| SidecarError::LaunchFrame)?;
    LaunchToken::parse(parsed.token)
}

fn wait_for_eof(input: &mut impl Read) -> Result<(), SidecarError> {
    let mut byte = [0u8; 1];
    loop {
        match input.read(&mut byte) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err(SidecarError::LifecyclePipe),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(unix)]
fn stdin_peer_open() -> io::Result<bool> {
    use std::os::fd::AsFd as _;
    peer_open(io::stdin().as_fd())
}

#[cfg(unix)]
fn peer_open(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<bool> {
    use rustix::{
        event::{PollFd, PollFlags, Timespec, poll},
        fs::{FileType, fstat},
        io::retry_on_intr,
    };

    // libuv implements its Unix stdio pipes with a socket pair.
    let file_type = FileType::from_raw_mode(fstat(fd)?.st_mode);
    if !matches!(file_type, FileType::Fifo | FileType::Socket) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a sidecar lifecycle pipe",
        ));
    }
    let requested = PollFlags::IN;
    let closed = PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL;
    #[cfg(target_os = "linux")]
    let (requested, closed) = (requested | PollFlags::RDHUP, closed | PollFlags::RDHUP);
    let mut fds = [PollFd::new(&fd, requested)];
    let zero = Timespec::default();
    retry_on_intr(|| poll(&mut fds, Some(&zero)))?;
    let revents = fds[0].revents();
    if revents.intersects(closed) {
        return Ok(false);
    }
    if !revents.contains(PollFlags::IN) {
        return Ok(true);
    }
    if file_type == FileType::Socket {
        return socket_peer_open(fd);
    }
    Ok(true)
}

#[cfg(unix)]
fn socket_peer_open(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<bool> {
    // Non-Linux Unix (such as macOS) does not expose POLLRDHUP on AF_UNIX
    // socket pairs. Called only when poll() reported POLLIN without HUP/ERR:
    // FIONREAD reads the unread byte count without acquiring XNU's SB_LOCK
    // held by the blocking wait_for_eof() thread, so 0 bytes proves EOF/SHUT_WR.
    Ok(rustix::io::ioctl_fionread(fd)? > 0)
}

#[cfg(unix)]
struct TerminationSignal {
    term: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
    parent_changed: bool,
}

#[cfg(unix)]
impl TerminationSignal {
    fn open() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        // Install the handlers before arming the Linux parent-death signal.
        let term = signal(SignalKind::terminate())?;
        let int = signal(SignalKind::interrupt())?;
        #[cfg(target_os = "linux")]
        let parent_changed = {
            use rustix::process::{Signal, getppid, set_parent_process_death_signal};
            let parent = getppid();
            set_parent_process_death_signal(Some(Signal::TERM))?;
            getppid() != parent
        };
        #[cfg(not(target_os = "linux"))]
        let parent_changed = false;
        Ok(Self {
            term,
            int,
            parent_changed,
        })
    }

    async fn wait(&mut self) {
        if !self.parent_changed {
            tokio::select! {
                _ = self.term.recv() => {},
                _ = self.int.recv() => {},
            }
        }
    }
}

#[cfg(windows)]
struct TerminationSignal;

#[cfg(windows)]
impl TerminationSignal {
    fn open() -> io::Result<Self> {
        windows::attach_parent_job()?;
        Ok(Self)
    }

    async fn wait(&mut self) {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn validates_one_bounded_launch_frame_and_leaves_the_rest_of_the_pipe() {
        let mut input =
            Cursor::new(&b"{\"token\":\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"}\nnext"[..]);
        assert!(read_token(&mut input).is_ok());
        let mut remaining = Vec::new();
        input.read_to_end(&mut remaining).unwrap();
        assert_eq!(remaining, b"next");
        for invalid in [
            &b""[..],
            &b"{\"token\":\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"}"[..],
            &b"{\"token\":\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"}\n"[..],
            &b"{\"token\":\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAB\"}\n"[..],
            &b"{\"token\":\"AA\"}\n"[..],
            &b"{\"token\":\"\xff\"}\n"[..],
            &b"{\"token\":\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\",\"extra\":1}\n"[..],
        ] {
            assert!(matches!(
                read_token(&mut Cursor::new(invalid)),
                Err(SidecarError::LaunchFrame)
            ));
        }

        let mut oversized = vec![b' '; MAX_LAUNCH_FRAME];
        oversized.extend_from_slice(b"\n");
        let mut input = Cursor::new(oversized);
        assert!(matches!(
            read_token(&mut input),
            Err(SidecarError::LaunchFrame)
        ));
        assert_eq!(input.position(), MAX_LAUNCH_FRAME as u64);
    }

    #[test]
    fn read_token_and_wait_for_eof_retry_on_eintr() {
        struct InterruptedReader<R> {
            inner: R,
            interrupt_next: bool,
        }

        impl<R> InterruptedReader<R> {
            fn new(inner: R) -> Self {
                Self {
                    inner,
                    interrupt_next: true,
                }
            }
        }

        impl<R: Read> Read for InterruptedReader<R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.interrupt_next {
                    self.interrupt_next = false;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                self.interrupt_next = true;
                self.inner.read(buf)
            }
        }

        let mut input = InterruptedReader::new(Cursor::new(
            &b"{\"token\":\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"}\n"[..],
        ));
        assert!(read_token(&mut input).is_ok());
        assert!(wait_for_eof(&mut input).is_ok());

        let mut unexpected = InterruptedReader::new(Cursor::new(&b"x"[..]));
        assert!(matches!(
            wait_for_eof(&mut unexpected),
            Err(SidecarError::LifecyclePipe)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn fd_reader_and_socketpair_peer_open_detect_half_close_without_buffering() {
        use std::{
            io::Write as _,
            net::Shutdown,
            os::{fd::AsFd as _, unix::net::UnixStream},
        };

        let (child, mut parent) = UnixStream::pair().unwrap();
        parent
            .write_all(b"{\"token\":\"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"}\n")
            .unwrap();
        let mut reader = FdReader(&child);
        assert!(read_token(&mut reader).is_ok());
        assert!(peer_open(child.as_fd()).unwrap());

        parent.write_all(b"x").unwrap();
        assert!(peer_open(child.as_fd()).unwrap());
        assert!(socket_peer_open(child.as_fd()).unwrap());
        // The FIONREAD probe must leave the unexpected byte in the socket buffer for wait_for_eof.
        assert!(matches!(
            wait_for_eof(&mut reader),
            Err(SidecarError::LifecyclePipe)
        ));

        parent.shutdown(Shutdown::Write).unwrap();
        assert!(!socket_peer_open(child.as_fd()).unwrap());
        assert!(!peer_open(child.as_fd()).unwrap());
        assert!(wait_for_eof(&mut reader).is_ok());

        // Probing a socketpair while another thread is blocked in wait_for_eof()
        // must still observe half-close without contending on socket receive locks.
        let (child2, parent2) = UnixStream::pair().unwrap();
        let probe_fd = child2.try_clone().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let reader_thread = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            let mut reader = FdReader(&child2);
            wait_for_eof(&mut reader)
        });
        entered_rx.recv().unwrap();
        assert!(peer_open(probe_fd.as_fd()).unwrap());
        parent2.shutdown(Shutdown::Write).unwrap();
        assert!(!socket_peer_open(probe_fd.as_fd()).unwrap());
        assert!(!peer_open(probe_fd.as_fd()).unwrap());
        reader_thread.join().unwrap().unwrap();

        let (pipe_read, pipe_write) = io::pipe().unwrap();
        assert!(peer_open(pipe_read.as_fd()).unwrap());
        drop(pipe_write);
        assert!(!peer_open(pipe_read.as_fd()).unwrap());

        let regular = tempfile::tempfile().unwrap();
        assert_eq!(
            peer_open(regular.as_fd()).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
        );
    }
}
