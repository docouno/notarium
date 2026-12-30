//! Ability identity follows the exact owner across moves, even when the
//! containing Space and the selected project share a root folder.
use super::{
    project_tree::{ProjectTree, mutation},
    *,
};
use notarium_core::{
    classes::DocClass,
    model::{FolderRef, Lifecycle, NoteRef},
};

#[tokio::test]
async fn sqlite_project_abilities() {
    check(false).await;
}

#[tokio::test]
async fn postgres_project_abilities() {
    check(true).await;
}

async fn check(pg: bool) {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    let fixture = Box::pin(RuntimeFixture::open_named(pg, "project_abilities")).await;
    let ctx = fixture.personal_scope().await;
    let slug = fixture
        .canonical
        .read_space(&ctx.scope().space_id)
        .await
        .unwrap()
        .slug;
    let space = json!({"kind":"space", "space":slug});
    // An existing Space skill must retain its scope when the root is marked.
    let shared = create(&fixture, 1, skill_args(&space, "Space")).await;
    let tree = Box::pin(ProjectTree::create(&fixture.canonical, &ctx)).await;
    // A conflicting Space precondition must roll back even the newly
    // materialized root-project directory.
    let mut wrong = daily_role(&ctx, &tree.root);
    wrong.preconditions.ability_scope = Some(AbilityScope::Space(tree.root.space_id.clone()));
    assert!(matches!(
        fixture.canonical.create_note_at(ctx.clone(), wrong).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(
        fixture
            .canonical
            .resolve_folder_path(
                ctx.clone(),
                Some(tree.root.folder_id.clone()),
                ".project-abilities".into()
            )
            .await
            .unwrap()
            .is_none()
    );
    reject_scope_transfer(&fixture.canonical, &ctx, ".abilities", ".project-abilities").await;
    let role = create(&fixture, 2, role_args(&space, "Space")).await;
    let root = json!({"kind":"project", "project":slug});
    let home = create(&fixture, 3, role_args(&root, "Root")).await;
    reject_scope_transfer(&fixture.canonical, &ctx, ".project-abilities", ".abilities").await;
    let root_skill = create(&fixture, 4, skill_args(&root, "Root")).await;
    assert_ne!(root_skill["noteId"], shared["noteId"]);
    assert_ne!(home["noteId"], role["noteId"]);
    assert_eq!(home["scope"]["projectId"], json!(tree.root.folder_id));

    let team_handle = format!("{slug}/team");
    let docs_handle = format!("{slug}/team-docs");
    let team = json!({"kind":"project", "project":team_handle});
    let docs = json!({"kind":"project", "project":docs_handle});
    create(&fixture, 5, skill_args(&team, "Team")).await;
    create(&fixture, 6, role_args(&team, "Team")).await;
    let docs_skill = create(&fixture, 7, skill_args(&docs, "Docs")).await;
    let docs_role = create(&fixture, 8, role_args(&docs, "Docs")).await;
    tree.archive_team(&fixture.canonical, &ctx, true).await;

    for (key, selector, label) in [
        (10, json!({"space":slug}), "Space"),
        (11, json!({"project":slug}), "Root"),
        (12, json!({"project":format!("{slug}/home")}), "Root"),
        (13, json!({"project":team_handle}), "Team"),
        (14, json!({"project":docs_handle}), "Docs"),
    ] {
        let mut args = selector;
        args["role"] = json!("local-author");
        let active = call(&fixture, &fixture.human, key, "use_role", args)
            .await
            .unwrap()
            .structured_content;
        assert_eq!(active["instructions"], format!("{label} role"));
        // The root role was created before the same-name project skill.
        let expected = if label == "Root" { "Space" } else { label };
        assert_eq!(
            active["skills"][0]["instructions"],
            format!("{expected} skill")
        );
    }
    let root_use = call(
        &fixture,
        &fixture.human,
        15,
        "use_skill",
        json!({
            "skill":"local-guide", "project":slug
        }),
    )
    .await
    .unwrap();
    assert_eq!(root_use.structured_content["instructions"], "Root skill");

    Box::pin(check_catalog(&fixture, &ctx, &tree, &slug, &shared)).await;
    Box::pin(check_keeper(
        &fixture,
        &ctx,
        &tree.root,
        &shared,
        &root_skill,
    ))
    .await;
    Box::pin(check_same_id(&fixture, &ctx, &tree, &docs_handle)).await;
    Box::pin(check_move(
        &fixture,
        &ctx,
        &tree,
        &docs,
        &docs_skill,
        &docs_role,
    ))
    .await;
    fixture.close().await;
}

async fn check_same_id(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    handle: &str,
) {
    use notarium_core::ports::ScheduleAbilitySelection;
    let instance = create(fixture,70,json!({
        "kind":"skill","scope":{"kind":"instance"},"name":"instance-check","instructions":"Instance guide"
    })).await;
    let note = NoteId::parse(instance["noteId"].as_str().unwrap()).unwrap();
    let role = NoteId::from_bytes([71; 16]);
    for (id, folder, slug, body) in [
        (
            note.clone(),
            &tree.team,
            "team-check",
            "---\nkind: skill\nname: team-check\n---\nTeam guide\n".to_string(),
        ),
        (
            role.clone(),
            &tree.docs,
            "docs-check",
            format!("---\nkind: role\nname: docs-check\nskills:\n  - {note}\n---\nDocs author\n"),
        ),
    ] {
        let mut request = mutation(
            ctx,
            CreateNoteAt {
                note: id,
                destination: NoteDestination::EnsureSuffix {
                    base: Some(folder.folder_id.clone()),
                    suffix: ".abilities".into(),
                },
                slug: slug.into(),
                class: DocClass::Skill,
                carrier: body,
                folder_page: false,
            },
        );
        request.preconditions.ability_scope = Some(AbilityScope::Project(folder.clone()));
        fixture
            .canonical
            .create_note_at(ctx.clone(), request)
            .await
            .unwrap();
    }
    let authored = create(
        fixture,
        79,
        json!({
            "kind":"role", "scope":{"kind":"project","project":handle},
            "name":"docs-authored", "instructions":"Docs role", "skills":[note]
        }),
    )
    .await;
    let active = call(
        fixture,
        &fixture.human,
        80,
        "use_role",
        json!({"role":authored["ref"],"project":handle}),
    )
    .await
    .unwrap();
    assert_eq!(
        active.structured_content["skills"][0]["instructions"],
        "Instance guide"
    );
    let narrow = AccountContext::new(
        ctx.auth().restrict_to_project(&tree.docs).unwrap(),
        budget(),
    );
    for (key, account) in [(72, &fixture.human), (73, &narrow)] {
        for (offset, tool, field) in [(3, "get_ability", "ref"), (5, "use_skill", "skill")] {
            let direct = call(
                fixture,
                account,
                key + offset,
                tool,
                json!({"project":handle,(field):note}),
            )
            .await
            .unwrap();
            assert_eq!(direct.structured_content["instructions"], "Instance guide");
        }
        let result = call(
            fixture,
            account,
            key,
            "use_role",
            json!({"project":handle,"role":"docs-check"}),
        )
        .await
        .unwrap();
        assert_eq!(
            result.structured_content["skills"][0]["instructions"],
            "Instance guide"
        );
    }
    let team = AbilityIdentity::Note {
        note: NoteRef {
            space_id: tree.team.space_id.clone(),
            note_id: note.clone(),
        },
    };
    for muted in [false, true] {
        if muted {
            call(
                fixture,
                &fixture.human,
                74,
                "edit_ability",
                json!({"ref":team.mute_key(),"muted":true}),
            )
            .await
            .unwrap();
        }
        let approval = fixture
            .control
            .schedule_ability_candidate(
                fixture.human.clone(),
                ScheduleAbilitySelection {
                    space: tree.docs.space_id.clone(),
                    project: Some(tree.docs.clone()),
                    role: AbilityIdentity::Note {
                        note: NoteRef {
                            space_id: tree.docs.space_id.clone(),
                            note_id: role.clone(),
                        },
                    },
                },
            )
            .await
            .unwrap();
        assert_eq!(approval.approved_skills.len(), 1);
        assert_eq!(approval.approved_skills[0].identity, identity(&instance));
    }
    let store = &fixture.canonical;
    let dir = store
        .resolve_folder_path(
            ctx.clone(),
            Some(tree.team.folder_id.clone()),
            ".abilities".into(),
        )
        .await
        .unwrap()
        .unwrap()
        .reference;
    let base = Some(tree.docs.folder_id.clone());
    store
        .ensure_folder_path(
            ctx.clone(),
            mutation(
                ctx,
                EnsureFolderPath {
                    base: base.clone(),
                    path: "Sub".into(),
                },
            ),
        )
        .await
        .unwrap();
    let sub = store
        .resolve_folder_path(ctx.clone(), base, "Sub".into())
        .await
        .unwrap()
        .unwrap()
        .reference;
    let relocate = async |parent| {
        let request = MoveFolder {
            folder: dir.folder_id.clone(),
            new_parent: Some(parent),
        };
        store
            .move_folder(
                ctx.clone(),
                super::project_tree::change(store, ctx, &dir, request).await,
            )
            .await
            .unwrap();
    };
    relocate(sub.folder_id).await;
    let result = call(
        fixture,
        &fixture.human,
        81,
        "use_skill",
        json!({"project":handle,"skill":note}),
    )
    .await
    .unwrap();
    assert_eq!(result.structured_content["instructions"], "Instance guide");
    relocate(tree.team.folder_id.clone()).await;
}

fn skill_args(scope: &Value, label: &str) -> Value {
    json!({
        "kind":"skill", "scope":scope, "name":"local-guide",
        "instructions":format!("{label} skill")
    })
}

fn role_args(scope: &Value, label: &str) -> Value {
    json!({
        "kind":"role", "scope":scope, "name":"local-author",
        "instructions":format!("{label} role"), "skills":["local-guide"]
    })
}

async fn create(fixture: &RuntimeFixture, key: u8, args: Value) -> Value {
    call(fixture, &fixture.human, key, "create_ability", args)
        .await
        .unwrap()
        .structured_content
}

fn identity(created: &Value) -> AbilityIdentity {
    AbilityIdentity::parse_mute_key(created["ref"].as_str().unwrap()).unwrap()
}

async fn check_catalog(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    slug: &str,
    shared: &Value,
) {
    let catalog = &fixture.canonical;
    let all: Vec<_> = tree
        .projects()
        .into_iter()
        .map(|p| p.folder_id.clone())
        .collect();
    let listed = catalog
        .list_project_abilities(ctx.clone(), all.clone())
        .await
        .unwrap();
    assert_eq!(listed.len(), 6);
    for project in [&tree.root, &tree.team, &tree.docs] {
        let pinned = ctx.clone().restrict_to_project(project).unwrap();
        let scoped = catalog
            .list_project_abilities(pinned.clone(), all.clone())
            .await
            .unwrap();
        assert_eq!(scoped.len(), 2);
        let direct = catalog
            .list_space_abilities(pinned.clone(), Some(project.folder_id.clone()))
            .await
            .unwrap();
        assert_eq!(direct.len(), 2);
        assert!(
            scoped
                .iter()
                .chain(&direct)
                .all(|item| item.reference.scope == AbilityScope::Project(project.clone()))
        );
        assert!(
            catalog
                .list_space_abilities(pinned, None)
                .await
                .unwrap()
                .is_empty()
        );
    }
    // Page through authoring across all scopes, including the archived Team.
    let mut args =
        json!({"view":"authoring", "space":slug, "kind":"skill", "q":"local-guide", "limit":1});
    let mut seen = BTreeSet::new();
    for key in 20..24 {
        let page = call(fixture, &fixture.human, key, "list_abilities", args.clone())
            .await
            .unwrap()
            .structured_content;
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert!(seen.insert(identity(&items[0])));
        assert_eq!(page["nextCursor"].is_string(), key < 23);
        args["cursor"] = page["nextCursor"].clone();
    }
    assert!(seen.contains(&identity(shared)));

    let root_only = AccountContext::new(
        ctx.auth().restrict_to_project(&tree.root).unwrap(),
        budget(),
    );
    let active = call(
        fixture,
        &root_only,
        24,
        "use_role",
        json!({"role":"local-author", "project":slug}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(active["instructions"], "Root role");
    // The pinned root can run the role, but cannot load its Space attachment.
    assert_eq!(active["skills"], json!([]));
    call(
        fixture,
        &fixture.human,
        25,
        "edit_ability",
        json!({"ref":shared["ref"], "muted":true}),
    )
    .await
    .unwrap();
    assert!(
        fixture
            .control
            .list_ability_mutes(fixture.human.clone())
            .await
            .unwrap()
            .contains(&identity(shared))
    );
    assert!(
        fixture
            .control
            .list_ability_mutes(root_only.clone())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        call(
            fixture,
            &root_only,
            26,
            "create_ability",
            skill_args(&json!({"kind":"space", "space":slug}), "Blocked")
        )
        .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    call(
        fixture,
        &fixture.human,
        27,
        "edit_ability",
        json!({"ref":shared["ref"], "muted":false}),
    )
    .await
    .unwrap();
}

async fn reject_scope_transfer(store: &CanonicalStore, ctx: &SpaceContext, from: &str, to: &str) {
    let source = store
        .resolve_folder_path(ctx.clone(), None, from.into())
        .await
        .unwrap()
        .unwrap();
    let rename = mutation(
        ctx,
        RenameFolder {
            folder: source.reference.folder_id.clone(),
            name: to.into(),
        },
    );
    let invalid = |result: Result<_, PortError>| {
        assert!(
            matches!(result, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic })) if diagnostic.reason == notarium_core::error::ValidationReason::InvalidState)
        );
    };
    invalid(store.rename_folder(ctx.clone(), rename).await);
    let unchanged = store
        .resolve_folder_path(ctx.clone(), None, from.into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.revision, source.revision);
    if let Some(other) = store
        .resolve_folder_path(ctx.clone(), None, to.into())
        .await
        .unwrap()
    {
        for (index, (src, dst)) in [(&source, &other), (&other, &source)]
            .into_iter()
            .enumerate()
        {
            let path = format!("{}/child-{index}", src.path);
            let child = store
                .ensure_folder_path(
                    ctx.clone(),
                    mutation(
                        ctx,
                        EnsureFolderPath {
                            base: None,
                            path: path.clone(),
                        },
                    ),
                )
                .await
                .unwrap()
                .folder;
            let mv = mutation(
                ctx,
                MoveFolder {
                    folder: child.folder_id.clone(),
                    new_parent: Some(dst.reference.folder_id.clone()),
                },
            );
            invalid(store.move_folder(ctx.clone(), mv).await);
            assert_eq!(
                store
                    .resolve_folder_path(ctx.clone(), None, path)
                    .await
                    .unwrap()
                    .unwrap()
                    .reference,
                child
            );
        }
    }
}

fn daily_role(ctx: &SpaceContext, root: &FolderRef) -> Mutation<CreateNoteAt> {
    // A handwritten slug link must resolve again during the atomic schedule
    // check. A stored note link would skip shadowing altogether.
    let mut request = mutation(
        ctx,
        CreateNoteAt {
            note: NoteId::from_bytes([61; 16]),
            destination: NoteDestination::EnsureSuffix {
                base: Some(root.folder_id.clone()),
                suffix: ".project-abilities".into(),
            },
            slug: "daily-author".into(),
            class: DocClass::Skill,
            carrier:
                "---\nkind: role\nname: daily-author\nskills:\n  - local-guide\n---\nDaily role\n"
                    .into(),
            folder_page: false,
        },
    );
    request.preconditions.ability_scope = Some(AbilityScope::Project(root.clone()));
    request
}

async fn check_keeper(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    root: &FolderRef,
    shared: &Value,
    home: &Value,
) {
    let request = daily_role(ctx, root);
    let note = NoteRef {
        space_id: root.space_id.clone(),
        note_id: request.input.note.clone(),
    };
    let store = &fixture.canonical;
    store.create_note_at(ctx.clone(), request).await.unwrap();
    let role = store
        .ability_summary(
            fixture.human.clone(),
            AbilityIdentity::Note { note: note.clone() },
        )
        .await
        .unwrap();
    assert_eq!(
        role.skill_links,
        vec![AbilitySkillLink::Slug("local-guide".into())]
    );
    for (skill, expected) in [(home, true), (shared, false)] {
        let current = store
            .ability_summary(fixture.human.clone(), identity(skill))
            .await
            .unwrap();
        let keeper = ctx
            .auth()
            .for_keeper(
                AgentRunId::from_bytes([62; 16]),
                root.space_id.clone(),
                Some(root.folder_id.clone()),
                BTreeSet::from([note.clone(), current.reference.note_ref().unwrap().clone()]),
            )
            .unwrap();
        let pin = store
            .pin_schedule_abilities_checked(
                AccountContext::new(keeper, budget()),
                vec![role.reference.clone(), current.reference],
                BTreeSet::new(),
            )
            .await
            .unwrap();
        let (ready, mut lease) = match pin {
            ScheduleAbilityPin::Ready(lease) => (true, lease),
            ScheduleAbilityPin::Mismatched(lease) => (false, lease),
            ScheduleAbilityPin::ProjectUnavailable(_) => panic!("marked root must be available"),
        };
        lease.close().await.unwrap();
        assert_eq!(ready, expected);
    }
}

async fn check_move(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    target: &Value,
    skill: &Value,
    role: &Value,
) {
    let store = &fixture.canonical;
    let human = &fixture.human;
    let mute = json!({"ref":role["ref"], "muted":true});
    call(fixture, human, 30, "edit_ability", mute.clone())
        .await
        .unwrap();
    let docs_handle = target["project"].as_str().unwrap();
    // Muting Docs must never reveal the matching Team or root-project role.
    let fallback = call(
        fixture,
        human,
        31,
        "use_role",
        json!({
            "role":"local-author", "project":docs_handle
        }),
    )
    .await
    .unwrap();
    assert_eq!(fallback.structured_content["instructions"], "Space role");

    let edit = json!({"ref":skill["ref"], "instructions":"Changed"});
    let rename = json!({"ref":skill["ref"], "name":"renamed-guide"});
    let edited = call(fixture, human, 32, "edit_ability", edit.clone())
        .await
        .unwrap();
    let renamed = call(fixture, human, 33, "edit_ability", rename.clone())
        .await
        .unwrap();
    tree.move_docs(store, ctx).await;
    let docs_only = AccountContext::new(
        ctx.auth().restrict_to_project(&tree.docs).unwrap(),
        budget(),
    );
    let active = call(
        fixture,
        &docs_only,
        36,
        "use_skill",
        json!({"skill":"renamed-guide", "project":docs_handle}),
    )
    .await
    .unwrap();
    assert_eq!(active.structured_content["instructions"], "Changed");
    assert!(matches!(
        call(
            fixture,
            &docs_only,
            37,
            "use_role",
            json!({"role":"local-author", "project":docs_handle}),
        )
        .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    for (key, args, expected) in [(32, &edit, edited), (33, &rename, renamed)] {
        let replay = call(fixture, human, key, "edit_ability", args.clone())
            .await
            .unwrap();
        assert_eq!(replay.structured_content, expected.structured_content);
    }
    let current = store
        .ability_summary(human.clone(), identity(skill))
        .await
        .unwrap()
        .reference;
    assert_eq!(current.scope, AbilityScope::Project(tree.docs.clone()));

    // Neither endpoint alone is sufficient. The Team directory exists and
    // the other Docs directory would be created as part of this move.
    for (destination, expected) in [
        (&tree.team, &tree.team),
        (&tree.team, &tree.docs),
        (&tree.duplicate, &tree.docs),
    ] {
        let mut request = mutation(
            ctx,
            MoveNoteTo {
                note: current.note_ref().unwrap().note_id.clone(),
                destination: NoteDestination::EnsureSuffix {
                    base: Some(destination.folder_id.clone()),
                    suffix: ".abilities".into(),
                },
                slug: "moved-guide".into(),
            },
        );
        request.preconditions.revision = Some(current.revision.clone());
        request.preconditions.ability_scope = Some(AbilityScope::Project(expected.clone()));
        assert!(matches!(
            store.move_note_to(ctx.clone(), request).await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
    }
    assert!(
        store
            .resolve_folder_path(
                ctx.clone(),
                Some(tree.duplicate.folder_id.clone()),
                ".abilities".into(),
            )
            .await
            .unwrap()
            .is_none()
    );

    // Exercise the canonical receipt directly. Dropping the scope changes
    // the command fingerprint even when the caller reuses the same hash.
    let mut extra = skill_args(target, "Temporary");
    extra["name"] = json!("temporary-guide");
    let temporary = create(fixture, 35, extra).await;
    let mut trash = mutation(
        ctx,
        DeleteNote {
            note: NoteId::parse(temporary["noteId"].as_str().unwrap()).unwrap(),
            disposition: DeleteDisposition::Trash,
        },
    );
    trash.preconditions.revision =
        Some(RevisionId::parse(temporary["versionToken"].as_str().unwrap()).unwrap());
    trash.preconditions.ability_scope = Some(current.scope.clone());
    let committed = store.delete_note(ctx.clone(), trash.clone()).await.unwrap();
    let replay = store.delete_note(ctx.clone(), trash.clone()).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.receipt, committed.receipt);
    let mut unscoped = trash.clone();
    unscoped.preconditions.ability_scope = None;
    assert!(matches!(
        store.delete_note(ctx.clone(), unscoped).await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));

    // Pause after the MCP plan. Moving only the directory changes ownership
    // without advancing the note revision. The writer must refuse the delete.
    let folder = store
        .resolve_folder_path(
            ctx.clone(),
            Some(tree.docs.folder_id.clone()),
            ".abilities".into(),
        )
        .await
        .unwrap()
        .unwrap();
    let destination_only = AccountContext::new(
        ctx.auth().restrict_to_project(&tree.duplicate).unwrap(),
        budget(),
    );
    let filter = fixture
        .control_plane
        .ability_mute_filter(destination_only.clone())
        .await
        .unwrap();
    assert!(
        !fixture
            .control
            .list_ability_mutes(destination_only.clone())
            .await
            .unwrap()
            .contains(&identity(role))
    );
    let (entered, resume) = fixture.projections.pause_note_delete();
    let change_owner = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), entered)
            .await
            .unwrap()
            .unwrap();
        store
            .move_folder(
                ctx.clone(),
                mutation(
                    ctx,
                    MoveFolder {
                        folder: folder.reference.folder_id,
                        new_parent: Some(tree.duplicate.folder_id.clone()),
                    },
                ),
            )
            .await
            .unwrap();
        resume.send(()).unwrap();
    };
    let delete = call(
        fixture,
        human,
        34,
        "delete_ability",
        json!({"ref":skill["ref"]}),
    );
    let (result, ()) = tokio::join!(delete, change_owner);
    assert!(matches!(
        result,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let moved = store
        .ability_summary(human.clone(), identity(skill))
        .await
        .unwrap()
        .reference;
    assert_eq!(moved.scope, AbilityScope::Project(tree.duplicate.clone()));
    assert_eq!(moved.revision, current.revision);
    assert!(matches!(
        store.delete_note(ctx.clone(), trash).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    for (key, tool, args) in [
        (7, "create_ability", skill_args(target, "Docs")),
        (30, "edit_ability", mute),
        (32, "edit_ability", edit),
        (33, "edit_ability", rename),
    ] {
        let replay = call(fixture, human, key, tool, args).await;
        assert!(
            matches!(
                replay,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "stale scope for {tool}/{key}: {:?}",
            replay.err()
        );
    }

    // A destination-only author loses historical access to the pre-move
    // source after the edit, but must still be able to recover the receipt.
    let admitted = store
        .ability_summary(destination_only.clone(), identity(role))
        .await
        .unwrap();
    assert!(filter.is_muted(&admitted.reference));
    let in_destination = json!({"ref":skill["ref"], "instructions":"Changed in destination"});
    let edit_here = || {
        call(
            fixture,
            &destination_only,
            43,
            "edit_ability",
            in_destination.clone(),
        )
    };
    let committed = edit_here().await.unwrap();
    let repeated = edit_here().await.unwrap();
    assert_eq!(repeated.structured_content, committed.structured_content);

    // Unscoped `use_skill` under a project-pinned ExternalMcp grant MUST retain
    // `grant.project_root` across slug (shadowing a same-named Instance skill),
    // `note:` ref, and bare `NoteId` lookups, while still allowing explicit
    // cross-Space `note:<instance>:<id>` and bare `<instance_id>` references.
    let instance_shadow = create(
        fixture,
        71,
        json!({
            "kind": "skill",
            "scope": {"kind": "instance"},
            "name": "renamed-guide",
            "instructions": "Instance shadow"
        }),
    )
    .await;
    for (req_key, selector) in [
        (44, json!("renamed-guide")),
        (45, skill["ref"].clone()),
        (46, skill["noteId"].clone()),
    ] {
        let activated = call(
            fixture,
            &destination_only,
            req_key,
            "use_skill",
            json!({"skill": selector}),
        )
        .await
        .unwrap();
        assert_eq!(
            activated.structured_content["instructions"], "Changed in destination",
            "unscoped use_skill({selector}) under project-pinned ExternalMcp must resolve pinned project skill"
        );
    }
    for (req_key, selector) in [
        (55, instance_shadow["ref"].clone()),
        (56, instance_shadow["noteId"].clone()),
    ] {
        let fetched = call(
            fixture,
            &destination_only,
            req_key,
            "get_ability",
            json!({"ref": selector}),
        )
        .await
        .unwrap();
        assert_eq!(
            fetched.structured_content["instructions"], "Instance shadow",
            "project-pinned ExternalMcp get_ability({selector}) must still resolve explicit Instance ref"
        );
        let used = call(
            fixture,
            &destination_only,
            req_key + 2,
            "use_skill",
            json!({"skill": selector}),
        )
        .await
        .unwrap();
        assert_eq!(
            used.structured_content["instructions"], "Instance shadow",
            "project-pinned ExternalMcp use_skill({selector}) must still resolve explicit Instance ref"
        );
    }

    // Unscoped `list_notes`, `search`, and `recall` under the same project-pinned
    // ExternalMcp grant (`destination_only`) must resolve the pinned project via the
    // shared default Space/project-pin SSOT rather than silently returning empty.
    let pinned_probe_note = NoteId::from_bytes([0xE3, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    store
        .create_note(
            ctx.clone(),
            mutation(
                ctx,
                CreateNote {
                    folder_page: false,
                    note: pinned_probe_note.clone(),
                    parent: Some(tree.duplicate.folder_id.clone()),
                    slug: "pinned-read-probe".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Pinned Read Probe\n\npinnedreadprobeunique\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    fixture.projections.install(engine::ProjectionFixture {
        view_owner: NoteRef {
            space_id: ctx.scope().space_id.clone(),
            note_id: pinned_probe_note.clone(),
        },
        notes: vec![pinned_probe_note.clone()],
    });
    let listed_notes = call(fixture, &destination_only, 47, "list_notes", json!({}))
        .await
        .unwrap();
    assert!(
        listed_notes.structured_content["items"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|it| it["noteId"] == json!(pinned_probe_note))),
        "unscoped list_notes under project-pinned ExternalMcp must return pinned project notes, got {:?}",
        listed_notes.structured_content
    );
    let searched = call(
        fixture,
        &destination_only,
        48,
        "search",
        json!({"query": "pinnedreadprobeunique"}),
    )
    .await
    .unwrap();
    assert!(
        searched.structured_content["results"]
            .as_array()
            .is_some_and(|hits| hits.iter().any(|h| h["noteId"] == json!(pinned_probe_note))),
        "unscoped search under project-pinned ExternalMcp must return pinned project hits, got {:?}",
        searched.structured_content
    );
    let recalled = call(
        fixture,
        &destination_only,
        49,
        "recall",
        json!({"query": "pinnedreadprobeunique"}),
    )
    .await
    .unwrap();
    assert!(
        recalled.structured_content["sources"]
            .as_array()
            .is_some_and(|srcs| srcs.iter().any(|s| s["noteId"] == json!(pinned_probe_note))),
        "unscoped recall under project-pinned ExternalMcp must return pinned project sources, got {:?}",
        recalled.structured_content
    );

    // Multi-space ExternalMcp PAT where Personal Space has a `project_root` pin
    // and a second Shared Space is Space-wide: unscoped explicit `note:<shared>:<id>`
    // and bare `<id>` lookups in `get_ability` / `use_skill` must resolve the Shared
    // Space ability without being blocked by Personal Space's implicit default pin.
    let shared_space_card = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(fixture, human, 72).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xE3, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                    kind: notarium_core::auth::SpaceKind::Shared,
                    name: "Multi Space Ability Target".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let refreshed_human = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    let shared_skill = call(
        fixture,
        &refreshed_human,
        73,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "space", "space": shared_space_card.slug},
            "name": "shared-cross-space-skill",
            "instructions": "Shared space skill instructions"
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let mut multi_spaces = refreshed_human.auth().spaces().clone();
    if let Some(grant) = multi_spaces.get_mut(&ctx.scope().space_id) {
        grant.project_root = Some(tree.duplicate.folder_id.clone());
    }
    let multi_pat = AccountContext::new(
        refreshed_human.auth().for_pat(multi_spaces).unwrap(),
        budget(),
    );
    for (req_key, selector) in [
        (50, shared_skill["ref"].clone()),
        (51, shared_skill["noteId"].clone()),
    ] {
        let fetched = call(
            fixture,
            &multi_pat,
            req_key,
            "get_ability",
            json!({"ref": selector}),
        )
        .await
        .unwrap();
        assert_eq!(
            fetched.structured_content["instructions"], "Shared space skill instructions",
            "multi-space ExternalMcp get_ability({selector}) must resolve other Space ability"
        );
        let used = call(
            fixture,
            &multi_pat,
            req_key + 2,
            "use_skill",
            json!({"skill": selector}),
        )
        .await
        .unwrap();
        assert_eq!(
            used.structured_content["instructions"], "Shared space skill instructions",
            "multi-space ExternalMcp use_skill({selector}) must resolve other Space ability"
        );
    }
    // Explicit `note:` and bare `NoteId` also resolve the pinned Personal project skill,
    // while an unscoped bare slug falls through to Instance when Personal Space is
    // project-pinned alongside another granted Space (no unambiguous default Space).
    for (req_key, selector) in [(59, skill["ref"].clone()), (60, skill["noteId"].clone())] {
        let used = call(
            fixture,
            &multi_pat,
            req_key,
            "use_skill",
            json!({"skill": selector}),
        )
        .await
        .unwrap();
        assert_eq!(
            used.structured_content["instructions"], "Changed in destination",
            "multi-space ExternalMcp use_skill({selector}) must resolve Personal pinned project skill by id"
        );
    }
    let unscoped_slug = call(
        fixture,
        &multi_pat,
        54,
        "use_skill",
        json!({"skill": "renamed-guide"}),
    )
    .await
    .unwrap();
    assert_eq!(
        unscoped_slug.structured_content["instructions"], "Instance shadow",
        "multi-space ExternalMcp without Space-wide Personal grant has no implicit default Space for bare slugs"
    );

    // Neither the project row nor its ability folder changes when an
    // ancestor is trashed. All three catalog paths must notice the change.
    let epoch = store
        .read_space(&ctx.scope().space_id)
        .await
        .unwrap()
        .active_epoch;
    let ancestor = store
        .project(ctx.clone(), tree.other.clone())
        .await
        .unwrap();
    store
        .set_folder_lifecycle(
            ctx.scope(),
            epoch,
            &tree.other.folder_id,
            &ancestor.revision,
            Lifecycle::Trashed,
            ctx.auth().principal(),
            None,
        )
        .await
        .unwrap();
    let hidden = tree.duplicate.folder_id.clone();
    assert!(matches!(
        store
            .list_space_abilities(ctx.clone(), Some(hidden.clone()))
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(
        store
            .list_project_abilities(ctx.clone(), vec![hidden])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        store.ability_summary(human.clone(), identity(skill)).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
}
