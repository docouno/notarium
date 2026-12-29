use super::*;
use notarium_canonical::codec::RevisionMetadataPayload;
use notarium_core::{
    model::Lifecycle,
    ports::{FolderSnapshot, FolderWriteCheck, MarkProject, SetProjectArchived},
};

#[tokio::test]
async fn project_mutations_on_both_drivers() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    for postgres in [false, true] {
        let temp = TempDataRoot::new("projects");
        let installation = sample_installation_id(93);
        let cfg = if postgres {
            fixtures.open_pg_s3_config(installation, &schema).await
        } else {
            CanonicalConfig::local_default(installation, temp.data_root())
        };
        let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
        let owner = sample_principal_id(93);
        let (scope, root) = seed_default_space(
            &store,
            sample_space_id(93),
            sample_incarnation(93),
            owner.clone(),
        )
        .await;
        let ctx = owner_ctx(&scope, owner.clone(), true, true);
        root_commands(&store, &ctx, &root).await;
        nested_commands(&store, &ctx, &root).await;
        reserved_directories(&store, &ctx).await;
        hidden_profile(&store, &ctx, &root).await;
        mixed_classes(&store, &ctx).await;
        hidden_sibling_collisions(&store, &ctx).await;
        portable_physical_namespace(&store, &ctx).await;

        let shared = store
            .create_space(CreateSpaceSpec {
                space_id: sample_space_id(94),
                incarnation: sample_incarnation(94),
                root_folder_id: sample_folder_id(94),
                slug: "shared".into(),
                kind: SpaceKind::Shared,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let ctx = owner_ctx(&shared.scope, owner, true, true);
        races(&store, &ctx).await;
        let root = shared.root_folder_id;
        let current = get(&store, &ctx, &root).await;
        let mut explicit = mark(&ctx, &root, current.revision, "shared-home");
        explicit.input.display_name = Some("Team home".into());
        store.mark_project(ctx.clone(), explicit).await.unwrap();
        assert_eq!(
            store.root_project(ctx.clone()).await.unwrap().name,
            "Team home"
        );

        // Two-Phase Space Boundary Gate: static Space/project argument mismatches in
        // `list_child_folders(Continue)` and `project_bootstrap_snapshot` must reject
        // BEFORE staging `check_space_boundary` so cross-Space taint is never committed.
        let mut dual_grants = ctx.auth().spaces().clone();
        dual_grants.insert(
            scope.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        );
        let dual_human = EngineAuthContext::for_human(VerifiedHuman::attest(
            ctx.auth().principal().clone(),
            GrantId::from_bytes([195; 16]),
            dual_grants.clone(),
            false,
        ));
        let agent_auth = dual_human
            .for_agent_run(
                AgentRunId::from_bytes([195; 16]),
                scope.space_id.clone(),
                ChatAudience::Personal,
                dual_grants,
            )
            .unwrap();
        let agent_shared =
            SpaceContext::new(agent_auth.clone(), shared.scope.clone(), ctx.budget.clone())
                .unwrap();
        let foreign_cursor = notarium_core::ports::ChildFoldersCursor {
            scope: scope.clone(),
            folder: root.clone(),
            after: FolderId::from_bytes([1; 16]),
            cut_seq: SpaceSeq::ZERO,
            content: notarium_core::ports::ChildFolderContent::All,
        };
        assert_eq!(
            store
                .list_child_folders(
                    agent_shared.clone(),
                    notarium_core::ports::ChildFoldersRequest::Continue {
                        cursor: foreign_cursor,
                        limit: notarium_core::ports::PageLimit::new(10).unwrap(),
                    },
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound)
        );
        assert!(
            !agent_auth.taint().is_tainted(),
            "foreign cursor mismatch in list_child_folders must not commit cross-Space taint"
        );
        assert_eq!(
            store
                .project_bootstrap_snapshot(
                    agent_shared,
                    FolderRef {
                        space_id: scope.space_id.clone(),
                        folder_id: root.clone(),
                    },
                    notarium_core::ports::PageLimit::new(10).unwrap(),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound)
        );
        assert!(
            !agent_auth.taint().is_tainted(),
            "foreign project ref in project_bootstrap_snapshot must not commit cross-Space taint"
        );

        // `mark_project` / `set_project_archived` error precedence (`authorize_space_owner`):
        // Viewer on active Space -> AccessDenied; project-pinned Viewer -> ResourceNotFound;
        // Editor on Archived Space -> AccessDenied; project-pinned Owner on Archived Space -> ResourceNotFound.
        let root_rev_shared = get(&store, &ctx, &root).await.revision;
        let make_role_ctx = |role: SpaceRole, pin: Option<FolderId>, tag: u8| {
            let mut grants = ctx.auth().spaces().clone();
            let g = grants.get_mut(&shared.scope.space_id).unwrap();
            g.role = role;
            g.project_root = pin;
            let auth = EngineAuthContext::for_human(
                VerifiedHuman::attest(
                    ctx.auth().principal().clone(),
                    GrantId::from_bytes([tag; 16]),
                    grants,
                    false,
                )
                .with_human_management(true),
            );
            SpaceContext::new(auth, shared.scope.clone(), ctx.budget.clone()).unwrap()
        };
        let viewer_active = make_role_ctx(SpaceRole::Viewer, None, 196);
        let pinned_viewer_active = make_role_ctx(SpaceRole::Viewer, Some(root.clone()), 197);
        assert_eq!(
            store
                .set_project_archived(
                    viewer_active,
                    next_mutation_rev(
                        &shared.scope,
                        ctx.auth().principal(),
                        root_rev_shared.clone(),
                        SetProjectArchived {
                            folder: root.clone(),
                            archived: true,
                        },
                    ),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::AccessDenied),
            "Viewer calling set_project_archived on active Space must get AccessDenied, not SpaceReadOnly"
        );
        assert_eq!(
            store
                .set_project_archived(
                    pinned_viewer_active,
                    next_mutation_rev(
                        &shared.scope,
                        ctx.auth().principal(),
                        root_rev_shared.clone(),
                        SetProjectArchived {
                            folder: root.clone(),
                            archived: true,
                        },
                    ),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound),
            "project-pinned Viewer calling set_project_archived must get ResourceNotFound, not SpaceReadOnly"
        );
        let archived_space = store
            .create_space(CreateSpaceSpec {
                space_id: sample_space_id(95),
                incarnation: sample_incarnation(95),
                root_folder_id: sample_folder_id(95),
                slug: "shared-archived".into(),
                kind: SpaceKind::Shared,
                owner: ctx.auth().principal().clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let archived_owner = owner_ctx(
            &archived_space.scope,
            ctx.auth().principal().clone(),
            true,
            true,
        );
        let archived_root_rev = get(&store, &archived_owner, &archived_space.root_folder_id)
            .await
            .revision;
        store
            .change_lifecycle(
                ctx.budget.clone(),
                notarium_core::receipt::AccountCommandIdentity {
                    owner: ctx.auth().principal().clone(),
                    actor: ctx.auth().principal().clone(),
                    key: CommandKey::from_bytes([197; 16]),
                    hash: ContentDigest::from_bytes([197; 32]),
                    expected: notarium_core::ids::ControlRevision::ZERO,
                },
                archived_space.scope.clone(),
                notarium_core::auth::SpaceLifecycle::Archived,
            )
            .await
            .unwrap();
        let archived_editor = {
            let mut grants = archived_owner.auth().spaces().clone();
            grants.get_mut(&archived_space.scope.space_id).unwrap().role = SpaceRole::Editor;
            let auth = EngineAuthContext::for_human(
                VerifiedHuman::attest(
                    ctx.auth().principal().clone(),
                    GrantId::from_bytes([198; 16]),
                    grants,
                    false,
                )
                .with_human_management(true),
            );
            SpaceContext::new(auth, archived_space.scope.clone(), ctx.budget.clone()).unwrap()
        };
        let archived_pinned_owner = {
            let mut grants = archived_owner.auth().spaces().clone();
            grants
                .get_mut(&archived_space.scope.space_id)
                .unwrap()
                .project_root = Some(archived_space.root_folder_id.clone());
            let auth = EngineAuthContext::for_human(
                VerifiedHuman::attest(
                    ctx.auth().principal().clone(),
                    GrantId::from_bytes([199; 16]),
                    grants,
                    false,
                )
                .with_human_management(true),
            );
            SpaceContext::new(auth, archived_space.scope.clone(), ctx.budget.clone()).unwrap()
        };
        assert_eq!(
            store
                .mark_project(
                    archived_editor,
                    mark(
                        &archived_owner,
                        &archived_space.root_folder_id,
                        archived_root_rev.clone(),
                        "archived-edit",
                    ),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::AccessDenied),
            "Editor calling mark_project on Archived Space must get AccessDenied, not SpaceReadOnly"
        );
        assert_eq!(
            store
                .mark_project(
                    archived_pinned_owner,
                    mark(
                        &archived_owner,
                        &archived_space.root_folder_id,
                        archived_root_rev,
                        "archived-pin",
                    ),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound),
            "project-pinned Owner calling mark_project on Archived Space must get ResourceNotFound, not SpaceReadOnly"
        );
        cut_and_fingerprint_regressions(&store, &ctx, &root).await;
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

async fn get(store: &CanonicalStore, ctx: &SpaceContext, id: &FolderId) -> FolderSnapshot {
    store
        .resolve_folder_path(ctx.clone(), Some(id.clone()), String::new())
        .await
        .unwrap()
        .unwrap()
}

fn folder(ctx: &SpaceContext, id: u8, parent: Option<&FolderId>, slug: &str) -> CreateFolderSpec {
    CreateFolderSpec {
        scope: ctx.scope().clone(),
        active_epoch: LeaseEpoch::new(1).unwrap(),
        folder_id: sample_folder_id(id),
        parent: parent.cloned(),
        slug: slug.into(),
        display_name: slug.into(),
        is_project: false,
        project_slug: None,
        actor: ctx.auth().principal().clone(),
        timestamp: None,
    }
}

fn pinned(ctx: &SpaceContext, project: &FolderId) -> SpaceContext {
    make_human_ctx(
        ctx.scope(),
        ctx.auth().principal().clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: Some(project.clone()),
        },
        true,
        true,
    )
}

fn mark(
    ctx: &SpaceContext,
    id: &FolderId,
    revision: RevisionId,
    slug: &str,
) -> Mutation<MarkProject> {
    next_mutation_rev(
        ctx.scope(),
        ctx.auth().principal(),
        revision,
        MarkProject {
            folder: id.clone(),
            project_slug: slug.into(),
            display_name: None,
        },
    )
}

pub(super) async fn mark_at_depth_limit(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    tip: &FolderId,
) {
    let last = get(store, ctx, tip).await;
    assert_eq!(last.depth, 256);
    store
        .mark_project(ctx.clone(), mark(ctx, tip, last.revision, "deep"))
        .await
        .unwrap();
    let result = store
        .create_folder(folder(ctx, 245, Some(tip), ".abilities"))
        .await;
    assert_validation_err(&result, ValidationReason::InvalidState);
}

pub(super) async fn reject_instance(store: &CanonicalStore, ctx: &SpaceContext, root: &FolderId) {
    let initial = get(store, ctx, root).await;
    let result = store
        .mark_project(ctx.clone(), mark(ctx, root, initial.revision, "instance"))
        .await;
    assert!(
        matches!(result, Err(PortError::Domain(DomainError::AccessDenied))),
        "mark_project in Instance Space must fail AccessDenied per authorize_space_owner: {result:?}"
    );
    let result = store
        .create_folder(CreateFolderSpec {
            is_project: true,
            project_slug: Some("instance".into()),
            ..folder(ctx, 245, None, "docs")
        })
        .await;
    assert_validation_err(&result, ValidationReason::InvalidState);
}

async fn root_commands(store: &CanonicalStore, ctx: &SpaceContext, root: &FolderId) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let cover = sample_note_id(5);
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: true,
                    note: cover.clone(),
                    parent: None,
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Cover\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let pending = mark(ctx, root, get(store, ctx, root).await.revision, "home");
    let missing = next_mutation(scope, owner, pending.input.clone());
    assert_validation_err(
        &store.mark_project(ctx.clone(), missing).await,
        ValidationReason::InvalidState,
    );
    for (name, reason) in [
        ("  ".into(), ValidationReason::InvalidPathComponent),
        ("x".repeat(257), ValidationReason::InvalidRange),
        ("line\nbreak".into(), ValidationReason::InvalidPathComponent),
    ] {
        let mut bad = pending.clone();
        bad.input.display_name = Some(name);
        assert_validation_err(&store.mark_project(ctx.clone(), bad).await, reason);
    }
    let auth = ctx.auth();
    let scoped = |auth| SpaceContext::new(auth, scope.clone(), make_budget()).unwrap();
    let unprivileged = [
        owner_ctx(scope, owner.clone(), true, false),
        scoped(auth.for_pat(auth.spaces().clone()).unwrap()),
        scoped(
            auth.for_oauth(GrantId::from_bytes([93; 16]), auth.spaces().clone())
                .unwrap(),
        ),
    ];
    for caller in &unprivileged {
        assert_eq!(
            store
                .mark_project(caller.clone(), pending.clone())
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::AccessDenied)
        );
    }
    let editor = make_human_ctx(
        scope,
        owner.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
        true,
        true,
    );
    assert_eq!(
        store
            .mark_project(editor.clone(), pending.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::AccessDenied)
    );
    let restricted = make_human_ctx(
        scope,
        owner.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: BTreeSet::from([DocClass::Profile]),
            project_root: None,
        },
        true,
        true,
    );
    assert_eq!(
        store
            .mark_project(restricted, pending.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::SpaceReadOnly)
    );
    let committed = store
        .mark_project(ctx.clone(), pending.clone())
        .await
        .unwrap();
    let repeated = store
        .mark_project(ctx.clone(), pending.clone())
        .await
        .unwrap();
    assert!(repeated.replayed);
    assert_eq!(repeated.receipt, committed.receipt);
    assert_eq!(repeated.value, committed.value);
    for caller in unprivileged {
        assert_eq!(
            store
                .mark_project(caller, pending.clone())
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::AccessDenied)
        );
    }
    let root_only = pinned(ctx, root);
    assert_eq!(
        store
            .mark_project(root_only.clone(), pending.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    let mut altered = pending;
    altered.input.display_name = Some("Different display".into());
    assert_eq!(
        store.mark_project(ctx.clone(), altered).await.unwrap_err(),
        PortError::Domain(DomainError::IdempotencyKeyReused)
    );

    let info = store.root_project(ctx.clone()).await.unwrap();
    assert!(info.is_root && !info.archived && info.path.is_empty());
    assert_eq!(info.name, "main-space");
    assert_eq!(info.revision, committed.value.revision);
    // A grant on the root project can read the project itself. It cannot
    // authorize a write to the whole Space tree, even without child projects.
    assert_eq!(
        store.root_project(root_only.clone()).await.unwrap().folder,
        info.folder
    );
    for check in [
        FolderWriteCheck::Live(info.revision.clone()),
        FolderWriteCheck::Replay,
    ] {
        assert_eq!(
            store
                .authorize_folder_subtree_write(root_only.clone(), root.clone(), check.clone())
                .await,
            Err(DomainError::ResourceNotFound.into())
        );
        assert!(
            store
                .authorize_folder_subtree_write(ctx.clone(), root.clone(), check)
                .await
                .unwrap(),
            "root project subtree must report contains_project == true"
        );
    }
    assert_eq!(
        store
            .set_folder_write_lock(root_only.clone(), root.clone(), true)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    let already = mark(ctx, root, info.revision.clone(), "other");
    assert_validation_err(
        &store.mark_project(ctx.clone(), already).await,
        ValidationReason::InvalidState,
    );
    let rename = next_mutation_rev(
        scope,
        owner,
        info.revision.clone(),
        RenameProject {
            folder: root.clone(),
            project_slug: Some("con".into()),
            display_name: Some("Home project".into()),
        },
    );
    assert_eq!(
        store
            .rename_project(root_only.clone(), rename.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    let renamed = store
        .rename_project(ctx.clone(), rename.clone())
        .await
        .unwrap();
    assert_eq!(
        store
            .rename_project(root_only.clone(), rename)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    let now = store
        .project_by_slug(ctx.clone(), "HOME".into())
        .await
        .unwrap();
    assert_eq!(now.folder, info.folder);
    assert_eq!(now.name, "Home project");
    assert_eq!(now.project_slug, "con");
    assert_eq!(now.handle("main-space"), "main-space");
    let archive = |revision, archived| {
        next_mutation_rev(
            scope,
            owner,
            revision,
            SetProjectArchived {
                folder: root.clone(),
                archived,
            },
        )
    };
    assert!(matches!(
        store
            .set_project_archived(ctx.clone(), archive(info.revision, true))
            .await,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));
    let request = archive(renamed.value().revision.clone(), true);
    let archived = store
        .set_project_archived(ctx.clone(), request.clone())
        .await
        .unwrap();
    assert!(
        store
            .set_project_archived(ctx.clone(), request.clone())
            .await
            .unwrap()
            .replayed
    );
    assert_eq!(
        store
            .set_project_archived(root_only, request)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert_validation_err(
        &store
            .set_project_archived(ctx.clone(), archive(archived.value.revision.clone(), true))
            .await,
        ValidationReason::InvalidState,
    );
    let physical = get(store, ctx, root).await;
    assert!(
        physical.is_root
            && physical
                .project_meta
                .as_ref()
                .is_some_and(|meta| meta.archived)
    );
    assert_eq!(physical.cover_note, Some(cover));
    assert_eq!(physical.name, "/");
    assert_eq!(physical.parent, None);

    let effects = store
        .resolve_receipt_effects(
            scope,
            &ReceiptSet::new([
                committed.receipt,
                renamed.receipt().unwrap().clone(),
                archived.receipt.clone(),
            ])
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(effects.len(), 3);
    assert!(effects.iter().all(|effect| matches!(
        effect.effect,
        MutationEffect::AwaitProjection {
            reason: AwaitReason::Structural
        }
    )));

    for (cut, is_project) in [(SpaceSeq::ZERO, false), (archived.receipt.seq(), true)] {
        let record = store
            .read_entity_revision_at_cutoff(scope, "folder", root.as_str(), Some(cut))
            .await
            .unwrap()
            .unwrap();
        let RevisionMetadataPayload::Folder(row) = record.metadata.payload else {
            panic!("expected folder revision")
        };
        assert_eq!(row.is_project, is_project);
        assert_eq!(row.project_archived, is_project);
        assert!(row.is_root && row.parent_folder_id.is_none());
        assert_eq!(row.slug, "root");
        assert_eq!(row.display_name, "/");
        assert_eq!(
            row.root_project_display_name.as_deref(),
            is_project.then_some("Home project")
        );
    }
    let rename = next_mutation(
        scope,
        owner,
        RenameFolder {
            folder: root.clone(),
            name: "replacement".into(),
        },
    );
    let moving = next_mutation(
        scope,
        owner,
        MoveFolder {
            folder: root.clone(),
            new_parent: None,
        },
    );
    assert_validation_err(
        &store.rename_folder(ctx.clone(), rename).await,
        ValidationReason::InvalidState,
    );
    assert_validation_err(
        &store.move_folder(ctx.clone(), moving).await,
        ValidationReason::InvalidState,
    );
}

async fn hidden_sibling_collisions(store: &CanonicalStore, ctx: &SpaceContext) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let create = async |id, parent: Option<&FolderId>, name: &str, project: bool| {
        let mut spec = folder(ctx, id, parent, name);
        spec.is_project = project;
        spec.project_slug = project.then(|| format!("collision-{id}"));
        store.create_folder(spec).await.unwrap().0.folder_id
    };
    let project = create(100, None, "collision-tests", true).await;
    let pin = pinned(ctx, &project);
    let destination = create(101, Some(&project), "destination", false).await;
    let origin = create(102, Some(&project), "origin", false).await;
    let free = create(103, Some(&project), "free", false).await;

    for (id, blocker) in [
        (110, Some(DomainError::SpaceReadOnly)),
        (120, Some(DomainError::ResourceNotFound)),
        (130, None),
    ] {
        let taken = format!("occupied-{id}");
        create(id, Some(&destination), &taken, true).await;
        for moving in [false, true] {
            let source = if moving {
                create(id + 1, Some(&origin), &taken, false).await
            } else {
                create(id + 2, Some(&destination), &format!("source-{id}"), false).await
            };
            if let Some(reason) = &blocker {
                let locked = *reason == DomainError::SpaceReadOnly;
                let child =
                    create(id + 3 + u8::from(moving), Some(&source), "child", !locked).await;
                if locked {
                    store
                        .set_folder_write_lock(ctx.clone(), child, true)
                        .await
                        .unwrap();
                }
            }
            let revision = get(store, ctx, &source).await.revision;
            let seq = store.read_space(&scope.space_id).await.unwrap().last_seq;
            // A visible collision wins even over a locked descendant. A
            // hidden collision must preserve the same failure as a free path.
            for (caller, occupied) in [(ctx, true), (&pin, true), (&pin, false)] {
                let parent = if occupied { &destination } else { &free };
                let name = if occupied {
                    taken.clone()
                } else {
                    format!("free-{id}")
                };
                let result = if moving {
                    store
                        .move_folder(
                            caller.clone(),
                            next_mutation_rev(
                                scope,
                                owner,
                                revision.clone(),
                                MoveFolder {
                                    folder: source.clone(),
                                    new_parent: Some(parent.clone()),
                                },
                            ),
                        )
                        .await
                } else {
                    store
                        .rename_folder(
                            caller.clone(),
                            next_mutation_rev(
                                scope,
                                owner,
                                revision.clone(),
                                RenameFolder {
                                    folder: source.clone(),
                                    name,
                                },
                            ),
                        )
                        .await
                };
                if !occupied && blocker.is_none() {
                    let committed = result.unwrap();
                    assert!(!committed.is_unchanged(), "distinct move/rename must apply");
                    assert!(
                        !committed.value().contains_project,
                        "committed plain subtree must report contains_project == false"
                    );
                    continue;
                }
                let err = result.unwrap_err();
                if caller.auth().can_access_space_wide(&scope.space_id) {
                    assert!(matches!(
                        err,
                        PortError::Domain(DomainError::PathConflict { .. })
                    ));
                } else {
                    assert_eq!(
                        err,
                        PortError::Domain(blocker.clone().unwrap_or(DomainError::ResourceNotFound))
                    );
                }
                assert_eq!(
                    store.read_space(&scope.space_id).await.unwrap().last_seq,
                    seq
                );
            }
        }
    }

    // Hidden Space-only note portable collision (`<slug>` vs `<slug>.md`):
    // a project-pinned caller with UserDoc access must not observe
    // `PathConflict` from a Space-only Profile note, and an inadmissible source
    // (locked descendant) must fail identically whether or not the hidden note exists.
    for (id, locked) in [(211u8, true), (216u8, false)] {
        let profile_note_slug = format!("private-profile-{id}");
        let profile_folder_name = format!("{profile_note_slug}.md");
        store
            .create_note(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNote {
                        folder_page: false,
                        note: sample_note_id(id),
                        parent: Some(destination.clone()),
                        slug: profile_note_slug,
                        class: DocClass::Profile,
                        carrier: "# Private Profile\n".into(),
                    },
                ),
            )
            .await
            .unwrap();
        for moving in [false, true] {
            let source = if moving {
                create(id + 1, Some(&origin), &profile_folder_name, false).await
            } else {
                create(
                    id + 2,
                    Some(&destination),
                    &format!("profile-src-{id}"),
                    false,
                )
                .await
            };
            if locked {
                let child = create(
                    id + 3 + u8::from(moving),
                    Some(&source),
                    "locked-child",
                    false,
                )
                .await;
                store
                    .set_folder_write_lock(ctx.clone(), child, true)
                    .await
                    .unwrap();
            }
            let revision = get(store, ctx, &source).await.revision;
            let seq = store.read_space(&scope.space_id).await.unwrap().last_seq;
            for (caller, occupied) in [(ctx, true), (&pin, true), (&pin, false)] {
                let target_parent = if occupied { &destination } else { &free };
                let target_name = if occupied {
                    profile_folder_name.clone()
                } else {
                    format!("free-profile-{id}.md")
                };
                let result = if moving {
                    store
                        .move_folder(
                            caller.clone(),
                            next_mutation_rev(
                                scope,
                                owner,
                                revision.clone(),
                                MoveFolder {
                                    folder: source.clone(),
                                    new_parent: Some(target_parent.clone()),
                                },
                            ),
                        )
                        .await
                } else {
                    store
                        .rename_folder(
                            caller.clone(),
                            next_mutation_rev(
                                scope,
                                owner,
                                revision.clone(),
                                RenameFolder {
                                    folder: source.clone(),
                                    name: target_name,
                                },
                            ),
                        )
                        .await
                };
                if !occupied && !locked {
                    let committed = result.unwrap();
                    assert!(!committed.is_unchanged());
                    continue;
                }
                let err = result.unwrap_err();
                if caller.auth().can_access_space_wide(&scope.space_id) {
                    assert!(
                        matches!(err, PortError::Domain(DomainError::PathConflict { .. })),
                        "space-wide caller must observe PathConflict on visible Profile note: {err:?}"
                    );
                } else if locked {
                    assert_eq!(
                        err,
                        PortError::Domain(DomainError::SpaceReadOnly),
                        "project-pinned caller with locked source must get identical SpaceReadOnly (occupied={occupied}, moving={moving})"
                    );
                } else {
                    assert_eq!(
                        err,
                        PortError::Domain(DomainError::ResourceNotFound),
                        "project-pinned caller colliding with hidden Profile note must get ResourceNotFound, not PathConflict"
                    );
                }
                assert_eq!(
                    store.read_space(&scope.space_id).await.unwrap().last_seq,
                    seq
                );
            }
        }
    }

    // Hidden Space-only note exact-slug sibling collision & Existing vs
    // EnsureSuffix precheck parity:
    // - `create_note` (`Existing`), `create_note_at` (`EnsureSuffix`),
    //   `rename_note`, and `move_note` by a project-pinned caller colliding
    //   with hidden Space-only Profile note `private-profile-211` must all
    //   fail closed with `ResourceNotFound` (never `PathConflict`), while the
    //   space-wide owner still observes `PathConflict`.
    // - Passing a visible existing `NoteId` alongside a colliding visible
    //   sibling slug must return `RevisionConflict` identically across both
    //   `Existing` and `EnsureSuffix`.
    {
        let hidden_slug = "private-profile-211";
        let hidden_profile_note = sample_note_id(211);
        let visible_existing = store
            .create_note(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNote {
                        folder_page: false,
                        note: sample_note_id(220),
                        parent: Some(destination.clone()),
                        slug: "visible-sibling-220".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Visible Sibling\n".into(),
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        let movable_note = store
            .create_note(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNote {
                        folder_page: false,
                        note: sample_note_id(221),
                        parent: Some(origin.clone()),
                        slug: "movable-221".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Movable Note\n".into(),
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        let renameable_note = store
            .create_note(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNote {
                        folder_page: false,
                        note: sample_note_id(222),
                        parent: Some(destination.clone()),
                        slug: "renameable-222".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Renameable Note\n".into(),
                    },
                ),
            )
            .await
            .unwrap()
            .value;

        // 1. Existing vs EnsureSuffix create against hidden Profile note (with
        //    both fresh NoteId and hidden DeferredUnavailable NoteId).
        for (probe_note, slug) in [
            (sample_note_id(223), hidden_slug),
            (hidden_profile_note.clone(), hidden_slug),
            (hidden_profile_note.clone(), "absent-slug-223"),
        ] {
            let err_existing = store
                .create_note(
                    pin.clone(),
                    next_mutation(
                        scope,
                        owner,
                        CreateNote {
                            folder_page: false,
                            note: probe_note.clone(),
                            parent: Some(destination.clone()),
                            slug: slug.into(),
                            class: DocClass::UserDoc,
                            carrier: "# Probe\n".into(),
                        },
                    ),
                )
                .await
                .unwrap_err();
            assert_eq!(
                err_existing,
                PortError::Domain(DomainError::ResourceNotFound),
                "pinned Existing create must return ResourceNotFound for slug={slug}"
            );
            let err_ensure = store
                .create_note_at(
                    pin.clone(),
                    next_mutation(
                        scope,
                        owner,
                        CreateNoteAt {
                            folder_page: false,
                            note: probe_note,
                            destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                                base: Some(project.clone()),
                                suffix: "destination".into(),
                            },
                            slug: slug.into(),
                            class: DocClass::UserDoc,
                            carrier: "# Probe\n".into(),
                        },
                    ),
                )
                .await
                .unwrap_err();
            assert_eq!(
                err_ensure,
                PortError::Domain(DomainError::ResourceNotFound),
                "pinned non-empty EnsureSuffix create must return ResourceNotFound for slug={slug}"
            );
        }

        // Space-wide owner still sees PathConflict on the visible Profile note.
        let owner_create_err = store
            .create_note(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNote {
                        folder_page: false,
                        note: sample_note_id(224),
                        parent: Some(destination.clone()),
                        slug: hidden_slug.into(),
                        class: DocClass::UserDoc,
                        carrier: "# Owner Probe\n".into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            owner_create_err,
            PortError::Domain(DomainError::PathConflict { .. })
        ));

        // 2. Existing vs non-empty EnsureSuffix order parity: visible existing
        //    NoteId takes precedence over colliding visible sibling slug in BOTH modes.
        let err_existing_id = store
            .create_note(
                pin.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNote {
                        folder_page: false,
                        note: visible_existing.note.clone(),
                        parent: Some(destination.clone()),
                        slug: "visible-sibling-220".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Id Collision\n".into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err_existing_id,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ),
            "Existing create with visible occupied NoteId must return RevisionConflict: {err_existing_id:?}"
        );
        let err_ensure_id = store
            .create_note_at(
                pin.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNoteAt {
                        folder_page: false,
                        note: visible_existing.note.clone(),
                        destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                            base: Some(project.clone()),
                            suffix: "destination".into(),
                        },
                        slug: "visible-sibling-220".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Id Collision\n".into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err_ensure_id,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ),
            "non-empty EnsureSuffix create with visible occupied NoteId must return RevisionConflict: {err_ensure_id:?}"
        );

        // 2b. Non-empty missing EnsureSuffix colliding with a visible note via
        //     portable `<slug>.md` folder name must return `PathConflict`
        //     identically for fresh and hidden/purged (`DeferredUnavailable`)
        //     NoteIds, while still returning `RevisionConflict` for a visible
        //     occupied NoteId. Against a hidden Profile note `<hidden>.md`, a
        //     project-pinned caller must observe `ResourceNotFound` while the
        //     space-wide owner observes `PathConflict`.
        let purged_note_id = sample_note_id(225);
        let purged_created = store
            .create_note(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNote {
                        folder_page: false,
                        note: purged_note_id.clone(),
                        parent: Some(destination.clone()),
                        slug: "ephemeral-purged-225".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Ephemeral\n".into(),
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        let trashed_ephemeral = store
            .delete_note(
                ctx.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    purged_created.revision.clone(),
                    notarium_core::ports::DeleteNote {
                        note: purged_note_id.clone(),
                        disposition: notarium_core::ports::DeleteDisposition::Trash,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        store
            .delete_note(
                ctx.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    trashed_ephemeral.revision,
                    notarium_core::ports::DeleteNote {
                        note: purged_note_id.clone(),
                        disposition: notarium_core::ports::DeleteDisposition::Purge,
                    },
                ),
            )
            .await
            .unwrap();

        for (label, probe_note) in [
            ("fresh", sample_note_id(226)),
            ("hidden-profile", hidden_profile_note.clone()),
            ("purged", purged_note_id.clone()),
        ] {
            let err = store
                .create_note_at(
                    pin.clone(),
                    next_mutation(
                        scope,
                        owner,
                        CreateNoteAt {
                            folder_page: false,
                            note: probe_note,
                            destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                                base: Some(destination.clone()),
                                suffix: "visible-sibling-220.md".into(),
                            },
                            slug: "child-226".into(),
                            class: DocClass::UserDoc,
                            carrier: "# Missing Suffix Portable Collision\n".into(),
                        },
                    ),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, PortError::Domain(DomainError::PathConflict { .. })),
                "missing EnsureSuffix colliding with visible note must return PathConflict for {label} NoteId, got {err:?}"
            );
        }
        let err_missing_visible_id = store
            .create_note_at(
                pin.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNoteAt {
                        folder_page: false,
                        note: visible_existing.note.clone(),
                        destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                            base: Some(destination.clone()),
                            suffix: "visible-sibling-220.md".into(),
                        },
                        slug: "child-226".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Missing Suffix Visible ID Precedence\n".into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err_missing_visible_id,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ),
            "visible NoteId must keep RevisionConflict precedence over missing EnsureSuffix collision: {err_missing_visible_id:?}"
        );
        for (label, probe_note) in [
            ("fresh", sample_note_id(227)),
            ("hidden-profile", hidden_profile_note.clone()),
            ("purged", purged_note_id.clone()),
        ] {
            let err = store
                .create_note_at(
                    pin.clone(),
                    next_mutation(
                        scope,
                        owner,
                        CreateNoteAt {
                            folder_page: false,
                            note: probe_note,
                            destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                                base: Some(destination.clone()),
                                suffix: format!("{hidden_slug}.md"),
                            },
                            slug: "child-227".into(),
                            class: DocClass::UserDoc,
                            carrier: "# Hidden Missing Suffix\n".into(),
                        },
                    ),
                )
                .await
                .unwrap_err();
            assert_eq!(
                err,
                PortError::Domain(DomainError::ResourceNotFound),
                "pinned missing EnsureSuffix colliding with hidden Profile note must return ResourceNotFound for {label} NoteId"
            );
        }
        let err_missing_hidden_visible_id = store
            .create_note_at(
                pin.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNoteAt {
                        folder_page: false,
                        note: visible_existing.note.clone(),
                        destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                            base: Some(destination.clone()),
                            suffix: format!("{hidden_slug}.md"),
                        },
                        slug: "child-227".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Hidden Missing Suffix Visible ID Precedence\n".into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err_missing_hidden_visible_id,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ),
            "visible NoteId must keep RevisionConflict precedence over hidden missing EnsureSuffix collision: {err_missing_hidden_visible_id:?}"
        );
        let owner_missing_hidden = store
            .create_note_at(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNoteAt {
                        folder_page: false,
                        note: sample_note_id(228),
                        destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                            base: Some(destination.clone()),
                            suffix: format!("{hidden_slug}.md"),
                        },
                        slug: "child-228".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Owner Missing Suffix\n".into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                owner_missing_hidden,
                PortError::Domain(DomainError::PathConflict { .. })
            ),
            "space-wide owner must still observe PathConflict on visible Profile portable suffix: {owner_missing_hidden:?}"
        );

        // 2c. Archive import preflight (`inspect_import_paths`) must check note
        //     visibility on both SQLite and PostgreSQL: a Space-wide DirectHuman
        //     without Profile read access must observe `ResourceNotFound` rather
        //     than `PathConflict` on colliding notes/folders, while a visible
        //     collision later in the same batch takes precedence and a full owner
        //     still sees `PathConflict`.
        {
            use notarium_canonical::peers::archive_import::{ImportParent, ImportPathCheck};
            let root_id = store
                .read_space(&scope.space_id)
                .await
                .unwrap()
                .root_folder_id;
            let dest_parent = ImportParent {
                root: root_id,
                ancestors: vec![
                    ("collision-tests".into(), project.clone()),
                    ("destination".into(), destination.clone()),
                ],
            };
            let mut no_profile_grants = ctx.auth().spaces().clone();
            let g = no_profile_grants.get_mut(&scope.space_id).unwrap();
            g.read_classes.remove(&DocClass::Profile);
            g.write_classes.remove(&DocClass::Profile);
            let no_profile_human = EngineAuthContext::for_human(VerifiedHuman::attest(
                owner.clone(),
                GrantId::from_bytes([229; 16]),
                no_profile_grants,
                false,
            ));
            let no_profile_ctx =
                SpaceContext::new(no_profile_human, scope.clone(), ctx.budget.clone()).unwrap();

            let hidden_note_outcomes = store
                .inspect_import_paths(
                    &no_profile_ctx,
                    &[ImportPathCheck {
                        parent: dest_parent.clone(),
                        slug: hidden_slug.into(),
                        class: Some(DocClass::UserDoc),
                    }],
                )
                .await
                .unwrap();
            assert_eq!(
                hidden_note_outcomes,
                vec![Err(PortError::Domain(DomainError::ResourceNotFound))],
                "inspect_import_paths must return ResourceNotFound on hidden Profile note"
            );

            let hidden_folder_outcomes = store
                .inspect_import_paths(
                    &no_profile_ctx,
                    &[ImportPathCheck {
                        parent: dest_parent.clone(),
                        slug: format!("{hidden_slug}.md"),
                        class: None,
                    }],
                )
                .await
                .unwrap();
            assert_eq!(
                hidden_folder_outcomes,
                vec![Err(PortError::Domain(DomainError::ResourceNotFound))],
                "inspect_import_paths must return ResourceNotFound on hidden Profile portable folder"
            );

            let batch_precedence = store
                .inspect_import_paths(
                    &no_profile_ctx,
                    &[
                        ImportPathCheck {
                            parent: dest_parent.clone(),
                            slug: hidden_slug.into(),
                            class: Some(DocClass::UserDoc),
                        },
                        ImportPathCheck {
                            parent: dest_parent.clone(),
                            slug: "visible-sibling-220".into(),
                            class: Some(DocClass::UserDoc),
                        },
                    ],
                )
                .await
                .unwrap();
            assert_eq!(batch_precedence.len(), 2);
            assert!(batch_precedence[0].is_ok());
            assert!(matches!(
                batch_precedence[1],
                Err(PortError::Domain(DomainError::PathConflict { .. }))
            ));

            let owner_import_note = store
                .inspect_import_paths(
                    ctx,
                    &[ImportPathCheck {
                        parent: dest_parent.clone(),
                        slug: hidden_slug.into(),
                        class: Some(DocClass::UserDoc),
                    }],
                )
                .await
                .unwrap();
            assert!(matches!(
                owner_import_note.as_slice(),
                [Err(PortError::Domain(DomainError::PathConflict { .. }))]
            ));
            let owner_import_folder = store
                .inspect_import_paths(
                    ctx,
                    &[ImportPathCheck {
                        parent: dest_parent,
                        slug: format!("{hidden_slug}.md"),
                        class: None,
                    }],
                )
                .await
                .unwrap();
            assert!(matches!(
                owner_import_folder.as_slice(),
                [Err(PortError::Domain(DomainError::PathConflict { .. }))]
            ));
        }

        // 3. rename_note and move_note colliding with hidden Profile note return
        //    ResourceNotFound for project-pinned caller, PathConflict for owner.
        let pinned_rename_err = store
            .rename_note(
                pin.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    renameable_note.revision.clone(),
                    notarium_core::ports::RenameNote {
                        note: renameable_note.note.clone(),
                        slug: hidden_slug.into(),
                        title: None,
                        plan: None,
                    },
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(
            pinned_rename_err,
            PortError::Domain(DomainError::ResourceNotFound)
        );
        let owner_rename_err = store
            .rename_note(
                ctx.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    renameable_note.revision.clone(),
                    notarium_core::ports::RenameNote {
                        note: renameable_note.note.clone(),
                        slug: hidden_slug.into(),
                        title: None,
                        plan: None,
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            owner_rename_err,
            PortError::Domain(DomainError::PathConflict { .. })
        ));

        let pinned_move_err = store
            .move_note(
                pin.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    movable_note.revision.clone(),
                    notarium_core::ports::MoveNote {
                        note: movable_note.note.clone(),
                        parent: Some(destination.clone()),
                        slug: hidden_slug.into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(
            pinned_move_err,
            PortError::Domain(DomainError::ResourceNotFound)
        );
        let owner_move_err = store
            .move_note(
                ctx.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    movable_note.revision.clone(),
                    notarium_core::ports::MoveNote {
                        note: movable_note.note.clone(),
                        parent: Some(destination.clone()),
                        slug: hidden_slug.into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            owner_move_err,
            PortError::Domain(DomainError::PathConflict { .. })
        ));
    }

    // Explicitly verify `contains_project == true` on a no-op + rename + replay
    // for a folder containing a nested project so both boolean branches and
    // receipt-only no-ops are pinned independently.
    let parent_with_proj = create(140, Some(&origin), "has-nested", false).await;
    create(141, Some(&parent_with_proj), "nested-child", true).await;
    let nested_rev = get(store, ctx, &parent_with_proj).await.revision;
    let seq_before_noop = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let noop_rename_cmd = next_mutation_rev(
        scope,
        owner,
        nested_rev.clone(),
        RenameFolder {
            folder: parent_with_proj.clone(),
            name: "has-nested".into(),
        },
    );
    let noop_first = store
        .rename_folder(ctx.clone(), noop_rename_cmd.clone())
        .await
        .unwrap();
    assert!(noop_first.is_unchanged());
    assert!(!noop_first.replayed());
    assert!(noop_first.receipt().is_none());
    assert!(noop_first.value().contains_project);
    assert_eq!(noop_first.value().revision, nested_rev);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        seq_before_noop,
        "no-op folder rename must not allocate a new SpaceSeq"
    );

    let nested_committed = store
        .rename_folder(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                nested_rev.clone(),
                RenameFolder {
                    folder: parent_with_proj.clone(),
                    name: "has-nested-renamed".into(),
                },
            ),
        )
        .await
        .unwrap();
    assert!(!nested_committed.is_unchanged());
    assert!(
        nested_committed.value().contains_project,
        "committed rename of subtree containing a nested project must report contains_project == true"
    );
    let seq_after_rename = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert_eq!(seq_after_rename.get(), seq_before_noop.get() + 1);

    // Replaying the earlier no-op after a subsequent rename returns the
    // original unchanged outcome with 0 new SpaceSeq and preserves contains_project.
    let noop_replay = store
        .rename_folder(ctx.clone(), noop_rename_cmd.clone())
        .await
        .unwrap();
    assert!(noop_replay.is_unchanged());
    assert!(noop_replay.replayed());
    assert!(noop_replay.value().contains_project);
    assert_eq!(noop_replay.value().revision, nested_rev);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        seq_after_rename
    );
    // Project-pinned callers must still be denied replay of a contains_project no-op.
    assert_eq!(
        store
            .rename_folder(pin.clone(), noop_rename_cmd)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );

    // Repeating the current logical project slug on a non-root folder whose
    // physical leaf differs only by spelling (`Docs` vs `docs`) must remain a
    // receipt-only no-op without rewriting the physical folder leaf.
    let mixed_docs = create(142, Some(&origin), "Docs", false).await;
    let mixed_rev = get(store, ctx, &mixed_docs).await.revision;
    let marked = store
        .mark_project(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                mixed_rev,
                MarkProject {
                    folder: mixed_docs.clone(),
                    project_slug: "docs".into(),
                    display_name: None,
                },
            ),
        )
        .await
        .unwrap();
    let seq_before_same_slug = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let same_slug_cmd = next_mutation_rev(
        scope,
        owner,
        marked.value.revision.clone(),
        RenameProject {
            folder: mixed_docs.clone(),
            project_slug: Some("docs".into()),
            display_name: None,
        },
    );
    let same_slug_res = store
        .rename_project(ctx.clone(), same_slug_cmd.clone())
        .await
        .unwrap();
    assert!(same_slug_res.is_unchanged());
    assert!(!same_slug_res.replayed());
    assert!(same_slug_res.receipt().is_none());
    assert_eq!(same_slug_res.value().revision, marked.value.revision);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        seq_before_same_slug
    );
    assert_eq!(
        get(store, ctx, &mixed_docs).await.path,
        "collision-tests/origin/Docs",
        "repeating current logical project slug must preserve physical leaf spelling"
    );

    let changed_slug_res = store
        .rename_project(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                marked.value.revision.clone(),
                RenameProject {
                    folder: mixed_docs.clone(),
                    project_slug: Some("docs-v2".into()),
                    display_name: None,
                },
            ),
        )
        .await
        .unwrap();
    assert!(!changed_slug_res.is_unchanged());
    assert_eq!(
        get(store, ctx, &mixed_docs).await.path,
        "collision-tests/origin/docs-v2",
        "changing logical project slug when leaf matched must physically rename folder"
    );
    // Replaying the earlier unchanged rename_project after a subsequent rename
    // still returns the original unchanged outcome with 0 new SpaceSeq.
    let seq_after_slug_change = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let same_slug_replay = store
        .rename_project(ctx.clone(), same_slug_cmd)
        .await
        .unwrap();
    assert!(same_slug_replay.is_unchanged());
    assert!(same_slug_replay.replayed());
    assert!(same_slug_replay.value().contains_project);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        seq_after_slug_change
    );
}

async fn portable_physical_namespace(store: &CanonicalStore, ctx: &SpaceContext) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let create_dir = async |id: u8, parent: Option<&FolderId>, name: &str, project: bool| {
        let mut spec = folder(ctx, id, parent, name);
        spec.is_project = project;
        spec.project_slug = project.then(|| format!("pns-{id}"));
        store.create_folder(spec).await
    };
    let parent_proj = create_dir(150, None, "pns-root", true)
        .await
        .unwrap()
        .0
        .folder_id;
    let pin = pinned(ctx, &parent_proj);

    // 1. Folder `guide` and note `guide` coexist cleanly.
    let guide_dir = create_dir(151, Some(&parent_proj), "guide", false)
        .await
        .unwrap()
        .0
        .folder_id;
    let guide_note = sample_note_id(151);
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: guide_note.clone(),
                    parent: Some(parent_proj.clone()),
                    slug: "guide".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Guide\n".into(),
                },
            ),
        )
        .await
        .unwrap();

    // 2. Active note `guide` blocks folder `guide.md` on create, ensure, rename, move, and restore.
    assert!(matches!(
        create_dir(152, Some(&parent_proj), "guide.md", false).await,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));
    assert!(matches!(
        store
            .ensure_folder_path(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    notarium_core::ports::EnsureFolderPath {
                        base: Some(parent_proj.clone()),
                        path: "guide.md".into(),
                    },
                ),
            )
            .await,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));
    let guide_rev = get(store, ctx, &guide_dir).await.revision;
    assert!(matches!(
        store
            .rename_folder(
                ctx.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    guide_rev,
                    RenameFolder {
                        folder: guide_dir.clone(),
                        name: "GUIDE.MD".into(),
                    },
                ),
            )
            .await,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));

    // 3. Active folder `manual.md` blocks note `manual` on create & rename.
    create_dir(153, Some(&parent_proj), "manual.md", false)
        .await
        .unwrap();
    assert!(matches!(
        store
            .create_note(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNote {
                        folder_page: false,
                        note: sample_note_id(153),
                        parent: Some(parent_proj.clone()),
                        slug: "manual".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Manual\n".into(),
                    },
                ),
            )
            .await,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));

    // 4. Hidden nested project folder `secret.md` must mask note `secret` creation
    //    as ResourceNotFound for a parent-pinned caller while returning PathConflict
    //    to a Space-wide caller.
    create_dir(154, Some(&parent_proj), "secret.md", true)
        .await
        .unwrap();
    let secret_note_cmd = |id: u8| {
        next_mutation(
            scope,
            owner,
            CreateNote {
                folder_page: false,
                note: sample_note_id(id),
                parent: Some(parent_proj.clone()),
                slug: "secret".into(),
                class: DocClass::UserDoc,
                carrier: "# Secret\n".into(),
            },
        )
    };
    assert_eq!(
        store
            .create_note(pin.clone(), secret_note_cmd(154))
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "hidden nested project folder `secret.md` must not leak via PathConflict on note `secret`"
    );
    assert!(matches!(
        store.create_note(ctx.clone(), secret_note_cmd(155)).await,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));
}

async fn nested_commands(store: &CanonicalStore, ctx: &SpaceContext, root: &FolderId) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let (parent, parent_revision, _) = store
        .create_folder(folder(ctx, 10, None, "team"))
        .await
        .unwrap();
    let (docs, revision, _) = store
        .create_folder(folder(ctx, 11, Some(&parent.folder_id), "docs"))
        .await
        .unwrap();
    let id = &docs.folder_id;
    let pending = mark(ctx, id, revision, "manual");
    let mut bad = pending.clone();
    bad.input.display_name = Some("Other name".into());
    assert_validation_err(
        &store.mark_project(ctx.clone(), bad).await,
        ValidationReason::InvalidState,
    );
    let root_only = pinned(ctx, root);
    assert_eq!(
        store
            .mark_project(root_only.clone(), pending.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    let mut invalid_archive = next_mutation(
        scope,
        owner,
        SetProjectArchived {
            folder: id.clone(),
            archived: true,
        },
    );
    assert_validation_err(
        &store
            .set_project_archived(ctx.clone(), invalid_archive.clone())
            .await,
        ValidationReason::InvalidState,
    );
    invalid_archive.preconditions.revision = pending.preconditions.revision.clone();
    assert_validation_err(
        &store
            .set_project_archived(ctx.clone(), invalid_archive)
            .await,
        ValidationReason::InvalidState,
    );
    let marked = store
        .mark_project(ctx.clone(), pending.clone())
        .await
        .unwrap();
    let child = get(store, ctx, id).await;
    assert!(
        child
            .project_meta
            .as_ref()
            .is_some_and(|meta| !meta.archived)
    );
    assert_eq!(child.name, "docs");
    assert_eq!(child.path, "team/docs");
    assert_eq!(child.reference, docs);
    assert!(
        store
            .resolve_folder_alias(pinned(ctx, id), Some(parent.folder_id.clone()), "docs")
            .await
            .unwrap()
            .is_none()
    );
    // Even an empty project prevents a pinned grant from changing its ancestors.
    let rename_parent = next_mutation(
        scope,
        owner,
        RenameFolder {
            folder: parent.folder_id.clone(),
            name: "all".into(),
        },
    );
    let moving = next_mutation(
        scope,
        owner,
        MoveFolder {
            folder: parent.folder_id.clone(),
            new_parent: None,
        },
    );
    let hidden = PortError::Domain(DomainError::ResourceNotFound);
    assert_eq!(
        store
            .rename_folder(root_only.clone(), rename_parent)
            .await
            .unwrap_err(),
        hidden
    );
    assert_eq!(
        store
            .move_folder(root_only.clone(), moving)
            .await
            .unwrap_err(),
        hidden
    );
    assert_eq!(
        store
            .set_folder_write_lock(root_only, parent.folder_id.clone(), true)
            .await
            .unwrap_err(),
        hidden
    );
    let conflict = mark(ctx, &parent.folder_id, parent_revision.clone(), "MANUAL");
    assert!(matches!(
        store.mark_project(ctx.clone(), conflict.clone()).await,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));

    // The logical handle changes separately from the name of this folder.
    let rename = next_mutation_rev(
        scope,
        owner,
        marked.value.revision,
        RenameProject {
            folder: id.clone(),
            project_slug: Some("aux".into()),
            display_name: Some("Guide".into()),
        },
    );
    let renamed = store.rename_project(ctx.clone(), rename).await.unwrap();
    let by_alias = store
        .project_by_slug(ctx.clone(), "manual".into())
        .await
        .unwrap();
    assert_eq!(by_alias.name, "Guide");
    assert_eq!(by_alias.project_slug, "aux");
    assert_eq!(by_alias.path, "team/docs");
    // Pure display-only edit omits `project_slug` and keeps logical slug & leaf unchanged.
    let display = next_mutation_rev(
        scope,
        owner,
        renamed.into_value().revision,
        RenameProject {
            folder: id.clone(),
            project_slug: None,
            display_name: Some("Short guide".into()),
        },
    );
    let display = store.rename_project(ctx.clone(), display).await.unwrap();
    let edited = store.project(ctx.clone(), docs.clone()).await.unwrap();
    assert_eq!(edited.project_slug, "aux");
    assert_eq!(edited.name, "Short guide");
    assert_eq!(edited.path, "team/docs");
    // Explicit case-only slug spelling update changes `project_slug` cleanly.
    let case_slug = store
        .rename_project(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                display.into_value().revision,
                RenameProject {
                    folder: id.clone(),
                    project_slug: Some("AUX".into()),
                    display_name: None,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .project(ctx.clone(), docs.clone())
            .await
            .unwrap()
            .project_slug,
        "AUX"
    );
    // Non-root project allows spelling-only RenameFolder (case change on leaf)
    // while keeping logical slug and custom display name, and still rejects key change.
    assert!(matches!(
        store
            .rename_folder(
                ctx.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    case_slug.value().revision.clone(),
                    RenameFolder {
                        folder: id.clone(),
                        name: "other".into(),
                    },
                ),
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed {
            diagnostic
        })) if diagnostic.reason == ValidationReason::InvalidState
    ));
    let spelled = store
        .rename_folder(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                case_slug.into_value().revision,
                RenameFolder {
                    folder: id.clone(),
                    name: "Docs".into(),
                },
            ),
        )
        .await
        .unwrap();
    let after_spell = store.project(ctx.clone(), docs.clone()).await.unwrap();
    assert_eq!(after_spell.path, "team/Docs");
    assert_eq!(after_spell.project_slug, "AUX");
    assert_eq!(after_spell.name, "Short guide");
    // Restore original spelling so downstream assertions keep expecting `team/docs` and `aux`.
    let restored_spell = store
        .rename_folder(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                spelled.into_value().revision,
                RenameFolder {
                    folder: id.clone(),
                    name: "docs".into(),
                },
            ),
        )
        .await
        .unwrap();
    let restored_slug = store
        .rename_project(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                restored_spell.into_value().revision,
                RenameProject {
                    folder: id.clone(),
                    project_slug: Some("aux".into()),
                    display_name: None,
                },
            ),
        )
        .await
        .unwrap();
    // Editor in Shared Space is rejected from archiving as well.
    let editor_ctx = make_human_ctx(
        scope,
        owner.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
        true,
        true,
    );
    let archive = |revision, archived| {
        next_mutation_rev(
            scope,
            owner,
            revision,
            SetProjectArchived {
                folder: id.clone(),
                archived,
            },
        )
    };
    let request = archive(restored_slug.into_value().revision, true);
    assert_eq!(
        store
            .set_project_archived(editor_ctx, request.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::AccessDenied)
    );
    let archived = store
        .set_project_archived(ctx.clone(), request.clone())
        .await
        .unwrap();
    let (leaf, _, _) = store
        .create_folder(folder(ctx, 12, Some(id), "leaf"))
        .await
        .unwrap();
    let restore = archive(archived.value.revision, false);
    store
        .set_folder_write_lock(ctx.clone(), leaf.folder_id.clone(), true)
        .await
        .unwrap();
    let locked_free = mark(
        ctx,
        &parent.folder_id,
        parent_revision.clone(),
        "locked-free",
    );
    let active_conflict = mark(ctx, &parent.folder_id, parent_revision.clone(), "AUX");
    for blocked in [
        store.mark_project(ctx.clone(), conflict.clone()).await,
        store.mark_project(ctx.clone(), pending).await,
        store.set_project_archived(ctx.clone(), request).await,
        store
            .set_project_archived(ctx.clone(), restore.clone())
            .await,
        store.mark_project(ctx.clone(), locked_free).await,
    ] {
        assert_eq!(
            blocked.unwrap_err(),
            PortError::Domain(DomainError::SpaceReadOnly)
        );
    }
    // Single-level active project slug conflicts run BEFORE subtree lock/class scans so a
    // known slug conflict cannot be used to probe hidden projects or locks in a branch.
    assert!(matches!(
        store.mark_project(ctx.clone(), active_conflict).await,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));
    store
        .set_folder_write_lock(ctx.clone(), leaf.folder_id, false)
        .await
        .unwrap();
    let restored = store
        .set_project_archived(ctx.clone(), restore)
        .await
        .unwrap();
    assert_eq!(restored.value.folder, docs);
    assert!(
        get(store, ctx, id)
            .await
            .project_meta
            .as_ref()
            .is_some_and(|m| !m.archived)
    );
    assert!(
        get(store, ctx, root)
            .await
            .project_meta
            .as_ref()
            .is_some_and(|m| m.archived)
    );

    // Reusing a logical alias as a current slug is permitted. Renaming a
    // coupled project records its previous leaf at the actual parent.
    let mut coupled = conflict;
    coupled.input.project_slug = "team".into();
    store.mark_project(ctx.clone(), coupled).await.unwrap();
    store
        .rename_project(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameProject {
                    folder: parent.folder_id.clone(),
                    project_slug: Some("manual".into()),
                    display_name: None,
                },
            ),
        )
        .await
        .unwrap();
    let now = store
        .project_by_slug(ctx.clone(), "manual".into())
        .await
        .unwrap();
    assert_eq!(now.folder, parent);
    assert_eq!(now.path, "manual");
    assert_eq!(get(store, ctx, id).await.path, "manual/docs");
    assert_eq!(get(store, ctx, id).await.revision, restored.value.revision);
    assert_eq!(
        store
            .resolve_folder_alias(ctx.clone(), None, "team")
            .await
            .unwrap(),
        Some(parent.clone())
    );
    assert_eq!(
        store
            .resolve_folder_alias(ctx.clone(), Some(parent.folder_id.clone()), "manual")
            .await
            .unwrap(),
        None
    );

    let epoch = LeaseEpoch::new(1).unwrap();
    let (trashed, _) = store
        .set_folder_lifecycle(
            scope,
            epoch,
            &parent.folder_id,
            &now.revision,
            Lifecycle::Trashed,
            owner,
            None,
        )
        .await
        .unwrap();
    let (other, revision, _) = store
        .create_folder(folder(ctx, 13, None, "other"))
        .await
        .unwrap();
    let collision = mark(ctx, &other.folder_id, revision, "AUX");
    assert!(matches!(
        store.mark_project(ctx.clone(), collision).await,
        Err(PortError::Domain(DomainError::PathConflict { .. }))
    ));
    store
        .set_folder_lifecycle(
            scope,
            epoch,
            &parent.folder_id,
            &trashed,
            Lifecycle::Active,
            owner,
            None,
        )
        .await
        .unwrap();
    archive_branch(store, ctx, &parent.folder_id, id, other.folder_id).await;
}

async fn archive_branch(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    parent: &FolderId,
    child: &FolderId,
    destination: FolderId,
) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let archive = async |folder: &FolderId, archived| {
        let request = next_mutation_rev(
            scope,
            owner,
            get(store, ctx, folder).await.revision,
            SetProjectArchived {
                folder: folder.clone(),
                archived,
            },
        );
        store
            .set_project_archived(ctx.clone(), request)
            .await
            .unwrap();
    };
    archive(parent, true).await;
    store
        .move_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                MoveFolder {
                    folder: parent.clone(),
                    new_parent: Some(destination),
                },
            ),
        )
        .await
        .unwrap();
    assert!(
        get(store, ctx, parent)
            .await
            .project_meta
            .as_ref()
            .is_some_and(|m| m.archived)
    );
    let nested = get(store, ctx, child).await;
    assert!(nested.project_meta.as_ref().is_some_and(|m| !m.archived));
    assert_eq!(nested.path, "other/manual/docs");

    let cover = sample_note_id(12);
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: true,
                    note: cover.clone(),
                    parent: Some(parent.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Cover\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let with_cover = get(store, ctx, parent).await;
    assert!(with_cover.project_meta.as_ref().is_some_and(|m| m.archived));
    assert_eq!(with_cover.cover_note, Some(cover));

    archive(child, true).await;
    archive(parent, false).await;
    assert!(
        get(store, ctx, child)
            .await
            .project_meta
            .as_ref()
            .is_some_and(|m| m.archived)
    );
    assert!(
        get(store, ctx, parent)
            .await
            .project_meta
            .as_ref()
            .is_some_and(|m| !m.archived)
    );
}

async fn reserved_directories(store: &CanonicalStore, ctx: &SpaceContext) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    for slug in [".PROJECT-abilities", ".Notarium"] {
        let result = store.create_folder(folder(ctx, 19, None, slug)).await;
        assert_validation_err(&result, ValidationReason::InvalidPathComponent);
    }
    let (service, _, _) = store
        .create_folder(folder(ctx, 20, None, ".abilities"))
        .await
        .unwrap();
    let (inside, rev, _) = store
        .create_folder(folder(ctx, 21, Some(&service.folder_id), "inside"))
        .await
        .unwrap();
    let (ordinary, revision, _) = store
        .create_folder(folder(ctx, 22, None, "ordinary"))
        .await
        .unwrap();
    assert_validation_err(
        &store
            .mark_project(ctx.clone(), mark(ctx, &inside.folder_id, rev, "bad"))
            .await,
        ValidationReason::InvalidState,
    );
    for (folder, new_parent) in [
        (inside.folder_id, None),
        (ordinary.folder_id.clone(), Some(service.folder_id.clone())),
        (service.folder_id, Some(ordinary.folder_id.clone())),
    ] {
        let mv = next_mutation(scope, owner, MoveFolder { folder, new_parent });
        assert_validation_err(
            &store.move_folder(ctx.clone(), mv).await,
            ValidationReason::InvalidState,
        );
    }
    let rename = next_mutation(
        scope,
        owner,
        RenameFolder {
            folder: ordinary.folder_id.clone(),
            name: "\u{a0}".into(),
        },
    );
    let result = store.rename_folder(ctx.clone(), rename.clone()).await;
    assert_validation_err(&result, ValidationReason::InvalidPathComponent);
    assert_eq!(
        get(store, ctx, &ordinary.folder_id).await.revision,
        revision
    );
    let mut ensure = next_mutation(
        scope,
        owner,
        notarium_core::ports::EnsureFolderPath {
            base: None,
            path: "parent/\u{3000}".into(),
        },
    );
    let result = store.ensure_folder_path(ctx.clone(), ensure.clone()).await;
    assert_validation_err(&result, ValidationReason::InvalidPathComponent);
    ensure.input.path = "parent/child".into();
    store.ensure_folder_path(ctx.clone(), ensure).await.unwrap();
    let (hidden, _, _) = store
        .create_folder(folder(ctx, 23, Some(&ordinary.folder_id), ".Abilities"))
        .await
        .unwrap();
    let note = sample_note_id(23);
    let skill = store.create_note(ctx.clone(), next_mutation(scope, owner, CreateNote {
        folder_page: false,
        note: note.clone(),
        parent: Some(hidden.folder_id),
        slug: "check".into(),
        class: DocClass::Skill,
        carrier: "---\nclass: skill\nkind: skill\nname: check\ndescription: Check\n---\n# Check\n".into(),
    })).await.unwrap();
    let pending = mark(ctx, &ordinary.folder_id, revision, "future");
    let no_cap = owner_ctx(scope, owner.clone(), false, true);
    assert_eq!(
        store
            .mark_project(no_cap.clone(), pending.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::AbilityWriteForbidden)
    );
    assert_validation_err(
        &store.mark_project(ctx.clone(), pending.clone()).await,
        ValidationReason::InvalidState,
    );
    store
        .delete_note(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                skill.value.revision,
                DeleteNote {
                    note,
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .mark_project(no_cap, pending.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::AbilityWriteForbidden)
    );
    assert_validation_err(
        &store.mark_project(ctx.clone(), pending).await,
        ValidationReason::InvalidState,
    );
}

async fn hidden_profile(store: &CanonicalStore, ctx: &SpaceContext, root: &FolderId) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let (parent, _, _) = store
        .create_folder(folder(ctx, 40, None, "branch"))
        .await
        .unwrap();
    let (leaf, _, _) = store
        .create_folder(folder(ctx, 41, Some(&parent.folder_id), "leaf"))
        .await
        .unwrap();
    let (other, _, _) = store
        .create_folder(folder(ctx, 42, None, "sibling"))
        .await
        .unwrap();
    let rename = |name: &str| {
        next_mutation(
            scope,
            owner,
            RenameFolder {
                folder: parent.folder_id.clone(),
                name: name.into(),
            },
        )
    };
    let moving = next_mutation(
        scope,
        owner,
        MoveFolder {
            folder: parent.folder_id.clone(),
            new_parent: Some(other.folder_id),
        },
    );
    let replay = rename("renamed");
    let committed = store
        .rename_folder(pinned(ctx, root), replay.clone())
        .await
        .unwrap();
    let profile = store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(40),
                    parent: Some(leaf.folder_id),
                    slug: "profile".into(),
                    class: DocClass::Profile,
                    carrier: "# Profile\n".into(),
                },
            ),
        )
        .await
        .unwrap();

    // A Profile is private to the Space even under an ordinary directory.
    // Both broad and narrow grants must include it in the indexed probe.
    let restricted = make_human_ctx(
        scope,
        owner.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: BTreeSet::from([DocClass::UserDoc]),
            project_root: Some(root.clone()),
        },
        true,
        true,
    );
    for actor in [pinned(ctx, root), restricted] {
        let hidden = PortError::Domain(DomainError::ResourceNotFound);
        assert_eq!(
            store
                .rename_folder(actor.clone(), replay.clone())
                .await
                .unwrap_err(),
            hidden
        );
        assert_eq!(
            store
                .rename_folder(actor.clone(), rename("blocked"))
                .await
                .unwrap_err(),
            hidden
        );
        assert_eq!(
            store
                .move_folder(actor.clone(), moving.clone())
                .await
                .unwrap_err(),
            hidden
        );
        assert_eq!(
            store
                .set_folder_write_lock(actor, parent.folder_id.clone(), true)
                .await
                .unwrap_err(),
            hidden
        );
    }
    assert_eq!(
        get(store, ctx, &parent.folder_id).await.revision,
        committed.value().revision
    );
    let deletion = |revision, disposition| {
        next_mutation_rev(
            scope,
            owner,
            revision,
            DeleteNote {
                note: sample_note_id(40),
                disposition,
            },
        )
    };
    let trashed = store
        .delete_note(
            ctx.clone(),
            deletion(profile.value.revision, DeleteDisposition::Trash),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .move_folder(pinned(ctx, root), moving.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    store.move_folder(ctx.clone(), moving).await.unwrap();
    store
        .delete_note(
            ctx.clone(),
            deletion(trashed.value.revision, DeleteDisposition::Purge),
        )
        .await
        .unwrap();
    store
        .rename_folder(pinned(ctx, root), rename("after-purge"))
        .await
        .unwrap();
}

async fn mixed_classes(store: &CanonicalStore, ctx: &SpaceContext) {
    let (parent, _, _) = store
        .create_folder(folder(ctx, 55, None, "mixed"))
        .await
        .unwrap();
    let (leaf, _, _) = store
        .create_folder(folder(ctx, 56, Some(&parent.folder_id), "inner"))
        .await
        .unwrap();
    let revision = get(store, ctx, &parent.folder_id).await.revision;
    let check = |classes: &[DocClass]| {
        let editor = make_human_ctx(
            ctx.scope(),
            ctx.auth().principal().clone(),
            SpaceGrant {
                role: SpaceRole::Editor,
                read_classes: DocClass::all(),
                write_classes: classes.iter().copied().collect(),
                project_root: None,
            },
            true,
            true,
        );
        store.authorize_folder_subtree_write(
            editor,
            parent.folder_id.clone(),
            FolderWriteCheck::Live(revision.clone()),
        )
    };
    let add = |id, class, carrier| {
        store.create_note(
            ctx.clone(),
            next_mutation(
                ctx.scope(),
                ctx.auth().principal(),
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(id),
                    parent: Some(leaf.folder_id.clone()),
                    slug: format!("note-{id}"),
                    class,
                    carrier,
                },
            ),
        )
    };
    let denied = PortError::Domain(DomainError::SpaceReadOnly);
    check(&[DocClass::UserDoc]).await.unwrap();
    add(
        55,
        DocClass::EncryptedNote,
        valid_encrypted_carrier("Private"),
    )
    .await
    .unwrap();
    assert_eq!(check(&[DocClass::UserDoc]).await.unwrap_err(), denied);
    check(&[DocClass::EncryptedNote]).await.unwrap();
    add(56, DocClass::UserDoc, "# Plain\n".into())
        .await
        .unwrap();
    assert_eq!(check(&[DocClass::EncryptedNote]).await.unwrap_err(), denied);
    let both = [DocClass::UserDoc, DocClass::EncryptedNote];
    check(&both).await.unwrap();
    add(
        57,
        DocClass::AgentMemory,
        "---\nclass: agent-memory\ntitle: Memo\n---\n".into(),
    )
    .await
    .unwrap();
    assert_eq!(check(&both).await.unwrap_err(), denied);
    check(&[
        DocClass::UserDoc,
        DocClass::EncryptedNote,
        DocClass::AgentMemory,
    ])
    .await
    .unwrap();

    // An editor who cannot even READ a class present in the subtree must get
    // ResourceNotFound (not SpaceReadOnly), avoiding an existence oracle on
    // unreadable classes inside the folder.
    let blind_editor = make_human_ctx(
        ctx.scope(),
        ctx.auth().principal().clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: [DocClass::UserDoc, DocClass::EncryptedNote]
                .into_iter()
                .collect(),
            write_classes: [DocClass::UserDoc, DocClass::EncryptedNote]
                .into_iter()
                .collect(),
            project_root: None,
        },
        true,
        true,
    );
    assert_eq!(
        store
            .authorize_folder_subtree_write(
                blind_editor,
                parent.folder_id.clone(),
                FolderWriteCheck::Live(revision.clone()),
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "subtree containing a class absent from both read_classes and write_classes must fail ResourceNotFound"
    );

    // Phase 1 replay barrier: a Viewer reusing an Editor's command key must fail
    // SpaceReadOnly BEFORE probing `command_receipts`, and a writable caller
    // reusing a key with a mismatched hash must fail IdempotencyKeyReused
    // immediately without probing target entities.
    let key_note = sample_note_id(58);
    let reused_mut = next_mutation(
        ctx.scope(),
        ctx.auth().principal(),
        CreateNoteAt {
            folder_page: false,
            note: key_note.clone(),
            destination: NoteDestination::Existing(Some(parent.folder_id.clone())),
            slug: "replay-barrier".into(),
            class: DocClass::UserDoc,
            carrier: "# Replay\n".into(),
        },
    );
    let reused_identity = reused_mut.identity.clone();
    store.create_note_at(ctx.clone(), reused_mut).await.unwrap();
    let viewer = make_human_ctx(
        ctx.scope(),
        ctx.auth().principal().clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: DocClass::all(),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
        true,
        true,
    );
    assert_eq!(
        store
            .create_note_at(
                viewer,
                Mutation {
                    identity: reused_identity.clone(),
                    preconditions: Preconditions::default(),
                    input: CreateNoteAt {
                        folder_page: false,
                        note: sample_note_id(59),
                        destination: NoteDestination::Existing(Some(FolderId::from_bytes(
                            [0xFE; 16]
                        ))),
                        slug: "viewer-probe".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Probe\n".into(),
                    },
                },
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::SpaceReadOnly),
        "Viewer reusing an Editor command key must fail SpaceReadOnly before receipt lookup"
    );
    assert_eq!(
        store
            .create_note_at(
                ctx.clone(),
                Mutation {
                    identity: reused_identity,
                    preconditions: Preconditions::default(),
                    input: CreateNoteAt {
                        folder_page: false,
                        note: sample_note_id(60),
                        destination: NoteDestination::Existing(Some(FolderId::from_bytes(
                            [0xFE; 16]
                        ))),
                        slug: "mismatched-hash".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Different\n".into(),
                    },
                },
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::IdempotencyKeyReused),
        "mismatched command hash must fail IdempotencyKeyReused without probing nonexistent destination"
    );
}

async fn races(store: &CanonicalStore, ctx: &SpaceContext) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let (a, v1, _) = store
        .create_folder(folder(ctx, 30, None, "a"))
        .await
        .unwrap();
    let (b, v2, before) = store
        .create_folder(folder(ctx, 31, None, "b"))
        .await
        .unwrap();
    let pair = tokio::join!(
        store.mark_project(ctx.clone(), mark(ctx, &a.folder_id, v1, "slug")),
        store.mark_project(ctx.clone(), mark(ctx, &b.folder_id, v2, "SLUG")),
    );
    let (winner, loser) = match pair {
        (Ok(committed), Err(PortError::Domain(DomainError::PathConflict { .. }))) => (committed, b),
        (Err(PortError::Domain(DomainError::PathConflict { .. })), Ok(committed)) => (committed, a),
        result => panic!("expected exactly one current holder, got {result:?}"),
    };
    assert_eq!(winner.receipt.seq().get(), before.get() + 1);
    assert_eq!(
        store
            .project_by_slug(ctx.clone(), "SlUg".into())
            .await
            .unwrap()
            .folder,
        winner.value.folder
    );
    let unchanged = get(store, ctx, &loser.folder_id).await;
    assert!(unchanged.project_meta.is_none());
    let rename = next_mutation_rev(
        scope,
        owner,
        unchanged.revision.clone(),
        RenameFolder {
            folder: loser.folder_id.clone(),
            name: "different".into(),
        },
    );
    let pair = tokio::join!(
        store.mark_project(
            ctx.clone(),
            mark(ctx, &loser.folder_id, unchanged.revision, "fresh")
        ),
        store.rename_folder(ctx.clone(), rename),
    );
    let (winner_rev, conflict) = match pair {
        (Ok(committed), Err(error)) => (committed.value.revision, error),
        (Err(error), Ok(outcome)) => (outcome.into_value().revision, error),
        result => panic!("expected exactly one revision, got {result:?}"),
    };
    assert!(
        matches!(conflict, PortError::Domain(DomainError::RevisionConflict{current,..}) if current == winner_rev)
    );
    assert_eq!(
        store
            .read_space(&scope.space_id)
            .await
            .unwrap()
            .last_seq
            .get(),
        before.get() + 2
    );
}

async fn cut_and_fingerprint_regressions(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    root: &FolderId,
) {
    use notarium_core::ports::{ChildFolderContent, ChildFoldersRequest};

    let scope = ctx.scope();
    let owner = ctx.auth().principal();

    // Seed parent -> nested project + sibling ordinary folder + root .abilities.
    let (parent, _, _) = store
        .create_folder(folder(ctx, 180, None, "outer"))
        .await
        .unwrap();
    let (nested, _, _) = store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: sample_folder_id(181),
            parent: Some(parent.folder_id.clone()),
            slug: "inner".into(),
            display_name: "Inner".into(),
            is_project: true,
            project_slug: Some("inner".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let (sibling, _, _) = store
        .create_folder(folder(ctx, 182, None, "unrelated"))
        .await
        .unwrap();
    let (space_abilities, _, _) = store
        .create_folder(folder(ctx, 183, None, ".abilities"))
        .await
        .unwrap();
    let cover_note = sample_note_id(184);
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: true,
                    note: cover_note.clone(),
                    parent: Some(nested.folder_id.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Inner cover\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let cut_seq = store.read_space(&scope.space_id).await.unwrap().last_seq;

    // Foreign project-pinned caller gets ResourceNotFound (not CursorStale/Ok).
    let sibling_pin = pinned(ctx, &sibling.folder_id);
    assert_eq!(
        store
            .check_project_folder_cut(sibling_pin, nested.folder_id.clone(), cut_seq, cut_seq)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );

    // Renaming an unrelated sibling or hidden parent above nested project
    // must NOT invalidate a nested-project-pinned caller's cut or child-folder listing.
    store
        .rename_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameFolder {
                    folder: sibling.folder_id.clone(),
                    name: "unrelated-v2".into(),
                },
            ),
        )
        .await
        .unwrap();
    store
        .rename_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameFolder {
                    folder: parent.folder_id.clone(),
                    name: "outer-v2".into(),
                },
            ),
        )
        .await
        .unwrap();
    let after_unrelated = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let nested_pin = pinned(ctx, &nested.folder_id);
    store
        .check_project_folder_cut(
            nested_pin.clone(),
            nested.folder_id.clone(),
            cut_seq,
            after_unrelated,
        )
        .await
        .expect("unrelated sibling & hidden ancestor edits must not stale pinned project cut");
    let nested_children = store
        .list_child_folders(
            nested_pin.clone(),
            ChildFoldersRequest::Open {
                at_seq: Some(cut_seq),
                folder: Some(nested.folder_id.clone()),
                content: ChildFolderContent::Project,
                limit: PageLimit::new(20).unwrap(),
            },
        )
        .await
        .expect("hidden ancestor rename must not stale pinned list_child_folders(at_seq)");
    assert!(nested_children.items.is_empty());

    // Editing Space-level R/.abilities must not stale ChildFolderContent::Project on root.
    let root_cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
    store
        .set_folder_write_lock(ctx.clone(), space_abilities.folder_id.clone(), true)
        .await
        .unwrap();
    let root_children = store
        .list_child_folders(
            ctx.clone(),
            ChildFoldersRequest::Open {
                at_seq: Some(root_cut),
                folder: Some(root.clone()),
                content: ChildFolderContent::Project,
                limit: PageLimit::new(20).unwrap(),
            },
        )
        .await
        .expect("R/.abilities change must not stale root ChildFolderContent::Project");
    assert!(
        root_children
            .items
            .iter()
            .all(|f| f.reference.folder_id != space_abilities.folder_id)
    );

    // Clearing cover after cut_seq must return CursorStale even when through < last_seq.
    let trashed_cover = store
        .delete_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: cover_note,
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    // Advance last_seq past `through` with an unrelated note so `through < space.last_seq`.
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(185),
                    parent: Some(sibling.folder_id.clone()),
                    slug: "after-cover-trash".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Later\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let after_trash = store
        .check_project_folder_cut(
            nested_pin.clone(),
            nested.folder_id.clone(),
            cut_seq,
            trashed_cover.receipt.seq(),
        )
        .await;
    assert_validation_err(&after_trash, ValidationReason::CursorStale);

    // Project-pinned actor must not bypass space-wide write checks on a non-root
    // project via authorize_folder_subtree_write, stale-revision RenameFolder, or replay.
    let nested_rev = get(store, ctx, &nested.folder_id).await.revision;
    assert_eq!(
        store
            .authorize_folder_subtree_write(
                nested_pin.clone(),
                nested.folder_id.clone(),
                FolderWriteCheck::Live(nested_rev.clone()),
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    let spelling_rename = next_mutation_rev(
        scope,
        owner,
        nested_rev,
        RenameFolder {
            folder: nested.folder_id.clone(),
            name: "Inner".into(),
        },
    );
    store
        .rename_folder(ctx.clone(), spelling_rename.clone())
        .await
        .expect("space-wide spelling-only RenameFolder on non-root project succeeds");
    assert_eq!(
        store
            .rename_folder(nested_pin.clone(), spelling_rename)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "project-pinned replay of RenameFolder on non-root project must fail ResourceNotFound"
    );
    let stale_rename = next_mutation_rev(
        scope,
        owner,
        RevisionId::from_bytes([0xee; 16]),
        RenameFolder {
            folder: nested.folder_id.clone(),
            name: "INNER".into(),
        },
    );
    assert_eq!(
        store
            .rename_folder(nested_pin.clone(), stale_rename)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "project-pinned RenameFolder on non-root project must check authority before expected revision"
    );

    // Hidden-folder non-oracle: when own subtree changes AFTER `through`, check_project_folder_cut
    // must report CursorStale even when NO folder event occurred in (from, through].
    let from_oracle = store.read_space(&scope.space_id).await.unwrap().last_seq;
    // Advance `through` with an unrelated note edit (no folder events in (from_oracle, through_oracle]).
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(186),
                    parent: Some(sibling.folder_id.clone()),
                    slug: "note-only-between".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Note only\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let through_oracle = store.read_space(&scope.space_id).await.unwrap().last_seq;
    // Mutate a folder inside `nested` AFTER `through_oracle`.
    store
        .create_folder(folder(ctx, 187, Some(&nested.folder_id), "after-through"))
        .await
        .unwrap();
    assert_validation_err(
        &store
            .check_project_folder_cut(
                nested_pin.clone(),
                nested.folder_id.clone(),
                from_oracle,
                through_oracle,
            )
            .await,
        ValidationReason::CursorStale,
    );

    // Two batches of external projects, each with a distinct pre-mark cut.
    // Moving them under the pinned project must not invalidate either read.
    use notarium_canonical::domain::common::count_folder_revision_queries;

    let mut external = Vec::new();
    for id in 140..180 {
        let slug = format!("external-{id}");
        let (reference, revision, _) = store
            .create_folder(folder(ctx, id, Some(&sibling.folder_id), &slug))
            .await
            .unwrap();
        external.push((reference.folder_id, revision, slug));
    }
    let cut_ext = store.read_space(&scope.space_id).await.unwrap().last_seq;
    for (id, revision, slug) in &external {
        store
            .mark_project(ctx.clone(), mark(ctx, id, revision.clone(), slug))
            .await
            .unwrap();
        store
            .move_folder(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    MoveFolder {
                        folder: id.clone(),
                        new_parent: Some(nested.folder_id.clone()),
                    },
                ),
            )
            .await
            .unwrap();
    }
    let through_ext = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let (cut, queries) = count_folder_revision_queries(store.check_project_folder_cut(
        nested_pin.clone(),
        nested.folder_id.clone(),
        cut_ext,
        through_ext,
    ))
    .await;
    cut.expect("external projects must not stale the pinned cut");
    // Candidates, their common parent and the Space root per batch.
    assert_eq!(queries, 6);
    let (children, queries) = count_folder_revision_queries(store.list_child_folders(
        nested_pin,
        ChildFoldersRequest::Open {
            at_seq: Some(cut_ext),
            folder: Some(nested.folder_id.clone()),
            content: ChildFolderContent::Project,
            limit: PageLimit::new(20).unwrap(),
        },
    ))
    .await;
    let children = children.expect("external projects must not stale the pinned listing");
    assert_eq!(queries, 2);
    for item in &children.items {
        assert!(
            external
                .iter()
                .all(|(id, _, _)| id != &item.reference.folder_id)
        );
    }

    // Error-order non-oracle on project root: a project-pinned UserDoc-only actor
    // must receive `ResourceNotFound` (not `SpaceReadOnly`) even when the project
    // contains a hidden non-UserDoc note (`EncryptedNote`) or locked subfolder.
    const ARMOR: &str = include_str!("../../../notarium-syntax/tests/fixtures/age-v1.asc");
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(189),
                    parent: Some(nested.folder_id.clone()),
                    slug: "secret-in-nested".into(),
                    class: DocClass::EncryptedNote,
                    carrier: format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n"),
                },
            ),
        )
        .await
        .unwrap();
    let userdoc_only_nested = {
        let mut grants = ctx.auth().spaces().clone();
        let grant = grants.get_mut(&scope.space_id).unwrap();
        grant.role = SpaceRole::Editor;
        grant.read_classes = [DocClass::UserDoc].into();
        grant.write_classes = [DocClass::UserDoc].into();
        grant.project_root = Some(nested.folder_id.clone());
        let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([189; 16]),
            grants,
            false,
        ));
        SpaceContext::new(auth, scope.clone(), ctx.budget.clone()).unwrap()
    };
    let nested_rev_now = get(store, ctx, &nested.folder_id).await.revision;
    assert_eq!(
        store
            .authorize_folder_subtree_write(
                userdoc_only_nested.clone(),
                nested.folder_id.clone(),
                FolderWriteCheck::Live(nested_rev_now.clone()),
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "project-pinned subtree check must reject project root before scanning hidden classes"
    );
    assert_eq!(
        store
            .rename_folder(
                userdoc_only_nested.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    nested_rev_now,
                    RenameFolder {
                        folder: nested.folder_id.clone(),
                        name: "Inner".into(),
                    },
                ),
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "project-pinned rename_folder must reject project root before scanning hidden classes"
    );
    assert_eq!(
        store
            .move_folder(
                userdoc_only_nested.clone(),
                next_mutation(
                    scope,
                    owner,
                    MoveFolder {
                        folder: nested.folder_id.clone(),
                        new_parent: Some(nested.folder_id.clone()),
                    },
                ),
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "project-pinned move_folder must reject project root before scanning hidden classes"
    );

    // `set_folder_write_lock` on a non-root project root requires Space-wide authority:
    // a project-pinned Editor (both full-class and UserDoc-only) must receive `ResourceNotFound`
    // and MUST NOT unlock an owner-placed lock or probe hidden classes.
    let nested_pin_all = {
        let mut grants = ctx.auth().spaces().clone();
        let grant = grants.get_mut(&scope.space_id).unwrap();
        grant.role = SpaceRole::Editor;
        grant.project_root = Some(nested.folder_id.clone());
        let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([191; 16]),
            grants,
            false,
        ));
        SpaceContext::new(auth, scope.clone(), ctx.budget.clone()).unwrap()
    };
    store
        .set_folder_write_lock(ctx.clone(), nested.folder_id.clone(), true)
        .await
        .unwrap();
    for (label, pinned) in [
        ("full-class pin", &nested_pin_all),
        ("userdoc-only pin", &userdoc_only_nested),
    ] {
        for lock_val in [false, true] {
            assert_eq!(
                store
                    .set_folder_write_lock(pinned.clone(), nested.folder_id.clone(), lock_val)
                    .await
                    .unwrap_err(),
                PortError::Domain(DomainError::ResourceNotFound),
                "{label} set_folder_write_lock(nested, {lock_val}) must fail ResourceNotFound"
            );
        }
    }
    store
        .set_folder_write_lock(ctx.clone(), nested.folder_id.clone(), false)
        .await
        .unwrap();

    // `ensure_folder_path` replay must enforce write-locks on the ensured child folder
    // atomically inside receipt authorization.
    let ensure_req = next_mutation(
        scope,
        owner,
        notarium_core::ports::EnsureFolderPath {
            base: Some(nested.folder_id.clone()),
            path: "ensured-parent/ensured-leaf".into(),
        },
    );
    let ensured = store
        .ensure_folder_path(ctx.clone(), ensure_req.clone())
        .await
        .unwrap();
    assert!(ensured.created);
    store
        .set_folder_write_lock(ctx.clone(), ensured.folder.folder_id.clone(), true)
        .await
        .unwrap();
    assert_eq!(
        store
            .ensure_folder_path(ctx.clone(), ensure_req.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::SpaceReadOnly),
        "ensure_folder_path replay must reject a write-locked ensured folder"
    );
    store
        .set_folder_write_lock(ctx.clone(), ensured.folder.folder_id.clone(), false)
        .await
        .unwrap();

    // Side-effect-free existence-oracle closure on EnsureSuffix (`create_note_at` / `ensure_folder_path`):
    // hidden nested project under `nested` must be indistinguishable from a nonexistent folder
    // under unauthorized class, MAX_FOLDER_DEPTH overflow, and write-locked ancestor.
    let (hidden_child, hidden_child_rev, _) = store
        .create_folder(folder(ctx, 192, Some(&nested.folder_id), "secret-child"))
        .await
        .unwrap();
    store
        .mark_project(
            ctx.clone(),
            mark(
                ctx,
                &hidden_child.folder_id,
                hidden_child_rev,
                "secret-child",
            ),
        )
        .await
        .unwrap();
    for suffix in ["secret-child", "no-such-child"] {
        assert_eq!(
            store
                .create_note_at(
                    userdoc_only_nested.clone(),
                    next_mutation(
                        scope,
                        owner,
                        notarium_core::ports::CreateNoteAt {
                            note: sample_note_id(193),
                            destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                                base: Some(nested.folder_id.clone()),
                                suffix: suffix.into(),
                            },
                            slug: "probe-class".into(),
                            class: DocClass::EncryptedNote,
                            carrier: format!(
                                "---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n"
                            ),
                            folder_page: false,
                        },
                    ),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::SpaceReadOnly),
            "unauthorized class in create_note_at must return SpaceReadOnly before descending ({suffix})"
        );
    }
    let deep_tail: String = (0..255).map(|_| "/a").collect();
    for first in ["secret-child", "no-such-child"] {
        let deep_path = format!("{first}{deep_tail}");
        let err = store
            .ensure_folder_path(
                nested_pin_all.clone(),
                next_mutation(
                    scope,
                    owner,
                    notarium_core::ports::EnsureFolderPath {
                        base: Some(nested.folder_id.clone()),
                        path: deep_path,
                    },
                ),
            )
            .await;
        assert_validation_err(&err, ValidationReason::InvalidPathComponent);
    }

    // `move_note` replay with narrowed UserDoc-only grant on an EncryptedNote must authorize
    // live `head` before destination (returning `ResourceNotFound`, not `SpaceReadOnly`).
    let enc_move_req = next_mutation(
        scope,
        owner,
        MoveNote {
            note: sample_note_id(189),
            parent: Some(nested.folder_id.clone()),
            slug: "secret-in-nested".into(),
        },
    );
    store
        .move_note(ctx.clone(), enc_move_req.clone())
        .await
        .unwrap();
    assert_eq!(
        store
            .move_note(userdoc_only_nested.clone(), enc_move_req)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "narrowed UserDoc-only replay of move_note on EncryptedNote must return ResourceNotFound, not SpaceReadOnly"
    );

    // Skill-only grant (no folder mutation permission) must NOT create `.abilities` inside
    // ordinary non-project folders via create_note_at or move_note_to.
    let (ordinary_dir, ordinary_dir_rev, _) = store
        .create_folder(folder(ctx, 194, Some(&nested.folder_id), "ordinary-sub"))
        .await
        .unwrap();
    let mut skill_only_grants = std::collections::BTreeMap::new();
    skill_only_grants.insert(
        scope.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: std::collections::BTreeSet::from([DocClass::Skill]),
            write_classes: std::collections::BTreeSet::from([DocClass::Skill]),
            project_root: Some(nested.folder_id.clone()),
        },
    );
    let skill_only_nested = SpaceContext::new(
        EngineAuthContext::for_human(
            VerifiedHuman::attest(
                owner.clone(),
                GrantId::from_bytes([194; 16]),
                skill_only_grants,
                true,
            )
            .with_human_management(true),
        ),
        scope.clone(),
        ctx.budget.clone(),
    )
    .unwrap();
    for (base, suffix) in [
        (ordinary_dir.folder_id.clone(), ".abilities"),
        (nested.folder_id.clone(), "ordinary-sub/.abilities"),
        (nested.folder_id.clone(), "secret-child/.abilities"),
        (nested.folder_id.clone(), "no-such/.abilities"),
    ] {
        assert_eq!(
            store
                .create_note_at(
                    skill_only_nested.clone(),
                    next_mutation(
                        scope,
                        owner,
                        notarium_core::ports::CreateNoteAt {
                            note: sample_note_id(195),
                            destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                                base: Some(base),
                                suffix: suffix.into(),
                            },
                            slug: "sneaky-skill".into(),
                            class: DocClass::Skill,
                            carrier: "---\nname: sneaky\ndescription: x\n---\nBody\n".into(),
                            folder_page: false,
                        },
                    ),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::SpaceReadOnly),
            "Skill-only grant must not create .abilities outside project root ({suffix})"
        );
    }

    // Narrow read_classes = {AgentMemory} with write_classes = {UserDoc, AgentMemory}
    // (as produced by `for_in_app_provider`): `folder_mutation_class` returns ResourceNotFound,
    // so hidden nested project and absent folder must BOTH return ResourceNotFound.
    let mut mem_read_grants = std::collections::BTreeMap::new();
    mem_read_grants.insert(
        scope.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: std::collections::BTreeSet::from([DocClass::AgentMemory]),
            write_classes: std::collections::BTreeSet::from([
                DocClass::UserDoc,
                DocClass::AgentMemory,
            ]),
            project_root: Some(nested.folder_id.clone()),
        },
    );
    let mem_read_nested = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([196; 16]),
            mem_read_grants,
            false,
        )),
        scope.clone(),
        ctx.budget.clone(),
    )
    .unwrap();
    for suffix in ["secret-child", "no-such-child"] {
        assert_eq!(
            store
                .create_note_at(
                    mem_read_nested.clone(),
                    next_mutation(
                        scope,
                        owner,
                        notarium_core::ports::CreateNoteAt {
                            note: sample_note_id(196),
                            destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                                base: Some(nested.folder_id.clone()),
                                suffix: suffix.into(),
                            },
                            slug: "mem-probe".into(),
                            class: DocClass::AgentMemory,
                            carrier: "# Memory\n".into(),
                            folder_page: false,
                        },
                    ),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound),
            "narrow read_classes EnsureSuffix must return identical ResourceNotFound ({suffix})"
        );
    }

    // DocClass::Profile in EnsureSuffix under a write-locked subfolder must return
    // ResourceNotFound identically for hidden nested project and absent folder.
    let (locked_sub, _, _) = store
        .create_folder(folder(
            ctx,
            197,
            Some(&nested.folder_id),
            "locked-profile-sub",
        ))
        .await
        .unwrap();
    let (locked_secret, locked_secret_rev, _) = store
        .create_folder(folder(
            ctx,
            198,
            Some(&locked_sub.folder_id),
            "secret-in-lock",
        ))
        .await
        .unwrap();
    store
        .mark_project(
            ctx.clone(),
            mark(
                ctx,
                &locked_secret.folder_id,
                locked_secret_rev,
                "secret-in-lock",
            ),
        )
        .await
        .unwrap();
    store
        .set_folder_write_lock(ctx.clone(), locked_sub.folder_id.clone(), true)
        .await
        .unwrap();
    for suffix in [
        "locked-profile-sub/secret-in-lock",
        "locked-profile-sub/no-such",
    ] {
        assert_eq!(
            store
                .create_note_at(
                    nested_pin_all.clone(),
                    next_mutation(
                        scope,
                        owner,
                        notarium_core::ports::CreateNoteAt {
                            note: sample_note_id(198),
                            destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                                base: Some(nested.folder_id.clone()),
                                suffix: suffix.into(),
                            },
                            slug: "profile-probe".into(),
                            class: DocClass::Profile,
                            carrier: "# Profile\n".into(),
                            folder_page: false,
                        },
                    ),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound),
            "Profile EnsureSuffix under write-locked subfolder must fail ResourceNotFound ({suffix})"
        );
    }
    store
        .set_folder_write_lock(ctx.clone(), locked_sub.folder_id.clone(), false)
        .await
        .unwrap();

    // Non-ASCII whitespace-only segment, existing NoteId collision in create_note_at,
    // and stale revision / reserved `index` slug in move_note_to must reject BEFORE
    // descending into EnsureSuffix so hidden nested projects are indistinguishable from absent.
    let visible_note_id = sample_note_id(199);
    store
        .create_note(
            nested_pin_all.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: visible_note_id.clone(),
                    parent: Some(nested.folder_id.clone()),
                    slug: "own-note-for-oracle-check".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Own\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    for suffix in ["secret-child", "no-such-child"] {
        let nbsp_err = store
            .ensure_folder_path(
                nested_pin_all.clone(),
                next_mutation(
                    scope,
                    owner,
                    notarium_core::ports::EnsureFolderPath {
                        base: Some(nested.folder_id.clone()),
                        path: format!("{suffix}/\u{00a0}"),
                    },
                ),
            )
            .await;
        assert_validation_err(&nbsp_err, ValidationReason::InvalidPathComponent);

        let collision_err = store
            .create_note_at(
                nested_pin_all.clone(),
                next_mutation(
                    scope,
                    owner,
                    notarium_core::ports::CreateNoteAt {
                        note: visible_note_id.clone(),
                        destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                            base: Some(nested.folder_id.clone()),
                            suffix: suffix.into(),
                        },
                        slug: "collide".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Collide\n".into(),
                        folder_page: false,
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                collision_err,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ),
            "create_note_at NoteId collision must fail RevisionConflict before descending ({suffix}): {collision_err:?}"
        );

        let stale_move_err = store
            .move_note_to(
                nested_pin_all.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    RevisionId::from_bytes([0xde; 16]),
                    notarium_core::ports::MoveNoteTo {
                        note: visible_note_id.clone(),
                        destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                            base: Some(nested.folder_id.clone()),
                            suffix: suffix.into(),
                        },
                        slug: "moved".into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                stale_move_err,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ),
            "move_note_to stale revision must fail RevisionConflict before descending ({suffix}): {stale_move_err:?}"
        );

        let index_move_err = store
            .move_note_to(
                nested_pin_all.clone(),
                next_mutation(
                    scope,
                    owner,
                    notarium_core::ports::MoveNoteTo {
                        note: visible_note_id.clone(),
                        destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                            base: Some(nested.folder_id.clone()),
                            suffix: suffix.into(),
                        },
                        slug: "index".into(),
                    },
                ),
            )
            .await;
        assert_validation_err(&index_move_err, ValidationReason::InvalidPathComponent);
    }

    // Folder subtree-content non-oracle: rename_folder invalid name / stale revision and
    // move_folder self-move must return identical errors on a folder holding a hidden nested
    // project (`locked_sub` contains `locked_secret`) and a clean folder (`ordinary_dir`).
    let locked_sub_rev = store
        .resolve_folder_path(
            ctx.clone(),
            Some(locked_sub.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap()
        .revision;
    for (label, target_folder, _target_rev) in [
        (
            "with hidden nested project",
            &locked_sub.folder_id,
            &locked_sub_rev,
        ),
        (
            "clean ordinary folder",
            &ordinary_dir.folder_id,
            &ordinary_dir_rev,
        ),
    ] {
        let empty_name = store
            .rename_folder(
                nested_pin_all.clone(),
                next_mutation(
                    scope,
                    owner,
                    RenameFolder {
                        folder: target_folder.clone(),
                        name: "".into(),
                    },
                ),
            )
            .await;
        assert_validation_err(&empty_name, ValidationReason::InvalidPathComponent);

        let self_move = store
            .move_folder(
                nested_pin_all.clone(),
                next_mutation(
                    scope,
                    owner,
                    MoveFolder {
                        folder: target_folder.clone(),
                        new_parent: Some(target_folder.clone()),
                    },
                ),
            )
            .await;
        assert_validation_err(&self_move, ValidationReason::InvalidState);

        let stale_rename = store
            .rename_folder(
                nested_pin_all.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    RevisionId::from_bytes([0xcd; 16]),
                    RenameFolder {
                        folder: target_folder.clone(),
                        name: "renamed-stale".into(),
                    },
                ),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                stale_rename,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ),
            "stale rename_folder must fail RevisionConflict before subtree scan ({label}): {stale_rename:?}"
        );
    }

    // `check_project_folder_cut` Phase-0 validation and non-project rejection:
    let cut_now = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert_eq!(
        store
            .check_project_folder_cut(
                ctx.clone(),
                ordinary_dir.folder_id.clone(),
                cut_now,
                cut_now,
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "check_project_folder_cut must reject ordinary non-project folder"
    );
    let reversed_cut = store
        .check_project_folder_cut(
            ctx.clone(),
            nested.folder_id.clone(),
            SpaceSeq::new(cut_now.get() + 1).unwrap(),
            cut_now,
        )
        .await;
    assert_validation_err(&reversed_cut, ValidationReason::CursorStale);

    // When the pinned project folder row itself changes after `from` (e.g. via
    // `rename_project`), `check_project_folder_cut` must report `CursorStale` for
    // `from < row.updated_seq` and succeed once `from >= row.updated_seq`.
    let nested_before_rename = get(store, ctx, &nested.folder_id).await;
    let rename_proj = next_mutation_rev(
        scope,
        owner,
        nested_before_rename.revision,
        notarium_core::ports::RenameProject {
            folder: nested.folder_id.clone(),
            project_slug: Some("nested-renamed-cut".into()),
            display_name: None,
        },
    );
    let renamed = store
        .rename_project(ctx.clone(), rename_proj)
        .await
        .unwrap();
    let renamed_seq = renamed.receipt().unwrap().seq();
    let stale_after_row_update = store
        .check_project_folder_cut(
            nested_pin_all.clone(),
            nested.folder_id.clone(),
            cut_now,
            renamed_seq,
        )
        .await;
    assert_validation_err(&stale_after_row_update, ValidationReason::CursorStale);
    store
        .check_project_folder_cut(
            nested_pin_all.clone(),
            nested.folder_id.clone(),
            renamed_seq,
            renamed_seq,
        )
        .await
        .expect("check_project_folder_cut must accept cut at updated project row seq");

    // `ReplayResource::Create` with mismatched command hash (`!hash_matches`) must NOT
    // probe `note_heads` / `revision_purge_fences`: both a hidden-project NoteId and a
    // nonexistent NoteId must return `IdempotencyKeyReused`.
    let hidden_note_id = sample_note_id(200);
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: hidden_note_id.clone(),
                    parent: Some(hidden_child.folder_id.clone()),
                    slug: "hidden-probe-target".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Secret\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let reused_key = next_mutation(
        scope,
        owner,
        CreateNote {
            folder_page: false,
            note: sample_note_id(201),
            parent: Some(nested.folder_id.clone()),
            slug: "seed-for-replay".into(),
            class: DocClass::UserDoc,
            carrier: "# Seed\n".into(),
        },
    );
    store
        .create_note(nested_pin_all.clone(), reused_key.clone())
        .await
        .unwrap();
    for probe_note in [hidden_note_id, sample_note_id(202)] {
        let mut mismatch = reused_key.clone();
        mismatch.input.note = probe_note;
        mismatch.input.slug = "different-slug".into();
        assert_eq!(
            store
                .create_note(nested_pin_all.clone(), mismatch)
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::IdempotencyKeyReused),
            "mismatched Create replay must return IdempotencyKeyReused without probing NoteId"
        );
    }

    // `move_note_to` must authorize the source note BEFORE planning the destination
    // so a hidden active note (encrypted or in another project) never discloses existence
    // via destination validation (`InvalidPathComponent`) or folder write locks (`SpaceReadOnly`).
    let locked_child = store
        .create_folder(folder(ctx, 190, Some(&nested.folder_id), "locked-sub"))
        .await
        .unwrap()
        .0;
    store
        .set_folder_write_lock(ctx.clone(), locked_child.folder_id.clone(), true)
        .await
        .unwrap();
    for suffix in [".notarium", "new-under-locked"] {
        let base = if suffix == ".notarium" {
            Some(nested.folder_id.clone())
        } else {
            Some(locked_child.folder_id.clone())
        };
        assert_eq!(
            store
                .move_note_to(
                    userdoc_only_nested.clone(),
                    next_mutation(
                        scope,
                        owner,
                        notarium_core::ports::MoveNoteTo {
                            note: sample_note_id(189),
                            destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                                base,
                                suffix: suffix.into(),
                            },
                            slug: "probe".into(),
                        },
                    ),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound),
            "move_note_to on hidden active note must fail ResourceNotFound before destination planning ({suffix})"
        );
    }

    // Multi-batch `project_aliases` pagination (> PROJECT_BATCH = 32 aliases sharing one slug):
    // 32 trashed projects + 1 active project on page 2 resolves unambiguously;
    // restoring a second active project on page 1 makes the alias ambiguous (`ResourceNotFound`).
    let mut alias_folders = Vec::new();
    for i in 0u8..33 {
        let (fref, frev, _) = store
            .create_folder(folder(
                ctx,
                200 + i,
                Some(&sibling.folder_id),
                &format!("batch-alias-{i:02}"),
            ))
            .await
            .unwrap();
        let marked = store
            .mark_project(
                ctx.clone(),
                mark(ctx, &fref.folder_id, frev, "shared-alias-slug"),
            )
            .await
            .unwrap();
        let renamed = store
            .rename_project(
                ctx.clone(),
                next_mutation_rev(
                    scope,
                    owner,
                    marked.value.revision,
                    RenameProject {
                        folder: fref.folder_id.clone(),
                        project_slug: Some(format!("batch-renamed-{i:02}")),
                        display_name: None,
                    },
                ),
            )
            .await
            .unwrap();
        alias_folders.push((fref, renamed.into_value().revision));
    }
    // Sort by folder_id so indices 0..32 occupy page 1 and index 32 lands on page 2.
    alias_folders.sort_by(|(a, _), (b, _)| a.folder_id.as_str().cmp(b.folder_id.as_str()));
    let active_epoch = store
        .read_space(&scope.space_id)
        .await
        .unwrap()
        .active_epoch;
    let mut trashed_rev_0 = None;
    for (idx, (fref, rev)) in alias_folders[..32].iter().enumerate() {
        let (trashed_rev, _) = store
            .set_folder_lifecycle(
                scope,
                active_epoch,
                &fref.folder_id,
                rev,
                Lifecycle::Trashed,
                owner,
                None,
            )
            .await
            .unwrap();
        if idx == 0 {
            trashed_rev_0 = Some(trashed_rev);
        }
    }
    let resolved_page2 = store
        .project_by_slug(ctx.clone(), "shared-alias-slug".into())
        .await
        .expect("page-2 live project alias must resolve across PROJECT_BATCH boundary");
    assert_eq!(resolved_page2.folder, alias_folders[32].0);
    // Restore one page-1 project so page 1 and page 2 each contain an active holder -> ambiguous.
    store
        .set_folder_lifecycle(
            scope,
            active_epoch,
            &alias_folders[0].0.folder_id,
            &trashed_rev_0.unwrap(),
            Lifecycle::Active,
            owner,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .project_by_slug(ctx.clone(), "shared-alias-slug".into())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "ambiguous project alias spanning page 1 and page 2 must fail ResourceNotFound"
    );

    // authorize_folder_subtree_write must enforce canonical_effect revocation.
    struct FlagLease(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl notarium_core::ports::RevocationLease for FlagLease {
        fn check(&self) -> Result<(), PortError> {
            if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                Ok(())
            } else {
                Err(DomainError::AccessDenied.into())
            }
        }
    }
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let cred_auth = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            ctx.auth().principal().clone(),
            ctx.auth().grant().clone(),
            ctx.auth().spaces().clone(),
            false,
        )
        .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
    );
    let cred_ctx =
        SpaceContext::new(cred_auth.clone(), ctx.scope().clone(), ctx.budget.clone()).unwrap();
    let account = notarium_core::ports::AccountContext::new(cred_auth, ctx.budget.clone());
    let revoked_guard = notarium_core::ports::AuthorityGuard::new(
        notarium_core::ports::Cancellation::default(),
        None,
        std::sync::Arc::new(FlagLease(std::sync::Arc::clone(&active))),
    );
    let revoked_ctx = cred_ctx
        .clone()
        .with_canonical_effect(&account, revoked_guard)
        .unwrap();
    active.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        store
            .authorize_folder_subtree_write(
                revoked_ctx.clone(),
                alias_folders[0].0.folder_id.clone(),
                notarium_core::ports::FolderWriteCheck::Replay,
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::AccessDenied),
        "authorize_folder_subtree_write must fail closed when canonical_effect is revoked"
    );
    let live_alias_rev = get(store, ctx, &alias_folders[0].0.folder_id)
        .await
        .revision;
    assert_ne!(
        live_alias_rev, alias_folders[0].1,
        "trash+restore must have advanced alias_folders[0] revision"
    );
    drop(revoked_ctx);

    // Mid-read revocation: a lease that passes the entry check and revokes
    // before the exit check must reject BOTH successful and error exits without
    // leaking the current revision.
    struct CountdownLease {
        remaining: std::sync::atomic::AtomicUsize,
        checks: std::sync::atomic::AtomicUsize,
    }
    impl notarium_core::ports::RevocationLease for CountdownLease {
        fn check(&self) -> Result<(), PortError> {
            self.checks
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let prev = self
                .remaining
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |n| Some(n.saturating_sub(1)),
                )
                .unwrap();
            if prev > 0 {
                Ok(())
            } else {
                Err(DomainError::AccessDenied.into())
            }
        }
    }
    let make_mid_revoked_ctx = || {
        let lease = std::sync::Arc::new(CountdownLease {
            remaining: std::sync::atomic::AtomicUsize::new(1),
            checks: std::sync::atomic::AtomicUsize::new(0),
        });
        let guard = notarium_core::ports::AuthorityGuard::new(
            notarium_core::ports::Cancellation::default(),
            None,
            std::sync::Arc::clone(&lease)
                as std::sync::Arc<dyn notarium_core::ports::RevocationLease>,
        );
        let fenced = cred_ctx
            .clone()
            .with_canonical_effect(&account, guard)
            .unwrap();
        (fenced, lease)
    };

    store
        .authorize_folder_subtree_write(
            cred_ctx.clone(),
            alias_folders[0].0.folder_id.clone(),
            notarium_core::ports::FolderWriteCheck::Live(live_alias_rev.clone()),
        )
        .await
        .expect("positive control authorize_folder_subtree_write must succeed on live revision");

    let (mid_sub_ok_ctx, mid_sub_ok_lease) = make_mid_revoked_ctx();
    assert_eq!(
        store
            .authorize_folder_subtree_write(
                mid_sub_ok_ctx,
                alias_folders[0].0.folder_id.clone(),
                notarium_core::ports::FolderWriteCheck::Live(live_alias_rev),
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::AccessDenied),
        "authorize_folder_subtree_write must recheck canonical_effect after successful Ok read tx"
    );
    assert_eq!(
        mid_sub_ok_lease
            .checks
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );

    let (mid_sub_ctx, mid_sub_lease) = make_mid_revoked_ctx();
    assert_eq!(
        store
            .authorize_folder_subtree_write(
                mid_sub_ctx,
                alias_folders[0].0.folder_id.clone(),
                notarium_core::ports::FolderWriteCheck::Live(alias_folders[0].1.clone()),
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::AccessDenied),
        "authorize_folder_subtree_write must not leak RevisionConflict after mid-read revocation"
    );
    assert_eq!(
        mid_sub_lease
            .checks
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );

    // 1. `mark_project` on a plain folder without child projects must return
    //    `contains_project == true` on both fresh commit and idempotent replay.
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let ensure_dir = |base: Option<FolderId>, path: &str| {
        let req = next_mutation(
            scope,
            owner,
            notarium_core::ports::EnsureFolderPath {
                base,
                path: path.into(),
            },
        );
        async move {
            store
                .ensure_folder_path(ctx.clone(), req)
                .await
                .unwrap()
                .folder
        }
    };
    let plain_mark_dir = ensure_dir(None, "plain-mark-contains-project").await;
    let plain_mark_snap = store
        .resolve_folder_path(
            ctx.clone(),
            Some(plain_mark_dir.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let mark_cmd = mark(
        ctx,
        &plain_mark_dir.folder_id,
        plain_mark_snap.revision,
        "plain-mark-cp",
    );
    let marked_fresh = store
        .mark_project(ctx.clone(), mark_cmd.clone())
        .await
        .unwrap();
    assert!(!marked_fresh.replayed);
    assert!(
        marked_fresh.value.contains_project,
        "mark_project must report contains_project == true on fresh commit"
    );
    let marked_replay = store.mark_project(ctx.clone(), mark_cmd).await.unwrap();
    assert!(marked_replay.replayed);
    assert!(
        marked_replay.value.contains_project,
        "mark_project replay must preserve contains_project == true"
    );

    // 2. Applied replay must propagate live `contains_project == true` when a
    //    descendant is marked as a nested project AFTER the original rename_folder
    //    committed with `contains_project == false`.
    let replay_parent_proj = ensure_dir(None, "replay-live-cp-proj").await;
    let replay_parent_snap = store
        .resolve_folder_path(
            ctx.clone(),
            Some(replay_parent_proj.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    store
        .mark_project(
            ctx.clone(),
            mark(
                ctx,
                &replay_parent_proj.folder_id,
                replay_parent_snap.revision,
                "replay-live-cp-proj",
            ),
        )
        .await
        .unwrap();
    let replay_box = ensure_dir(Some(replay_parent_proj.folder_id.clone()), "box-live-cp").await;
    let replay_child = ensure_dir(Some(replay_box.folder_id.clone()), "child-live-cp").await;
    let box_snap = store
        .resolve_folder_path(
            ctx.clone(),
            Some(replay_box.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let rename_live_cmd = next_mutation_rev(
        scope,
        owner,
        box_snap.revision,
        RenameFolder {
            folder: replay_box.folder_id.clone(),
            name: "box-live-cp-renamed".into(),
        },
    );
    let renamed_fresh = store
        .rename_folder(ctx.clone(), rename_live_cmd.clone())
        .await
        .unwrap();
    assert!(!renamed_fresh.replayed());
    assert!(
        !renamed_fresh.value().contains_project,
        "fresh rename before child mark must record contains_project == false"
    );
    let child_snap = store
        .resolve_folder_path(
            ctx.clone(),
            Some(replay_child.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    store
        .mark_project(
            ctx.clone(),
            mark(
                ctx,
                &replay_child.folder_id,
                child_snap.revision,
                "child-live-cp",
            ),
        )
        .await
        .unwrap();
    let renamed_replay_wide = store
        .rename_folder(ctx.clone(), rename_live_cmd.clone())
        .await
        .unwrap();
    assert!(renamed_replay_wide.replayed());
    assert!(
        renamed_replay_wide.value().contains_project,
        "applied replay must merge live subtree contains_project == true"
    );
    let parent_only_ctx = ctx
        .clone()
        .restrict_to_project(&replay_parent_proj)
        .unwrap();
    assert_eq!(
        store
            .rename_folder(parent_only_ctx.clone(), rename_live_cmd)
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "project-confined applied replay must fail closed when subtree now contains a nested project"
    );

    // 3. Historical `contains_project == true` stored in a completed folder receipt
    //    must NOT be disclosed on replay after the nested project moves out and
    //    caller access narrows to the parent project (`authorize_replayed_outcome`).
    let hist_box = ensure_dir(Some(replay_parent_proj.folder_id.clone()), "box-hist-cp").await;
    let hist_child = ensure_dir(Some(hist_box.folder_id.clone()), "child-hist-cp").await;
    let hist_child_snap = store
        .resolve_folder_path(
            ctx.clone(),
            Some(hist_child.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let hist_child_marked = store
        .mark_project(
            ctx.clone(),
            mark(
                ctx,
                &hist_child.folder_id,
                hist_child_snap.revision,
                "child-hist-cp",
            ),
        )
        .await
        .unwrap();
    let hist_box_snap = store
        .resolve_folder_path(ctx.clone(), Some(hist_box.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let rename_hist_cmd = next_mutation_rev(
        scope,
        owner,
        hist_box_snap.revision,
        RenameFolder {
            folder: hist_box.folder_id.clone(),
            name: "box-hist-cp-renamed".into(),
        },
    );
    let hist_fresh = store
        .rename_folder(ctx.clone(), rename_hist_cmd.clone())
        .await
        .unwrap();
    assert!(hist_fresh.value().contains_project);
    // Move the nested project out of `hist_box` to root so live subtree has no nested projects.
    store
        .move_folder(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                hist_child_marked.value.revision,
                MoveFolder {
                    folder: hist_child.folder_id.clone(),
                    new_parent: None,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .rename_folder(parent_only_ctx, rename_hist_cmd.clone())
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound),
        "project-confined replay must not disclose historical contains_project == true after child moves out"
    );
    let hist_wide_replay = store
        .rename_folder(ctx.clone(), rename_hist_cmd)
        .await
        .unwrap();
    assert!(hist_wide_replay.replayed());
    assert!(hist_wide_replay.value().contains_project);

    // CatalogPort::projects cursor must bind `after` into `scope` and reject
    // tampered or stale cursors with CursorStale.
    let first_page = store
        .projects(
            ctx.clone(),
            notarium_core::ports::ProjectVisibility::ActiveOnly,
            notarium_core::ports::ControlPageRequest::new(1, None).unwrap(),
        )
        .await
        .unwrap();
    let raw_cursor = first_page
        .continuation
        .clone()
        .expect("multiple active projects must emit continuation cursor");
    let mut parsed_cursor: serde_json::Value = serde_json::from_str(&raw_cursor).unwrap();
    parsed_cursor["after"] = serde_json::json!({ "Created": 999_999 });
    let tampered = serde_json::to_string(&parsed_cursor).unwrap();
    assert!(
        matches!(
            store
                .projects(
                    ctx.clone(),
                    notarium_core::ports::ProjectVisibility::ActiveOnly,
                    notarium_core::ports::ControlPageRequest::new(1, Some(tampered)).unwrap(),
                )
                .await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::CursorStale
        ),
        "tampering `after` in CatalogPort::projects cursor must fail CursorStale"
    );
}

#[tokio::test]
async fn restoring_trashed_ability_directory_enforces_skill_cap_on_both_drivers() {
    use notarium_canonical::changes::SyntheticNoteSpec;

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    for postgres in [false, true] {
        let temp = TempDataRoot::new("restore-ability-cap");
        let installation = sample_installation_id(95);
        let open_cfg = async || {
            if postgres {
                fixtures
                    .open_pg_s3_config(installation.clone(), &schema)
                    .await
            } else {
                CanonicalConfig::local_default(installation.clone(), temp.data_root())
            }
        };
        let (store, runtime) = CanonicalRuntime::open(open_cfg().await).await.unwrap();
        let owner = sample_principal_id(95);
        let (scope, root) = seed_default_space(
            &store,
            sample_space_id(95),
            sample_incarnation(95),
            owner.clone(),
        )
        .await;
        let epoch = store
            .read_space(&scope.space_id)
            .await
            .unwrap()
            .active_epoch;
        let proj_id = FolderId::from_bytes([0xD1; 16]);
        let dir_id = FolderId::from_bytes([0xD2; 16]);
        let (_, proj_rev, _) = store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: epoch,
                folder_id: proj_id.clone(),
                parent: Some(root.clone()),
                slug: "alpha".into(),
                display_name: "Alpha".into(),
                is_project: true,
                project_slug: Some("alpha".into()),
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let (_, dir_rev, _) = store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: epoch,
                folder_id: dir_id.clone(),
                parent: Some(proj_id.clone()),
                slug: "staging".into(),
                display_name: "staging".into(),
                is_project: false,
                project_slug: None,
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let cap = notarium_core::ports::MAX_ABILITIES_PER_FOLDER;
        let skills: Vec<SyntheticNoteSpec> = (0..=cap)
            .map(|i| {
                let mut b = [0u8; 16];
                b[0] = 0xD3;
                b[8..].copy_from_slice(&(i as u64 + 1).to_be_bytes());
                SyntheticNoteSpec {
                    note_id: NoteId::from_bytes(b),
                    parent_folder: Some(dir_id.clone()),
                    slug: format!("skill-{i:04}"),
                    title: format!("Skill {i:04}"),
                    doc_class: DocClass::Skill,
                    lifecycle: Lifecycle::Active,
                    carrier: format!("# Skill {i:04}\n"),
                    fields: std::collections::BTreeMap::new(),
                }
            })
            .collect();
        store
            .commit_synthetic_note_batch_for_test(&scope, epoch, &owner, skills)
            .await
            .unwrap();
        let (trashed_dir_rev, _) = store
            .set_folder_lifecycle(
                &scope,
                epoch,
                &dir_id,
                &dir_rev,
                Lifecycle::Trashed,
                &owner,
                None,
            )
            .await
            .unwrap();
        // Simulate a trashed `.abilities` folder carrying 513 active skills.
        if postgres {
            let mut pg = fixtures.open_raw_pg().await;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SET search_path TO \"{schema}\""
            )))
            .execute(&mut pg)
            .await
            .unwrap();
            sqlx::query(
                "UPDATE folder_heads SET slug = '.abilities', slug_fold = '.abilities' WHERE folder_id = $1",
            )
            .bind(dir_id.as_str())
            .execute(&mut pg)
            .await
            .unwrap();
        } else {
            let mut sq = temp.open_raw_sqlite().await;
            sqlx::query(
                "UPDATE folder_heads SET slug = '.abilities', slug_fold = '.abilities' WHERE folder_id = ?1",
            )
            .bind(dir_id.as_str())
            .execute(&mut sq)
            .await
            .unwrap();
        }

        let err = store
            .set_folder_lifecycle(
                &scope,
                epoch,
                &dir_id,
                &trashed_dir_rev,
                Lifecycle::Active,
                &owner,
                None,
            )
            .await
            .expect_err("restoring trashed .abilities with 513 active skills must fail");
        assert!(
            matches!(
                err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "pg={postgres}: expected BudgetExceeded on ability dir restore, got {err:?}"
        );

        // Also verify restoring a trashed project whose active `.abilities` child
        // holds 513 active skills rejects with BudgetExceeded.
        if postgres {
            let mut pg = fixtures.open_raw_pg().await;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SET search_path TO \"{schema}\""
            )))
            .execute(&mut pg)
            .await
            .unwrap();
            sqlx::query("UPDATE folder_heads SET lifecycle_state = 'active' WHERE folder_id = $1")
                .bind(dir_id.as_str())
                .execute(&mut pg)
                .await
                .unwrap();
            sqlx::query("UPDATE folder_heads SET lifecycle_state = 'trashed' WHERE folder_id = $1")
                .bind(proj_id.as_str())
                .execute(&mut pg)
                .await
                .unwrap();
        } else {
            let mut sq = temp.open_raw_sqlite().await;
            sqlx::query("UPDATE folder_heads SET lifecycle_state = 'active' WHERE folder_id = ?1")
                .bind(dir_id.as_str())
                .execute(&mut sq)
                .await
                .unwrap();
            sqlx::query("UPDATE folder_heads SET lifecycle_state = 'trashed' WHERE folder_id = ?1")
                .bind(proj_id.as_str())
                .execute(&mut sq)
                .await
                .unwrap();
        }

        let err = store
            .set_folder_lifecycle(
                &scope,
                epoch,
                &proj_id,
                &proj_rev,
                Lifecycle::Active,
                &owner,
                None,
            )
            .await
            .expect_err("restoring trashed project with 513 active skills in .abilities must fail");
        assert!(
            matches!(
                err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "pg={postgres}: expected BudgetExceeded on project restore, got {err:?}"
        );
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}
