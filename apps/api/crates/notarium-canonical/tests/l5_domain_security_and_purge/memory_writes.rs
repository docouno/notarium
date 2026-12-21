use super::*;
use notarium_core::ports::{AccountContext, ControlCatalogPort, MemoryAppendOutcome};

pub(super) async fn check(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    project: FolderId,
) {
    let ctx = owner_ctx(scope, owner.clone(), false, false);
    let account = AccountContext::new(ctx.auth().clone(), make_budget());
    let target = MemoryTarget::Project {
        folder: FolderRef {
            space_id: scope.space_id.clone(),
            folder_id: project,
        },
    };
    let initial = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let snapshot = store
        .inspect_memory_target(account.clone(), target.clone(), "maintenance".into())
        .await
        .unwrap();
    assert!(snapshot.revision.is_none());
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        initial
    );

    let write = |text: &str, summary: Option<&str>, mode| {
        next_mutation(
            scope,
            owner,
            AppendMemory {
                target: snapshot.resolved.clone(),
                text: text.to_owned(),
                summary: summary.map(str::to_owned),
                mode,
            },
        )
    };
    let invalid = store
        .append_memory(
            ctx.clone(),
            write(
                " ",
                Some("Should never appear"),
                MemoryWriteMode::CreateIfMissing,
            ),
        )
        .await;
    assert_validation_err(&invalid, ValidationReason::InvalidState);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        initial
    );

    let create = write(
        "First durable fact.",
        Some("Current summary"),
        MemoryWriteMode::CreateIfMissing,
    );
    let first = store
        .append_memory(ctx.clone(), create.clone())
        .await
        .unwrap();
    assert_eq!(first.value.outcome, MemoryAppendOutcome::Created);
    assert!(first.value.summary_updated);
    assert_eq!(first.receipt.seq(), initial.checked_next().unwrap());
    let changed = Mutation {
        input: AppendMemory {
            summary: Some("Different request".into()),
            ..create.input.clone()
        },
        ..create
    };
    assert_eq!(
        store.append_memory(ctx.clone(), changed).await.unwrap_err(),
        PortError::Domain(DomainError::IdempotencyKeyReused),
    );
    assert!(matches!(
        store.append_memory(
            ctx.clone(), write("Stale proposal.", None, MemoryWriteMode::RequireAbsent),
        ).await,
        Err(PortError::Domain(DomainError::RevisionConflict { current, .. }))
            if current == first.value.revision.revision,
    ));

    let revise = next_mutation_rev(
        scope,
        owner,
        first.value.revision.revision,
        write(
            "Second durable fact.",
            None,
            MemoryWriteMode::RequireExisting,
        )
        .input,
    );
    let mut invalid = revise.clone();
    invalid.preconditions.schema_revision = Some(None);
    assert_validation_err(
        &store.append_memory(ctx.clone(), invalid.clone()).await,
        ValidationReason::InvalidState,
    );
    let (a, b) = tokio::join!(
        store.append_memory(ctx.clone(), revise.clone()),
        store.append_memory(ctx.clone(), revise),
    );
    assert_validation_err(
        &store.append_memory(ctx.clone(), invalid).await,
        ValidationReason::InvalidState,
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_eq!(a.value.revision, b.value.revision);
    assert_eq!(a.receipt, b.receipt);
    assert_eq!(a.replayed, a.value.outcome == MemoryAppendOutcome::Skipped);
    assert_eq!(b.replayed, b.value.outcome == MemoryAppendOutcome::Skipped);
    assert!(matches!(
        (a.value.outcome, b.value.outcome),
        (MemoryAppendOutcome::Appended, MemoryAppendOutcome::Skipped)
            | (MemoryAppendOutcome::Skipped, MemoryAppendOutcome::Appended)
    ));
    assert!(!a.value.summary_updated);
    let note_id = snapshot.resolved.note.note_id.clone();
    let snapshot = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: note_id,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    let carrier = snapshot.document.explicit_read(ctx.auth()).unwrap();
    let header = notarium_syntax::frontmatter::analyze(carrier, DocClass::AgentMemory).unwrap();
    assert_eq!(
        header.fields.unwrap().get("summary"),
        Some(&YamlValue::String("Current summary".into())),
    );
    assert_eq!(carrier.matches("First durable fact.").count(), 1);
    assert_eq!(carrier.matches("Second durable fact.").count(), 1);
    assert!(!carrier.contains("Stale proposal."));

    Box::pin(rollback_new_category(
        store,
        &ctx,
        &account,
        target.clone(),
        owner,
    ))
    .await;

    let parallel = store
        .inspect_memory_target(account, target, "parallel".into())
        .await
        .unwrap();
    let append = |text: &str| {
        store.append_memory(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                AppendMemory {
                    target: parallel.resolved.clone(),
                    text: text.to_owned(),
                    summary: None,
                    mode: MemoryWriteMode::CreateIfMissing,
                },
            ),
        )
    };
    let (first, second) = tokio::join!(append("Unique first."), append("Unique second."));
    let outcomes = (first.unwrap().value.outcome, second.unwrap().value.outcome);
    assert!(matches!(
        outcomes,
        (MemoryAppendOutcome::Created, MemoryAppendOutcome::Appended)
            | (MemoryAppendOutcome::Appended, MemoryAppendOutcome::Created)
    ));
    let snap = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: parallel.resolved.note.note_id,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    let content = snap.document.explicit_read(ctx.auth()).unwrap();
    assert_eq!(content.matches("Unique first.").count(), 1);
    assert_eq!(content.matches("Unique second.").count(), 1);
}

async fn rollback_new_category(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    account: &AccountContext,
    target: MemoryTarget,
    owner: &PrincipalId,
) {
    let category = "rollback-new";
    let slot = || store.inspect_memory_target(account.clone(), target.clone(), category.into());
    let original = slot().await.unwrap();
    let write = |text: &str, summary: Option<&str>| {
        next_mutation(
            ctx.scope(),
            owner,
            AppendMemory {
                target: original.resolved.clone(),
                text: text.into(),
                summary: summary.map(str::to_owned),
                mode: MemoryWriteMode::CreateIfMissing,
            },
        )
    };
    // Rolling back the second run restores the first tombstone. A subsequent
    // observation must still start from an empty carrier at the same stable ID.
    for n in [237, 238] {
        let run = sample_run_id(n);
        let auth = ctx
            .auth()
            .for_agent_run(
                run.clone(),
                ctx.scope().space_id.clone(),
                ChatAudience::Personal,
                ctx.auth().spaces().clone(),
            )
            .unwrap();
        let agent = SpaceContext::new(auth, ctx.scope().clone(), make_budget()).unwrap();
        let created = store
            .append_memory(agent, write("Undone observation.", Some("Undone summary")))
            .await
            .unwrap();
        assert_eq!(created.value.outcome, MemoryAppendOutcome::Created);
        let undone = store
            .rollback_agent_run_by_id(ctx.clone(), next_mutation(ctx.scope(), owner, run))
            .await
            .unwrap();
        assert_eq!(undone.value.trashed.len() + undone.value.restored.len(), 1);
        assert!(slot().await.unwrap().revision.is_none());
    }
    let new = write("New observation.", None);
    let created = store.append_memory(ctx.clone(), new.clone()).await.unwrap();
    assert_eq!(created.value.outcome, MemoryAppendOutcome::Created);
    let replayed = store.append_memory(ctx.clone(), new).await.unwrap();
    assert!(!created.replayed);
    assert!(replayed.replayed);
    assert_eq!(replayed.receipt, created.receipt);
    let note = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: original.resolved.note.note_id.clone(),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    let carrier = note.document.explicit_read(ctx.auth()).unwrap();
    assert_eq!(carrier.matches("New observation.").count(), 1);
    assert!(!carrier.contains("Undone"));

    store
        .delete_note(
            ctx.clone(),
            next_mutation(
                ctx.scope(),
                owner,
                DeleteNote {
                    note: original.resolved.note.note_id.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        slot().await.unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert_eq!(
        store
            .append_memory(ctx.clone(), write("Do not revive.", None))
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
}

fn pinned(ctx: &SpaceContext, project: &FolderId) -> SpaceContext {
    make_human_ctx(
        ctx.scope(),
        ctx.auth().principal().clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: Some(project.clone()),
        },
        true,
        true,
    )
}

fn account(ctx: &SpaceContext) -> AccountContext {
    AccountContext::new(ctx.auth().clone(), make_budget())
}

fn command<T>(ctx: &SpaceContext, input: T) -> Mutation<T> {
    next_mutation(ctx.scope(), ctx.auth().principal(), input)
}

fn get(note: &NoteId, revision: Option<RevisionId>) -> GetNote {
    GetNote {
        note: note.clone(),
        revision,
        causal: CausalBasis::Exact(ReceiptSet::default()),
    }
}

fn append(ctx: &SpaceContext, target: &ResolvedMemoryTarget) -> Mutation<AppendMemory> {
    command(
        ctx,
        AppendMemory {
            target: target.clone(),
            text: "One observation.".into(),
            summary: None,
            mode: MemoryWriteMode::CreateIfMissing,
        },
    )
}

#[track_caller]
fn assert_hidden<T>(result: Result<T, PortError>) {
    assert_eq!(
        result.err(),
        Some(PortError::Domain(DomainError::ResourceNotFound))
    );
}

fn project_target(ctx: &SpaceContext, folder: &FolderId) -> MemoryTarget {
    MemoryTarget::Project {
        folder: FolderRef {
            space_id: ctx.scope().space_id.clone(),
            folder_id: folder.clone(),
        },
    }
}

async fn check_root_slots(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    root: &FolderId,
    personal: bool,
) {
    use notarium_core::ports::MarkProject;
    let project = project_target(ctx, root);
    let user = MemoryTarget::User {
        owner: ctx.auth().principal().clone(),
    };
    let root_ctx = pinned(ctx, root);
    let category = "decisions";
    assert_hidden(
        store
            .inspect_memory_target(account(ctx), project.clone(), category.into())
            .await,
    );
    let personal_slot = if personal {
        let slot = store
            .inspect_memory_target(account(ctx), user.clone(), category.into())
            .await
            .unwrap()
            .resolved;
        store
            .append_memory(ctx.clone(), append(ctx, &slot))
            .await
            .unwrap();
        Some(slot)
    } else {
        None
    };
    let root_snapshot = store
        .resolve_folder_path(ctx.clone(), Some(root.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    store
        .mark_project(
            ctx.clone(),
            next_mutation_rev(
                ctx.scope(),
                ctx.auth().principal(),
                root_snapshot.revision,
                MarkProject {
                    folder: root.clone(),
                    project_slug: "library".into(),
                    display_name: Some("Library".into()),
                },
            ),
        )
        .await
        .unwrap();
    assert_hidden(
        store
            .inspect_memory_target(account(&root_ctx), user.clone(), category.into())
            .await,
    );

    let project_slot = store
        .inspect_memory_target(account(&root_ctx), project.clone(), category.into())
        .await
        .unwrap()
        .resolved;
    let project_note = &project_slot.note.note_id;
    if let Some(slot) = personal_slot {
        assert_ne!(slot.note, project_slot.note);
        let read = get(&slot.note.note_id, None);
        let wide = store
            .get_note_metadata(ctx.clone(), read.clone())
            .await
            .unwrap()
            .provenance
            .unwrap();
        assert_eq!(wide.project, None);
        assert_eq!(wide.path, "memory-decisions.md");
        assert_hidden(store.get_note(root_ctx.clone(), read).await);
        assert_hidden(
            store
                .append_memory(root_ctx.clone(), append(&root_ctx, &slot))
                .await,
        );
        let purge = command(
            ctx,
            DeleteNote {
                note: slot.note.note_id,
                disposition: DeleteDisposition::Purge,
            },
        );
        let removed = store.delete_note(ctx.clone(), purge.clone()).await.unwrap();
        assert_hidden(store.delete_note(root_ctx.clone(), purge.clone()).await);
        let retry = store.delete_note(ctx.clone(), purge).await.unwrap();
        assert!(retry.replayed);
        assert_eq!(removed.receipt, retry.receipt);
    }

    if !personal {
        let first = store
            .append_memory(root_ctx.clone(), append(&root_ctx, &project_slot))
            .await
            .unwrap();
        assert_eq!(first.value.outcome, MemoryAppendOutcome::Created);
    }
    let add = append(&root_ctx, &project_slot);
    let result = store
        .append_memory(root_ctx.clone(), add.clone())
        .await
        .unwrap();
    assert_eq!(
        result.value.outcome,
        if personal {
            MemoryAppendOutcome::Created
        } else {
            MemoryAppendOutcome::Appended
        }
    );
    let read = get(project_note, Some(result.value.revision.revision.clone()));
    let provenance = store
        .get_note(root_ctx.clone(), read.clone())
        .await
        .unwrap()
        .provenance
        .unwrap();
    assert_eq!(provenance.project.as_ref(), Some(root));
    assert_eq!(provenance.path, "project-memory-decisions.md");
    Box::pin(check_slot_guards(store, ctx, &root_ctx, &project_slot)).await;

    if personal {
        // An unbound memory note below the root belongs to the project,
        // including when its parent is created in the same transaction.
        let child = sample_note_id(34);
        let create = command(
            &root_ctx,
            CreateNoteAt {
                note: child.clone(),
                destination: NoteDestination::EnsureSuffix {
                    base: None,
                    suffix: "notes".into(),
                },
                slug: "ordinary".into(),
                class: DocClass::AgentMemory,
                carrier: "# Ordinary\n".into(),
                folder_page: false,
            },
        );
        store
            .create_note_at(root_ctx.clone(), create.clone())
            .await
            .unwrap();
        assert!(
            store
                .create_note_at(root_ctx.clone(), create)
                .await
                .unwrap()
                .replayed
        );
        let child_meta = store
            .get_note_metadata(root_ctx.clone(), get(&child, None))
            .await
            .unwrap();
        assert_eq!(child_meta.provenance.unwrap().project.as_ref(), Some(root));
        assert_hidden(
            store
                .move_note(
                    root_ctx.clone(),
                    command(
                        &root_ctx,
                        MoveNote {
                            note: child,
                            parent: None,
                            slug: "ordinary".into(),
                        },
                    ),
                )
                .await,
        );
        Box::pin(check_moving_boundary(store, ctx, &root_ctx, &add)).await;
    }
    let purge = command(
        &root_ctx,
        DeleteNote {
            note: project_note.clone(),
            disposition: DeleteDisposition::Purge,
        },
    );
    let removed = store
        .delete_note(root_ctx.clone(), purge.clone())
        .await
        .unwrap();
    let repeated = store.delete_note(root_ctx.clone(), purge).await.unwrap();
    assert!(repeated.replayed);
    assert_eq!(removed.receipt, repeated.receipt);
    assert_hidden(
        store
            .inspect_memory_target(account(ctx), project, category.into())
            .await,
    );
    assert_hidden(
        store
            .append_memory(ctx.clone(), append(ctx, &project_slot))
            .await,
    );
    assert_hidden(store.get_note(root_ctx, read).await);
}

async fn check_slot_guards(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    root_ctx: &SpaceContext,
    slot: &ResolvedMemoryTarget,
) {
    use notarium_core::ports::MoveNoteTo;
    let project_note = &slot.note.note_id;
    let project = &slot.target;
    let illegal_move = store
        .move_note_to(
            root_ctx.clone(),
            command(
                root_ctx,
                MoveNoteTo {
                    note: project_note.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: "child".into(),
                    },
                    slug: "project-memory-decisions".into(),
                },
            ),
        )
        .await;
    assert_validation_err(&illegal_move, ValidationReason::InvalidState);
    assert!(
        store
            .resolve_folder_path(ctx.clone(), None, "child".into())
            .await
            .unwrap()
            .is_none()
    );

    let convert = store
        .update_space_schema(
            ctx.clone(),
            command(
                ctx,
                UpdateSpaceSchema {
                    schema_note: project_note.clone(),
                    parent: None,
                    slug: "schema".into(),
                    carrier: "# Schema\n".into(),
                    schema: BTreeMap::new(),
                    expected_schema_revision: None,
                },
            ),
        )
        .await;
    assert_validation_err(&convert, ValidationReason::InvalidState);

    // Even matching the deterministic ID, class and slug cannot forge a slot.
    let lookalike = store
        .inspect_memory_target(account(ctx), project.clone(), "other".into())
        .await
        .unwrap()
        .resolved;
    let fake = CreateNote {
        folder_page: false,
        note: lookalike.note.note_id.clone(),
        parent: None,
        slug: "project-memory-other".into(),
        class: DocClass::AgentMemory,
        carrier: "---\nclass: agent-memory\ntitle: Other\n---\n".into(),
    };
    assert_hidden(
        store
            .create_note(root_ctx.clone(), command(root_ctx, fake.clone()))
            .await,
    );
    store
        .create_note(ctx.clone(), command(ctx, fake))
        .await
        .unwrap();
    assert_hidden(
        store
            .get_note_metadata(root_ctx.clone(), get(&lookalike.note.note_id, None))
            .await,
    );
    assert_hidden(
        store
            .inspect_memory_target(account(ctx), project.clone(), "other".into())
            .await,
    );
    assert_hidden(
        store
            .append_memory(ctx.clone(), append(ctx, &lookalike))
            .await,
    );
}

async fn check_moving_boundary(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    root_ctx: &SpaceContext,
    root_write: &Mutation<AppendMemory>,
) {
    let team = sample_folder_id(15);
    let nested = sample_folder_id(16);
    let docs = sample_folder_id(17);
    for (folder, parent, slug, project) in [
        (&team, None, "team", true),
        (&nested, Some(team.clone()), "nested", true),
        (&docs, Some(team.clone()), "docs", false),
    ] {
        store
            .create_folder(CreateFolderSpec {
                scope: ctx.scope().clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                folder_id: folder.clone(),
                parent,
                slug: slug.into(),
                display_name: slug.into(),
                is_project: project,
                project_slug: project.then(|| slug.into()),
                actor: ctx.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let team_ctx = pinned(ctx, &team);
    let nested_ctx = pinned(ctx, &nested);
    assert_hidden(
        store
            .append_memory(team_ctx.clone(), root_write.clone())
            .await,
    );
    for (folder, scoped, outside) in [
        (&team, &team_ctx, root_ctx),
        (&nested, &nested_ctx, &team_ctx),
    ] {
        let project = project_target(ctx, folder);
        let slot = store
            .inspect_memory_target(account(scoped), project.clone(), "decisions".into())
            .await
            .unwrap()
            .resolved;
        let write = append(scoped, &slot);
        store
            .append_memory(scoped.clone(), write.clone())
            .await
            .unwrap();
        assert_hidden(store.append_memory(outside.clone(), write).await);
        assert_hidden(
            store
                .inspect_memory_target(account(outside), project, "decisions".into())
                .await,
        );
        let note = store
            .get_note(scoped.clone(), get(&slot.note.note_id, None))
            .await
            .unwrap();
        let provenance = note.provenance.unwrap();
        assert_eq!(provenance.project.as_ref(), Some(folder));
        assert_eq!(
            provenance.path,
            if folder == &team {
                "team/memory-decisions.md"
            } else {
                "nested/memory-decisions.md"
            }
        );
    }

    Box::pin(check_move_history(store, ctx, team, nested.clone(), docs)).await;

    // Moving a project preserves the address and head of its own fixed slot.
    let target = project_target(ctx, &nested);
    let inspect =
        || store.inspect_memory_target(account(&nested_ctx), target.clone(), "decisions".into());
    let before = inspect().await.unwrap();
    let relocation = command(
        ctx,
        MoveFolder {
            folder: nested,
            new_parent: None,
        },
    );
    store.move_folder(ctx.clone(), relocation).await.unwrap();
    let after = inspect().await.unwrap();
    assert_eq!(before.resolved.note, after.resolved.note);
    assert_eq!(before.revision, after.revision);
    store
        .append_memory(nested_ctx.clone(), append(&nested_ctx, &before.resolved))
        .await
        .unwrap();
}

async fn check_move_history(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    team: FolderId,
    nested: FolderId,
    docs: FolderId,
) {
    let team_ctx = pinned(ctx, &team);
    let nested_ctx = pinned(ctx, &nested);
    let note = sample_note_id(68);
    let original = store
        .create_note(
            team_ctx.clone(),
            command(
                &team_ctx,
                CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: Some(docs.clone()),
                    slug: "initial".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Initial\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let run = sample_run_id(211);
    let auth = ctx
        .auth()
        .for_agent_run(
            run.clone(),
            ctx.scope().space_id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    let agent = SpaceContext::new(auth, ctx.scope().clone(), make_budget()).unwrap();
    let latest = store
        .rename_note(
            agent.clone(),
            command(
                &agent,
                RenameNote {
                    note: note.clone(),
                    slug: "latest".into(),
                    title: None,
                    plan: None,
                },
            ),
        )
        .await
        .unwrap();
    let old = get(&note, Some(original.value.revision));
    let head = get(&note, Some(latest.value.revision));
    store
        .get_note(team_ctx.clone(), head.clone())
        .await
        .unwrap();
    let movement = store
        .move_folder(
            ctx.clone(),
            command(
                ctx,
                MoveFolder {
                    folder: docs,
                    new_parent: Some(nested.clone()),
                },
            ),
        )
        .await
        .unwrap();

    let seeded = |reader: SpaceContext| {
        let request = ChangeRead::Seed {
            scope: ctx.scope().clone(),
            cutoff: Some(movement.receipt.seq()),
            limit: PageLimit::new(200).unwrap(),
        };
        let id = note.clone();
        async move {
            let ChangeReadResult::Seed(seed) = store.read_changes(reader, request).await.unwrap()
            else {
                panic!("expected seed")
            };
            seed.notes
                .into_iter()
                .find(|row| row.document.reference().note_id == id)
                .map(|row| row.document.revision().clone())
        }
    };
    let seq = movement.receipt.seq();
    let snapshot = SnapshotCut {
        scope: ctx.scope().clone(),
        generation: ProjectionGeneration::new(1).unwrap(),
        canonical_seq: seq,
        projected_seq: seq,
    };
    let check_cut = async |visible: bool| {
        let target = |projected_at| notarium_canonical::changes::search::SearchDocumentTarget {
            note_id: note.clone(),
            revision: head.revision.clone().unwrap(),
            projected_at,
        };
        let cards = store
            .hydrate_cards(nested_ctx.clone(), snapshot.clone(), vec![note.clone()])
            .await
            .unwrap();
        let hits = store
            .read_authorized_documents_for_search(
                nested_ctx.clone(),
                vec![target(Some(seq)), target(None)],
            )
            .await
            .unwrap();
        let metadata = store
            .read_search_candidate_metadata(&nested_ctx, seq, vec![note.clone()])
            .await
            .unwrap();
        assert_eq!(
            (
                cards[0].is_some(),
                hits[0].is_some(),
                hits[1].is_some(),
                metadata.contains_key(&note)
            ),
            (visible, visible, visible, visible)
        );
    };
    check_cut(true).await;
    assert_eq!(seeded(nested_ctx.clone()).await, head.revision);
    let read = store
        .get_note(nested_ctx.clone(), head.clone())
        .await
        .unwrap();
    let metadata = store
        .get_note_metadata(nested_ctx.clone(), head.clone())
        .await
        .unwrap();
    for provenance in [read.provenance.unwrap(), metadata.provenance.unwrap()] {
        assert_eq!(provenance.path, "nested/docs/latest.md");
        assert_eq!(provenance.project.as_ref(), Some(&nested));
    }
    assert!(
        store
            .note_claims_authored_link(
                nested_ctx.clone(),
                note.clone(),
                head.revision.clone(),
                "latest".into()
            )
            .await
            .unwrap()
    );
    let batch = store
        .get_note_metadata_batch(nested_ctx.clone(), vec![head.clone(), old.clone()])
        .await
        .unwrap();
    assert!(batch[0].is_some() && batch[1].is_none());
    assert_hidden(store.get_note(team_ctx.clone(), head.clone()).await);
    assert_hidden(store.get_note(nested_ctx.clone(), old.clone()).await);
    assert_hidden(
        store
            .get_note_metadata(nested_ctx.clone(), old.clone())
            .await,
    );
    assert_hidden(
        store
            .note_claims_authored_link(
                nested_ctx.clone(),
                note.clone(),
                old.revision.clone(),
                "initial".into(),
            )
            .await,
    );
    assert_hidden(
        store
            .rollback_agent_run_by_id(nested_ctx.clone(), command(&nested_ctx, run.clone()))
            .await,
    );
    store
        .rollback_agent_run_by_id(ctx.clone(), command(ctx, run))
        .await
        .unwrap();
    // The pinned cut is unchanged, but this revision now belongs to history.
    assert_eq!(seeded(ctx.clone()).await, head.revision);
    assert_eq!(seeded(nested_ctx.clone()).await, None);
    check_cut(false).await;
    // A broad read must retain the placement needed for subsequent narrow reads.
    let ChangeReadResult::Seed(seed) = store
        .read_changes(
            ctx.clone(),
            ChangeRead::Seed {
                scope: ctx.scope().clone(),
                cutoff: Some(seq),
                limit: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected seed")
    };
    let row = seed
        .notes
        .into_iter()
        .find(|row| row.document.reference().note_id == note)
        .unwrap();
    assert!(row.document.explicit_read(nested_ctx.auth()).is_err());
    assert!(row.document.explicit_read(ctx.auth()).is_ok());
    assert_hidden(store.get_note(nested_ctx.clone(), head).await);
    let old_meta = store.get_note_metadata(ctx.clone(), old).await.unwrap();
    assert_eq!(old_meta.provenance.unwrap().project.as_ref(), Some(&team));

    // A direct note move creates a new revision in the destination.
    let moved = sample_note_id(69);
    let initial = store
        .create_note(
            team_ctx.clone(),
            command(
                &team_ctx,
                CreateNote {
                    folder_page: false,
                    note: moved.clone(),
                    parent: Some(team.clone()),
                    slug: "handover".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Handover\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let new = store
        .move_note(
            ctx.clone(),
            command(
                ctx,
                MoveNote {
                    note: moved.clone(),
                    parent: Some(nested),
                    slug: "handover".into(),
                },
            ),
        )
        .await
        .unwrap();
    assert_hidden(
        store
            .get_note(
                nested_ctx.clone(),
                get(&moved, Some(initial.value.revision)),
            )
            .await,
    );
    store
        .get_note(nested_ctx, get(&moved, Some(new.value.revision)))
        .await
        .unwrap();
}

async fn check_memory_boundaries(store: &CanonicalStore) {
    for (id, kind, slug) in [
        (1, SpaceKind::Personal, "personal"),
        (2, SpaceKind::Shared, "shared"),
    ] {
        let owner = sample_principal_id(7);
        let root = sample_folder_id(id);
        let record = store
            .create_space(CreateSpaceSpec {
                space_id: sample_space_id(id),
                incarnation: sample_incarnation(id),
                root_folder_id: root.clone(),
                slug: slug.into(),
                kind,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let ctx = owner_ctx(&record.scope, owner, true, true);
        Box::pin(check_root_slots(
            store,
            &ctx,
            &root,
            kind == SpaceKind::Personal,
        ))
        .await;
    }
}

const PURGED_SLOTS: &str = "SELECT COUNT(*) FROM note_heads WHERE lifecycle_state = 'purged'
              AND memory_slot_kind IS NULL AND memory_slot_owner IS NULL AND memory_slot_category IS NULL";

#[tokio::test]
async fn memory_slots_and_moving_boundaries_sqlite() {
    let root = TempDataRoot::new("memory-boundaries");
    let config = CanonicalConfig::local_default(sample_installation_id(1), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    Box::pin(check_memory_boundaries(&store)).await;
    runtime.shutdown().await.unwrap();
    let count: i64 = sqlx::query_scalar(PURGED_SLOTS)
        .fetch_one(&mut root.open_raw_sqlite().await)
        .await
        .unwrap();
    assert_eq!(count, 3);
}

#[tokio::test]
async fn memory_slots_and_moving_boundaries_postgres() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(2), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    Box::pin(check_memory_boundaries(&store)).await;
    runtime.shutdown().await.unwrap();
    let mut pg = fixtures.open_raw_pg().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path TO \"{schema}\""
    )))
    .execute(&mut pg)
    .await
    .unwrap();
    let count: i64 = sqlx::query_scalar(PURGED_SLOTS)
        .fetch_one(&mut pg)
        .await
        .unwrap();
    assert_eq!(count, 3);
    fixtures.drop_pg_schema(&schema).await;
}
