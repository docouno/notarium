use super::*;
use notarium_core::model::NoteRef;
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

pub(super) fn check_rated_volume(path: &Path) {
    if !std::env::var("NOTARIUM_ARCHIVE_BENCH_TIER")
        .is_ok_and(|tier| matches!(tier.as_str(), "high" | "medium"))
    {
        return;
    }
    let path = path
        .canonicalize()
        .expect("resolve benchmark data directory");
    let mounts = fs::read_to_string("/proc/mounts").expect("read release fixture mounts");
    let (device, mount, filesystem) = mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let device = fields.next()?;
            let mount = PathBuf::from(fields.next()?.replace("\\040", " "));
            Some((device, mount, fields.next()?))
        })
        .filter(|(_, mount, _)| path.starts_with(mount))
        .max_by_key(|(_, mount, _)| mount.as_os_str().len())
        .expect("resolve the filesystem of the benchmark data directory");
    assert_eq!(
        filesystem,
        "ext4",
        "rated benchmark directory {} uses {filesystem} on {}",
        path.display(),
        mount.display(),
    );
    eprintln!(
        "{}",
        serde_json::json!({
            "benchmark_data": path,
            "device": device,
            "mount": mount,
            "filesystem": filesystem,
        })
    );
}

fn admin_id() -> PrincipalId {
    PrincipalId::from_bytes([94; 16])
}

// A Control-only account keeps the benchmark independent of the Personal
// and Instance spaces that a full installation bootstrap would also create.
pub(super) fn admin() -> TargetRecord {
    TargetRecord::Users {
        user_id: admin_id().to_string(),
        username: "paired-load-admin".into(),
        email: None,
        display_name: "Paired Load Admin".into(),
        password_hash: None,
        is_admin: 1,
        disabled_at: None,
        personal_space_id: None,
        revision: 0,
        metadata_revision: 0,
        auth_version: 0,
        created_at: 0,
    }
}

pub(super) async fn capture_under_load(
    config: CanonicalConfig,
    control_store: ControlStore,
    control: ControlBackup,
    data: &DataRoot,
) {
    use notarium_canonical::SqlBackendConfig;
    let backend = match &config.sql {
        SqlBackendConfig::Sqlite { .. } => "sqlite",
        SqlBackendConfig::Postgres { .. } => "postgres",
    };
    let (canonical, runtime) = CanonicalRuntime::open(config).await.unwrap();
    Box::pin(measure(&canonical, &control_store, &control, data, backend)).await;
    drop(control);
    control_store.close().await;
    runtime.shutdown().await.unwrap();
}

// Each measured capture increments the counter on entry and exit. A write
// overlaps if it started during a capture or crossed either boundary; it is
// strictly inside if it both started and finished within one capture window.
fn overlap(before: usize, after: usize) -> u64 {
    u64::from(before & 1 == 1 || before != after)
}

fn strictly_inside(before: usize, after: usize) -> u64 {
    u64::from(before == after && before & 1 == 1)
}

async fn measure(
    canonical: &CanonicalStore,
    control_store: &ControlStore,
    control: &ControlBackup,
    data: &DataRoot,
    backend: &'static str,
) {
    use notarium_control::{
        CancellationRegistry,
        service::{AuthenticationMode, ControlConfig, ControlService, SystemClock},
    };
    use notarium_core::receipt::AccountCommandIdentity;

    let configured = std::env::var("NOTARIUM_PAIRED_ARCHIVE_CAPTURES")
        .ok()
        .map(|count| {
            let parsed: usize = count.parse().unwrap();
            assert!((1..=1000).contains(&parsed));
            parsed
        });
    let tier = std::env::var("NOTARIUM_ARCHIVE_BENCH_TIER").unwrap_or_else(|_| "unrated".into());
    assert!(matches!(tier.as_str(), "high" | "medium" | "unrated"));
    if tier != "unrated" {
        assert_eq!(
            configured,
            Some(1000),
            "rated profiles require NOTARIUM_PAIRED_ARCHIVE_CAPTURES=1000"
        );
    }
    let (captures, space_counts): (usize, &[usize]) = match configured {
        Some(count) => (count, &[1, 64]),
        // Always run the single-Space smoke test in ordinary test runs.
        None => (3, &[1]),
    };

    let admin_id = admin_id();
    let control_service = Arc::new(
        ControlService::open(
            control_store.clone(),
            Arc::new(canonical.clone()),
            Arc::new(CancellationRegistry::new()),
            Arc::new(SystemClock),
            ControlConfig {
                authentication: AuthenticationMode::TrustedNone {
                    owner: admin_id.clone(),
                },
                resource_uri: "https://notarium.example/".into(),
                max_auth_spaces: 10,
                schedule_limits: control::RunLimits::HARD_CEILING,
            },
            budget(),
        )
        .await
        .unwrap(),
    );
    let admin_auth = control_service
        .trusted_none(
            PerimeterAttestation::attest_checked().with_human_management(),
            budget(),
        )
        .await
        .unwrap();
    let mut account_rev = control_service
        .whoami(AccountContext::new(admin_auth.clone(), budget()))
        .await
        .unwrap()
        .account_revision;
    let mut telemetry = control_service
        .telemetry_settings(AccountContext::new(admin_auth.clone(), budget()))
        .await
        .unwrap();

    let canonical_spools = data.staging().join("paired-canonical");
    canonical.set_backup_spool_dir(canonical_spools.clone());
    let control_spools = data.staging().join("control");
    let existing_control = artifact_files(&control_spools);
    let existing_canonical = BTreeSet::new();

    let mut targets = Vec::new();
    let mut under_limit = true;
    for &spaces in space_counts {
        for ordinal in targets.len()..spaces {
            let space = canonical
                .create_space(CreateSpaceSpec {
                    space_id: SpaceId::from_bytes(codec::ordered_id_16().unwrap()),
                    incarnation: HistoryIncarnation::from_bytes(codec::ordered_id_16().unwrap()),
                    root_folder_id: FolderId::from_bytes(codec::ordered_id_16().unwrap()),
                    slug: format!("paired-load-{ordinal}"),
                    kind: SpaceKind::Shared,
                    owner: admin_id.clone(),
                    active_epoch: LeaseEpoch::new(1).unwrap(),
                    initial_last_seq: SpaceSeq::ZERO,
                    created_at: None,
                })
                .await
                .unwrap();
            targets.push(write_target(canonical, space.scope, &admin_id).await);
        }

        let boundaries = Arc::new(AtomicUsize::new(0));
        // Each writer signals its first commit. Dropping the receiver stops
        // the writer, including when a peer fails or a capture panics.
        let (ctl_started, mut control_ready) = tokio::sync::watch::channel(false);
        let (can_started, mut canonical_ready) = tokio::sync::watch::channel(false);

        // Continuous ControlStore transactional writer exercising Control's
        // write barrier and WAL commits concurrently with paired backups.
        let ctl_service = control_service.clone();
        let ctl_auth = admin_auth.clone();
        let ctl_admin = admin_id.clone();
        let ctl_boundaries = boundaries.clone();
        let ctl_rev_in = account_rev;
        let ctl_settings_in = telemetry.clone();
        let control_task = tokio::spawn(async move {
            let mut commits = 0u64;
            let mut overlapping = 0u64;
            let mut inside = 0u64;
            let mut rev = ctl_rev_in;
            let mut settings = ctl_settings_in;
            while !ctl_started.is_closed() {
                let before = ctl_boundaries.load(Ordering::Acquire);
                let next = TelemetrySettings {
                    detailed_enabled: !settings.detailed_enabled,
                    ..settings
                };
                let committed = ctl_service
                    .update_telemetry_settings(
                        AccountContext::new(ctl_auth.clone(), budget()),
                        AccountMutation {
                            identity: AccountCommandIdentity {
                                actor: ctl_admin.clone(),
                                owner: ctl_admin.clone(),
                                key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
                                hash: ContentDigest::from_bytes([0; 32]),
                                expected: rev,
                            },
                            input: next,
                        },
                    )
                    .await
                    .unwrap();
                rev = committed.revision;
                settings = committed.value;
                commits += 1;
                let after = ctl_boundaries.load(Ordering::Acquire);
                overlapping += overlap(before, after);
                inside += strictly_inside(before, after);
                if commits == 1 {
                    ctl_started.send(true).unwrap();
                }
                tokio::task::yield_now().await;
            }
            (rev, settings, commits, overlapping, inside)
        });

        // Continuous CanonicalStore foreground writer rotating note and chat
        // writes across all active Spaces for the entire capture series.
        let can_store = canonical.clone();
        let can_owner = admin_id.clone();
        let can_boundaries = boundaries.clone();
        let mut can_targets = std::mem::take(&mut targets);
        let canonical_task = tokio::spawn(async move {
            let mut overlapping = 0u64;
            let mut inside = 0u64;
            let mut pair = 0usize;
            while !can_started.is_closed() {
                let before = can_boundaries.load(Ordering::Acquire);
                let index = pair % can_targets.len();
                let target = &mut can_targets[index];
                let scope = &target.scope;
                let note = NoteId::from_bytes(codec::ordered_id_16().unwrap());
                let slug = format!("load-{pair}-{}", note.as_str());
                can_store
                    .create_note(
                        auth(scope, &can_owner),
                        command(
                            scope,
                            &can_owner,
                            CreateNote {
                                folder_page: false,
                                note,
                                parent: None,
                                slug,
                                class: DocClass::UserDoc,
                                carrier: "# Foreground save\n".into(),
                            },
                        ),
                    )
                    .await
                    .unwrap();
                let between = can_boundaries.load(Ordering::Acquire);
                append_chat(&can_store, &can_owner, target, Vec::new()).await;
                let after = can_boundaries.load(Ordering::Acquire);
                overlapping += overlap(before, between);
                overlapping += overlap(between, after);
                inside += strictly_inside(before, between);
                inside += strictly_inside(between, after);
                pair += 1;
                if pair == 1 {
                    can_started.send(true).unwrap();
                }
                tokio::task::yield_now().await;
            }
            (can_targets, pair as u64 * 2, overlapping, inside)
        });

        tokio::time::timeout(Duration::from_secs(60), async {
            tokio::try_join!(control_ready.changed(), canonical_ready.changed())
        })
        .await
        .expect("writers must start within one minute")
        .expect("both writers must commit before the first capture");

        let mut confirmed = Vec::with_capacity(captures);
        let mut drained = Vec::with_capacity(captures);
        let mut writer_wait = Vec::with_capacity(captures);
        let mut total = Vec::with_capacity(captures);
        let mut last_backup = None;
        for iteration in 0..=captures {
            assert!(!control_task.is_finished(), "Control writer stopped early");
            assert!(
                !canonical_task.is_finished(),
                "Canonical writer stopped early"
            );
            let path = data
                .root()
                .join(format!("{backend}-{spaces}-{iteration}.zip"));
            if iteration > 0 {
                boundaries.fetch_add(1, Ordering::Release);
            }
            let started = std::time::Instant::now();
            let result = run_backup(
                authority(ServicePurpose::Backup),
                canonical,
                control,
                &path,
                BackupOptions::default(),
            )
            .await;
            let elapsed = started.elapsed();
            if iteration > 0 {
                boundaries.fetch_add(1, Ordering::Release);
            }
            if let Err(err) = &result {
                eprintln!("paired capture {iteration} of {backend}/{spaces} failed: {err:?}");
            }
            let backup = result.unwrap();
            if iteration > 0 {
                confirmed.push(backup.pause.confirmed.as_nanos() as u64);
                drained.push(backup.pause.including_drain.as_nanos() as u64);
                writer_wait.push(backup.pause.writer_wait.as_nanos() as u64);
                total.push(elapsed.as_nanos() as u64);
            }
            if iteration == captures {
                last_backup = Some(backup);
            } else {
                fs::remove_file(path).unwrap();
            }
            assert_eq!(artifact_files(&control_spools), existing_control);
            assert_eq!(artifact_files(&canonical_spools), existing_canonical);
        }

        drop((control_ready, canonical_ready));
        let (
            (next_rev, next_telemetry, ctl_commits, ctl_overlapping, ctl_inside),
            canonical_result,
        ) = tokio::try_join!(control_task, canonical_task).unwrap();
        account_rev = next_rev;
        telemetry = next_telemetry;
        let (next_targets, can_commits, can_overlapping, can_inside) = canonical_result;
        targets = next_targets;

        // No writer changes the set of Spaces during a series. Check the last
        // measured archive after stopping the load, outside all timed intervals.
        let backup = last_backup.unwrap();
        let report = Box::pin(run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Archive(open(&backup.path)),
            &data.keyring(),
            sqlite_backup_options(),
        ))
        .await
        .unwrap();
        assert_eq!(report.archive_digest, Some(backup.digest));
        assert_eq!(report.spaces, spaces);
        fs::remove_file(backup.path).unwrap();

        assert!(
            ctl_overlapping > 0,
            "{backend}/{spaces}: Control writer must commit concurrently during paired captures (total={ctl_commits})"
        );
        assert!(
            can_overlapping > 0,
            "{backend}/{spaces}: Canonical writer must commit concurrently during paired captures (total={can_commits})"
        );
        if tier != "unrated" {
            assert!(
                ctl_inside > 0,
                "{backend}/{spaces}: rated run must complete at least one Control write strictly inside a capture (overlapping={ctl_overlapping}, total={ctl_commits})"
            );
            assert!(
                can_inside > 0,
                "{backend}/{spaces}: rated run must complete at least one Canonical write strictly inside a capture (overlapping={can_overlapping}, total={can_commits})"
            );
            assert!(
                targets
                    .iter()
                    .all(|target| target.leaf > ThreadEntrySeq::ZERO)
            );
        }
        let confirmed = percentiles(confirmed);
        eprintln!(
            "{}",
            serde_json::json!({
                "backend": backend,
                "tier": tier,
                "spaces": report.spaces,
                "captures": captures,
                "control_commits": ctl_commits,
                "control_during_capture": ctl_overlapping,
                "control_inside_capture": ctl_inside,
                "canonical_writes": can_commits,
                "canonical_during_capture": can_overlapping,
                "canonical_inside_capture": can_inside,
                "confirmed_ns": confirmed,
                "including_drain_ns": percentiles(drained),
                "writer_wait_ns": percentiles(writer_wait),
                "full_backup_ns": percentiles(total),
            })
        );
        if tier != "unrated" {
            let limit = if backend == "postgres" && tier == "medium" {
                2_500_000
            } else {
                1_000_000
            };
            under_limit &= confirmed["p95"].as_u64().unwrap() < limit;
        }
    }
    assert!(
        under_limit,
        "{backend} paired pause exceeded the {tier} p95 threshold"
    );
}

pub(super) fn artifact_files(dir: &Path) -> BTreeSet<PathBuf> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return BTreeSet::new(),
        Err(err) => panic!("read backup spools at {}: {err}", dir.display()),
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|id| ArtifactId::parse_v1(id).is_ok())
        })
        .collect()
}

async fn append_chat(
    canonical: &CanonicalStore,
    owner: &PrincipalId,
    target: &mut WriteTarget,
    referenced_notes: Vec<NoteRef>,
) {
    let scope = &target.scope;
    let appended = canonical
        .append_chat(
            auth(scope, owner),
            command(
                scope,
                owner,
                AppendChat {
                    thread: target.thread.clone(),
                    parent: target.leaf,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Foreground append".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes,
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    target.leaf = appended.value.seq;
}

pub(super) async fn sample_chat(
    canonical: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    note_id: NoteId,
) -> ChatRead {
    let mut target = write_target(canonical, scope.clone(), owner).await;
    let reference = NoteRef {
        space_id: scope.space_id.clone(),
        note_id,
    };
    // Retain a superseded revision distinct from the creation and append
    // events so recovery can exercise its independent revision count check.
    canonical
        .fork_chat(
            auth(scope, owner),
            command(
                scope,
                owner,
                notarium_core::ports::ForkChat {
                    thread: target.thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                },
            ),
        )
        .await
        .unwrap();
    append_chat(canonical, owner, &mut target, vec![reference]).await;
    ChatRead {
        thread: target.thread,
        leaf: target.leaf,
        before: None,
        after: None,
        max_entries: PageLimit::new(1).unwrap(),
    }
}

// Both messages are stored in CAS. A NUL in a model reply selects the
// structured format, whose JSON preserves it without embedding a SQL NUL.
pub(super) async fn sample_model_bodies(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
) {
    use notarium_core::auth::ChatAudience;
    let mut target = write_target(store, scope.clone(), owner).await;
    append_chat(store, owner, &mut target, Vec::new()).await;
    let run = AgentRunId::from_bytes(codec::ordered_id_16().unwrap());
    let ctx = auth(scope, owner);
    let agent = ctx
        .auth()
        .for_agent_run(
            run.clone(),
            scope.space_id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    let ctx = SpaceContext::new(agent, scope.clone(), budget()).unwrap();
    assert_eq!(
        store
            .claim_active_run(
                ctx.clone(),
                ClaimChatRun {
                    thread: target.thread.clone(),
                    run: run.clone(),
                    expected_leaf: target.leaf,
                    previous_run: None,
                }
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed,
    );
    for suffix in ["", "\0"] {
        let reply = AppendChat {
            thread: target.thread.clone(),
            parent: target.leaf,
            kind: ChatEntryKind::Model,
            body: ChatInputBody::Text("x".repeat(40 * 1024) + suffix),
            tool_calls: Vec::new(),
            compacts_through: None,
            egress_delta: None,
            interruption: None,
            proposed_diff: None,
            proposed_effect: None,
            referenced_notes: Vec::new(),
            tainted: false,
        };
        let entry = store
            .append_chat(ctx.clone(), command(scope, owner, reply))
            .await
            .unwrap()
            .value;
        assert!(matches!(entry.body, ChatBody::Blob(_)));
        target.leaf = entry.seq;
    }
    assert_eq!(
        store
            .finish_run_if_queue_empty(
                ctx,
                ChatRunRequest {
                    thread: target.thread,
                    expected_run: run,
                }
            )
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared,
    );
}

pub(super) async fn check_restored_chat(
    canonical: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    read: &ChatRead,
    note_id: NoteId,
) {
    let branch = canonical
        .read_chat(auth(scope, owner), read.clone())
        .await
        .unwrap();
    assert_eq!(branch.thread.owner, *owner);
    assert_eq!(branch.thread.head, read.leaf);
    assert_eq!(branch.entries.len(), 1);
    assert_eq!(
        branch.entries[0].referenced_notes,
        [NoteRef {
            space_id: scope.space_id.clone(),
            note_id,
        }]
    );
    assert_eq!(
        branch.entries[0].body,
        ChatBody::Inline("Foreground append".into())
    );
}

struct WriteTarget {
    scope: HistoryScope,
    thread: ChatThreadId,
    leaf: ThreadEntrySeq,
}

async fn write_target(
    canonical: &CanonicalStore,
    scope: HistoryScope,
    owner: &PrincipalId,
) -> WriteTarget {
    let thread = ChatThreadId::from_bytes(codec::ordered_id_16().unwrap());
    canonical
        .create_chat(
            auth(&scope, owner),
            command(
                &scope,
                owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Foreground backup workload".into(),
                },
            ),
        )
        .await
        .unwrap();
    WriteTarget {
        scope,
        thread,
        leaf: ThreadEntrySeq::ZERO,
    }
}

fn command<T>(scope: &HistoryScope, owner: &PrincipalId, input: T) -> Mutation<T> {
    Mutation {
        identity: CommandIdentity {
            scope: scope.clone(),
            actor: owner.clone(),
            key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
            hash: ContentDigest::from_bytes([0; 32]),
        },
        preconditions: Preconditions::default(),
        input,
    }
}

pub(super) fn percentiles(mut samples: Vec<u64>) -> serde_json::Value {
    samples.sort_unstable();
    let rank = |percent: usize| samples[(samples.len() * percent).div_ceil(100).saturating_sub(1)];
    serde_json::json!({
        "p50": rank(50), "p95": rank(95), "p99": rank(99), "max": samples.last(),
    })
}
