use super::*;
use notarium_core::model::NoteRef;
use std::collections::BTreeSet;

const FOREGROUND_PAIRS: usize = 4;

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

pub(super) async fn capture_under_load(
    canonical: &CanonicalStore,
    control: &ControlBackup,
    data: &DataRoot,
    scope: &HistoryScope,
    owner: &PrincipalId,
    backend: &'static str,
) {
    let Ok(count) = std::env::var("NOTARIUM_PAIRED_ARCHIVE_CAPTURES") else {
        return;
    };
    let captures: usize = count.parse().unwrap();
    assert!((1..=1000).contains(&captures));
    let tier = std::env::var("NOTARIUM_ARCHIVE_BENCH_TIER").unwrap_or_else(|_| "unrated".into());
    assert!(matches!(tier.as_str(), "high" | "medium" | "unrated"));
    if tier != "unrated" {
        assert_eq!(captures, 1000);
    }
    let canonical_spools = data.staging().join("paired-canonical");
    canonical.set_backup_spool_dir(canonical_spools.clone());
    let control_spools = data.staging().join("control");
    let existing_control = artifact_files(&control_spools);
    let existing_canonical = BTreeSet::new();

    let mut targets = vec![write_target(canonical, scope.clone(), owner).await];
    let mut under_limit = true;
    for spaces in [1, 64] {
        if spaces > 1 {
            for ordinal in 1..spaces {
                let space = canonical
                    .create_space(CreateSpaceSpec {
                        space_id: SpaceId::from_bytes(codec::ordered_id_16().unwrap()),
                        incarnation: HistoryIncarnation::from_bytes(
                            codec::ordered_id_16().unwrap(),
                        ),
                        root_folder_id: FolderId::from_bytes(codec::ordered_id_16().unwrap()),
                        slug: format!("paired-load-{ordinal}"),
                        kind: SpaceKind::Shared,
                        owner: owner.clone(),
                        active_epoch: LeaseEpoch::new(1).unwrap(),
                        initial_last_seq: SpaceSeq::ZERO,
                        created_at: None,
                    })
                    .await
                    .unwrap();
                targets.push(write_target(canonical, space.scope, owner).await);
            }
        }
        let mut confirmed = Vec::with_capacity(captures);
        let mut drained = Vec::with_capacity(captures);
        let mut writer_wait = Vec::with_capacity(captures);
        let mut total = Vec::with_capacity(captures);
        for iteration in 0..=captures {
            let path = data
                .root()
                .join(format!("{backend}-{spaces}-{iteration}.zip"));
            // Keep offered workload independent of archive length. An
            // unlimited loop grows retained history fastest in slow samples.
            let capture = async {
                let started = std::time::Instant::now();
                let result = run_backup(
                    authority(ServicePurpose::Backup),
                    canonical,
                    control,
                    &path,
                    BackupOptions::default(),
                )
                .await;
                (result, started.elapsed())
            };
            let ((result, elapsed), ()) = tokio::join!(
                capture,
                foreground(canonical, owner, &mut targets, iteration * FOREGROUND_PAIRS,)
            );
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
            fs::remove_file(path).unwrap();
            assert_eq!(artifact_files(&control_spools), existing_control);
            assert_eq!(artifact_files(&canonical_spools), existing_canonical);
        }
        if tier != "unrated" {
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
                "backend": backend, "tier": tier, "spaces": spaces, "captures": captures,
                "foreground_writes": (captures + 1) * FOREGROUND_PAIRS * 2, "confirmed_ns": confirmed,
                "including_drain_ns": percentiles(drained), "writer_wait_ns": percentiles(writer_wait),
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

async fn foreground(
    canonical: &CanonicalStore,
    owner: &PrincipalId,
    targets: &mut [WriteTarget],
    first_pair: usize,
) {
    for pair in first_pair..first_pair + FOREGROUND_PAIRS {
        if pair != first_pair {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let index = pair % targets.len();
        let target = &mut targets[index];
        let scope = &target.scope;
        let note = NoteId::from_bytes(codec::ordered_id_16().unwrap());
        let slug = format!("load-{pair}-{}", note.as_str());
        canonical
            .create_note(
                auth(scope, owner),
                command(
                    scope,
                    owner,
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
        append_chat(canonical, owner, target, Vec::new()).await;
    }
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
