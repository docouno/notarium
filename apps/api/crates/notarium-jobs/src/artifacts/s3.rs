use std::{future::Future, time::Duration};

use bytes::Bytes;
use http::Method;
use notarium_canonical::{
    blobs::s3::{S3BlobStore, S3RawRequest, S3RawResponse},
    codec,
    config::S3BucketMode,
    peers::archive_import::ArchiveSegment,
};
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::ContentDigest,
    ports::Cancellation,
};

use super::{digest, invalid, segment_key};
use crate::import::check_cancelled;

pub(super) async fn verified_segment(
    store: &S3BlobStore,
    base: &str,
    index: usize,
    segment: &ArchiveSegment,
    cancellation: &Cancellation,
) -> Result<Bytes, PortError> {
    let response = get_segment(
        store,
        &segment_key(base, index),
        segment.version.as_deref(),
        segment.bytes as usize,
        cancellation,
    )
    .await?;
    if response.body.len() != segment.bytes as usize || digest(&response.body) != segment.digest {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(response.body)
}

/// Delete one sealed archive segment directly without reading its payload.
/// Ephemeral 7-day archive generations use unique per-attempt keys and an
/// immutable v1.0 bucket mode, so direct DeleteObject is idempotent.
pub(super) async fn delete_segment(
    store: &S3BlobStore,
    key: &str,
    version: Option<&str>,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    if version.is_some_and(|id| id.is_empty() || id == "null") {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    let query = version
        .map(|id| ("versionId".to_owned(), id.to_owned()))
        .into_iter()
        .collect();
    let result = s3_request(
        store,
        S3RawRequest {
            method: Method::DELETE,
            key: Some(remote_key(store, key)),
            query,
            headers: Vec::new(),
            body: Bytes::new(),
        },
        64 * 1024,
        cancellation,
    )
    .await?;
    match result.status {
        200 | 204 | 404 => {
            if version.is_none() && result.has_versioning_headers() {
                return Err(codec::internal_not_committed(
                    "s3_bucket_mode_drift",
                    "unversioned S3 delete returned versioning headers",
                ));
            }
            Ok(())
        }
        _ => Err(remote_error()),
    }
}

/// Delete any segments left by an unsealed upload attempt for its unique key.
pub(super) async fn delete_abandoned_segment(
    store: &S3BlobStore,
    key: &str,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    check_cancelled(cancellation)?;
    if store.bucket_mode() == S3BucketMode::Enabled {
        let physical = remote_key(store, key);
        let versions = await_s3(cancellation, store.list_exact_key_versions(&physical)).await?;
        for entry in versions {
            check_cancelled(cancellation)?;
            delete_segment(store, key, Some(&entry.version_id), cancellation).await?;
        }
        Ok(())
    } else {
        delete_segment(store, key, None, cancellation).await
    }
}

async fn get_segment(
    store: &S3BlobStore,
    key: &str,
    version: Option<&str>,
    limit: usize,
    cancellation: &Cancellation,
) -> Result<S3RawResponse, PortError> {
    if version.is_some_and(|id| id.is_empty() || id == "null") {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    let response = s3_request(
        store,
        S3RawRequest {
            method: Method::GET,
            key: Some(remote_key(store, key)),
            query: version
                .map(|id| ("versionId".to_owned(), id.to_owned()))
                .into_iter()
                .collect(),
            headers: Vec::new(),
            body: Bytes::new(),
        },
        limit,
        cancellation,
    )
    .await?;
    match response.status {
        200 if version.is_none() || response.version_id().as_deref() == version => Ok(response),
        404 => Err(DomainError::ResourceNotFound.into()),
        _ => Err(remote_error()),
    }
}

pub(super) async fn put_segment(
    store: &S3BlobStore,
    key: &str,
    bytes: Bytes,
    expected: ContentDigest,
    cancellation: &Cancellation,
) -> Result<Option<String>, PortError> {
    let len = bytes.len();
    let result = s3_request(
        store,
        S3RawRequest {
            method: Method::PUT,
            key: Some(remote_key(store, key)),
            query: Vec::new(),
            headers: vec![("if-none-match".to_owned(), "*".to_owned())],
            body: bytes,
        },
        64 * 1024,
        cancellation,
    )
    .await;
    check_cancelled(cancellation)?;
    let response = match result {
        Ok(response) if matches!(response.status, 200 | 201) => response,
        put => {
            // A lost or non-2xx response can hide a committed PUT. Absence at
            // the origin preserves a retryable remote failure rather than
            // surfacing ResourceNotFound.
            let verified = match get_segment(store, key, None, len, cancellation).await {
                Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                    return Err(match put {
                        Err(err) => err,
                        Ok(_) => remote_error(),
                    });
                }
                result => result?,
            };
            if verified.body.len() != len || digest(&verified.body) != expected {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            verified
        }
    };
    check_put_version(store, &response)
}

fn check_put_version(
    store: &S3BlobStore,
    response: &S3RawResponse,
) -> Result<Option<String>, PortError> {
    if store.bucket_mode() == S3BucketMode::NeverVersioned && response.has_versioning_headers() {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    let version = response.version_id();
    if version.is_some() != (store.bucket_mode() == S3BucketMode::Enabled) {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    Ok(version)
}

async fn s3_request(
    store: &S3BlobStore,
    request: S3RawRequest,
    limit: usize,
    cancellation: &Cancellation,
) -> Result<S3RawResponse, PortError> {
    await_s3(cancellation, store.request_bounded(request, limit)).await
}

pub(super) async fn await_s3<T>(
    cancellation: &Cancellation,
    operation: impl Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(codec::cancelled_not_committed("archive_s3_cancelled", "operational storage cancelled")),
        result = operation => result,
    }
}

fn remote_key(store: &S3BlobStore, key: &str) -> String {
    format!(
        "{}/archives/{key}",
        store.application_prefix().trim_end_matches('/')
    )
}

pub(super) fn remote_error() -> PortError {
    codec::unavailable_retryable(
        "archive_s3",
        "operational storage request failed",
        Duration::from_millis(250),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        artifacts::{ArchiveStorage, base_key},
        worker::BlockingIo,
    };
    use notarium_canonical::{
        S3AddressingStyle, S3BucketModePolicy, S3Config, S3Credentials,
        blobs::s3::S3Transport,
        peers::{
            archive_import::{ArchiveObject, ArchiveObjectKind},
            archive_uploads::AbandonedArchiveUpload,
        },
    };
    use notarium_core::{
        epoch::DataRoot,
        ids::{ArtifactId, HistoryIncarnation, InstallationId, SpaceId},
        model::HistoryScope,
    };
    use std::{
        collections::VecDeque,
        fs,
        io::Write,
        pin::Pin,
        sync::{Arc, Mutex},
    };
    use tokio::sync::Semaphore;

    type Exchange = (Method, Option<&'static str>, S3RawResponse);

    #[derive(Debug)]
    struct ScriptedS3 {
        exchanges: Mutex<VecDeque<Exchange>>,
        versioning_replies: Mutex<VecDeque<&'static [u8]>>,
        default_versioning: &'static [u8],
        pinned_reads: Mutex<Vec<String>>,
        cancel_during_mode_read: Mutex<Option<Cancellation>>,
    }

    impl S3Transport for ScriptedS3 {
        fn send<'a>(
            &'a self,
            req: S3RawRequest,
        ) -> Pin<Box<dyn Future<Output = Result<S3RawResponse, PortError>> + Send + 'a>> {
            Box::pin(async move {
                if req.key.is_none() && req.query.first().is_some_and(|(k, _)| k == "versioning") {
                    let cancel = self.cancel_during_mode_read.lock().unwrap().take();
                    if let Some(cancel) = cancel {
                        cancel.cancel();
                        return std::future::pending().await;
                    }
                    let body = self
                        .versioning_replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or(self.default_versioning);
                    return Ok(response(200, None, body));
                }
                let (method, version, reply) = self.exchanges.lock().unwrap().pop_front().unwrap();
                assert_eq!(req.method, method);
                if req.key.is_none() {
                    assert_eq!(version, None);
                    assert_eq!(
                        req.query,
                        [
                            ("versions".to_owned(), String::new()),
                            ("prefix".to_owned(), "R&D Lab/archives/key".to_owned()),
                        ]
                    );
                    return Ok(reply);
                }
                assert_eq!(
                    req.query,
                    version
                        .map(|id| ("versionId".to_owned(), id.to_owned()))
                        .into_iter()
                        .collect::<Vec<_>>()
                );
                if method == Method::GET && version.is_some() {
                    self.pinned_reads.lock().unwrap().push(req.key.unwrap());
                }
                Ok(reply)
            })
        }
    }

    fn response(status: u16, version: Option<&str>, body: &'static [u8]) -> S3RawResponse {
        S3RawResponse {
            status,
            headers: version
                .map(|id| ("x-amz-version-id".to_owned(), id.to_owned()))
                .into_iter()
                .collect(),
            body: Bytes::from_static(body),
        }
    }

    async fn scripted_store(
        policy: S3BucketModePolicy,
        probe_version: Option<&'static str>,
        default_versioning: &'static [u8],
        versioning_replies: impl IntoIterator<Item = &'static [u8]>,
        script: impl IntoIterator<Item = Exchange>,
    ) -> (S3BlobStore, Arc<ScriptedS3>) {
        let config = S3Config {
            endpoint: "http://localhost".into(),
            region: "test".into(),
            bucket: "archive".into(),
            application_prefix: "R&D Lab".into(),
            addressing: S3AddressingStyle::PathStyle,
            credentials: S3Credentials {
                access_key_id: "key".into(),
                secret_access_key: "secret".into(),
                session_token: None,
            },
            custom_ca_pem: None,
            unix_socket: None,
            bucket_mode_policy: policy,
            request_timeout: Duration::from_secs(5),
        };
        let mut steps = VecDeque::from([
            (Method::PUT, None, response(200, probe_version, b"")),
            (Method::PUT, None, response(412, None, b"")),
            (
                Method::GET,
                None,
                response(200, probe_version, b"notarium-s3-conformance-probe-v1-a"),
            ),
            (Method::DELETE, probe_version, response(204, None, b"")),
        ]);
        steps.extend(script);
        let transport = Arc::new(ScriptedS3 {
            exchanges: Mutex::new(steps),
            versioning_replies: Mutex::new(versioning_replies.into_iter().collect()),
            default_versioning,
            pinned_reads: Mutex::default(),
            cancel_during_mode_read: Mutex::new(None),
        });
        let store = S3BlobStore::open(config, Some(transport.clone()))
            .await
            .unwrap();
        (store, transport)
    }

    async fn enabled_store(
        script: impl IntoIterator<Item = Exchange>,
    ) -> (S3BlobStore, Arc<ScriptedS3>) {
        scripted_store(
            S3BucketModePolicy::RequireEnabled,
            Some("probe"),
            b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
            [],
            script,
        )
        .await
    }

    fn cloud_export(remote: S3BlobStore) -> (DataRoot, ArchiveStorage, ArchiveObject) {
        let root = DataRoot::new(
            std::env::temp_dir().join(codec::new_prefixed_hex_id("archive_test_").unwrap()),
        );
        fs::create_dir(root.root()).unwrap();
        let mut storage =
            ArchiveStorage::local(&root, InstallationId::from_bytes([1; 16])).unwrap();
        storage.remote = Some(Arc::new(remote));
        let object = ArchiveObject {
            installation: storage.installation.clone(),
            namespace: storage.namespace,
            scope: HistoryScope {
                space_id: SpaceId::from_bytes([2; 16]),
                incarnation: HistoryIncarnation::from_bytes([3; 16]),
            },
            id: ArtifactId::from_bytes([4; 16]),
            kind: ArchiveObjectKind::Export,
            digest: digest(b"x"),
            bytes: 1,
            segments: vec![ArchiveSegment {
                digest: digest(b"x"),
                bytes: 1,
                version: Some("v1".into()),
            }],
        };
        (root, storage, object)
    }

    #[tokio::test]
    async fn temporary_put_failure_returns_unavailable_and_new_put_requires_a_version() {
        let (store, transport) = enabled_store([
            (Method::PUT, None, response(503, None, b"unavailable")),
            (Method::GET, None, response(404, None, b"missing")),
            // Non-5xx rejection (e.g. 429) followed by 404 must also be retryable Unavailable.
            (Method::PUT, None, response(429, None, b"slow down")),
            (Method::GET, None, response(404, None, b"missing")),
            (Method::PUT, None, response(429, None, b"slow down")),
            (Method::GET, None, response(200, Some("saved"), b"x")),
            (Method::PUT, None, response(200, Some("null"), b"")),
        ])
        .await;
        let cancel = Cancellation::default();
        let put = || {
            put_segment(
                &store,
                "key",
                Bytes::from_static(b"x"),
                digest(b"x"),
                &cancel,
            )
        };
        assert!(matches!(put().await, Err(PortError::Unavailable(_))));
        assert!(matches!(put().await, Err(PortError::Unavailable(_))));
        assert_eq!(put().await.unwrap().as_deref(), Some("saved"));
        assert_eq!(
            put().await,
            Err(invalid(ValidationReason::InvalidAuthority))
        );
        assert!(transport.exchanges.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_import_segments_retry_the_pinned_version_without_changing_download_errors() {
        let version = Some("pinned");
        let miss = || (Method::GET, version, response(404, None, b""));
        let hit = || (Method::GET, version, response(200, version, b"x"));
        let (remote, transport) = enabled_store([miss(), hit(), miss(), hit(), miss()]).await;
        let (root, storage, mut object) = cloud_export(remote);
        object.segments[0].version = version.map(str::to_owned);
        let cancel = Cancellation::default();
        let pool = Arc::new(Semaphore::new(1));
        let io = BlockingIo::Pool(&pool, &cancel);
        for kind in [ArchiveObjectKind::Source, ArchiveObjectKind::ImportPlan] {
            object.kind = kind;
            let key = remote_key(
                storage.remote.as_ref().unwrap(),
                &segment_key(&base_key(&object), 0),
            );
            let attempt = || async {
                let scratch = storage.scratch().unwrap();
                storage.materialize(&object, &scratch, "copy", io).await?;
                Ok::<_, PortError>(fs::read(scratch.file("copy")).unwrap())
            };
            assert!(matches!(
                attempt().await,
                Err(PortError::Unavailable(failure))
                    if matches!(failure.retry(), notarium_core::error::RetryAdvice::After(_))
            ));
            assert_eq!(attempt().await.unwrap(), b"x");
            let reads = std::mem::take(&mut *transport.pinned_reads.lock().unwrap());
            assert_eq!(reads, [key.clone(), key]);
        }
        object.kind = ArchiveObjectKind::Export;
        let mut reader = storage.open_download(&object, &cancel).await.unwrap();
        assert_eq!(
            storage
                .download_chunk(&object, &mut reader, 0, 1, &cancel)
                .await,
            Err(DomainError::ResourceNotFound.into())
        );
        assert!(transport.exchanges.lock().unwrap().is_empty());
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }

    #[tokio::test]
    async fn retire_export_and_abandoned_delete_directly_without_get_or_markers() {
        let (remote, transport) = enabled_store([
            // retire_export performs one direct DELETE ?versionId=v1 (no GET, no PUT).
            (Method::DELETE, Some("v1"), response(204, None, b"")),
            // delete_abandoned_segment lists versions and deletes each version directly.
            (
                Method::GET,
                None,
                response(
                    200,
                    None,
                    b"<ListVersionsResult>\
                        <Prefix>R&amp;D Lab/archives/key</Prefix>\
                        <IsTruncated>false</IsTruncated>\
                        <Version><Key>R&amp;D Lab/archives/key</Key><VersionId>d1</VersionId><IsLatest>true</IsLatest></Version>\
                        <DeleteMarker><Key>R&amp;D Lab/archives/key</Key><VersionId>dm1</VersionId><IsLatest>false</IsLatest></DeleteMarker>\
                      </ListVersionsResult>",
                ),
            ),
            (Method::DELETE, Some("d1"), response(204, None, b"")),
            (Method::DELETE, Some("dm1"), response(404, None, b"")),
        ])
        .await;
        let (root, storage, object) = cloud_export(remote);
        let cancel = Cancellation::default();
        storage.retire_export(&object, &cancel).await.unwrap();
        delete_abandoned_segment(storage.remote.as_ref().unwrap(), "key", &cancel)
            .await
            .unwrap();
        assert!(transport.exchanges.lock().unwrap().is_empty());
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }

    #[tokio::test]
    async fn delete_abandoned_rejects_null_version_id_without_issuing_delete() {
        let (remote, transport) = enabled_store([(
            Method::GET,
            None,
            response(
                200,
                None,
                b"<ListVersionsResult>\
                    <Prefix>R&amp;D Lab/archives/key</Prefix>\
                    <IsTruncated>false</IsTruncated>\
                    <Version><Key>R&amp;D Lab/archives/key</Key><VersionId>null</VersionId><IsLatest>true</IsLatest></Version>\
                  </ListVersionsResult>",
            ),
        )])
        .await;
        let (root, storage, _object) = cloud_export(remote);
        let cancel = Cancellation::default();
        let err = delete_abandoned_segment(storage.remote.as_ref().unwrap(), "key", &cancel)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidAuthority
        ));
        // Only the ListObjectVersions GET was consumed; zero DELETE ?versionId=null were sent.
        assert!(transport.exchanges.lock().unwrap().is_empty());
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }

    #[tokio::test]
    async fn cancellation_interrupts_stalled_bucket_mode_reads() {
        async fn assert_cancelled<T>(operation: impl Future<Output = Result<T, PortError>>) {
            let result = tokio::time::timeout(Duration::from_secs(2), operation)
                .await
                .expect("stalled bucket mode request ignored cancellation");
            assert!(matches!(result, Err(PortError::Cancelled(_))));
        }

        let (remote, transport) = enabled_store([]).await;
        let (root, storage, object) = cloud_export(remote);
        let cancel_at_get = || {
            let cancel = Cancellation::default();
            *transport.cancel_during_mode_read.lock().unwrap() = Some(cancel.clone());
            cancel
        };
        let scratch = storage.scratch().unwrap();
        scratch.open_new("zip").unwrap().write_all(b"x").unwrap();
        let pool = Arc::new(Semaphore::new(1));
        let cancel = cancel_at_get();
        let io = BlockingIo::Pool(&pool, &cancel);
        let layout = storage
            .measure_upload(scratch.clone(), "zip", 1, io)
            .await
            .unwrap();
        assert_cancelled(storage.seal(&object.scope, ArchiveObjectKind::Export, layout, io, None))
            .await;
        assert_cancelled(storage.materialize(
            &object,
            &scratch,
            "copy",
            BlockingIo::Pool(&pool, &cancel_at_get()),
        ))
        .await;
        assert_cancelled(storage.retire_export(&object, &cancel_at_get())).await;
        let upload = AbandonedArchiveUpload {
            scope: object.scope,
            id: object.id,
            kind: object.kind,
            bytes: object.bytes,
            namespace: object.namespace,
        };
        assert_cancelled(storage.retire_abandoned(&upload, &cancel_at_get())).await;
        drop(scratch);
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();
    }

    #[tokio::test]
    async fn unversioned_retire_rejects_delete_marker_headers_and_mid_delete_mode_drift() {
        use std::collections::BTreeMap;

        const NEVER_VERSIONED: &[u8] = b"<VersioningConfiguration/>";
        const ENABLED: &[u8] =
            b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";

        let cancel = Cancellation::default();

        // 1. Test each versioning header independently (`x-amz-delete-marker: true`,
        //    `x-amz-version-id: dm-1`, `x-amz-version-id: null`) so removing either
        //    guard branch fails the test.
        for (header, value) in [
            ("x-amz-delete-marker", "true"),
            ("x-amz-version-id", "dm-1"),
            ("x-amz-version-id", "null"),
        ] {
            let mut headers = BTreeMap::new();
            headers.insert(header.to_owned(), value.to_owned());
            let (remote, transport) = scripted_store(
                S3BucketModePolicy::DetectFromBucket,
                None,
                NEVER_VERSIONED,
                [NEVER_VERSIONED, NEVER_VERSIONED],
                [(
                    Method::DELETE,
                    None,
                    S3RawResponse {
                        status: 204,
                        headers,
                        body: Bytes::new(),
                    },
                )],
            )
            .await;
            let (root, storage, mut object) = cloud_export(remote);
            object.segments[0].version = None;
            let err = storage.retire_export(&object, &cancel).await.unwrap_err();
            assert!(
                matches!(err, PortError::Internal(_)),
                "expected mode drift error for {header}={value}, got {err:?}"
            );
            assert!(transport.exchanges.lock().unwrap().is_empty());
            drop(storage);
            fs::remove_dir_all(root.root()).unwrap();
        }

        // 2. Even if DELETE omits versioning headers, enabling versioning between
        //    the initial check and cleanup confirmation must be caught on post-check.
        let (remote, transport) = scripted_store(
            S3BucketModePolicy::DetectFromBucket,
            None,
            NEVER_VERSIONED,
            [
                NEVER_VERSIONED, // open()
                NEVER_VERSIONED, // retire_export pre-check
                ENABLED,         // retire_export post-check
                NEVER_VERSIONED, // retire_abandoned pre-check
                ENABLED,         // retire_abandoned post-check
            ],
            [
                (Method::DELETE, None, response(204, None, b"")),
                (Method::DELETE, None, response(204, None, b"")),
            ],
        )
        .await;
        let (root, storage, mut object) = cloud_export(remote);
        object.segments[0].version = None;
        let err = storage.retire_export(&object, &cancel).await.unwrap_err();
        assert!(matches!(err, PortError::Internal(_)), "got {err:?}");
        let upload = AbandonedArchiveUpload {
            scope: object.scope,
            id: object.id,
            kind: object.kind,
            bytes: object.bytes,
            namespace: object.namespace,
        };
        let err = storage
            .retire_abandoned(&upload, &cancel)
            .await
            .unwrap_err();
        assert!(matches!(err, PortError::Internal(_)), "got {err:?}");
        assert!(transport.exchanges.lock().unwrap().is_empty());
        drop(storage);
        fs::remove_dir_all(root.root()).unwrap();

        // 3. NeverVersioned PUT and reconciliation GET reject `x-amz-version-id: null`.
        let (remote, transport) = scripted_store(
            S3BucketModePolicy::DetectFromBucket,
            None,
            NEVER_VERSIONED,
            [NEVER_VERSIONED],
            [
                (Method::PUT, None, response(200, Some("null"), b"")),
                (Method::PUT, None, response(412, None, b"")),
                (Method::GET, None, response(200, Some("null"), b"seg")),
            ],
        )
        .await;
        let err = put_segment(
            &remote,
            "k/seg",
            Bytes::from_static(b"seg"),
            digest(b"seg"),
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err, invalid(ValidationReason::InvalidAuthority));
        let err = put_segment(
            &remote,
            "k/seg",
            Bytes::from_static(b"seg"),
            digest(b"seg"),
            &cancel,
        )
        .await
        .unwrap_err();
        assert_eq!(err, invalid(ValidationReason::InvalidAuthority));
        assert!(transport.exchanges.lock().unwrap().is_empty());
    }
}
