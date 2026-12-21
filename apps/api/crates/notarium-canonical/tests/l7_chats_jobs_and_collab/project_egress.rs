//! Exercise canonical project visibility at the time of each disclosure.
use super::*;
use notarium_core::{
    classes::{ClassEgressFence, ProviderCurrentContent, ProviderOrigin},
    ids::{FolderId, RevisionId},
    model::{FolderRef, Lifecycle},
    ports::{
        AcceptBatch, AccountContext, AppendMemory, BatchItem, BranchEgressScope, CatalogDisclosure,
        Change, ChatContentRead, ControlCatalogPort, MaintenanceContext, MarkProject, MemoryTarget,
        MemoryWriteMode, MoveFolder, MoveNote, NoteEgressWitness, NoteRevision,
        ProviderEgressCatalogPort, ProviderEgressRequest, SetProjectArchived,
    },
};

fn account(ctx: &SpaceContext) -> AccountContext {
    AccountContext::new(ctx.auth().clone(), make_budget())
}

fn pinned(ctx: &SpaceContext, project: &FolderRef) -> SpaceContext {
    SpaceContext::new(
        ctx.auth().restrict_to_project(project).unwrap(),
        ctx.scope().clone(),
        make_budget(),
    )
    .unwrap()
}

fn command<T>(ctx: &SpaceContext, input: T) -> Mutation<T> {
    next_mutation(ctx.scope(), ctx.auth().principal(), input)
}

#[track_caller]
fn assert_hidden<T>(result: Result<T, PortError>) {
    assert!(matches!(
        result,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
}

async fn admit(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    origin: ProviderOrigin,
    project: Option<&FolderRef>,
) -> Result<ProviderCurrentContent, PortError> {
    let mut lease = store
        .acquire_egress(
            account(ctx),
            ProviderEgressRequest {
                origins: vec![origin],
                primary: ctx.scope().clone(),
                project: project.cloned(),
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await?;
    let item = lease.current()[0].clone();
    lease.close().await?;
    Ok(item)
}

fn note_input(folder: &FolderId, seed: u8, class: DocClass) -> CreateNote {
    CreateNote {
        note: sample_note_id(seed),
        parent: Some(folder.clone()),
        slug: format!("note-{seed}"),
        class,
        carrier: "# Shared body\n".into(),
        folder_page: false,
    }
}

async fn note(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    folder: &FolderId,
    seed: u8,
    class: DocClass,
) -> NoteRevision {
    store
        .create_note(ctx.clone(), command(ctx, note_input(folder, seed, class)))
        .await
        .unwrap()
        .value
}

async fn origin(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    revision: &NoteRevision,
) -> ProviderOrigin {
    store
        .get_note_metadata(
            ctx.clone(),
            GetNote {
                note: revision.note.clone(),
                revision: Some(revision.revision.clone()),
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap()
        .metadata
        .origin()
}

fn chat(ctx: &SpaceContext, id: u8, project: Option<&FolderRef>) -> Mutation<CreateChat> {
    command(
        ctx,
        CreateChat {
            thread: sample_thread_id(id),
            kind: ChatThreadKind::Personal,
            owner: ctx.auth().principal().clone(),
            title: format!("History {id}"),
            project_folder: project.map(|p| p.folder_id.clone()),
        },
    )
}

fn entry(thread: &ChatThreadId) -> AppendChat {
    AppendChat {
        thread: thread.clone(),
        parent: ThreadEntrySeq::ZERO,
        kind: ChatEntryKind::Human,
        body: ChatInputBody::Text("References".into()),
        tool_calls: Vec::new(),
        compacts_through: None,
        egress_delta: None,
        interruption: None,
        proposed_diff: None,
        proposed_effect: None,
        referenced_notes: Vec::new(),
        tainted: false,
    }
}

fn read(thread: &ChatThreadId, leaf: ThreadEntrySeq) -> ChatRead {
    ChatRead {
        thread: thread.clone(),
        leaf,
        before: None,
        after: None,
        max_entries: PageLimit::new(8).unwrap(),
    }
}

async fn model_origin(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    seed: u8,
    project: Option<&FolderRef>,
    delta: BranchEgressScope,
) -> ProviderOrigin {
    let thread = store
        .create_chat(ctx.clone(), chat(ctx, seed, project))
        .await
        .unwrap()
        .value
        .id;
    let human = store
        .append_chat(ctx.clone(), command(ctx, entry(&thread)))
        .await
        .unwrap()
        .value;
    let (model, _) = append_as_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        command(
            ctx,
            AppendChat {
                parent: human.seq,
                kind: ChatEntryKind::Model,
                egress_delta: Some(delta),
                ..entry(&thread)
            },
        ),
    )
    .await;
    store
        .read_chat_contents(
            ctx.clone(),
            ChatContentRead {
                thread,
                leaf: model.value.seq,
                entries: vec![model.value.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin()
}

async fn collapsed(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    root: &FolderRef,
    class: DocClass,
    seed: u8,
) -> ProviderOrigin {
    let mut delta = BranchEgressScope::default();
    let items = (0..BranchEgressScope::BUCKET_COLLAPSE_THRESHOLD)
        .map(|offset| {
            let input = note_input(&root.folder_id, seed + offset as u8, class);
            command(ctx, BatchItem::Create(input))
        })
        .collect();
    let batch = store
        .accept_batch(ctx.clone(), AcceptBatch { items })
        .await
        .unwrap();
    for row in batch.items {
        delta.insert_note_witness(NoteEgressWitness {
            reference: NoteRef {
                space_id: root.space_id.clone(),
                note_id: row.unwrap().value.note,
            },
            class,
            project: None,
        });
    }
    let source = model_origin(store, ctx, seed, None, delta).await;
    let current = admit(store, ctx, source.clone(), None).await.unwrap();
    let witnesses = current.egress_scope().unwrap();
    assert!(witnesses.notes.is_empty());
    assert_eq!(witnesses.note_buckets.len(), 1);
    assert_eq!(
        witnesses.note_buckets.first().unwrap().all_space_service,
        class == DocClass::AgentMemory,
    );
    source
}

async fn memory_group(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    folder: &FolderRef,
    seed: u8,
    count: usize,
) -> BranchEgressScope {
    let items = (0..count)
        .map(|offset| {
            command(
                ctx,
                BatchItem::Create(note_input(
                    &folder.folder_id,
                    seed + offset as u8,
                    DocClass::AgentMemory,
                )),
            )
        })
        .collect();
    let batch = store
        .accept_batch(ctx.clone(), AcceptBatch { items })
        .await
        .unwrap();
    let mut delta = BranchEgressScope::default();
    for row in batch.items {
        let revision = row.unwrap().value;
        let metadata = store
            .get_note_metadata(
                ctx.clone(),
                GetNote {
                    note: revision.note,
                    revision: Some(revision.revision),
                    causal: CausalBasis::Exact(ReceiptSet::default()),
                },
            )
            .await
            .unwrap();
        delta.record_note_metadata(&metadata.metadata);
    }
    delta
}

async fn extend_model_origin(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    previous: &ProviderOrigin,
    delta: BranchEgressScope,
) -> ProviderOrigin {
    let ProviderOrigin::Chat {
        thread,
        entry: parent,
        ..
    } = previous
    else {
        panic!("expected chat origin")
    };
    let human = store
        .append_chat(
            ctx.clone(),
            command(
                ctx,
                AppendChat {
                    parent: *parent,
                    ..entry(thread)
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let (model, _) = append_as_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        command(
            ctx,
            AppendChat {
                parent: human.seq,
                kind: ChatEntryKind::Model,
                egress_delta: Some(delta),
                ..entry(thread)
            },
        ),
    )
    .await;
    store
        .read_chat_contents(
            ctx.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: model.value.seq,
                entries: vec![model.value.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin()
}

async fn memory_bucket_assignments(store: &CanonicalStore, ctx: &SpaceContext, root: &FolderRef) {
    let loose = FolderRef {
        space_id: root.space_id.clone(),
        folder_id: sample_folder_id(202),
    };
    let project = FolderRef {
        space_id: root.space_id.clone(),
        folder_id: sample_folder_id(203),
    };
    for (folder, slug) in [(&loose, "Loose"), (&project, "Project")] {
        store
            .create_folder(CreateFolderSpec {
                scope: ctx.scope().clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                folder_id: folder.folder_id.clone(),
                parent: Some(root.folder_id.clone()),
                slug: slug.into(),
                display_name: slug.into(),
                is_project: false,
                project_slug: None,
                actor: ctx.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    mark(store, ctx, &project, "memory-project").await;
    let threshold = BranchEgressScope::BUCKET_COLLAPSE_THRESHOLD;
    let services = memory_group(store, ctx, root, 1, threshold).await;
    let ordinary = memory_group(store, ctx, &loose, 65, threshold).await;
    let project_memory = memory_group(store, ctx, &project, 129, threshold).await;
    let extra_services = memory_group(store, ctx, root, 193, 1).await;

    let mut before_threshold = services.clone();
    let last = before_threshold.notes.pop_first().unwrap();
    let initial = model_origin(store, ctx, 10, None, before_threshold).await;
    let current = admit(store, ctx, initial.clone(), None).await.unwrap();
    assert_eq!(current.egress_scope().unwrap().notes.len(), threshold - 1);
    assert!(current.egress_scope().unwrap().note_buckets.is_empty());
    let service_origin = extend_model_origin(
        store,
        ctx,
        &initial,
        BranchEgressScope {
            notes: BTreeSet::from([last]),
            ..Default::default()
        },
    )
    .await;
    let ordinary_origin = model_origin(store, ctx, 11, None, ordinary.clone()).await;
    let project_origin = model_origin(store, ctx, 12, Some(&project), project_memory.clone()).await;
    let mut mixed = services.clone();
    mixed.notes.pop_first();
    mixed.notes.insert(ordinary.notes.first().unwrap().clone());
    let mixed_origin = model_origin(store, ctx, 13, None, mixed).await;
    for (source, service, assignment) in [
        (&service_origin, true, None),
        (&ordinary_origin, false, None),
        (&project_origin, false, Some(&project)),
        (&mixed_origin, false, None),
    ] {
        let current = admit(store, ctx, source.clone(), assignment).await.unwrap();
        let scope = current.egress_scope().unwrap();
        assert!(scope.notes.is_empty());
        assert_eq!(scope.note_buckets.len(), 1);
        let bucket = scope.note_buckets.first().unwrap();
        assert_eq!(bucket.all_space_service, service);
        assert_eq!(bucket.project.as_ref(), assignment.map(|p| &p.folder_id));
    }
    admit(
        store,
        &pinned(ctx, &project),
        project_origin,
        Some(&project),
    )
    .await
    .unwrap();

    // Both paths retain the same class and project tuple. Their live document
    // placement decides whether an existing bucket remains entirely service-owned.
    let still_service =
        extend_model_origin(store, ctx, &service_origin, extra_services.clone()).await;
    let current = admit(store, ctx, still_service.clone(), None)
        .await
        .unwrap();
    assert!(
        current
            .egress_scope()
            .unwrap()
            .note_buckets
            .first()
            .unwrap()
            .all_space_service
    );
    let added_ordinary = extend_model_origin(store, ctx, &still_service, ordinary.clone()).await;
    let current = admit(store, ctx, added_ordinary.clone(), None)
        .await
        .unwrap();
    assert!(
        !current
            .egress_scope()
            .unwrap()
            .note_buckets
            .first()
            .unwrap()
            .all_space_service
    );
    let added_service = extend_model_origin(store, ctx, &added_ordinary, extra_services).await;
    let current = admit(store, ctx, added_service, None).await.unwrap();
    assert!(
        !current
            .egress_scope()
            .unwrap()
            .note_buckets
            .first()
            .unwrap()
            .all_space_service
    );

    // A delta that adds a second bucket takes the full merge path and still
    // retains the mixed placement of the first bucket.
    let mut larger_delta = ordinary;
    larger_delta.merge_from(&project_memory);
    let expanded = extend_model_origin(store, ctx, &service_origin, larger_delta).await;
    let current = admit(store, ctx, expanded, None).await.unwrap();
    assert_eq!(current.egress_scope().unwrap().note_buckets.len(), 2);
    assert!(current.egress_scope().unwrap().notes.is_empty());
    assert!(
        current
            .egress_scope()
            .unwrap()
            .note_buckets
            .iter()
            .all(|b| !b.all_space_service)
    );

    mark(store, ctx, root, "memory-home").await;
    admit(store, ctx, still_service, None).await.unwrap();
}

async fn mark(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    folder: &FolderRef,
    slug: &str,
) -> RevisionId {
    let before = store
        .resolve_folder_path(ctx.clone(), Some(folder.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let mut request = command(
        ctx,
        MarkProject {
            folder: folder.folder_id.clone(),
            project_slug: slug.to_owned(),
            display_name: before.is_root.then(|| "My library".to_owned()),
        },
    );
    request.preconditions.revision = Some(before.revision);
    store
        .mark_project(ctx.clone(), request)
        .await
        .unwrap()
        .value
        .revision
}

async fn project_listing(
    store: &CanonicalStore,
    ctx: &SpaceContext,
) -> (ProviderOrigin, serde_json::Value) {
    let proof = store
        .disclosure(
            account(ctx),
            CatalogDisclosure::SpaceProjects(ctx.scope().clone()),
        )
        .await
        .unwrap();
    let mut json: serde_json::Value =
        serde_json::from_str(ClassEgressFence::mcp_metadata(&proof, ctx.auth()).unwrap()).unwrap();
    (proof.current().origin(), json["projects"].take())
}

async fn changes_after(store: &CanonicalStore, ctx: &SpaceContext, after: SpaceSeq) -> Vec<Change> {
    let query = ChangeRead::Log {
        after: ChangeCursor {
            scope: ctx.scope().clone(),
            after,
        },
        through: store
            .read_space(&ctx.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        limit: PageLimit::new(32).unwrap(),
    };
    let ChangeReadResult::Log(page) = store.recent_activity(ctx.clone(), query).await.unwrap()
    else {
        panic!("expected activity log")
    };
    page.changes
}

async fn root_and_space(store: &CanonicalStore, ctx: &SpaceContext, root: &FolderRef) {
    assert_hidden(
        store
            .create_chat(ctx.clone(), chat(ctx, 200, Some(root)))
            .await,
    );
    let old = note(store, ctx, &root.folder_id, 140, DocClass::UserDoc).await;
    let service = collapsed(store, ctx, root, DocClass::AgentMemory, 1).await;
    let ordinary = collapsed(store, ctx, root, DocClass::UserDoc, 71).await;
    let revision = mark(store, ctx, root, "home").await;
    let scoped = pinned(ctx, root);
    let current = origin(store, &scoped, &old).await;
    admit(store, &scoped, current, Some(root)).await.unwrap();
    admit(store, ctx, service.clone(), None).await.unwrap();
    assert_validation_err(
        &admit(store, ctx, ordinary, None).await,
        ValidationReason::SourceMismatch,
    );

    for source in [
        CatalogDisclosure::Space(ctx.scope().clone()),
        CatalogDisclosure::SpaceProjects(ctx.scope().clone()),
    ] {
        let proof = store
            .disclosure(account(ctx), source.clone())
            .await
            .unwrap();
        assert!(ClassEgressFence::mcp_metadata(&proof, scoped.auth()).is_err());
        assert_hidden(store.disclosure(account(&scoped), source).await);
        assert_hidden(admit(store, &scoped, proof.current().origin(), Some(root)).await);
    }
    let mut stale = ctx.scope().clone();
    stale.incarnation = sample_incarnation(238);
    assert_validation_err(
        &store
            .disclosure(
                account(ctx),
                CatalogDisclosure::SpaceProjects(stale.clone()),
            )
            .await,
        ValidationReason::HistoryIncarnationMismatch,
    );
    let stale_ctx = SpaceContext::new(ctx.auth().clone(), stale.clone(), make_budget()).unwrap();
    assert_validation_err(
        &store.project_by_slug(stale_ctx, "home".into()).await,
        ValidationReason::HistoryIncarnationMismatch,
    );
    let (mut stale_origin, _) = project_listing(store, ctx).await;
    let ProviderOrigin::SpaceProjects { history, .. } = &mut stale_origin else {
        unreachable!()
    };
    *history = stale;
    assert_validation_err(
        &admit(store, ctx, stale_origin, None).await,
        ValidationReason::HistoryIncarnationMismatch,
    );
    // The thread itself belongs to the project. Its derived payload still
    // requires every Space-level permission retained in the branch.
    for (seed, delta) in [
        (
            202,
            BranchEgressScope {
                space_metadata: BTreeSet::from([root.space_id.clone()]),
                ..Default::default()
            },
        ),
        (
            203,
            BranchEgressScope {
                skill_spaces: BTreeSet::from([root.space_id.clone()]),
                ..Default::default()
            },
        ),
    ] {
        let source = model_origin(store, ctx, seed, Some(root), delta).await;
        admit(store, ctx, source.clone(), Some(root)).await.unwrap();
        assert_hidden(admit(store, &scoped, source, Some(root)).await);
    }
    let proof = store
        .disclosure(account(&scoped), CatalogDisclosure::Folder(root.clone()))
        .await
        .unwrap();
    let rendered: serde_json::Value =
        serde_json::from_str(ClassEgressFence::mcp_metadata(&proof, scoped.auth()).unwrap())
            .unwrap();
    assert_eq!(rendered["isRoot"], true);
    assert_eq!(rendered["name"], "My library");
    assert_eq!(rendered["path"], "");
    assert!(rendered["parent"].is_null());

    let before_slots = store.read_space(&root.space_id).await.unwrap().last_seq;
    let user_slot = {
        let resolved = store
            .inspect_memory_target(
                account(ctx),
                MemoryTarget::User {
                    owner: ctx.auth().principal().clone(),
                },
                "navigation".into(),
            )
            .await
            .unwrap()
            .resolved;
        store
            .append_memory(
                ctx.clone(),
                next_mutation(
                    ctx.scope(),
                    ctx.auth().principal(),
                    AppendMemory {
                        target: resolved.clone(),
                        text: "Personal navigation fact.".into(),
                        summary: None,
                        mode: MemoryWriteMode::RequireAbsent,
                    },
                ),
            )
            .await
            .unwrap();
        resolved.note
    };
    let project_slot = {
        let resolved = store
            .inspect_memory_target(
                account(&scoped),
                MemoryTarget::Project {
                    folder: root.clone(),
                },
                "navigation".into(),
            )
            .await
            .unwrap()
            .resolved;
        store
            .append_memory(
                scoped.clone(),
                next_mutation(
                    scoped.scope(),
                    scoped.auth().principal(),
                    AppendMemory {
                        target: resolved.clone(),
                        text: "Project navigation fact.".into(),
                        summary: None,
                        mode: MemoryWriteMode::RequireAbsent,
                    },
                ),
            )
            .await
            .unwrap();
        resolved.note
    };
    let unbound = NoteRef {
        space_id: root.space_id.clone(),
        note_id: sample_note_id(1),
    };
    for (reader, personal) in [(ctx, true), (&scoped, false)] {
        let assignments: BTreeMap<_, _> = changes_after(store, reader, before_slots)
            .await
            .into_iter()
            .filter_map(|change| match change.entity {
                EntityId::Note(note) => Some((note, change.provenance.unwrap().project)),
                _ => None,
            })
            .collect();
        assert_eq!(
            assignments[&project_slot.note_id].as_ref(),
            Some(&root.folder_id)
        );
        assert_eq!(
            assignments.get(&user_slot.note_id),
            personal.then_some(&None)
        );
    }
    let thread = store
        .create_chat(ctx.clone(), chat(ctx, 200, Some(root)))
        .await
        .unwrap()
        .value
        .id;
    let input = AppendChat {
        referenced_notes: vec![user_slot, project_slot.clone(), unbound],
        ..entry(&thread)
    };
    let human = store
        .append_chat(ctx.clone(), command(ctx, input))
        .await
        .unwrap()
        .value;
    let original = store
        .read_chat(ctx.clone(), read(&thread, human.seq))
        .await
        .unwrap();
    assert_eq!(original.entries[0].referenced_notes.len(), 3);
    let branch = store
        .read_chat(scoped.clone(), read(&thread, human.seq))
        .await
        .unwrap();
    assert_eq!(branch.thread.project_folder, Some(root.folder_id.clone()));
    assert_eq!(branch.entries[0].referenced_notes, [project_slot]);
    assert_hidden(
        store
            .read_chat(
                scoped.clone(),
                read(&sample_thread_id(1), ThreadEntrySeq::new(1).unwrap()),
            )
            .await,
    );

    let (visible, projects) = project_listing(store, ctx).await;
    assert_eq!(
        projects,
        serde_json::json!([{
            "folderId": root.folder_id, "projectSlug": "home", "name": "My library",
            "isRoot": true, "projectArchived": false,
        }])
    );
    let mut archive = command(
        ctx,
        SetProjectArchived {
            folder: root.folder_id.clone(),
            archived: true,
        },
    );
    archive.preconditions.revision = Some(revision);
    store
        .set_project_archived(ctx.clone(), archive)
        .await
        .unwrap();
    assert_validation_err(
        &admit(store, ctx, visible, None).await,
        ValidationReason::SourceMismatch,
    );
    assert_eq!(project_listing(store, ctx).await.1, serde_json::json!([]));
    admit(store, ctx, service, None).await.unwrap();
    store
        .read_chat(scoped, read(&thread, human.seq))
        .await
        .unwrap();
}

async fn folder_disclosure(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    team: &FolderRef,
    docs: &FolderRef,
    docs_revision: RevisionId,
) {
    let team_scope = pinned(ctx, team);
    let docs_scope = pinned(ctx, docs);
    // A selected project restricts remote query disclosure even for a broad owner.
    let wrong_folder = store
        .acquire_egress(
            account(ctx),
            ProviderEgressRequest {
                origins: Vec::new(),
                primary: ctx.scope().clone(),
                project: Some(team.clone()),
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::from([docs.folder_id.clone()]),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await;
    assert!(matches!(
        wrong_folder,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    let source = CatalogDisclosure::Folder(docs.clone());
    let full = store
        .disclosure(account(ctx), source.clone())
        .await
        .unwrap();
    let proof = store
        .disclosure(account(&docs_scope), source.clone())
        .await
        .unwrap();
    assert_hidden(store.disclosure(account(&team_scope), source).await);
    assert!(ClassEgressFence::mcp_metadata(&full, docs_scope.auth()).is_err());
    assert_eq!(full.current().origin(), proof.current().origin());
    let text = ClassEgressFence::mcp_metadata(&proof, docs_scope.auth()).unwrap();
    assert!(!text.contains("Team"));
    assert!(!text.contains(team.folder_id.as_str()));
    let rendered: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(rendered["path"], "Docs");
    assert!(rendered["parent"].is_null());
    let ProviderCurrentContent::Folder {
        ancestor_folders,
        ancestor_revisions,
        ..
    } = admit(store, &docs_scope, full.current().origin(), Some(docs))
        .await
        .unwrap()
    else {
        panic!("expected folder proof")
    };
    assert_eq!(
        ancestor_folders.as_slice(),
        std::slice::from_ref(&docs.folder_id)
    );
    assert_eq!(ancestor_revisions, [docs_revision]);

    // Both disclosures have the same canonical origin, but only one showed
    // the parent. A saved answer must retain that difference on re-dispatch.
    let mut full_scope = BranchEgressScope::default();
    full_scope.record_current(full.current());
    let broad = model_origin(store, ctx, 205, Some(docs), full_scope).await;
    admit(store, ctx, broad.clone(), Some(docs)).await.unwrap();
    assert_hidden(admit(store, &docs_scope, broad, Some(docs)).await);
    let mut clipped_scope = BranchEgressScope::default();
    clipped_scope.record_current(proof.current());
    let clipped = model_origin(store, ctx, 206, Some(docs), clipped_scope).await;
    admit(store, &docs_scope, clipped, Some(docs))
        .await
        .unwrap();
}

async fn activity(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    team: &FolderRef,
    docs: &FolderRef,
    before: SpaceSeq,
    old: &NoteRevision,
) {
    let team_scope = pinned(ctx, team);
    let docs_scope = pinned(ctx, docs);
    // The pre-mark head is readable, but its original event still belongs to Team.
    let fresh = note(store, ctx, &docs.folder_id, 211, DocClass::UserDoc).await;
    let event = changes_after(store, ctx, before)
        .await
        .into_iter()
        .find(|e| e.entity == EntityId::Note(fresh.note.clone()))
        .unwrap();
    assert_eq!(
        event.provenance.as_ref().unwrap().path,
        "Team/Docs/note-211.md"
    );
    let projection = MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Projection),
        budget: make_budget(),
    };
    let (filtered, taint) = store
        .filter_projection_event_change(&projection, &docs_scope, event)
        .await
        .unwrap()
        .unwrap();
    taint.discard();
    assert_eq!(filtered.provenance.unwrap().path, "Docs/note-211.md");
    for (reader, visible) in [(&team_scope, false), (&docs_scope, true)] {
        let changes = changes_after(store, reader, before).await;
        assert!(
            !changes
                .iter()
                .any(|e| e.entity == EntityId::Note(old.note.clone()))
        );
        let event = changes
            .iter()
            .find(|e| e.entity == EntityId::Note(fresh.note.clone()));
        if visible {
            let provenance = event.unwrap().provenance.as_ref().unwrap();
            assert_eq!(provenance.project.as_ref(), Some(&docs.folder_id));
            assert_eq!(provenance.path, "Docs/note-211.md");
        } else {
            assert!(event.is_none());
        }
    }
}

async fn nested(store: &CanonicalStore, ctx: &SpaceContext, root: &FolderRef) {
    let team = FolderRef {
        space_id: root.space_id.clone(),
        folder_id: sample_folder_id(202),
    };
    let docs = FolderRef {
        space_id: root.space_id.clone(),
        folder_id: sample_folder_id(203),
    };
    let loose = FolderRef {
        space_id: root.space_id.clone(),
        folder_id: sample_folder_id(204),
    };
    let epoch = LeaseEpoch::new(1).unwrap();
    for (folder, parent, slug) in [
        (&team, root, "Team"),
        (&docs, &team, "Docs"),
        (&loose, &team, "Loose"),
    ] {
        store
            .create_folder(CreateFolderSpec {
                scope: ctx.scope().clone(),
                active_epoch: epoch,
                folder_id: folder.folder_id.clone(),
                parent: Some(parent.folder_id.clone()),
                slug: slug.into(),
                display_name: slug.into(),
                is_project: false,
                project_slug: None,
                actor: ctx.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let team_revision = mark(store, ctx, &team, "team").await;
    let team_scope = pinned(ctx, &team);
    let docs_scope = pinned(ctx, &docs);
    let before = store.read_space(&root.space_id).await.unwrap().last_seq;
    let old = note(store, ctx, &docs.folder_id, 210, DocClass::UserDoc).await;
    let obsolete = origin(store, &team_scope, &old).await;
    admit(store, &team_scope, obsolete.clone(), Some(&team))
        .await
        .unwrap();
    let mut previous_scope = BranchEgressScope::default();
    previous_scope.insert_note_witness(NoteEgressWitness {
        reference: NoteRef {
            space_id: team.space_id.clone(),
            note_id: old.note.clone(),
        },
        class: DocClass::UserDoc,
        project: Some(team.folder_id.clone()),
    });
    let saved = model_origin(store, ctx, 207, Some(&team), previous_scope).await;
    admit(store, &team_scope, saved.clone(), Some(&team))
        .await
        .unwrap();
    let docs_revision = mark(store, ctx, &docs, "team-docs").await;
    let current = origin(store, &docs_scope, &old).await;
    assert_ne!(obsolete, current);
    admit(store, &docs_scope, current, Some(&docs))
        .await
        .unwrap();
    assert_hidden(admit(store, &team_scope, obsolete.clone(), Some(&team)).await);
    assert_validation_err(
        &admit(store, ctx, obsolete, None).await,
        ValidationReason::SourceMismatch,
    );
    assert_hidden(admit(store, &team_scope, saved.clone(), Some(&team)).await);
    assert_validation_err(
        &admit(store, ctx, saved.clone(), None).await,
        ValidationReason::SourceMismatch,
    );
    let ProviderOrigin::Chat { thread, entry, .. } = saved else {
        panic!("expected chat origin")
    };
    // Historical chat reads stay available after an external dispatch is denied.
    let branch = store
        .read_chat(team_scope.clone(), read(&thread, entry))
        .await
        .unwrap();
    assert!(branch.entries.iter().any(|e| e.seq == entry));

    activity(store, ctx, &team, &docs, before, &old).await;
    folder_disclosure(store, ctx, &team, &docs, docs_revision).await;

    let moved = note(store, ctx, &loose.folder_id, 212, DocClass::UserDoc).await;
    let previous = origin(store, &team_scope, &moved).await;
    let mut move_branch = command(
        ctx,
        MoveFolder {
            folder: loose.folder_id.clone(),
            new_parent: Some(docs.folder_id.clone()),
        },
    );
    move_branch.preconditions.revision = Some(
        store
            .resolve_folder_path(ctx.clone(), Some(loose.folder_id.clone()), String::new())
            .await
            .unwrap()
            .unwrap()
            .revision,
    );
    store.move_folder(ctx.clone(), move_branch).await.unwrap();
    let reassigned = origin(store, &docs_scope, &moved).await;
    admit(store, &docs_scope, reassigned, Some(&docs))
        .await
        .unwrap();
    assert_hidden(admit(store, &team_scope, previous, Some(&team)).await);

    // A note move creates a new revision. Even an origin produced by the
    // unrestricted owner, carrying the new placement, cannot reveal its past.
    let former = note(store, ctx, &team.folder_id, 213, DocClass::UserDoc).await;
    let mut move_note = command(
        ctx,
        MoveNote {
            note: former.note.clone(),
            parent: Some(docs.folder_id.clone()),
            slug: "transferred".into(),
        },
    );
    move_note.preconditions.revision = Some(former.revision.clone());
    store.move_note(ctx.clone(), move_note).await.unwrap();
    let historical = origin(store, ctx, &former).await;
    let wide = admit(store, ctx, historical.clone(), None).await.unwrap();
    assert!(!wide.in_project(&docs));
    assert_hidden(admit(store, &docs_scope, historical, Some(&docs)).await);

    store
        .create_chat(ctx.clone(), chat(ctx, 201, Some(&docs)))
        .await
        .unwrap();
    // The archived root does not hide active nested projects. Trashing an
    // ancestor must hide both the ancestor and every project below it.
    let (listing, projects) = project_listing(store, ctx).await;
    let ids: BTreeSet<_> = projects
        .as_array()
        .unwrap()
        .iter()
        .map(|project| project["folderId"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        BTreeSet::from([team.folder_id.as_str(), docs.folder_id.as_str()])
    );
    store
        .set_folder_lifecycle(
            ctx.scope(),
            epoch,
            &team.folder_id,
            &team_revision,
            Lifecycle::Trashed,
            ctx.auth().principal(),
            None,
        )
        .await
        .unwrap();
    assert_hidden(
        store
            .create_chat(ctx.clone(), chat(ctx, 204, Some(&docs)))
            .await,
    );
    assert_validation_err(
        &admit(store, ctx, listing, None).await,
        ValidationReason::SourceMismatch,
    );
    assert_eq!(project_listing(store, ctx).await.1, serde_json::json!([]));
}

async fn context(store: &CanonicalStore, seed: u8) -> (SpaceContext, FolderRef) {
    let owner = sample_principal_id(seed);
    let root = FolderRef {
        space_id: sample_space_id(seed),
        folder_id: sample_folder_id(201),
    };
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: root.space_id.clone(),
            incarnation: sample_incarnation(seed),
            root_folder_id: root.folder_id.clone(),
            slug: format!("egress-projects-{seed}"),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let grants = owner_ctx(&scope, owner.clone()).auth().spaces().clone();
    let manager = VerifiedHuman::attest(owner, GrantId::from_bytes([7; 16]), grants, true)
        .with_human_management(true);
    let ctx =
        SpaceContext::new(EngineAuthContext::for_human(manager), scope, make_budget()).unwrap();
    (ctx, root)
}

async fn concurrent_project_reads(store: &CanonicalStore) {
    use notarium_canonical::test_pause::pause_once;
    use std::{sync::Arc, time::Duration};
    use tokio::{sync::Barrier, time::timeout};
    let (ctx, root) = context(store, 203).await;
    mark(store, &ctx, &root, "home").await;
    let docs = FolderRef {
        space_id: root.space_id.clone(),
        folder_id: sample_folder_id(202),
    };
    store
        .create_folder(CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: docs.folder_id.clone(),
            parent: None,
            slug: "docs".into(),
            display_name: "Docs".into(),
            is_project: false,
            project_slug: None,
            actor: ctx.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let mut notes = Vec::new();
    for seed in 1..=9 {
        notes.push(note(store, &ctx, &docs.folder_id, seed, DocClass::UserDoc).await);
    }
    notes.sort_by(|a, b| a.note.as_str().cmp(b.note.as_str()));
    let references = || {
        notes
            .iter()
            .map(|n| NoteRef {
                space_id: root.space_id.clone(),
                note_id: n.note.clone(),
            })
            .collect()
    };
    let barrier = Arc::new(Barrier::new(2));
    let batch = pause_once(
        barrier.clone(),
        store.visible_notes_batch(account(&pinned(&ctx, &root)), references()),
    );
    let unrelated = async {
        barrier.wait().await;
        note(store, &ctx, &root.folder_id, 20, DocClass::UserDoc).await;
        barrier.wait().await;
    };
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(batch, unrelated)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().len(), 9);
    let barrier = Arc::new(Barrier::new(2));
    let batch = pause_once(
        barrier.clone(),
        store.visible_notes_batch(account(&pinned(&ctx, &root)), references()),
    );
    let change = async {
        barrier.wait().await;
        mark(store, &ctx, &docs, "docs").await;
        barrier.wait().await;
    };
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(batch, change)
    })
    .await
    .unwrap();
    assert_validation_err(&result, ValidationReason::CursorStale);

    // Every revision predates the new project. Only a current head can
    // authorize its old placement for the new project grant.
    let barrier = Arc::new(Barrier::new(2));
    let seed = pause_once(
        barrier.clone(),
        store.read_changes(
            pinned(&ctx, &docs),
            ChangeRead::Seed {
                scope: ctx.scope().clone(),
                cutoff: None,
                limit: PageLimit::new(1).unwrap(),
            },
        ),
    );
    let replace_second = async {
        barrier.wait().await;
        let mut change = command(
            &ctx,
            MoveNote {
                note: notes[1].note.clone(),
                parent: Some(docs.folder_id.clone()),
                slug: "renamed".into(),
            },
        );
        change.preconditions.revision = Some(notes[1].revision.clone());
        store.move_note(ctx.clone(), change).await.unwrap();
        barrier.wait().await;
    };
    let (result, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(seed, replace_second)
    })
    .await
    .unwrap();
    assert_validation_err(&result, ValidationReason::CursorStale);

    // All nine children leave and return together. No valid snapshot
    // contains only the ninth child.
    let loose = sample_folder_id(203);
    for seed in 203..=212 {
        let folder = sample_folder_id(seed);
        store
            .create_folder(CreateFolderSpec {
                scope: ctx.scope().clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                folder_id: folder.clone(),
                parent: (seed != 203).then(|| loose.clone()),
                slug: format!("folder-{seed}"),
                display_name: format!("Folder {seed}"),
                is_project: false,
                project_slug: None,
                actor: ctx.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        if seed != 203 {
            note(store, &ctx, &folder, seed, DocClass::UserDoc).await;
        }
    }
    let move_loose = async |parent| {
        let mut change = command(
            &ctx,
            MoveFolder {
                folder: loose.clone(),
                new_parent: parent,
            },
        );
        change.preconditions.revision = Some(
            store
                .resolve_folder_path(ctx.clone(), Some(loose.clone()), String::new())
                .await
                .unwrap()
                .unwrap()
                .revision,
        );
        store.move_folder(ctx.clone(), change).await.unwrap();
    };
    let cutoff = store.read_space(&root.space_id).await.unwrap().last_seq;
    move_loose(Some(docs.folder_id.clone())).await;
    let barrier = Arc::new(Barrier::new(2));
    let seed = pause_once(
        barrier.clone(),
        store.read_changes(
            pinned(&ctx, &root),
            ChangeRead::Seed {
                scope: ctx.scope().clone(),
                cutoff: Some(cutoff),
                limit: PageLimit::new(20).unwrap(),
            },
        ),
    );
    let return_branch = async {
        barrier.wait().await;
        move_loose(None).await;
        barrier.wait().await;
    };
    let (page, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(seed, return_branch)
    })
    .await
    .unwrap();
    assert_validation_err(&page, ValidationReason::CursorStale);
}

async fn check(store: &CanonicalStore) {
    Box::pin(concurrent_project_reads(store)).await;
    let (ctx, root) = context(store, 201).await;
    Box::pin(root_and_space(store, &ctx, &root)).await;
    Box::pin(nested(store, &ctx, &root)).await;
    let (ctx, root) = context(store, 202).await;
    Box::pin(memory_bucket_assignments(store, &ctx, &root)).await;
}

#[tokio::test]
async fn sqlite_root_and_nested_project_egress() {
    let temp = TempDataRoot::new("root-project-egress");
    let config = CanonicalConfig::local_default(sample_installation_id(201), temp.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    check(&store).await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_root_and_nested_project_egress() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(201), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    check(&store).await;
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}
