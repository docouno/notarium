#![forbid(unsafe_code)]

mod support;

use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn workspace_api_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("apps/api dir")
        .to_path_buf()
}

fn repo_root() -> PathBuf {
    workspace_api_root()
        .parent()
        .expect("apps dir")
        .parent()
        .expect("repository root")
        .to_path_buf()
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(
            name,
            ".git" | ".artifacts" | ".devkit" | "target" | "node_modules" | "dist" | "release"
        ) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_files_recursive(&path, out);
        } else if ft.is_file() {
            out.push(path);
        }
    }
}

fn example_binary(name: &str) -> PathBuf {
    let api_root = workspace_api_root();
    let target_root = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| api_root.join("target"));
    let debug_bin = target_root
        .join("debug")
        .join("examples")
        .join(format!("{name}{}", env::consts::EXE_SUFFIX));
    if debug_bin.exists() {
        return debug_bin;
    }

    // Fallback when cargo test ran without `--examples` pre-built: compile offline in Cargo target.
    let status = Command::new(env!("CARGO"))
        .args([
            "build",
            "--offline",
            "--locked",
            "--manifest-path",
            api_root.join("Cargo.toml").to_str().expect("utf8 path"),
            "-p",
            "notarium-canonical",
            "--example",
            name,
        ])
        .status()
        .expect("invoke cargo build --example");
    assert!(
        status.success(),
        "failed building example binary '{name}' offline"
    );
    assert!(
        debug_bin.exists(),
        "compiled example binary missing at {}",
        debug_bin.display()
    );
    debug_bin
}

#[test]
fn l9_canonical_forbids_unsafe_has_zero_ignored_tests_and_single_sqlite_sys() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lib_rs = fs::read_to_string(crate_root.join("src/lib.rs")).expect("read src/lib.rs");
    assert!(
        lib_rs.contains("#![forbid(unsafe_code)]"),
        "notarium-canonical/src/lib.rs must enforce #![forbid(unsafe_code)]"
    );

    // Every canonical integration test and example must enforce `#![forbid(unsafe_code)]`
    // and contain zero ignored-test attributes.
    let mut ignore_attr = String::from("#[");
    ignore_attr.push_str("ignore");

    for subdir in ["tests", "examples"] {
        let dir = crate_root.join(subdir);
        for entry in fs::read_dir(&dir).expect("read canonical subdir").flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("rs") {
                continue;
            }
            let content = fs::read_to_string(&path).expect("read rust target file");
            assert!(
                content.contains("#![forbid(unsafe_code)]"),
                "{} must declare #![forbid(unsafe_code)]",
                path.display()
            );
            assert!(
                !content.contains(&ignore_attr),
                "{} must not contain skipped/ignored tests",
                path.display()
            );
        }
    }

    // Zero `ATTACH DATABASE` across canonical storage sources.
    let mut src_files = Vec::new();
    collect_files_recursive(&crate_root.join("src"), &mut src_files);
    assert!(!src_files.is_empty());
    let mut attach_kw = String::from("ATTACH ");
    attach_kw.push_str("DATABASE");
    for file in &src_files {
        if file.extension().and_then(|s| s.to_str()) != Some("rs")
            && file.extension().and_then(|s| s.to_str()) != Some("sql")
        {
            continue;
        }
        let upper = fs::read_to_string(file)
            .expect("read canonical source")
            .to_ascii_uppercase();
        assert!(
            !upper.contains(&attach_kw),
            "forbidden cross-database SQL attachment in {}",
            file.display()
        );
    }

    // `sqlx` and `rusqlite` must resolve to a single `libsqlite3-sys` package in Cargo.lock.
    let lock_raw =
        fs::read_to_string(workspace_api_root().join("Cargo.lock")).expect("read Cargo.lock");
    let mut sqlite_sys_versions = BTreeSet::new();
    for block in lock_raw.split("[[package]]").skip(1) {
        let mut pkg_name = None;
        let mut pkg_version = None;
        for line in block.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("name = ") {
                pkg_name = Some(rest.trim_matches('"'));
            } else if let Some(rest) = trimmed.strip_prefix("version = ") {
                pkg_version = Some(rest.trim_matches('"'));
            }
            if pkg_name.is_some() && pkg_version.is_some() {
                break;
            }
        }
        if pkg_name == Some("libsqlite3-sys")
            && let Some(ver) = pkg_version
        {
            sqlite_sys_versions.insert(ver.to_owned());
        }
    }
    assert_eq!(
        sqlite_sys_versions.len(),
        1,
        "expected exactly 1 libsqlite3-sys version in Cargo.lock, found {sqlite_sys_versions:?}"
    );
}

#[test]
fn l9_public_repository_hygiene_docs_and_pinned_fixture_provenance() {
    let root = repo_root();

    for required in [
        "README.md",
        "AGENTS.md",
        ".github/workflows/ci.yml",
        "Makefile",
        "compose.storage-tests.yaml",
        "docker/storage-fixtures/with-storage-fixtures.sh",
        "docker/storage-fixtures/minio-ce.Dockerfile",
        "docker/storage-fixtures/uds-bridge.Dockerfile",
        "docker/storage-fixtures/uds_tcp_bridge.rs",
        "docs/architecture.md",
        "docs/development.md",
        "docs/core-contracts.md",
        "docs/syntax.md",
        "docs/storage.md",
    ] {
        assert!(
            root.join(required).is_file(),
            "required public file missing: {required}"
        );
    }

    // UDS bridge utility must forbid unsafe code as well.
    let bridge_src = fs::read_to_string(root.join("docker/storage-fixtures/uds_tcp_bridge.rs"))
        .expect("read uds_tcp_bridge.rs");
    assert!(bridge_src.contains("#![forbid(unsafe_code)]"));

    // Only `README.md` and `AGENTS.md` are permitted Markdown files in the repository root,
    // and no local hook directories may exist.
    for entry in fs::read_dir(&root).expect("read repository root").flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.ends_with(".md") {
            assert!(
                matches!(name, "README.md" | "AGENTS.md"),
                "unexpected root Markdown configuration file: {name}"
            );
        }
    }

    // Verify pinned MinIO Community commit and offline network isolation in compose & docs.
    let compose =
        fs::read_to_string(root.join("compose.storage-tests.yaml")).expect("read compose");
    let minio_dockerfile =
        fs::read_to_string(root.join("docker/storage-fixtures/minio-ce.Dockerfile"))
            .expect("read minio-ce.Dockerfile");
    let storage_doc = fs::read_to_string(root.join("docs/storage.md")).expect("read storage.md");

    let expected_minio_commit = "9e49d5e7a648f00e26f2246f4dc28e6b07f8c84a";
    let expected_minio_tag = "RELEASE.2025-10-15T17-29-55Z";
    assert!(compose.contains("postgres:16-bookworm@sha256:"));
    assert!(compose.contains("network_mode: none"));
    assert!(compose.contains("network_mode: \"service:minio\""));
    assert!(minio_dockerfile.contains(expected_minio_commit));
    assert!(minio_dockerfile.contains(expected_minio_tag));
    assert!(storage_doc.contains(expected_minio_commit));
    assert!(storage_doc.contains(expected_minio_tag));

    // Public Markdown documentation must be self-contained (no internal wiki-links `[[...]]`)
    // and every relative Markdown link must resolve to an existing repository file.
    let mut md_files = vec![root.join("README.md"), root.join("AGENTS.md")];
    for entry in fs::read_dir(root.join("docs"))
        .expect("read docs dir")
        .flatten()
    {
        let p = entry.path();
        if p.extension().and_then(|s| s.to_str()) == Some("md") {
            md_files.push(p);
        }
    }
    for md_path in &md_files {
        let text = fs::read_to_string(md_path).expect("read public markdown");
        assert!(
            !text.contains("[["),
            "non-portable wiki-link syntax found in {}",
            md_path.display()
        );
        let parent = md_path.parent().expect("markdown parent");
        for segment in text.split("](").skip(1) {
            let Some((raw_target, _)) = segment.split_once(')') else {
                continue;
            };
            let target = raw_target.split('#').next().unwrap_or("").trim();
            if target.is_empty() || target.starts_with("https://") || target.starts_with("http://")
            {
                continue;
            }
            let resolved = parent.join(target);
            assert!(
                resolved.exists(),
                "broken relative link '{target}' in {} (resolved to {})",
                md_path.display(),
                resolved.display()
            );
        }
    }
}

#[test]
fn l9_missing_storage_fixtures_fail_closed_and_live_s3_reports_unverified() {
    if env::var_os("NOTARIUM_L9_FAIL_CLOSED_CHILD").is_some() {
        let _ = support::StorageTestFixtures::load_required();
        return;
    }

    // 1. Verify fail-closed fixture loader in an isolated child process with a missing manifest.
    let current_exe = env::current_exe().expect("current test executable");
    let missing_manifest = env::temp_dir().join(format!(
        "notarium-missing-fixtures-{}.json",
        std::process::id()
    ));
    let _ = fs::remove_file(&missing_manifest);

    let child_out = Command::new(&current_exe)
        .arg("--exact")
        .arg("l9_missing_storage_fixtures_fail_closed_and_live_s3_reports_unverified")
        .arg("--nocapture")
        .env("NOTARIUM_L9_FAIL_CLOSED_CHILD", "1")
        .env("NOTARIUM_STORAGE_FIXTURES_MANIFEST", &missing_manifest)
        .output()
        .expect("spawn fail-closed probe child");

    assert!(
        !child_out.status.success(),
        "integration fixture loader must fail closed when manifest is absent"
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&child_out.stdout),
        String::from_utf8_lossy(&child_out.stderr)
    );
    assert!(
        combined.contains("make test app=api"),
        "fail-closed error must point developers to 'make test app=api', got:\n{combined}"
    );

    // 2. Verify active offline storage fixtures are running right now during normal test execution.
    let live_fixtures = support::StorageTestFixtures::load_required();
    assert_eq!(
        live_fixtures.minio_source_commit,
        "9e49d5e7a648f00e26f2246f4dc28e6b07f8c84a"
    );

    // 3. Verify `live_s3_acceptance` without live credentials exits 2 with `"status": "UNVERIFIED"`.
    let runner = example_binary("live_s3_acceptance");
    let mut cmd = Command::new(&runner);
    for var in [
        "NOTARIUM_LIVE_S3_PROVIDER",
        "NOTARIUM_LIVE_S3_ENDPOINT",
        "NOTARIUM_LIVE_S3_REGION",
        "NOTARIUM_LIVE_S3_BUCKET",
        "NOTARIUM_LIVE_S3_PREFIX",
        "NOTARIUM_LIVE_S3_ACCESS_KEY_ID",
        "NOTARIUM_LIVE_S3_SECRET_ACCESS_KEY",
        "NOTARIUM_LIVE_S3_SESSION_TOKEN",
        "NOTARIUM_LIVE_S3_BUCKET_MODE",
        "NOTARIUM_LIVE_S3_ADDRESSING",
        "NOTARIUM_LIVE_S3_PG_URL",
        "NOTARIUM_LIVE_S3_UNIX_SOCKET",
    ] {
        cmd.env_remove(var);
    }
    let out = cmd.output().expect("execute live_s3_acceptance");
    assert_eq!(
        out.status.code(),
        Some(2),
        "live_s3_acceptance without credentials must exit 2, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse live_s3_acceptance JSON output");
    assert_eq!(report["status"].as_str(), Some("UNVERIFIED"));
    assert!(
        report["checks_executed"]
            .as_array()
            .expect("checks_executed array")
            .is_empty(),
        "UNVERIFIED run must not claim executed cloud checks"
    );
    let missing_env = report["missing_env"].as_array().expect("missing_env array");
    assert!(
        missing_env
            .iter()
            .any(|v| v.as_str() == Some("NOTARIUM_LIVE_S3_PG_URL")),
        "missing_env must require NOTARIUM_LIVE_S3_PG_URL: {missing_env:?}"
    );
}

#[tokio::test]
async fn l9_live_s3_acceptance_passes_against_offline_pg_and_minio_fixtures() {
    let live_fixtures = support::StorageTestFixtures::load_required();
    let bucket = live_fixtures.fresh_s3_bucket("live-acc");
    let s3_cfg = live_fixtures.s3_config(
        &bucket,
        notarium_canonical::S3BucketModePolicy::RequireEnabled,
    );
    notarium_canonical::blobs::s3::admin_ensure_bucket(&s3_cfg, Some("Enabled"))
        .await
        .expect("ensure disposable versioned MinIO bucket for live_s3_acceptance");

    let encoded_socket_dir = percent_encoding::utf8_percent_encode(
        live_fixtures
            .pg_socket_dir
            .to_str()
            .expect("utf8 pg_socket_dir"),
        percent_encoding::NON_ALPHANUMERIC,
    );
    let pg_url = format!(
        "postgres://{}:{}@localhost:{}/{}?host={}",
        live_fixtures.pg_user,
        live_fixtures.pg_password,
        live_fixtures.pg_port,
        live_fixtures.pg_database,
        encoded_socket_dir,
    );

    let runner = example_binary("live_s3_acceptance");
    let out = Command::new(&runner)
        .env("NOTARIUM_LIVE_S3_PROVIDER", "minio-ce-fixture")
        .env("NOTARIUM_LIVE_S3_ENDPOINT", &live_fixtures.s3_endpoint)
        .env("NOTARIUM_LIVE_S3_REGION", &live_fixtures.s3_region)
        .env("NOTARIUM_LIVE_S3_BUCKET", &bucket)
        .env(
            "NOTARIUM_LIVE_S3_ACCESS_KEY_ID",
            &live_fixtures.s3_access_key,
        )
        .env(
            "NOTARIUM_LIVE_S3_SECRET_ACCESS_KEY",
            &live_fixtures.s3_secret_key,
        )
        .env("NOTARIUM_LIVE_S3_BUCKET_MODE", "versioning_enabled")
        .env("NOTARIUM_LIVE_S3_ADDRESSING", "path")
        .env("NOTARIUM_LIVE_S3_UNIX_SOCKET", &live_fixtures.s3_socket)
        .env("NOTARIUM_LIVE_S3_PG_URL", &pg_url)
        .output()
        .expect("execute live_s3_acceptance PASS run");

    assert!(
        out.status.success(),
        "live_s3_acceptance PASS run failed (code={:?})\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse PASS JSON report");
    assert_eq!(report["status"].as_str(), Some("PASS"));
    let checks: Vec<&str> = report["checks_executed"]
        .as_array()
        .expect("checks_executed array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        checks,
        vec![
            "bucket_versioning_policy_probe",
            "s3_chunked_v1_multipart_conditional_put",
            "s3_chunked_v1_verified_readback",
            "three_step_purge_terminal_markers_and_version_cleanup",
        ]
    );
    let schema = report["pg_schema"]
        .as_str()
        .expect("pg_schema reported in PASS JSON");
    assert!(
        schema.starts_with("test_live_s3_"),
        "expected disposable test_live_s3_* schema, got {schema}"
    );

    // Verify the runner dropped its disposable PostgreSQL schema before exiting.
    let mut conn = live_fixtures.open_raw_pg().await;
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pg_namespace WHERE nspname = $1")
        .bind(schema)
        .fetch_one(&mut conn)
        .await
        .expect("check pg_namespace cleanup");
    assert_eq!(
        remaining, 0,
        "live_s3_acceptance must drop its disposable PG schema '{schema}'"
    );

    // 2. Verify `never_versioned` bucket mode reports accurate versionless-overwrite check name
    //    and also drops its disposable PG schema.
    let nv_bucket = live_fixtures.fresh_s3_bucket("live-acc-nv");
    let nv_cfg = live_fixtures.s3_config(
        &nv_bucket,
        notarium_canonical::S3BucketModePolicy::ExplicitNeverVersioned,
    );
    notarium_canonical::blobs::s3::admin_ensure_bucket(&nv_cfg, None)
        .await
        .expect("ensure disposable non-versioned MinIO bucket");
    let nv_out = Command::new(&runner)
        .env("NOTARIUM_LIVE_S3_PROVIDER", "minio-ce-fixture")
        .env("NOTARIUM_LIVE_S3_ENDPOINT", &live_fixtures.s3_endpoint)
        .env("NOTARIUM_LIVE_S3_REGION", &live_fixtures.s3_region)
        .env("NOTARIUM_LIVE_S3_BUCKET", &nv_bucket)
        .env(
            "NOTARIUM_LIVE_S3_ACCESS_KEY_ID",
            &live_fixtures.s3_access_key,
        )
        .env(
            "NOTARIUM_LIVE_S3_SECRET_ACCESS_KEY",
            &live_fixtures.s3_secret_key,
        )
        .env("NOTARIUM_LIVE_S3_BUCKET_MODE", "never_versioned")
        .env("NOTARIUM_LIVE_S3_ADDRESSING", "path")
        .env("NOTARIUM_LIVE_S3_UNIX_SOCKET", &live_fixtures.s3_socket)
        .env("NOTARIUM_LIVE_S3_PG_URL", &pg_url)
        .output()
        .expect("execute live_s3_acceptance never_versioned PASS run");
    assert!(
        nv_out.status.success(),
        "live_s3_acceptance never_versioned failed (code={:?})\nstdout={}\nstderr={}",
        nv_out.status.code(),
        String::from_utf8_lossy(&nv_out.stdout),
        String::from_utf8_lossy(&nv_out.stderr),
    );
    let nv_report: serde_json::Value =
        serde_json::from_slice(&nv_out.stdout).expect("parse never_versioned PASS JSON report");
    assert_eq!(nv_report["status"].as_str(), Some("PASS"));
    let nv_checks: Vec<&str> = nv_report["checks_executed"]
        .as_array()
        .expect("never_versioned checks_executed array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        nv_checks,
        vec![
            "bucket_versioning_policy_probe",
            "s3_chunked_v1_multipart_conditional_put",
            "s3_chunked_v1_verified_readback",
            "three_step_purge_terminal_markers_versionless_overwrite",
        ]
    );
    let nv_schema = nv_report["pg_schema"]
        .as_str()
        .expect("never_versioned pg_schema");
    let nv_remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pg_namespace WHERE nspname = $1")
            .bind(nv_schema)
            .fetch_one(&mut conn)
            .await
            .expect("check never_versioned pg_namespace cleanup");
    assert_eq!(
        nv_remaining, 0,
        "live_s3_acceptance never_versioned must drop its disposable PG schema '{nv_schema}'"
    );

    // 3. Verify pre-purge failure path (missing bucket) exits 1 with `"status": "FAIL"`
    //    and cleans up its disposable PG schema (zero leaked `test_live_s3_*` schema).
    let missing_bucket = live_fixtures.fresh_s3_bucket("live-acc-missing");
    let fail_out = Command::new(&runner)
        .env("NOTARIUM_LIVE_S3_PROVIDER", "minio-ce-fixture")
        .env("NOTARIUM_LIVE_S3_ENDPOINT", &live_fixtures.s3_endpoint)
        .env("NOTARIUM_LIVE_S3_REGION", &live_fixtures.s3_region)
        .env("NOTARIUM_LIVE_S3_BUCKET", &missing_bucket)
        .env(
            "NOTARIUM_LIVE_S3_ACCESS_KEY_ID",
            &live_fixtures.s3_access_key,
        )
        .env(
            "NOTARIUM_LIVE_S3_SECRET_ACCESS_KEY",
            &live_fixtures.s3_secret_key,
        )
        .env("NOTARIUM_LIVE_S3_BUCKET_MODE", "versioning_enabled")
        .env("NOTARIUM_LIVE_S3_ADDRESSING", "path")
        .env("NOTARIUM_LIVE_S3_UNIX_SOCKET", &live_fixtures.s3_socket)
        .env("NOTARIUM_LIVE_S3_PG_URL", &pg_url)
        .output()
        .expect("execute live_s3_acceptance FAIL run");
    assert_eq!(
        fail_out.status.code(),
        Some(1),
        "live_s3_acceptance pre-purge failure must exit 1, stdout={}, stderr={}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr),
    );
    let fail_report: serde_json::Value =
        serde_json::from_slice(&fail_out.stdout).expect("parse FAIL JSON report");
    assert_eq!(fail_report["status"].as_str(), Some("FAIL"));
    let fail_schema = fail_report["pg_schema"]
        .as_str()
        .expect("pg_schema reported in FAIL JSON");
    assert!(fail_schema.starts_with("test_live_s3_"));
    let fail_remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM pg_namespace WHERE nspname = $1")
            .bind(fail_schema)
            .fetch_one(&mut conn)
            .await
            .expect("check FAIL pg_namespace cleanup");
    assert_eq!(
        fail_remaining, 0,
        "pre-purge live_s3_acceptance failure must drop its disposable PG schema '{fail_schema}'"
    );

    // 4. Verify post-staging `create_note` failure (faulting the 2nd S3 PUT after
    //    the 1st chunk uploaded) exits 1 with `"status": "FAIL"` and PRESERVES
    //    the disposable PG schema so pending S3 staging/retirement state is never lost.
    {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).expect("CSPRNG for fault S3 UDS proxy");
        let proxy_socket = env::temp_dir().join(format!(
            "notarium-s3-fault-proxy-{:016x}.sock",
            u64::from_le_bytes(rnd)
        ));
        let _proxy_cleanup = RemoveOnDrop(proxy_socket.clone());
        let listener = tokio::net::UnixListener::bind(&proxy_socket).expect("bind fault UDS proxy");
        let upstream_socket = live_fixtures.s3_socket.clone();
        let put_counter = Arc::new(AtomicUsize::new(0));
        let stop_proxy = Arc::new(tokio::sync::Notify::new());
        let stop_rx = Arc::clone(&stop_proxy);
        let put_counter_srv = Arc::clone(&put_counter);
        let proxy_task = tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    () = stop_rx.notified() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut client, _)) = accept else {
                    break;
                };
                let upstream_path = upstream_socket.clone();
                let puts = Arc::clone(&put_counter_srv);
                tokio::spawn(async move {
                    let mut req_buf = Vec::with_capacity(8192);
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let Ok(n) = client.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        req_buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                        if req_buf.len() > 64 * 1024 {
                            return;
                        }
                    };
                    let first_line = std::str::from_utf8(&req_buf[..header_end])
                        .ok()
                        .and_then(|s| s.lines().next())
                        .unwrap_or_default();
                    if first_line.starts_with("PUT ")
                        && first_line.contains("/cas-v1/")
                        && puts.fetch_add(1, Ordering::SeqCst) >= 1
                    {
                        let _ = client
                            .write_all(
                                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        let _ = client.shutdown().await;
                        return;
                    }
                    let Ok(mut upstream) = tokio::net::UnixStream::connect(&upstream_path).await
                    else {
                        return;
                    };
                    // Force single-request connections (`Connection` is not SigV4-signed)
                    // so every subsequent PUT opens a fresh connection inspected above.
                    let mut forwarded = Vec::with_capacity(req_buf.len() + 24);
                    forwarded.extend_from_slice(&req_buf[..header_end]);
                    forwarded.extend_from_slice(b"\r\nConnection: close");
                    forwarded.extend_from_slice(&req_buf[header_end..]);
                    if upstream.write_all(&forwarded).await.is_err() {
                        return;
                    }
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });

        let post_stage_out = tokio::task::spawn_blocking({
            let runner = runner.clone();
            let endpoint = live_fixtures.s3_endpoint.clone();
            let region = live_fixtures.s3_region.clone();
            let bucket = nv_bucket.clone();
            let ak = live_fixtures.s3_access_key.clone();
            let sk = live_fixtures.s3_secret_key.clone();
            let proxy_socket = proxy_socket.clone();
            let pg_url = pg_url.clone();
            move || {
                Command::new(&runner)
                    .env("NOTARIUM_LIVE_S3_PROVIDER", "minio-ce-fixture")
                    .env("NOTARIUM_LIVE_S3_ENDPOINT", &endpoint)
                    .env("NOTARIUM_LIVE_S3_REGION", &region)
                    .env("NOTARIUM_LIVE_S3_BUCKET", &bucket)
                    .env("NOTARIUM_LIVE_S3_ACCESS_KEY_ID", &ak)
                    .env("NOTARIUM_LIVE_S3_SECRET_ACCESS_KEY", &sk)
                    .env("NOTARIUM_LIVE_S3_BUCKET_MODE", "never_versioned")
                    .env("NOTARIUM_LIVE_S3_ADDRESSING", "path")
                    .env("NOTARIUM_LIVE_S3_UNIX_SOCKET", &proxy_socket)
                    .env("NOTARIUM_LIVE_S3_PG_URL", &pg_url)
                    .output()
                    .expect("execute live_s3_acceptance post-staging FAIL run")
            }
        })
        .await
        .expect("join post-staging FAIL runner");
        stop_proxy.notify_waiters();
        let _ = proxy_task.await;

        assert!(
            put_counter.load(Ordering::SeqCst) >= 2,
            "fault proxy must have observed at least 1 succeeded PUT and 1 faulted PUT"
        );
        assert_eq!(
            post_stage_out.status.code(),
            Some(1),
            "post-staging live_s3_acceptance failure must exit 1, stdout={}, stderr={}",
            String::from_utf8_lossy(&post_stage_out.stdout),
            String::from_utf8_lossy(&post_stage_out.stderr),
        );
        let post_stage_report: serde_json::Value = serde_json::from_slice(&post_stage_out.stdout)
            .expect("parse post-staging FAIL JSON report");
        assert_eq!(post_stage_report["status"].as_str(), Some("FAIL"));
        let post_stage_schema = post_stage_report["pg_schema"]
            .as_str()
            .expect("pg_schema reported in post-staging FAIL JSON");
        assert!(post_stage_schema.starts_with("test_live_s3_"));
        assert!(
            post_stage_report["detail"]
                .as_str()
                .is_some_and(|d| d.contains("create_note:") && d.contains("preserved")),
            "post-staging failure detail must report create_note failure with preserved schema, got {:?}",
            post_stage_report["detail"]
        );
        let preserved_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pg_namespace WHERE nspname = $1")
                .bind(post_stage_schema)
                .fetch_one(&mut conn)
                .await
                .expect("check preserved pg_namespace count");
        // Clean up the preserved disposable schema after verifying it was kept intact.
        let drop_sql = format!("DROP SCHEMA IF EXISTS \"{post_stage_schema}\" CASCADE");
        let _ = sqlx::query(sqlx::AssertSqlSafe(drop_sql))
            .execute(&mut conn)
            .await;
        assert_eq!(
            preserved_count, 1,
            "post-staging live_s3_acceptance failure must preserve its disposable PG schema '{post_stage_schema}'"
        );
    }

    let _ = sqlx::Connection::close(conn).await;
}
