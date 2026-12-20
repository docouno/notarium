use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use axum::{
    extract::Request,
    http::{
        Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version,
        header::{
            ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
            ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE,
            ACCESS_CONTROL_REQUEST_HEADERS, ACCESS_CONTROL_REQUEST_METHOD, AUTHORIZATION,
            CACHE_CONTROL, CONNECTION, HOST, ORIGIN, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL,
            SEC_WEBSOCKET_VERSION, UPGRADE, VARY,
        },
    },
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use notarium_core::ids::{NoteId, SpaceId};
use subtle::ConstantTimeEq;
use tower::{Layer, Service};
use zeroize::Zeroizing;

use super::{SidecarError, SidecarOrigin};

const REQUEST_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-request-private-network");
const ALLOW_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-allow-private-network");

pub const COLLAB_PROTOCOL: &str = "notarium.collab.v1";
pub const TICKET_PROTOCOL_PREFIX: &str = "notarium.ticket.";
pub const WS_COLLAB_PATH: &str = "/api/v1/spaces/{space_id}/notes/{note_id}/collab";
pub const WS_TICKET_PATH: &str = "/api/v1/auth/ws-ticket";
pub const WS_TICKET_TTL_SECS: u64 = 30;

/// The bearer is held in decoded form and has no logging or serialization surface.
pub(super) struct LaunchToken(Zeroizing<[u8; 32]>);

impl LaunchToken {
    pub(super) fn parse(encoded: &str) -> Result<Self, SidecarError> {
        decode(encoded).map(Self).ok_or(SidecarError::LaunchFrame)
    }

    fn matches_bearer(&self, headers: &HeaderMap) -> bool {
        let Some(candidate) = single(headers, AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .and_then(decode::<32>)
        else {
            return false;
        };
        bool::from(self.0[..].ct_eq(&candidate[..]))
    }
}

fn decode<const N: usize>(encoded: &str) -> Option<Zeroizing<[u8; N]>> {
    if encoded.len() != (N * 8).div_ceil(6) {
        return None;
    }
    let mut decoded = Zeroizing::new([0; N]);
    (URL_SAFE_NO_PAD.decode_slice(encoded, &mut *decoded).ok()? == N).then_some(decoded)
}

/// A preflight rule for a literal or parameterized path and method.
#[derive(Clone, Debug)]
pub struct PreflightRule {
    path: &'static str,
    method: Method,
    headers: &'static [HeaderName],
}

impl PreflightRule {
    pub const fn new(path: &'static str, method: Method, headers: &'static [HeaderName]) -> Self {
        Self {
            path,
            method,
            headers,
        }
    }

    fn matches_path(&self, path: &str) -> bool {
        let mut segments = path.split('/');
        for pattern in self.path.split('/') {
            let Some(segment) = segments.next() else {
                return false;
            };
            if pattern
                .strip_prefix('{')
                .and_then(|name| name.strip_suffix('}'))
                .is_some_and(|name| !name.is_empty() && !name.contains(['{', '}']))
            {
                if matches!(segment, "" | "." | "..") {
                    return false;
                }
            } else if pattern != segment {
                return false;
            }
        }
        segments.next().is_none()
    }
}

/// The protocol carries only a short-lived, single-use ticket. Its consumer
/// owns verifying and atomically consuming the ticket for the session and path.
pub struct WsTicketRequest {
    pub space_id: SpaceId,
    pub note_id: NoteId,
    pub ticket: Zeroizing<[u8; 16]>,
}

pub trait WsTicketVerifier: Send + Sync {
    /// On successful validation and consumption, return the scoped authority
    /// to install as request extensions for the WebSocket handler.
    fn consume(
        &self,
        request: WsTicketRequest,
    ) -> Pin<Box<dyn Future<Output = Option<Extensions>> + Send + '_>>;
}

#[derive(Clone)]
pub(super) struct SidecarPerimeter(Arc<Rules>);

struct Rules {
    authority: HeaderValue,
    origin: HeaderValue,
    token: LaunchToken,
    preflight: Vec<PreflightRule>,
    tickets: Option<Arc<dyn WsTicketVerifier>>,
}

impl SidecarPerimeter {
    pub(super) fn new(
        port: u16,
        origin: SidecarOrigin,
        token: LaunchToken,
        preflight: Vec<PreflightRule>,
        tickets: Option<Arc<dyn WsTicketVerifier>>,
    ) -> Self {
        Self(Arc::new(Rules {
            authority: HeaderValue::from_str(&format!("127.0.0.1:{port}"))
                .expect("numeric authority"),
            origin: HeaderValue::from_static(origin.as_str()),
            token,
            preflight,
            tickets,
        }))
    }
}

impl<S> Layer<S> for SidecarPerimeter {
    type Service = SidecarService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        SidecarService {
            inner,
            rules: self.0.clone(),
        }
    }
}

#[derive(Clone)]
pub(super) struct SidecarService<S> {
    inner: S,
    rules: Arc<Rules>,
}

impl<S> Service<Request> for SidecarService<S>
where
    S: Service<Request, Response = Response> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request) -> Self::Future {
        let rules = self.rules.clone();
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        Box::pin(async move {
            if !rules.check_target(&request) {
                return Ok(StatusCode::FORBIDDEN.into_response());
            }
            if request.method() == Method::OPTIONS {
                return Ok(rules.preflight(&request));
            }
            let is_ws_ticket =
                request.method() == Method::POST && request.uri().path() == WS_TICKET_PATH;

            let mut response = if is_upgrade(&request) {
                let authority = match (&rules.tickets, ticket(&request)) {
                    (Some(verifier), Some(ticket)) => verifier.consume(ticket).await,
                    _ => None,
                };
                if let Some(authority) = authority {
                    request.extensions_mut().extend(authority);
                    // Only the negotiated protocol reaches the handler, tracing and response.
                    request.headers_mut().insert(
                        SEC_WEBSOCKET_PROTOCOL,
                        HeaderValue::from_static(COLLAB_PROTOCOL),
                    );
                    let mut response = inner.call(request).await?;
                    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
                        response.headers_mut().insert(
                            SEC_WEBSOCKET_PROTOCOL,
                            HeaderValue::from_static(COLLAB_PROTOCOL),
                        );
                    }
                    response
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            } else if !rules.token.matches_bearer(request.headers()) {
                StatusCode::UNAUTHORIZED.into_response()
            } else {
                // The local bearer is separate from the application's authority.
                request.headers_mut().remove(AUTHORIZATION);
                inner.call(request).await?
            };
            if is_ws_ticket {
                response
                    .headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            }
            Ok(rules.with_origin(response))
        })
    }
}

impl Rules {
    fn check_target(&self, request: &Request) -> bool {
        matches!(request.version(), Version::HTTP_10 | Version::HTTP_11)
            && single(request.headers(), HOST) == Some(&self.authority)
            && single(request.headers(), ORIGIN) == Some(&self.origin)
            && request.uri().authority().is_none_or(|authority| {
                authority.as_str().as_bytes() == self.authority.as_bytes()
                    && request.uri().scheme_str() == Some("http")
            })
            && !has_proxy_headers(request.headers())
    }

    fn with_origin(&self, mut response: Response) -> Response {
        let headers = response.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, self.origin.clone());
        headers.remove(ACCESS_CONTROL_ALLOW_CREDENTIALS);
        headers.remove(ACCESS_CONTROL_ALLOW_HEADERS);
        headers.remove(ACCESS_CONTROL_ALLOW_METHODS);
        headers.remove(ACCESS_CONTROL_MAX_AGE);
        headers.remove(ALLOW_PRIVATE_NETWORK);
        headers.append(VARY, HeaderValue::from_static("Origin"));
        response
    }

    fn preflight(&self, request: &Request) -> Response {
        let forbidden = || StatusCode::FORBIDDEN.into_response();
        let headers = request.headers();
        if headers.contains_key(AUTHORIZATION) || is_upgrade(request) {
            return forbidden();
        }
        let Some(method) = single(headers, ACCESS_CONTROL_REQUEST_METHOD) else {
            return forbidden();
        };
        let Some(rule) = self.preflight.iter().find(|rule| {
            rule.matches_path(request.uri().path())
                && rule.method.as_str().as_bytes() == method.as_bytes()
        }) else {
            return forbidden();
        };
        let Some(requested_headers) = optional(headers, ACCESS_CONTROL_REQUEST_HEADERS) else {
            return forbidden();
        };
        if let Some(requested_headers) = requested_headers {
            let Ok(value) = requested_headers.to_str() else {
                return forbidden();
            };
            if !value.split(',').all(|name| {
                rule.headers
                    .iter()
                    .any(|allowed| allowed.as_str().eq_ignore_ascii_case(name.trim()))
            }) {
                return forbidden();
            }
        }
        let Some(private_network) = optional(headers, REQUEST_PRIVATE_NETWORK) else {
            return forbidden();
        };
        if private_network.is_some_and(|value| value.as_bytes() != b"true") {
            return forbidden();
        }

        let mut response = self.with_origin(StatusCode::NO_CONTENT.into_response());
        let headers = response.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_METHODS, method.clone());
        if let Some(requested_headers) = requested_headers {
            headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, requested_headers.clone());
        }
        if private_network.is_some() {
            headers.insert(ALLOW_PRIVATE_NETWORK, HeaderValue::from_static("true"));
        }
        headers.append(
            VARY,
            HeaderValue::from_static(
                "Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network",
            ),
        );
        response
    }
}

fn has_proxy_headers(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        let name = name.as_str();
        name == "forwarded" || name.starts_with("x-forwarded-") || name == "x-real-ip"
    })
}

fn single(headers: &HeaderMap, name: HeaderName) -> Option<&HeaderValue> {
    optional(headers, name).flatten()
}

// Distinguish an omitted field from a malformed duplicate.
fn optional(headers: &HeaderMap, name: HeaderName) -> Option<Option<&HeaderValue>> {
    let mut values = headers.get_all(name).into_iter();
    let first = values.next();
    values.next().is_none().then_some(first)
}

fn contains_token(header: &HeaderValue, expected: &str) -> bool {
    header.to_str().is_ok_and(|value| {
        value
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case(expected))
    })
}

fn is_upgrade(request: &Request) -> bool {
    let headers = request.headers();
    headers.contains_key(UPGRADE)
        || headers.contains_key(SEC_WEBSOCKET_PROTOCOL)
        || headers.contains_key(SEC_WEBSOCKET_KEY)
        || headers.contains_key(SEC_WEBSOCKET_VERSION)
        || headers
            .get_all(CONNECTION)
            .iter()
            .any(|value| contains_token(value, "upgrade"))
}

fn ticket(request: &Request) -> Option<WsTicketRequest> {
    let headers = request.headers();
    if request.version() != Version::HTTP_11
        || request.method() != Method::GET
        || request.uri().query().is_some()
        || headers.contains_key(AUTHORIZATION)
        || !single(headers, UPGRADE)?
            .as_bytes()
            .eq_ignore_ascii_case(b"websocket")
        || !single(headers, CONNECTION).is_some_and(|value| contains_token(value, "upgrade"))
        || single(headers, SEC_WEBSOCKET_VERSION)?.as_bytes() != b"13"
    {
        return None;
    }
    // Reject malformed upgrade requests before spending a valid ticket.
    let key = single(headers, SEC_WEBSOCKET_KEY)?.as_bytes();
    if key.len() != 24
        || base64::engine::general_purpose::STANDARD
            .decode_slice(key, &mut [0; 16])
            .ok()?
            != 16
    {
        return None;
    }
    let mut path = request
        .uri()
        .path()
        .strip_prefix("/api/v1/spaces/")?
        .split('/');
    let space_id = SpaceId::parse(path.next()?).ok()?;
    if path.next()? != "notes" {
        return None;
    }
    let note_id = NoteId::parse(path.next()?).ok()?;
    if path.next()? != "collab" || path.next().is_some() {
        return None;
    }
    let mut encoding = None;
    let mut protocol = false;
    for offered in single(headers, SEC_WEBSOCKET_PROTOCOL)?
        .to_str()
        .ok()?
        .split(',')
        .map(str::trim)
    {
        match offered {
            COLLAB_PROTOCOL if !protocol => protocol = true,
            offered if encoding.is_none() => {
                encoding = Some(offered.strip_prefix(TICKET_PROTOCOL_PREFIX)?)
            }
            _ => return None,
        }
    }
    if !protocol {
        return None;
    }
    Some(WsTicketRequest {
        space_id,
        note_id,
        ticket: decode(encoding?)?,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::{Router, body::Body, routing::any};
    use tower::ServiceExt as _;

    use super::*;

    const AUTHORITY: &str = "127.0.0.1:42157";
    const TOKEN: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    #[test]
    fn preflight_matches_literal_paths_and_single_parameter_segments() {
        let literal = PreflightRule::new("/api/greeting", Method::GET, &[]);
        assert!(literal.matches_path("/api/greeting"));
        assert!(!literal.matches_path("/api/Greeting"));
        assert!(!literal.matches_path("/api/greeting/"));

        let rule = PreflightRule::new(
            "/api/v1/spaces/{space_id}/notes/{note_id}",
            Method::GET,
            &[],
        );
        assert!(rule.matches_path("/api/v1/spaces/space/notes/note"));
        for path in [
            "/api/v1/spaces//notes/note",
            "/api/v1/spaces/./notes/note",
            "/api/v1/spaces/space/notes/..",
            "/api/v1/spaces/space/notes/",
            "/api/v1/spaces/space/notes",
            "/api/v1/spaces/space/folders/note",
            "/api/v1/spaces/space/nested/notes/note",
            "/api/v1/spaces/space/notes/note/",
        ] {
            assert!(!rule.matches_path(path), "{path}");
        }
        for invalid in ["/api/{}", "/api/{{name}}", "/api/{na/me}"] {
            assert!(!PreflightRule::new(invalid, Method::GET, &[]).matches_path("/api/value"));
        }
    }

    #[tokio::test]
    async fn only_http_11_spends_a_ticket_and_accepts_short_core_ids() {
        struct Verifier(AtomicUsize);

        impl WsTicketVerifier for Verifier {
            fn consume(
                &self,
                request: WsTicketRequest,
            ) -> Pin<Box<dyn Future<Output = Option<Extensions>> + Send + '_>> {
                Box::pin(async move {
                    let expected = [
                        ("Az09_-bcDE12", "0123456789abCDef"),
                        ("0123456789abCDef", "Az09_-bcDE12"),
                    ];
                    let index = self.0.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(
                        (request.space_id.as_str(), request.note_id.as_str()),
                        expected[index],
                    );
                    Some(Extensions::new())
                })
            }
        }

        let verifier = Arc::new(Verifier(AtomicUsize::new(0)));
        let protected = |tickets| {
            Router::new()
                .route(WS_COLLAB_PATH, any(|| async { StatusCode::OK }))
                .layer(SidecarPerimeter::new(
                    42157,
                    SidecarOrigin::App,
                    LaunchToken::parse(TOKEN).unwrap(),
                    vec![],
                    tickets,
                ))
        };

        for (enabled, version, space_id, note_id, expected) in [
            (
                false,
                Version::HTTP_11,
                "Az09_-bcDE12",
                "0123456789abCDef",
                StatusCode::UNAUTHORIZED,
            ),
            (
                true,
                Version::HTTP_10,
                "Az09_-bcDE12",
                "0123456789abCDef",
                StatusCode::UNAUTHORIZED,
            ),
            (
                true,
                Version::HTTP_11,
                "Az09_-bcDE12",
                "0123456789abCDef",
                StatusCode::OK,
            ),
            (
                true,
                Version::HTTP_11,
                "0123456789abCDef",
                "Az09_-bcDE12",
                StatusCode::OK,
            ),
        ] {
            let request = Request::builder()
                .version(version)
                .uri(format!("/api/v1/spaces/{space_id}/notes/{note_id}/collab"))
                .header(HOST, AUTHORITY)
                .header(ORIGIN, SidecarOrigin::App.as_str())
                .header(CONNECTION, "Upgrade")
                .header(UPGRADE, "websocket")
                .header(SEC_WEBSOCKET_VERSION, "13")
                .header(SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                .header(
                    SEC_WEBSOCKET_PROTOCOL,
                    format!(
                        "{COLLAB_PROTOCOL}, {TICKET_PROTOCOL_PREFIX}{}",
                        "A".repeat(22)
                    ),
                )
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                protected(enabled.then(|| verifier.clone() as Arc<dyn WsTicketVerifier>))
                    .oneshot(request)
                    .await
                    .unwrap()
                    .status(),
                expected,
            );
            if version == Version::HTTP_10 {
                assert_eq!(verifier.0.load(Ordering::Relaxed), 0);
            }
        }
        assert_eq!(verifier.0.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn denied_requests_and_allowed_preflights_never_reach_inner_service() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let protected = Router::new()
            .route(
                "/api/greeting",
                any(move |request: Request| {
                    let count = count.clone();
                    async move {
                        assert!(!request.headers().contains_key(AUTHORIZATION));
                        count.fetch_add(1, Ordering::Relaxed);
                        StatusCode::OK
                    }
                }),
            )
            .layer(SidecarPerimeter::new(
                42157,
                SidecarOrigin::App,
                LaunchToken::parse(TOKEN).unwrap(),
                vec![PreflightRule::new(
                    "/api/greeting",
                    Method::GET,
                    &[AUTHORIZATION],
                )],
                None,
            ));

        let call = |method: Method, uri: &'static str| {
            Request::builder()
                .method(method)
                .uri(uri)
                .header(HOST, AUTHORITY)
                .header(ORIGIN, SidecarOrigin::App.as_str())
        };
        let requests = [
            (call(Method::GET, "/api/greeting"), StatusCode::UNAUTHORIZED),
            (
                Request::get("/api/greeting")
                    .header(HOST, AUTHORITY)
                    .header(ORIGIN, SidecarOrigin::NativeDevelopment.as_str())
                    .header(AUTHORIZATION, format!("Bearer {TOKEN}")),
                StatusCode::FORBIDDEN,
            ),
            (
                call(Method::GET, "/api/greeting")
                    .header(AUTHORIZATION, format!("Bearer B{}", &TOKEN[1..])),
                StatusCode::UNAUTHORIZED,
            ),
            (
                call(Method::GET, "http://example.com/api/greeting")
                    .header(AUTHORIZATION, format!("Bearer {TOKEN}")),
                StatusCode::FORBIDDEN,
            ),
            (
                call(Method::GET, "/api/greeting").header(HOST, AUTHORITY),
                StatusCode::FORBIDDEN,
            ),
            (
                call(Method::OPTIONS, "/api/greeting")
                    .header(ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(ACCESS_CONTROL_REQUEST_HEADERS, "authorization"),
                StatusCode::NO_CONTENT,
            ),
            (
                call(Method::OPTIONS, "/api/greeting").header(ACCESS_CONTROL_REQUEST_METHOD, "PUT"),
                StatusCode::FORBIDDEN,
            ),
            (
                call(Method::OPTIONS, "/api/unrecognized")
                    .header(ACCESS_CONTROL_REQUEST_METHOD, "GET"),
                StatusCode::FORBIDDEN,
            ),
            (
                call(Method::OPTIONS, "/api/greeting")
                    .header(ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(AUTHORIZATION, format!("Bearer {TOKEN}")),
                StatusCode::FORBIDDEN,
            ),
            (
                call(Method::GET, "/api/greeting")
                    .header(CONNECTION, "Upgrade")
                    .header(UPGRADE, "websocket")
                    .header(AUTHORIZATION, format!("Bearer {TOKEN}")),
                StatusCode::UNAUTHORIZED,
            ),
        ];
        for (request, status) in requests {
            assert_eq!(
                protected
                    .clone()
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status(),
                status,
            );
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let authorized = call(Method::GET, "/api/greeting")
            .header(AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            protected.oneshot(authorized).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn proxy_headers_are_rejected_before_options_upgrade_and_auth() {
        struct CountingVerifier(AtomicUsize);

        impl WsTicketVerifier for CountingVerifier {
            fn consume(
                &self,
                _request: WsTicketRequest,
            ) -> Pin<Box<dyn Future<Output = Option<Extensions>> + Send + '_>> {
                Box::pin(async move {
                    self.0.fetch_add(1, Ordering::Relaxed);
                    Some(Extensions::new())
                })
            }
        }

        let handler_calls = Arc::new(AtomicUsize::new(0));
        let count = handler_calls.clone();
        let verifier = Arc::new(CountingVerifier(AtomicUsize::new(0)));
        let protected = Router::new()
            .route(
                "/api/greeting",
                any({
                    let count = count.clone();
                    move || {
                        let count = count.clone();
                        async move {
                            count.fetch_add(1, Ordering::Relaxed);
                            StatusCode::OK
                        }
                    }
                }),
            )
            .route(
                WS_COLLAB_PATH,
                any(move || {
                    let count = count.clone();
                    async move {
                        count.fetch_add(1, Ordering::Relaxed);
                        StatusCode::OK
                    }
                }),
            )
            .layer(SidecarPerimeter::new(
                42157,
                SidecarOrigin::App,
                LaunchToken::parse(TOKEN).unwrap(),
                vec![PreflightRule::new(
                    "/api/greeting",
                    Method::GET,
                    &[AUTHORIZATION],
                )],
                Some(verifier.clone()),
            ));

        let proxy_headers = [
            ("Forwarded", "for=127.0.0.1;proto=https"),
            ("X-Forwarded-Host", "evil.example"),
            ("X-Forwarded-Proto", "https"),
            ("X-Forwarded-For", "10.0.0.1"),
            ("X-Forwarded-Port", "443"),
            ("X-Real-Ip", "10.0.0.1"),
        ];
        for (name, value) in proxy_headers {
            let http_req = Request::builder()
                .method(Method::GET)
                .uri("/api/greeting")
                .header(HOST, AUTHORITY)
                .header(ORIGIN, SidecarOrigin::App.as_str())
                .header(AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(name, value)
                .body(Body::empty())
                .unwrap();
            let http_res = protected.clone().oneshot(http_req).await.unwrap();
            assert_eq!(http_res.status(), StatusCode::FORBIDDEN, "HTTP {name}");
            assert!(
                !http_res.headers().contains_key(ACCESS_CONTROL_ALLOW_ORIGIN),
                "HTTP {name}",
            );

            let options_req = Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/greeting")
                .header(HOST, AUTHORITY)
                .header(ORIGIN, SidecarOrigin::App.as_str())
                .header(ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .header(ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
                .header(name, value)
                .body(Body::empty())
                .unwrap();
            let options_res = protected.clone().oneshot(options_req).await.unwrap();
            assert_eq!(
                options_res.status(),
                StatusCode::FORBIDDEN,
                "OPTIONS {name}",
            );
            assert!(
                !options_res
                    .headers()
                    .contains_key(ACCESS_CONTROL_ALLOW_ORIGIN),
                "OPTIONS {name}",
            );

            let ws_req = Request::builder()
                .method(Method::GET)
                .uri("/api/v1/spaces/Az09_-bcDE12/notes/0123456789abCDef/collab")
                .header(HOST, AUTHORITY)
                .header(ORIGIN, SidecarOrigin::App.as_str())
                .header(CONNECTION, "Upgrade")
                .header(UPGRADE, "websocket")
                .header(SEC_WEBSOCKET_VERSION, "13")
                .header(SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                .header(
                    SEC_WEBSOCKET_PROTOCOL,
                    format!(
                        "{COLLAB_PROTOCOL}, {TICKET_PROTOCOL_PREFIX}{}",
                        "A".repeat(22),
                    ),
                )
                .header(name, value)
                .body(Body::empty())
                .unwrap();
            let ws_res = protected.clone().oneshot(ws_req).await.unwrap();
            assert_eq!(ws_res.status(), StatusCode::FORBIDDEN, "WS {name}");
            assert!(
                !ws_res.headers().contains_key(ACCESS_CONTROL_ALLOW_ORIGIN),
                "WS {name}",
            );
        }
        assert_eq!(handler_calls.load(Ordering::Relaxed), 0);
        assert_eq!(verifier.0.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn ws_ticket_responses_always_enforce_no_store_cache_control() {
        let without_header = Router::new()
            .route(WS_TICKET_PATH, any(|| async { StatusCode::OK }))
            .route("/api/greeting", any(|| async { StatusCode::OK }))
            .layer(SidecarPerimeter::new(
                42157,
                SidecarOrigin::App,
                LaunchToken::parse(TOKEN).unwrap(),
                vec![],
                None,
            ));

        let with_public_header = Router::new()
            .route(
                WS_TICKET_PATH,
                any(|| async {
                    let mut response = StatusCode::OK.into_response();
                    response
                        .headers_mut()
                        .append(CACHE_CONTROL, HeaderValue::from_static("public"));
                    response
                        .headers_mut()
                        .append(CACHE_CONTROL, HeaderValue::from_static("max-age=3600"));
                    response
                }),
            )
            .layer(SidecarPerimeter::new(
                42157,
                SidecarOrigin::App,
                LaunchToken::parse(TOKEN).unwrap(),
                vec![],
                None,
            ));

        for router in [&without_header, &with_public_header] {
            let request = Request::builder()
                .method(Method::POST)
                .uri(WS_TICKET_PATH)
                .header(HOST, AUTHORITY)
                .header(ORIGIN, SidecarOrigin::App.as_str())
                .header(AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let values: Vec<&str> = response
                .headers()
                .get_all(CACHE_CONTROL)
                .iter()
                .map(|value| value.to_str().unwrap())
                .collect();
            assert_eq!(values, vec!["no-store"]);
        }

        let unauthorized = Request::builder()
            .method(Method::POST)
            .uri(WS_TICKET_PATH)
            .header(HOST, AUTHORITY)
            .header(ORIGIN, SidecarOrigin::App.as_str())
            .body(Body::empty())
            .unwrap();
        let unauthorized_response = without_header.clone().oneshot(unauthorized).await.unwrap();
        assert_eq!(unauthorized_response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauthorized_response.headers().get(CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store")),
        );

        let greeting = Request::builder()
            .method(Method::GET)
            .uri("/api/greeting")
            .header(HOST, AUTHORITY)
            .header(ORIGIN, SidecarOrigin::App.as_str())
            .header(AUTHORIZATION, format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let greeting_response = without_header.oneshot(greeting).await.unwrap();
        assert_eq!(greeting_response.status(), StatusCode::OK);
        assert!(!greeting_response.headers().contains_key(CACHE_CONTROL));
    }

    #[tokio::test]
    async fn ws_ticket_upgrade_rejection_enforces_no_store_cache_control() {
        let protected = Router::new()
            .route(WS_TICKET_PATH, any(|| async { StatusCode::OK }))
            .layer(SidecarPerimeter::new(
                42157,
                SidecarOrigin::App,
                LaunchToken::parse(TOKEN).unwrap(),
                vec![],
                None,
            ));

        let request = Request::builder()
            .method(Method::POST)
            .uri(WS_TICKET_PATH)
            .header(HOST, AUTHORITY)
            .header(ORIGIN, SidecarOrigin::App.as_str())
            .header(AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(CONNECTION, "Upgrade")
            .body(Body::empty())
            .unwrap();
        let response = protected.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers().get(CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store")),
        );
        assert_eq!(
            response.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static(SidecarOrigin::App.as_str())),
        );
    }
}
