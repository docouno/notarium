//! Check stable project identities and permissions on a live installation and
//! on an independent restore with a freshly built projection generation.
use super::{
    project_tree::{ProjectTree, change, issue_reader, mutation, owner, shared_history},
    real_reads::ProjectorHarness,
    runtime_ability_cases::identity,
    *,
};
use notarium_canonical::{build_pg_connect_options, codec};
use notarium_control::{
    CancellationRegistry,
    backup::{BackupConfig, ControlBackup},
    store::{ControlStore, PostgresConfig},
};
use notarium_core::{
    auth::SpaceKind,
    classes::DocClass,
    error::ValidationReason,
    query::{FieldFilterAstV1, Predicate},
    receipt::{AwaitWatermarks, ReceiptSet},
};
use notarium_jobs::{
    ArchiveInput, BackupOptions, CloudRestoreTarget, FsckInput, RestoreKeyring, RestoreTarget,
    run_backup, run_fsck, run_restore,
};
use notarium_search::{
    SearchDependencies, SearchEngine,
    config::{SearchConfig, VectorMode},
};
use sqlx::{Connection, PgConnection, Postgres, QueryBuilder};
use std::fs;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_rebuilds_root_and_nested_projects_after_paired_restore() {
    Box::pin(exercise(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_rebuilds_root_and_nested_projects_after_paired_restore() {
    Box::pin(exercise(true)).await;
}

async fn exercise(pg: bool) {
    let fixture = Box::pin(RuntimeFixture::open_named_with(
        pg,
        "project_restore",
        RuntimeOptions {
            stacks: 2,
            ..Default::default()
        },
    ))
    .await;
    let personal = fixture.personal_scope().await;
    let shared = shared_history(&fixture).await;
    let ctx = owner(&fixture.control, personal.scope().clone()).await;
    let shared = owner(&fixture.control, shared).await;
    let source = ProjectorHarness::open(&fixture, "proj_live").await;
    let store = &fixture.canonical;
    let tree = ProjectTree::create(store, &ctx).await;
    // Keep an identically named Shared tree unchanged throughout the moves.
    let twin = ProjectTree::create(store, &shared).await;
    let guest = issue_reader(&fixture, &twin).await;
    let viewer = shared_reader(&fixture.control, store, &guest, &twin, &tree).await;
    let unchanged = check_tree(&source, store, &viewer, &twin, false).await;
    let bindings = Bindings::create(store, &ctx, &tree).await;
    let revoked = revoke_reader(&fixture, &ctx, &tree).await;
    let receipt = tree.archive_team(store, &ctx, true).await;

    for moved in [false, true] {
        if moved {
            tree.move_docs(store, &ctx).await;
            tree.move_loose(store, &ctx).await;
        }
        let expected = check_tree(&source, store, &ctx, &tree, moved).await;
        bindings.check(store, &ctx, &tree).await;
        let cursor = store
            .projects(
                ctx.clone(),
                ProjectVisibility::IncludeArchived,
                ControlPageRequest::new(1, None).unwrap(),
            )
            .await
            .unwrap()
            .continuation
            .unwrap();
        let restored = Box::pin(restore(&fixture, &source.root, moved)).await;
        let catalog = &restored.canonical;
        let home = catalog.read_space(&tree.root.space_id).await.unwrap();
        assert_ne!(home.scope.incarnation, ctx.scope().incarnation);
        let current = owner(&restored.control, home.scope).await;
        assert_eq!(
            catalog.root_project(ctx.clone()).await.unwrap_err(),
            PortError::Domain(DomainError::validation(
                ValidationReason::HistoryIncarnationMismatch
            ))
        );
        assert_eq!(
            catalog
                .projects(
                    current.clone(),
                    ProjectVisibility::IncludeArchived,
                    ControlPageRequest::new(1, Some(cursor)).unwrap(),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
        );
        assert!(matches!(
            restored
                .control
                .resolve(support::evidence(
                    AuthEvidenceKind::Pat,
                    revoked.token.expose()
                ))
                .await,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ));
        let actual = check_tree(&restored.projection, catalog, &current, &tree, moved).await;
        assert_eq!(actual, expected);
        let viewer = shared_reader(&restored.control, catalog, &guest, &twin, &tree).await;
        assert_ne!(viewer.scope().incarnation, shared.scope().incarnation);
        assert_eq!(
            check_tree(&restored.projection, catalog, &viewer, &twin, false).await,
            unchanged
        );
        bindings.check(catalog, &current, &tree).await;
        restored
            .check_search(&current, &tree, home.last_seq, moved)
            .await;
        assert_eq!(
            restored
                .projection
                .projector
                .engine()
                .note_reads()
                .project_note_counts(
                    current.clone(),
                    tree.root.clone(),
                    CausalBasis::Exact(ReceiptSet::new([receipt.clone()]).unwrap()),
                    None,
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::validation(
                ValidationReason::HistoryIncarnationMismatch
            ))
        );
        tree.archive_team(catalog, &current, false).await;
        assert!(
            !catalog
                .project(current, tree.team.clone())
                .await
                .unwrap()
                .archived
        );
        restored.close().await;
    }
    source.shutdown().await;
    fixture.close().await;
}

async fn shared_reader(
    control: &ControlService,
    store: &CanonicalStore,
    guest: &IssuedPat,
    shared: &ProjectTree,
    personal: &ProjectTree,
) -> SpaceContext {
    let auth = control
        .resolve(support::evidence(
            AuthEvidenceKind::Pat,
            guest.token.expose(),
        ))
        .await
        .unwrap();
    let denied = store.read_space(&personal.root.space_id).await.unwrap();
    assert!(matches!(
        SpaceContext::new(auth.clone(), denied.scope, budget()),
        Err(DomainError::ResourceNotFound)
    ));
    let visible = store.read_space(&shared.root.space_id).await.unwrap();
    SpaceContext::new(auth, visible.scope, budget()).unwrap()
}

async fn revoke_reader(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
) -> IssuedPat {
    let human = AccountContext::new(ctx.auth().clone(), budget());
    let issued = issue_reader(fixture, tree).await;
    let resolve = || {
        fixture.control.resolve(support::evidence(
            AuthEvidenceKind::Pat,
            issued.token.expose(),
        ))
    };
    let reader =
        SpaceContext::new(resolve().await.unwrap(), ctx.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .project(reader, tree.docs.clone())
        .await
        .unwrap();
    fixture
        .control
        .revoke_pat(
            human.clone(),
            AccountMutation {
                identity: identity(fixture, &human, 11).await,
                input: RevokePat {
                    account: issued.metadata.account.clone(),
                    token: issued.metadata.id.clone(),
                },
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        resolve().await,
        Err(PortError::Domain(DomainError::AuthenticationFailed))
    ));
    issued
}

fn get(note: &NoteId) -> GetNote {
    GetNote {
        note: note.clone(),
        revision: None,
        causal: CausalBasis::Exact(ReceiptSet::default()),
    }
}

async fn check_tree(
    harness: &ProjectorHarness,
    store: &CanonicalStore,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    moved: bool,
) -> (String, Vec<RevisionId>) {
    let record = store.read_space(&tree.root.space_id).await.unwrap();
    let personal = record.space.kind == SpaceKind::Personal;
    let engine = harness.projector.engine();
    engine
        .wait_for_projected(ctx.scope(), record.last_seq, &budget())
        .await
        .unwrap_or_else(|error| {
            panic!(
                "Projector at {} failed to reach {:?} for {:?} {:?} (moved={moved}): {error:?}",
                harness.root.root().display(),
                record.last_seq,
                record.space.kind,
                ctx.scope(),
            )
        });
    let reads = engine.note_reads();
    let docs_path = if moved { "Other/Box/Docs" } else { "Team/Docs" };
    let paths = ["", "Team", docs_path, "Other", "Other/Docs"];
    let docs_slug = if personal { "reference" } else { "team-docs" };
    let slugs = ["home", "team", docs_slug, "other", "other-docs"];
    let names = ["Home", "Team", "Docs", "Other", "Docs"];
    let wide: [&[&str]; 5] = [
        &[
            "topic-docs",
            "topic-duplicate",
            "topic-loose",
            "topic-other",
            "topic-root",
            "topic-team",
        ],
        if moved {
            &["topic-team"]
        } else {
            &["topic-docs", "topic-loose", "topic-team"]
        },
        &["topic-docs"],
        if moved {
            &[
                "topic-docs",
                "topic-duplicate",
                "topic-loose",
                "topic-other",
            ]
        } else {
            &["topic-duplicate", "topic-other"]
        },
        &["topic-duplicate"],
    ];
    let narrow: [&[&str]; 5] = [
        &["topic-root"],
        if moved {
            &["topic-team"]
        } else {
            &["topic-loose", "topic-team"]
        },
        &["topic-docs"],
        if moved {
            &["topic-loose", "topic-other"]
        } else {
            &["topic-other"]
        },
        &["topic-duplicate"],
    ];
    let mut revisions = Vec::new();
    for (i, project) in tree.projects().into_iter().enumerate() {
        let snapshot = reads
            .project_bootstrap_snapshot(ctx.clone(), project.clone(), PageLimit::new(10).unwrap())
            .await
            .unwrap();
        assert_eq!(&snapshot.project.folder, project);
        assert_eq!(snapshot.project.path, paths[i]);
        assert_eq!(snapshot.project.name, names[i]);
        assert_eq!(snapshot.project.project_slug, slugs[i]);
        let handle = if i == 0 {
            record.slug.clone()
        } else {
            format!("{}/{}", record.slug, slugs[i])
        };
        assert_eq!(snapshot.project.handle(&record.slug), handle);
        assert_eq!(snapshot.project.archived, personal && project == &tree.team);
        assert_eq!(snapshot.project.revision, snapshot.folder.revision);
        revisions.push(snapshot.folder.revision);
        let cover = snapshot.cover.unwrap();
        assert_eq!(cover.metadata.reference().note_id, tree.covers[i]);
        assert!(cover.provenance.unwrap().folder_page);
        revisions.push(cover.metadata.revision().clone());
        let pinned = ctx.clone().restrict_to_project(project).unwrap();
        for (reader, expected, root_memory) in [(ctx, wide[i], 3), (&pinned, narrow[i], 1)] {
            let counts = reads
                .project_note_counts(
                    reader.clone(),
                    project.clone(),
                    CausalBasis::Exact(ReceiptSet::default()),
                    Some(snapshot.cut_seq),
                )
                .await
                .unwrap();
            assert_eq!(counts.counts[&DocClass::UserDoc], expected.len() as u64);
            assert_eq!(counts.known_tags, expected);
            if project == &tree.root && personal {
                assert_eq!(counts.counts[&DocClass::AgentMemory], root_memory);
                assert_eq!(counts.known_categories, ["decisions"]);
                assert_eq!(counts.counts[&DocClass::Skill], 1);
                assert_eq!(
                    counts
                        .counts
                        .get(&DocClass::Profile)
                        .copied()
                        .unwrap_or_default(),
                    0
                );
            }
        }
        let note = reads.get_note(pinned, get(&tree.notes[i])).await.unwrap();
        assert_eq!(note.document.reference().note_id, tree.notes[i]);
        assert!(note.document.in_project(project));
        if project == &tree.docs {
            assert_eq!(note.provenance.unwrap().path, "Docs/guide.md");
        }
        revisions.push(note.document.revision().clone());
    }
    let (parent, old) = if moved {
        (&tree.other, &tree.team)
    } else {
        (&tree.team, &tree.other)
    };
    for (loose, cover) in [(&tree.notes[5], false), (&tree.covers[5], true)] {
        let note = reads
            .get_note(ctx.clone().restrict_to_project(parent).unwrap(), get(loose))
            .await
            .unwrap();
        assert!(note.document.in_project(parent));
        assert_eq!(note.provenance.unwrap().folder_page, cover);
        revisions.push(note.document.revision().clone());
        assert_eq!(
            reads
                .get_note(ctx.clone().restrict_to_project(old).unwrap(), get(loose))
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound)
        );
    }
    let archived = store
        .projects(
            ctx.clone(),
            ProjectVisibility::ArchivedOnly,
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .unwrap();
    if personal {
        assert_eq!(archived.items.len(), 1);
        assert_eq!(archived.items[0].folder, tree.team);
    } else {
        assert!(archived.items.is_empty());
        assert_eq!(
            store
                .project_by_slug(ctx.clone(), "reference".into())
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound)
        );
    }
    assert_eq!(store.root_project(ctx.clone()).await.unwrap().name, "Home");
    let addresses: &[&str] = if personal {
        &["team-docs", "con", "reference"]
    } else {
        &["team-docs"]
    };
    for &slug in addresses {
        let info = store
            .project_by_slug(ctx.clone(), slug.into())
            .await
            .unwrap();
        assert_eq!(info.folder, tree.docs);
        assert_eq!(info.project_slug, docs_slug);
        assert_eq!(info.name, "Docs");
        assert_eq!(info.path, docs_path);
    }
    (record.slug, revisions)
}

struct Bindings {
    slots: Vec<(ResolvedMemoryTarget, RevisionId)>,
    threads: Vec<ChatThread>,
}

impl Bindings {
    async fn create(store: &CanonicalStore, ctx: &SpaceContext, tree: &ProjectTree) -> Self {
        // All three share the search term with the visible guides. None
        // contributes to a project's vocabulary or active note counts.
        for (byte, class, slug, parent) in [
            (96, DocClass::Profile, "profile", &tree.root),
            (97, DocClass::AgentMemory, "unbound", &tree.root),
            (98, DocClass::UserDoc, "trashed", &tree.docs),
        ] {
            let input = CreateNote {
                note: NoteId::from_bytes([byte; 16]),
                parent: Some(parent.folder_id.clone()),
                slug: slug.into(),
                class,
                carrier: format!("---\ntags: [{slug}]\n---\nUnicornword {slug}.\n"),
                folder_page: false,
            };
            store
                .create_note(ctx.clone(), mutation(ctx, input))
                .await
                .unwrap();
        }
        let trashed = DeleteNote {
            note: NoteId::from_bytes([98; 16]),
            disposition: DeleteDisposition::Trash,
        };
        store
            .delete_note(ctx.clone(), mutation(ctx, trashed))
            .await
            .unwrap();
        for slug in ["con", "reference"] {
            let input = RenameProject {
                folder: tree.docs.folder_id.clone(),
                project_slug: Some(slug.into()),
                display_name: Some("Docs".into()),
            };
            let request = change(store, ctx, &tree.docs, input).await;
            store.rename_project(ctx.clone(), request).await.unwrap();
        }
        let owner = ctx.auth().principal();
        let account = AccountContext::new(ctx.auth().clone(), budget());
        let mut slots = Vec::new();
        for (i, target) in [
            MemoryTarget::User {
                owner: owner.clone(),
            },
            MemoryTarget::Project {
                folder: tree.root.clone(),
            },
            MemoryTarget::Project {
                folder: tree.team.clone(),
            },
            MemoryTarget::Project {
                folder: tree.docs.clone(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let slot = store
                .inspect_memory_target(account.clone(), target, "decisions".into())
                .await
                .unwrap();
            let input = AppendMemory {
                target: slot.resolved.clone(),
                text: format!("Decision {i}."),
                summary: None,
                mode: MemoryWriteMode::RequireAbsent,
            };
            let created = store
                .append_memory(ctx.clone(), mutation(ctx, input))
                .await
                .unwrap();
            slots.push((slot.resolved, created.value.revision.revision));
        }
        let purged = store
            .inspect_memory_target(
                account,
                MemoryTarget::Project {
                    folder: tree.docs.clone(),
                },
                "obsolete".into(),
            )
            .await
            .unwrap()
            .resolved;
        store
            .append_memory(
                ctx.clone(),
                mutation(
                    ctx,
                    AppendMemory {
                        target: purged.clone(),
                        text: "Obsolete decision.".into(),
                        summary: None,
                        mode: MemoryWriteMode::RequireAbsent,
                    },
                ),
            )
            .await
            .unwrap();
        for disposition in [DeleteDisposition::Trash, DeleteDisposition::Purge] {
            let input = DeleteNote {
                note: purged.note.note_id.clone(),
                disposition,
            };
            store
                .delete_note(ctx.clone(), mutation(ctx, input))
                .await
                .unwrap();
        }

        for (byte, scope, base, dir) in [
            (
                91,
                AbilityScope::Space(tree.root.space_id.clone()),
                None,
                ".abilities",
            ),
            (
                92,
                AbilityScope::Project(tree.root.clone()),
                Some(tree.root.folder_id.clone()),
                ".project-abilities",
            ),
        ] {
            let mut request = mutation(
                ctx,
                CreateNoteAt {
                    note: NoteId::from_bytes([byte; 16]),
                    destination: NoteDestination::EnsureSuffix {
                        base,
                        suffix: dir.into(),
                    },
                    slug: "policy".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nclass: skill\nkind: skill\nname: policy\n---\nPolicy {byte}.\n"
                    ),
                    folder_page: false,
                },
            );
            request.preconditions.ability_scope = Some(scope);
            store.create_note_at(ctx.clone(), request).await.unwrap();
        }

        let mut threads = Vec::new();
        for (byte, project) in [(93, None), (94, Some(&tree.root)), (95, Some(&tree.docs))] {
            let input = CreateChat {
                thread: ChatThreadId::from_bytes([byte; 16]),
                kind: ChatThreadKind::Personal,
                owner: owner.clone(),
                project_folder: project.map(|folder| folder.folder_id.clone()),
                title: "Workspace".into(),
            };
            let thread = store
                .create_chat(ctx.clone(), mutation(ctx, input))
                .await
                .unwrap();
            let message = AppendChat {
                thread: thread.value.id.clone(),
                parent: thread.value.head,
                kind: ChatEntryKind::Human,
                body: ChatInputBody::Text(format!("Message in {}", thread.value.id.as_str())),
                tool_calls: vec![],
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                referenced_notes: vec![],
                tainted: false,
            };
            let entry = store
                .append_chat(ctx.clone(), mutation(ctx, message))
                .await
                .unwrap();
            threads.push(ChatThread {
                head: entry.value.seq,
                revision: entry.value.thread_revision.unwrap(),
                updated_seq: entry.receipt.seq(),
                ..thread.value
            });
        }
        Self { slots, threads }
    }

    async fn check(&self, store: &CanonicalStore, ctx: &SpaceContext, tree: &ProjectTree) {
        let root_reader = ctx.clone().restrict_to_project(&tree.root).unwrap();
        for byte in [96, 97] {
            let note = NoteId::from_bytes([byte; 16]);
            let saved = store.get_note(ctx.clone(), get(&note)).await.unwrap();
            assert!(!saved.document.in_project(&tree.root));
            assert_eq!(
                store
                    .get_note(root_reader.clone(), get(&note))
                    .await
                    .unwrap_err(),
                PortError::Domain(DomainError::ResourceNotFound)
            );
        }
        let account = AccountContext::new(ctx.auth().clone(), budget());
        for (i, (slot, revision)) in self.slots.iter().enumerate() {
            let live = store
                .inspect_memory_target(account.clone(), slot.target.clone(), slot.category.clone())
                .await
                .unwrap();
            assert_eq!(live.scope, *ctx.scope());
            assert_eq!(live.resolved.target, slot.target);
            assert_eq!(live.resolved.category, slot.category);
            assert_eq!(live.resolved.note, slot.note);
            assert_eq!(live.revision.as_ref(), Some(revision));
            let reader = match &slot.target {
                MemoryTarget::User { .. } => ctx.clone(),
                MemoryTarget::Project { folder } => {
                    ctx.clone().restrict_to_project(folder).unwrap()
                }
            };
            let memory = store
                .get_note(reader.clone(), get(&slot.note.note_id))
                .await
                .unwrap();
            let text = memory.document.explicit_read(reader.auth()).unwrap();
            assert!(text.contains(&format!("Decision {i}.")));
            if !matches!(&slot.target, MemoryTarget::Project { folder } if *folder == tree.root) {
                assert_eq!(
                    store
                        .get_note(root_reader.clone(), get(&slot.note.note_id))
                        .await
                        .unwrap_err(),
                    PortError::Domain(DomainError::ResourceNotFound)
                );
            }
        }
        assert_eq!(
            store
                .inspect_memory_target(
                    account,
                    MemoryTarget::Project {
                        folder: tree.docs.clone()
                    },
                    "obsolete".into(),
                )
                .await
                .unwrap_err(),
            PortError::Domain(DomainError::ResourceNotFound)
        );

        let skills = store
            .list_space_abilities(ctx.clone(), Some(tree.root.folder_id.clone()))
            .await
            .unwrap();
        assert_eq!(skills.len(), 2);
        assert!(skills.iter().all(|s| s.healthy && s.name == "policy"));
        assert_eq!(
            skills[0].reference.scope,
            AbilityScope::Project(tree.root.clone())
        );
        assert_eq!(
            skills[1].reference.scope,
            AbilityScope::Space(tree.root.space_id.clone())
        );
        for (skill, byte) in skills.iter().zip([92, 91]) {
            let note = skill.reference.note_ref().unwrap();
            assert_eq!(note.note_id, NoteId::from_bytes([byte; 16]));
            let saved = store
                .get_note(ctx.clone(), get(&note.note_id))
                .await
                .unwrap();
            assert_eq!(saved.document.revision(), &skill.reference.revision);
            assert!(
                saved
                    .document
                    .explicit_read(ctx.auth())
                    .unwrap()
                    .contains(&format!("Policy {byte}."))
            );
        }
        let visible = store
            .list_space_abilities(root_reader.clone(), Some(tree.root.folder_id.clone()))
            .await
            .unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].reference, skills[0].reference);
        for expected in &self.threads {
            let query = ChatRead {
                thread: expected.id.clone(),
                leaf: expected.head,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            };
            let actual = store.read_chat(ctx.clone(), query.clone()).await.unwrap();
            assert_eq!(&actual.thread, expected);
            assert_eq!(actual.entries.len(), 1);
            assert_eq!(
                actual.entries[0].body,
                ChatBody::Inline(format!("Message in {}", expected.id.as_str()))
            );
            let visible = store.read_chat(root_reader.clone(), query).await;
            if expected.project_folder.as_ref() == Some(&tree.root.folder_id) {
                let visible = visible.unwrap();
                assert_eq!(&visible.thread, expected);
                assert_eq!(visible.entries, actual.entries);
            } else {
                assert_eq!(
                    visible.unwrap_err(),
                    PortError::Domain(DomainError::ResourceNotFound)
                );
            }
        }
    }
}

struct Restored {
    canonical: CanonicalStore,
    runtime: CanonicalRuntime,
    control: ControlService,
    control_store: ControlStore,
    projection: ProjectorHarness,
    postgres: Option<(PgConnection, String)>,
}

impl Restored {
    async fn check_search(
        &self,
        ctx: &SpaceContext,
        tree: &ProjectTree,
        head: SpaceSeq,
        moved: bool,
    ) {
        let search = SearchEngine::start(
            SearchConfig::new(self.projection.root.clone(), VectorMode::Disabled),
            SearchDependencies::new(
                Arc::new(self.canonical.clone()),
                self.projection.projector.engine(),
            ),
        );
        search.start_space(ctx.scope().clone()).unwrap();
        let wide: &[usize] = if moved { &[2, 3, 4, 5] } else { &[3, 4] };
        let exact: &[usize] = if moved { &[3, 5] } else { &[3] };
        for (reader, project, indexes) in [
            (ctx.clone(), &tree.other, wide),
            (ctx.clone(), &tree.root, &[0, 1, 2, 3, 4, 5][..]),
            (
                ctx.clone().restrict_to_project(&tree.root).unwrap(),
                &tree.root,
                &[0][..],
            ),
            (
                ctx.clone().restrict_to_project(&tree.other).unwrap(),
                &tree.other,
                exact,
            ),
            (
                ctx.clone().restrict_to_project(&tree.docs).unwrap(),
                &tree.docs,
                &[2][..],
            ),
        ] {
            let query = SearchQuery {
                text: "Unicornword".into(),
                causal: CausalBasis::Await(AwaitWatermarks::at(ctx.scope().clone(), head)),
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::All(vec![]),
                },
                classes: [DocClass::UserDoc, DocClass::AgentMemory, DocClass::Profile].into(),
                folder: Some(project.folder_id.clone()),
                exclude_space_service: true,
                include_chats: false,
                top_k: PageLimit::new(10).unwrap(),
                model: None,
            };
            let result = search.search(reader, query).await.unwrap();
            assert_eq!(result.hits.len(), indexes.len());
            let hits: BTreeSet<_> = result
                .hits
                .iter()
                .map(|hit| &hit.card.document.provenance().reference().note_id)
                .collect();
            assert_eq!(
                hits,
                indexes
                    .iter()
                    .map(|&i| &tree.notes[i])
                    .collect::<BTreeSet<_>>()
            );
            if project == &tree.docs {
                assert_eq!(result.hits[0].card.path, "Docs/guide.md");
            }
        }
        search.shutdown().await;
    }

    async fn close(self) {
        self.projection.shutdown().await;
        drop(self.control);
        self.control_store.close().await;
        drop(self.canonical);
        self.runtime.shutdown().await.unwrap();
        if let Some((mut admin, database)) = self.postgres {
            QueryBuilder::<Postgres>::new("DROP DATABASE ")
                .push(database)
                .build()
                .execute(&mut admin)
                .await
                .unwrap();
            admin.close().await.unwrap();
        }
    }
}

fn authority(purpose: ServicePurpose) -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(purpose),
        budget: budget(),
    }
}

async fn restore(fixture: &RuntimeFixture, source: &DataRoot, moved: bool) -> Restored {
    let name = if moved { "after-move" } else { "before-move" };
    let archive = source.root().join(format!("{name}.zip"));
    let root = DataRoot::new(source.root().join(name));
    let keyring = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../notarium-control/tests/fixtures/keyring/native");
    let adapter = ControlBackup::new(
        fixture.storage.store.clone(),
        (*fixture.keyring).clone(),
        source.clone(),
        BackupConfig::default(),
    )
    .unwrap();
    // Use the same verifier process as a deployed Local install.
    let sidecar = PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap())
        .join("debug")
        .join(format!("notarium-sidecar{}", std::env::consts::EXE_SUFFIX));
    let options = BackupOptions {
        sqlite_verifier: notarium_jobs::SqliteVerifier::default().with_command(
            sidecar,
            vec![notarium_jobs::SQLITE_VERIFIER_ARGUMENT.into()],
        ),
        ..BackupOptions::default()
    };
    let live = run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Live {
            canonical: &fixture.canonical,
            control: &adapter,
        },
        &keyring,
        options.clone(),
    )
    .await
    .unwrap();
    let captured = run_backup(
        authority(ServicePurpose::Backup),
        &fixture.canonical,
        &adapter,
        &archive,
        options.clone(),
    )
    .await
    .unwrap();
    let open = || ArchiveInput::new(fs::File::open(&archive).unwrap()).unwrap();
    let verified = run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Archive(open()),
        &keyring,
        options.clone(),
    )
    .await
    .unwrap();
    assert_eq!(verified.archive_digest, Some(captured.digest));
    assert_eq!(verified.revisions, live.revisions);
    assert_eq!(verified.spaces, live.spaces);
    assert_eq!(verified.blobs, live.blobs);
    assert_eq!(verified.raw_blob_bytes, live.raw_blob_bytes);

    let mut config = fixture.canonical_config.clone();
    let mut postgres = None;
    let target = match (&mut config.sql, &mut config.blobs) {
        (SqlBackendConfig::Postgres { connect, .. }, BlobBackendConfig::S3(s3)) => {
            let mut admin =
                PgConnection::connect_with(&build_pg_connect_options(connect).database("postgres"))
                    .await
                    .unwrap();
            connect.database = codec::new_prefixed_hex_id("project_restore_").unwrap();
            QueryBuilder::<Postgres>::new("CREATE DATABASE ")
                .push(&connect.database)
                .build()
                .execute(&mut admin)
                .await
                .unwrap();
            postgres = Some((admin, connect.database.clone()));
            s3.application_prefix = format!("{}/", connect.database);
            RestoreTarget::Cloud(Box::new(CloudRestoreTarget {
                database: connect.clone(),
                object_store: (**s3).clone(),
                scratch: root.clone(),
                external_keyring: keyring,
            }))
        }
        (SqlBackendConfig::Sqlite { .. }, _) => {
            config = CanonicalConfig::local_default(verified.installation.clone(), root.clone());
            RestoreTarget::Local {
                root: root.clone(),
                keyring: RestoreKeyring::External(keyring),
            }
        }
        _ => unreachable!("unexpected fixture configuration"),
    };
    let restored = run_restore(authority(ServicePurpose::Restore), open(), target, options)
        .await
        .unwrap();
    assert_eq!(restored.archive_digest, captured.digest);
    assert_eq!(restored.installation, verified.installation);
    assert_eq!(restored.histories.len(), verified.spaces);
    let control_store = match &config.sql {
        SqlBackendConfig::Sqlite { .. } => ControlStore::sqlite(&root).await.unwrap(),
        SqlBackendConfig::Postgres { connect, .. } => ControlStore::postgres(
            PostgresConfig::from_connect_options(build_pg_connect_options(connect)),
        )
        .await
        .unwrap(),
    };
    let (canonical, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
    for history in &restored.histories {
        let space = canonical.read_space(&history.scope.space_id).await.unwrap();
        assert_eq!(history.scope, space.scope);
        assert_eq!(history.after, space.last_seq);
        // A new PostgreSQL runtime must obtain its own writer lease before
        // its projector can publish a cut for this Space.
        if postgres.is_some() {
            canonical
                .advance_space_lease(
                    &authority(ServicePurpose::Revocation),
                    &space.scope,
                    space.active_epoch.checked_next().unwrap(),
                )
                .await
                .unwrap();
        }
    }
    let control = ControlService::open(
        control_store.clone(),
        Arc::new(canonical.clone()),
        Arc::new(CancellationRegistry::new()),
        fixture.storage.clock.clone(),
        ControlConfig {
            authentication: AuthenticationMode::TrustedNone {
                owner: fixture.human.auth().principal().clone(),
            },
            resource_uri: "https://resource.example/".into(),
            max_auth_spaces: 100,
            schedule_limits: schedules::RunLimits::HARD_CEILING,
        },
        budget(),
    )
    .await
    .unwrap();
    let projection = ProjectorHarness::open_for(&canonical, &config, root, "proj_restored").await;
    Restored {
        canonical,
        runtime,
        control,
        control_store,
        projection,
        postgres,
    }
}
