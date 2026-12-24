use super::*;
use crate::{
    CreateFolderSpec, CreateSpaceSpec, DataRoot, SearchConfig, SearchDependencies, SearchEngine,
    VectorMode, acknowledged, note, query, sample_folder_id, sample_incarnation, sample_note_id,
    sample_principal_id, sample_space_id,
};
use notarium_core::{
    auth::SpaceKind,
    ids::LeaseEpoch,
    model::FolderRef,
    ports::{ChangeKind, MoveNote, SearchPort, SetProjectArchived},
    receipt::{AwaitReason, CausalBasis, MutationEffect, MutationReceiptToken, ReceiptSet},
};

pub async fn project_boundaries(store: Arc<CanonicalStore>, data: DataRoot) {
    let tag = 0xd8;
    let owner = sample_principal_id(tag);
    let root = sample_folder_id(tag);
    let team = sample_folder_id(tag + 1);
    let docs = sample_folder_id(tag + 2);
    let lease = LeaseEpoch::new(1).unwrap();
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(tag),
            incarnation: sample_incarnation(tag),
            root_folder_id: root.clone(),
            slug: "project-search".into(),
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
    let pin = |project: &FolderId| {
        ctx.clone()
            .restrict_to_project(&FolderRef {
                space_id: scope.space_id.clone(),
                folder_id: project.clone(),
            })
            .unwrap()
    };
    let exact = |seq| {
        CausalBasis::Exact(
            ReceiptSet::new([MutationReceiptToken::new(scope.clone(), seq).unwrap()]).unwrap(),
        )
    };
    mark_project(&store, &ctx, &root, "home").await;
    let mut view = View::new(scope.clone(), root.clone());
    view.mark_project(&root);
    for (folder, parent, slug) in [(&team, &root, "team"), (&docs, &team, "docs")] {
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: lease,
                folder_id: folder.clone(),
                parent: Some(parent.clone()),
                slug: slug.into(),
                display_name: slug.into(),
                is_project: folder == &team,
                project_slug: (folder == &team).then(|| slug.into()),
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        view.folder(folder.clone(), parent.clone());
    }
    view.mark_project(&team);
    let home = sample_note_id(tag);
    let overview = sample_note_id(tag + 1);
    let nested = sample_note_id(tag + 2);
    let profile = sample_note_id(tag + 3);
    let service_row = |id: &NoteId, class, keyword: &str| {
        let mut row = note(id, &root, keyword, &format!("{keyword} {keyword}"));
        row.doc_class = class;
        row
    };
    let rows = vec![
        note(&home, &root, "Home", "scopeprobe serviceprobe"),
        note(&overview, &team, "Team", "scopeprobe"),
        note(&nested, &docs, "Guide", "scopeprobe"),
        service_row(&profile, DocClass::Profile, "serviceprobe"),
    ];
    for row in &rows {
        view.index(row.note_id.clone(), row.parent_folder.clone().unwrap());
    }
    view.service_classes
        .insert(profile.clone(), DocClass::Profile);
    let (seeded, revisions) = store
        .commit_synthetic_note_batch_for_test(&scope, lease, &owner, rows)
        .await
        .unwrap();
    view.advance(seeded.last_seq);
    let projection = Arc::new(Projection {
        store: store.clone(),
        snapshot: RwLock::new(view),
        live: RwLock::new(BTreeSet::from([
            home.clone(),
            overview.clone(),
            nested.clone(),
            profile.clone(),
        ])),
    });
    type HydratePause = (
        tokio::sync::oneshot::Sender<Vec<NoteId>>,
        tokio::sync::oneshot::Receiver<()>,
    );
    struct HookedProjection {
        inner: Arc<Projection>,
        hydrate_calls: Arc<AtomicUsize>,
        on_hydrate: tokio::sync::Mutex<Option<HydratePause>>,
    }
    impl StructuralReadPort for HookedProjection {
        fn acquire_snapshot(
            &self,
            ctx: SpaceContext,
            causal: CausalBasis,
        ) -> PortFuture<'_, Box<dyn StructuralSnapshot>> {
            self.inner.acquire_snapshot(ctx, causal)
        }
        fn filter_live_visible<'a>(
            &'a self,
            ctx: &'a SpaceContext,
            notes: &'a [NoteId],
            placement: notarium_core::ports::NotePlacementFilter<'a>,
        ) -> PortFuture<'a, Vec<bool>> {
            self.inner.filter_live_visible(ctx, notes, placement)
        }
        fn hydrate(
            &self,
            ctx: SpaceContext,
            mut cut: SnapshotCut,
            notes: Vec<NoteId>,
        ) -> PortFuture<'_, Vec<Option<NoteCard>>> {
            Box::pin(async move {
                self.hydrate_calls.fetch_add(1, Ordering::SeqCst);
                let hook = self.on_hydrate.lock().await.take();
                if let Some((entered, proceed)) = hook {
                    let _ = entered.send(notes.clone());
                    let _ = proceed.await;
                    cut.canonical_seq = cut.projected_seq;
                    return self.inner.store.hydrate_cards(ctx, cut, notes).await;
                }
                self.inner.hydrate(ctx, cut, notes).await
            })
        }
    }
    let hydrate_calls = Arc::new(AtomicUsize::new(0));
    let hooked_projection = Arc::new(HookedProjection {
        inner: projection.clone(),
        hydrate_calls: Arc::clone(&hydrate_calls),
        on_hydrate: tokio::sync::Mutex::new(None),
    });
    let changes = Arc::new(HeldPages::new(store.clone()));
    let mut deps = SearchDependencies::new(store.clone(), hooked_projection.clone());
    deps.changes = changes.clone();
    let engine = SearchEngine::start(SearchConfig::new(data.clone(), VectorMode::Disabled), deps);
    engine.start_space(scope.clone()).unwrap();
    let initial = acknowledged(&store, &data, &scope, seeded.last_seq).await;

    // The strongest hit is a Space service in the root. Apply the exclusion
    // before top_k on both the base snapshot and receipt-only revisions.
    let check_service = async |keyword: &str, service: &NoteId, causal: CausalBasis| {
        let mut req = query(keyword);
        req.folder = Some(root.clone());
        req.classes
            .extend([DocClass::Profile, DocClass::AgentMemory]);
        req.causal = causal;
        req.top_k = PageLimit::new(1).unwrap();
        for (exclude, expected) in [(false, service), (true, &home)] {
            req.exclude_space_service = exclude;
            let result = engine.search(ctx.clone(), req.clone()).await.unwrap();
            assert_eq!(result.hits.len(), 1);
            assert_eq!(
                &result.hits[0]
                    .card
                    .document
                    .provenance()
                    .reference()
                    .note_id,
                expected
            );
            if exclude {
                assert!(!result.truncated);
            }
        }
    };
    let authority = ServiceAuthority::admit(ServicePurpose::Search);
    let revision = |note: &NoteId| notarium_core::ports::NoteRevision {
        note: note.clone(),
        revision: revisions
            .iter()
            .find(|(id, _)| id == note)
            .unwrap()
            .1
            .clone(),
    };
    for (note, project, allowed) in [
        (&home, Some(root.clone()), true),
        (&profile, Some(root.clone()), false),
        (&profile, None, true),
    ] {
        assert_eq!(
            store
                .can_index_remote_search_note(
                    &authority,
                    ctx.budget.clone(),
                    scope.clone(),
                    revision(note),
                    project
                )
                .await
                .unwrap(),
            allowed
        );
    }
    check_service(
        "serviceprobe",
        &profile,
        CausalBasis::Exact(ReceiptSet::default()),
    )
    .await;
    assert_eq!(
        engine
            .search(pin(&team), query("scopeprobe"))
            .await
            .unwrap()
            .hits
            .len(),
        2
    );

    changes.hold(seeded.last_seq);
    let marked = mark_project(&store, &ctx, &docs, "team-docs").await;
    let mut short = ctx.clone();
    short.budget.remaining = Duration::from_millis(60);
    let mut req = query("scopeprobe");
    req.causal = exact(marked);
    assert!(matches!(
        engine.search(short, req).await,
        Err(PortError::DeadlineExceeded(_))
    ));
    let mut archive = mutation(
        &ctx,
        SetProjectArchived {
            folder: docs.clone(),
            archived: true,
        },
    );
    archive.preconditions.revision = Some(
        store
            .resolve_folder_path(ctx.clone(), Some(docs.clone()), String::new())
            .await
            .unwrap()
            .unwrap()
            .revision,
    );
    let archived = store
        .set_project_archived(ctx.clone(), archive)
        .await
        .unwrap()
        .receipt
        .seq();
    let ChangeReadResult::Log(page) = store
        .read_changes(
            ctx.clone(),
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: scope.clone(),
                    after: seeded.last_seq,
                },
                through: archived,
                limit: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected change log")
    };
    assert_eq!(page.changes.len(), 2);
    for (change, boundary) in page.changes.iter().zip([true, false]) {
        assert_eq!(change.kind, ChangeKind::Edit);
        assert_eq!(change.project_boundary_changed, boundary);
        assert!(matches!(
            change.effect,
            MutationEffect::AwaitProjection {
                reason: AwaitReason::Structural
            }
        ));
    }
    {
        let mut view = projection.snapshot.write().unwrap();
        view.mark_project(&docs);
        view.advance(archived);
    }
    changes.release();
    let split = acknowledged(&store, &data, &scope, archived).await;
    assert_eq!(split.tantivy_commit, initial.tantivy_commit);
    for (auth, folder, expected) in [
        (
            ctx.clone(),
            Some(team.clone()),
            BTreeSet::from([overview.clone(), nested.clone()]),
        ),
        (pin(&root), None, BTreeSet::from([home.clone()])),
        (pin(&team), Some(team.clone()), BTreeSet::from([overview])),
        (pin(&docs), None, BTreeSet::from([nested.clone()])),
    ] {
        let mut req = query("scopeprobe");
        req.folder = folder;
        let hits = engine.search(auth, req).await.unwrap().hits;
        assert_eq!(
            hits.into_iter()
                .map(|hit| hit.card.document.provenance().reference().note_id.clone())
                .collect::<BTreeSet<_>>(),
            expected
        );
    }

    changes.hold(archived);
    // This Space-level memory has no node or class in the base projection.
    let memory = sample_note_id(tag + 4);
    let (edited, _) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![
                note(&home, &root, "Edited home", "receiptprobe"),
                service_row(&memory, DocClass::AgentMemory, "receiptprobe"),
                note(&nested, &docs, "Edited guide", "pathprobe"),
            ],
        )
        .await
        .unwrap();
    // A grant for the same project cannot publish superseded text.
    assert!(
        !store
            .can_index_remote_search_note(
                &authority,
                ctx.budget.clone(),
                scope.clone(),
                revision(&home),
                Some(root.clone()),
            )
            .await
            .unwrap()
    );
    projection.live.write().unwrap().insert(memory.clone());
    check_service("receiptprobe", &memory, exact(edited.last_seq)).await;
    let mut req = query("pathprobe");
    req.causal = exact(edited.last_seq);
    assert!(
        engine
            .search(pin(&team), req.clone())
            .await
            .unwrap()
            .hits
            .is_empty()
    );
    for (auth, prefix) in [(ctx.clone(), "team/docs"), (pin(&docs), "docs")] {
        let hits = engine.search(auth, req.clone()).await.unwrap().hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].card.path,
            format!("{prefix}/source-{}.md", nested.as_str())
        );
    }
    {
        let mut view = projection.snapshot.write().unwrap();
        view.index(memory.clone(), root.clone());
        view.service_classes.insert(memory, DocClass::AgentMemory);
        view.advance(edited.last_seq);
    }
    changes.release();
    acknowledged(&store, &data, &scope, edited.last_seq).await;

    // `empty_query` and `encrypted_only` must validate the filter via
    // `StructuralSnapshot::validate_filter` without materializing bitmaps via
    // `filter_notes` / `filter_note_set`.
    let (filter_calls, validate_calls) = {
        let view = projection.snapshot.read().unwrap();
        (
            Arc::clone(&view.filter_calls),
            Arc::clone(&view.validate_filter_calls),
        )
    };
    filter_calls.store(0, Ordering::SeqCst);
    validate_calls.store(0, Ordering::SeqCst);
    let empty_res = engine.search(ctx.clone(), query("!!!")).await.unwrap();
    assert!(empty_res.hits.is_empty());
    assert_eq!(filter_calls.load(Ordering::SeqCst), 0);
    assert_eq!(validate_calls.load(Ordering::SeqCst), 1);

    let mut bad_filter_req = query("!!!");
    bad_filter_req.filter = notarium_core::query::FieldFilterAstV1 {
        version: 1,
        predicate: notarium_core::query::Predicate::Eq {
            key: "undeclared_field".to_owned(),
            value: notarium_core::value::ScalarValue::String("open".to_owned()),
        },
    };
    let bad_filter_err = engine
        .search(ctx.clone(), bad_filter_req)
        .await
        .unwrap_err();
    assert!(matches!(
        bad_filter_err,
        PortError::Domain(DomainError::ValidationFailed { .. })
    ));
    assert_eq!(filter_calls.load(Ordering::SeqCst), 0);
    assert_eq!(validate_calls.load(Ordering::SeqCst), 2);

    let mut enc_req = query("scopeprobe");
    enc_req.classes = BTreeSet::from([DocClass::EncryptedNote]);
    let enc_res = engine.search(ctx.clone(), enc_req).await.unwrap();
    assert!(enc_res.hits.is_empty());
    assert_eq!(filter_calls.load(Ordering::SeqCst), 0);
    assert_eq!(validate_calls.load(Ordering::SeqCst), 3);

    // Placement-only `SearchRecipient` (`requires_steady_state_preflight() == false`):
    // steady-state queries skip preflight `admit`, while a pure lagging cut, an
    // overlay, or a mid-query `head_advanced` retry re-enables preflight `admit`.
    struct PlacementOnlyRecipient {
        admit_calls: Arc<std::sync::atomic::AtomicUsize>,
        reject_note: Option<NoteId>,
    }
    impl notarium_core::ports::SearchRecipient for PlacementOnlyRecipient {
        fn filters_notes(&self) -> bool {
            true
        }
        fn requires_steady_state_preflight(&self) -> bool {
            false
        }
        fn admit<'a>(
            &'a self,
            card: &'a notarium_core::classes::ClassifiedMetadata,
        ) -> notarium_core::ports::PortFuture<'a, bool> {
            self.admit_calls.fetch_add(1, Ordering::SeqCst);
            let allowed = self
                .reject_note
                .as_ref()
                .is_none_or(|rejected| card.reference().note_id != *rejected);
            Box::pin(async move { Ok(allowed) })
        }
    }
    let admit_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let recipient = PlacementOnlyRecipient {
        admit_calls: Arc::clone(&admit_calls),
        reject_note: None,
    };
    let mut steady_req = query("pathprobe");
    steady_req.folder = Some(docs.clone());
    let steady_hits = engine
        .search_for(ctx.clone(), steady_req.clone(), Some(&recipient))
        .await
        .unwrap()
        .hits;
    assert_eq!(steady_hits.len(), 1);
    assert_eq!(
        admit_calls.load(Ordering::SeqCst),
        0,
        "steady-state placement-only SearchRecipient must skip canonical preflight"
    );

    // Hold the background indexer BEFORE committing so `projected_seq < canonical_seq`
    // is deterministic with zero race against the indexer loop.
    let lagging_cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
    changes.hold(lagging_cut);
    let lag_note = sample_note_id(tag + 5);
    let (lag_commit, _) = store
        .commit_synthetic_note_batch_for_test(
            &scope,
            lease,
            &owner,
            vec![note(&lag_note, &docs, "pathprobe", "pathprobe")],
        )
        .await
        .unwrap();
    assert!(lag_commit.last_seq > lagging_cut);

    // (a) Pure lagging-cut branch (`projected_seq < canonical_seq`, EMPTY overlay):
    //     Set `cut.canonical_seq = lag_commit.last_seq` while keeping `projected_seq == lagging_cut`
    //     so `finish_hits` sees `head_advanced == false` and pass-1 `lagging_or_overlay` preflight
    //     must execute with zero retry (`hydrate_calls == 1`).
    projection
        .snapshot
        .write()
        .unwrap()
        .set_canonical_seq(lag_commit.last_seq);
    admit_calls.store(0, Ordering::SeqCst);
    hydrate_calls.store(0, Ordering::SeqCst);
    let lagging_hits = engine
        .search_for(ctx.clone(), steady_req.clone(), Some(&recipient))
        .await
        .unwrap()
        .hits;
    assert_eq!(lagging_hits.len(), 1);
    assert!(
        admit_calls.load(Ordering::SeqCst) > 0,
        "pure lagging cut with empty overlay must re-enable SearchRecipient preflight"
    );
    assert_eq!(
        hydrate_calls.load(Ordering::SeqCst),
        1,
        "pure lagging cut must enable pass-1 preflight without relying on a head_advanced retry"
    );

    // (b) Non-empty overlay branch (`exact(lag_commit.last_seq)`):
    //     Reset `cut.canonical_seq == lagging_cut` to isolate `!aligned.overlay.is_empty()`
    //     from `projected_seq != canonical_seq`, and verify pass-1 preflight executes with
    //     zero retry (`hydrate_calls == 1`).
    projection
        .snapshot
        .write()
        .unwrap()
        .set_canonical_seq(lagging_cut);
    admit_calls.store(0, Ordering::SeqCst);
    hydrate_calls.store(0, Ordering::SeqCst);
    let mut overlay_req = steady_req;
    overlay_req.causal = exact(lag_commit.last_seq);
    let overlay_hits = engine
        .search_for(ctx.clone(), overlay_req, Some(&recipient))
        .await
        .unwrap()
        .hits;
    assert!(!overlay_hits.is_empty());
    assert!(
        admit_calls.load(Ordering::SeqCst) > 0,
        "non-empty overlay must re-enable SearchRecipient preflight"
    );
    assert_eq!(
        hydrate_calls.load(Ordering::SeqCst),
        1,
        "non-empty overlay must enable pass-1 preflight without relying on a head_advanced retry"
    );

    // Advance projection and release indexer back to steady state.
    {
        let mut view = projection.snapshot.write().unwrap();
        view.index(lag_note.clone(), docs.clone());
        view.advance(lag_commit.last_seq);
    }
    projection.live.write().unwrap().insert(lag_note.clone());
    changes.release();
    acknowledged(&store, &data, &scope, lag_commit.last_seq).await;

    // (c) Mid-query `head_advanced` retry with `folder = None` and Space-wide grant:
    //     starts at steady state (`preflight = false`), advances canonical head inside
    //     `Projection::hydrate` before `finish_hits`, and verifies retry runs with
    //     `preflight = true` (`hydrate_calls == 2`) and excludes the candidate rejected
    //     by `recipient.admit`.
    let steady_before_retry = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel();
    *hooked_projection.on_hydrate.lock().await = Some((entered_tx, proceed_rx));

    admit_calls.store(0, Ordering::SeqCst);
    hydrate_calls.store(0, Ordering::SeqCst);
    let retry_recipient = PlacementOnlyRecipient {
        admit_calls: Arc::clone(&admit_calls),
        reject_note: Some(lag_note.clone()),
    };
    let mut retry_req = query("pathprobe");
    retry_req.folder = None;
    let unrelated_note = sample_note_id(tag + 6);
    let (retry_res, _) = tokio::join!(
        engine.search_for(ctx.clone(), retry_req, Some(&retry_recipient)),
        async {
            entered_rx.await.unwrap();
            changes.hold(steady_before_retry);
            let (advanced, _) = store
                .commit_synthetic_note_batch_for_test(
                    &scope,
                    lease,
                    &owner,
                    vec![note(&unrelated_note, &root, "Unrelated", "otherword")],
                )
                .await
                .unwrap();
            assert!(advanced.last_seq > steady_before_retry);
            let _ = proceed_tx.send(());
        }
    );
    let retry_hits = retry_res.unwrap().hits;
    assert!(
        admit_calls.load(Ordering::SeqCst) > 0,
        "mid-query head_advanced with folder=None must trigger preflight retry"
    );
    assert_eq!(
        hydrate_calls.load(Ordering::SeqCst),
        2,
        "mid-query head_advanced must execute exactly pass 1 + one preflight retry"
    );
    let retry_ids: BTreeSet<_> = retry_hits
        .into_iter()
        .map(|hit| hit.card.document.provenance().reference().note_id.clone())
        .collect();
    assert!(
        retry_ids.contains(&nested) && !retry_ids.contains(&lag_note),
        "preflight retry must exclude candidate rejected by recipient.admit, got {retry_ids:?}"
    );

    // Keep the ranking cut pinned. Move the title match out of the project
    // before canonical hydration reads it, leaving the body match as reserve.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel();
    *hooked_projection.on_hydrate.lock().await = Some((entered_tx, proceed_rx));
    hydrate_calls.store(0, Ordering::SeqCst);
    let mut request = query("pathprobe");
    request.top_k = PageLimit::new(1).unwrap();
    let (result, ()) = tokio::join!(engine.search(pin(&docs), request), async {
        let selected = tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected, std::slice::from_ref(&lag_note));
        store
            .move_note(
                ctx.clone(),
                mutation(
                    &ctx,
                    MoveNote {
                        note: lag_note.clone(),
                        parent: Some(team.clone()),
                        slug: "moved-probe".into(),
                    },
                ),
            )
            .await
            .unwrap();
        proceed_tx.send(()).unwrap();
    });
    let hits = result.unwrap().hits;
    assert_eq!(hydrate_calls.load(Ordering::SeqCst), 2);
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].card.document.provenance().reference().note_id,
        nested
    );
    changes.release();

    engine.shutdown().await;
}
