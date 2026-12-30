use super::{
    HeldPages, Projection, View, context, mutation,
    remote::{ModelProvider, SwitchingResolver},
};
use crate::{
    REDACTED, acknowledged, assert_absent, note, query,
    storage::{
        sample_folder_id, sample_incarnation, sample_note_id, sample_principal_id, sample_space_id,
    },
};
use notarium_canonical::{CanonicalStore, CreateFolderSpec, CreateSpaceSpec};
use notarium_core::{
    DomainError, DomainResult,
    auth::SpaceKind,
    classes::DocClass,
    epoch::{DataRoot, SearchIndexKind},
    error::{PortError, ValidationReason},
    ids::{ChatThreadId, FolderId, LeaseEpoch, NoteId, SpaceSeq, ThreadEntrySeq},
    model::{DenseNodeId, DenseNodeIter, HistoryScope, Lifecycle, SnapshotCut},
    ports::{
        AppendChat, ChatEntryKind, ChatInputBody, ChatPort, ChatRead, ChatThreadKind, CreateChat,
        DeleteDisposition, DeleteNote, NoteCard, NoteWritePort, PageLimit, PortFuture, RecallQuery,
        RedactChatEntry, SearchPort, ServiceAuthority, ServicePurpose, SpaceContext,
        StructuralReadPort, StructuralSnapshot,
    },
    query::FieldFilterAstV1,
    receipt::{AwaitWatermarks, CausalBasis, MutationReceiptToken, ReceiptSet},
};
use notarium_search::{
    SearchDependencies, SearchEngine,
    config::{SearchConfig, VectorMode},
    layout::SearchLayout,
    ports::SearchDocumentTarget,
};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::{
    collections::BTreeSet,
    fs,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub async fn run_all(store: Arc<CanonicalStore>, root: DataRoot) {
    trashed_folder_hidden_in_overlay_and_authorized_documents(store.clone(), root.clone()).await;
    exact_overlay_zero_grace_and_concurrent_align_convergence(store.clone(), root.clone()).await;
    redaction_incomplete_cleanup_during_model_refresh_blocks_ack(store.clone(), root.clone()).await;
    purge_resync_during_embedding_repair_recovers_cleanly(store.clone(), root.clone()).await;
    trash_and_restore_during_seed_recovers_cleanly(store.clone(), root.clone()).await;
    stray_files_and_orphan_tmps_do_not_break_reopen_or_scrub(store.clone(), root.clone()).await;
    empty_query_preserves_exact_causal_and_stale_incarnation(store.clone(), root.clone()).await;
    concurrent_trash_during_search_and_recall_skips_vanished_notes(store.clone(), root.clone())
        .await;
    search_batch_truncation_timeout_subdivision_and_overlay_cumulative_cap(store, root).await;
}

async fn trashed_folder_hidden_in_overlay_and_authorized_documents(
    store: Arc<CanonicalStore>,
    root: DataRoot,
) {
    let tag = 0xe1;
    let owner = sample_principal_id(tag);
    let root_folder = sample_folder_id(tag);
    let nested = sample_folder_id(tag + 1);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: root_folder.clone(),
            slug: "reg-trashed-folder".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let (_, folder_rev, _) = store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: lease,
            folder_id: nested.clone(),
            parent: Some(root_folder.clone()),
            slug: "hidden-branch".into(),
            display_name: "Hidden branch".into(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let hidden = sample_note_id(tag);
    let (written, revisions) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![note(&hidden, &nested, "Hidden note", "trashedfoldermarker")],
        )
        .await
        .unwrap();
    let revision = revisions[0].1.clone();
    let (_, trash_seq) = store
        .set_folder_lifecycle(
            &scope,
            lease,
            &nested,
            &folder_rev,
            Lifecycle::Trashed,
            &owner,
            None,
        )
        .await
        .unwrap();

    let ctx = context(&scope, &owner);
    let authority = ServiceAuthority::admit(ServicePurpose::Search);
    let overlay_rows = store
        .read_note_revisions_for_overlay(
            &authority,
            ctx.clone(),
            trash_seq,
            vec![(hidden.clone(), revision.clone())],
            CanonicalStore::MAX_OVERLAY_HYDRATE_BYTES,
        )
        .await
        .unwrap();
    assert_eq!(overlay_rows.len(), 1);
    assert!(
        overlay_rows[0].1.is_none(),
        "trashed ancestor folder must hide note in read_note_revisions_for_overlay"
    );

    let auth_docs = store
        .read_authorized_documents_for_search_bounded(
            ctx.clone(),
            vec![SearchDocumentTarget {
                note_id: hidden.clone(),
                revision,
                projected_at: None,
            }],
            16 * 1024 * 1024,
        )
        .await
        .unwrap();
    assert_eq!(auth_docs.len(), 1);
    assert!(
        auth_docs[0].is_none(),
        "trashed ancestor folder must hide note in read_authorized_documents_for_search"
    );

    let mut view = View::new(scope.clone(), root_folder.clone());
    view.folder(nested.clone(), root_folder);
    view.index(hidden.clone(), nested);
    view.advance(trash_seq);
    let projection = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view),
        live: RwLock::new(BTreeSet::from([hidden])),
    });
    let engine = SearchEngine::start(
        SearchConfig::new(root.clone(), VectorMode::Disabled),
        SearchDependencies::new(store.clone(), projection),
    );
    engine.start_space(scope.clone()).unwrap();
    acknowledged(&store, &root, &scope, trash_seq).await;
    assert!(
        engine
            .search(ctx.clone(), query("trashedfoldermarker"))
            .await
            .unwrap()
            .hits
            .is_empty()
    );
    let mut exact = query("trashedfoldermarker");
    exact.causal = CausalBasis::Exact(
        ReceiptSet::new([MutationReceiptToken::new(scope, written.last_seq).unwrap()]).unwrap(),
    );
    assert!(engine.search(ctx, exact).await.unwrap().hits.is_empty());
    engine.shutdown().await;
}

async fn exact_overlay_zero_grace_and_concurrent_align_convergence(
    store: Arc<CanonicalStore>,
    root: DataRoot,
) {
    let tag = 0xe3;
    let owner = sample_principal_id(tag);
    let folder = sample_folder_id(tag);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: folder.clone(),
            slug: "reg-exact-align".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let seed_id = sample_note_id(tag);
    let mut corpus = vec![note(&seed_id, &folder, "Base note", "alignbasetoken")];
    let mut view = View::new(scope.clone(), folder.clone());
    let mut live = BTreeSet::from([seed_id.clone()]);
    view.index(seed_id.clone(), folder.clone());
    // Background documents give a common base term more weight than any term
    // scored in isolation against the two receipt rows.
    for index in 1..=40 {
        let id = sample_note_id(index);
        let text = match index {
            1..=9 => "violet blue cedar maple quartz amber silver copper",
            10 => "violet cedar onyx silver",
            11 => "quartz amber oldrevisionmarker",
            _ => "untouched background",
        };
        corpus.push(note(&id, &folder, "Colour", text));
        view.index(id.clone(), folder.clone());
        live.insert(id);
    }
    let (seeded, _) = store
        .commit_synthetic_note_batch_for_test(&scope, lease, &owner, corpus)
        .await
        .unwrap();
    view.advance(seeded.last_seq);
    let projection = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view),
        live: RwLock::new(live),
    });
    let pages = Arc::new(HeldPages::new(store.clone()));
    let mut deps = SearchDependencies::new(store.clone(), projection.clone());
    deps.changes = pages.clone();
    let mut config = SearchConfig::new(root.clone(), VectorMode::Disabled);
    config.causal_wait_budget = Duration::from_secs(2);
    let engine = Arc::new(SearchEngine::start(config, deps));
    engine.start_space(scope.clone()).unwrap();
    acknowledged(&store, &root, &scope, seeded.last_seq).await;

    // Hold catch-up so indexed == projected < required; Exact must hit overlay
    // immediately without waiting on the causal grace timer.
    pages.hold(seeded.last_seq);
    let fresh_id = sample_note_id(tag + 1);
    let (fresh, _) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![
                note(
                    &fresh_id,
                    &folder,
                    "Fresh note",
                    "fastoverlaytoken violet blue opal quartz",
                ),
                note(&sample_note_id(11), &folder, "Colour", "garnet"),
            ],
        )
        .await
        .unwrap();
    projection.live.write().unwrap().insert(fresh_id.clone());
    let ctx = context(&scope, &owner);
    let mut exact = query("fastoverlaytoken");
    exact.causal = CausalBasis::Exact(
        ReceiptSet::new([MutationReceiptToken::new(scope.clone(), fresh.last_seq).unwrap()])
            .unwrap(),
    );
    let mut quorum = query("violet blue orange");
    quorum.top_k = PageLimit::new(20).unwrap();
    quorum.causal = exact.causal.clone();
    let started = std::time::Instant::now();
    let res = engine.search(ctx.clone(), exact).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "exact receipt overlay unexpectedly stalled: {:?}",
        started.elapsed()
    );
    assert_eq!(res.hits.len(), 1);
    assert_eq!(
        res.hits[0].card.document.provenance().reference().note_id,
        fresh_id
    );

    let note_ids = |result: notarium_core::ports::SearchResult| -> BTreeSet<NoteId> {
        result
            .hits
            .into_iter()
            .map(|hit| hit.card.document.provenance().reference().note_id.clone())
            .collect()
    };
    let overlay_quorum = note_ids(engine.search(ctx.clone(), quorum.clone()).await.unwrap());
    assert_eq!(overlay_quorum.len(), 10);
    assert!(!overlay_quorum.contains(&sample_note_id(10)));

    // Each query has nine strict matches and one remaining fallback slot.
    // A rare term wins in a fresh receipt, in the base, and in a replacement
    // receipt whose old revision would otherwise qualify as a strict hit.
    let cases = [
        ("cedar maple opal", fresh_id.clone()),
        ("quartz amber onyx", sample_note_id(10)),
        ("silver copper garnet", sample_note_id(11)),
    ];
    let check_fallback = async || {
        for (text, winner) in &cases {
            let mut request = quorum.clone();
            request.text = (*text).to_owned();
            let result = engine.search(ctx.clone(), request).await.unwrap();
            assert_eq!(result.hits.len(), 10, "{text}");
            assert_eq!(
                &result.hits[9]
                    .card
                    .document
                    .provenance()
                    .reference()
                    .note_id,
                winner,
                "{text}"
            );
            let expected: BTreeSet<_> = (1..=9)
                .map(sample_note_id)
                .chain([winner.clone()])
                .collect();
            assert_eq!(note_ids(result), expected, "{text}");
        }
    };
    check_fallback().await;

    // Release catch-up and exercise concurrent writes alongside parallel reads
    // to verify align converges without DeadlineExceeded.
    {
        let mut snap = projection.snapshot.write().unwrap();
        snap.index(fresh_id, folder.clone());
        snap.advance(fresh.last_seq);
    }
    pages.release();
    acknowledged(&store, &root, &scope, fresh.last_seq).await;

    check_fallback().await;
    let caught_up_quorum = note_ids(engine.search(ctx.clone(), quorum).await.unwrap());
    assert_eq!(caught_up_quorum, overlay_quorum);

    let writer_store = store.clone();
    let writer_scope = scope.clone();
    let writer_folder = folder.clone();
    let writer_owner = owner.clone();
    let writer_proj = projection.clone();
    let writer = tokio::spawn(async move {
        for idx in 0u8..20 {
            let (range, _) = writer_store
                .commit_synthetic_note_batch_for_test(
                    &writer_scope,
                    lease,
                    &writer_owner,
                    vec![note(
                        &seed_id,
                        &writer_folder,
                        "Base note",
                        &format!("alignbasetoken iteration {idx}"),
                    )],
                )
                .await
                .unwrap();
            writer_proj
                .snapshot
                .write()
                .unwrap()
                .advance(range.last_seq);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    for _ in 0..20 {
        let current_seq = projection.snapshot.read().unwrap().cut().projected_seq;
        let mut await_req = query("alignbasetoken");
        await_req.causal =
            CausalBasis::Await(AwaitWatermarks::from_receipts([MutationReceiptToken::new(
                scope.clone(),
                current_seq,
            )
            .unwrap()]));
        let res = engine
            .search(ctx.clone(), await_req)
            .await
            .expect("align must converge under concurrent writes without DeadlineExceeded");
        assert!(!res.hits.is_empty());
    }
    writer.await.unwrap();

    // Arc<SearchEngine>::shutdown(&self) must complete even with live clones.
    let _held_clone = Arc::clone(&engine);
    engine.shutdown().await;
}

async fn redaction_incomplete_cleanup_during_model_refresh_blocks_ack(
    store: Arc<CanonicalStore>,
    root: DataRoot,
) {
    let tag = 0xe5;
    let owner = sample_principal_id(tag);
    let folder = sample_folder_id(tag);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: folder.clone(),
            slug: "reg-redact-refresh".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let ctx = context(&scope, &owner);
    let note_id = sample_note_id(tag);
    let (seeded, _) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![note(
                &note_id,
                &folder,
                "Pinned reader note",
                "pinreaderterm",
            )],
        )
        .await
        .unwrap();
    let thread = ChatThreadId::from_bytes([tag; 16]);
    store
        .create_chat(
            ctx.clone(),
            mutation(
                &ctx,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Redaction during refresh".into(),
                },
            ),
        )
        .await
        .unwrap();
    let appended = store
        .append_chat(
            ctx.clone(),
            mutation(
                &ctx,
                AppendChat {
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    egress_delta: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text(REDACTED.into()),
                    referenced_notes: vec![],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    let expected_thread_revision = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: appended.value.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap()
        .thread
        .revision;

    let mut view = View::new(scope.clone(), folder.clone());
    view.index(note_id.clone(), folder);
    view.advance(appended.receipt.seq());
    let projection = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view),
        live: RwLock::new(BTreeSet::from([note_id])),
    });
    let resolver = Arc::new(SwitchingResolver::new(5, 512));
    let provider = Arc::new(ModelProvider::default());
    let start = || {
        let mut deps = SearchDependencies::new(store.clone(), projection.clone());
        deps.model_resolver = Some(resolver.clone());
        deps.providers = Some(provider.clone());
        Arc::new(SearchEngine::start(
            SearchConfig::new(root.clone(), VectorMode::RemoteOnly),
            deps,
        ))
    };
    let engine = start();
    engine.start_space(scope.clone()).unwrap();
    let initial = acknowledged(&store, &root, &scope, appended.receipt.seq()).await;
    assert_eq!(initial.vector_seq, Some(appended.receipt.seq()));
    assert!(!initial.embeddings_pending);
    assert!(seeded.last_seq < appended.receipt.seq());
    engine.shutdown().await;

    // Register an extra managed path before reopening so Tantivy loads it into
    // `ManagedDirectory` while `open_disk` still sees only regular files.
    let layout = SearchLayout::open(&root, scope.clone()).unwrap();
    let initial_dir = layout.index_dir(&initial).unwrap();
    let managed_path = initial_dir.join(".managed.json");
    let mut managed: Vec<String> =
        serde_json::from_slice(&fs::read(&managed_path).unwrap()).unwrap();
    managed.push("stale_obsolete.term".to_owned());
    fs::write(&managed_path, serde_json::to_vec(&managed).unwrap()).unwrap();

    let engine = start();
    engine.start_space(scope.clone()).unwrap();
    assert_eq!(
        engine
            .search(ctx.clone(), query("pinreaderterm"))
            .await
            .unwrap()
            .hits
            .len(),
        1
    );

    // Hold a ModelRefresh mid-provider call so the redaction event runs while
    // ModelRefresh is active and cannot race with `BgDone(ModelRefresh)`.
    provider.block_next_part.store(true, Ordering::SeqCst);
    resolver.provider.store(6, Ordering::SeqCst);
    let _ = engine
        .search(ctx.clone(), query("pinreaderterm"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), provider.part_started.notified())
        .await
        .unwrap();

    // Plant a non-empty directory at the registered managed path after reopen
    // so `collect_obsolete` returns `LexicalError::IncompleteCleanup` (EISDIR)
    // once `publisher.drain()` completes. Locking it read-only on non-root Unix
    // also pauses `build::scrub` after manifest invalidation so we can observe
    // the watermark staying below `redacted.receipt.seq()`.
    #[cfg(unix)]
    struct ReadOnlyDirGuard(std::path::PathBuf);
    #[cfg(unix)]
    impl ReadOnlyDirGuard {
        fn lock(path: std::path::PathBuf) -> Self {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
            Self(path)
        }
    }
    #[cfg(unix)]
    impl Drop for ReadOnlyDirGuard {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let blocker_dir = initial_dir.join("stale_obsolete.term");
    fs::create_dir(&blocker_dir).unwrap();
    fs::write(blocker_dir.join("hold"), b"pinned obsolete entry").unwrap();
    #[cfg(unix)]
    let non_root_unix = fs::metadata(&blocker_dir)
        .map(|meta| meta.uid() != 0)
        .unwrap_or(false);
    #[cfg(not(unix))]
    let non_root_unix = false;
    #[cfg(unix)]
    let blocker_guard = non_root_unix.then(|| ReadOnlyDirGuard::lock(blocker_dir.clone()));

    let redacted = store
        .redact_chat_entry(
            ctx.clone(),
            mutation(
                &ctx,
                RedactChatEntry {
                    thread,
                    entry: appended.value.seq,
                    expected_thread_revision,
                },
            ),
        )
        .await
        .unwrap();
    projection
        .snapshot
        .write()
        .unwrap()
        .advance(redacted.receipt.seq());

    // No reader is pinned, so `publisher.drain()` finishes immediately and
    // `collect_obsolete` returns `IncompleteCleanup`, cancelling `ModelRefresh`
    // and entering `build::scrub` without advancing the watermark.
    if non_root_unix {
        tokio::time::timeout(Duration::from_secs(8), async {
            while !matches!(layout.search_manifest(), Ok(None)) {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("IncompleteCleanup must trigger scrub and invalidate manifest");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            store
                .min_consumer_watermark(&scope.space_id, &scope.incarnation)
                .is_none_or(|seq| seq < redacted.receipt.seq()),
            "redaction watermark advanced while IncompleteCleanup scrub remained blocked"
        );
        assert!(blocker_dir.exists());
        #[cfg(unix)]
        drop(blocker_guard);
    }

    acknowledged(&store, &root, &scope, redacted.receipt.seq()).await;
    assert!(
        !blocker_dir.exists(),
        "IncompleteCleanup must scrub and rebuild the dirty Tantivy generation"
    );
    assert_absent(
        &root.search(&scope.space_id, SearchIndexKind::Tantivy),
        REDACTED,
    );
    engine.shutdown().await;
}

async fn purge_resync_during_embedding_repair_recovers_cleanly(
    store: Arc<CanonicalStore>,
    root: DataRoot,
) {
    let tag = 0xe7;
    let owner = sample_principal_id(tag);
    let folder = sample_folder_id(tag);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: folder.clone(),
            slug: "reg-purge-repair".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let victim = sample_note_id(tag);
    let survivor = sample_note_id(tag + 1);
    let (seeded, revisions) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![
                note(&victim, &folder, "Victim", "purgedrepairsecret"),
                note(&survivor, &folder, "Survivor", "survivingrepairtoken"),
            ],
        )
        .await
        .unwrap();
    let mut view = View::new(scope.clone(), folder.clone());
    view.index(victim.clone(), folder.clone());
    view.index(survivor.clone(), folder);
    view.advance(seeded.last_seq);
    let projection = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view),
        live: RwLock::new(BTreeSet::from([victim.clone(), survivor.clone()])),
    });
    let resolver = Arc::new(SwitchingResolver::new(5, 512));
    let provider = Arc::new(ModelProvider::default());
    provider.fail_indexing.store(true, Ordering::SeqCst);
    let mut deps = SearchDependencies::new(store.clone(), projection.clone());
    deps.model_resolver = Some(resolver);
    deps.providers = Some(provider.clone());
    let engine = SearchEngine::start(
        SearchConfig::new(root.clone(), VectorMode::RemoteOnly),
        deps,
    );
    engine.start_space(scope.clone()).unwrap();
    let pending = acknowledged(&store, &root, &scope, seeded.last_seq).await;
    assert!(pending.embeddings_pending);

    // Let repair start and hold it mid-provider call while purging victim.
    provider.block_next_part.store(true, Ordering::SeqCst);
    provider.fail_indexing.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(10), provider.part_started.notified())
        .await
        .unwrap();

    let ctx = context(&scope, &owner);
    let mut purge_req = mutation(
        &ctx,
        DeleteNote {
            note: victim.clone(),
            disposition: DeleteDisposition::Purge,
        },
    );
    purge_req.preconditions.revision = Some(revisions[0].1.clone());
    let purged = store.delete_note(ctx.clone(), purge_req).await.unwrap();
    projection.live.write().unwrap().remove(&victim);
    projection
        .snapshot
        .write()
        .unwrap()
        .advance(purged.receipt.seq());
    provider.release_part.notify_one();

    acknowledged(&store, &root, &scope, purged.receipt.seq()).await;
    let layout = SearchLayout::open(&root, scope.clone()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(Some(manifest)) = layout.search_manifest()
                && manifest.tantivy_seq >= purged.receipt.seq()
                && manifest.vector_seq.is_some()
                && !manifest.embeddings_pending
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("repair must recover from PurgeResync without InvalidCutoff stall");

    assert_absent(
        &root.search(&scope.space_id, SearchIndexKind::Tantivy),
        "purgedrepairsecret",
    );
    let res = engine
        .search(ctx, query("survivingrepairtoken"))
        .await
        .unwrap();
    assert_eq!(res.hits.len(), 1);
    assert_eq!(
        res.hits[0].card.document.provenance().reference().note_id,
        survivor
    );
    engine.shutdown().await;
}

async fn trash_and_restore_during_seed_recovers_cleanly(
    store: Arc<CanonicalStore>,
    root: DataRoot,
) {
    let tag = 0xe9;
    let owner = sample_principal_id(tag);
    let folder = sample_folder_id(tag);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: folder.clone(),
            slug: "reg-trash-restore".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let note_id = sample_note_id(tag);
    let (seeded, revisions) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![note(
                &note_id,
                &folder,
                "Flapping note",
                "trashrestoretoken",
            )],
        )
        .await
        .unwrap();
    let mut view = View::new(scope.clone(), folder.clone());
    view.index(note_id.clone(), folder);
    view.advance(seeded.last_seq);
    let projection = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view),
        live: RwLock::new(BTreeSet::from([note_id.clone()])),
    });
    let resolver = Arc::new(SwitchingResolver::new(5, 512));
    let provider = Arc::new(ModelProvider::default());
    provider.block_next_part.store(true, Ordering::SeqCst);
    let mut deps = SearchDependencies::new(store.clone(), projection.clone());
    deps.model_resolver = Some(resolver);
    deps.providers = Some(provider.clone());
    let engine = SearchEngine::start(
        SearchConfig::new(root.clone(), VectorMode::RemoteOnly),
        deps,
    );
    engine.start_space(scope.clone()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), provider.part_started.notified())
        .await
        .unwrap();

    // Trash and immediately restore the note while vector seeding is in flight.
    let ctx = context(&scope, &owner);
    let mut trash_req = mutation(
        &ctx,
        DeleteNote {
            note: note_id.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    trash_req.preconditions.revision = Some(revisions[0].1.clone());
    let trashed = store.delete_note(ctx.clone(), trash_req).await.unwrap();
    let mut restore_req = mutation(
        &ctx,
        DeleteNote {
            note: note_id.clone(),
            disposition: DeleteDisposition::Restore,
        },
    );
    restore_req.preconditions.revision = Some(trashed.value.revision);
    let restored = store.delete_note(ctx.clone(), restore_req).await.unwrap();
    projection
        .snapshot
        .write()
        .unwrap()
        .advance(restored.receipt.seq());
    provider.release_part.notify_one();

    acknowledged(&store, &root, &scope, restored.receipt.seq()).await;
    let layout = SearchLayout::open(&root, scope.clone()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(Some(manifest)) = layout.search_manifest()
                && manifest.tantivy_seq >= restored.receipt.seq()
                && manifest.vector_seq.is_some()
                && !manifest.embeddings_pending
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Trash -> Restore during seed must converge without Inconsistent failure");

    let hits = engine
        .search(ctx, query("trashrestoretoken"))
        .await
        .unwrap()
        .hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].card.document.provenance().reference().note_id,
        note_id
    );
    engine.shutdown().await;
}

async fn stray_files_and_orphan_tmps_do_not_break_reopen_or_scrub(
    store: Arc<CanonicalStore>,
    root: DataRoot,
) {
    let tag = 0xeb;
    let owner = sample_principal_id(tag);
    let folder = sample_folder_id(tag);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: folder.clone(),
            slug: "reg-stray-files".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let note_id = sample_note_id(tag);
    let (seeded, revisions) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![note(&note_id, &folder, "Stray tolerance", "strayfiletoken")],
        )
        .await
        .unwrap();
    let mut view = View::new(scope.clone(), folder.clone());
    view.index(note_id.clone(), folder);
    view.advance(seeded.last_seq);
    let projection = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view),
        live: RwLock::new(BTreeSet::from([note_id.clone()])),
    });
    let start = || {
        SearchEngine::start(
            SearchConfig::new(
                root.clone(),
                VectorMode::DeterministicTest { dimension: 64 },
            ),
            SearchDependencies::new(store.clone(), projection.clone()),
        )
    };
    let engine = start();
    engine.start_space(scope.clone()).unwrap();
    let initial = acknowledged(&store, &root, &scope, seeded.last_seq).await;
    assert_eq!(initial.vector_seq, Some(seeded.last_seq));
    assert!(!initial.embeddings_pending);
    engine.shutdown().await;

    // Plant non-symlink stray files (.DS_Store and orphan *.tmp) in tantivy/
    // and vector/ directories before reopening.
    let tantivy_dir = root.search(&scope.space_id, SearchIndexKind::Tantivy);
    let vector_dir = root.search(&scope.space_id, SearchIndexKind::Vector);
    fs::write(tantivy_dir.join(".DS_Store"), b"finder metadata").unwrap();
    fs::write(tantivy_dir.join("orphan.tmp"), b"interrupted write").unwrap();
    fs::write(vector_dir.join(".DS_Store"), b"finder metadata").unwrap();
    fs::write(vector_dir.join("orphan.tmp"), b"interrupted write").unwrap();
    for entry in fs::read_dir(&vector_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            fs::write(path.join("segment.tmp"), b"partial segment").unwrap();
        }
    }

    // Reopening with stray non-symlink files must succeed cleanly.
    let ctx = context(&scope, &owner);
    let engine = start();
    engine.start_space(scope.clone()).unwrap();
    let reopened = engine
        .search(ctx.clone(), query("strayfiletoken"))
        .await
        .unwrap();
    assert_eq!(reopened.hits.len(), 1);
    assert_eq!(
        reopened.hits[0]
            .card
            .document
            .provenance()
            .reference()
            .note_id,
        note_id
    );

    // Triggering a purge scrub must clean everything without failing on stray files.
    let mut purge_req = mutation(
        &ctx,
        DeleteNote {
            note: note_id.clone(),
            disposition: DeleteDisposition::Purge,
        },
    );
    purge_req.preconditions.revision = Some(revisions[0].1.clone());
    let purged = store.delete_note(ctx.clone(), purge_req).await.unwrap();
    projection.live.write().unwrap().remove(&note_id);
    projection
        .snapshot
        .write()
        .unwrap()
        .advance(purged.receipt.seq());
    acknowledged(&store, &root, &scope, purged.receipt.seq()).await;
    assert_absent(&tantivy_dir, "strayfiletoken");
    assert!(
        engine
            .search(ctx, query("strayfiletoken"))
            .await
            .unwrap()
            .hits
            .is_empty()
    );
    engine.shutdown().await;
}

async fn empty_query_preserves_exact_causal_and_stale_incarnation(
    store: Arc<CanonicalStore>,
    root: DataRoot,
) {
    let tag = 0xed;
    let owner = sample_principal_id(tag);
    let root_folder = sample_folder_id(tag);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: root_folder.clone(),
            slug: "reg-empty-exact".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let note_id = sample_note_id(tag);
    let (seeded, _) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![note(&note_id, &root_folder, "Seed", "emptyexactseed")],
        )
        .await
        .unwrap();
    let mut view = View::new(scope.clone(), root_folder.clone());
    view.index(note_id.clone(), root_folder.clone());
    view.advance(seeded.last_seq);
    let projection = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view),
        live: RwLock::new(BTreeSet::from([note_id])),
    });
    let engine = SearchEngine::start(
        SearchConfig::new(root, VectorMode::Disabled),
        SearchDependencies::new(store.clone(), projection.clone()),
    );
    engine.start_space(scope.clone()).unwrap();
    let ctx = context(&scope, &owner);

    let stale_scope = HistoryScope {
        space_id: scope.space_id.clone(),
        incarnation: sample_incarnation(tag + 1),
    };
    let stale_receipt =
        ReceiptSet::new([
            MutationReceiptToken::new(stale_scope, SpaceSeq::new(1).unwrap()).unwrap(),
        ])
        .unwrap();

    // Punctuation-only query (`empty_query == true`) must still reject stale incarnation receipts.
    let mut empty_stale = query("---");
    empty_stale.folder = Some(root_folder.clone());
    empty_stale.causal = CausalBasis::Exact(stale_receipt.clone());
    let err = engine
        .search(ctx.clone(), empty_stale)
        .await
        .expect_err("empty_query must reject stale incarnation receipt");
    assert!(matches!(
        err,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
    ));

    // Encrypted-only query must also reject stale incarnation receipts.
    let mut enc_stale = query("anything");
    enc_stale.classes = BTreeSet::from([DocClass::EncryptedNote]);
    enc_stale.causal = CausalBasis::Exact(stale_receipt);
    let err = engine
        .search(ctx.clone(), enc_stale)
        .await
        .expect_err("encrypted_only must reject stale incarnation receipt");
    assert!(matches!(
        err,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
    ));

    // Exact receipt for a newly created folder must be honoured on empty_query
    // and encrypted_only early exits rather than reading a stale projection cut.
    let new_folder = sample_folder_id(tag + 1);
    let (_, _, folder_seq) = store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: lease,
            folder_id: new_folder.clone(),
            parent: Some(root_folder.clone()),
            slug: "fresh-folder".into(),
            display_name: "Fresh folder".into(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let proj_bg = projection.clone();
    let folder_bg = new_folder.clone();
    let root_bg = root_folder.clone();
    let advance_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let mut snap = proj_bg.snapshot.write().unwrap();
        snap.folder(folder_bg, root_bg);
        snap.advance(folder_seq);
    });
    let folder_receipt =
        ReceiptSet::new([MutationReceiptToken::new(scope.clone(), folder_seq).unwrap()]).unwrap();
    let mut empty_exact = query("---");
    empty_exact.folder = Some(new_folder);
    empty_exact.causal = CausalBasis::Exact(folder_receipt);
    let empty_res = engine.search(ctx.clone(), empty_exact).await.unwrap();
    assert!(empty_res.cut.projected_seq >= folder_seq);
    assert!(empty_res.hits.is_empty());
    advance_task.await.unwrap();

    // Use a separate delayed folder and seq so encrypted_only independently
    // proves waiting on CausalBasis::Exact rather than reusing the advanced cut.
    let enc_folder = sample_folder_id(tag + 2);
    let (_, _, enc_folder_seq) = store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: lease,
            folder_id: enc_folder.clone(),
            parent: Some(root_folder.clone()),
            slug: "fresh-encrypted-folder".into(),
            display_name: "Fresh encrypted folder".into(),
            is_project: false,
            project_slug: None,
            actor: owner,
            timestamp: None,
        })
        .await
        .unwrap();
    assert!(
        projection.snapshot.read().unwrap().cut().projected_seq < enc_folder_seq,
        "projection must lag behind enc_folder_seq before enc_exact waits on it"
    );
    let enc_proj_bg = projection.clone();
    let enc_folder_bg = enc_folder.clone();
    let enc_root_bg = root_folder;
    let enc_advance_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let mut snap = enc_proj_bg.snapshot.write().unwrap();
        snap.folder(enc_folder_bg, enc_root_bg);
        snap.advance(enc_folder_seq);
    });
    let enc_folder_receipt =
        ReceiptSet::new([MutationReceiptToken::new(scope, enc_folder_seq).unwrap()]).unwrap();
    let mut enc_exact = query("anything");
    enc_exact.folder = Some(enc_folder);
    enc_exact.classes = BTreeSet::from([DocClass::EncryptedNote]);
    enc_exact.causal = CausalBasis::Exact(enc_folder_receipt);
    let enc_res = engine.search(ctx, enc_exact).await.unwrap();
    assert!(enc_res.cut.projected_seq >= enc_folder_seq);
    assert!(enc_res.hits.is_empty());

    enc_advance_task.await.unwrap();
    engine.shutdown().await;
}

struct VanishingSnapshot {
    inner: View,
    vanished: NoteId,
    vanish_doc_class: bool,
    vanish_note_id: bool,
}

impl StructuralSnapshot for VanishingSnapshot {
    fn cut(&self) -> &SnapshotCut {
        self.inner.cut()
    }

    fn lookup(&self, note: &NoteId) -> DomainResult<Option<DenseNodeId>> {
        self.inner.lookup(note)
    }

    fn note_id(&self, node: DenseNodeId) -> DomainResult<NoteId> {
        let id = self.inner.note_id(node)?;
        if self.vanish_note_id && id == self.vanished {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(id)
    }

    fn doc_class(&self, node: DenseNodeId) -> DomainResult<DocClass> {
        if self.vanish_doc_class && self.inner.note_id(node).is_ok_and(|id| id == self.vanished) {
            return Err(DomainError::ResourceNotFound);
        }
        self.inner.doc_class(node)
    }

    fn folder_subtree<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, DenseNodeIter<'a>> {
        self.inner.folder_subtree(folder)
    }

    fn folder_descendants<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, Vec<FolderId>> {
        self.inner.folder_descendants(folder)
    }

    fn enclosing_project<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, Option<FolderId>> {
        self.inner.enclosing_project(folder)
    }

    fn validate_filter<'a>(&'a self, filter: &'a FieldFilterAstV1) -> PortFuture<'a, ()> {
        self.inner.validate_filter(filter)
    }

    fn filter_notes<'a>(
        &'a self,
        filter: &'a FieldFilterAstV1,
    ) -> PortFuture<'a, Option<DenseNodeIter<'a>>> {
        self.inner.filter_notes(filter)
    }

    fn outgoing(&self, node: DenseNodeId) -> DomainResult<DenseNodeIter<'_>> {
        self.inner.outgoing(node)
    }

    fn incoming(&self, node: DenseNodeId) -> DomainResult<DenseNodeIter<'_>> {
        self.inner.incoming(node)
    }
}

struct VanishingProjection {
    inner: Arc<Projection>,
    vanished: NoteId,
    vanish_doc_class: Arc<AtomicBool>,
    vanish_note_id: Arc<AtomicBool>,
    hold_after_hydration: AtomicBool,
    hold_second_note: AtomicBool,
    second_note_started: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

impl StructuralReadPort for VanishingProjection {
    fn acquire_snapshot(
        &self,
        ctx: SpaceContext,
        _: CausalBasis,
    ) -> PortFuture<'_, Box<dyn StructuralSnapshot>> {
        Box::pin(async move {
            let inner = self.inner.snapshot.read().unwrap().clone();
            ctx.check_current(&inner.cut().scope)?;
            Ok(Box::new(VanishingSnapshot {
                inner,
                vanished: self.vanished.clone(),
                vanish_doc_class: self.vanish_doc_class.load(Ordering::SeqCst),
                vanish_note_id: self.vanish_note_id.load(Ordering::SeqCst),
            }) as Box<dyn StructuralSnapshot>)
        })
    }

    fn filter_live_visible<'a>(
        &'a self,
        ctx: &'a SpaceContext,
        notes: &'a [NoteId],
        placement: notarium_core::ports::NotePlacementFilter<'a>,
    ) -> PortFuture<'a, Vec<bool>> {
        Box::pin(async move {
            let flags = self
                .inner
                .filter_live_visible(ctx, notes, placement)
                .await?;
            if notes.contains(&self.vanished) && self.hold_second_note.swap(false, Ordering::SeqCst)
            {
                self.second_note_started.notify_one();
                self.resume.notified().await;
            }
            Ok(flags)
        })
    }

    fn hydrate(
        &self,
        ctx: SpaceContext,
        cut: SnapshotCut,
        notes: Vec<NoteId>,
    ) -> PortFuture<'_, Vec<Option<NoteCard>>> {
        Box::pin(async move {
            let cards = self.inner.hydrate(ctx, cut, notes).await?;
            if self.hold_after_hydration.swap(false, Ordering::SeqCst) {
                self.hold_second_note.store(true, Ordering::SeqCst);
            }
            Ok(cards)
        })
    }
}

async fn concurrent_trash_during_search_and_recall_skips_vanished_notes(
    store: Arc<CanonicalStore>,
    root: DataRoot,
) {
    let tag = 0xef;
    let owner = sample_principal_id(tag);
    let folder = sample_folder_id(tag);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: folder.clone(),
            slug: "reg-vanish-trash".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let anchor = sample_note_id(tag);
    let vanished = sample_note_id(tag + 1);
    let survivor = sample_note_id(tag + 2);
    let (seeded, revisions) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![
                note(&anchor, &folder, "Anchor", "anchorvanishterm"),
                note(&vanished, &folder, "Vanished", "sharedvanishterm"),
                note(&survivor, &folder, "Survivor", "sharedvanishterm"),
            ],
        )
        .await
        .unwrap();
    let mut view = View::new(scope.clone(), folder.clone());
    view.index(anchor.clone(), folder.clone());
    view.index(vanished.clone(), folder.clone());
    view.index(survivor.clone(), folder.clone());
    view.link(0, 1);
    view.link(0, 2);
    view.advance(seeded.last_seq);
    let inner = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view),
        live: RwLock::new(BTreeSet::from([
            anchor.clone(),
            vanished.clone(),
            survivor.clone(),
        ])),
    });
    let vanish_doc_class = Arc::new(AtomicBool::new(false));
    let vanish_note_id = Arc::new(AtomicBool::new(false));
    let projection = Arc::new(VanishingProjection {
        inner,
        vanished: vanished.clone(),
        vanish_doc_class: vanish_doc_class.clone(),
        vanish_note_id: vanish_note_id.clone(),
        hold_after_hydration: AtomicBool::new(false),
        hold_second_note: AtomicBool::new(false),
        second_note_started: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
    });
    let engine = SearchEngine::start(
        SearchConfig::new(
            root.clone(),
            VectorMode::DeterministicTest { dimension: 64 },
        ),
        SearchDependencies::new(store.clone(), projection.clone()),
    );
    engine.start_space(scope.clone()).unwrap();
    let initial = acknowledged(&store, &root, &scope, seeded.last_seq).await;
    assert_eq!(initial.vector_seq, Some(seeded.last_seq));
    let ctx = context(&scope, &owner);

    // Gap 1: note vanishes between lookup() and doc_class() during unfiltered
    // lexical (`admits_note`) and vector (`visible`) checks.
    vanish_doc_class.store(true, Ordering::SeqCst);
    let unfiltered = engine
        .search(ctx.clone(), query("sharedvanishterm"))
        .await
        .expect("vanished doc_class must be skipped, not fail with 404");
    let unfiltered_ids: Vec<_> = unfiltered
        .hits
        .iter()
        .map(|hit| &hit.card.document.provenance().reference().note_id)
        .collect();
    assert!(unfiltered_ids.contains(&&survivor));
    assert!(!unfiltered_ids.contains(&&vanished));

    // Gap 2: note vanishes before `note_id()` during folder-filtered blank
    // browse (`lexical/collector.rs`) and 2-hop graph `recall` (`ranking::expand`).
    // Disable `vanish_doc_class` so only `vanish_note_id` removes the vanished candidate.
    vanish_doc_class.store(false, Ordering::SeqCst);
    vanish_note_id.store(true, Ordering::SeqCst);
    let mut folder_req = query("");
    folder_req.folder = Some(folder);
    let filtered = engine
        .search(ctx.clone(), folder_req)
        .await
        .expect("vanished note_id in folder browse must be skipped, not fail with 404");
    let filtered_ids: Vec<_> = filtered
        .hits
        .iter()
        .map(|hit| &hit.card.document.provenance().reference().note_id)
        .collect();
    assert!(filtered_ids.contains(&&survivor));
    assert!(!filtered_ids.contains(&&vanished));

    // Use a lexical-only engine for recall so `anchor` is the sole seed and
    // both `survivor` and `vanished` are reached exclusively via `ranking::expand`
    // (`snapshot.note_id()`), not via vector seed hits.
    let lexical_root = DataRoot::new(root.root().join("lexical-only"));
    std::fs::create_dir_all(lexical_root.root()).unwrap();
    let lexical_engine = SearchEngine::start(
        SearchConfig::new(lexical_root.clone(), VectorMode::Disabled),
        SearchDependencies::new(store.clone(), projection.clone()),
    );
    lexical_engine.start_space(scope.clone()).unwrap();
    acknowledged(&store, &lexical_root, &scope, seeded.last_seq).await;
    let recalled = lexical_engine
        .recall(
            ctx.clone(),
            RecallQuery {
                max_per_source: None,
                query: query("anchorvanishterm"),
                graph_depth: 2,
                token_budget: 2048,
            },
        )
        .await
        .expect("vanished neighbor in ranking::expand must be skipped, not fail with 404");
    lexical_engine.shutdown().await;
    let recall_ids: Vec<_> = recalled
        .hits
        .iter()
        .map(|hit| &hit.card.document.provenance().reference().note_id)
        .collect();
    assert!(recall_ids.contains(&&anchor));
    assert!(recall_ids.contains(&&survivor));
    assert!(!recall_ids.contains(&&vanished));
    // In a blank filtered browse the anchor sorts first; pause after the
    // batched `filter_live_visible` snapshot captures live flags and trash the
    // anchor before the search finalizes its page.
    vanish_note_id.store(false, Ordering::SeqCst);
    vanish_doc_class.store(false, Ordering::SeqCst);
    projection
        .hold_after_hydration
        .store(true, Ordering::SeqCst);
    let (page, ()) = tokio::join!(engine.search(ctx.clone(), query("")), async {
        tokio::time::timeout(
            Duration::from_secs(3),
            projection.second_note_started.notified(),
        )
        .await
        .unwrap();
        let mut trash = mutation(
            &ctx,
            DeleteNote {
                note: anchor.clone(),
                disposition: DeleteDisposition::Trash,
            },
        );
        trash.preconditions.revision = Some(
            revisions
                .iter()
                .find(|(id, _)| id == &anchor)
                .unwrap()
                .1
                .clone(),
        );
        store.delete_note(ctx.clone(), trash).await.unwrap();
        projection.inner.live.write().unwrap().remove(&anchor);
        projection.resume.notify_one();
    });
    let delivered: BTreeSet<_> = page
        .unwrap()
        .hits
        .into_iter()
        .map(|hit| hit.card.document.provenance().reference().note_id.clone())
        .collect();
    assert_eq!(delivered, BTreeSet::from([vanished, survivor]));
    engine.shutdown().await;
}

struct TruncatingAndSubdividingCarriers {
    canonical: Arc<CanonicalStore>,
    /// When `notes.len() > threshold`, inject `DeadlineExceeded(NotCommitted)`.
    fail_deadline_above: std::sync::atomic::AtomicUsize,
    /// Cap returned prefix length from `read_note_documents_at_cutoff` (0 = uncapped).
    max_index_prefix: std::sync::atomic::AtomicUsize,
    /// Observed request batch lengths passed to `read_note_documents_at_cutoff`.
    observed_index_batch_lens: std::sync::Mutex<Vec<usize>>,
    /// When `targets.len() > 1`, inject `DeadlineExceeded(NotCommitted)` in overlay reads.
    subdivide_overlay: AtomicBool,
    /// Observed `max_batch_bytes` values passed to `read_note_revisions_for_overlay`.
    overlay_budgets: std::sync::Mutex<Vec<u64>>,
    /// Extra simulated failure: force `BudgetExceeded` if `max_batch_bytes < threshold`.
    overlay_min_budget_for_ok: std::sync::atomic::AtomicU64,
    /// When true, return `[None; targets.len()]` once from
    /// `read_authorized_documents_for_search_bounded` to deterministically
    /// force an in-request delivery retry.
    fail_delivery_once: AtomicBool,
}

impl notarium_search::ports::SearchCarrierReadPort for TruncatingAndSubdividingCarriers {
    fn read_searchable_notes_seed_page(
        &self,
        authority: ServiceAuthority,
        budget: notarium_core::ports::CallBudget,
        scope: HistoryScope,
        cutoff: Option<SpaceSeq>,
        after_note: Option<NoteId>,
        limit: PageLimit,
    ) -> PortFuture<'_, notarium_search::ports::SearchNotesSeedPage> {
        let canonical = self.canonical.clone();
        Box::pin(async move {
            canonical
                .read_searchable_notes_seed_page(
                    &authority, budget, scope, cutoff, after_note, limit,
                )
                .await
        })
    }

    fn read_note_documents_at_cutoff(
        &self,
        authority: ServiceAuthority,
        budget: notarium_core::ports::CallBudget,
        scope: HistoryScope,
        cutoff: SpaceSeq,
        notes: Vec<NoteId>,
    ) -> PortFuture<'_, Vec<(NoteId, Option<notarium_search::ports::SearchIndexedNote>)>> {
        let canonical = self.canonical.clone();
        self.observed_index_batch_lens
            .lock()
            .unwrap()
            .push(notes.len());
        let deadline_above = self.fail_deadline_above.load(Ordering::SeqCst);
        let max_prefix = self.max_index_prefix.load(Ordering::SeqCst);
        Box::pin(async move {
            if deadline_above > 0 && notes.len() > deadline_above {
                return Err(PortError::DeadlineExceeded(
                    notarium_core::error::OperationalFailure::new(
                        notarium_core::ids::ContentDigest::from_bytes(
                            *blake3::hash(b"test-index-batch-deadline").as_bytes(),
                        ),
                        notarium_core::error::CommitEffect::NotCommitted,
                        notarium_core::error::RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .unwrap(),
                ));
            }
            let capped = if max_prefix > 0 && notes.len() > max_prefix {
                &notes[..max_prefix]
            } else {
                notes.as_slice()
            };
            canonical
                .read_note_documents_at_cutoff(&authority, budget, scope, cutoff, capped.to_vec())
                .await
        })
    }

    fn read_note_revisions_for_overlay(
        &self,
        authority: ServiceAuthority,
        ctx: SpaceContext,
        filter_cut: SpaceSeq,
        targets: Vec<(NoteId, notarium_core::ids::RevisionId)>,
        max_batch_bytes: u64,
    ) -> PortFuture<'_, Vec<(NoteId, Option<notarium_search::ports::SearchOverlayNote>)>> {
        let canonical = self.canonical.clone();
        self.overlay_budgets.lock().unwrap().push(max_batch_bytes);
        let subdivide = self.subdivide_overlay.load(Ordering::SeqCst);
        let min_ok = self.overlay_min_budget_for_ok.load(Ordering::SeqCst);
        Box::pin(async move {
            if subdivide && targets.len() > 1 {
                return Err(PortError::DeadlineExceeded(
                    notarium_core::error::OperationalFailure::new(
                        notarium_core::ids::ContentDigest::from_bytes(
                            *blake3::hash(b"test-overlay-deadline").as_bytes(),
                        ),
                        notarium_core::error::CommitEffect::NotCommitted,
                        notarium_core::error::RetryAdvice::RetrySameCommand,
                        true,
                    )
                    .unwrap(),
                ));
            }
            if min_ok > 0 && max_batch_bytes < min_ok {
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
            canonical
                .read_note_revisions_for_overlay(
                    &authority,
                    ctx,
                    filter_cut,
                    targets,
                    max_batch_bytes,
                )
                .await
        })
    }

    fn read_authorized_documents_for_search_bounded(
        &self,
        ctx: SpaceContext,
        targets: Vec<SearchDocumentTarget>,
        max_batch_bytes: u64,
    ) -> PortFuture<'_, Vec<Option<Arc<notarium_core::classes::ClassifiedDocument>>>> {
        let canonical = self.canonical.clone();
        let drop_once = self.fail_delivery_once.swap(false, Ordering::SeqCst);
        Box::pin(async move {
            if drop_once {
                return Ok(vec![None; targets.len()]);
            }
            canonical
                .read_authorized_documents_for_search_bounded(ctx, targets, max_batch_bytes)
                .await
        })
    }

    fn visible_chat_hit_keys<'a>(
        &'a self,
        ctx: &'a SpaceContext,
        candidates: &'a [(ChatThreadId, ThreadEntrySeq)],
        folder: Option<&'a FolderId>,
    ) -> PortFuture<'a, Vec<(ChatThreadId, ThreadEntrySeq)>> {
        Box::pin(
            self.canonical
                .visible_chat_hit_keys(ctx, candidates, folder),
        )
    }

    fn prepare_search_chat_hits<'a>(
        &'a self,
        authority: &'a ServiceAuthority,
        ctx: &'a SpaceContext,
        candidates: &'a [(ChatThreadId, ThreadEntrySeq)],
        limit: PageLimit,
    ) -> PortFuture<'a, notarium_canonical::chats::search::PreparedSearchChatHits> {
        Box::pin(
            self.canonical
                .prepare_search_chat_hits(authority, ctx, candidates, limit),
        )
    }
}

async fn search_batch_truncation_timeout_subdivision_and_overlay_cumulative_cap(
    store: Arc<CanonicalStore>,
    root: DataRoot,
) {
    let tag = 0xf2;
    let owner = sample_principal_id(tag);
    let folder = sample_folder_id(tag);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: folder.clone(),
            slug: "reg-batch-trunc-overlay".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;

    // Seed an initial baseline note and wait for full initial seed completion
    // BEFORE committing the 9-note batch so every note in the batch is
    // guaranteed to go through incremental `selected_notes` + `EmbedBatchMode::DirtyNotes`
    // (exercising sticky timeout subdivision across `> limit=8` AND 1-note prefix truncation).
    let base_note = sample_note_id(tag);
    let (seed_batch, _) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![note(&base_note, &folder, "Baseline", "seedbaseline")],
        )
        .await
        .unwrap();
    let mut view = View::new(scope.clone(), folder.clone());
    view.index(base_note.clone(), folder.clone());
    view.advance(seed_batch.last_seq);
    let projection = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view.clone()),
        live: RwLock::new(BTreeSet::from([base_note])),
    });
    let carriers = Arc::new(TruncatingAndSubdividingCarriers {
        canonical: store.clone(),
        fail_deadline_above: std::sync::atomic::AtomicUsize::new(0),
        max_index_prefix: std::sync::atomic::AtomicUsize::new(0),
        observed_index_batch_lens: std::sync::Mutex::new(Vec::new()),
        subdivide_overlay: AtomicBool::new(false),
        overlay_budgets: std::sync::Mutex::new(Vec::new()),
        overlay_min_budget_for_ok: std::sync::atomic::AtomicU64::new(0),
        fail_delivery_once: AtomicBool::new(false),
    });
    let engine_root = DataRoot::new(root.root().join("batch-trunc-overlay"));
    fs::create_dir_all(engine_root.root()).unwrap();
    let mut deps = SearchDependencies::new(store.clone(), projection.clone());
    deps.carriers = carriers.clone();
    let engine = SearchEngine::start(
        SearchConfig::new(
            engine_root.clone(),
            VectorMode::DeterministicTest { dimension: 64 },
        ),
        deps,
    );
    engine.start_space(scope.clone()).unwrap();
    let seeded_status =
        crate::acknowledged_when(&store, &engine_root, &scope, seed_batch.last_seq, |m| {
            m.vector_seq == Some(seed_batch.last_seq) && !m.embeddings_pending
        })
        .await;
    assert_eq!(seeded_status.vector_seq, Some(seed_batch.last_seq));
    assert!(!seeded_status.embeddings_pending);

    // Enable timeout subdivision (>4) + 1-note prefix truncation and commit 9 notes
    // (strictly > default window batch size 8).
    carriers.observed_index_batch_lens.lock().unwrap().clear();
    carriers.fail_deadline_above.store(4, Ordering::SeqCst);
    carriers.max_index_prefix.store(1, Ordering::SeqCst);
    let batch_notes: Vec<(NoteId, String)> = (1u8..=9u8)
        .map(|i| (sample_note_id(tag.wrapping_add(i)), format!("uniquetok{i}")))
        .collect();
    let synthetic = batch_notes
        .iter()
        .enumerate()
        .map(|(idx, (id, tok))| {
            note(
                id,
                &folder,
                &format!("Doc{idx}"),
                &format!("batchtruncation{idx} {tok}"),
            )
        })
        .collect();
    let (batch, _) = store
        .commit_synthetic_note_batch_for_test(&scope, lease, &owner, synthetic)
        .await
        .unwrap();
    for (id, _) in &batch_notes {
        view.index(id.clone(), folder.clone());
    }
    view.advance(batch.last_seq);
    *projection.snapshot.write().unwrap() = view.clone();
    projection
        .live
        .write()
        .unwrap()
        .extend(batch_notes.iter().map(|(id, _)| id.clone()));

    let status = crate::acknowledged_when(&store, &engine_root, &scope, batch.last_seq, |m| {
        m.vector_seq == Some(batch.last_seq) && !m.embeddings_pending
    })
    .await;
    assert_eq!(
        status.vector_seq,
        Some(batch.last_seq),
        "all 9 dirty notes must be vector-embedded despite >4 timeout subdivision & 1-note prefix truncation"
    );
    assert!(
        !status.embeddings_pending,
        "embedding repair must finish cleanly for all 9 notes"
    );
    let observed_lens = carriers.observed_index_batch_lens.lock().unwrap().clone();
    let oversized_probes = observed_lens.iter().filter(|&&len| len > 4).count();
    assert!(
        oversized_probes >= 2,
        "expected oversized probes (>4) triggering DeadlineExceeded subdivision: {observed_lens:?}"
    );
    // Both independent passes (lexical window + vector DirtyNotes) subdivide
    // once (9 -> 8 -> 1) and keep max_batch sticky across every remaining note,
    // so total oversized (>4) probes must stay bounded to <= 4 instead of
    // re-probing 8/7/6/5 on every tail step.
    assert!(
        oversized_probes <= 4,
        "sticky max_batch across lexical and DirtyNotes passes must not re-probe >4 after subdividing: {observed_lens:?}"
    );
    assert!(
        observed_lens.iter().filter(|&&len| len == 1).count() >= 18,
        "all 9 notes must be fetched in both lexical and DirtyNotes passes at subdivided batch size 1: {observed_lens:?}"
    );

    // Verify DIRECT `LexicalIndex::search` completeness (independent of vector
    // candidate filling) AND direct `VectorEpoch` presence for EVERY note ID.
    let layout = Arc::new(SearchLayout::open(&engine_root, scope.clone()).unwrap());
    let lex_manifest = layout.search_manifest().unwrap().unwrap();
    let lexical_direct =
        notarium_search::lexical::LexicalIndex::open(&layout.index_dir(&lex_manifest).unwrap())
            .expect("open LexicalIndex directly");
    let lexical_filter =
        notarium_search::lexical::LexicalFilter::new(&view, None, None, [DocClass::UserDoc], false);
    let model = notarium_core::ids::ModelProfileId::from_bytes(*b"deterministic-v1");
    let vec_epoch =
        notarium_search::vector::VectorEpoch::open(layout.clone(), model.clone(), 64).unwrap();
    let vec_snap = vec_epoch.snapshot();
    let classes = BTreeSet::from([DocClass::UserDoc]);
    let cancel = notarium_core::ports::Cancellation::default();
    for (expected_id, needle) in &batch_notes {
        let lex_hits = lexical_direct
            .search(needle, &lexical_filter, 16, 16, false)
            .unwrap();
        assert!(
            lex_hits.iter().any(|h| match &h.key {
                notarium_search::lexical::HitKey::Note(id) => id == expected_id,
                _ => false,
            }),
            "note {expected_id} ({needle}) must be directly present in LexicalIndex after subdivision & truncation: {lex_hits:?}"
        );
        let emb = notarium_search::embed::deterministic_embedding(needle, 64).unwrap();
        let qvec = notarium_search::vector::QuantizedVector::quantize(&emb).unwrap();
        let only_this = BTreeSet::from([expected_id.clone()]);
        let filter = notarium_search::vector::VectorFilter {
            classes: &classes,
            folders: None,
            notes: Some(&only_this),
            excluded: None,
        };
        let vres = vec_snap
            .search(
                &qvec,
                &filter,
                4,
                notarium_search::vector::SearchBudget {
                    cancellation: &cancel,
                    deadline: std::time::Instant::now() + Duration::from_secs(5),
                },
            )
            .unwrap();
        assert!(
            vres.hits.iter().any(|h| &h.metadata.note == expected_id),
            "note {expected_id} ({needle}) must have an embedded vector in VectorEpoch independent of lexical hits"
        );
    }

    // Separate pure prefix-truncation pass WITHOUT timeout (`fail_deadline_above = 0`,
    // `max_index_prefix = 2`): confirm `returned < requested` happens on a 5-note
    // batch and the entire tail is still indexed in both LexicalIndex and VectorEpoch.
    carriers.observed_index_batch_lens.lock().unwrap().clear();
    carriers.fail_deadline_above.store(0, Ordering::SeqCst);
    carriers.max_index_prefix.store(2, Ordering::SeqCst);
    let trunc_notes: Vec<(NoteId, String)> = (10u8..=14u8)
        .map(|i| (sample_note_id(tag.wrapping_add(i)), format!("trunctok{i}")))
        .collect();
    let trunc_synthetic = trunc_notes
        .iter()
        .enumerate()
        .map(|(idx, (id, tok))| {
            note(
                id,
                &folder,
                &format!("Trunc{idx}"),
                &format!("pureprefixtrunc{idx} {tok}"),
            )
        })
        .collect();
    let (trunc_batch, _) = store
        .commit_synthetic_note_batch_for_test(&scope, lease, &owner, trunc_synthetic)
        .await
        .unwrap();
    for (id, _) in &trunc_notes {
        view.index(id.clone(), folder.clone());
    }
    view.advance(trunc_batch.last_seq);
    *projection.snapshot.write().unwrap() = view.clone();
    projection
        .live
        .write()
        .unwrap()
        .extend(trunc_notes.iter().map(|(id, _)| id.clone()));
    let trunc_status =
        crate::acknowledged_when(&store, &engine_root, &scope, trunc_batch.last_seq, |m| {
            m.vector_seq == Some(trunc_batch.last_seq) && !m.embeddings_pending
        })
        .await;
    assert_eq!(trunc_status.vector_seq, Some(trunc_batch.last_seq));
    let trunc_lens = carriers.observed_index_batch_lens.lock().unwrap().clone();
    assert!(
        trunc_lens.iter().any(|&len| len > 2),
        "pure prefix-truncation pass must issue a batch > 2 so returned (2) < requested: {trunc_lens:?}"
    );
    assert!(
        trunc_lens.len() >= 4,
        "truncated 5-note batch must resume fetching the remaining tail across lexical & vector passes: {trunc_lens:?}"
    );
    let trunc_lex_manifest = layout.search_manifest().unwrap().unwrap();
    let lexical_after_trunc = notarium_search::lexical::LexicalIndex::open(
        &layout.index_dir(&trunc_lex_manifest).unwrap(),
    )
    .unwrap();
    let trunc_filter =
        notarium_search::lexical::LexicalFilter::new(&view, None, None, [DocClass::UserDoc], false);
    let vec_epoch_trunc = notarium_search::vector::VectorEpoch::open(layout, model, 64).unwrap();
    let vec_snap_trunc = vec_epoch_trunc.snapshot();
    for (expected_id, needle) in &trunc_notes {
        let lex_hits = lexical_after_trunc
            .search(needle, &trunc_filter, 16, 16, false)
            .unwrap();
        assert!(
            lex_hits.iter().any(|h| match &h.key {
                notarium_search::lexical::HitKey::Note(id) => id == expected_id,
                _ => false,
            }),
            "tail note {expected_id} ({needle}) must be indexed in LexicalIndex after pure prefix truncation"
        );
        let emb = notarium_search::embed::deterministic_embedding(needle, 64).unwrap();
        let qvec = notarium_search::vector::QuantizedVector::quantize(&emb).unwrap();
        let only_this = BTreeSet::from([expected_id.clone()]);
        let filter = notarium_search::vector::VectorFilter {
            classes: &classes,
            folders: None,
            notes: Some(&only_this),
            excluded: None,
        };
        let vres = vec_snap_trunc
            .search(
                &qvec,
                &filter,
                4,
                notarium_search::vector::SearchBudget {
                    cancellation: &cancel,
                    deadline: std::time::Instant::now() + Duration::from_secs(5),
                },
            )
            .unwrap();
        assert!(
            vres.hits.iter().any(|h| &h.metadata.note == expected_id),
            "tail note {expected_id} ({needle}) must be embedded in VectorEpoch after pure prefix truncation"
        );
    }

    // Now test `load_overlay` cumulative 16 MiB byte budget tracking across
    // `DeadlineExceeded` subdivided requests AND across an in-request delivery
    // retry (`query/mod.rs` carrying `aligned.overlay_budget_remaining`) using
    // a fresh Space paused behind `HeldPages`.
    let paused_root = DataRoot::new(root.root().join("overlay-subdivide"));
    fs::create_dir_all(paused_root.root()).unwrap();
    let paused_carriers = Arc::new(TruncatingAndSubdividingCarriers {
        canonical: store.clone(),
        fail_deadline_above: std::sync::atomic::AtomicUsize::new(0),
        max_index_prefix: std::sync::atomic::AtomicUsize::new(0),
        observed_index_batch_lens: std::sync::Mutex::new(Vec::new()),
        subdivide_overlay: AtomicBool::new(true),
        overlay_budgets: std::sync::Mutex::new(Vec::new()),
        overlay_min_budget_for_ok: std::sync::atomic::AtomicU64::new(0),
        fail_delivery_once: AtomicBool::new(false),
    });
    let mut paused_deps = SearchDependencies::new(store.clone(), projection.clone());
    paused_deps.carriers = paused_carriers.clone();
    // Seed up to `batch.last_seq` on a fresh space where only `n4` and `n5` are unindexed!
    let ov_tag = 0xf8;
    let ov_owner = sample_principal_id(ov_tag);
    let ov_folder = sample_folder_id(ov_tag);
    let ov_scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(ov_tag),
            incarnation: sample_incarnation(ov_tag),
            root_folder_id: ov_folder.clone(),
            slug: "reg-overlay-cap".into(),
            kind: SpaceKind::Personal,
            owner: ov_owner.clone(),
            active_epoch: lease,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let ov_ctx = context(&ov_scope, &ov_owner);
    let ov_base_note = sample_note_id(ov_tag);
    let (ov_base, _) = store
        .commit_synthetic_note_batch_for_test(
            &ov_scope,
            lease,
            &ov_owner,
            vec![note(&ov_base_note, &ov_folder, "Base", "ovbase ovneedle")],
        )
        .await
        .unwrap();
    let mut ov_view = View::new(ov_scope.clone(), ov_folder.clone());
    ov_view.index(ov_base_note.clone(), ov_folder.clone());
    ov_view.advance(ov_base.last_seq);
    let ov_proj = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(ov_view.clone()),
        live: RwLock::new(BTreeSet::from([ov_base_note])),
    });
    let held_pages = Arc::new(HeldPages::new(store.clone()));
    paused_deps.structural = ov_proj.clone();
    paused_deps.changes = held_pages.clone();
    let paused_engine = SearchEngine::start(
        SearchConfig::new(paused_root.clone(), VectorMode::Disabled),
        paused_deps,
    );
    paused_engine.start_space(ov_scope.clone()).unwrap();
    acknowledged(&store, &paused_root, &ov_scope, ov_base.last_seq).await;
    held_pages.hold(ov_base.last_seq);

    let ov1 = sample_note_id(ov_tag + 1);
    let ov2 = sample_note_id(ov_tag + 2);
    let ov1_carrier = format!("ovneedle {}", "a".repeat(4096));
    let ov1_expected_bytes = ov1_carrier.len() as u64;
    let c1 = store
        .create_note(
            ov_ctx.clone(),
            mutation(
                &ov_ctx,
                notarium_core::ports::CreateNote {
                    folder_page: false,
                    note: ov1.clone(),
                    parent: Some(ov_folder.clone()),
                    slug: "ov1".into(),
                    class: DocClass::UserDoc,
                    carrier: ov1_carrier,
                },
            ),
        )
        .await
        .unwrap();
    let c2 = store
        .create_note(
            ov_ctx.clone(),
            mutation(
                &ov_ctx,
                notarium_core::ports::CreateNote {
                    folder_page: false,
                    note: ov2.clone(),
                    parent: Some(ov_folder.clone()),
                    slug: "ov2".into(),
                    class: DocClass::UserDoc,
                    carrier: format!("ovneedle {}", "b".repeat(4096)),
                },
            ),
        )
        .await
        .unwrap();
    // Keep `ov_view` at `ov_base.last_seq` so `indexed == projected < required`
    // and Exact receipts take the immediate overlay path instead of waiting on
    // the held indexer.
    ov_proj.live.write().unwrap().extend([ov1, ov2]);

    let mut q = query("ovneedle");
    q.causal =
        CausalBasis::Exact(ReceiptSet::new([c1.receipt.clone(), c2.receipt.clone()]).unwrap());
    let ov_page = paused_engine
        .search(ov_ctx.clone(), q.clone())
        .await
        .expect("subdivided overlay read within 16 MiB cumulative budget must succeed");
    assert_eq!(ov_page.hits.len(), 3);
    let budgets = paused_carriers.overlay_budgets.lock().unwrap().clone();
    // Call 0: len=2 -> DeadlineExceeded with full 16 MiB
    // Call 1: len=1 -> Ok with full 16 MiB (returns ~4105 bytes)
    // Call 2: len=1 -> Ok with strictly reduced budget (16 MiB - first note bytes)
    assert_eq!(
        budgets.len(),
        3,
        "expected 1 subdivided failure + 2 single-note overlay fetches, got {budgets:?}"
    );
    assert_eq!(budgets[0], CanonicalStore::MAX_OVERLAY_HYDRATE_BYTES);
    assert_eq!(budgets[1], CanonicalStore::MAX_OVERLAY_HYDRATE_BYTES);
    assert_eq!(
        budgets[2],
        CanonicalStore::MAX_OVERLAY_HYDRATE_BYTES - ov1_expected_bytes,
        "second subdivided overlay call must receive exact MAX_OVERLAY_HYDRATE_BYTES - content_bytes(): {budgets:?}"
    );

    // Deterministic in-request delivery retry: drop the base note once during
    // delivery (`fail_delivery_once`) so a SINGLE `search` call re-hydrates
    // the overlay and MUST carry `aligned.overlay_budget_remaining` instead of
    // resetting back to 16 MiB.
    paused_carriers.overlay_budgets.lock().unwrap().clear();
    paused_carriers
        .subdivide_overlay
        .store(false, Ordering::SeqCst);
    paused_carriers
        .fail_delivery_once
        .store(true, Ordering::SeqCst);
    let retry_page = paused_engine
        .search(ov_ctx.clone(), q.clone())
        .await
        .expect("single search with in-request delivery retry must succeed");
    assert_eq!(retry_page.hits.len(), 3);
    let retry_budgets = paused_carriers.overlay_budgets.lock().unwrap().clone();
    assert_eq!(
        retry_budgets.len(),
        2,
        "single search with delivery drop must issue initial overlay load + 1 in-request retry load: {retry_budgets:?}"
    );
    assert_eq!(retry_budgets[0], CanonicalStore::MAX_OVERLAY_HYDRATE_BYTES);
    assert_eq!(
        retry_budgets[1],
        CanonicalStore::MAX_OVERLAY_HYDRATE_BYTES - (ov1_expected_bytes * 2),
        "in-request overlay retry must carry remaining budget (never reset to 16 MiB): {retry_budgets:?}"
    );
    paused_carriers
        .subdivide_overlay
        .store(true, Ordering::SeqCst);

    // Setting the failure threshold to `budgets[2] + 1` proves that exact byte
    // accounting (not a looser threshold) trips `BudgetExceeded`, causing
    // `receipt_overlay` to decline the oversized overlay (`Ok(None)`) and fall
    // back to waiting on the held indexer (`DeadlineExceeded`).
    paused_carriers
        .overlay_min_budget_for_ok
        .store(budgets[2] + 1, Ordering::SeqCst);
    let mut short_ctx = ov_ctx;
    short_ctx.budget.remaining = Duration::from_millis(250);
    let cap_err = paused_engine
        .search(short_ctx, q)
        .await
        .expect_err("subdivided overlay exceeding cumulative budget must decline overlay and fall back to indexer wait");
    assert!(
        matches!(cap_err, PortError::DeadlineExceeded(_)),
        "expected DeadlineExceeded fallback after declining oversized subdivided overlay, got {cap_err:?}"
    );

    held_pages.release();
    paused_engine.shutdown().await;
    engine.shutdown().await;
}
