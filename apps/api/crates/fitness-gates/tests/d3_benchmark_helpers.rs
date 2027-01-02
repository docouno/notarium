#![forbid(unsafe_code)]

#[allow(
    dead_code,
    reason = "only budget and writer metrics helpers are exercised in this unit test target"
)]
#[path = "../examples/d3_benchmarks/budgets.rs"]
mod budgets;
#[path = "../examples/d3_benchmarks/chat_seed.rs"]
mod chat_seed;

use std::fs;

use budgets::{D3Budgets, WriterRunMetrics, within_rollback_limit};
use chat_seed::{CHAT_WINDOW, next_mutation, owner_ctx, random_16, seed_chat_windows};
use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
use notarium_core::{
    auth::SpaceKind,
    epoch::DataRoot,
    ids::{
        ChatThreadId, FolderId, HistoryIncarnation, InstallationId, LeaseEpoch, PrincipalId,
        SpaceId, SpaceSeq, ThreadEntrySeq,
    },
    ports::{ChatEntryKind, ChatPort, ChatRead, ChatThreadKind, CreateChat, PageLimit},
};

#[test]
fn rollback_limits_are_strict_and_selected_explicitly() {
    for (selected, name, sqlite, postgres) in [
        (None, "default", 25_000, None),
        (Some("high"), "high", 15_000, None),
        (Some("medium"), "medium", 25_000, None),
    ] {
        let args = selected.map_or_else(Vec::new, |tier| vec!["--tier".into(), tier.into()]);
        let budgets = D3Budgets::from_args(&args);
        assert_eq!(
            (budgets.tier, budgets.sqlite_us, budgets.postgres_us),
            (name, sqlite, postgres)
        );
        assert!(within_rollback_limit(
            f64::from(budgets.sqlite_us) - 0.001,
            Some(budgets.sqlite_us)
        ));
        assert!(!within_rollback_limit(
            f64::from(budgets.sqlite_us),
            Some(budgets.sqlite_us)
        ));
        assert!(within_rollback_limit(50_000.0, budgets.postgres_us));
        let serialized = serde_json::to_value(&budgets).expect("serialize D3Budgets");
        assert_eq!(serialized["sqlite_rollback_p95_limit_us"], sqlite);
        assert!(serialized["postgres_rollback_p95_limit_us"].is_null());
    }
}

#[tokio::test]
async fn chat_seeding_builds_branched_human_and_model_turns() {
    let dir = std::env::temp_dir().join(format!(
        "notarium-d3-chat-seed-test-{}",
        hex::encode(random_16())
    ));
    let _ = fs::remove_dir_all(&dir);
    let cfg = CanonicalConfig::local_default(
        InstallationId::from_bytes(random_16()),
        DataRoot::new(&dir),
    );
    let (store, runtime) = CanonicalRuntime::open(cfg)
        .await
        .expect("open sqlite store");
    let owner = PrincipalId::from_bytes([0x61; 16]);
    let space = store
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes([0x62; 16]),
            incarnation: HistoryIncarnation::from_bytes([0x63; 16]),
            root_folder_id: FolderId::from_bytes([0x64; 16]),
            slug: "d3-chat-seed-test".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let thread = ChatThreadId::from_bytes([0x65; 16]);
    store
        .create_chat(
            owner_ctx(&space.scope, owner.clone()),
            next_mutation(
                &space.scope,
                &owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "seed-test".to_owned(),
                },
            ),
        )
        .await
        .unwrap();
    let windows = seed_chat_windows(&store, &space.scope, &owner, &thread, 100, 3).await;
    assert_eq!(windows.len(), 3);
    let mut distinct_leaves = std::collections::BTreeSet::new();
    let mut roots = std::collections::BTreeSet::new();
    let mut branch_sets: Vec<(ThreadEntrySeq, std::collections::BTreeSet<ThreadEntrySeq>)> =
        Vec::new();
    let mut union_seqs = std::collections::BTreeSet::new();
    let full_limit = PageLimit::new(200).unwrap();
    for window in &windows {
        assert_eq!(window.len(), CHAT_WINDOW);
        let leaf = *window.back().unwrap();
        assert!(
            distinct_leaves.insert(leaf),
            "each seeded branch must terminate at a distinct leaf"
        );
        let full_branch = store
            .read_chat(
                owner_ctx(&space.scope, owner.clone()),
                ChatRead {
                    thread: thread.clone(),
                    leaf,
                    before: None,
                    after: None,
                    max_entries: full_limit,
                },
            )
            .await
            .unwrap();
        assert!(full_branch.entries.len() >= CHAT_WINDOW);
        let tail: Vec<_> = full_branch
            .entries
            .iter()
            .rev()
            .take(CHAT_WINDOW)
            .rev()
            .map(|e| e.seq)
            .collect();
        assert!(
            tail.iter().copied().eq(window.iter().copied()),
            "stored branch tail must match seeded window"
        );
        // Verify contiguous parent links and record common root ancestor.
        assert_eq!(full_branch.entries[0].parent, None);
        roots.insert(full_branch.entries[0].seq);
        for pair in full_branch.entries.windows(2) {
            assert_eq!(
                pair[1].parent,
                Some(pair[0].seq),
                "branch entries must form a valid parent chain"
            );
        }
        assert!(
            full_branch
                .entries
                .iter()
                .any(|e| matches!(e.kind, ChatEntryKind::Human)),
            "seeded branch must contain Human entries"
        );
        assert!(
            full_branch
                .entries
                .iter()
                .any(|e| matches!(e.kind, ChatEntryKind::Model)),
            "seeded branch must contain Model entries"
        );
        let seqs: std::collections::BTreeSet<_> =
            full_branch.entries.iter().map(|e| e.seq).collect();
        union_seqs.extend(seqs.iter().copied());
        branch_sets.push((leaf, seqs));
    }
    assert_eq!(
        roots.len(),
        1,
        "all seeded branches must share a single common root ancestor"
    );
    // Verify true tree branching (not sliding windows over a single linear chain):
    // no branch leaf may appear inside any other branch, and the union covers all 100 entries.
    for (i, (leaf, _)) in branch_sets.iter().enumerate() {
        for (j, (_, other_seqs)) in branch_sets.iter().enumerate() {
            if i != j {
                assert!(
                    !other_seqs.contains(leaf),
                    "branch {i} leaf {leaf:?} must not be an ancestor inside branch {j}"
                );
            }
        }
    }
    assert_eq!(
        union_seqs.len(),
        100,
        "union across all 3 seeded branches must cover all 100 entries"
    );
    for (i, (_, seqs)) in branch_sets.iter().enumerate() {
        assert!(
            seqs.len() < union_seqs.len(),
            "branch {i} length ({}) must be strictly smaller than total seeded entries ({})",
            seqs.len(),
            union_seqs.len()
        );
    }
    runtime.shutdown().await.unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn full_series_checks_strict_writer_chat_and_pause_limits() {
    for (selected, writer_floor, chat_us, pg_pause_us) in [
        (None, 500, 1_000, 3_500),
        (Some("high"), 500, 500, 2_000),
        (Some("medium"), 400, 1_000, 3_500),
    ] {
        let args = selected.map_or_else(Vec::new, |tier| vec!["--tier".into(), tier.into()]);
        let budgets = D3Budgets::from_args(&args);
        assert_eq!(budgets.writer_throughput_floor_mut_per_sec, writer_floor);
        let mut run = WriterRunMetrics {
            concurrent_readers: 200,
            measured_reads_completed: 1,
            measured_mutations: 1,
            unique_carrier_digests: 1,
            phase2_batch_count: 1,
            throughput_mut_per_sec: f64::from(writer_floor),
            ..Default::default()
        };
        assert!(!run.met_targets(budgets.writer_throughput_floor_mut_per_sec));
        run.throughput_mut_per_sec += 0.001;
        assert!(run.met_targets(budgets.writer_throughput_floor_mut_per_sec));
        run.reader_errors = 1;
        assert!(!run.met_targets(budgets.writer_throughput_floor_mut_per_sec));
        run.reader_errors = 0;
        run.measured_reads_completed = 0;
        assert!(!run.met_targets(budgets.writer_throughput_floor_mut_per_sec));
        assert!(budgets.chat_read_passes(f64::from(chat_us) - 0.001));
        assert!(!budgets.chat_read_passes(f64::from(chat_us)));
        for (backend, limit) in [
            ("sqlite_control_canonical", 1_000),
            ("postgres16_control_canonical", pg_pause_us),
        ] {
            assert!(budgets.confirmed_pause_passes(backend, f64::from(limit) - 0.001));
            assert!(!budgets.confirmed_pause_passes(backend, f64::from(limit)));
        }
        assert!(!budgets.confirmed_pause_passes("unknown", 0.0));
    }
}
