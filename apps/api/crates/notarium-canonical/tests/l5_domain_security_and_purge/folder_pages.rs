use super::*;
use notarium_core::ports::EnsureFolderPath;
use notarium_core::ports::{ChildFolderContent, ChildFoldersRequest};

pub(super) async fn check(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    schema_revision: &RevisionId,
    postgres: bool,
) {
    let ctx = owner_ctx(scope, owner.clone(), true, true);
    let before_covers = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let path = next_mutation(
        scope,
        owner,
        EnsureFolderPath {
            base: None,
            path: "covers/Left".into(),
        },
    );
    let left = store
        .ensure_folder_path(ctx.clone(), path.clone())
        .await
        .unwrap()
        .folder;
    assert_eq!(
        store
            .ensure_folder_path(ctx.clone(), path.clone())
            .await
            .unwrap()
            .folder,
        left
    );
    let wrong_retry = Mutation {
        input: EnsureFolderPath {
            base: None,
            path: "covers/not-created".into(),
        },
        ..path
    };
    assert_eq!(
        store
            .ensure_folder_path(ctx.clone(), wrong_retry)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::IdempotencyKeyReused),
    );
    let right = store
        .ensure_folder_path(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                EnsureFolderPath {
                    base: None,
                    path: "covers/Right".into(),
                },
            ),
        )
        .await
        .unwrap()
        .folder;
    let cover = |parent: FolderId, note: NoteId, slug: &str, folder_page| CreateNote {
        parent: Some(parent),
        note,
        slug: slug.into(),
        folder_page,
        class: DocClass::UserDoc,
        carrier: "# Cover\n\nBody\n".into(),
    };
    let left_note = sample_note_id(235);
    let right_note = sample_note_id(236);
    let bare_index = store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                cover(left.folder_id.clone(), left_note.clone(), "INDEX", false),
            ),
        )
        .await;
    assert_validation_err(&bare_index, ValidationReason::InvalidPathComponent);
    for (folder, note) in [(&left, &left_note), (&right, &right_note)] {
        store
            .create_note(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    cover(folder.folder_id.clone(), note.clone(), "index", true),
                ),
            )
            .await
            .unwrap();
    }
    let cover_at = async |folder: &FolderRef| {
        store
            .resolve_folder_path(ctx.clone(), Some(folder.folder_id.clone()), String::new())
            .await
            .unwrap()
            .unwrap()
            .cover_note
    };
    assert_eq!(cover_at(&left).await.as_ref(), Some(&left_note));
    assert_eq!(cover_at(&right).await.as_ref(), Some(&right_note));

    for (note, parent, slug) in [
        (
            left_note.clone(),
            right.folder_id.clone(),
            "relocated-schema",
        ),
        (left_note.clone(), left.folder_id.clone(), "renamed-schema"),
        (sample_note_id(237), left.folder_id.clone(), "INDEX"),
    ] {
        let request = next_mutation(
            scope,
            owner,
            UpdateSpaceSchema {
                schema_note: note,
                parent: Some(parent),
                slug: slug.into(),
                carrier: "# Schema\n".into(),
                schema: BTreeMap::new(),
                expected_schema_revision: Some(schema_revision.clone()),
            },
        );
        assert_validation_err(
            &store.update_space_schema(ctx.clone(), request).await,
            ValidationReason::InvalidPathComponent,
        );
    }
    assert_eq!(cover_at(&left).await.as_ref(), Some(&left_note));

    let rename = store
        .rename_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameNote {
                    note: left_note.clone(),
                    slug: "index".into(),
                    title: Some("Renamed cover".into()),
                    plan: None,
                },
            ),
        )
        .await
        .unwrap();
    let metadata = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: left_note.clone(),
                revision: Some(rename.value.revision),
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap()
        .provenance
        .unwrap();
    assert_eq!(metadata.title, "Renamed cover");
    assert_eq!(metadata.path, "covers/Left/index.md");
    assert!(metadata.folder_page);

    let move_left = MoveNote {
        note: left_note.clone(),
        parent: Some(right.folder_id.clone()),
        slug: "index".into(),
    };
    assert!(matches!(
        store
            .move_note(ctx.clone(), next_mutation(scope, owner, move_left.clone()))
            .await,
        Err(PortError::Domain(DomainError::PathConflict { .. })),
    ));
    store
        .delete_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: right_note.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(cover_at(&right).await, None);

    let run = sample_run_id(235);
    let agent_auth = ctx
        .auth()
        .for_agent_run(
            run.clone(),
            scope.space_id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    let agent = SpaceContext::new(agent_auth, scope.clone(), make_budget()).unwrap();
    store
        .move_note(agent, next_mutation(scope, owner, move_left))
        .await
        .unwrap();
    assert_eq!(cover_at(&left).await, None);
    assert_eq!(cover_at(&right).await.as_ref(), Some(&left_note));

    let result = store
        .rollback_agent_run_by_id(ctx.clone(), next_mutation(scope, owner, run))
        .await
        .unwrap();
    assert_eq!(result.value.restored[0].note, left_note);
    assert_eq!(cover_at(&left).await.as_ref(), Some(&left_note));
    assert_eq!(cover_at(&right).await, None);

    store
        .delete_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: right_note.clone(),
                    disposition: DeleteDisposition::Restore,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(cover_at(&right).await.as_ref(), Some(&right_note));
    store
        .delete_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: right_note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(cover_at(&right).await, None);
    let updated = store
        .update_space_schema(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                UpdateSpaceSchema {
                    schema_note: left_note.clone(),
                    parent: Some(left.folder_id.clone()),
                    slug: "index".into(),
                    carrier: "# Schema cover\n".into(),
                    schema: BTreeMap::new(),
                    expected_schema_revision: Some(schema_revision.clone()),
                },
            ),
        )
        .await
        .unwrap();
    let note = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: left_note.clone(),
                revision: Some(updated.value.note_revision),
                causal: CausalBasis::Exact(Default::default()),
            },
        )
        .await
        .unwrap();
    assert!(note.provenance.unwrap().folder_page);
    assert_eq!(cover_at(&left).await.as_ref(), Some(&left_note));

    // Purging a note erases its old effects. Activity still includes the surviving
    // cover with its authorized metadata; delta consumers must reseed.
    let query = ChangeRead::Log {
        after: ChangeCursor {
            scope: scope.clone(),
            after: before_covers,
        },
        through: store.read_space(&scope.space_id).await.unwrap().last_seq,
        limit: PageLimit::new(200).unwrap(),
    };
    assert_validation_err(
        &store.read_changes(ctx.clone(), query.clone()).await,
        ValidationReason::PurgeResync,
    );
    let ChangeReadResult::Log(activity) = store.recent_activity(ctx.clone(), query).await.unwrap()
    else {
        panic!("expected activity log");
    };
    assert!(activity.changes.iter().any(|row| row.entity
        == notarium_core::ports::EntityId::Note(left_note.clone())
        && row.provenance.is_some()));
    assert!(activity.changes.iter().all(|row| row.entity
        != notarium_core::ports::EntityId::Note(right_note.clone())
        || row.provenance.is_none()));

    let _ = postgres;
    let index_dir = store
        .ensure_folder_path(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                EnsureFolderPath {
                    base: None,
                    path: "covers/PlainIndex".into(),
                },
            ),
        )
        .await
        .unwrap()
        .folder;
    let fresh_ordinary_index = store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    parent: Some(index_dir.folder_id.clone()),
                    note: sample_note_id(239),
                    slug: "index".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# New index\n".into(),
                },
            ),
        )
        .await;
    assert_validation_err(
        &fresh_ordinary_index,
        ValidationReason::InvalidPathComponent,
    );

    // Batch child-folder listing with 100 active children (including cover notes)
    // must return all 100 snapshots accurately inside the single read transaction.
    let batch_parent = store
        .ensure_folder_path(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                EnsureFolderPath {
                    base: None,
                    path: "covers/BatchChildren".into(),
                },
            ),
        )
        .await
        .unwrap()
        .folder;
    let active_epoch = store
        .read_space(&scope.space_id)
        .await
        .unwrap()
        .active_epoch;
    let mut covered_folders = BTreeMap::new();
    for idx in 0..100u16 {
        let mut raw = [0u8; 16];
        raw[0] = 0xB8;
        raw[14..16].copy_from_slice(&idx.to_be_bytes());
        let child_id = FolderId::from_bytes(raw);
        store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: scope.clone(),
                active_epoch,
                folder_id: child_id.clone(),
                parent: Some(batch_parent.folder_id.clone()),
                slug: format!("child-{idx:03}"),
                display_name: format!("Child {idx:03}"),
                is_project: false,
                project_slug: None,
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        if idx < 5 {
            let mut nraw = [0u8; 16];
            nraw[0] = 0xC8;
            nraw[14..16].copy_from_slice(&idx.to_be_bytes());
            let note_id = NoteId::from_bytes(nraw);
            store
                .create_note(
                    ctx.clone(),
                    next_mutation(
                        scope,
                        owner,
                        CreateNote {
                            parent: Some(child_id.clone()),
                            note: note_id.clone(),
                            slug: "index".into(),
                            folder_page: true,
                            class: DocClass::UserDoc,
                            carrier: format!("# Cover {idx}\n"),
                        },
                    ),
                )
                .await
                .unwrap();
            covered_folders.insert(child_id, note_id);
        }
    }
    let listed = store
        .list_child_folders(
            ctx.clone(),
            ChildFoldersRequest::Open {
                at_seq: None,
                folder: Some(batch_parent.folder_id.clone()),
                content: ChildFolderContent::All,
                limit: PageLimit::new(100).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(listed.items.len(), 100);
    assert!(listed.next.is_none());
    for item in &listed.items {
        assert!(item.path.starts_with("covers/BatchChildren/child-"));
        assert!(item.ancestor_folders.contains(&batch_parent.folder_id));
        assert_eq!(
            item.cover_note.as_ref(),
            covered_folders.get(&item.reference.folder_id)
        );
    }

    // A folder page must be a UserDoc. A Keeper cannot change a binding even
    // if the stored class of that page is inconsistent.
    let bad_cover_dir = FolderId::from_bytes([0xD1; 16]);
    let other_cover_dir = FolderId::from_bytes([0xD2; 16]);
    for (fid, slug) in [
        (&bad_cover_dir, "cover-auth-src"),
        (&other_cover_dir, "cover-auth-dst"),
    ] {
        store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: scope.clone(),
                active_epoch,
                folder_id: fid.clone(),
                parent: Some(batch_parent.folder_id.clone()),
                slug: slug.into(),
                display_name: slug.into(),
                is_project: false,
                project_slug: None,
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let owner_ctx_again = owner_ctx(scope, owner.clone(), true, true);
    let mem_cover_create = store
        .create_note(
            owner_ctx_again.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    parent: Some(bad_cover_dir.clone()),
                    note: sample_note_id(245),
                    slug: "index".into(),
                    folder_page: true,
                    class: DocClass::AgentMemory,
                    carrier: "---\nclass: agent-memory\ntitle: Memory Cover\n---\n# Bad\n".into(),
                },
            ),
        )
        .await;
    assert_validation_err(&mem_cover_create, ValidationReason::InvalidState);

    let inconsistent_cover = sample_note_id(246);
    store
        .create_note(
            owner_ctx_again.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    parent: Some(bad_cover_dir.clone()),
                    note: inconsistent_cover.clone(),
                    slug: "index".into(),
                    folder_page: true,
                    class: DocClass::UserDoc,
                    carrier: "# Cover Auth\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    // Corrupt the class without touching the parent folder or the revision.
    let updated = store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE note_heads SET doc_class='agent-memory' WHERE space_id='{}' AND note_id='{}'",
            scope.space_id.as_str(),
            inconsistent_cover.as_str()
        ))
        .await
        .unwrap();
    assert_eq!(updated, 1);
    let keeper_auth = owner_ctx_again
        .auth()
        .for_keeper(
            AgentRunId::from_bytes([0xD3; 16]),
            scope.space_id.clone(),
            None,
            std::collections::BTreeSet::new(),
        )
        .unwrap();
    let keeper_ctx = SpaceContext::new(keeper_auth, scope.clone(), make_budget()).unwrap();
    let keeper_move = store
        .move_note(
            keeper_ctx.clone(),
            next_mutation(
                scope,
                owner,
                MoveNote {
                    note: inconsistent_cover.clone(),
                    parent: Some(other_cover_dir),
                    slug: "index".into(),
                },
            ),
        )
        .await;
    assert!(
        matches!(
            keeper_move,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "memory-only Keeper must not move a folder cover note, got {keeper_move:?}"
    );
    let keeper_trash = store
        .delete_note(
            keeper_ctx.clone(),
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: inconsistent_cover.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            keeper_trash,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "memory-only Keeper must not trash a folder cover note, got {keeper_trash:?}"
    );
    let keeper_purge = store
        .delete_note(
            keeper_ctx,
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: inconsistent_cover.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            keeper_purge,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "memory-only Keeper must not purge a folder cover note, got {keeper_purge:?}"
    );
    let folder = FolderRef {
        space_id: scope.space_id.clone(),
        folder_id: bad_cover_dir,
    };
    assert_eq!(
        cover_at(&folder).await,
        None,
        "only UserDoc pages are visible"
    );
    // Restore only the class. The original binding must become readable again
    // without repairing the folder or re-creating its note.
    let restored = store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE note_heads SET doc_class='user-doc' WHERE space_id='{}' AND note_id='{}' AND doc_class='agent-memory'",
            scope.space_id.as_str(),
            inconsistent_cover.as_str()
        ))
        .await
        .unwrap();
    assert_eq!(restored, 1);
    assert_eq!(
        cover_at(&folder).await,
        Some(inconsistent_cover),
        "failed Keeper mutations must leave folder cover binding intact"
    );

    check_atomic_note_placement_and_folder_revisions(store, scope, owner).await;
}

async fn check_atomic_note_placement_and_folder_revisions(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
) {
    use notarium_core::ports::{
        CreateNoteAt, MoveFolder, MoveNoteTo, NoteDestination, RenameFolder, RenameProject,
    };

    let ctx = owner_ctx(scope, owner.clone(), true, true);
    let viewer_id = sample_principal_id(249);
    let viewer_ctx = make_human_ctx(
        scope,
        viewer_id.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: [DocClass::UserDoc].into_iter().collect(),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
        false,
        false,
    );

    // 1. Atomic create_note_at with EnsureSuffix + folder_page: true creates nested folders and
    //    assigns cover_note in a single CommandSeqRange, emitting AwaitProjection(Structural).
    let atomic_note = sample_note_id(250);
    let create_req = next_mutation(
        scope,
        owner,
        CreateNoteAt {
            note: atomic_note.clone(),
            destination: NoteDestination::EnsureSuffix {
                base: None,
                suffix: "atomic-placement/nested/leaf".into(),
            },
            slug: "index".into(),
            folder_page: true,
            class: DocClass::UserDoc,
            carrier: "# Atomic Cover\n\nBody\n".into(),
        },
    );
    let created = store
        .create_note_at(ctx.clone(), create_req.clone())
        .await
        .expect("atomic create_note_at");
    assert_eq!(created.value.note, atomic_note);
    let leaf_snap = store
        .resolve_folder_path(ctx.clone(), None, "atomic-placement/nested/leaf".into())
        .await
        .unwrap()
        .expect("nested leaf folder must exist");
    assert_eq!(created.value.parent, leaf_snap.reference.folder_id);
    assert_eq!(leaf_snap.cover_note.as_ref(), Some(&atomic_note));

    let created_eff = store
        .resolve_receipt_effects(scope, &ReceiptSet::new([created.receipt.clone()]).unwrap())
        .await
        .unwrap();
    assert_eq!(created_eff.len(), 1);
    assert!(matches!(
        created_eff[0].effect,
        MutationEffect::AwaitProjection {
            reason: AwaitReason::Structural
        }
    ));

    // When 0 folders are created, create_note_at emits direct Notes effect.
    let existing_note = sample_note_id(251);
    let created_existing = store
        .create_note_at(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNoteAt {
                    note: existing_note.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: "atomic-placement/nested/leaf".into(),
                    },
                    slug: "sibling".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# Sibling\n\nBody\n".into(),
                },
            ),
        )
        .await
        .expect("create_note_at into already-existing suffix");
    assert_eq!(created_existing.value.parent, leaf_snap.reference.folder_id);
    let existing_eff = store
        .resolve_receipt_effects(
            scope,
            &ReceiptSet::new([created_existing.receipt.clone()]).unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        existing_eff[0].effect,
        MutationEffect::Notes { .. }
    ));

    // Failed create_note_at (colliding note_id or viewer SpaceReadOnly) leaves zero orphan folders.
    let collision = store
        .create_note_at(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNoteAt {
                    note: atomic_note.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: "atomic-placement/never-created-collision".into(),
                    },
                    slug: "orphan".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# Orphan\n".into(),
                },
            ),
        )
        .await;
    assert!(matches!(
        collision,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));
    assert!(
        store
            .resolve_folder_path(
                ctx.clone(),
                None,
                "atomic-placement/never-created-collision".into(),
            )
            .await
            .unwrap()
            .is_none(),
        "colliding create_note_at must not leave orphan folders"
    );

    let ro_err = store
        .create_note_at(
            viewer_ctx,
            next_mutation(
                scope,
                &viewer_id,
                CreateNoteAt {
                    note: sample_note_id(252),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: "atomic-placement/never-created-ro".into(),
                    },
                    slug: "orphan".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# Orphan\n".into(),
                },
            ),
        )
        .await;
    assert!(
        matches!(ro_err, Err(PortError::Domain(DomainError::SpaceReadOnly))),
        "expected SpaceReadOnly, got {ro_err:?}"
    );
    assert!(
        store
            .resolve_folder_path(
                ctx.clone(),
                None,
                "atomic-placement/never-created-ro".into()
            )
            .await
            .unwrap()
            .is_none(),
        "unauthorized create_note_at must not leave orphan folders"
    );

    // 2. Atomic move_note_to with EnsureSuffix: stale revision leaves zero orphan folders; valid
    //    revision creates suffix + moves note in one transaction and replays after rename.
    let mut stale_move = next_mutation(
        scope,
        owner,
        MoveNoteTo {
            note: existing_note.clone(),
            destination: NoteDestination::EnsureSuffix {
                base: None,
                suffix: "atomic-placement/never-moved-stale".into(),
            },
            slug: "moved".into(),
        },
    );
    stale_move.preconditions.revision = Some(created.value.revision.clone());
    let stale_err = store.move_note_to(ctx.clone(), stale_move).await;
    assert!(matches!(
        stale_err,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));
    assert!(
        store
            .resolve_folder_path(
                ctx.clone(),
                None,
                "atomic-placement/never-moved-stale".into(),
            )
            .await
            .unwrap()
            .is_none(),
        "stale move_note_to must not leave orphan folders"
    );

    let mut valid_move = next_mutation(
        scope,
        owner,
        MoveNoteTo {
            note: existing_note.clone(),
            destination: NoteDestination::EnsureSuffix {
                base: None,
                suffix: "atomic-placement/moved/deep".into(),
            },
            slug: "moved".into(),
        },
    );
    valid_move.preconditions.revision = Some(created_existing.value.revision.clone());
    let moved = store
        .move_note_to(ctx.clone(), valid_move.clone())
        .await
        .expect("atomic move_note_to");
    let moved_dir = store
        .resolve_folder_path(ctx.clone(), None, "atomic-placement/moved/deep".into())
        .await
        .unwrap()
        .expect("move destination folder must exist");
    assert_eq!(moved.value.parent, moved_dir.reference.folder_id);
    let moved_eff = store
        .resolve_receipt_effects(scope, &ReceiptSet::new([moved.receipt.clone()]).unwrap())
        .await
        .unwrap();
    assert!(matches!(
        moved_eff[0].effect,
        MutationEffect::AwaitProjection {
            reason: AwaitReason::Structural
        }
    ));

    // 3. rename_folder / move_folder / rename_project return exact Committed<FolderRevision>
    //    and preserve it on replay even after subsequent renames.
    let rename_req = next_mutation(
        scope,
        owner,
        RenameFolder {
            folder: leaf_snap.reference.folder_id.clone(),
            name: "leaf-renamed".into(),
        },
    );
    let renamed = store
        .rename_folder(ctx.clone(), rename_req.clone())
        .await
        .expect("rename_folder");
    let renamed_snap = store
        .resolve_folder_path(
            ctx.clone(),
            Some(leaf_snap.reference.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renamed.value().folder, leaf_snap.reference);
    assert_eq!(renamed.value().revision, renamed_snap.revision);

    // Replay create_note_at after its created folder was renamed still returns the original placement.
    let replayed_create = store
        .create_note_at(ctx.clone(), create_req)
        .await
        .expect("idempotent replay of create_note_at");
    assert_eq!(replayed_create.value, created.value);
    assert!(!created.replayed);
    assert!(replayed_create.replayed);
    assert_eq!(replayed_create.receipt, created.receipt);

    // Move renamed leaf folder under moved/deep and verify exact returned revision.
    let move_folder_req = next_mutation(
        scope,
        owner,
        MoveFolder {
            folder: leaf_snap.reference.folder_id.clone(),
            new_parent: Some(moved_dir.reference.folder_id.clone()),
        },
    );
    let moved_folder = store
        .move_folder(ctx.clone(), move_folder_req)
        .await
        .expect("move_folder");
    let moved_folder_snap = store
        .resolve_folder_path(
            ctx.clone(),
            Some(leaf_snap.reference.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved_folder.value().revision, moved_folder_snap.revision);
    assert_ne!(moved_folder.value().revision, renamed.value().revision);

    // Replay earlier rename_folder after subsequent move_folder still returns original revision!
    let replayed_rename = store
        .rename_folder(ctx.clone(), rename_req)
        .await
        .expect("replay rename_folder");
    assert!(!renamed.replayed());
    assert!(replayed_rename.replayed());
    assert_eq!(replayed_rename.value(), renamed.value());

    // Replay move_note_to after renaming its target folder still returns original placement.
    let rename_moved_dir = store
        .rename_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameFolder {
                    folder: moved_dir.reference.folder_id.clone(),
                    name: "deep-renamed".into(),
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(rename_moved_dir.value().folder, moved_dir.reference);
    let replayed_move = store
        .move_note_to(ctx.clone(), valid_move)
        .await
        .expect("replay move_note_to");
    assert!(!moved.replayed);
    assert!(replayed_move.replayed);
    assert_eq!(replayed_move.value, moved.value);

    // Project folder rename_project returns exact Committed<FolderRevision>.
    let active_epoch = store
        .read_space(&scope.space_id)
        .await
        .unwrap()
        .active_epoch;
    let proj_id = sample_folder_id(254);
    let (proj_ref, _, _) = store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: scope.clone(),
            active_epoch,
            folder_id: proj_id.clone(),
            parent: None,
            slug: "atomic-proj".into(),
            display_name: "Atomic Proj".into(),
            is_project: true,
            project_slug: Some("atomic-proj".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let renamed_proj = store
        .rename_project(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameProject {
                    folder: proj_id.clone(),
                    project_slug: Some("atomic-proj-v2".into()),
                    display_name: Some("Atomic Proj V2".into()),
                },
            ),
        )
        .await
        .expect("rename_project");
    let proj_snap = store
        .resolve_folder_path(ctx.clone(), Some(proj_id), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renamed_proj.value().folder, proj_ref);
    assert_eq!(renamed_proj.value().revision, proj_snap.revision);

    // 4. Cover-only mutations without folder creation (`create_note`, `delete_note(Trash)`,
    //    `restore_note`, `move_note`, and `mint_and_purge`) must all emit
    //    `MutationEffect::AwaitProjection { reason: AwaitReason::Structural }`.
    let cover_dir_a = FolderId::from_bytes([0xce; 16]);
    let cover_dir_b = FolderId::from_bytes([0xcf; 16]);
    for (fid, slug) in [(&cover_dir_a, "cover-eff-a"), (&cover_dir_b, "cover-eff-b")] {
        store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: scope.clone(),
                active_epoch,
                folder_id: fid.clone(),
                parent: None,
                slug: slug.into(),
                display_name: slug.into(),
                is_project: false,
                project_slug: None,
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let cover_note_id = NoteId::from_bytes([0xce; 16]);
    let assert_structural_effect = |label: &str, effect: &MutationEffect| {
        assert!(
            matches!(
                effect,
                MutationEffect::AwaitProjection {
                    reason: AwaitReason::Structural
                }
            ),
            "{label} must emit AwaitProjection(Structural), got {effect:?}"
        );
    };
    let created_cover = store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: true,
                    note: cover_note_id.clone(),
                    parent: Some(cover_dir_a.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Cover A\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let eff = store
        .resolve_receipt_effects(scope, &ReceiptSet::new([created_cover.receipt]).unwrap())
        .await
        .unwrap();
    assert_structural_effect("create_note cover", &eff[0].effect);

    let trashed_cover = store
        .delete_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: cover_note_id.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    let eff = store
        .resolve_receipt_effects(scope, &ReceiptSet::new([trashed_cover.receipt]).unwrap())
        .await
        .unwrap();
    assert_structural_effect("trash cover", &eff[0].effect);

    let restored_cover = store
        .delete_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: cover_note_id.clone(),
                    disposition: DeleteDisposition::Restore,
                },
            ),
        )
        .await
        .unwrap();
    let eff = store
        .resolve_receipt_effects(scope, &ReceiptSet::new([restored_cover.receipt]).unwrap())
        .await
        .unwrap();
    assert_structural_effect("restore cover", &eff[0].effect);

    let moved_cover = store
        .move_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                MoveNote {
                    note: cover_note_id.clone(),
                    parent: Some(cover_dir_b.clone()),
                    slug: "index".into(),
                },
            ),
        )
        .await
        .unwrap();
    let eff = store
        .resolve_receipt_effects(scope, &ReceiptSet::new([moved_cover.receipt]).unwrap())
        .await
        .unwrap();
    assert_structural_effect("move_note cover", &eff[0].effect);

    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    let minted_cover = store
        .mint_and_purge(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                MintAndPurge {
                    old_note: cover_note_id,
                    expected_revision: moved_cover.value.revision.clone(),
                    new_note: NoteId::from_bytes([0xcf; 16]),
                    new_slug: Some("encrypted-cover".into()),
                    encrypted_carrier: format!(
                        "---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n"
                    ),
                },
            ),
        )
        .await
        .unwrap();
    let eff = store
        .resolve_receipt_effects(scope, &ReceiptSet::new([minted_cover.receipt]).unwrap())
        .await
        .unwrap();
    assert_structural_effect("mint_and_purge cover", &eff[0].effect);
}
