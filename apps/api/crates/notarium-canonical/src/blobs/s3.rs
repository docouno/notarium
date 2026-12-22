use std::{collections::BTreeMap, sync::Arc, time::Duration};

use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use http::Method;
use notarium_core::{
    DomainError,
    error::{PortError, RetryAdvice, ValidationReason},
    ids::{ContentDigest, LeaseEpoch},
    model::HistoryScope,
};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use quick_xml::{events::Event, name::QName, reader::Reader};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, macros::format_description};
use url::Url;

use crate::{
    BoxFuture, CanonicalStore,
    blobs::{
        PreparedBlobPart, RetirementTargetRow, S3ManifestPart, TerminalMarkerMeta,
        decode_zstd_verified, ensure_no_backup_holds_tx, lock_and_check_space_tx,
        mark_retirement_target_completed_tx, persist_s3_target_version_ids_tx,
    },
    codec::{
        cancelled_not_committed, deadline_not_committed, internal_not_committed,
        new_prefixed_hex_id, unavailable_retryable,
    },
    config::{S3AddressingStyle, S3BucketMode, S3BucketModePolicy, S3Config, S3Credentials},
};

const PROBE_DIRECTORY: &str = ".notarium-conformance-probe";

type HmacSha256 = Hmac<Sha256>;

/// RFC 3986 unreserved characters: `[A-Za-z0-9-._~]` stay unencoded; everything else is `%XX`.
const SIGV4_QUERY_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

const SIGV4_PATH_SEGMENT_ENCODE_SET: &AsciiSet = SIGV4_QUERY_ENCODE_SET;

#[derive(Clone, Debug)]
pub struct S3RawRequest {
    pub method: Method,
    /// `None` targets the bucket root (e.g. `GetBucketVersioning`, `ListObjectVersions`, `CreateBucket`).
    pub key: Option<String>,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

#[derive(Clone, Debug)]
pub struct S3RawResponse {
    pub status: u16,
    /// Lowercased HTTP response headers.
    pub headers: BTreeMap<String, String>,
    pub body: Bytes,
}

impl S3RawResponse {
    /// Preserve retry advice before interpreting a response as stored state.
    pub fn check_available(self) -> Result<Self, PortError> {
        if matches!(self.status, 408 | 429 | 500..=599) {
            return Err(unavailable_retryable(
                "s3_request_failed",
                format!("S3 request returned HTTP {}", self.status),
                Duration::from_millis(50),
            ));
        }
        Ok(self)
    }

    fn into_object_bytes(self, physical_key: &str) -> Result<Bytes, PortError> {
        if self.status != 200 {
            return Err(unavailable_retryable(
                "s3_get_object_failed",
                format!("S3 GET '{}' returned HTTP {}", physical_key, self.status),
                Duration::from_millis(50),
            ));
        }
        Ok(self.body)
    }

    pub fn version_id(&self) -> Option<String> {
        self.headers
            .get("x-amz-version-id")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s != "null")
    }

    /// True when the response carries any S3 versioning header (`x-amz-delete-marker: true`
    /// or any non-empty `x-amz-version-id`, including `"null"` on a suspended bucket).
    pub fn has_versioning_headers(&self) -> bool {
        self.headers
            .get("x-amz-delete-marker")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
            || self
                .headers
                .get("x-amz-version-id")
                .is_some_and(|v| !v.trim().is_empty())
    }
}

/// Abstract S3 HTTP transport allowing deterministic fault-injection wrappers in L2/L5 suites
/// while executing real SigV4 requests against MinIO CE / S3 endpoints.
pub trait S3Transport: Send + Sync + std::fmt::Debug {
    fn send<'a>(&'a self, req: S3RawRequest) -> BoxFuture<'a, Result<S3RawResponse, PortError>>;
    /// The limit applies to successful payloads. Keep error statuses without
    /// buffering an XML error document against a potentially tiny part budget.
    fn send_bounded<'a>(
        &'a self,
        req: S3RawRequest,
        limit: usize,
    ) -> BoxFuture<'a, Result<S3RawResponse, PortError>> {
        Box::pin(async move {
            let mut response = self.send(req).await?;
            if !(200..300).contains(&response.status) {
                response.body = Bytes::new();
            } else if response.body.len() > limit {
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
            Ok(response)
        })
    }
}

/// Pure-Rust `reqwest` + `rustls` (`ring`) + AWS SigV4 S3 transport.
pub struct ReqwestS3Transport {
    client: reqwest::Client,
    base_url: Url,
    region: String,
    bucket: String,
    addressing: S3AddressingStyle,
    credentials: S3Credentials,
}

impl std::fmt::Debug for ReqwestS3Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReqwestS3Transport")
            .field("endpoint", &self.base_url.as_str())
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("addressing", &self.addressing)
            .finish_non_exhaustive()
    }
}

impl ReqwestS3Transport {
    pub fn new(config: &S3Config) -> Result<Self, PortError> {
        let _ = rustls::crypto::ring::default_provider().install_default();

        if config.bucket.is_empty() || config.region.is_empty() {
            return Err(DomainError::validation(ValidationReason::InvalidId).into());
        }

        let base_url = Url::parse(&config.endpoint)
            .map_err(|err| internal_not_committed("s3_invalid_endpoint_url", format!("{err}")))?;
        if base_url.scheme() != "http" && base_url.scheme() != "https" {
            return Err(internal_not_committed(
                "s3_invalid_endpoint_scheme",
                format!("unsupported scheme '{}'", base_url.scheme()),
            ));
        }

        let mut builder = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .redirect(reqwest::redirect::Policy::none());

        if let Some(ca_pem) = &config.custom_ca_pem {
            let cert = reqwest::Certificate::from_pem(ca_pem).map_err(|err| {
                internal_not_committed("s3_invalid_custom_ca_pem", err.to_string())
            })?;
            builder = builder.add_root_certificate(cert);
        }

        #[cfg(unix)]
        if let Some(sock_path) = &config.unix_socket {
            builder = builder.unix_socket(sock_path.clone());
        }

        let client = builder
            .build()
            .map_err(|err| internal_not_committed("s3_build_http_client", err.to_string()))?;

        Ok(Self {
            client,
            base_url,
            region: config.region.clone(),
            bucket: config.bucket.clone(),
            addressing: config.addressing,
            credentials: config.credentials.clone(),
        })
    }
}

impl S3Transport for ReqwestS3Transport {
    fn send<'a>(&'a self, req: S3RawRequest) -> BoxFuture<'a, Result<S3RawResponse, PortError>> {
        self.send_bounded(req, usize::MAX)
    }

    fn send_bounded<'a>(
        &'a self,
        req: S3RawRequest,
        limit: usize,
    ) -> BoxFuture<'a, Result<S3RawResponse, PortError>> {
        Box::pin(async move {
            forbid_multipart_and_copy(&req)?;

            let now = OffsetDateTime::now_utc();
            let amz_date = format_amz_date(now)?;
            let date_stamp = &amz_date[..8];

            let (request_url, host_header, canonical_uri) = build_target_url_and_host(
                &self.base_url,
                &self.bucket,
                self.addressing,
                req.key.as_deref(),
                &req.query,
            )?;

            const ASYNC_SHA256_THRESHOLD_BYTES: usize = 64 * 1024;
            let payload_hash = if req.body.len() > ASYNC_SHA256_THRESHOLD_BYTES {
                let body = req.body.clone();
                tokio::task::spawn_blocking(move || hex::encode(Sha256::digest(&body)))
                    .await
                    .map_err(|err| {
                        internal_not_committed("s3_sha256_blocking_join", err.to_string())
                    })?
            } else {
                hex::encode(Sha256::digest(&req.body))
            };
            let content_length = req.body.len().to_string();

            let mut headers_map: BTreeMap<String, String> = BTreeMap::new();
            headers_map.insert("host".to_owned(), host_header.clone());
            headers_map.insert("x-amz-content-sha256".to_owned(), payload_hash.clone());
            headers_map.insert("x-amz-date".to_owned(), amz_date.clone());
            if req.method == Method::PUT || req.method == Method::POST || !req.body.is_empty() {
                headers_map.insert("content-length".to_owned(), content_length);
            }
            if let Some(token) = &self.credentials.session_token {
                headers_map.insert("x-amz-security-token".to_owned(), token.trim().to_owned());
            }
            for (k, v) in &req.headers {
                headers_map.insert(k.to_ascii_lowercase(), v.trim().to_owned());
            }

            let canonical_query = encode_canonical_query(&req.query);
            let auth_header = compute_sigv4_authorization(
                req.method.as_str(),
                &canonical_uri,
                &canonical_query,
                &headers_map,
                &payload_hash,
                &amz_date,
                date_stamp,
                &self.region,
                &self.credentials,
            )?;

            let mut rb = self
                .client
                .request(req.method.clone(), request_url)
                .header("authorization", auth_header);

            for (k, v) in &headers_map {
                rb = rb.header(k.as_str(), v.as_str());
            }
            if !req.body.is_empty() || req.method == Method::PUT || req.method == Method::POST {
                rb = rb.body(req.body);
            }

            let mut resp = rb.send().await.map_err(|err| {
                unavailable_retryable(
                    "s3_http_send_failed",
                    err.to_string(),
                    Duration::from_millis(50),
                )
            })?;

            let status = resp.status().as_u16();
            let mut resp_headers = BTreeMap::new();
            for (name, val) in resp.headers() {
                if let Ok(v_str) = val.to_str() {
                    resp_headers.insert(name.as_str().to_ascii_lowercase(), v_str.to_owned());
                }
            }

            // The status already disproves conformance. Its optional error body
            // cannot turn a rejected GET into a retryable, incomplete response.
            let rejected_probe = status != 200
                && req.method == Method::GET
                && req
                    .key
                    .as_deref()
                    .and_then(|key| key.rsplit_once('/'))
                    .is_some_and(|(directory, _)| {
                        directory.rsplit('/').next() == Some(PROBE_DIRECTORY)
                    });
            let read_error = |err: reqwest::Error| {
                unavailable_retryable(
                    "s3_http_read_body",
                    err.to_string(),
                    Duration::from_millis(50),
                )
            };
            let body = if rejected_probe || (limit != usize::MAX && !resp.status().is_success()) {
                Bytes::new()
            } else if limit != usize::MAX {
                let exceeded = || DomainError::validation(ValidationReason::BudgetExceeded);
                let expected = resp.content_length().unwrap_or(limit as u64);
                if expected > limit as u64 {
                    return Err(exceeded().into());
                }
                // A compressed part can be just over 4 MiB. Growing the buffer
                // geometrically can consume the whole 8 MiB export budget
                // before decoding starts. Cap reservations for other callers.
                let frame = zstd::zstd_safe::compress_bound(super::S3_MAX_RAW_CHUNK_BYTES);
                let mut bytes = bytes::BytesMut::with_capacity((expected as usize).min(frame));
                while let Some(chunk) = resp.chunk().await.map_err(read_error)? {
                    if chunk.len() > limit.saturating_sub(bytes.len()) {
                        return Err(exceeded().into());
                    }
                    bytes.extend_from_slice(&chunk);
                }
                bytes.freeze()
            } else {
                resp.bytes().await.map_err(read_error)?
            };

            Ok(S3RawResponse {
                status,
                headers: resp_headers,
                body,
            })
        })
    }
}

fn forbid_multipart_and_copy(req: &S3RawRequest) -> Result<(), PortError> {
    for (q_k, _) in &req.query {
        let lower = q_k.to_ascii_lowercase();
        if lower == "uploads" || lower == "uploadid" || lower == "partnumber" {
            return Err(internal_not_committed(
                "s3_forbidden_multipart_api",
                format!("multipart query parameter '{q_k}' is forbidden in S3ChunkedV1 CAS"),
            ));
        }
    }
    for (h_k, _) in &req.headers {
        if h_k.eq_ignore_ascii_case("x-amz-copy-source") {
            return Err(internal_not_committed(
                "s3_forbidden_copy_object",
                "CopyObject is forbidden in S3ChunkedV1 CAS",
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct S3ObjectVersionEntry {
    pub key: String,
    pub version_id: String,
    pub is_latest: bool,
    pub is_delete_marker: bool,
}

#[derive(Debug)]
pub(crate) enum S3BlobReadOutcome {
    Bytes(Vec<u8>),
    MissingOrRetired { code: &'static str, detail: String },
}

pub struct S3BlobStore {
    config: S3Config,
    normalized_prefix: String,
    bucket_mode: S3BucketMode,
    transport: Arc<dyn S3Transport>,
}

impl S3BlobStore {
    pub async fn open(
        config: S3Config,
        custom_transport: Option<Arc<dyn S3Transport>>,
    ) -> Result<Self, PortError> {
        let transport: Arc<dyn S3Transport> = match custom_transport {
            Some(t) => t,
            None => Arc::new(ReqwestS3Transport::new(&config)?),
        };

        let normalized_prefix = normalize_app_prefix(&config.application_prefix)?;
        let bucket_mode =
            resolve_bucket_mode(transport.as_ref(), config.bucket_mode_policy).await?;

        let store = Self {
            config,
            normalized_prefix,
            bucket_mode,
            transport,
        };

        store.run_conformance_probe().await?;
        Ok(store)
    }

    pub fn application_prefix(&self) -> &str {
        &self.normalized_prefix
    }

    pub(crate) fn overlaps_namespace(&self, other: &Self) -> bool {
        // Compare bucket names independently of endpoint aliases. An empty
        // prefix covers the entire bucket, and prefixes end at a boundary.
        self.config.bucket == other.config.bucket
            && (self.normalized_prefix.starts_with(&other.normalized_prefix)
                || other.normalized_prefix.starts_with(&self.normalized_prefix))
    }

    pub fn request_timeout(&self) -> std::time::Duration {
        self.config.request_timeout
    }

    pub fn bucket_mode(&self) -> S3BucketMode {
        self.bucket_mode
    }

    /// Classify transient storage failures before validating object contents.
    pub async fn request_bounded(
        &self,
        request: S3RawRequest,
        limit: usize,
    ) -> Result<S3RawResponse, PortError> {
        self.transport
            .send_bounded(request, limit)
            .await?
            .check_available()
    }

    pub fn transport(&self) -> &Arc<dyn S3Transport> {
        &self.transport
    }

    /// Re-verifies at runtime that the bucket versioning mode has not drifted or been suspended.
    pub async fn verify_runtime_bucket_mode(&self) -> Result<(), PortError> {
        let current =
            resolve_bucket_mode(self.transport.as_ref(), self.config.bucket_mode_policy).await?;
        if current != self.bucket_mode {
            return Err(internal_not_committed(
                "s3_bucket_mode_drift",
                format!(
                    "S3 bucket mode changed during runtime from {:?} to {:?}",
                    self.bucket_mode, current
                ),
            ));
        }
        Ok(())
    }

    // A server can close the connection after rejecting a conditional PUT.
    // Retry an interrupted origin GET once within its original deadline.
    // An HTTP response is conclusive and the PUT is never repeated here.
    async fn read_after_put(&self, key: &str, limit: usize) -> Result<S3RawResponse, PortError> {
        let read = || {
            self.transport.send_bounded(
                S3RawRequest {
                    method: Method::GET,
                    key: Some(key.to_owned()),
                    query: Vec::new(),
                    headers: Vec::new(),
                    body: Bytes::new(),
                },
                limit,
            )
        };
        let started = tokio::time::Instant::now();
        let budget = self.config.request_timeout;
        let result = tokio::time::timeout(budget, read()).await.map_err(|_| {
            unavailable_retryable(
                "s3_origin_read_timeout",
                "origin GET timed out",
                Duration::from_millis(50),
            )
        })?;
        let Err(error @ PortError::Unavailable(failure)) = result else {
            return result;
        };
        let delay = match failure.retry() {
            RetryAdvice::Never => return Err(error),
            RetryAdvice::RetrySameCommand => Duration::ZERO,
            RetryAdvice::After(delay) => delay,
        };
        let remaining = budget.saturating_sub(started.elapsed());
        if delay >= remaining {
            return Err(error);
        }
        tokio::time::timeout(remaining, async {
            tokio::time::sleep(delay).await;
            read().await
        })
        .await
        .unwrap_or(Err(error))
    }

    /// Verifies atomic `PutObject` `If-None-Match: *` and strong origin read-after-write on startup.
    /// Rejects endpoints or negative-control doubles that silently ignore conditional headers.
    pub async fn run_conformance_probe(&self) -> Result<(), PortError> {
        let probe_id = new_prefixed_hex_id("prb_")?;
        let probe_key = format!("{}{PROBE_DIRECTORY}/{probe_id}", self.normalized_prefix);
        let payload_a = Bytes::from_static(b"notarium-s3-conformance-probe-v1-a");
        let payload_b = Bytes::from_static(b"notarium-s3-conformance-probe-v1-b");

        let first = self
            .transport
            .send(S3RawRequest {
                method: Method::PUT,
                key: Some(probe_key.clone()),
                query: Vec::new(),
                headers: vec![("if-none-match".to_owned(), "*".to_owned())],
                body: payload_a.clone(),
            })
            .await?;

        if first.status != 200 && first.status != 201 {
            return Err(internal_not_committed(
                "s3_conformance_put_failed",
                format!("initial conditional PUT returned HTTP {}", first.status),
            ));
        }
        let first_vid = first.version_id();

        let second = self
            .transport
            .send(S3RawRequest {
                method: Method::PUT,
                key: Some(probe_key.clone()),
                query: Vec::new(),
                headers: vec![("if-none-match".to_owned(), "*".to_owned())],
                body: payload_b,
            })
            .await?;

        let get_back = self.read_after_put(&probe_key, usize::MAX).await;

        // Best-effort cleanup of the dedicated conformance probe object (outside `spaces/*/cas-v1/`).
        let cleanup_query = match (self.bucket_mode, first_vid.as_deref()) {
            (S3BucketMode::Enabled, Some(vid)) => vec![("versionId".to_owned(), vid.to_owned())],
            _ => Vec::new(),
        };
        let _ = self
            .transport
            .send(S3RawRequest {
                method: Method::DELETE,
                key: Some(probe_key),
                query: cleanup_query,
                headers: Vec::new(),
                body: Bytes::new(),
            })
            .await;

        if second.status != 412 && second.status != 409 {
            return Err(internal_not_committed(
                "s3_conditional_put_ignored",
                format!(
                    "duplicate PUT with If-None-Match: * returned HTTP {} instead of 412/409",
                    second.status
                ),
            ));
        }
        let get_back = get_back?;
        if get_back.status != 200 || get_back.body != payload_a {
            return Err(internal_not_committed(
                "s3_conformance_read_after_write_failed",
                format!(
                    "origin GET after duplicate conditional PUT returned HTTP {} (len {})",
                    get_back.status,
                    get_back.body.len()
                ),
            ));
        }

        Ok(())
    }

    /// Uploads a single `S3ChunkedV1` part strictly with `If-None-Match: *`, reconciling via
    /// cryptographic origin `GET` on `412`/`409` or lost transport responses.
    pub async fn put_part_if_absent_or_reconcile(
        &self,
        physical_key: &str,
        part: &PreparedBlobPart,
    ) -> Result<Option<String>, PortError> {
        self.ensure_valid_cas_key(physical_key)?;

        let put_req = S3RawRequest {
            method: Method::PUT,
            key: Some(physical_key.to_owned()),
            query: Vec::new(),
            headers: vec![
                ("if-none-match".to_owned(), "*".to_owned()),
                (
                    "content-type".to_owned(),
                    "application/octet-stream".to_owned(),
                ),
            ],
            body: part.compressed.clone(),
        };

        match self.transport.send(put_req).await {
            Ok(resp) if resp.status == 200 || resp.status == 201 => {
                if self.bucket_mode == S3BucketMode::Enabled && resp.version_id().is_none() {
                    // Recover a stripped PUT header only from a verified, versioned origin read.
                    return self.reconcile_registered_part(physical_key, part).await;
                }
                self.check_part_version(&resp)
            }
            Ok(resp) if resp.status == 412 || resp.status == 409 => {
                self.reconcile_registered_part(physical_key, part).await
            }
            Ok(resp) => Err(unavailable_retryable(
                "s3_put_part_http_error",
                format!("S3 PUT part returned HTTP {}", resp.status),
                Duration::from_millis(50),
            )),
            Err(transport_err) => {
                // Response may have been lost after S3 committed the object; reconcile from origin!
                match self.reconcile_registered_part(physical_key, part).await {
                    Ok(vid) => Ok(vid),
                    Err(reconcile_err) => {
                        // If the key was fenced by a terminal marker, surface the fence error;
                        // otherwise return the retryable transport error.
                        let fenced_diag = crate::codec::diagnostic_digest(
                            "s3_part_fenced_by_terminal_marker",
                            "S3 publication was retired and fenced by terminal marker",
                        );
                        if matches!(
                            &reconcile_err,
                            PortError::Unavailable(f) if f.diagnostic_ref() == fenced_diag
                        ) {
                            Err(reconcile_err)
                        } else {
                            Err(transport_err)
                        }
                    }
                }
            }
        }
    }

    fn check_part_version(&self, resp: &S3RawResponse) -> Result<Option<String>, PortError> {
        if self.bucket_mode == S3BucketMode::NeverVersioned && resp.has_versioning_headers() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        let version = resp.version_id();
        if version.is_some() != (self.bucket_mode == S3BucketMode::Enabled) {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        Ok(version)
    }

    async fn reconcile_registered_part(
        &self,
        physical_key: &str,
        part: &PreparedBlobPart,
    ) -> Result<Option<String>, PortError> {
        let resp = self
            .read_after_put(physical_key, super::S3_MAX_COMPRESSED_PART_BYTES)
            .await?;

        if resp.status == 404 {
            return Err(unavailable_retryable(
                "s3_reconcile_part_absent",
                "registered S3 part absent during reconciliation",
                Duration::from_millis(25),
            ));
        }
        if resp.status != 200 {
            return Err(unavailable_retryable(
                "s3_reconcile_part_http_error",
                format!(
                    "origin GET during reconciliation returned HTTP {}",
                    resp.status
                ),
                Duration::from_millis(50),
            ));
        }

        if TerminalMarkerMeta::is_terminal_marker(&resp.body) {
            return Err(unavailable_retryable(
                "s3_part_fenced_by_terminal_marker",
                "S3 publication was retired and fenced by terminal marker",
                Duration::from_millis(25),
            ));
        }

        let version_id = self.check_part_version(&resp)?;

        // Full cryptographic verification: compressed length + bounded Zstd + raw length + BLAKE3.
        const ASYNC_DECODE_THRESHOLD_BYTES: u64 = 64 * 1024;
        if part.raw_size > ASYNC_DECODE_THRESHOLD_BYTES {
            let permit = crate::runtime::import_blocking_permit().await?;
            let body = resp.body;
            let expected_compressed = Some(part.compressed.len() as u64);
            let expected_raw = part.raw_size;
            let expected_digest = part.part_blake3;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                decode_zstd_verified(&body, expected_compressed, expected_raw, expected_digest)
            })
            .await
            .map_err(|err| internal_not_committed("s3_reconcile_decode_join", err.to_string()))??;
        } else {
            decode_zstd_verified(
                &resp.body,
                Some(part.compressed.len() as u64),
                part.raw_size,
                part.part_blake3,
            )?;
        }

        Ok(version_id)
    }

    /// Reads all ordered `S3ManifestPart`s, returning `MissingOrRetired` on 404 or
    /// terminal marker so the caller can distinguish concurrent retirement from corruption.
    pub(crate) async fn read_verified_chunked_or_missing(
        &self,
        expected_total_digest: ContentDigest,
        expected_total_raw_size: u64,
        parts: &[S3ManifestPart],
    ) -> Result<S3BlobReadOutcome, PortError> {
        self.read_verified_chunked_or_missing_with_budget(
            expected_total_digest,
            expected_total_raw_size,
            parts,
            None,
        )
        .await
    }

    pub(crate) async fn read_verified_chunked_or_missing_with_budget(
        &self,
        expected_total_digest: ContentDigest,
        expected_total_raw_size: u64,
        parts: &[S3ManifestPart],
        budget: Option<&notarium_core::ports::CallBudget>,
    ) -> Result<S3BlobReadOutcome, PortError> {
        let deadline = budget
            .map(|b| crate::runtime::deadline_after(tokio::time::Instant::now(), b.remaining));
        if parts.is_empty() {
            return Err(internal_not_committed(
                "corrupt_s3_empty_manifest",
                "S3ChunkedV1 manifest must contain at least 1 part",
            ));
        }
        if expected_total_raw_size > crate::blobs::MAX_BLOB_DECODE_BYTES {
            return Err(internal_not_committed(
                "blob_decode_limit_exceeded",
                format!(
                    "expected total raw size {expected_total_raw_size} exceeds decode cap {}",
                    crate::blobs::MAX_BLOB_DECODE_BYTES
                ),
            ));
        }
        let mut manifest_raw_sum = 0u64;
        for (expected_idx, part) in parts.iter().enumerate() {
            if part.part_index as usize != expected_idx {
                return Err(internal_not_committed(
                    "corrupt_s3_part_order",
                    format!(
                        "manifest part order mismatch: expected {expected_idx}, got {}",
                        part.part_index
                    ),
                ));
            }
            manifest_raw_sum = manifest_raw_sum.checked_add(part.raw_size).ok_or_else(|| {
                internal_not_committed(
                    "corrupt_s3_manifest_raw_size",
                    "manifest part raw_size sum overflowed u64",
                )
            })?;
        }
        if manifest_raw_sum != expected_total_raw_size {
            return Err(internal_not_committed(
                "corrupt_s3_manifest_raw_size",
                format!(
                    "manifest part raw_size sum {manifest_raw_sum} != catalog raw_size {expected_total_raw_size}"
                ),
            ));
        }

        let total_cap = usize::try_from(expected_total_raw_size).map_err(|_| {
            internal_not_committed("corrupt_s3_total_raw_size", "raw_size exceeds usize")
        })?;
        let mut assembled = Vec::with_capacity(total_cap.min(256 * 1024));
        let mut total_hasher = blake3::Hasher::new();

        for part in parts {
            self.ensure_valid_cas_key(&part.physical_key)?;

            let resp = crate::blobs::run_blob_io_with_deadline(
                budget,
                deadline,
                self.get_object(&part.physical_key, None),
            )
            .await?;

            if resp.status == 404 {
                return Ok(S3BlobReadOutcome::MissingOrRetired {
                    code: "corrupt_s3_missing_object",
                    detail: format!("referenced S3 part missing at '{}'", part.physical_key),
                });
            }
            if resp.status != 200 {
                return Err(unavailable_retryable(
                    "s3_read_part_http_error",
                    format!("S3 GET returned HTTP {}", resp.status),
                    Duration::from_millis(50),
                ));
            }
            if TerminalMarkerMeta::is_terminal_marker(&resp.body) {
                return Ok(S3BlobReadOutcome::MissingOrRetired {
                    code: "corrupt_s3_retired_marker_on_active_read",
                    detail: format!(
                        "active S3 manifest key '{}' contains terminal retirement marker",
                        part.physical_key
                    ),
                });
            }

            const ASYNC_DECODE_THRESHOLD_BYTES: u64 = 64 * 1024;
            let chunk = if part.raw_size > ASYNC_DECODE_THRESHOLD_BYTES {
                let body = resp.body;
                let expected_compressed = Some(part.compressed_size);
                let expected_raw = part.raw_size;
                let expected_digest = part.part_blake3;
                let decode_fut = async move {
                    tokio::task::spawn_blocking(move || {
                        decode_zstd_verified(
                            &body,
                            expected_compressed,
                            expected_raw,
                            expected_digest,
                        )
                    })
                    .await
                    .map_err(|err| internal_not_committed("s3_decode_join", err.to_string()))?
                };
                crate::blobs::run_blob_io_with_deadline(budget, deadline, decode_fut).await?
            } else {
                if let Some(b) = budget {
                    let dl = deadline.expect("deadline present with budget");
                    if b.cancellation.is_cancelled() {
                        return Err(cancelled_not_committed(
                            "s3_blob_decode_cancelled",
                            "S3 blob decode cancelled",
                        ));
                    }
                    if tokio::time::Instant::now() >= dl {
                        return Err(deadline_not_committed(
                            "s3_blob_decode_deadline",
                            "S3 blob decode exceeded caller deadline",
                        ));
                    }
                }
                decode_zstd_verified(
                    &resp.body,
                    Some(part.compressed_size),
                    part.raw_size,
                    part.part_blake3,
                )?
            };
            total_hasher.update(&chunk);
            assembled.extend_from_slice(&chunk);
        }

        if assembled.len() as u64 != expected_total_raw_size {
            return Err(internal_not_committed(
                "corrupt_s3_assembled_size",
                format!(
                    "expected total raw size {expected_total_raw_size}, assembled {}",
                    assembled.len()
                ),
            ));
        }

        let actual_total = ContentDigest::from_bytes(*total_hasher.finalize().as_bytes());
        if actual_total != expected_total_digest {
            return Err(internal_not_committed(
                "corrupt_s3_total_digest",
                format!(
                    "expected total digest {}, assembled {}",
                    expected_total_digest.to_hex(),
                    actual_total.to_hex()
                ),
            ));
        }

        Ok(S3BlobReadOutcome::Bytes(assembled))
    }

    /// Reads all ordered `S3ManifestPart`s, verifies each chunk + total raw length + total `BLAKE3`.
    pub async fn read_verified_chunked(
        &self,
        expected_total_digest: ContentDigest,
        expected_total_raw_size: u64,
        parts: &[S3ManifestPart],
    ) -> Result<Vec<u8>, PortError> {
        match self
            .read_verified_chunked_or_missing(expected_total_digest, expected_total_raw_size, parts)
            .await?
        {
            S3BlobReadOutcome::Bytes(bytes) => Ok(bytes),
            S3BlobReadOutcome::MissingOrRetired { code, detail } => {
                Err(internal_not_committed(code, detail))
            }
        }
    }

    /// Executes durable retirement & fencing on a single registered `S3ChunkedV1` part key.
    pub async fn execute_target_retirement(
        &self,
        store: &CanonicalStore,
        scope: &HistoryScope,
        active_epoch: LeaseEpoch,
        retirement_id: &str,
        target: &RetirementTargetRow,
        marker: &TerminalMarkerMeta,
    ) -> Result<(), PortError> {
        if !super::valid_publication(&target.publication_id)
            || marker.space_id != scope.space_id.as_str()
            || marker.publication_id != target.publication_id
            || marker.part_index != target.part_index
            || target.physical_key
                != super::s3_part_key(
                    self.application_prefix(),
                    &scope.space_id,
                    &target.publication_id,
                    target.part_index,
                )
        {
            return Err(internal_not_committed(
                "s3_invalid_cas_key",
                "retirement key or marker does not match the registered part",
            ));
        }

        // Re-verify Space epoch & zero backup holds before issuing S3 retirement I/O.
        let scope_pre = scope.clone();
        let inner_pre = Arc::clone(&store.inner);
        let private_upload = retirement_id == target.publication_id;
        let reason = marker.reason;
        store
            .with_read_tx(|tx| {
                Box::pin(async move {
                    inner_pre.check_writer_epoch(&scope_pre.space_id, active_epoch)?;
                    let rec = crate::runtime::load_space_record(tx, &scope_pre.space_id).await?;
                    rec.scope.check(&scope_pre)?;
                    if rec.active_epoch != active_epoch {
                        return Err(
                            DomainError::validation(ValidationReason::InvalidAuthority).into()
                        );
                    }
                    if !private_upload {
                        ensure_no_backup_holds_tx(tx, &scope_pre.space_id, reason).await?;
                    }
                    Ok(())
                })
            })
            .await?;

        match self.bucket_mode {
            S3BucketMode::NeverVersioned => {
                let marker_resp = self
                    .put_terminal_marker(&target.physical_key, marker)
                    .await?;
                if marker_resp.has_versioning_headers() {
                    return Err(internal_not_committed(
                        "s3_bucket_mode_drift",
                        "versioned marker on a NeverVersioned bucket",
                    ));
                }
                // Verify origin GET returns the unversioned terminal marker
                // (never data bytes, 404, or versioned headers).
                let head_resp = self.get_object(&target.physical_key, None).await?;
                if head_resp.has_versioning_headers() {
                    return Err(internal_not_committed(
                        "s3_bucket_mode_drift",
                        "versioned object header observed on a NeverVersioned bucket",
                    ));
                }
                let head_bytes = head_resp.into_object_bytes(&target.physical_key)?;
                if !marker.fences_same_part(&head_bytes)? {
                    return Err(unavailable_retryable(
                        "s3_marker_verify_failed",
                        "origin GET after marker overwrite did not return terminal marker",
                        Duration::from_millis(50),
                    ));
                }

                self.verify_runtime_bucket_mode().await?;
                let scope_done = scope.clone();
                let ret_done = retirement_id.to_owned();
                let pub_done = target.publication_id.clone();
                let part_idx = target.part_index;
                let inner_done = Arc::clone(&store.inner);
                store
                    .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
                        Box::pin(async move {
                            lock_and_check_space_tx(&inner_done, tx, &scope_done, active_epoch)
                                .await?;
                            mark_retirement_target_completed_tx(
                                tx,
                                &scope_done.space_id,
                                &ret_done,
                                &pub_done,
                                part_idx,
                            )
                            .await
                        })
                    })
                    .await
            }
            S3BucketMode::Enabled => {
                // A failed DELETE or a lost marker PUT reply can leave the fence
                // in place, even before its journal entry has committed.
                let current = self.get_object(&target.physical_key, None).await?;
                let needs_marker = if current.status == 404 {
                    true
                } else {
                    let body = current.into_object_bytes(&target.physical_key)?;
                    !marker.fences_same_part(&body)?
                };
                if needs_marker {
                    self.put_terminal_marker(&target.physical_key, marker)
                        .await?;
                }

                // Identify the exact data versions and verify the fence before deletion.
                let versions = self.list_exact_key_versions(&target.physical_key).await?;
                let mut data_vids = Vec::new();
                let mut fenced = false;
                for entry in &versions {
                    if entry.version_id.is_empty() || entry.version_id == "null" {
                        return Err(internal_not_committed(
                            "s3_bucket_mode_drift",
                            format!(
                                "null S3 versionId on Enabled bucket key '{}' indicates unsupported live versioning transition",
                                target.physical_key
                            ),
                        ));
                    }
                    if entry.is_delete_marker {
                        return Err(internal_not_committed(
                            "s3_unexpected_delete_marker",
                            format!(
                                "unexpected S3 DeleteMarker '{}' on CAS key '{}'",
                                entry.version_id, target.physical_key
                            ),
                        ));
                    }
                    let response = self
                        .get_object(&target.physical_key, Some(&entry.version_id))
                        .await?;
                    // A peer can journal and delete this version between LIST and GET.
                    // Confirm its absence before saving the deletion plan.
                    if response.status == 404
                        && !self
                            .list_exact_key_versions(&target.physical_key)
                            .await?
                            .iter()
                            .any(|v| v.version_id == entry.version_id)
                    {
                        continue;
                    }
                    let body = response.into_object_bytes(&target.physical_key)?;
                    if marker.fences_same_part(&body)? {
                        fenced |= entry.is_latest;
                    } else if !data_vids.contains(&entry.version_id) {
                        data_vids.push(entry.version_id.clone());
                    }
                }
                if !fenced {
                    return Err(unavailable_retryable(
                        "s3_marker_verify_failed",
                        "expected a terminal marker at the latest S3 version",
                        Duration::from_millis(50),
                    ));
                }
                if let Some(recorded) = &target.data_version_ids
                    && data_vids.iter().any(|id| !recorded.contains(id))
                {
                    return Err(internal_not_committed(
                        "s3_retirement_plan_changed",
                        "unregistered data version appeared after fencing",
                    ));
                }

                // Step 3: Persist exact data versionIds durably before issuing any exact-version DELETE.
                {
                    let scope_save = scope.clone();
                    let ret_save = retirement_id.to_owned();
                    let pub_save = target.publication_id.clone();
                    let part_idx = target.part_index;
                    let vids_save = data_vids.clone();
                    let inner_save = Arc::clone(&store.inner);
                    store
                        .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
                            Box::pin(async move {
                                lock_and_check_space_tx(&inner_save, tx, &scope_save, active_epoch)
                                    .await?;
                                persist_s3_target_version_ids_tx(
                                    tx,
                                    &scope_save.space_id,
                                    &ret_save,
                                    &pub_save,
                                    part_idx,
                                    &vids_save,
                                )
                                .await
                            })
                        })
                        .await?;
                }

                // Step 4: Delete ONLY exact non-marker data versionIds (never marker versions, never unversioned DELETE).
                for vid in &data_vids {
                    self.delete_exact_version(&target.physical_key, vid).await?;
                }

                // Step 5: Re-list and verify current marker is latest AND zero non-marker data versions remain.
                let post_versions = self.list_exact_key_versions(&target.physical_key).await?;
                if post_versions.is_empty() {
                    return Err(unavailable_retryable(
                        "s3_retirement_missing_marker",
                        "no versions found after S3 retirement; terminal marker must remain",
                        Duration::from_millis(50),
                    ));
                }
                let mut saw_latest_marker = false;
                for entry in &post_versions {
                    if entry.is_delete_marker {
                        return Err(internal_not_committed(
                            "s3_post_retire_delete_marker",
                            format!("DeleteMarker found on '{}'", target.physical_key),
                        ));
                    }
                    if entry.version_id.is_empty() || entry.version_id == "null" {
                        return Err(internal_not_committed(
                            "s3_bucket_mode_drift",
                            format!(
                                "null/unversioned object version found on '{}'; v1.0 bucket versioning mode is immutable",
                                target.physical_key
                            ),
                        ));
                    }
                    let body = self
                        .get_object(&target.physical_key, Some(&entry.version_id))
                        .await?
                        .into_object_bytes(&target.physical_key)?;
                    if !marker.fences_same_part(&body)? {
                        return Err(unavailable_retryable(
                            "s3_data_version_survived_delete",
                            format!(
                                "non-marker data version '{}' still present on '{}'",
                                entry.version_id, target.physical_key
                            ),
                            Duration::from_millis(50),
                        ));
                    }
                    if entry.is_latest {
                        saw_latest_marker = true;
                    }
                }
                if !saw_latest_marker {
                    return Err(unavailable_retryable(
                        "s3_latest_version_not_marker",
                        "latest version on retired S3 key is not a verified terminal marker",
                        Duration::from_millis(50),
                    ));
                }

                self.verify_runtime_bucket_mode().await?;
                let scope_done = scope.clone();
                let ret_done = retirement_id.to_owned();
                let pub_done = target.publication_id.clone();
                let part_idx = target.part_index;
                let inner_done = Arc::clone(&store.inner);
                store
                    .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
                        Box::pin(async move {
                            lock_and_check_space_tx(&inner_done, tx, &scope_done, active_epoch)
                                .await?;
                            mark_retirement_target_completed_tx(
                                tx,
                                &scope_done.space_id,
                                &ret_done,
                                &pub_done,
                                part_idx,
                            )
                            .await
                        })
                    })
                    .await
            }
        }
    }

    async fn put_terminal_marker(
        &self,
        physical_key: &str,
        marker: &TerminalMarkerMeta,
    ) -> Result<S3RawResponse, PortError> {
        let resp = self
            .transport
            .send(S3RawRequest {
                method: Method::PUT,
                key: Some(physical_key.to_owned()),
                query: Vec::new(),
                headers: vec![(
                    "content-type".to_owned(),
                    "application/octet-stream".to_owned(),
                )],
                body: marker.encode()?.into(),
            })
            .await?;

        if resp.status != 200 && resp.status != 201 {
            return Err(unavailable_retryable(
                "s3_put_terminal_marker_failed",
                format!("terminal marker PUT returned HTTP {}", resp.status),
                Duration::from_millis(50),
            ));
        }
        Ok(resp)
    }

    async fn get_object(
        &self,
        physical_key: &str,
        version_id: Option<&str>,
    ) -> Result<S3RawResponse, PortError> {
        let mut query = Vec::new();
        if let Some(vid) = version_id {
            if vid.is_empty() || vid == "null" {
                return Err(internal_not_committed(
                    "s3_bucket_mode_drift",
                    format!(
                        "refusing S3 GetObject with null/empty versionId on '{physical_key}'; v1.0 bucket versioning mode is immutable"
                    ),
                ));
            }
            query.push(("versionId".to_owned(), vid.to_owned()));
        }
        let resp = self
            .request_bounded(
                S3RawRequest {
                    method: Method::GET,
                    key: Some(physical_key.to_owned()),
                    query,
                    headers: Vec::new(),
                    body: Bytes::new(),
                },
                super::S3_MAX_COMPRESSED_PART_BYTES,
            )
            .await?;
        if let Some(expected_vid) = version_id
            && resp.status == 200
            && resp.version_id().as_deref() != Some(expected_vid)
        {
            return Err(internal_not_committed(
                "s3_version_id_mismatch",
                format!(
                    "S3 GetObject for '{physical_key}' requested versionId '{expected_vid}' but observed {:?}",
                    resp.headers.get("x-amz-version-id")
                ),
            ));
        }
        Ok(resp)
    }

    async fn delete_exact_version(
        &self,
        physical_key: &str,
        version_id: &str,
    ) -> Result<(), PortError> {
        if version_id.is_empty() || version_id == "null" {
            return Err(internal_not_committed(
                "s3_invalid_exact_version_delete",
                "refusing S3 DeleteObject without a real versionId",
            ));
        }
        let resp = self
            .transport
            .send(S3RawRequest {
                method: Method::DELETE,
                key: Some(physical_key.to_owned()),
                query: vec![("versionId".to_owned(), version_id.to_owned())],
                headers: Vec::new(),
                body: Bytes::new(),
            })
            .await?;

        if resp.status != 200 && resp.status != 204 && resp.status != 404 {
            return Err(unavailable_retryable(
                "s3_delete_version_failed",
                format!(
                    "S3 DELETE versionId='{}' returned HTTP {}",
                    version_id, resp.status
                ),
                Duration::from_millis(50),
            ));
        }
        Ok(())
    }

    pub async fn list_exact_key_versions(
        &self,
        physical_key: &str,
    ) -> Result<Vec<S3ObjectVersionEntry>, PortError> {
        const MAX_LIST_VERSIONS_PAGES: usize = 1_024;
        const MAX_LIST_VERSIONS_ENTRIES: usize = 100_000;
        self.list_exact_key_versions_bounded(
            physical_key,
            MAX_LIST_VERSIONS_PAGES,
            MAX_LIST_VERSIONS_ENTRIES,
        )
        .await
    }

    async fn list_exact_key_versions_bounded(
        &self,
        physical_key: &str,
        max_pages: usize,
        max_entries: usize,
    ) -> Result<Vec<S3ObjectVersionEntry>, PortError> {
        const MAX_LIST_VERSIONS_XML_BYTES: usize = 4 * 1024 * 1024;

        let mut all = Vec::new();
        let mut key_marker: Option<String> = None;
        let mut version_id_marker: Option<String> = None;
        let mut seen_cursors: std::collections::HashSet<(String, Option<String>)> =
            std::collections::HashSet::new();
        let mut pages = 0usize;

        loop {
            if pages >= max_pages {
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
            pages += 1;
            let mut query = vec![
                ("versions".to_owned(), String::new()),
                ("prefix".to_owned(), physical_key.to_owned()),
            ];
            if let Some(km) = &key_marker {
                query.push(("key-marker".to_owned(), km.clone()));
            }
            if let Some(vm) = &version_id_marker {
                query.push(("version-id-marker".to_owned(), vm.clone()));
            }

            let resp = self
                .transport
                .send_bounded(
                    S3RawRequest {
                        method: Method::GET,
                        key: None,
                        query,
                        headers: Vec::new(),
                        body: Bytes::new(),
                    },
                    MAX_LIST_VERSIONS_XML_BYTES,
                )
                .await?;

            if resp.status != 200 {
                return Err(unavailable_retryable(
                    "s3_list_versions_failed",
                    format!("ListObjectVersions returned HTTP {}", resp.status),
                    Duration::from_millis(50),
                ));
            }

            let page = parse_list_object_versions_xml(response_xml(&resp)?)?;
            if page.prefix.as_deref() != Some(physical_key) {
                return Err(invalid_s3_xml());
            }

            for entry in page.entries {
                if !entry.key.starts_with(physical_key) {
                    return Err(invalid_s3_xml());
                }
                if entry.key == physical_key {
                    if all.len() >= max_entries {
                        return Err(
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        );
                    }
                    all.push(entry);
                }
            }

            if page.is_truncated {
                let next_km = page.next_key_marker.ok_or_else(invalid_s3_xml)?;
                if !seen_cursors.insert((next_km.clone(), page.next_version_id_marker.clone())) {
                    return Err(invalid_s3_xml());
                }
                key_marker = Some(next_km);
                version_id_marker = page.next_version_id_marker;
            } else {
                break;
            }
        }

        Ok(all)
    }

    fn ensure_valid_cas_key(&self, key: &str) -> Result<(), PortError> {
        let expected_start = format!("{}spaces/", self.normalized_prefix);
        if !key.starts_with(&expected_start) || !key.contains("/cas-v1/") {
            return Err(internal_not_committed(
                "s3_invalid_cas_key",
                format!("key '{key}' outside dedicated CAS prefix '{expected_start}'"),
            ));
        }
        Ok(())
    }
}

/// Helper to create a bucket and optionally set its versioning status (`Enabled` or `Suspended`)
/// against a test fixture or disposable live acceptance bucket.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub async fn admin_ensure_bucket(
    config: &S3Config,
    versioning_xml_status: Option<&str>,
) -> Result<(), PortError> {
    let transport = ReqwestS3Transport::new(config)?;
    let create_resp = transport
        .send(S3RawRequest {
            method: Method::PUT,
            key: None,
            query: Vec::new(),
            headers: Vec::new(),
            body: Bytes::new(),
        })
        .await?;

    // 200 OK or 409 BucketAlreadyOwnedByYou / BucketAlreadyExists
    if create_resp.status != 200 && create_resp.status != 201 && create_resp.status != 409 {
        return Err(internal_not_committed(
            "s3_admin_create_bucket",
            format!("CreateBucket returned HTTP {}", create_resp.status),
        ));
    }

    if let Some(status) = versioning_xml_status {
        admin_set_bucket_versioning(config, status).await?;
    }
    Ok(())
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub async fn admin_set_bucket_versioning(config: &S3Config, status: &str) -> Result<(), PortError> {
    let transport = ReqwestS3Transport::new(config)?;
    let xml = format!(
        "<VersioningConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Status>{status}</Status></VersioningConfiguration>"
    );
    let resp = transport
        .send(S3RawRequest {
            method: Method::PUT,
            key: None,
            query: vec![("versioning".to_owned(), String::new())],
            headers: vec![("content-type".to_owned(), "application/xml".to_owned())],
            body: Bytes::from(xml),
        })
        .await?;
    if resp.status != 200 && resp.status != 204 {
        return Err(internal_not_committed(
            "s3_admin_put_versioning",
            format!("PutBucketVersioning returned HTTP {}", resp.status),
        ));
    }
    Ok(())
}

/// Durable, non-secret identity used by the Cloud restore readiness gate.
pub fn namespace_fingerprint(
    config: &S3Config,
) -> Result<notarium_core::ids::ContentDigest, PortError> {
    let prefix = normalize_app_prefix(&config.application_prefix)?;
    let identity = format!(
        "{}\n{}\n{}\n{}",
        config.endpoint,
        config.region,
        config.bucket,
        prefix.trim_end_matches('/')
    );
    Ok(notarium_core::ids::ContentDigest::from_bytes(
        *blake3::hash(identity.as_bytes()).as_bytes(),
    ))
}

fn normalize_app_prefix(raw: &str) -> Result<String, PortError> {
    let trimmed = raw.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains("..") || trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
    }
    Ok(format!("{trimmed}/"))
}

pub async fn resolve_bucket_mode(
    transport: &dyn S3Transport,
    policy: S3BucketModePolicy,
) -> Result<S3BucketMode, PortError> {
    let resp = transport
        .send(S3RawRequest {
            method: Method::GET,
            key: None,
            query: vec![("versioning".to_owned(), String::new())],
            headers: Vec::new(),
            body: Bytes::new(),
        })
        .await?;

    match resp.status {
        200 => {
            let status_opt = parse_bucket_versioning_xml(response_xml(&resp)?)?;
            match status_opt.as_deref() {
                None => match policy {
                    S3BucketModePolicy::DetectFromBucket
                    | S3BucketModePolicy::ExplicitNeverVersioned => {
                        Ok(S3BucketMode::NeverVersioned)
                    }
                    S3BucketModePolicy::RequireEnabled => {
                        Err(DomainError::validation(ValidationReason::InvalidState).into())
                    }
                },
                Some("Enabled") => match policy {
                    S3BucketModePolicy::DetectFromBucket | S3BucketModePolicy::RequireEnabled => {
                        Ok(S3BucketMode::Enabled)
                    }
                    S3BucketModePolicy::ExplicitNeverVersioned => Err(internal_not_committed(
                        "s3_explicit_never_versioned_mismatch",
                        "bucket has versioning Enabled while policy requires ExplicitNeverVersioned",
                    )),
                },
                Some("Suspended") => {
                    Err(DomainError::validation(ValidationReason::InvalidState).into())
                }
                Some(other) => Err(internal_not_committed(
                    "s3_unknown_versioning_status",
                    format!("unknown GetBucketVersioning status '{other}'"),
                )),
            }
        }
        403 => {
            // Permission denied is NEVER treated as versionless, even under ExplicitNeverVersioned!
            Err(DomainError::validation(ValidationReason::InvalidAuthority).into())
        }
        400 | 501 => match policy {
            S3BucketModePolicy::ExplicitNeverVersioned => Ok(S3BucketMode::NeverVersioned),
            S3BucketModePolicy::DetectFromBucket | S3BucketModePolicy::RequireEnabled => {
                Err(internal_not_committed(
                    "s3_get_bucket_versioning_unsupported",
                    format!(
                        "GetBucketVersioning returned HTTP {}; use ExplicitNeverVersioned only for verified versionless endpoints",
                        resp.status
                    ),
                ))
            }
        },
        other => Err(unavailable_retryable(
            "s3_get_bucket_versioning_http",
            format!("GetBucketVersioning returned HTTP {other}"),
            Duration::from_millis(50),
        )),
    }
}

/// Verify the current keys and, in a versioned bucket, the full history
/// before reserving a restore namespace. No conformance writes are allowed yet.
pub async fn require_empty_prefix(
    transport: &dyn S3Transport,
    policy: S3BucketModePolicy,
    prefix: &str,
) -> Result<(), PortError> {
    let list = |query| {
        transport.send_bounded(
            S3RawRequest {
                method: Method::GET,
                key: None,
                query: vec![
                    query,
                    ("max-keys".into(), "1".into()),
                    ("prefix".into(), prefix.to_owned()),
                ],
                headers: Vec::new(),
                body: Bytes::new(),
            },
            64 * 1024,
        )
    };
    let objects = list(("list-type".into(), "2".into()))
        .await?
        .check_available()?;
    if objects.status != 200 || !empty_object_listing(response_xml(&objects)?, prefix)? {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if resolve_bucket_mode(transport, policy).await? == S3BucketMode::Enabled {
        let versions = list(("versions".into(), String::new()))
            .await?
            .check_available()?;
        if versions.status != 200 {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let page = parse_list_object_versions_xml(response_xml(&versions)?)?;
        if page.prefix.as_deref() != Some(prefix) || page.is_truncated || !page.entries.is_empty() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
    }
    Ok(())
}

// HTTP 200 can still carry an incomplete XML response. It proves neither
// emptiness nor successful retirement and must leave the GC retry pending.
fn invalid_s3_xml() -> PortError {
    unavailable_retryable(
        "s3_invalid_xml",
        "invalid or incomplete S3 response",
        Duration::from_millis(50),
    )
}

fn response_xml(response: &S3RawResponse) -> Result<&str, PortError> {
    std::str::from_utf8(&response.body).map_err(|_| invalid_s3_xml())
}

fn read_xml_fields(
    reader: &mut Reader<&[u8]>,
    mut visit: impl FnMut(&mut Reader<&[u8]>, QName<'_>) -> Result<(), PortError>,
) -> Result<(), PortError> {
    loop {
        match reader.read_event().map_err(|_| invalid_s3_xml())? {
            Event::Start(e) => visit(reader, e.name())?,
            Event::End(_) => return Ok(()),
            Event::Text(e) if e.iter().all(u8::is_ascii_whitespace) => {}
            Event::Comment(_) | Event::PI(_) => {}
            _ => return Err(invalid_s3_xml()),
        }
    }
}

fn read_s3_document(
    xml: &str,
    root: &[u8],
    mut visit: impl FnMut(&mut Reader<&[u8]>, QName<'_>) -> Result<(), PortError>,
) -> Result<(), PortError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;
    let mut declared = false;
    let mut complete = false;
    loop {
        match reader.read_event().map_err(|_| invalid_s3_xml())? {
            Event::Decl(_) if !declared && !complete => declared = true,
            Event::Start(e) if !complete && e.local_name().as_ref() == root => {
                read_xml_fields(&mut reader, &mut visit)?;
                complete = true;
            }
            Event::Text(e) if e.iter().all(u8::is_ascii_whitespace) => {}
            Event::Comment(_) | Event::PI(_) => {}
            Event::Eof if complete => return Ok(()),
            _ => return Err(invalid_s3_xml()),
        }
    }
}

fn read_scalar(
    reader: &mut Reader<&[u8]>,
    tag: QName<'_>,
    field: &mut Option<String>,
) -> Result<(), PortError> {
    // References split text events. Decode once, preserving spaces in keys and IDs.
    let raw = reader.read_text(tag).map_err(|_| invalid_s3_xml())?;
    if field.is_some() || raw.contains('<') {
        return Err(invalid_s3_xml());
    }
    *field = Some(
        quick_xml::escape::unescape(&raw)
            .map_err(|_| invalid_s3_xml())?
            .into_owned(),
    );
    Ok(())
}

fn parse_bool(field: Option<String>) -> Result<bool, PortError> {
    field
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(invalid_s3_xml)
}

fn parse_bucket_versioning_xml(xml: &str) -> Result<Option<String>, PortError> {
    let mut status = None;
    let mut mfa_delete = None;
    read_s3_document(xml, b"VersioningConfiguration", |reader, tag| {
        let field = match tag.local_name().as_ref() {
            b"Status" => &mut status,
            b"MFADelete" | b"MfaDelete" => &mut mfa_delete,
            _ => return Err(invalid_s3_xml()),
        };
        read_scalar(reader, tag, field)
    })?;
    if status.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err(invalid_s3_xml());
    }
    Ok(status.map(|s| s.trim().to_owned()))
}

fn empty_object_listing(xml: &str, prefix: &str) -> Result<bool, PortError> {
    let mut listed = None;
    let mut count = None;
    let mut truncated = None;
    let mut next = None;
    read_s3_document(xml, b"ListBucketResult", |reader, tag| {
        let mut ignored = None;
        let field = match tag.local_name().as_ref() {
            b"Prefix" => &mut listed,
            b"KeyCount" => &mut count,
            b"IsTruncated" => &mut truncated,
            b"NextContinuationToken" => &mut next,
            b"Contents" | b"CommonPrefixes" => {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            b"Name" | b"MaxKeys" | b"Delimiter" | b"EncodingType" | b"StartAfter"
            | b"ContinuationToken" => &mut ignored,
            _ => return Err(invalid_s3_xml()),
        };
        read_scalar(reader, tag, field)
    })?;
    let truncated = parse_bool(truncated)?;
    Ok(listed.as_deref() == Some(prefix)
        && count.as_deref() == Some("0")
        && !truncated
        && next.is_none_or(|s| s.is_empty()))
}

struct ParsedVersionsPage {
    prefix: Option<String>,
    is_truncated: bool,
    next_key_marker: Option<String>,
    next_version_id_marker: Option<String>,
    entries: Vec<S3ObjectVersionEntry>,
}

fn parse_list_object_versions_xml(xml: &str) -> Result<ParsedVersionsPage, PortError> {
    let mut prefix = None;
    let mut is_truncated = None;
    let mut next_key_marker = None;
    let mut next_version_id_marker = None;
    let mut entries = Vec::new();
    read_s3_document(xml, b"ListVersionsResult", |reader, tag| {
        let mut ignored = None;
        let field = match tag.local_name().as_ref() {
            b"Version" | b"DeleteMarker" => {
                let mut key = None;
                let mut version_id = None;
                let mut latest = None;
                read_xml_fields(reader, |reader, tag| {
                    let field = match tag.local_name().as_ref() {
                        b"Key" => &mut key,
                        b"VersionId" => &mut version_id,
                        b"IsLatest" => &mut latest,
                        _ => {
                            reader.read_to_end(tag).map_err(|_| invalid_s3_xml())?;
                            return Ok(());
                        }
                    };
                    read_scalar(reader, tag, field)
                })?;
                entries.push(S3ObjectVersionEntry {
                    key: key.filter(|s| !s.is_empty()).ok_or_else(invalid_s3_xml)?,
                    version_id: version_id
                        .filter(|s| !s.is_empty())
                        .ok_or_else(invalid_s3_xml)?,
                    is_latest: parse_bool(latest)?,
                    is_delete_marker: tag.local_name().as_ref() == b"DeleteMarker",
                });
                return Ok(());
            }
            b"Prefix" => &mut prefix,
            b"IsTruncated" => &mut is_truncated,
            b"NextKeyMarker" => &mut next_key_marker,
            b"NextVersionIdMarker" => &mut next_version_id_marker,
            b"Name" | b"MaxKeys" | b"Delimiter" | b"EncodingType" | b"KeyMarker"
            | b"VersionIdMarker" => &mut ignored,
            _ => return Err(invalid_s3_xml()),
        };
        read_scalar(reader, tag, field)
    })?;
    let is_truncated = parse_bool(is_truncated)?;
    let next_key_marker = next_key_marker.filter(|s| !s.is_empty());
    let next_version_id_marker = next_version_id_marker.filter(|s| !s.is_empty());
    if !is_truncated && (next_key_marker.is_some() || next_version_id_marker.is_some()) {
        return Err(invalid_s3_xml());
    }
    Ok(ParsedVersionsPage {
        prefix,
        is_truncated,
        next_key_marker,
        next_version_id_marker,
        entries,
    })
}

fn format_amz_date(now: OffsetDateTime) -> Result<String, PortError> {
    let fmt = format_description!("[year][month][day]T[hour][minute][second]Z");
    now.format(&fmt)
        .map_err(|err| internal_not_committed("s3_format_amz_date", err.to_string()))
}

fn encode_uri_path_segments(segments: &[&str]) -> String {
    if segments.is_empty() {
        return "/".to_owned();
    }
    let mut out = String::new();
    for seg in segments {
        out.push('/');
        out.push_str(&utf8_percent_encode(seg, SIGV4_PATH_SEGMENT_ENCODE_SET).to_string());
    }
    out
}

pub(crate) fn encode_canonical_query(query: &[(String, String)]) -> String {
    if query.is_empty() {
        return String::new();
    }
    let mut encoded_pairs: Vec<(String, String)> = query
        .iter()
        .map(|(k, v)| {
            (
                utf8_percent_encode(k, SIGV4_QUERY_ENCODE_SET).to_string(),
                utf8_percent_encode(v, SIGV4_QUERY_ENCODE_SET).to_string(),
            )
        })
        .collect();
    encoded_pairs.sort();
    encoded_pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn build_target_url_and_host(
    base_url: &Url,
    bucket: &str,
    addressing: S3AddressingStyle,
    key: Option<&str>,
    query: &[(String, String)],
) -> Result<(Url, String, String), PortError> {
    let raw_host = base_url.host_str().ok_or_else(|| {
        internal_not_committed("s3_endpoint_missing_host", "endpoint URL missing host")
    })?;
    let port_suffix = match base_url.port() {
        Some(p) => format!(":{p}"),
        None => String::new(),
    };

    let base_prefix_segs: Vec<&str> = base_url
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    let mut path_segs: Vec<&str> = base_prefix_segs;
    let host_header = match addressing {
        S3AddressingStyle::PathStyle => {
            path_segs.push(bucket);
            format!("{raw_host}{port_suffix}")
        }
        S3AddressingStyle::VirtualHosted => {
            format!("{bucket}.{raw_host}{port_suffix}")
        }
    };

    if let Some(k) = key {
        for seg in k.split('/') {
            path_segs.push(seg);
        }
    }

    let canonical_uri = encode_uri_path_segments(&path_segs);
    let canonical_query = encode_canonical_query(query);

    let target_host_url = match addressing {
        S3AddressingStyle::PathStyle => {
            format!("{}://{}{}", base_url.scheme(), host_header, canonical_uri)
        }
        S3AddressingStyle::VirtualHosted => {
            format!("{}://{}{}", base_url.scheme(), host_header, canonical_uri)
        }
    };
    let full_url_str = if canonical_query.is_empty() {
        target_host_url
    } else {
        format!("{target_host_url}?{canonical_query}")
    };

    let parsed = Url::parse(&full_url_str)
        .map_err(|err| internal_not_committed("s3_construct_request_url", err.to_string()))?;

    Ok((parsed, host_header, canonical_uri))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_sigv4_authorization(
    method: &str,
    canonical_uri: &str,
    canonical_query: &str,
    headers: &BTreeMap<String, String>,
    payload_sha256_hex: &str,
    amz_date: &str,
    date_stamp: &str,
    region: &str,
    credentials: &S3Credentials,
) -> Result<String, PortError> {
    let mut canonical_headers = String::new();
    let mut signed_names = Vec::with_capacity(headers.len());
    for (k, v) in headers {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v.trim());
        canonical_headers.push('\n');
        signed_names.push(k.as_str());
    }
    let signed_headers = signed_names.join(";");

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_sha256_hex}"
    );
    let canonical_request_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));

    let credential_scope = format!("{date_stamp}/{region}/s3/aws4_request");
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let k_secret = format!("AWS4{}", credentials.secret_access_key);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes())?;
    let k_region = hmac_sha256(&k_date, region.as_bytes())?;
    let k_service = hmac_sha256(&k_region, b"s3")?;
    let k_signing = hmac_sha256(&k_service, b"aws4_request")?;
    let sig_bytes = hmac_sha256(&k_signing, string_to_sign.as_bytes())?;
    let signature = hex::encode(sig_bytes);

    Ok(format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        credentials.access_key_id
    ))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<[u8; 32], PortError> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|err| internal_not_committed("sigv4_hmac_key", err.to_string()))?;
    mac.update(data);
    let out = mac.finalize().into_bytes();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    Ok(arr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_store(listener: &tokio::net::TcpListener, budget_ms: u64) -> S3BlobStore {
        let config = S3Config {
            endpoint: format!("http://{}", listener.local_addr().unwrap()),
            region: "test-region".into(),
            bucket: "probe-test".into(),
            application_prefix: "app".into(),
            addressing: S3AddressingStyle::PathStyle,
            credentials: S3Credentials {
                access_key_id: "test-key".into(),
                secret_access_key: "test-secret".into(),
                session_token: None,
            },
            custom_ca_pem: None,
            unix_socket: None,
            bucket_mode_policy: S3BucketModePolicy::DetectFromBucket,
            request_timeout: Duration::from_millis(budget_ms),
        };
        let transport = Arc::new(ReqwestS3Transport::new(&config).unwrap());
        S3BlobStore {
            config,
            normalized_prefix: "app/".into(),
            bucket_mode: S3BucketMode::NeverVersioned,
            transport,
        }
    }

    #[tokio::test]
    async fn import_reconciliation_uses_a_slot_only_after_the_origin_get() {
        use crate::{
            blobs::{BlobCodecTag, PreparedBlobSource},
            runtime::IMPORT_BLOCKING,
        };

        #[derive(Debug)]
        struct Origin(std::sync::Mutex<Option<Bytes>>);
        impl S3Transport for Origin {
            fn send<'a>(
                &'a self,
                req: S3RawRequest,
            ) -> BoxFuture<'a, Result<S3RawResponse, PortError>> {
                Box::pin(async move {
                    let (status, body) = if req.method == Method::PUT {
                        (412, Bytes::new())
                    } else {
                        assert_eq!(req.method, Method::GET);
                        (200, self.0.lock().unwrap().take().unwrap())
                    };
                    Ok(S3RawResponse {
                        status,
                        body,
                        headers: BTreeMap::new(),
                    })
                })
            }
        }

        let blob = PreparedBlobSource::prepare(&vec![1; 64 * 1024 + 1], BlobCodecTag::S3ChunkedV1)
            .unwrap();
        let part = &blob.s3_parts[0];
        let origin = Arc::new(Origin(std::sync::Mutex::new(Some(Bytes::copy_from_slice(
            &part.compressed,
        )))));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let mut store = http_store(&listener, 5_000);
        store.transport = origin.clone();
        let pool = Arc::new(tokio::sync::Semaphore::new(1));
        let occupied = pool.try_acquire().unwrap();
        let reconcile = IMPORT_BLOCKING.scope(
            pool.clone(),
            store.put_part_if_absent_or_reconcile("app/spaces/sp_1/cas-v1/pub_1/0", part),
        );
        tokio::pin!(reconcile);
        assert!(futures_util::poll!(&mut reconcile).is_pending());
        assert!(
            origin.0.lock().unwrap().is_none(),
            "GET must not wait for a slot"
        );
        drop(occupied);
        assert!(
            pool.try_acquire().is_err(),
            "decode must be queued for the slot"
        );
        assert_eq!(reconcile.await.unwrap(), None);
        assert_eq!(pool.available_permits(), 1);
    }

    #[tokio::test]
    async fn bounded_part_get_retains_only_the_requested_frame() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let size = crate::blobs::S3_MAX_RAW_CHUNK_BYTES + 1;
        for with_length in [true, false] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let store = http_store(&listener, 5_000);
            let serve = async {
                let mut socket = BufReader::new(listener.accept().await.unwrap().0);
                let mut line = String::new();
                while socket.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let mut header = "HTTP/1.1 200 OK\r\nConnection: close\r\n".to_owned();
                if with_length {
                    header.push_str(&format!("Content-Length: {size}\r\n"));
                }
                header.push_str("\r\n");
                socket.get_mut().write_all(header.as_bytes()).await.unwrap();
                let chunk = [1; 16 * 1024];
                for pos in (0..size).step_by(chunk.len()) {
                    socket
                        .get_mut()
                        .write_all(&chunk[..(size - pos).min(chunk.len())])
                        .await
                        .unwrap();
                }
            };
            let request = S3RawRequest {
                method: Method::GET,
                key: Some("app/spaces/sp_1/cas-v1/pub_1/0".into()),
                query: Vec::new(),
                headers: Vec::new(),
                body: Bytes::new(),
            };
            let ((), response) = tokio::time::timeout(Duration::from_secs(8), async {
                tokio::join!(serve, store.request_bounded(request, size))
            })
            .await
            .unwrap();
            let body = response.unwrap().body;
            assert_eq!(body.len(), size);
            let allocation = body.try_into_mut().unwrap();
            assert_eq!(allocation.capacity(), size);
        }
    }

    #[tokio::test]
    async fn bounded_part_get_classifies_status_before_payload_size() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        for status in [503, 429, 404, 200] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let store = http_store(&listener, 2_000);
            let request = S3RawRequest {
                method: Method::GET,
                key: Some("app/spaces/sp_1/cas-v1/pub_1/0".into()),
                query: Vec::new(),
                headers: Vec::new(),
                body: Bytes::new(),
            };
            let serve = async {
                let mut socket = BufReader::new(listener.accept().await.unwrap().0);
                let mut line = String::new();
                while socket.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let reply = format!("HTTP/1.1 {status} status\r\nContent-Length: 5\r\n\r\nlarge");
                socket.get_mut().write_all(reply.as_bytes()).await.unwrap();
            };
            let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(serve, store.request_bounded(request, 1))
            })
            .await
            .expect("bounded GET should finish");
            match status {
                200 => assert_eq!(
                    result.unwrap_err(),
                    PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
                ),
                404 => assert_eq!(result.unwrap().status, 404),
                _ => assert!(
                    matches!(result, Err(PortError::Unavailable(f)) if matches!(f.retry(), RetryAdvice::After(_)))
                ),
            }
        }
    }

    #[tokio::test]
    async fn conformance_probe_retries_only_incomplete_reads_within_budget() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        const PAYLOAD: &str = "notarium-s3-conformance-probe-v1-a";
        const PARTIAL_OK: &str = "200 OK\r\nContent-Length: 99\r\n\r\npartial";
        const NOT_FOUND: &str = "404 Not Found\r\nContent-Length: 3\r\n\r\n404";
        const TRUNCATED_ERROR: &str = "503 Unavailable\r\nContent-Length: 99\r\n\r\npartial";
        const WRONG: &str = "200 OK\r\nContent-Length: 5\r\n\r\nwrong";
        let good = format!(
            "200 OK\r\nContent-Length: {}\r\n\r\n{PAYLOAD}",
            PAYLOAD.len()
        );
        for (reads, budget_ms, expected_error) in [
            (vec!["", &good], 2_000, None),
            (vec![PARTIAL_OK, &good], 2_000, None),
            (vec![NOT_FOUND], 2_000, Some("internal")),
            (vec![TRUNCATED_ERROR], 2_000, Some("internal")),
            (vec![WRONG], 2_000, Some("internal")),
            (vec!["", ""], 2_000, Some("unavailable")),
            (vec![""], 35, Some("unavailable")),
        ] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let store = http_store(&listener, budget_ms);
            let serve = async {
                let mut operations = vec![
                    ("PUT", "200 OK\r\nContent-Length: 0\r\n\r\n"),
                    (
                        "PUT",
                        "412 Precondition Failed\r\nContent-Length: 0\r\n\r\n",
                    ),
                ];
                operations.extend(reads.iter().map(|response| ("GET", *response)));
                operations.push(("DELETE", "204 No Content\r\nContent-Length: 0\r\n\r\n"));
                let mut key = None;
                for (index, (method, response)) in operations.into_iter().enumerate() {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut socket = BufReader::new(socket);
                    let mut line = String::new();
                    socket.read_line(&mut line).await.unwrap();
                    let mut request = line.split_ascii_whitespace();
                    assert_eq!(request.next(), Some(method));
                    let path = request.next().unwrap();
                    assert!(path.contains("/app/.notarium-conformance-probe/prb_"));
                    assert_eq!(key.get_or_insert_with(|| path.to_owned()).as_str(), path);
                    let mut length = 0;
                    let mut conditional = false;
                    loop {
                        line.clear();
                        socket.read_line(&mut line).await.unwrap();
                        if line == "\r\n" {
                            break;
                        }
                        let (name, value) = line.split_once(':').unwrap();
                        if name.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                        if name.eq_ignore_ascii_case("if-none-match") {
                            conditional = value.trim() == "*";
                        }
                    }
                    let mut body = vec![0; length];
                    socket.read_exact(&mut body).await.unwrap();
                    if method == "PUT" {
                        assert!(conditional);
                        assert_eq!(
                            body,
                            if index == 0 {
                                PAYLOAD.as_bytes()
                            } else {
                                b"notarium-s3-conformance-probe-v1-b"
                            }
                        );
                    }
                    // Empty wire response closes the socket after the server actually read the GET.
                    if !response.is_empty() {
                        socket
                            .get_mut()
                            .write_all(format!("HTTP/1.1 {response}").as_bytes())
                            .await
                            .unwrap();
                    }
                    socket.get_mut().shutdown().await.unwrap();
                }
            };
            let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(serve, store.run_conformance_probe())
            })
            .await
            .expect("unexpected number of probe requests");
            assert_eq!(result.err().as_ref().map(PortError::code), expected_error);
        }
    }

    #[test]
    fn sigv4_signing_and_canonical_encoding_deterministic() {
        let q = encode_canonical_query(&[
            ("prefix".to_owned(), "spaces/sp_1/cas-v1/pub_1/0".to_owned()),
            ("versions".to_owned(), String::new()),
        ]);
        assert_eq!(q, "prefix=spaces%2Fsp_1%2Fcas-v1%2Fpub_1%2F0&versions=");

        let mut hdrs = BTreeMap::new();
        hdrs.insert(
            "host".to_owned(),
            "examplebucket.s3.amazonaws.com".to_owned(),
        );
        hdrs.insert(
            "x-amz-content-sha256".to_owned(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_owned(),
        );
        hdrs.insert("x-amz-date".to_owned(), "20130524T000000Z".to_owned());

        let creds = S3Credentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
            session_token: None,
        };
        let auth = compute_sigv4_authorization(
            "GET",
            "/test.txt",
            "",
            &hdrs,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "20130524T000000Z",
            "20130524",
            "us-east-1",
            &creds,
        )
        .expect("compute SigV4");
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
    }

    #[test]
    fn xml_parsers_handle_versioning_and_paginated_list_versions() {
        assert_eq!(
            parse_bucket_versioning_xml("<VersioningConfiguration/>").unwrap(),
            None
        );
        assert_eq!(
            parse_bucket_versioning_xml(
                "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>"
            )
            .unwrap()
            .as_deref(),
            Some("Enabled")
        );

        let list_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <ListVersionsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
            <IsTruncated>true</IsTruncated>
            <NextKeyMarker> R&amp;D/spaces/sp_1/cas-v1/pub_1/0 </NextKeyMarker>
            <NextVersionIdMarker>v &amp; 1</NextVersionIdMarker>
            <Version>
                <Key> R&amp;D/spaces/sp_1/cas-v1/pub_1/0 </Key>
                <VersionId>v2</VersionId>
                <IsLatest>true</IsLatest>
                <Owner><ID>unrelated</ID></Owner>
            </Version>
            <s:DeleteMarker xmlns:s="http://s3.amazonaws.com/doc/2006-03-01/">
                <s:Key> R&#38;D/spaces/sp_1/cas-v1/pub_1/0 </s:Key>
                <s:VersionId>v &#x26; 1</s:VersionId>
                <s:IsLatest>false</s:IsLatest>
            </s:DeleteMarker>
        </ListVersionsResult>"#;
        let parsed = parse_list_object_versions_xml(list_xml).unwrap();
        assert!(parsed.is_truncated);
        let key = " R&D/spaces/sp_1/cas-v1/pub_1/0 ";
        assert_eq!(parsed.next_key_marker.as_deref(), Some(key));
        assert_eq!(parsed.next_version_id_marker.as_deref(), Some("v & 1"));
        assert_eq!(parsed.entries.len(), 2);
        assert!(parsed.entries.iter().all(|entry| entry.key == key));
        assert!(parsed.entries[0].is_latest);
        assert!(!parsed.entries[0].is_delete_marker);
        assert_eq!(parsed.entries[0].version_id, "v2");
        assert!(!parsed.entries[1].is_latest);
        assert!(parsed.entries[1].is_delete_marker);
        assert_eq!(parsed.entries[1].version_id, "v & 1");
    }

    #[test]
    fn mode_and_prefix_checks_require_complete_s3_documents() {
        for invalid in [
            "",
            "<Error/>",
            "<VersioningConfiguration>",
            "<VersioningConfiguration><Status>Enabled</Status>",
            "<VersioningConfiguration/><Status>Enabled</Status>",
            "<VersioningConfiguration><Status/></VersioningConfiguration>",
            "<VersioningConfiguration><Status>Suspended</Status><Status>Enabled</Status></VersioningConfiguration>",
        ] {
            assert!(
                matches!(
                    parse_bucket_versioning_xml(invalid),
                    Err(PortError::Unavailable(_))
                ),
                "{invalid}"
            );
        }
        let page = r#"<s:ListBucketResult xmlns:s="http://s3.amazonaws.com/doc/2006-03-01/">
            <s:Prefix>R&amp;D/</s:Prefix><s:KeyCount>0</s:KeyCount>
            <s:IsTruncated>false</s:IsTruncated>"#;
        let empty = format!("{page}</s:ListBucketResult>");
        assert!(empty_object_listing(&empty, "R&D/").unwrap());
        assert!(!empty_object_listing(&empty, "other/").unwrap());
        for invalid in [
            page.to_owned(),
            format!("{empty}<Error/>"),
            format!("{page}<KeyCount>1</KeyCount></s:ListBucketResult>"),
            format!("{page}<s:Contents><Key>R&amp;D/key</Key></s:Contents></s:ListBucketResult>"),
            format!("{page}<CommonPrefixes/></s:ListBucketResult>"),
        ] {
            assert!(empty_object_listing(&invalid, "R&D/").is_err(), "{invalid}");
        }
    }

    #[test]
    fn list_versions_requires_a_complete_page_even_when_no_versions_match() {
        let empty = "<ListVersionsResult><IsTruncated>false</IsTruncated></ListVersionsResult>";
        assert!(
            parse_list_object_versions_xml(empty)
                .unwrap()
                .entries
                .is_empty()
        );
        for invalid in [
            "",
            "<Error/>",
            "<ListVersionsResult/>",
            "<ListVersionsResult><IsTruncated>false</IsTruncated>",
            "<ListVersionsResult><IsTruncated>false</IsTruncated><Version><Key>R&amp;D",
            "<ListVersionsResult><IsTruncated>no</IsTruncated></ListVersionsResult>",
            "<ListVersionsResult><IsTruncated>false</IsTruncated><Version/></ListVersionsResult>",
        ] {
            assert!(
                matches!(parse_list_object_versions_xml(invalid), Err(PortError::Unavailable(f)) if matches!(f.retry(), RetryAdvice::After(_))),
                "{invalid}"
            );
        }
    }

    #[tokio::test]
    async fn chunked_read_rejects_manifest_raw_size_mismatch_before_any_get() {
        #[derive(Debug)]
        struct PanicOnSendTransport;

        impl S3Transport for PanicOnSendTransport {
            fn send<'a>(
                &'a self,
                _req: S3RawRequest,
            ) -> BoxFuture<'a, Result<S3RawResponse, PortError>> {
                panic!("manifest raw_size validation must fail before any S3 GET");
            }
        }

        let store = S3BlobStore {
            config: S3Config {
                endpoint: "http://127.0.0.1:9000".into(),
                region: "us-east-1".into(),
                bucket: "unit-test".into(),
                application_prefix: String::new(),
                addressing: S3AddressingStyle::PathStyle,
                credentials: S3Credentials {
                    access_key_id: "k".into(),
                    secret_access_key: "s".into(),
                    session_token: None,
                },
                custom_ca_pem: None,
                unix_socket: None,
                bucket_mode_policy: S3BucketModePolicy::DetectFromBucket,
                request_timeout: Duration::from_secs(5),
            },
            normalized_prefix: String::new(),
            bucket_mode: S3BucketMode::Enabled,
            transport: Arc::new(PanicOnSendTransport),
        };
        let mismatched = vec![
            S3ManifestPart {
                part_index: 0,
                raw_size: 4 * 1024 * 1024,
                compressed_size: 128,
                part_blake3: ContentDigest::from_bytes([1; 32]),
                physical_key: "spaces/sp_1/cas-v1/pub_1/0".into(),
            },
            S3ManifestPart {
                part_index: 1,
                raw_size: 4 * 1024 * 1024,
                compressed_size: 128,
                part_blake3: ContentDigest::from_bytes([2; 32]),
                physical_key: "spaces/sp_1/cas-v1/pub_1/1".into(),
            },
        ];
        let err = store
            .read_verified_chunked(ContentDigest::from_bytes([3; 32]), 1024, &mismatched)
            .await
            .expect_err("sum(part.raw_size) != catalog raw_size must fail before GET");
        assert!(
            matches!(
                err,
                PortError::Internal(ref failure)
                    if failure.effect() == notarium_core::error::CommitEffect::NotCommitted
            ),
            "unexpected error: {err:?}"
        );

        let over_cap = vec![S3ManifestPart {
            part_index: 0,
            raw_size: crate::blobs::MAX_BLOB_DECODE_BYTES + 1,
            compressed_size: 128,
            part_blake3: ContentDigest::from_bytes([4; 32]),
            physical_key: "spaces/sp_1/cas-v1/pub_1/0".into(),
        }];
        let cap_err = store
            .read_verified_chunked(
                ContentDigest::from_bytes([5; 32]),
                crate::blobs::MAX_BLOB_DECODE_BYTES + 1,
                &over_cap,
            )
            .await
            .expect_err("expected_total_raw_size > MAX_BLOB_DECODE_BYTES must fail before GET");
        assert!(
            matches!(
                cap_err,
                PortError::Internal(ref failure)
                    if failure.effect() == notarium_core::error::CommitEffect::NotCommitted
            ),
            "unexpected error: {cap_err:?}"
        );
    }

    #[tokio::test]
    async fn s3_cas_hardening_checks_version_headers_prefix_and_bounded_reads() {
        #[derive(Debug)]
        struct FixedReplyTransport {
            replies: std::sync::Mutex<std::collections::VecDeque<S3RawResponse>>,
            seen_limit: std::sync::atomic::AtomicUsize,
        }

        impl S3Transport for FixedReplyTransport {
            fn send<'a>(
                &'a self,
                _req: S3RawRequest,
            ) -> BoxFuture<'a, Result<S3RawResponse, PortError>> {
                Box::pin(async { Ok(self.replies.lock().unwrap().pop_front().unwrap()) })
            }

            fn send_bounded<'a>(
                &'a self,
                req: S3RawRequest,
                limit: usize,
            ) -> BoxFuture<'a, Result<S3RawResponse, PortError>> {
                self.seen_limit
                    .store(limit, std::sync::atomic::Ordering::Release);
                Box::pin(async move {
                    let response = self.send(req).await?;
                    if (200..300).contains(&response.status) && response.body.len() > limit {
                        return Err(
                            DomainError::validation(ValidationReason::BudgetExceeded).into()
                        );
                    }
                    Ok(response)
                })
            }
        }

        let make_store_with = |bucket_mode: S3BucketMode, replies: Vec<S3RawResponse>| {
            let transport = Arc::new(FixedReplyTransport {
                replies: std::sync::Mutex::new(replies.into()),
                seen_limit: std::sync::atomic::AtomicUsize::new(0),
            });
            let store = S3BlobStore {
                config: S3Config {
                    endpoint: "http://127.0.0.1:9000".into(),
                    region: "us-east-1".into(),
                    bucket: "unit-test".into(),
                    application_prefix: String::new(),
                    addressing: S3AddressingStyle::PathStyle,
                    credentials: S3Credentials {
                        access_key_id: "k".into(),
                        secret_access_key: "s".into(),
                        session_token: None,
                    },
                    custom_ca_pem: None,
                    unix_socket: None,
                    bucket_mode_policy: S3BucketModePolicy::DetectFromBucket,
                    request_timeout: Duration::from_secs(5),
                },
                normalized_prefix: String::new(),
                bucket_mode,
                transport: transport.clone(),
            };
            (store, transport)
        };
        let make_store = |reply: S3RawResponse| make_store_with(S3BucketMode::Enabled, vec![reply]);

        // 1. `has_versioning_headers` catches `"null"`, real version IDs, and delete markers.
        let mut null_headers = BTreeMap::new();
        null_headers.insert("x-amz-version-id".to_owned(), "null".to_owned());
        assert!(
            S3RawResponse {
                status: 200,
                headers: null_headers,
                body: Bytes::new(),
            }
            .has_versioning_headers()
        );
        let mut dm_headers = BTreeMap::new();
        dm_headers.insert("x-amz-delete-marker".to_owned(), "true".to_owned());
        assert!(
            S3RawResponse {
                status: 204,
                headers: dm_headers,
                body: Bytes::new(),
            }
            .has_versioning_headers()
        );
        assert!(
            !S3RawResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: Bytes::new(),
            }
            .has_versioning_headers()
        );

        // 2. Version-specific `get_object` rejects missing or mismatched `x-amz-version-id`.
        let mut wrong_vid = BTreeMap::new();
        wrong_vid.insert("x-amz-version-id".to_owned(), "marker-v2".to_owned());
        for headers in [wrong_vid, BTreeMap::new()] {
            let (store, _) = make_store(S3RawResponse {
                status: 200,
                headers,
                body: Bytes::from_static(b"payload"),
            });
            let err = store
                .get_object("spaces/sp_1/cas-v1/pub_1/0", Some("data-v1"))
                .await
                .unwrap_err();
            assert!(matches!(err, PortError::Internal(_)), "got {err:?}");
        }

        // 3. `list_exact_key_versions` rejects mismatched/missing `<Prefix>`,
        //    entries outside the requested prefix, and cyclic continuation cursors (`A -> B -> A`).
        for xml in [
            "<ListVersionsResult><Prefix>other/key</Prefix><IsTruncated>false</IsTruncated></ListVersionsResult>",
            "<ListVersionsResult><IsTruncated>false</IsTruncated></ListVersionsResult>",
            "<ListVersionsResult><Prefix>spaces/sp_1/cas-v1/pub_1/0</Prefix><IsTruncated>false</IsTruncated><Version><Key>spaces/sp_1/cas-v1/other/0</Key><VersionId>v1</VersionId><IsLatest>true</IsLatest></Version></ListVersionsResult>",
        ] {
            let (store, _) = make_store(S3RawResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: Bytes::from(xml.as_bytes().to_vec()),
            });
            let err = store
                .list_exact_key_versions("spaces/sp_1/cas-v1/pub_1/0")
                .await
                .unwrap_err();
            assert!(matches!(err, PortError::Unavailable(_)), "got {err:?}");
        }
        let (store, _) = make_store_with(
            S3BucketMode::Enabled,
            vec![
                S3RawResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: Bytes::from_static(
                        b"<ListVersionsResult><Prefix>spaces/sp_1/cas-v1/pub_1/0</Prefix><IsTruncated>true</IsTruncated><NextKeyMarker>kA</NextKeyMarker><NextVersionIdMarker>vA</NextVersionIdMarker></ListVersionsResult>",
                    ),
                },
                S3RawResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: Bytes::from_static(
                        b"<ListVersionsResult><Prefix>spaces/sp_1/cas-v1/pub_1/0</Prefix><IsTruncated>true</IsTruncated><NextKeyMarker>kB</NextKeyMarker><NextVersionIdMarker>vB</NextVersionIdMarker></ListVersionsResult>",
                    ),
                },
                S3RawResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: Bytes::from_static(
                        b"<ListVersionsResult><Prefix>spaces/sp_1/cas-v1/pub_1/0</Prefix><IsTruncated>true</IsTruncated><NextKeyMarker>kA</NextKeyMarker><NextVersionIdMarker>vA</NextVersionIdMarker></ListVersionsResult>",
                    ),
                },
            ],
        );
        let err = store
            .list_exact_key_versions("spaces/sp_1/cas-v1/pub_1/0")
            .await
            .unwrap_err();
        assert!(matches!(err, PortError::Unavailable(_)), "got {err:?}");
        // Oversized XML page is bounded via `send_bounded` (4 MiB).
        let (store, transport) = make_store(S3RawResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: Bytes::from(vec![b' '; 4 * 1024 * 1024 + 1]),
        });
        let err = store
            .list_exact_key_versions("spaces/sp_1/cas-v1/pub_1/0")
            .await
            .unwrap_err();
        assert_eq!(
            transport
                .seen_limit
                .load(std::sync::atomic::Ordering::Acquire),
            4 * 1024 * 1024
        );
        assert!(matches!(
            err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
        // Page and entry caps permit exact limits and fail closed with `BudgetExceeded` at limit + 1.
        let page_ok_xml = |truncated: bool, marker: &str, vid: &str| {
            let next = if truncated {
                format!("<NextKeyMarker>{marker}</NextKeyMarker>")
            } else {
                String::new()
            };
            S3RawResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: Bytes::from(format!(
                    "<ListVersionsResult><Prefix>spaces/sp_1/cas-v1/pub_1/0</Prefix><IsTruncated>{truncated}</IsTruncated>{next}<Version><Key>spaces/sp_1/cas-v1/pub_1/0</Key><VersionId>{vid}</VersionId><IsLatest>true</IsLatest></Version></ListVersionsResult>"
                )),
            }
        };
        let (store, _) = make_store_with(
            S3BucketMode::Enabled,
            vec![page_ok_xml(true, "m1", "v1"), page_ok_xml(false, "", "v2")],
        );
        let exact = store
            .list_exact_key_versions_bounded("spaces/sp_1/cas-v1/pub_1/0", 2, 2)
            .await
            .unwrap();
        assert_eq!(exact.len(), 2);
        let (store, _) = make_store_with(
            S3BucketMode::Enabled,
            vec![page_ok_xml(true, "m1", "v1"), page_ok_xml(true, "m2", "v2")],
        );
        let page_err = store
            .list_exact_key_versions_bounded("spaces/sp_1/cas-v1/pub_1/0", 2, 10)
            .await
            .unwrap_err();
        assert!(matches!(
            page_err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
        let (store, _) = make_store_with(
            S3BucketMode::Enabled,
            vec![page_ok_xml(true, "m1", "v1"), page_ok_xml(false, "", "v2")],
        );
        let entry_err = store
            .list_exact_key_versions_bounded("spaces/sp_1/cas-v1/pub_1/0", 10, 1)
            .await
            .unwrap_err();
        assert!(matches!(
            entry_err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));

        // 3b. NeverVersioned PUT and reconciliation GET reject `x-amz-version-id: null`.
        let prepared = crate::blobs::PreparedBlobSource::prepare(
            b"unversioned-put",
            crate::blobs::BlobCodecTag::S3ChunkedV1,
        )
        .unwrap();
        let part_payload = &prepared.s3_parts[0];
        let mut null_vid = BTreeMap::new();
        null_vid.insert("x-amz-version-id".to_owned(), "null".to_owned());
        let (store, _) = make_store_with(
            S3BucketMode::NeverVersioned,
            vec![S3RawResponse {
                status: 200,
                headers: null_vid.clone(),
                body: Bytes::new(),
            }],
        );
        let err = store
            .put_part_if_absent_or_reconcile("spaces/sp_1/cas-v1/pub_1/0", part_payload)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidAuthority
        ));
        let (store, _) = make_store_with(
            S3BucketMode::NeverVersioned,
            vec![
                S3RawResponse {
                    status: 412,
                    headers: BTreeMap::new(),
                    body: Bytes::new(),
                },
                S3RawResponse {
                    status: 200,
                    headers: null_vid,
                    body: part_payload.compressed.clone(),
                },
            ],
        );
        let err = store
            .put_part_if_absent_or_reconcile("spaces/sp_1/cas-v1/pub_1/0", part_payload)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidAuthority
        ));

        // 4. `read_verified_chunked` uses `send_bounded` capped at `S3_MAX_COMPRESSED_PART_BYTES`.
        let (store, transport) = make_store(S3RawResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: Bytes::from(vec![0u8; crate::blobs::S3_MAX_COMPRESSED_PART_BYTES + 1]),
        });
        let part = S3ManifestPart {
            part_index: 0,
            raw_size: 16,
            compressed_size: 16,
            part_blake3: ContentDigest::from_bytes([7; 32]),
            physical_key: "spaces/sp_1/cas-v1/pub_1/0".into(),
        };
        let err = store
            .read_verified_chunked(ContentDigest::from_bytes([8; 32]), 16, &[part])
            .await
            .unwrap_err();
        assert_eq!(
            transport
                .seen_limit
                .load(std::sync::atomic::Ordering::Acquire),
            crate::blobs::S3_MAX_COMPRESSED_PART_BYTES
        );
        assert!(matches!(
            err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
    }
}
