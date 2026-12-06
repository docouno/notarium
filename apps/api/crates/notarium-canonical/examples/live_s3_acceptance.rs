#![forbid(unsafe_code)]

//! Live S3 release-acceptance runner for disposable cloud/self-hosted buckets
//! (Amazon S3 general-purpose, Yandex Object Storage, pinned MinIO Community).
//!
//! Without explicit disposable credentials and bucket coordinates, this runner
//! NEVER reports `PASS`; it emits `"status": "UNVERIFIED"` and exits with code `2`.

use std::{collections::BTreeMap, env, path::PathBuf, process::ExitCode, time::Duration};

use notarium_canonical::{
    BlobBackendConfig, CanonicalConfig, CanonicalRuntime, CreateSpaceSpec, PgConnectConfig,
    PgTransport, S3AddressingStyle, S3BucketModePolicy, S3Config, S3Credentials, SqlBackendConfig,
    WriterConfig, build_pg_connect_options, config::default_postgres_backup_budget,
    validate_pg_schema_name,
};
use notarium_core::{
    auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
    classes::DocClass,
    ids::{
        CommandKey, ContentDigest, FolderId, GrantId, HistoryIncarnation, InstallationId,
        LeaseEpoch, NoteId, PrincipalId, RequestId, SpaceId, SpaceSeq,
    },
    model::HistoryScope,
    ports::{
        CallBudget, Cancellation, CreateNote, DeleteDisposition, DeleteNote, GetNote, Mutation,
        NoteWritePort, Preconditions, SpaceContext,
    },
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
};
use percent_encoding::percent_decode_str;
use serde::Serialize;
use sqlx::{Connection, PgConnection};
use url::Url;

const REQUIRED_ENV_VARS: &[&str] = &[
    "NOTARIUM_LIVE_S3_PROVIDER",
    "NOTARIUM_LIVE_S3_ENDPOINT",
    "NOTARIUM_LIVE_S3_REGION",
    "NOTARIUM_LIVE_S3_BUCKET",
    "NOTARIUM_LIVE_S3_ACCESS_KEY_ID",
    "NOTARIUM_LIVE_S3_SECRET_ACCESS_KEY",
    "NOTARIUM_LIVE_S3_BUCKET_MODE",
    "NOTARIUM_LIVE_S3_PG_URL",
];

#[derive(Serialize)]
struct LiveS3AcceptanceReport {
    status: &'static str,
    adapter_version: &'static str,
    provider: Option<String>,
    endpoint: Option<String>,
    region: Option<String>,
    bucket: Option<String>,
    application_prefix: Option<String>,
    bucket_mode_policy: Option<String>,
    pg_schema: Option<String>,
    missing_env: Vec<&'static str>,
    checks_executed: Vec<&'static str>,
    detail: String,
}

fn parse_pg_connect_url(raw: &str) -> Result<PgConnectConfig, String> {
    let url = Url::parse(raw).map_err(|err| format!("invalid NOTARIUM_LIVE_S3_PG_URL: {err}"))?;
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        return Err(format!(
            "unsupported NOTARIUM_LIVE_S3_PG_URL scheme '{}' (expected postgres/postgresql)",
            url.scheme()
        ));
    }
    let database = percent_decode_str(url.path().trim_start_matches('/'))
        .decode_utf8()
        .map_err(|err| format!("invalid UTF-8 database name in NOTARIUM_LIVE_S3_PG_URL: {err}"))?
        .into_owned();
    if database.is_empty() {
        return Err("NOTARIUM_LIVE_S3_PG_URL must specify a database name".to_owned());
    }
    let username_raw = percent_decode_str(url.username())
        .decode_utf8()
        .map_err(|err| format!("invalid UTF-8 username in NOTARIUM_LIVE_S3_PG_URL: {err}"))?
        .into_owned();
    let username = if username_raw.is_empty() {
        "postgres".to_owned()
    } else {
        username_raw
    };
    let password = match url.password() {
        Some(pw) => percent_decode_str(pw)
            .decode_utf8()
            .map_err(|err| format!("invalid UTF-8 password in NOTARIUM_LIVE_S3_PG_URL: {err}"))?
            .into_owned(),
        None => String::new(),
    };
    let port = url.port().unwrap_or(5432);
    let mut query_host: Option<String> = None;
    let mut root_cert: Option<PathBuf> = None;
    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "host" if !v.is_empty() => query_host = Some(v.into_owned()),
            "sslrootcert" if !v.is_empty() => root_cert = Some(PathBuf::from(v.into_owned())),
            _ => {}
        }
    }
    let transport = if let Some(host_param) = query_host {
        if host_param.starts_with('/') {
            PgTransport::UnixSocket {
                socket_dir: PathBuf::from(host_param),
                port,
            }
        } else {
            PgTransport::Tcp {
                host: host_param,
                port,
                root_cert,
            }
        }
    } else {
        let host = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| {
                "NOTARIUM_LIVE_S3_PG_URL must specify a host or ?host=<uds_dir>".to_owned()
            })?
            .to_owned();
        PgTransport::Tcp {
            host,
            port,
            root_cert,
        }
    };
    Ok(PgConnectConfig {
        transport,
        username,
        password,
        database,
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> ExitCode {
    let mut missing = Vec::new();
    for &key in REQUIRED_ENV_VARS {
        if env::var(key)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .is_none()
        {
            missing.push(key);
        }
    }

    if !missing.is_empty() {
        let report = LiveS3AcceptanceReport {
            status: "UNVERIFIED",
            adapter_version: env!("CARGO_PKG_VERSION"),
            provider: env::var("NOTARIUM_LIVE_S3_PROVIDER").ok(),
            endpoint: env::var("NOTARIUM_LIVE_S3_ENDPOINT").ok(),
            region: env::var("NOTARIUM_LIVE_S3_REGION").ok(),
            bucket: env::var("NOTARIUM_LIVE_S3_BUCKET").ok(),
            application_prefix: env::var("NOTARIUM_LIVE_S3_PREFIX").ok(),
            bucket_mode_policy: env::var("NOTARIUM_LIVE_S3_BUCKET_MODE").ok(),
            pg_schema: None,
            missing_env: missing,
            checks_executed: Vec::new(),
            detail: "disposable live S3/PostgreSQL credentials or target not supplied; refusing to claim PASS"
                .to_owned(),
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&report).expect("serialize UNVERIFIED report")
        );
        return ExitCode::from(2);
    }

    let provider = env::var("NOTARIUM_LIVE_S3_PROVIDER").unwrap();
    let endpoint = env::var("NOTARIUM_LIVE_S3_ENDPOINT").unwrap();
    let region = env::var("NOTARIUM_LIVE_S3_REGION").unwrap();
    let bucket = env::var("NOTARIUM_LIVE_S3_BUCKET").unwrap();
    let access_key_id = env::var("NOTARIUM_LIVE_S3_ACCESS_KEY_ID").unwrap();
    let secret_access_key = env::var("NOTARIUM_LIVE_S3_SECRET_ACCESS_KEY").unwrap();
    let session_token = env::var("NOTARIUM_LIVE_S3_SESSION_TOKEN")
        .ok()
        .filter(|s| !s.is_empty());
    let mode_raw = env::var("NOTARIUM_LIVE_S3_BUCKET_MODE").unwrap();
    let pg_url_raw = env::var("NOTARIUM_LIVE_S3_PG_URL").unwrap();
    let unix_socket = env::var("NOTARIUM_LIVE_S3_UNIX_SOCKET")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);

    let pg_connect = match parse_pg_connect_url(&pg_url_raw) {
        Ok(cfg) => cfg,
        Err(detail) => {
            let report = LiveS3AcceptanceReport {
                status: "FAIL",
                adapter_version: env!("CARGO_PKG_VERSION"),
                provider: Some(provider),
                endpoint: Some(endpoint),
                region: Some(region),
                bucket: Some(bucket),
                application_prefix: None,
                bucket_mode_policy: Some(mode_raw),
                pg_schema: None,
                missing_env: Vec::new(),
                checks_executed: Vec::new(),
                detail,
            };
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            return ExitCode::from(1);
        }
    };

    let bucket_mode_policy = match mode_raw.as_str() {
        "never_versioned" => S3BucketModePolicy::ExplicitNeverVersioned,
        "versioning_enabled" => S3BucketModePolicy::RequireEnabled,
        "detect" => S3BucketModePolicy::DetectFromBucket,
        other => {
            let report = LiveS3AcceptanceReport {
                status: "FAIL",
                adapter_version: env!("CARGO_PKG_VERSION"),
                provider: Some(provider),
                endpoint: Some(endpoint),
                region: Some(region),
                bucket: Some(bucket),
                application_prefix: None,
                bucket_mode_policy: Some(other.to_owned()),
                pg_schema: None,
                missing_env: Vec::new(),
                checks_executed: Vec::new(),
                detail: format!(
                    "unsupported NOTARIUM_LIVE_S3_BUCKET_MODE '{other}' (expected 'never_versioned', 'versioning_enabled', or 'detect')"
                ),
            };
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            return ExitCode::from(1);
        }
    };

    let addressing = match env::var("NOTARIUM_LIVE_S3_ADDRESSING")
        .unwrap_or_else(|_| "virtual_hosted".to_owned())
        .as_str()
    {
        "path" | "path_style" => S3AddressingStyle::PathStyle,
        _ => S3AddressingStyle::VirtualHosted,
    };

    let mut run_nonce = [0u8; 8];
    getrandom::fill(&mut run_nonce).expect("CSPRNG");
    let nonce_hex = hex::encode(run_nonce);
    let pg_schema = format!("test_live_s3_{nonce_hex}");
    let prefix_base = env::var("NOTARIUM_LIVE_S3_PREFIX")
        .unwrap_or_else(|_| "notarium-live-acceptance".to_owned());
    let prefix = format!("{}/run-{nonce_hex}", prefix_base.trim_matches('/'));

    let s3_cfg = S3Config {
        endpoint: endpoint.clone(),
        region: region.clone(),
        bucket: bucket.clone(),
        application_prefix: prefix.clone(),
        addressing,
        credentials: S3Credentials {
            access_key_id,
            secret_access_key,
            session_token,
        },
        custom_ca_pem: None,
        unix_socket,
        bucket_mode_policy,
        request_timeout: Duration::from_secs(30),
    };

    match execute_live_suite(pg_connect, &pg_schema, s3_cfg).await {
        Ok(checks) => {
            let report = LiveS3AcceptanceReport {
                status: "PASS",
                adapter_version: env!("CARGO_PKG_VERSION"),
                provider: Some(provider),
                endpoint: Some(endpoint),
                region: Some(region),
                bucket: Some(bucket),
                application_prefix: Some(prefix),
                bucket_mode_policy: Some(mode_raw),
                pg_schema: Some(pg_schema),
                missing_env: Vec::new(),
                checks_executed: checks,
                detail: "live disposable CloudPostgresS3 S3ChunkedV1 conditional PUT, readback, and 3-step purge verified".to_owned(),
            };
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            ExitCode::SUCCESS
        }
        Err(err) => {
            let report = LiveS3AcceptanceReport {
                status: "FAIL",
                adapter_version: env!("CARGO_PKG_VERSION"),
                provider: Some(provider),
                endpoint: Some(endpoint),
                region: Some(region),
                bucket: Some(bucket),
                application_prefix: Some(prefix),
                bucket_mode_policy: Some(mode_raw),
                pg_schema: Some(pg_schema),
                missing_env: Vec::new(),
                checks_executed: Vec::new(),
                detail: err,
            };
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            ExitCode::from(1)
        }
    }
}

async fn drop_disposable_schema(pg_connect: &PgConnectConfig, schema: &str) -> Result<(), String> {
    let opts = build_pg_connect_options(pg_connect);
    let mut conn = PgConnection::connect_with(&opts)
        .await
        .map_err(|err| format!("connect PostgreSQL for disposable schema cleanup: {err}"))?;
    let drop_sql = format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE");
    let drop_res = sqlx::query(sqlx::AssertSqlSafe(drop_sql))
        .execute(&mut conn)
        .await
        .map(|_| ())
        .map_err(|err| format!("drop disposable schema '{schema}': {err}"));
    let _ = conn.close().await;
    drop_res
}

async fn execute_live_suite(
    pg_connect: PgConnectConfig,
    schema: &str,
    s3_cfg: S3Config,
) -> Result<Vec<&'static str>, String> {
    validate_pg_schema_name(schema).map_err(|err| format!("invalid disposable schema: {err:?}"))?;

    let opts = build_pg_connect_options(&pg_connect);
    let mut admin = PgConnection::connect_with(&opts)
        .await
        .map_err(|err| format!("connect PostgreSQL for live S3 acceptance: {err}"))?;
    let create_sql = format!("CREATE SCHEMA \"{schema}\"");
    sqlx::query(sqlx::AssertSqlSafe(create_sql))
        .execute(&mut admin)
        .await
        .map_err(|err| format!("create disposable schema '{schema}': {err}"))?;
    let _ = admin.close().await;

    let result = run_cloud_postgres_s3_checks(&pg_connect, schema, s3_cfg).await;
    match result {
        Ok(checks) => {
            drop_disposable_schema(&pg_connect, schema).await?;
            Ok(checks)
        }
        Err(LiveSuiteError {
            message,
            preserve_schema_for_purge_recovery: true,
        }) => Err(format!(
            "{message}; disposable schema '{schema}' preserved because S3 staging or purge recovery state may remain pending"
        )),
        Err(LiveSuiteError {
            message,
            preserve_schema_for_purge_recovery: false,
        }) => match drop_disposable_schema(&pg_connect, schema).await {
            Ok(()) => Err(message),
            Err(cleanup_err) => Err(format!("{message}; cleanup failed: {cleanup_err}")),
        },
    }
}

struct LiveSuiteError {
    message: String,
    preserve_schema_for_purge_recovery: bool,
}

async fn run_cloud_postgres_s3_checks(
    pg_connect: &PgConnectConfig,
    schema: &str,
    s3_cfg: S3Config,
) -> Result<Vec<&'static str>, LiveSuiteError> {
    let err_no_preserve = |message: String| LiveSuiteError {
        message,
        preserve_schema_for_purge_recovery: false,
    };
    let mut rand16 = [0u8; 16];
    getrandom::fill(&mut rand16).map_err(|err| err_no_preserve(format!("CSPRNG failed: {err}")))?;

    let cfg = CanonicalConfig {
        installation_id: InstallationId::from_bytes(rand16),
        sql: SqlBackendConfig::postgres_default(pg_connect.clone(), schema),
        blobs: BlobBackendConfig::S3(Box::new(s3_cfg)),
        writer: WriterConfig::default(),
        snapshot_retention: Duration::from_secs(300),
        default_backup_budget: default_postgres_backup_budget(),
    };

    let (store, runtime) = CanonicalRuntime::open(cfg)
        .await
        .map_err(|err| err_no_preserve(format!("open CloudPostgresS3 runtime: {err:?}")))?;
    let detected_mode = store.s3_bucket_mode();

    let suite_res: Result<(), LiveSuiteError> = async {
        let actor = PrincipalId::from_bytes([0x51; 16]);
        let space = store
            .create_space(CreateSpaceSpec {
                space_id: SpaceId::from_bytes([0x52; 16]),
                incarnation: HistoryIncarnation::from_bytes([0x53; 16]),
                root_folder_id: FolderId::from_bytes([0x54; 16]),
                slug: "live-s3-space".to_owned(),
                kind: SpaceKind::Personal,
                owner: actor.clone(),
                active_epoch: LeaseEpoch::new(1)
                    .map_err(|err| err_no_preserve(format!("lease epoch: {err:?}")))?,
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .map_err(|err| err_no_preserve(format!("create_space: {err:?}")))?;

        let grant = SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let verified = VerifiedHuman::attest(
            actor.clone(),
            GrantId::from_bytes([0x55; 16]),
            BTreeMap::from([(space.scope.space_id.clone(), grant)]),
            true,
        );
        let ctx = SpaceContext::new(
            EngineAuthContext::for_human(verified),
            space.scope.clone(),
            CallBudget {
                request: RequestId::from_bytes([0x56; 16]),
                cancellation: Cancellation::default(),
                remaining: Duration::from_secs(60),
            },
        )
        .map_err(|err| err_no_preserve(format!("SpaceContext::new: {err:?}")))?;

        // Multi-part (> 4 MiB) payload to exercise S3ChunkedV1 multi-frame PUT + readback + purge.
        let body_chunk = "LiveS3AcceptancePayloadLine-0123456789abcdef\n".repeat(110_000);
        let carrier = format!("---\ntitle: Live S3 MultiPart\n---\n# Live S3\n\n{body_chunk}");
        let note_id = NoteId::from_bytes([0x57; 16]);

        let created = store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: fresh_identity(&space.scope, &actor),
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: note_id.clone(),
                        parent: None,
                        slug: "live-s3-multipart".to_owned(),
                        class: DocClass::UserDoc,
                        carrier: carrier.clone(),
                    },
                },
            )
            .await
            .map_err(|err| LiveSuiteError {
                message: format!("create_note: {err:?}"),
                preserve_schema_for_purge_recovery: true,
            })?;

        let readback_res: Result<(), String> = async {
            let snap = store
                .get_note(
                    ctx.clone(),
                    GetNote {
                        note: note_id.clone(),
                        revision: None,
                        causal: CausalBasis::Exact(
                            ReceiptSet::new(vec![created.receipt])
                                .map_err(|err| format!("receipt set: {err:?}"))?,
                        ),
                    },
                )
                .await
                .map_err(|err| format!("get_note: {err:?}"))?;
            let readback = snap
                .document
                .explicit_read(ctx.auth())
                .map_err(|err| format!("explicit_read: {err:?}"))?;
            if readback != carrier {
                return Err(format!(
                    "readback payload mismatch: expected {} bytes, got {} bytes",
                    carrier.len(),
                    readback.len()
                ));
            }
            Ok(())
        }
        .await;

        let purge_res = store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: fresh_identity(&space.scope, &actor),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: note_id,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .map(|_| ())
            .map_err(|err| format!("delete_note(Purge): {err:?}"));

        match (readback_res, purge_res) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(err), Ok(())) => Err(err_no_preserve(err)),
            (Ok(()), Err(purge_err)) => Err(LiveSuiteError {
                message: purge_err,
                preserve_schema_for_purge_recovery: true,
            }),
            (Err(err), Err(purge_err)) => Err(LiveSuiteError {
                message: format!("{err}; purge cleanup failed: {purge_err}"),
                preserve_schema_for_purge_recovery: true,
            }),
        }
    }
    .await;

    let shutdown_res = runtime
        .shutdown()
        .await
        .map_err(|err| format!("runtime.shutdown: {err:?}"));
    match (suite_res, shutdown_res) {
        (Ok(()), Ok(())) => {}
        (Err(err), Ok(())) => return Err(err),
        (Ok(()), Err(shutdown_err)) => return Err(err_no_preserve(shutdown_err)),
        (Err(mut err), Err(shutdown_err)) => {
            err.message = format!("{}; {shutdown_err}", err.message);
            return Err(err);
        }
    }

    let purge_check = match detected_mode {
        Some(notarium_canonical::S3BucketMode::NeverVersioned) => {
            "three_step_purge_terminal_markers_versionless_overwrite"
        }
        _ => "three_step_purge_terminal_markers_and_version_cleanup",
    };
    Ok(vec![
        "bucket_versioning_policy_probe",
        "s3_chunked_v1_multipart_conditional_put",
        "s3_chunked_v1_verified_readback",
        purge_check,
    ])
}

fn fresh_identity(scope: &HistoryScope, actor: &PrincipalId) -> CommandIdentity {
    let mut k = [0u8; 16];
    let mut h = [0u8; 32];
    getrandom::fill(&mut k).expect("CSPRNG");
    getrandom::fill(&mut h).expect("CSPRNG");
    CommandIdentity {
        scope: scope.clone(),
        actor: actor.clone(),
        key: CommandKey::from_bytes(k),
        hash: ContentDigest::from_bytes(h),
    }
}
