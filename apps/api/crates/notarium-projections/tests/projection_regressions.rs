//! Targeted regression coverage for projection security fences, erasure,
//! causal read fallbacks, event channel isolation, and read surface invariants.
#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateFolderSpec, CreateSpaceSpec,
    UpdateSpaceSchema,
};
use notarium_core::{
    DomainError,
    auth::{
        ChatAudience, EngineAuthContext, SpaceGrant, SpaceKind, SpaceLifecycle, SpaceRole,
        VerifiedHuman,
    },
    classes::DocClass,
    epoch::DataRoot,
    error::PortError,
    ids::*,
    model::{HistoryScope, Lifecycle, LifecycleMask, NoteRef},
    patch::CarrierEditOrigin,
    ports::{
        AppendChat, BoardDelta, CallBudget, Cancellation, ChatEntryKind, ChatInputBody, ChatPort,
        ChatThreadKind, ContentJob, ContentJobKind, CreateChat, CreateNote, DeleteDisposition,
        DeleteNote, EditNote, EventBusPort, GroupCount, GroupKey, JobState, LinkReadPort,
        MaintenanceContext, MoveBoardCard, MoveFolder, Mutation, NoteQuery, NoteReadPort,
        NoteRevision, NoteWritePort, PageLimit, Preconditions, RankExpectation, RankNeighbor,
        RenameProject, ServiceAuthority, ServicePurpose, SpaceContext, SpaceEvent, SpaceEventKind,
        StructuralReadPort, ViewGraphPort, ViewQuery, ViewRef,
    },
    query::{
        Direction, FieldFilterAstV1, FieldSchema, FieldType, Predicate, ReadRequest, ScalarType,
        SortColumn, SortKey, SortSpec,
    },
    receipt::{AwaitWatermarks, CausalBasis, ChangeCursor, CommandIdentity, ReceiptSet},
    value::{ExactNumber, ScalarValue, YamlValue},
};
use notarium_projections::{
    NoteLinkDirection, ProjectedNoteReadPort, ProjectionConfig, ProjectorRuntime,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("notarium-reg-{}", hex::encode(rand16())));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn root(&self) -> DataRoot {
        DataRoot::new(self.0.clone())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rand16() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).unwrap();
    bytes
}

fn budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes(rand16()),
        cancellation: Cancellation::default(),
        remaining: Duration::from_secs(10),
    }
}

fn projection_ctx() -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Projection),
        budget: budget(),
    }
}

fn event_pub_ctx() -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::EventPublication),
        budget: budget(),
    }
}

fn mutation<T>(ctx: &SpaceContext, input: T) -> Mutation<T> {
    let key = CommandKey::from_bytes(rand16());
    let hash = ContentDigest::from_bytes(*blake3::hash(key.as_str().as_bytes()).as_bytes());
    Mutation {
        identity: CommandIdentity {
            scope: ctx.scope().clone(),
            actor: ctx.auth().principal().clone(),
            key,
            hash,
        },
        preconditions: Preconditions::default(),
        input,
    }
}

fn owner_ctx(scope: &HistoryScope, owner: &PrincipalId) -> SpaceContext {
    let grants = BTreeMap::from([(
        scope.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
    )]);
    let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes(rand16()),
        grants,
        false,
    ));
    SpaceContext::new(auth, scope.clone(), budget()).unwrap()
}

async fn open_space(store: &CanonicalStore, kind: SpaceKind) -> (HistoryScope, SpaceContext) {
    let scope = HistoryScope {
        space_id: SpaceId::from_bytes(rand16()),
        incarnation: HistoryIncarnation::from_bytes(rand16()),
    };
    let owner = PrincipalId::from_bytes(rand16());
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: FolderId::from_bytes(rand16()),
            slug: format!("space-{}", hex::encode(&rand16()[..4])),
            kind,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let ctx = owner_ctx(&scope, &owner);
    (scope, ctx)
}

async fn create_folder(
    store: &CanonicalStore,
    owner: &SpaceContext,
    parent: Option<FolderId>,
    slug: &str,
    is_project: bool,
) -> (FolderId, RevisionId) {
    let id = FolderId::from_bytes(rand16());
    let (_, rev, _) = store
        .create_folder(CreateFolderSpec {
            scope: owner.scope().clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: id.clone(),
            parent,
            slug: slug.to_owned(),
            display_name: slug.to_owned(),
            is_project,
            project_slug: is_project.then(|| slug.to_owned()),
            actor: owner.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    (id, rev)
}

async fn create_note(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    parent: Option<FolderId>,
    slug: &str,
    class: DocClass,
    carrier: String,
) -> NoteRevision {
    store
        .create_note(
            ctx.clone(),
            mutation(
                ctx,
                CreateNote {
                    folder_page: false,
                    note: NoteId::from_bytes(rand16()),
                    parent,
                    slug: slug.to_owned(),
                    class,
                    carrier,
                },
            ),
        )
        .await
        .unwrap()
        .value
}

async fn sync(store: &CanonicalStore, runtime: &ProjectorRuntime, scope: &HistoryScope) {
    let head = store.read_space(&scope.space_id).await.unwrap().last_seq;
    runtime
        .engine()
        .wait_for_projected(scope, head, &budget())
        .await
        .unwrap();
}

fn empty_filter() -> FieldFilterAstV1 {
    FieldFilterAstV1 {
        version: 1,
        predicate: Predicate::All(Vec::new()),
    }
}

async fn set_space_lifecycle(
    store: &CanonicalStore,
    owner: &SpaceContext,
    lifecycle: SpaceLifecycle,
) {
    use notarium_core::{ports::ControlCatalogPort, receipt::AccountCommandIdentity};
    store
        .change_lifecycle(
            budget(),
            AccountCommandIdentity {
                owner: owner.auth().principal().clone(),
                actor: owner.auth().principal().clone(),
                key: CommandKey::from_bytes(rand16()),
                hash: ContentDigest::from_bytes(*blake3::hash(&rand16()).as_bytes()),
                expected: ControlRevision::ZERO,
            },
            owner.scope().clone(),
            lifecycle,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn offline_sqlite_purge_cleans_derived_db_and_mmap_checkpoint() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let victim = create_note(
        &store,
        &owner,
        None,
        "offline-victim",
        DocClass::UserDoc,
        "# Secret payload\n".into(),
    )
    .await;
    let gen1 = ProjectionGeneration::new(1).unwrap();
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        gen1,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let head_before = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let checkpoint = std::fs::read_dir(root.space_fast_index_dir(gen1, &scope.space_id))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with(&format!("fast_index_{}", head_before.get())))
        })
        .unwrap();
    assert!(checkpoint.is_file());

    // Stop the projector while canonical commits an offline Purge. Canonical
    // advances required_erasure_seq immediately without synchronous derived
    // cleanup hooks; restarting the projector must gate stale visibility and
    // scrub both the derived SQLite table and the stale mmap checkpoint.
    runtime.shutdown().await.unwrap();
    let purged = store
        .delete_note(
            owner.clone(),
            mutation(
                &owner,
                DeleteNote {
                    note: victim.note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    assert!(
        store.live_visibility_fence().required_erasure_seq(&scope) >= purged.receipt.seq(),
        "offline SQLite purge must advance required_erasure_seq immediately"
    );

    let reopened = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        gen1,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &reopened, &scope).await;

    // Both the SQLite derived table and the local mmap checkpoint must be erased.
    let db = rusqlite::Connection::open(root.derived(gen1)).unwrap();
    let remaining: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM projected_notes WHERE space_id = ? AND note_id = ?",
            [scope.space_id.as_str(), victim.note.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
    assert!(
        !checkpoint.exists(),
        "offline SQLite purge must remove stale mmap checkpoints on restart"
    );
    reopened.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn filter_live_visible_hydrate_and_note_links_enforce_cross_space_taint_and_auth() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope_a, owner_a) = open_space(&store, SpaceKind::Personal).await;
    let (scope_b, owner_b) = open_space(&store, SpaceKind::Personal).await;
    let note_b = create_note(
        &store,
        &owner_b,
        None,
        "foreign-note",
        DocClass::UserDoc,
        "# Foreign\n".into(),
    )
    .await;
    let gen1 = ProjectionGeneration::new(1).unwrap();
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        gen1,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope_a).await;
    sync(&store, &runtime, &scope_b).await;
    let engine = runtime.engine();

    // Create a cross-space AgentRun pinned to write in Space A with read access to Space B.
    let principal = owner_a.auth().principal().clone();
    let grants = BTreeMap::from([
        (
            scope_a.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
        (
            scope_b.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: DocClass::all(),
                write_classes: BTreeSet::new(),
                project_root: None,
            },
        ),
    ]);
    let human = EngineAuthContext::for_human(VerifiedHuman::attest(
        principal,
        GrantId::from_bytes(rand16()),
        grants.clone(),
        false,
    ));
    let cross_ctx = || {
        let auth = human
            .for_agent_run(
                AgentRunId::from_bytes(rand16()),
                scope_a.space_id.clone(),
                ChatAudience::Personal,
                grants.clone(),
            )
            .unwrap();
        SpaceContext::new(auth, scope_b.clone(), budget()).unwrap()
    };

    // 1. StructuralReadPort::filter_live_visible enforces Space-boundary taint
    // on any admitted foreign Active Space (even on all-false results,
    // eliminating 1-bit note existence oracles).
    let absent_note = NoteId::from_bytes(rand16());
    let ctx_filter_miss = cross_ctx();
    assert!(!ctx_filter_miss.auth().taint().is_tainted());
    assert_eq!(
        engine
            .filter_live_visible(
                &ctx_filter_miss,
                std::slice::from_ref(&absent_note),
                Default::default()
            )
            .await
            .unwrap(),
        vec![false]
    );
    assert!(
        ctx_filter_miss.auth().taint().is_tainted(),
        "filter_live_visible on foreign Space must commit boundary taint even on all-false results"
    );

    let ctx1 = cross_ctx();
    assert!(!ctx1.auth().taint().is_tainted());
    assert_eq!(
        engine
            .filter_live_visible(
                &ctx1,
                std::slice::from_ref(&note_b.note),
                Default::default()
            )
            .await
            .unwrap(),
        vec![true]
    );
    assert!(
        ctx1.auth().taint().is_tainted(),
        "filter_live_visible must taint cross-space branches"
    );

    // 2. StructuralReadPort::hydrate must enforce entry auth and taint even on empty input.
    let cut_b = engine
        .acquire_snapshot(
            owner_b.clone(),
            CausalBasis::Await(AwaitWatermarks::default()),
        )
        .await
        .unwrap()
        .cut()
        .clone();
    let ctx2 = cross_ctx();
    assert!(!ctx2.auth().taint().is_tainted());
    let hydrated = engine
        .hydrate(ctx2.clone(), cut_b, Vec::new())
        .await
        .unwrap();
    assert!(hydrated.is_empty());
    assert!(
        ctx2.auth().taint().is_tainted(),
        "hydrate must taint cross-space branches even when notes slice is empty"
    );

    // 3. LinkReadPort::note_links must authorize/taint before dense_id lookup.
    let ctx3 = cross_ctx();
    assert!(!ctx3.auth().taint().is_tainted());
    let missing = NoteId::from_bytes(rand16());
    let err = LinkReadPort::note_links(
        engine.as_ref(),
        ctx3.clone(),
        missing,
        NoteLinkDirection::Outgoing,
        None,
        PageLimit::new(10).unwrap(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        PortError::Domain(DomainError::ResourceNotFound)
    ));
    assert!(
        ctx3.auth().taint().is_tainted(),
        "note_links must taint cross-space branches before dense_id lookup"
    );

    // Both planners must authorize the target before interpreting a declared field.
    use notarium_core::{
        error::ValidationReason,
        ports::{GraphQuery, GraphTier},
    };
    store
        .update_space_schema(
            owner_b.clone(),
            mutation(
                &owner_b,
                UpdateSpaceSchema {
                    schema_note: NoteId::from_bytes(rand16()),
                    parent: None,
                    slug: "schema".into(),
                    carrier: "---\ntitle: Schema\n---\n".into(),
                    schema: BTreeMap::from([(
                        "weight".into(),
                        FieldSchema {
                            kind: FieldType::Scalar(ScalarType::Number),
                            nullable: false,
                        },
                    )]),
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .unwrap();
    let (allowed_proj, _) = create_folder(&store, &owner_b, None, "allowed-proj", true).await;
    let (forbidden_proj, _) = create_folder(&store, &owner_b, None, "forbidden-proj", true).await;
    sync(&store, &runtime, &scope_b).await;
    #[derive(Clone, Copy, Debug)]
    enum PlannerMode {
        Notes,
        GraphSuperclusters,
        GraphLensProject,
    }
    for mode in [
        PlannerMode::Notes,
        PlannerMode::GraphSuperclusters,
        PlannerMode::GraphLensProject,
    ] {
        for (key, allowed) in [("weight", false), ("undeclared", false), ("weight", true)] {
            let mut requested = grants.clone();
            if !allowed {
                let grant = requested.get_mut(&scope_b.space_id).unwrap();
                match mode {
                    PlannerMode::Notes | PlannerMode::GraphLensProject => {
                        // Valid SpaceContext pinned to `allowed_proj` while querying
                        // `forbidden_proj` so the planner actually executes and must
                        // authorize before field schema lookup or cross-space taint.
                        grant.project_root = Some(allowed_proj.clone());
                    }
                    PlannerMode::GraphSuperclusters => {
                        // Valid SpaceContext with incomplete read_classes so
                        // `query_graph(Superclusters)` actually executes and must fail
                        // authorization before interpreting filter fields or tainting.
                        grant.read_classes = BTreeSet::from([DocClass::UserDoc]);
                    }
                }
            }
            let auth = human
                .for_agent_run(
                    AgentRunId::from_bytes(rand16()),
                    scope_a.space_id.clone(),
                    ChatAudience::Personal,
                    requested,
                )
                .unwrap();
            let ctx = SpaceContext::new(auth, scope_b.clone(), budget()).unwrap();
            let filter = FieldFilterAstV1 {
                version: 1,
                predicate: Predicate::Eq {
                    key: key.into(),
                    value: ScalarValue::String("high".into()),
                },
            };
            let target_folder = if allowed {
                allowed_proj.clone()
            } else {
                forbidden_proj.clone()
            };
            let error = match mode {
                PlannerMode::Notes => engine
                    .list_notes(
                        ctx.clone(),
                        ReadRequest::Open {
                            query: NoteQuery {
                                tag: None,
                                folder: Some(target_folder),
                                recursive: true,
                                classes: DocClass::all(),
                                lifecycle: LifecycleMask::Active,
                                filter,
                                sort: SortSpec::new(vec![SortKey {
                                    column: SortColumn::UpdatedAt,
                                    direction: Direction::Desc,
                                }])
                                .unwrap(),
                                limit: PageLimit::new(10).unwrap(),
                            },
                            causal: CausalBasis::Await(AwaitWatermarks::default()),
                        },
                    )
                    .await
                    .unwrap_err(),
                PlannerMode::GraphSuperclusters => engine
                    .query_graph(
                        ctx.clone(),
                        GraphQuery {
                            tier: GraphTier::Superclusters,
                            filter,
                            causal: None,
                        },
                    )
                    .await
                    .unwrap_err(),
                PlannerMode::GraphLensProject => engine
                    .query_graph(
                        ctx.clone(),
                        GraphQuery {
                            tier: GraphTier::Lens {
                                cluster: None,
                                project: Some(target_folder),
                                tags: vec![],
                            },
                            filter,
                            causal: None,
                        },
                    )
                    .await
                    .unwrap_err(),
            };
            let expected = if allowed {
                DomainError::validation(ValidationReason::InvalidQuery)
            } else if matches!(mode, PlannerMode::GraphSuperclusters) {
                DomainError::AccessDenied
            } else {
                DomainError::ResourceNotFound
            };
            assert_eq!(
                error,
                PortError::Domain(expected),
                "mode={mode:?}, key={key}, allowed={allowed}: planner must authorize before schema validation"
            );
            let expected_taint = allowed || !matches!(mode, PlannerMode::GraphSuperclusters);
            assert_eq!(ctx.auth().taint().is_tainted(), expected_taint);
        }
    }

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn folder_by_path_ignores_trashed_collision_and_list_notes_hydrates_cover_page() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Shared).await;
    let (old_dir, old_rev) = create_folder(&store, &owner, None, "docs", false).await;
    store
        .set_folder_lifecycle(
            &scope,
            LeaseEpoch::new(1).unwrap(),
            &old_dir,
            &old_rev,
            Lifecycle::Trashed,
            owner.auth().principal(),
            None,
        )
        .await
        .unwrap();
    let (live_dir, live_rev) = create_folder(&store, &owner, None, "docs", true).await;
    let cover = create_note(
        &store,
        &owner,
        Some(live_dir.clone()),
        "cover",
        DocClass::UserDoc,
        "---\ntitle: Docs Cover\n---\nCover body\n".into(),
    )
    .await;
    let item = create_note(
        &store,
        &owner,
        Some(live_dir.clone()),
        "item",
        DocClass::UserDoc,
        "---\ntitle: Item\ntags: [Visible]\nstatus: ok\n---\nBody\n".into(),
    )
    .await;
    // Attach cover_note_id to the folder and issue a canonical folder mutation so the
    // revision metadata carries cover_note_id through the change stream.
    {
        let db = rusqlite::Connection::open(root.canonical()).unwrap();
        db.execute(
            "UPDATE folder_heads SET cover_note_id = ?1 WHERE space_id = ?2 AND folder_id = ?3",
            [
                cover.note.as_str(),
                scope.space_id.as_str(),
                live_dir.as_str(),
            ],
        )
        .unwrap();
    }
    let mut rename = mutation(
        &owner,
        RenameProject {
            folder: live_dir.clone(),
            project_slug: Some("docs".into()),
            display_name: Some("Docs".into()),
        },
    );
    rename.preconditions.revision = Some(live_rev);
    store.rename_project(owner.clone(), rename).await.unwrap();

    // Board/table view addressing the folder by path "/docs" must resolve cleanly
    // despite the trashed folder that previously held the same path.
    let view_key = ViewKey::from_bytes(rand16());
    let view_note = create_note(
        &store,
        &owner,
        None,
        "docs-view",
        DocClass::UserDoc,
        format!(
            "```nota\nid: {view_key}\ntype: table\nsource: {{scope: folder, folder: /docs}}\n```\n"
        ),
    )
    .await;

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();

    let result = engine
        .query_view(
            owner.clone(),
            ReadRequest::Open {
                query: ViewQuery {
                    view: ViewRef {
                        note: view_note.note,
                        key: view_key,
                    },
                    filter: empty_filter(),
                    sort: None,
                    group_by: None,
                    limit: PageLimit::new(20).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .expect("path source must resolve live folder despite trashed path collision");
    let returned: BTreeSet<_> = result
        .rows
        .items
        .iter()
        .map(|row| row.card.document.provenance().reference().note_id.clone())
        .collect();
    assert!(returned.contains(&cover.note));
    assert!(returned.contains(&item.note));

    // ProjectedNoteReadPort::list_notes populates FolderPage.page for a visible cover note.
    let read_port = ProjectedNoteReadPort::new(engine.clone());
    let query = NoteQuery {
        tag: None,
        folder: Some(live_dir.clone()),
        recursive: false,
        classes: DocClass::all(),
        lifecycle: LifecycleMask::Active,
        filter: empty_filter(),
        sort: SortSpec::new(vec![SortKey {
            column: SortColumn::UpdatedAt,
            direction: Direction::Desc,
        }])
        .unwrap(),
        limit: PageLimit::new(20).unwrap(),
    };
    let folder_page = read_port
        .list_notes(
            owner.clone(),
            ReadRequest::Open {
                query: query.clone(),
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(folder_page.total, 1);
    assert_eq!(folder_page.children.items.len(), 1);
    assert_eq!(folder_page.children.items[0].tags, ["visible"]);
    let project = notarium_core::model::FolderRef {
        space_id: scope.space_id.clone(),
        folder_id: live_dir.clone(),
    };
    let (counts, profile) =
        notarium_projections::measurement::measure(read_port.project_note_counts(
            owner.clone(),
            project.clone(),
            CausalBasis::Await(Default::default()),
            None,
        ))
        .await;
    let counts = counts.unwrap();
    assert_eq!(counts.counts.get(&DocClass::UserDoc), Some(&1));
    assert_eq!(counts.known_tags, ["visible"]);
    // The watermark and folder are the only SQL rows needed at this cut.
    // The direct tag dictionary only needs checkpoint bitmaps.
    assert_eq!(profile.aggregate.selects, 2);
    assert_eq!(profile.aggregate.rows, 2);
    assert_eq!(profile.dictionary.selects, 0);
    assert!(profile.aggregate.bitmap_lookups > 0);
    assert_eq!(profile.aggregate.class_intersections, DocClass::all().len());
    assert_eq!(profile.dictionary.class_intersections, 0);
    assert!(profile.dictionary.bitmap_lookups > 0);
    let mut filtered = query.clone();
    filtered.tag = Some("missing".to_owned());
    let empty = read_port
        .list_notes(
            owner.clone(),
            ReadRequest::Open {
                query: filtered,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(empty.total, 0);
    assert!(empty.children.items.is_empty());

    let cover_snapshot = folder_page
        .page
        .expect("visible folder cover note must be hydrated in FolderPage.page");
    assert_eq!(cover_snapshot.document.reference().note_id, cover.note);

    let mut pause = engine.pause_after_read_payload_for_test(&scope).unwrap();
    let request = read_port.list_notes(
        owner.clone(),
        ReadRequest::Open {
            query: query.clone(),
            causal: CausalBasis::Await(AwaitWatermarks::default()),
        },
    );
    let (archived, ()) = tokio::join!(request, async {
        tokio::time::timeout(
            Duration::from_secs(3),
            pause.reached_feed_boundary_for_test(),
        )
        .await
        .unwrap()
        .unwrap();
        set_space_lifecycle(&store, &owner, SpaceLifecycle::Archived).await;
        pause.resume_for_test().await.unwrap();
    });
    assert!(matches!(
        archived,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    set_space_lifecycle(&store, &owner, SpaceLifecycle::Active).await;

    // An unauthorized cover note (Profile for a Shared agent) must yield page = None.
    let secret_cover = create_note(
        &store,
        &owner,
        Some(live_dir.clone()),
        "profile-cover",
        DocClass::Profile,
        "---\ntitle: Private Profile\n---\nPrivate\n".into(),
    )
    .await;
    {
        let db = rusqlite::Connection::open(root.canonical()).unwrap();
        db.execute(
            "UPDATE folder_heads SET cover_note_id = ?1 WHERE space_id = ?2 AND folder_id = ?3",
            [
                secret_cover.note.as_str(),
                scope.space_id.as_str(),
                live_dir.as_str(),
            ],
        )
        .unwrap();
    }
    store
        .rename_project(
            owner.clone(),
            mutation(
                &owner,
                RenameProject {
                    folder: live_dir.clone(),
                    project_slug: Some("docs".into()),
                    display_name: Some("Docs Updated".into()),
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope).await;

    let shared_auth = owner
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes(rand16()),
            scope.space_id.clone(),
            ChatAudience::Shared,
            owner.auth().spaces().clone(),
        )
        .unwrap();
    let shared_ctx = SpaceContext::new(shared_auth, scope.clone(), budget()).unwrap();
    let shared_page = read_port
        .list_notes(
            shared_ctx,
            ReadRequest::Open {
                query: NoteQuery {
                    classes: BTreeSet::from([DocClass::UserDoc]),
                    ..query
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap();
    assert!(
        shared_page.page.is_none(),
        "unauthorized folder cover note must not be leaked in FolderPage.page"
    );

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn lagged_folder_visibility_yields_to_writers_and_rejects_a_mixed_head() {
    use std::{future::poll_fn, task::Poll};

    use notarium_core::{
        error::ValidationReason,
        ports::{GraphQuery, GraphTier},
    };

    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (project, _) = create_folder(&store, &owner, None, "project", true).await;
    let (sub, sub_rev) = create_folder(&store, &owner, Some(project.clone()), "sub", false).await;
    for i in 0..40 {
        create_note(
            &store,
            &owner,
            Some(sub.clone()),
            &format!("card-{i}"),
            DocClass::UserDoc,
            "Card".into(),
        )
        .await;
    }
    let mut grants = owner.auth().spaces().clone();
    grants.get_mut(&scope.space_id).unwrap().project_root = Some(project.clone());
    let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.auth().principal().clone(),
        GrantId::from_bytes(rand16()),
        grants,
        false,
    ));
    let reader = SpaceContext::new(auth, scope.clone(), budget()).unwrap();
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();
    let causal = CausalBasis::Await(AwaitWatermarks::default());
    let warm = engine
        .acquire_snapshot(reader.clone(), causal.clone())
        .await
        .unwrap();
    assert_eq!(warm.folder_subtree(&project).await.unwrap().count(), 40);

    let mut projection = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    let mut mv = mutation(
        &owner,
        MoveFolder {
            folder: sub,
            new_parent: None,
        },
    );
    mv.preconditions.revision = Some(sub_rev);
    store.move_folder(owner.clone(), mv).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), projection.reached())
        .await
        .expect("projector must stop before publishing the folder move")
        .unwrap();

    // The warm index is resident and the causal cut is already available.
    // The first poll must yield during live filtering after the folder move.
    let mut pending = engine.acquire_snapshot(reader.clone(), causal);
    poll_fn(|cx| {
        assert!(pending.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    tokio::time::timeout(
        Duration::from_secs(5),
        create_folder(&store, &owner, None, "writer-progress", false),
    )
    .await
    .expect("the canonical writer must commit while the bitmap scan is suspended");
    assert!(matches!(
        pending.await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::CursorStale
    ));

    // Restricted project-scoped readers are denied whole-Space Superclusters.
    let superclusters_err = engine
        .query_graph(
            reader.clone(),
            GraphQuery {
                tier: GraphTier::Superclusters,
                filter: empty_filter(),
                causal: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        superclusters_err,
        PortError::Domain(DomainError::AccessDenied)
    ));

    let graph = GraphQuery {
        tier: GraphTier::Lens {
            cluster: None,
            project: Some(project.clone()),
            tags: Vec::new(),
        },
        filter: empty_filter(),
        causal: None,
    };
    let cancelled = SpaceContext::new(reader.auth().clone(), scope.clone(), budget()).unwrap();
    let mut pending = engine.query_graph(cancelled.clone(), graph.clone());
    poll_fn(|cx| {
        assert!(pending.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    cancelled.budget.cancellation.cancel();
    assert!(matches!(pending.await, Err(PortError::Cancelled(_))));

    let result = engine.query_graph(reader, graph).await.unwrap();
    assert!(result.nodes.is_empty());
    assert_eq!(result.hidden_count, 0);
    assert_eq!(result.cut.projected_seq, warm.cut().projected_seq);
    assert_eq!(
        result.cut.canonical_seq,
        store.read_space(&scope.space_id).await.unwrap().last_seq
    );
    drop(projection);
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn ryow_exact_falls_back_to_wait_on_intervening_schema_or_folder_mutation() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (folder_a, _) = create_folder(&store, &owner, None, "a", false).await;
    let (folder_b, _) = create_folder(&store, &owner, None, "b", false).await;
    let (sub, sub_rev) = create_folder(&store, &owner, Some(folder_a.clone()), "sub", false).await;
    let view_key = ViewKey::from_bytes(rand16());
    let view_note = create_note(
        &store,
        &owner,
        None,
        "ryow-view",
        DocClass::UserDoc,
        format!(
            "```nota\nid: {view_key}\ntype: table\nsource: {{scope: folder, folder: {folder_b}, recursive: true}}\n```\n"
        ),
    )
    .await;
    let card = create_note(
        &store,
        &owner,
        Some(sub.clone()),
        "card",
        DocClass::UserDoc,
        "---\ntitle: Card\nrank: 1\n---\nBody\n".into(),
    )
    .await;

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();

    // Pause projection so both the folder move and subsequent note edit stay ahead of base_seq.
    let mut pause = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    let mut mv = mutation(
        &owner,
        MoveFolder {
            folder: sub,
            new_parent: Some(folder_b.clone()),
        },
    );
    mv.preconditions.revision = Some(sub_rev);
    store.move_folder(owner.clone(), mv).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), pause.reached())
        .await
        .unwrap()
        .unwrap();

    // Edit the card after the intervening folder move and request Exact with ONLY the edit receipt.
    let old_carrier = "---\ntitle: Card\nrank: 1\n---\nBody\n";
    let body = notarium_syntax::frontmatter::analyze(old_carrier, DocClass::UserDoc)
        .unwrap()
        .carrier
        .body;
    let plan = notarium_syntax::patch::plan(
        old_carrier,
        body,
        vec![(CarrierEditOrigin::Body, body, "Edited\n".into())],
    )
    .unwrap();
    let mut edit = mutation(
        &owner,
        EditNote {
            note: card.note.clone(),
            plan,
        },
    );
    edit.preconditions.revision = Some(card.revision);
    let edited = store.edit_note(owner.clone(), edit).await.unwrap();

    let query = ViewQuery {
        view: ViewRef {
            note: view_note.note.clone(),
            key: view_key.clone(),
        },
        filter: empty_filter(),
        sort: None,
        group_by: None,
        limit: PageLimit::new(20).unwrap(),
    };
    let mut short_ctx = owner.clone();
    short_ctx.budget.remaining = Duration::from_millis(80);
    let res = engine
        .query_view(
            short_ctx,
            ReadRequest::Open {
                query: query.clone(),
                causal: CausalBasis::Exact(ReceiptSet::new([edited.receipt.clone()]).unwrap()),
            },
        )
        .await;
    assert!(
        matches!(res, Err(PortError::DeadlineExceeded(_))),
        "intervening folder mutation must force wait-only fallback instead of stale overlay: {res:?}"
    );
    drop(pause);
    let settled = engine
        .query_view(
            owner.clone(),
            ReadRequest::Open {
                query: query.clone(),
                causal: CausalBasis::Exact(ReceiptSet::new([edited.receipt]).unwrap()),
            },
        )
        .await
        .unwrap();
    assert_eq!(settled.rows.items.len(), 1);
    assert_eq!(
        settled.rows.items[0]
            .card
            .document
            .provenance()
            .reference()
            .note_id,
        card.note
    );

    // Repeat the same wait-only check for an intervening space_field_schemas update.
    let mut pause2 = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    store
        .update_space_schema(
            owner.clone(),
            mutation(
                &owner,
                UpdateSpaceSchema {
                    schema_note: NoteId::from_bytes(rand16()),
                    parent: None,
                    slug: "schema".into(),
                    carrier: "---\ntitle: Schema\n---\n".into(),
                    schema: BTreeMap::from([(
                        "rank".into(),
                        FieldSchema {
                            kind: FieldType::Scalar(ScalarType::Number),
                            nullable: false,
                        },
                    )]),
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), pause2.reached())
        .await
        .unwrap()
        .unwrap();
    let edited2 = create_note(
        &store,
        &owner,
        Some(folder_b),
        "card2",
        DocClass::UserDoc,
        "---\ntitle: Card2\nrank: 2\n---\n".into(),
    )
    .await;
    let receipt2 = notarium_core::receipt::MutationReceiptToken::new(
        scope.clone(),
        store.read_space(&scope.space_id).await.unwrap().last_seq,
    )
    .unwrap();
    let mut short_ctx = owner.clone();
    short_ctx.budget.remaining = Duration::from_millis(80);
    let res2 = engine
        .query_view(
            short_ctx,
            ReadRequest::Open {
                query,
                causal: CausalBasis::Exact(ReceiptSet::new([receipt2]).unwrap()),
            },
        )
        .await;
    assert!(
        matches!(res2, Err(PortError::DeadlineExceeded(_))),
        "intervening schema mutation must force wait-only fallback: {res2:?}"
    );
    let _ = edited2;
    drop(pause2);
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn per_space_event_channels_isolate_bursts_and_purge_scrubs_board_deltas() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope_a, _owner_a) = open_space(&store, SpaceKind::Personal).await;
    let (scope_b, owner_b) = open_space(&store, SpaceKind::Personal).await;
    let key_b = ViewKey::from_bytes(rand16());
    let board_b = create_note(
        &store,
        &owner_b,
        None,
        "board-b",
        DocClass::UserDoc,
        format!("```nota\nid: {key_b}\ntype: board\ngroup_by: status\n```\n"),
    )
    .await;
    let card_b = create_note(
        &store,
        &owner_b,
        None,
        "card-b",
        DocClass::UserDoc,
        "---\ntitle: Sensitive Card\nstatus: todo\n---\n".into(),
    )
    .await;
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope_a).await;
    sync(&store, &runtime, &scope_b).await;

    let engine = runtime.engine();
    let bus = engine.event_bus();
    let head_a = store.read_space(&scope_a.space_id).await.unwrap().last_seq;
    let head_b = store.read_space(&scope_b.space_id).await.unwrap().last_seq;
    let mut stream_b = bus
        .subscribe(
            owner_b.clone(),
            ChangeCursor {
                scope: scope_b.clone(),
                after: head_b,
            },
        )
        .await
        .unwrap();

    // Flood Space A with > 300 events (exceeding the 256-slot per-Space ring buffer).
    for _ in 0..300 {
        bus.publish(
            event_pub_ctx(),
            SpaceEvent {
                scope: scope_a.clone(),
                seq: head_a,
                kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Active),
            },
        )
        .await
        .unwrap();
    }

    // Space B must receive its exact Job event at the same floor seq without lagging.
    let job_id = JobId::from_bytes(rand16());
    bus.publish(
        event_pub_ctx(),
        SpaceEvent {
            scope: scope_b.clone(),
            seq: head_b,
            kind: SpaceEventKind::Job(ContentJob {
                id: job_id.clone(),
                kind: ContentJobKind::Reindex,
                state: JobState::Queued,
                completed_units: 0,
                total_units: None,
                lease: LeaseEpoch::new(1).unwrap(),
                import_diagnostic: Some(notarium_core::ports::ImportDiagnostic {
                    reason: notarium_core::error::ValidationReason::InvalidArchive,
                    path: Some("private.md".into()),
                }),
                artifacts: Vec::new(),
            }),
        },
    )
    .await
    .unwrap();
    let got_job = tokio::time::timeout(Duration::from_secs(3), stream_b.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(got_job.kind, SpaceEventKind::Job(job) if job.id == job_id && job.import_diagnostic.is_none())
    );
    assert_eq!(got_job.seq, head_b);

    // Same-seq Lifecycle(Closing) event must also be delivered cleanly.
    bus.publish(
        event_pub_ctx(),
        SpaceEvent {
            scope: scope_b.clone(),
            seq: head_b,
            kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Closing),
        },
    )
    .await
    .unwrap();
    let got_lifecycle = tokio::time::timeout(Duration::from_secs(3), stream_b.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        got_lifecycle.kind,
        SpaceEventKind::Lifecycle(SpaceLifecycle::Closing)
    ));

    // Queue a BoardDelta in Space B's broadcast ring, then purge card_b before
    // polling stream_b. Purge must scrub the queued BoardDelta payload in RAM.
    let next_b = create_note(
        &store,
        &owner_b,
        None,
        "after-b",
        DocClass::UserDoc,
        "---\nstatus: todo\n---\n".into(),
    )
    .await;
    sync(&store, &runtime, &scope_b).await;
    let after_seq = store.read_space(&scope_b.space_id).await.unwrap().last_seq;
    let mut idle_stream = bus
        .subscribe(
            owner_b.clone(),
            ChangeCursor {
                scope: scope_b.clone(),
                after: after_seq,
            },
        )
        .await
        .unwrap();
    bus.publish(
        event_pub_ctx(),
        SpaceEvent {
            scope: scope_b.clone(),
            seq: after_seq,
            kind: SpaceEventKind::Board(BoardDelta {
                scope: scope_b.clone(),
                seq: after_seq,
                view: ViewRef {
                    note: board_b.note.clone(),
                    key: key_b.clone(),
                },
                groups: vec![GroupCount {
                    group: GroupKey::Value(ScalarValue::String("todo".into())),
                    count: 2,
                }],
                ranks: vec![(card_b.note.clone(), "000000000001".into())],
            }),
        },
    )
    .await
    .unwrap();
    store
        .delete_note(
            owner_b.clone(),
            mutation(
                &owner_b,
                DeleteNote {
                    note: card_b.note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope_b).await;
    let next_event = tokio::time::timeout(Duration::from_secs(3), idle_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        !matches!(next_event.kind, SpaceEventKind::Board(_)),
        "purged board delta must be scrubbed from the SpaceEventBus ring buffer"
    );
    let _ = next_b;

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn shared_space_personal_chat_does_not_leak_and_exact_number_board_parity() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner_a) = open_space(&store, SpaceKind::Shared).await;
    let owner_b = owner_ctx(&scope, &PrincipalId::from_bytes(rand16()));
    let (project, proj_rev) = create_folder(&store, &owner_a, None, "proj", true).await;

    // 1. ExactNumber 1 vs 1.0 parity on board grouping + trashed ancestor view rejection.
    let key = ViewKey::from_bytes(rand16());
    let board = create_note(
        &store,
        &owner_a,
        Some(project.clone()),
        "num-board",
        DocClass::UserDoc,
        format!(
            "```nota\nid: {key}\ntype: board\nsource: {{scope: folder, folder: {project}}}\nfilter: {{exists: tier}}\ngroup_by: tier\noptions: {{columns: [1]}}\n```\n"
        ),
    )
    .await;
    let card_int = create_note(
        &store,
        &owner_a,
        Some(project.clone()),
        "card-int",
        DocClass::UserDoc,
        "---\ntitle: Int\ntier: 1\n---\n".into(),
    )
    .await;
    let card_float = create_note(
        &store,
        &owner_a,
        Some(project.clone()),
        "card-float",
        DocClass::UserDoc,
        "---\ntitle: Float\ntier: 1.0\n---\n".into(),
    )
    .await;

    // 2. Incoming link pagination skips unauthorized sources outside project_root.
    let target = create_note(
        &store,
        &owner_a,
        Some(project.clone()),
        "link-target",
        DocClass::UserDoc,
        "# Target\n".into(),
    )
    .await;
    for i in 0..2 {
        create_note(
            &store,
            &owner_a,
            None,
            &format!("hidden-src-{i}"),
            DocClass::UserDoc,
            format!("[[{}]]\n", target.note),
        )
        .await;
    }
    let visible_src = create_note(
        &store,
        &owner_a,
        Some(project.clone()),
        "visible-src",
        DocClass::UserDoc,
        format!("[[{}]]\n", target.note),
    )
    .await;

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();

    // Both `tier: 1` and `tier: 1.0` must collapse into the single column `1` and accept board ranking.
    let view_ref = ViewRef {
        note: board.note.clone(),
        key: key.clone(),
    };
    let moved = engine
        .move_board_card(
            owner_a.clone(),
            mutation(
                &owner_a,
                MoveBoardCard {
                    view: view_ref.clone(),
                    note: card_float.note.clone(),
                    group: GroupKey::Value(ScalarValue::Number(ExactNumber::new(
                        serde_json::Number::from_f64(1.0).unwrap(),
                    ))),
                    before: Some(RankNeighbor {
                        note: card_int.note.clone(),
                        expected_rank: RankExpectation::Absent,
                    }),
                    after: None,
                    fields: BTreeMap::from([(
                        "tier".into(),
                        Some(YamlValue::Number(ExactNumber::new(
                            serde_json::Number::from_f64(1.0).unwrap(),
                        ))),
                    )]),
                    expected_note: card_float.revision,
                    expected_view: board.revision,
                    expected_rank: RankExpectation::Absent,
                },
            ),
        )
        .await
        .expect("board move with 1.0 must match integer group 1");
    sync(&store, &runtime, &scope).await;
    let result = engine
        .query_view(
            owner_a.clone(),
            ReadRequest::Open {
                query: ViewQuery {
                    view: view_ref.clone(),
                    filter: empty_filter(),
                    sort: None,
                    group_by: None,
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(result.groups.len(), 1);
    assert_eq!(result.groups[0].count, 2);
    assert_eq!(
        result.rows.items[0]
            .card
            .document
            .provenance()
            .reference()
            .note_id,
        card_float.note,
        "ranked card (1.0) moved before card_int (1) must sort first inside column 1"
    );
    assert_eq!(
        result.rows.items[0].rank.as_deref(),
        Some(moved.value.rank.as_str())
    );
    assert_eq!(
        result.rows.items[1]
            .card
            .document
            .provenance()
            .reference()
            .note_id,
        card_int.note,
        "card_int (1) must appear second in the same canonical column 1"
    );
    assert!(result.rows.items[1].rank.is_some());

    // Incoming link pagination for a project-scoped reader with limit = 1 must skip
    // both unauthorized root sources and return visible_src on the first page.
    let scoped_grants = BTreeMap::from([(
        scope.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: DocClass::all(),
            write_classes: BTreeSet::new(),
            project_root: Some(project.clone()),
        },
    )]);
    let scoped_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            PrincipalId::from_bytes(rand16()),
            GrantId::from_bytes(rand16()),
            scoped_grants,
            false,
        )),
        scope.clone(),
        budget(),
    )
    .unwrap();
    let incoming = LinkReadPort::note_links(
        engine.as_ref(),
        scoped_ctx,
        target.note.clone(),
        NoteLinkDirection::Incoming,
        None,
        PageLimit::new(1).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(incoming.links.len(), 1);
    assert_eq!(incoming.links[0].source, visible_src.note);

    // 3. Personal chat activity in a Shared Space must not leak to another full-Space owner.
    let head = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let mut stream_b = engine
        .event_bus()
        .subscribe(
            owner_b.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after: head,
            },
        )
        .await
        .unwrap();
    let thread = ChatThreadId::from_bytes(rand16());
    store
        .create_chat(
            owner_a.clone(),
            mutation(
                &owner_a,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_a.auth().principal().clone(),
                    project_folder: None,
                    title: "Owner A private thread".into(),
                },
            ),
        )
        .await
        .unwrap();
    store
        .append_chat(
            owner_a.clone(),
            mutation(
                &owner_a,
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
                    body: ChatInputBody::Text("Private message".into()),
                    referenced_notes: vec![NoteRef {
                        space_id: scope.space_id.clone(),
                        note_id: target.note,
                    }],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), stream_b.next())
            .await
            .is_err(),
        "Shared Space full-Space owner B must receive zero events for owner A's Personal chat thread"
    );

    use notarium_core::ports::{ChangeBroadcast, ChangeRead, ChangeReadResult, EntityId};
    let read_port = ProjectedNoteReadPort::new(engine.clone());
    let through = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let seed = ChangeRead::Seed {
        scope: scope.clone(),
        cutoff: Some(through),
        limit: PageLimit::new(50).unwrap(),
    };
    for (reader, visible) in [(&owner_a, true), (&owner_b, false)] {
        let ChangeReadResult::Seed(page) = read_port
            .read_changes(reader.clone(), seed.clone())
            .await
            .unwrap()
        else {
            panic!("expected seed page")
        };
        assert_eq!(page.threads.iter().any(|row| row.id == thread), visible);
        let ChangeReadResult::Log(page) = read_port
            .recent_activity(
                reader.clone(),
                ChangeRead::Log {
                    after: ChangeCursor {
                        scope: scope.clone(),
                        after: head,
                    },
                    through,
                    limit: PageLimit::new(50).unwrap(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected log page")
        };
        assert_eq!(
            page.changes
                .iter()
                .any(|row| row.entity == EntityId::Thread(thread.clone())),
            visible
        );
    }
    let ChangeReadResult::Seed(service) = store.catch_up(projection_ctx(), seed).await.unwrap()
    else {
        panic!("expected service seed page")
    };
    assert!(service.threads.iter().any(|row| row.id == thread));

    // 4. Trashing a folder containing a view carrier must reject query_view even for project_root: None.
    store
        .set_folder_lifecycle(
            &scope,
            LeaseEpoch::new(1).unwrap(),
            &project,
            &proj_rev,
            Lifecycle::Trashed,
            owner_a.auth().principal(),
            None,
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope).await;
    let trashed_view = engine
        .query_view(
            owner_a,
            ReadRequest::Open {
                query: ViewQuery {
                    view: view_ref,
                    filter: empty_filter(),
                    sort: None,
                    group_by: None,
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await;
    assert!(
        matches!(
            trashed_view,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "view note under a trashed ancestor must be rejected even with project_root: None: {trashed_view:?}"
    );

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn security_admission_and_lifecycle_regressions() {
    use notarium_core::error::ValidationReason;

    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner_a) = open_space(&store, SpaceKind::Shared).await;
    let (project_a, _) = create_folder(&store, &owner_a, None, "project-a", true).await;

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();

    let scoped_grants = BTreeMap::from([(
        scope.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: Some(project_a.clone()),
        },
    )]);
    let scoped_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            PrincipalId::from_bytes(rand16()),
            GrantId::from_bytes(rand16()),
            scoped_grants,
            false,
        )),
        scope.clone(),
        budget(),
    )
    .unwrap();

    let card = create_note(
        &store,
        &owner_a,
        Some(project_a.clone()),
        "card-a",
        DocClass::UserDoc,
        "---\nstatus: todo\n---\n# Card A\n".into(),
    )
    .await;
    sync(&store, &runtime, &scope).await;
    let head_before_archive = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let cut_before_shutdown = engine
        .wait_for_projected(&scope, head_before_archive, &budget())
        .await
        .unwrap();

    // 1. Project-scoped subscriber must receive Lifecycle(Closing) even after the Space
    //    transitions out of SpaceLifecycle::Active.
    let bus = engine.event_bus();
    let mut project_stream = bus
        .subscribe(
            scoped_ctx.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after: head_before_archive,
            },
        )
        .await
        .unwrap();
    let mut pause = engine.pause_after_read_payload_for_test(&scope).unwrap();
    let hydrate = engine.hydrate(
        owner_a.clone(),
        cut_before_shutdown.clone(),
        vec![card.note.clone(); 201],
    );
    let (archived, ()) = tokio::join!(hydrate, async {
        tokio::time::timeout(
            Duration::from_secs(3),
            pause.reached_feed_boundary_for_test(),
        )
        .await
        .unwrap()
        .unwrap();
        set_space_lifecycle(&store, &owner_a, SpaceLifecycle::Archived).await;
        assert_eq!(
            store.read_space(&scope.space_id).await.unwrap().last_seq,
            head_before_archive
        );
        pause.resume_for_test().await.unwrap();
    });
    assert!(matches!(
        archived,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    bus.publish(
        event_pub_ctx(),
        SpaceEvent {
            scope: scope.clone(),
            seq: head_before_archive,
            kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Closing),
        },
    )
    .await
    .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(3), project_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            received.kind,
            SpaceEventKind::Lifecycle(SpaceLifecycle::Closing)
        ),
        "project-scoped subscriber must receive Lifecycle(Closing) when Space is non-active"
    );

    // Restore Space to Active so shutdown admission checks are isolated from archive state.
    set_space_lifecycle(&store, &owner_a, SpaceLifecycle::Active).await;

    // 2. After projector shutdown (`publication_closed == true`), StructuralReadPort::hydrate
    //    must fail closed with NotReady instead of serving canonical fallback.
    runtime.shutdown().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), project_stream.next())
            .await
            .expect("idle subscription must end at runtime shutdown")
            .unwrap()
            .is_none()
    );
    let hydrated_after_shutdown = StructuralReadPort::hydrate(
        engine.as_ref(),
        owner_a,
        cut_before_shutdown,
        vec![card.note],
    )
    .await;
    assert!(
        matches!(
            hydrated_after_shutdown,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::NotReady
        ),
        "StructuralReadPort::hydrate must fail closed with NotReady after shutdown, got {hydrated_after_shutdown:?}"
    );

    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn personal_chat_audience_isolation_and_deferred_backlink_taint() {
    use notarium_core::ports::{ChangeRead, ChangeReadResult, ChatRead, EntityId};

    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope_a, owner_a) = open_space(&store, SpaceKind::Shared).await;
    let (scope_a_personal, owner_a_personal) = open_space(&store, SpaceKind::Personal).await;
    let (scope_b, owner_b_home) = open_space(&store, SpaceKind::Personal).await;
    let principal_a = owner_a.auth().principal().clone();
    let principal_a_personal = owner_a_personal.auth().principal().clone();
    let principal_b = owner_b_home.auth().principal().clone();
    let owner_b_in_a = owner_ctx(&scope_a, &principal_b);

    let target_a = create_note(
        &store,
        &owner_a,
        None,
        "target-a",
        DocClass::UserDoc,
        "# Target A\n".into(),
    )
    .await;
    let target_b = create_note(
        &store,
        &owner_b_home,
        None,
        "target-b",
        DocClass::UserDoc,
        "# Target B\n".into(),
    )
    .await;

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    sync(&store, &runtime, &scope_a).await;
    sync(&store, &runtime, &scope_a_personal).await;
    sync(&store, &runtime, &scope_b).await;

    let head_a_before = store.read_space(&scope_a.space_id).await.unwrap().last_seq;
    let thread = ChatThreadId::from_bytes(rand16());
    store
        .create_chat(
            owner_a.clone(),
            mutation(
                &owner_a,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: principal_a.clone(),
                    project_folder: None,
                    title: "Owner A private thread".into(),
                },
            ),
        )
        .await
        .unwrap();
    let appended = store
        .append_chat(
            owner_a.clone(),
            mutation(
                &owner_a,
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
                    body: ChatInputBody::Text("Mentions note A".into()),
                    referenced_notes: vec![NoteRef {
                        space_id: scope_a.space_id.clone(),
                        note_id: target_a.note.clone(),
                    }],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope_a).await;
    let head_a_after = store.read_space(&scope_a.space_id).await.unwrap().last_seq;

    // Cross-space chat backlink from a Personal Space referencing target_b in scope_b.
    let owner_a_cross_grants = BTreeMap::from([
        (
            scope_a_personal.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
        (
            scope_b.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: DocClass::all(),
                write_classes: Default::default(),
                project_root: None,
            },
        ),
    ]);
    let owner_a_cross = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            principal_a_personal.clone(),
            GrantId::from_bytes(rand16()),
            owner_a_cross_grants,
            false,
        )),
        scope_a_personal.clone(),
        budget(),
    )
    .unwrap();
    let cross_thread = ChatThreadId::from_bytes(rand16());
    store
        .create_chat(
            owner_a_cross.clone(),
            mutation(
                &owner_a_cross,
                CreateChat {
                    thread: cross_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: principal_a_personal,
                    project_folder: None,
                    title: "Cross-space private thread".into(),
                },
            ),
        )
        .await
        .unwrap();
    store
        .append_chat(
            owner_a_cross.clone(),
            mutation(
                &owner_a_cross,
                AppendChat {
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    egress_delta: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: cross_thread,
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Mentions foreign note B".into()),
                    referenced_notes: vec![NoteRef {
                        space_id: scope_b.space_id.clone(),
                        note_id: target_b.note.clone(),
                    }],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope_a_personal).await;

    let full_grants_a = BTreeMap::from([(
        scope_a.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
    )]);
    let human_a = EngineAuthContext::for_human(VerifiedHuman::attest(
        principal_a.clone(),
        GrantId::from_bytes(rand16()),
        full_grants_a.clone(),
        false,
    ));
    let shared_agent_a = SpaceContext::new(
        human_a
            .for_agent_run(
                AgentRunId::from_bytes(rand16()),
                scope_a.space_id.clone(),
                ChatAudience::Shared,
                full_grants_a.clone(),
            )
            .unwrap(),
        scope_a.clone(),
        budget(),
    )
    .unwrap();
    let personal_agent_a = SpaceContext::new(
        human_a
            .for_agent_run(
                AgentRunId::from_bytes(rand16()),
                scope_a.space_id.clone(),
                ChatAudience::Personal,
                full_grants_a,
            )
            .unwrap(),
        scope_a.clone(),
        budget(),
    )
    .unwrap();

    let read_req = ChatRead {
        thread: thread.clone(),
        leaf: appended.value.seq,
        before: None,
        after: None,
        max_entries: PageLimit::new(10).unwrap(),
    };
    assert!(
        store
            .read_chat(owner_a.clone(), read_req.clone())
            .await
            .is_ok()
    );
    assert!(
        store
            .read_chat(personal_agent_a.clone(), read_req.clone())
            .await
            .is_ok()
    );
    assert!(matches!(
        store
            .read_chat(owner_b_in_a.clone(), read_req.clone())
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store.read_chat(shared_agent_a.clone(), read_req).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    let await_all = CausalBasis::Await(AwaitWatermarks::default());
    assert_eq!(
        LinkReadPort::chat_backlinks(
            engine.as_ref(),
            owner_a.clone(),
            target_a.note.clone(),
            await_all.clone(),
        )
        .await
        .unwrap()
        .len(),
        1
    );
    assert_eq!(
        LinkReadPort::chat_backlinks(
            engine.as_ref(),
            personal_agent_a,
            target_a.note.clone(),
            await_all.clone(),
        )
        .await
        .unwrap()
        .len(),
        1
    );
    assert!(
        LinkReadPort::chat_backlinks(
            engine.as_ref(),
            owner_b_in_a,
            target_a.note.clone(),
            await_all.clone(),
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(
        LinkReadPort::chat_backlinks(
            engine.as_ref(),
            shared_agent_a.clone(),
            target_a.note.clone(),
            await_all.clone(),
        )
        .await
        .unwrap()
        .is_empty()
    );

    let ChangeReadResult::Log(log_page) = ProjectedNoteReadPort::new(engine.clone())
        .recent_activity(
            shared_agent_a,
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: scope_a.clone(),
                    after: head_a_before,
                },
                through: head_a_after,
                limit: PageLimit::new(50).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected log page");
    };
    assert!(
        !log_page
            .changes
            .iter()
            .any(|row| row.entity == EntityId::Thread(thread.clone())),
        "Shared-audience agent must not observe Personal thread changes in recent_activity"
    );

    let cross_grants_b = BTreeMap::from([
        (
            scope_b.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
        (
            scope_a_personal.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: DocClass::all(),
                write_classes: Default::default(),
                project_root: None,
            },
        ),
    ]);
    let human_b = EngineAuthContext::for_human(VerifiedHuman::attest(
        principal_b,
        GrantId::from_bytes(rand16()),
        cross_grants_b.clone(),
        false,
    ));
    let agent_b_in_b = SpaceContext::new(
        human_b
            .for_agent_run(
                AgentRunId::from_bytes(rand16()),
                scope_b.space_id.clone(),
                ChatAudience::Personal,
                cross_grants_b,
            )
            .unwrap(),
        scope_b.clone(),
        budget(),
    )
    .unwrap();
    assert!(!agent_b_in_b.auth().taint().is_tainted());
    let backlinks_b = LinkReadPort::chat_backlinks(
        engine.as_ref(),
        agent_b_in_b.clone(),
        target_b.note,
        await_all,
    )
    .await
    .unwrap();
    assert!(backlinks_b.is_empty());
    assert!(
        !agent_b_in_b.auth().taint().is_tainted(),
        "hidden foreign Personal chat candidate must not taint caller"
    );

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn event_scrub_on_redact_chat_and_restricted_subscriber_floor() {
    use notarium_core::ports::{ChatRead, EntityId, PortStream, RedactChatEntry};

    async fn next_data(stream: &mut dyn PortStream<SpaceEvent>) -> SpaceEvent {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            if !matches!(event.kind, SpaceEventKind::GraphSettled { .. }) {
                return event;
            }
        }
    }

    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let note = create_note(
        &store,
        &owner,
        None,
        "linked",
        DocClass::UserDoc,
        "# Linked\n".into(),
    )
    .await;
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    sync(&store, &runtime, &scope).await;
    let base_head = store.read_space(&scope.space_id).await.unwrap().last_seq;

    let thread = ChatThreadId::from_bytes(rand16());
    store
        .create_chat(
            owner.clone(),
            mutation(
                &owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.auth().principal().clone(),
                    project_folder: None,
                    title: "Scrub test".into(),
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope).await;
    let pre_append_head = store.read_space(&scope.space_id).await.unwrap().last_seq;

    let bus = engine.event_bus();
    let mut owner_stream = bus
        .subscribe(
            owner.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after: pre_append_head,
            },
        )
        .await
        .unwrap();
    let restricted_grants = BTreeMap::from([(
        scope.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: [DocClass::UserDoc].into_iter().collect(),
            write_classes: Default::default(),
            project_root: None,
        },
    )]);
    let restricted_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            PrincipalId::from_bytes(rand16()),
            GrantId::from_bytes(rand16()),
            restricted_grants,
            false,
        )),
        scope.clone(),
        budget(),
    )
    .unwrap();
    let mut restricted_stream = bus
        .subscribe(
            restricted_ctx,
            ChangeCursor {
                scope: scope.clone(),
                after: base_head,
            },
        )
        .await
        .unwrap();

    let appended = store
        .append_chat(
            owner.clone(),
            mutation(
                &owner,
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
                    body: ChatInputBody::Text("Sensitive secret".into()),
                    referenced_notes: vec![NoteRef {
                        space_id: scope.space_id.clone(),
                        note_id: note.note,
                    }],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope).await;

    let branch = store
        .read_chat(
            owner.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: appended.value.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap();

    let mut pause = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    let redacted = store
        .redact_chat_entry(
            owner.clone(),
            mutation(
                &owner,
                RedactChatEntry {
                    thread,
                    entry: appended.value.seq,
                    expected_thread_revision: branch.thread.revision,
                },
            ),
        )
        .await
        .unwrap();
    let held = tokio::time::timeout(Duration::from_secs(3), pause.reached())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.last_seq, redacted.receipt.seq());

    // The append is queued, but the live erasure floor now exceeds the admitted cut.
    let mut next = Box::pin(next_data(owner_stream.as_mut()));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut next)
            .await
            .is_err(),
        "a refresh must wait for the redaction to become readable"
    );
    let tail = tokio::time::timeout(
        Duration::from_secs(3),
        create_note(
            &store,
            &owner,
            None,
            "after-redaction",
            DocClass::UserDoc,
            "After".into(),
        ),
    )
    .await
    .expect("waiting for projection must release the live read permit");
    pause.resume_for_test().await.unwrap();
    sync(&store, &runtime, &scope).await;

    let first_event = tokio::time::timeout(Duration::from_secs(3), next)
        .await
        .unwrap();
    assert_eq!(first_event.seq, redacted.receipt.seq());
    assert!(
        matches!(first_event.kind, SpaceEventKind::ResyncRequired),
        "pure RedactChatEntry must scrub queued Changed events into ResyncRequired, got: {first_event:?}"
    );

    let following = tokio::time::timeout(Duration::from_secs(3), next_data(owner_stream.as_mut()))
        .await
        .unwrap();
    assert!(
        matches!(following.kind, SpaceEventKind::Changed(change)
            if change.entity == EntityId::Note(tail.note)),
        "a refresh must not skip the following change"
    );

    let restricted_event = tokio::time::timeout(Duration::from_secs(3), restricted_stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        restricted_event.kind,
        SpaceEventKind::ResyncRequired
    ));
    assert_eq!(
        restricted_event.seq, base_head,
        "restricted subscriber must not observe global projected_seq in ResyncRequired"
    );

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn external_wikilinks_matching_local_paths_and_titles_create_no_graph_edges() {
    use notarium_core::ports::{GraphNodeId, GraphQuery, GraphTier};

    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (folder, _) = create_folder(&store, &owner, None, "p", false).await;
    for (slug, title) in [("a", "Other"), ("mail", "mailto:a@example.org")] {
        create_note(
            &store,
            &owner,
            Some(folder.clone()),
            slug,
            DocClass::UserDoc,
            format!("# {title}\n"),
        )
        .await;
    }
    let internal = create_note(
        &store,
        &owner,
        Some(folder),
        "release",
        DocClass::UserDoc,
        "# X:v3\n".into(),
    )
    .await;
    let source = create_note(
        &store,
        &owner,
        None,
        "source",
        DocClass::UserDoc,
        "[[//P/A]] [[mailto:a@example.org|Mail]] [[/P/X:v3|Notes]]".into(),
    )
    .await;
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();
    let outgoing = engine
        .note_links(
            owner.clone(),
            &source.note,
            NoteLinkDirection::Outgoing,
            None,
            PageLimit::new(8).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(outgoing.links.len(), 1);
    assert_eq!(outgoing.links[0].raw_target, "/P/X:v3");
    assert_eq!(outgoing.links[0].target.as_ref(), Some(&internal.note));
    let graph = engine
        .query_graph(
            owner,
            GraphQuery {
                tier: GraphTier::Neighborhood {
                    note: source.note.clone(),
                    hops: 1,
                },
                filter: empty_filter(),
                causal: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(graph.edges.len(), 1);
    assert_eq!(graph.edges[0].source, GraphNodeId::Note(source.note));
    assert_eq!(graph.edges[0].target, GraphNodeId::Note(internal.note));
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn bare_folder_ids_never_resolve_to_notes_during_cold_build_or_replay() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (folder, _) = create_folder(&store, &owner, None, "p", false).await;
    let target = create_note(
        &store,
        &owner,
        Some(folder.clone()),
        folder.as_str(),
        DocClass::UserDoc,
        "# Named after a folder\n".into(),
    )
    .await;
    let qualified = format!("./{folder}");
    let create_source = async |slug: &str| {
        create_note(
            &store,
            &owner,
            Some(folder.clone()),
            slug,
            DocClass::UserDoc,
            format!("[[ {folder} |Folder]] [[{qualified}|Note]]\n"),
        )
        .await
    };
    let cold = create_source("cold").await;
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    let check = async |source: NoteRevision, expected_backlinks: usize| {
        sync(&store, &runtime, &scope).await;
        let outgoing = engine
            .note_links(
                owner.clone(),
                &source.note,
                NoteLinkDirection::Outgoing,
                None,
                PageLimit::new(8).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(outgoing.links.len(), 2);
        assert_eq!(outgoing.links[0].raw_target, folder.as_str());
        assert_eq!(outgoing.links[0].target, None);
        assert_eq!(outgoing.links[1].raw_target, qualified);
        assert_eq!(outgoing.links[1].target.as_ref(), Some(&target.note));
        let incoming = engine
            .note_links(
                owner.clone(),
                &target.note,
                NoteLinkDirection::Incoming,
                None,
                PageLimit::new(8).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(incoming.links.len(), expected_backlinks);
        assert!(
            incoming
                .links
                .iter()
                .all(|link| link.raw_target == qualified)
        );
    };
    check(cold, 1).await;
    check(create_source("replay").await, 2).await;
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn live_single_purge_recovers_incrementally_without_reading_surviving_blobs() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (parent_folder, _) = create_folder(&store, &owner, None, "parent", false).await;
    let (child_folder, _) =
        create_folder(&store, &owner, Some(parent_folder.clone()), "child", false).await;

    let victim = create_note(
        &store,
        &owner,
        Some(child_folder.clone()),
        "shared-topic",
        DocClass::UserDoc,
        "# Shared Topic\n".into(),
    )
    .await;
    let fallback = create_note(
        &store,
        &owner,
        Some(parent_folder.clone()),
        "shared-topic",
        DocClass::UserDoc,
        "# Shared Topic\n".into(),
    )
    .await;
    let linker = create_note(
        &store,
        &owner,
        None,
        "linker",
        DocClass::UserDoc,
        "Points to [[shared-topic]].\n".into(),
    )
    .await;

    let gen1 = ProjectionGeneration::new(1).unwrap();
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        gen1,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    sync(&store, &runtime, &scope).await;
    let seq_before = store.read_space(&scope.space_id).await.unwrap().last_seq;

    let dir = root.space_fast_index_dir(gen1, &scope.space_id);
    let prefix = format!("fast_index_{}_", seq_before.get());
    let nonce_file = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with(&prefix) && name.ends_with(".mmap"))
        .expect("published checkpoint must carry a publication nonce");
    let nonce_hex = nonce_file
        .strip_prefix(&prefix)
        .unwrap()
        .strip_suffix(".mmap")
        .unwrap();
    assert_eq!(nonce_hex.len(), 32);
    assert!(nonce_hex.bytes().all(|b| b.is_ascii_hexdigit()));

    let before_links = LinkReadPort::note_links(
        engine.as_ref(),
        owner.clone(),
        linker.note.clone(),
        NoteLinkDirection::Outgoing,
        None,
        PageLimit::new(10).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(before_links.links.len(), 1);
    assert_eq!(before_links.links[0].target, Some(victim.note.clone()));

    // Hide surviving notes' canonical CAS blobs so any full-Space CAS reseed would fail.
    let notes_page = store
        .read_projection_notes_page(
            &projection_ctx(),
            &scope,
            seq_before,
            None,
            PageLimit::new(10).unwrap(),
        )
        .await
        .unwrap();
    let mut hidden_blobs = Vec::new();
    for row in notes_page.rows {
        if row.metadata.note_id != victim.note
            && let Some(digest) = row.metadata.content_digest
        {
            let pub_id = store
                .active_blob_publication_id_for_test(&scope.space_id, digest)
                .await
                .unwrap()
                .expect("active local publication id");
            let path = root.blob(&scope.space_id, &pub_id);
            let backup = path.with_extension("hidden-during-incremental-purge");
            std::fs::rename(&path, &backup).unwrap();
            hidden_blobs.push((path, backup));
        }
    }
    assert_eq!(hidden_blobs.len(), 2);

    store
        .delete_note(
            owner.clone(),
            mutation(
                &owner,
                DeleteNote {
                    note: victim.note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope).await;

    for (original, backup) in hidden_blobs {
        std::fs::rename(backup, original).unwrap();
    }

    let after_links = LinkReadPort::note_links(
        engine.as_ref(),
        owner.clone(),
        linker.note.clone(),
        NoteLinkDirection::Outgoing,
        None,
        PageLimit::new(10).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(after_links.links.len(), 1);
    assert_eq!(after_links.links[0].target, Some(fallback.note.clone()));

    let db = rusqlite::Connection::open(root.derived(gen1)).unwrap();
    let count_for = |folder: &FolderId| -> i64 {
        db.query_row(
            "SELECT active_note_count FROM projected_folders WHERE space_id = ? AND folder_id = ?",
            [scope.space_id.as_str(), folder.as_str()],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(count_for(&child_folder), 0);
    assert_eq!(count_for(&parent_folder), 1);

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn root_non_recursive_listing_supercluster_csprng_and_standalone_purge() {
    use notarium_core::ports::{GraphNodeId, GraphQuery, GraphTier};

    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (project, _) = create_folder(&store, &owner, None, "proj", true).await;
    let (sub, _) = create_folder(&store, &owner, Some(project.clone()), "sub", false).await;

    let root_note = create_note(
        &store,
        &owner,
        None,
        "root-only",
        DocClass::UserDoc,
        "# Root\n".into(),
    )
    .await;
    let proj_note = create_note(
        &store,
        &owner,
        Some(project.clone()),
        "proj-direct",
        DocClass::UserDoc,
        "# Proj\n".into(),
    )
    .await;
    let sub_note = create_note(
        &store,
        &owner,
        Some(sub.clone()),
        "sub-nested",
        DocClass::UserDoc,
        format!("# Sub\nLinks to [[{}]].\n", proj_note.note),
    )
    .await;

    let (scope2, owner2) = open_space(&store, SpaceKind::Personal).await;
    let n1 = store
        .create_note(
            owner2.clone(),
            mutation(
                &owner2,
                CreateNote {
                    folder_page: false,
                    note: proj_note.note.clone(),
                    parent: None,
                    slug: "n1".into(),
                    class: DocClass::UserDoc,
                    carrier: "# N1\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let _n2 = store
        .create_note(
            owner2.clone(),
            mutation(
                &owner2,
                CreateNote {
                    folder_page: false,
                    note: sub_note.note.clone(),
                    parent: None,
                    slug: "n2".into(),
                    class: DocClass::UserDoc,
                    carrier: format!("# N2 [[{}]]\n", n1.value.note),
                },
            ),
        )
        .await
        .unwrap();

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    sync(&store, &runtime, &scope).await;
    sync(&store, &runtime, &scope2).await;

    let read_port = engine.note_reads();
    let direct_root = read_port
        .list_notes(
            owner.clone(),
            ReadRequest::Open {
                query: NoteQuery {
                    tag: None,
                    folder: None,
                    recursive: false,
                    classes: DocClass::all(),
                    lifecycle: LifecycleMask::Active,
                    filter: empty_filter(),
                    sort: SortSpec::default(),
                    limit: PageLimit::new(20).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap();
    let root_ids: BTreeSet<_> = direct_root
        .children
        .items
        .iter()
        .map(|row| row.document.reference().note_id.clone())
        .collect();
    assert_eq!(root_ids, BTreeSet::from([root_note.note.clone()]));

    let proj_grants = BTreeMap::from([(
        scope.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: Some(project.clone()),
        },
    )]);
    let proj_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            PrincipalId::from_bytes(rand16()),
            GrantId::from_bytes(rand16()),
            proj_grants,
            false,
        )),
        scope.clone(),
        budget(),
    )
    .unwrap();
    let direct_proj = read_port
        .list_notes(
            proj_ctx.clone(),
            ReadRequest::Open {
                query: NoteQuery {
                    tag: None,
                    folder: None,
                    recursive: false,
                    classes: DocClass::all(),
                    lifecycle: LifecycleMask::Active,
                    filter: empty_filter(),
                    sort: SortSpec::default(),
                    limit: PageLimit::new(20).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap();
    let proj_ids: BTreeSet<_> = direct_proj
        .children
        .items
        .iter()
        .map(|row| row.document.reference().note_id.clone())
        .collect();
    assert_eq!(proj_ids, BTreeSet::from([proj_note.note.clone()]));

    let super_err = engine
        .query_graph(
            proj_ctx,
            GraphQuery {
                tier: GraphTier::Superclusters,
                filter: empty_filter(),
                causal: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        super_err,
        PortError::Domain(DomainError::AccessDenied)
    ));

    let sc = engine
        .query_graph(
            owner.clone(),
            GraphQuery {
                tier: GraphTier::Superclusters,
                filter: empty_filter(),
                causal: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        sc.nodes.len(),
        1,
        "isolated degree-0 note must not create a singleton cluster"
    );
    let GraphNodeId::Cluster(cluster_1) = sc.nodes[0].id.clone() else {
        panic!("expected cluster node");
    };

    let sc2 = engine
        .query_graph(
            owner2,
            GraphQuery {
                tier: GraphTier::Superclusters,
                filter: empty_filter(),
                causal: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(sc2.nodes.len(), 1);
    let GraphNodeId::Cluster(cluster_2) = sc2.nodes[0].id.clone() else {
        panic!("expected cluster node");
    };
    assert_ne!(
        cluster_1, cluster_2,
        "fresh ClusterId must be 128-bit CSPRNG, not derived from anchor NoteId"
    );

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
    drop(store);

    // Reopening canonical standalone without a projector must allow immediate purge
    // without requiring any external deployment decommission attestation.
    let (reopened_store, reopened_canonical) =
        CanonicalRuntime::open(CanonicalConfig::local_default(installation, root.clone()))
            .await
            .unwrap();
    reopened_store
        .delete_note(
            owner.clone(),
            mutation(
                &owner,
                DeleteNote {
                    note: root_note.note,
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    reopened_canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn structural_card_budget_counts_visible_repeats_at_current_lagging_and_retained_cuts() {
    use notarium_core::{
        document::{MAX_BATCH_METADATA_BYTES, MAX_NOTE_TITLE_BYTES},
        error::ValidationReason,
    };

    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (project, _) = create_folder(&store, &owner, None, "project", true).await;
    let (folder, revision) = create_folder(&store, &owner, None, "archive", false).await;
    let mut grants = owner.auth().spaces().clone();
    grants.get_mut(&scope.space_id).unwrap().project_root = Some(project.clone());
    let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.auth().principal().clone(),
        GrantId::from_bytes(rand16()),
        grants,
        false,
    ));
    let reader = SpaceContext::new(auth, scope.clone(), budget()).unwrap();

    let body = format!("# Visible\nBody **in Markdown**\n{}", "界".repeat(320));
    let visible_note = create_note(
        &store,
        &owner,
        Some(project.clone()),
        "visible",
        DocClass::UserDoc,
        format!("---\ntitle: Label\n---\n\n{body}\n"),
    )
    .await;
    let expected_preview: String = body.chars().take(320).collect();
    let missing = NoteId::from_bytes(rand16());
    // The repeated titles alone fill the budget across multiple hydration
    // batches. Visible cards also charge the path and preview.
    let repeats = MAX_BATCH_METADATA_BYTES / MAX_NOTE_TITLE_BYTES;
    let title = "ж".repeat(MAX_NOTE_TITLE_BYTES / 2);
    let note = create_note(
        &store,
        &owner,
        Some(folder.clone()),
        "old",
        DocClass::UserDoc,
        format!("Intro\n\n# {title}\n"),
    )
    .await
    .note;
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    let head = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let cut = engine
        .wait_for_projected(&scope, head, &budget())
        .await
        .unwrap();
    let check_cut = async |phase: &str| {
        let hidden = engine
            .hydrate(reader.clone(), cut.clone(), vec![note.clone(); repeats])
            .await
            .unwrap_or_else(|error| panic!("{phase}: hidden slots failed: {error:?}"));
        assert_eq!(hidden.len(), repeats, "{phase}");
        assert!(hidden.iter().all(Option::is_none), "{phase}");
        // Repeated hidden neighbors must not change the visible card.
        for neighbor in [&missing, &note] {
            let mut ids = vec![neighbor.clone(); repeats];
            ids[0] = visible_note.note.clone();
            let mixed = engine
                .hydrate(reader.clone(), cut.clone(), ids)
                .await
                .unwrap();
            assert_eq!(mixed.len(), repeats);
            let card = mixed[0].as_ref().unwrap();
            assert_eq!(card.title, "Label", "{phase}");
            assert_eq!(card.path, "project/visible.md", "{phase}");
            assert_eq!(card.preview, expected_preview, "{phase}");
            assert!(mixed[1..].iter().all(Option::is_none), "{phase}");
        }
        let visible = engine
            .hydrate(owner.clone(), cut.clone(), vec![note.clone(); repeats])
            .await;
        assert!(
            matches!(
                visible,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "{phase}: visible repeats must exceed the card budget"
        );
    };
    assert_eq!(
        engine
            .filter_live_visible(&reader, std::slice::from_ref(&note), Default::default())
            .await
            .unwrap(),
        vec![false]
    );
    check_cut("current").await;

    // The move grants live access but cannot grant access at the original cut.
    let mut pause = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    let mut request = mutation(
        &owner,
        MoveFolder {
            folder,
            new_parent: Some(project),
        },
    );
    request.preconditions.revision = Some(revision);
    let moved = store.move_folder(owner.clone(), request).await.unwrap();
    let held = tokio::time::timeout(Duration::from_secs(5), pause.reached())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held.last_seq, moved.receipt().unwrap().seq());
    assert_eq!(
        engine
            .filter_live_visible(&reader, std::slice::from_ref(&note), Default::default())
            .await
            .unwrap(),
        vec![true]
    );
    check_cut("lagging").await;

    pause.resume_for_test().await.unwrap();
    let current = engine
        .wait_for_projected(&scope, held.last_seq, &budget())
        .await
        .unwrap();
    check_cut("retained").await;
    let one = engine.hydrate(reader, current, vec![note]).await.unwrap();
    let card = one[0].as_ref().unwrap();
    assert_eq!(card.path, "project/archive/old.md");
    assert!(card.title == title);

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn hydrate_older_snapshot_checks_recorded_facts_and_schema_move_updates_fence() {
    use notarium_core::ports::MoveNote;

    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (secret_folder, _) = create_folder(&store, &owner, None, "secret", false).await;
    let (public_folder, _) = create_folder(&store, &owner, None, "public", true).await;

    let secret_note = create_note(
        &store,
        &owner,
        Some(secret_folder.clone()),
        "layoffs",
        DocClass::UserDoc,
        "# Layoffs Q4\nConfidential plan.\n".into(),
    )
    .await;
    let public_schema_note = create_note(
        &store,
        &owner,
        Some(public_folder.clone()),
        "schema-note",
        DocClass::UserDoc,
        "# Schema Carrier\n".into(),
    )
    .await;

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    sync(&store, &runtime, &scope).await;

    let public_grants = BTreeMap::from([(
        scope.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: Some(public_folder.clone()),
        },
    )]);
    let public_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            PrincipalId::from_bytes(rand16()),
            GrantId::from_bytes(rand16()),
            public_grants,
            false,
        )),
        scope.clone(),
        budget(),
    )
    .unwrap();

    // Capture a retained snapshot cut at the pre-sanitization seq.
    let read_port = engine.note_reads();
    let opened = read_port
        .list_notes(
            public_ctx.clone(),
            ReadRequest::Open {
                query: NoteQuery {
                    tag: None,
                    folder: None,
                    recursive: true,
                    classes: DocClass::all(),
                    lifecycle: LifecycleMask::Active,
                    filter: empty_filter(),
                    sort: SortSpec::default(),
                    limit: PageLimit::new(20).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap();
    let snapshot_before = notarium_core::model::SnapshotCut {
        scope: opened.children.scope,
        generation: ProjectionGeneration::new(1).unwrap(),
        canonical_seq: opened.children.canonical_seq,
        projected_seq: opened.children.projected_seq,
    };

    // Pause background projection so the retained cut stays pinned at
    // `snapshot_before` while canonical head advances past it, deterministically
    // exercising `hydrate_cards_at`'s fast-path head check.
    let _pause = engine.pause_before_projection_for_test(&scope, 1).unwrap();

    // Sanitize the secret note and move it into `/public/`. Canonical head
    // advances past `snapshot_before`, while the retained cut still holds the
    // pre-sanitization title/preview/path at `snapshot_before`.
    let old_carrier = "# Layoffs Q4\nConfidential plan.\n";
    let body = notarium_syntax::frontmatter::analyze(old_carrier, DocClass::UserDoc)
        .unwrap()
        .carrier
        .body;
    let plan = notarium_syntax::patch::plan(
        old_carrier,
        body,
        vec![(
            CarrierEditOrigin::Body,
            body,
            "# Public FAQ\nSanitized text.\n".into(),
        )],
    )
    .unwrap();
    let mut edit = mutation(
        &owner,
        EditNote {
            note: secret_note.note.clone(),
            plan,
        },
    );
    edit.preconditions.revision = Some(secret_note.revision);
    let edited = store.edit_note(owner.clone(), edit).await.unwrap();
    let _moved = store
        .move_note(
            owner.clone(),
            mutation(
                &owner,
                MoveNote {
                    note: secret_note.note.clone(),
                    parent: Some(public_folder.clone()),
                    slug: "public-faq".into(),
                },
            ),
        )
        .await
        .unwrap();
    assert!(edited.receipt.seq() > snapshot_before.projected_seq);

    // Hydrating `secret_note` at the older snapshot cut MUST NOT leak the
    // pre-sanitization title/preview/path to the `/public/`-pinned caller.
    let hydrated = StructuralReadPort::hydrate(
        engine.as_ref(),
        public_ctx.clone(),
        snapshot_before,
        vec![secret_note.note.clone()],
    )
    .await
    .unwrap();
    assert_eq!(hydrated.len(), 1);
    assert!(
        hydrated[0].is_none(),
        "historical hydrate must verify recorded facts and must not leak pre-sanitization metadata"
    );
    drop(_pause);

    // Move an existing note out of `/public/` via `update_space_schema` and
    // verify `LiveLifecycleFence` immediately hides it from `/public/` readers.
    let _schema = store
        .update_space_schema(
            owner.clone(),
            mutation(
                &owner,
                UpdateSpaceSchema {
                    schema_note: public_schema_note.note.clone(),
                    parent: None,
                    slug: "schema-note-root".into(),
                    carrier: "# Moved Schema\n".into(),
                    schema: BTreeMap::new(),
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        StructuralReadPort::filter_live_visible(
            engine.as_ref(),
            &public_ctx,
            std::slice::from_ref(&public_schema_note.note),
            Default::default(),
        )
        .await
        .unwrap(),
        vec![false],
        "update_space_schema moving an existing note out of project_root must update live fence"
    );

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn backlink_lookahead_taints_and_tainted_mutation_hides_foreign_personal_chat() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();

    // Create two Personal Spaces owned by `principal_a` and order them so the
    // local Space ID sorts BEFORE the foreign Space ID (so row 0 is local and
    // lookahead row 1 is foreign in `ORDER BY thread_space_id, thread_id, entry_seq`).
    let principal_a = PrincipalId::from_bytes(rand16());
    let principal_b = PrincipalId::from_bytes(rand16());
    let mut personal_spaces = Vec::new();
    for label in ["p1", "p2"] {
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes(rand16()),
            incarnation: HistoryIncarnation::from_bytes(rand16()),
        };
        store
            .create_space(CreateSpaceSpec {
                space_id: scope.space_id.clone(),
                incarnation: scope.incarnation,
                root_folder_id: FolderId::from_bytes(rand16()),
                slug: format!("{label}-{}", hex::encode(&rand16()[..4])),
                kind: SpaceKind::Personal,
                owner: principal_a.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let ctx = owner_ctx(&scope, &principal_a);
        personal_spaces.push((scope, ctx));
    }
    personal_spaces.sort_by(|(a, _), (b, _)| a.space_id.as_str().cmp(b.space_id.as_str()));
    let (scope_local, owner_local) = personal_spaces.remove(0);
    let (scope_foreign, _owner_foreign) = personal_spaces.remove(0);

    let target = create_note(
        &store,
        &owner_local,
        None,
        "target",
        DocClass::UserDoc,
        "# Target\n".into(),
    )
    .await;

    // Backlink 0: same Space (`scope_local`), untainted.
    let local_thread = ChatThreadId::from_bytes(rand16());
    store
        .create_chat(
            owner_local.clone(),
            mutation(
                &owner_local,
                CreateChat {
                    thread: local_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: principal_a.clone(),
                    project_folder: None,
                    title: "Local".into(),
                },
            ),
        )
        .await
        .unwrap();
    let local_ref = NoteRef {
        space_id: scope_local.space_id.clone(),
        note_id: target.note.clone(),
    };
    store
        .append_chat(
            owner_local.clone(),
            mutation(
                &owner_local,
                AppendChat {
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    egress_delta: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: local_thread,
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("local ref".into()),
                    referenced_notes: vec![local_ref.clone()],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();

    // Backlink 1: foreign Space (`scope_foreign > scope_local`), visible to `principal_a`.
    let owner_foreign_cross = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            principal_a.clone(),
            GrantId::from_bytes(rand16()),
            BTreeMap::from([
                (
                    scope_foreign.space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                ),
                (
                    scope_local.space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                ),
            ]),
            false,
        )),
        scope_foreign.clone(),
        budget(),
    )
    .unwrap();
    let foreign_thread = ChatThreadId::from_bytes(rand16());
    store
        .create_chat(
            owner_foreign_cross.clone(),
            mutation(
                &owner_foreign_cross,
                CreateChat {
                    thread: foreign_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: principal_a.clone(),
                    project_folder: None,
                    title: "Foreign".into(),
                },
            ),
        )
        .await
        .unwrap();
    store
        .append_chat(
            owner_foreign_cross.clone(),
            mutation(
                &owner_foreign_cross,
                AppendChat {
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    egress_delta: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: foreign_thread,
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("foreign ref".into()),
                    referenced_notes: vec![local_ref],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();

    // Shared Space where `principal_a` has a Personal thread and `principal_b`
    // is an Editor with a tainted branch attempting to mutate `principal_a`'s
    // Personal thread.
    let shared_scope = HistoryScope {
        space_id: SpaceId::from_bytes(rand16()),
        incarnation: HistoryIncarnation::from_bytes(rand16()),
    };
    store
        .create_space(CreateSpaceSpec {
            space_id: shared_scope.space_id.clone(),
            incarnation: shared_scope.incarnation,
            root_folder_id: FolderId::from_bytes(rand16()),
            slug: format!("shared-oracle-{}", hex::encode(&rand16()[..4])),
            kind: SpaceKind::Shared,
            owner: principal_a.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let owner_shared = owner_ctx(&shared_scope, &principal_a);
    let private_in_shared = ChatThreadId::from_bytes(rand16());
    store
        .create_chat(
            owner_shared.clone(),
            mutation(
                &owner_shared,
                CreateChat {
                    thread: private_in_shared.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: principal_a.clone(),
                    project_folder: None,
                    title: "Owner Private".into(),
                },
            ),
        )
        .await
        .unwrap();

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    sync(&store, &runtime, &scope_local).await;
    sync(&store, &runtime, &scope_foreign).await;

    let agent_grants = BTreeMap::from([
        (
            scope_local.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
        (
            scope_foreign.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
    ]);
    let human_a = EngineAuthContext::for_human(VerifiedHuman::attest(
        principal_a,
        GrantId::from_bytes(rand16()),
        agent_grants.clone(),
        false,
    ));
    let agent_ctx = SpaceContext::new(
        human_a
            .for_agent_run(
                AgentRunId::from_bytes(rand16()),
                scope_local.space_id.clone(),
                ChatAudience::Personal,
                agent_grants,
            )
            .unwrap(),
        scope_local.clone(),
        budget(),
    )
    .unwrap();
    assert!(!agent_ctx.auth().taint().is_tainted());

    // Limit = 1 returns only the local backlink, while `next.is_some()` is
    // determined by the foreign lookahead row -> branch taint MUST engage.
    let page = LinkReadPort::chat_backlinks_page(
        engine.as_ref(),
        agent_ctx.clone(),
        target.note.clone(),
        CausalBasis::Await(AwaitWatermarks::default()),
        None,
        PageLimit::new(1).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(page.links.len(), 1);
    assert_eq!(page.links[0].thread.space, scope_local.space_id);
    assert!(page.next.is_some());
    assert!(
        agent_ctx.auth().taint().is_tainted(),
        "lookahead witness that sets page.next must taint the branch"
    );

    // Tainted non-owner attempting to mutate a foreign Personal thread in a
    // Shared Space must get ResourceNotFound (not CrossSpaceTainted).
    let b_grants = BTreeMap::from([(
        shared_scope.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
    )]);
    let b_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        principal_b,
        GrantId::from_bytes(rand16()),
        b_grants,
        false,
    ));
    b_auth.taint().mark_external_read();
    let b_ctx = SpaceContext::new(b_auth, shared_scope, budget()).unwrap();
    let err = store
        .append_chat(
            b_ctx.clone(),
            mutation(
                &b_ctx,
                AppendChat {
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    egress_delta: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: private_in_shared,
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("probe".into()),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, PortError::Domain(DomainError::ResourceNotFound)),
        "expected ResourceNotFound for foreign Personal thread mutation by tainted caller, got {err:?}"
    );

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn graph_lens_verifies_bucket_collisions_after_filtering_with_one_scan_budget() {
    use croaring::Bitmap;
    use notarium_core::{
        document::{MAX_BATCH_METADATA_BYTES, MAX_NOTE_TITLE_BYTES},
        error::ValidationReason,
        ports::{GraphNodeId, GraphQuery, GraphTier},
    };

    let scratch = Scratch::new();
    let root = scratch.root();
    let generation = ProjectionGeneration::new(1).unwrap();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    store
        .update_space_schema(
            owner.clone(),
            mutation(
                &owner,
                UpdateSpaceSchema {
                    schema_note: NoteId::from_bytes(rand16()),
                    parent: None,
                    slug: "schema".into(),
                    carrier: "# Schema\n".into(),
                    schema: BTreeMap::from([(
                        "weight".into(),
                        FieldSchema {
                            kind: FieldType::Scalar(ScalarType::Number),
                            nullable: false,
                        },
                    )]),
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .unwrap();
    let target = create_note(
        &store,
        &owner,
        None,
        "target",
        DocClass::UserDoc,
        "---\nweight: 1\n---\n# Target\n\n#alpha\n".into(),
    )
    .await;
    // Only the target and its neighbor belong to a cluster.
    create_note(
        &store,
        &owner,
        None,
        "neighbor",
        DocClass::UserDoc,
        format!("# Neighbor\nLinks to [[{}]].\n", target.note),
    )
    .await;
    let bucket = |tag: &str| {
        let hash = blake3::hash(tag.as_bytes());
        u16::from_be_bytes([hash.as_bytes()[0], hash.as_bytes()[1]]) & 0x0fff
    };
    let collision = (0..200_000)
        .map(|n| format!("other-{n}"))
        .find(|tag| bucket(tag) == bucket("alpha"))
        .unwrap();
    // Force the checkpoint past 65,536 distinct tags and the candidate
    // bitmap past the 200-row hydration page boundary.
    for n in 0..202 {
        let title = if n == 0 {
            "x".repeat(MAX_NOTE_TITLE_BYTES)
        } else {
            "Other".into()
        };
        let mut body = format!("# {title}\n\n#{collision}");
        for slot in 0..330 {
            body.push_str(&format!(" #fill-{n}-{slot}"));
        }
        create_note(
            &store,
            &owner,
            None,
            &format!("other-{n}"),
            DocClass::UserDoc,
            body,
        )
        .await;
    }
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        generation,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();
    let lens = |cluster, filter| GraphQuery {
        tier: GraphTier::Lens {
            cluster,
            project: None,
            tags: vec!["Alpha".into()],
        },
        filter,
        causal: None,
    };
    let graph = engine
        .query_graph(owner.clone(), lens(None, empty_filter()))
        .await
        .unwrap();
    assert_eq!(graph.nodes.len(), 1);
    assert_eq!(graph.nodes[0].id, GraphNodeId::Note(target.note.clone()));
    assert!(graph.hidden_count >= 202);

    // The exact tag budget includes both payloads but no card fields.
    {
        let derived = notarium_projections::derived::DerivedStore::open_sqlite(&root, generation)
            .await
            .unwrap();
        let seq = graph.cut.projected_seq;
        let (dense, bytes): (u32, i64) = rusqlite::Connection::open(root.derived(generation))
            .unwrap()
            .query_row(
                "SELECT dense_id, length(tags_msgpack) + length(raw_fields_msgpack)
                 FROM projected_notes WHERE slug='other-0' AND length(title)=?1",
                [i64::try_from(MAX_NOTE_TITLE_BYTES).unwrap()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let bytes = usize::try_from(bytes).unwrap();
        let candidates = Bitmap::from([dense]);
        let required = BTreeSet::from(["alpha".to_owned()]);
        let verify =
            |budget| derived.verify_bucketed_tags(&scope, seq, &candidates, &required, budget);
        assert!(verify(bytes).await.unwrap().is_empty());
        assert_eq!(
            verify(bytes - 1).await.unwrap_err(),
            PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
        );
    }
    let clusters = engine
        .query_graph(
            owner.clone(),
            GraphQuery {
                tier: GraphTier::Superclusters,
                filter: empty_filter(),
                causal: None,
            },
        )
        .await
        .unwrap();
    let GraphNodeId::Cluster(cluster) = clusters.nodes[0].id.clone() else {
        panic!("expected target cluster");
    };

    // A single row on page two fits a fresh budget, but not the balance
    // after page one. The size check must reject it before decoding.
    {
        let db = rusqlite::Connection::open(root.derived(generation)).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE projected_notes SET tags_msgpack = zeroblob(?1)
                 WHERE dense_id = (SELECT MAX(dense_id) FROM projected_notes
                                   WHERE slug LIKE 'other-%')",
                [i64::try_from(MAX_BATCH_METADATA_BYTES - 64 * 1024).unwrap()],
            )
            .unwrap(),
            1
        );
    }
    let clustered = engine
        .query_graph(owner.clone(), lens(Some(cluster), empty_filter()))
        .await
        .unwrap();
    assert_eq!(clustered.nodes.len(), 1);
    assert_eq!(
        clustered.nodes[0].id,
        GraphNodeId::Note(target.note.clone())
    );
    assert_eq!(clustered.hidden_count, graph.hidden_count);
    assert_eq!(
        engine
            .query_graph(
                owner.clone(),
                lens(Some(ClusterId::from_bytes(rand16())), empty_filter()),
            )
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::ResourceNotFound)
    );
    let selective = lens(
        None,
        FieldFilterAstV1 {
            version: 1,
            predicate: Predicate::Exists {
                key: "weight".into(),
            },
        },
    );
    let narrowed = engine.query_graph(owner.clone(), selective).await.unwrap();
    assert_eq!(narrowed.nodes.len(), 1);
    assert_eq!(narrowed.nodes[0].id, GraphNodeId::Note(target.note));
    assert_eq!(narrowed.hidden_count, graph.hidden_count);
    assert_eq!(
        engine
            .query_graph(owner, lens(None, empty_filter()))
            .await
            .unwrap_err(),
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn note_links_waits_for_visibility_commit_after_reading_the_page() {
    use notarium_core::error::ValidationReason;

    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (folder, revision) = create_folder(&store, &owner, None, "unrelated", false).await;
    let note = create_note(
        &store,
        &owner,
        None,
        "source",
        DocClass::UserDoc,
        "# Source\n".into(),
    )
    .await;
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();
    let mut pause = engine.pause_after_read_payload_for_test(&scope).unwrap();
    let mut links = Box::pin(engine.note_links(
        owner.clone(),
        &note.note,
        NoteLinkDirection::Outgoing,
        None,
        PageLimit::new(1).unwrap(),
    ));
    tokio::select! {
        result = &mut links => panic!("missing page pause: {result:?}"),
        reached = pause.reached_feed_boundary_for_test() => reached.unwrap(),
    }
    let (locked, release) = store.pause_next_visibility_commit_for_test();
    let writer = tokio::spawn(async move {
        store
            .set_folder_lifecycle(
                &scope,
                LeaseEpoch::new(1).unwrap(),
                &folder,
                &revision,
                Lifecycle::Trashed,
                owner.auth().principal(),
                None,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), locked)
        .await
        .unwrap()
        .unwrap();
    drop(pause);
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut links)
            .await
            .is_err()
    );
    release.send(()).unwrap();
    writer.await.unwrap().unwrap();
    assert_eq!(
        links.await.unwrap_err(),
        PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
    );
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn snapshot_outgoing_and_incoming_enforce_live_fence_and_propagate_not_ready() {
    use notarium_core::error::ValidationReason;

    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) =
        CanonicalRuntime::open(CanonicalConfig::local_default(installation, root.clone()))
            .await
            .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let (temp_folder, temp_folder_rev) =
        create_folder(&store, &owner, None, "edge-fence-hold", false).await;
    let target = create_note(
        &store,
        &owner,
        None,
        "edge-target",
        DocClass::UserDoc,
        "Target\n".into(),
    )
    .await;
    let source = create_note(
        &store,
        &owner,
        None,
        "edge-source",
        DocClass::UserDoc,
        format!("See [[{}]]\n", target.note),
    )
    .await;
    let target2 = create_note(
        &store,
        &owner,
        None,
        "edge-target-2",
        DocClass::UserDoc,
        "Target 2\n".into(),
    )
    .await;
    let source2 = create_note(
        &store,
        &owner,
        None,
        "edge-source-2",
        DocClass::UserDoc,
        format!("See [[{}]]\n", target2.note),
    )
    .await;

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;

    let engine = runtime.engine();
    let snapshot = engine
        .acquire_snapshot(
            owner.clone(),
            CausalBasis::Await(AwaitWatermarks::default()),
        )
        .await
        .unwrap();
    let source_node = snapshot.lookup(&source.note).unwrap().unwrap();
    let target_node = snapshot.lookup(&target.note).unwrap().unwrap();
    let source2_node = snapshot.lookup(&source2.note).unwrap().unwrap();
    let target2_node = snapshot.lookup(&target2.note).unwrap().unwrap();

    assert_eq!(
        snapshot.outgoing(source_node).unwrap().collect::<Vec<_>>(),
        vec![target_node]
    );
    assert_eq!(
        snapshot.incoming(target_node).unwrap().collect::<Vec<_>>(),
        vec![source_node]
    );

    // Capture iterators before trashing `target` so removing the post-commit
    // fail-closed check would leak a trashed edge on subsequent `.next()`.
    let mut retained_out = snapshot.outgoing(source_node).unwrap();
    let mut retained_in = snapshot.incoming(target_node).unwrap();

    // Pause projection and trash `target` against the older projected cut.
    let _hold = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    let mut trash = mutation(
        &owner,
        DeleteNote {
            note: target.note.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    trash.preconditions.revision = Some(target.revision);
    let trashed = store.delete_note(owner.clone(), trash).await.unwrap();
    assert!(
        retained_out.next().is_none(),
        "retained outgoing iterator must fail closed after target trash"
    );
    assert!(
        retained_in.next().is_none(),
        "retained incoming iterator must fail closed after focal trash"
    );
    assert_eq!(
        snapshot.incoming(target_node).err(),
        Some(DomainError::ResourceNotFound)
    );

    // Eagerly filter neighbors under the single `live_permit()` acquired in
    // `outgoing()`: an iterator built while `target` is trashed must remain
    // empty even if `target` is restored before `.next()` runs.
    let mut out_while_trashed = snapshot.outgoing(source_node).unwrap();
    let mut restore = mutation(
        &owner,
        DeleteNote {
            note: target.note.clone(),
            disposition: DeleteDisposition::Restore,
        },
    );
    restore.preconditions.revision = Some(trashed.value.revision);
    store.delete_note(owner.clone(), restore).await.unwrap();
    assert_eq!(
        snapshot.outgoing(source_node).unwrap().collect::<Vec<_>>(),
        vec![target_node]
    );
    assert!(
        out_while_trashed.next().is_none(),
        "neighbors filtered out eagerly during outgoing() must not reappear after restore"
    );

    // Hold the live visibility fence write lock via an in-flight visibility
    // commit: outgoing/incoming must propagate NotReady instead of dropping
    // edges, and a retained iterator must fail closed while the lock is held.
    let mut retained_during_write = snapshot.outgoing(source2_node).unwrap();
    let (observed_commit, resume) = store.pause_next_visibility_commit_for_test();
    let writer_store = store.clone();
    let writer_scope = scope.clone();
    let writer_actor = owner.auth().principal().clone();
    let write_task = tokio::spawn(async move {
        writer_store
            .set_folder_lifecycle(
                &writer_scope,
                LeaseEpoch::new(1).unwrap(),
                &temp_folder,
                &temp_folder_rev,
                Lifecycle::Trashed,
                &writer_actor,
                None,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), observed_commit)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        snapshot.outgoing(source2_node),
        Err(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::NotReady
    ));
    assert!(matches!(
        snapshot.incoming(target2_node),
        Err(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::NotReady
    ));
    assert!(
        retained_during_write.next().is_none(),
        "retained iterator must fail closed while live fence write lock is held"
    );
    let mut neighbors = snapshot.neighbor_page(source2_node, PageLimit::new(64).unwrap());
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut neighbors)
            .await
            .is_err()
    );
    resume.send(()).unwrap();
    write_task.await.unwrap().unwrap();
    assert_eq!(neighbors.await.unwrap(), vec![target2_node]);
    assert_eq!(
        snapshot.outgoing(source2_node).unwrap().collect::<Vec<_>>(),
        vec![target2_node]
    );

    // Once the canonical runtime shuts down (closing the live visibility fence),
    // outgoing/incoming must propagate ValidationReason::NotReady instead of
    // returning empty iterators.
    drop(_hold);
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
    assert!(matches!(
        snapshot.outgoing(source2_node),
        Err(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::NotReady
    ));
    assert!(matches!(
        snapshot.incoming(target2_node),
        Err(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::NotReady
    ));
}

#[tokio::test]
async fn trashed_folder_cover_note_stays_visible_in_trash_listing_and_blank_memory_suffix_ignored()
{
    let scratch = Scratch::new();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        scratch.root(),
    ))
    .await
    .unwrap();
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        scratch.root(),
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();

    let scope = HistoryScope {
        space_id: SpaceId::from_bytes(rand16()),
        incarnation: HistoryIncarnation::from_bytes(rand16()),
    };
    let root_folder = FolderId::from_bytes(rand16());
    let actor = PrincipalId::from_bytes(rand16());
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: root_folder.clone(),
            slug: "cover-trash".into(),
            kind: SpaceKind::Personal,
            owner: actor.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let owner = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            actor.clone(),
            GrantId::from_bytes(rand16()),
            BTreeMap::from([(
                scope.space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            )]),
            false,
        )),
        scope.clone(),
        budget(),
    )
    .unwrap();

    let project_id = FolderId::from_bytes(rand16());
    let (_, proj_rev, _) = store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: project_id.clone(),
            parent: None,
            slug: "proj".into(),
            display_name: "Project".into(),
            is_project: true,
            project_slug: Some("proj".into()),
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let folder_id = FolderId::from_bytes(rand16());
    let (_, folder_rev, _) = store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: folder_id.clone(),
            parent: Some(project_id.clone()),
            slug: "docs".into(),
            display_name: "Docs".into(),
            is_project: false,
            project_slug: None,
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();

    let cover_id = NoteId::from_bytes(rand16());
    let child_id = NoteId::from_bytes(rand16());
    let blank_mem_id = NoteId::from_bytes(rand16());
    let mut receipts = Vec::new();
    for (note_id, parent, slug, class, folder_page, body) in [
        (
            cover_id.clone(),
            folder_id.clone(),
            "index",
            DocClass::UserDoc,
            true,
            "# Docs Cover\nCover body.\n",
        ),
        (
            child_id.clone(),
            folder_id.clone(),
            "child",
            DocClass::UserDoc,
            false,
            "# Child\nChild body.\n",
        ),
        (
            blank_mem_id.clone(),
            project_id.clone(),
            "memory-",
            DocClass::AgentMemory,
            false,
            "# Blank Memory\nBody.\n",
        ),
    ] {
        let committed = store
            .create_note(
                owner.clone(),
                mutation(
                    &owner,
                    CreateNote {
                        note: note_id,
                        parent: Some(parent),
                        slug: slug.into(),
                        class,
                        carrier: body.into(),
                        folder_page,
                    },
                ),
            )
            .await
            .unwrap();
        receipts.push(committed.receipt);
    }
    sync(&store, &runtime, &scope).await;

    // Active listing separates cover note into `FolderPage.page` and leaves only `child_id` in `children`.
    let active_query = NoteQuery {
        folder: Some(folder_id.clone()),
        recursive: false,
        classes: BTreeSet::from([DocClass::UserDoc]),
        lifecycle: LifecycleMask::Active,
        filter: empty_filter(),
        tag: None,
        sort: SortSpec::default(),
        limit: PageLimit::new(20).unwrap(),
    };
    let active_page = engine
        .list_notes(
            owner.clone(),
            ReadRequest::Open {
                query: active_query,
                causal: CausalBasis::Await(AwaitWatermarks::from_receipts(receipts)),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        active_page
            .page
            .as_ref()
            .map(|doc| doc.document.reference().note_id.clone()),
        Some(cover_id.clone())
    );
    assert_eq!(active_page.total, 1);
    assert_eq!(active_page.children.items.len(), 1);
    assert_eq!(
        active_page.children.items[0].document.reference().note_id,
        child_id
    );

    // Literal `memory-` slug must not insert an empty category string into `known_categories`.
    let counts = engine
        .note_reads()
        .project_note_counts(
            owner.clone(),
            notarium_core::model::FolderRef {
                space_id: scope.space_id.clone(),
                folder_id: project_id.clone(),
            },
            CausalBasis::Await(Default::default()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        counts.counts.get(&DocClass::AgentMemory),
        Some(&1),
        "literal memory- note must still be counted under AgentMemory"
    );
    assert!(
        !counts.known_categories.iter().any(|c| c.is_empty()),
        "known_categories must omit empty suffix from literal memory- slug: {:?}",
        counts.known_categories
    );

    // Trash `folder_id` (canonical preserves `cover_note_id = Some(cover_id)`).
    let _ = (proj_rev, folder_rev);
    let current_folder_rev = store
        .resolve_folder_path(owner.clone(), Some(folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap()
        .revision;
    let (_, trash_seq) = store
        .set_folder_lifecycle(
            &scope,
            LeaseEpoch::new(1).unwrap(),
            &folder_id,
            &current_folder_rev,
            Lifecycle::Trashed,
            &actor,
            None,
        )
        .await
        .unwrap();
    let _ = trash_seq;
    // Wait until projection catches up past the folder trash.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let page = engine
                .list_notes(
                    owner.clone(),
                    ReadRequest::Open {
                        query: NoteQuery {
                            folder: Some(folder_id.clone()),
                            recursive: false,
                            classes: BTreeSet::from([DocClass::UserDoc]),
                            lifecycle: LifecycleMask::Trashed,
                            filter: empty_filter(),
                            tag: None,
                            sort: SortSpec::default(),
                            limit: PageLimit::new(20).unwrap(),
                        },
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await
                .unwrap();
            if page.total == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("trashed folder listing should include both cover note and child note");

    for mask in [LifecycleMask::Trashed, LifecycleMask::ActiveAndTrashed] {
        let trashed_page = engine
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: NoteQuery {
                        folder: Some(folder_id.clone()),
                        recursive: false,
                        classes: BTreeSet::from([DocClass::UserDoc]),
                        lifecycle: mask,
                        filter: empty_filter(),
                        tag: None,
                        sort: SortSpec::default(),
                        limit: PageLimit::new(20).unwrap(),
                    },
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .unwrap();
        assert!(
            trashed_page.page.is_none(),
            "trashed folder must not return an active FolderPage.page ({mask:?})"
        );
        assert_eq!(
            trashed_page.total, 2,
            "trashed folder total must include cover note ({mask:?})"
        );
        let ids: BTreeSet<_> = trashed_page
            .children
            .items
            .iter()
            .map(|row| row.document.reference().note_id.clone())
            .collect();
        assert!(ids.contains(&cover_id), "cover note missing ({mask:?})");
        assert!(ids.contains(&child_id), "child note missing ({mask:?})");
    }

    // `folder_subtree_nodes` and `filter_note_nodes` must verify visibility through the
    // live bitmap delta path when canonical commits advance past `snapshot.cut.canonical_seq`,
    // retaining surviving notes while filtering newly trashed ones.
    let schema_note_id = NoteId::from_bytes(rand16());
    let schema_committed = store
        .update_space_schema(
            owner.clone(),
            mutation(
                &owner,
                UpdateSpaceSchema {
                    schema_note: schema_note_id,
                    parent: None,
                    slug: "snapshot-delta-schema".into(),
                    carrier: "---\ntitle: Schema\n---\n# Schema\n".into(),
                    schema: BTreeMap::from([(
                        "status".into(),
                        FieldSchema {
                            kind: FieldType::Scalar(ScalarType::String),
                            nullable: false,
                        },
                    )]),
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .unwrap();
    let keep_note_id = NoteId::from_bytes(rand16());
    let drop_note_id = NoteId::from_bytes(rand16());
    let keep_committed = store
        .create_note(
            owner.clone(),
            mutation(
                &owner,
                CreateNote {
                    note: keep_note_id.clone(),
                    parent: Some(project_id.clone()),
                    slug: "delta-keep".into(),
                    class: DocClass::UserDoc,
                    carrier: "---\nstatus: open\n---\n# Keep\n".into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    let drop_committed = store
        .create_note(
            owner.clone(),
            mutation(
                &owner,
                CreateNote {
                    note: drop_note_id.clone(),
                    parent: Some(project_id.clone()),
                    slug: "delta-drop".into(),
                    class: DocClass::UserDoc,
                    carrier: "---\nstatus: open\n---\n# Drop\n".into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope).await;
    let snapshot = engine
        .acquire_snapshot(
            owner.clone(),
            CausalBasis::Await(AwaitWatermarks::from_receipts([
                schema_committed.receipt,
                keep_committed.receipt,
                drop_committed.receipt,
            ])),
        )
        .await
        .unwrap();
    let keep_dense = snapshot
        .lookup(&keep_note_id)
        .unwrap()
        .expect("keep_note in snapshot");
    let drop_dense = snapshot
        .lookup(&drop_note_id)
        .unwrap()
        .expect("drop_note in snapshot");
    let mut del_drop = mutation(
        &owner,
        DeleteNote {
            note: drop_note_id.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    del_drop.preconditions.revision = Some(drop_committed.value.revision);
    store.delete_note(owner.clone(), del_drop).await.unwrap();

    let set_contains = |set: &notarium_core::model::DenseNodeSet,
                        dense: notarium_core::model::DenseNodeId| {
        match set {
            notarium_core::model::DenseNodeSet::Ids(ids) => ids.contains(&dense),
            notarium_core::model::DenseNodeSet::PortableRoaring { generation, bytes } => {
                dense.index(*generation).is_ok_and(|idx| {
                    croaring::Bitmap::try_deserialize::<croaring::Portable>(bytes)
                        .expect("valid Portable roaring bitmap")
                        .contains(idx)
                })
            }
        }
    };
    let subtree_set = snapshot.folder_subtree_set(&project_id).await.unwrap();
    assert!(
        set_contains(&subtree_set, keep_dense),
        "surviving note must remain in folder_subtree_set after concurrent write"
    );
    assert!(
        !set_contains(&subtree_set, drop_dense),
        "trashed note must be filtered out of folder_subtree_set via live delta check"
    );
    let open_filter = FieldFilterAstV1 {
        version: 1,
        predicate: Predicate::Eq {
            key: "status".into(),
            value: ScalarValue::String("open".into()),
        },
    };
    let filtered_set = snapshot
        .filter_note_set(&open_filter, false)
        .await
        .unwrap()
        .expect("indexed status predicate must return bitmap result");
    assert!(
        set_contains(&filtered_set, keep_dense),
        "surviving matching note must remain in filter_note_set after concurrent write"
    );
    assert!(
        !set_contains(&filtered_set, drop_dense),
        "trashed matching note must be filtered out of filter_note_set via live delta check"
    );

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_closes_event_stream_fast_and_purge_fences_hydrate() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let keep = create_note(
        &store,
        &owner,
        None,
        "keep-note",
        DocClass::UserDoc,
        "# Keep\n".into(),
    )
    .await;
    let purge_me = create_note(
        &store,
        &owner,
        None,
        "purge-me",
        DocClass::UserDoc,
        "# Purge Me\n".into(),
    )
    .await;

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();

    // 1. Snapshot taken before a hard purge must fail `hydrate` with `CursorStale`
    //    instead of falling back to canonical and returning cards across the erasure fence.
    let pre_purge_snapshot = engine
        .acquire_snapshot(
            owner.clone(),
            CausalBasis::Await(AwaitWatermarks::default()),
        )
        .await
        .unwrap();
    let descriptor = pre_purge_snapshot.cut().clone();
    store
        .delete_note(
            owner.clone(),
            mutation(
                &owner,
                DeleteNote {
                    note: purge_me.note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope).await;
    let hydrate_err = engine
        .hydrate(owner.clone(), descriptor, vec![keep.note.clone()])
        .await;
    assert!(
        matches!(
            hydrate_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "hydrate across a hard-purge erasure fence must fail CursorStale, got {:?}",
        hydrate_err.err()
    );

    // 2. Permanent publication close while `stopped` remains live (uncertain rotation
    //    commit path) must wake an actively parked EventStream and fail fast with
    //    exact `ValidationReason::NotReady` (not via `shutdown()` cancelling `stopped`).
    //    Use a separate quiescent Space with zero prior purge/graph-settle traffic so no
    //    concurrent `GraphSettled` event can race with the parked read or falsely wake it.
    let (quiet_scope, quiet_owner) = open_space(&store, SpaceKind::Personal).await;
    sync(&store, &runtime, &quiet_scope).await;
    let quiet_head = store
        .read_space(&quiet_scope.space_id)
        .await
        .unwrap()
        .last_seq;
    let bus = engine.event_bus();
    let mut stream = bus
        .subscribe(
            quiet_owner.clone(),
            notarium_core::receipt::ChangeCursor {
                scope: quiet_scope.clone(),
                after: quiet_head,
            },
        )
        .await
        .unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let mut parked_next = tokio::spawn(async move {
        let outcome = {
            let mut next_fut = std::pin::pin!(stream.next());
            let first_poll = std::future::poll_fn(|cx| {
                let poll = next_fut.as_mut().poll(cx);
                std::task::Poll::Ready(poll)
            })
            .await;
            if let std::task::Poll::Ready(early) = first_poll {
                let _ = entered_tx.send(false);
                return early;
            }
            let _ = entered_tx.send(true);
            next_fut.await
        };
        drop(stream);
        outcome
    });
    assert!(
        entered_rx.await.unwrap(),
        "EventStream::next on a quiescent Space must genuinely observe Poll::Pending before publication close"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut parked_next)
            .await
            .is_err(),
        "EventStream::next must remain parked while runtime is Serving and idle"
    );
    engine.close_publication_permanently_for_test();
    let closed_outcome = tokio::time::timeout(Duration::from_secs(3), parked_next)
        .await
        .expect("EventStream::next must wake promptly on close_publication_permanently()")
        .unwrap();
    assert!(
        matches!(
            closed_outcome,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::NotReady
        ),
        "permanently closed EventStream (with live stopped token) must fail exact ValidationReason::NotReady, got {closed_outcome:?}"
    );
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn event_bus_subscribe_rejects_inactive_space_management_context() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) =
        CanonicalRuntime::open(CanonicalConfig::local_default(installation, root.clone()))
            .await
            .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let gen1 = ProjectionGeneration::new(1).unwrap();
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        gen1,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();

    let inactive_auth = EngineAuthContext::for_inactive_space_management(
        owner.auth().principal().clone(),
        GrantId::from_bytes(rand16()),
        scope.space_id.clone(),
        notarium_core::auth::AuthenticatedCredential::Session(
            notarium_core::ids::AuthSessionId::from_bytes(rand16()),
        ),
        1,
        (1, 1),
    );
    let inactive_ctx = SpaceContext::new(inactive_auth, scope.clone(), budget()).unwrap();
    // Before sync (no published slot yet): must still fail closed with ResourceNotFound.
    let pre_sync_res = runtime
        .engine()
        .event_bus()
        .subscribe(
            inactive_ctx.clone(),
            notarium_core::receipt::ChangeCursor {
                scope: scope.clone(),
                after: SpaceSeq::ZERO,
            },
        )
        .await;
    assert!(
        matches!(
            pre_sync_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "for_inactive_space_management must be rejected before sync with ResourceNotFound, got {:?}",
        pre_sync_res.err()
    );

    sync(&store, &runtime, &scope).await;
    let res = runtime
        .engine()
        .event_bus()
        .subscribe(
            inactive_ctx,
            notarium_core::receipt::ChangeCursor {
                scope: scope.clone(),
                after: SpaceSeq::ZERO,
            },
        )
        .await;
    assert!(
        matches!(res, Err(PortError::Domain(DomainError::ResourceNotFound))),
        "for_inactive_space_management must be rejected after sync by event_bus().subscribe with ResourceNotFound, got {:?}",
        res.err()
    );

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn cross_space_subscribe_invalid_cutoff_view_probes_and_note_links_cursor_taint() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(rand16());
    let (store, canonical) =
        CanonicalRuntime::open(CanonicalConfig::local_default(installation, root.clone()))
            .await
            .unwrap();
    let (scope_a, owner_a) = open_space(&store, SpaceKind::Personal).await;
    let (scope_b, owner_b) = open_space(&store, SpaceKind::Shared).await;

    // Define a numeric field (`weight`) so type-mismatched filter triggers `InvalidQuery`
    // and a non-sortable list field (`tags_list`) so `UnsupportedSortType` is reachable.
    let weight_schema = FieldSchema {
        kind: FieldType::Scalar(ScalarType::Number),
        nullable: false,
    };
    let list_schema = FieldSchema {
        kind: FieldType::List(ScalarType::String),
        nullable: true,
    };
    store
        .update_space_schema(
            owner_b.clone(),
            mutation(
                &owner_b,
                UpdateSpaceSchema {
                    schema_note: NoteId::from_bytes(rand16()),
                    parent: None,
                    slug: "schema".to_owned(),
                    carrier: "---\ntitle: Schema\n---\n".to_owned(),
                    schema: BTreeMap::from([
                        ("weight".to_owned(), weight_schema),
                        ("tags_list".to_owned(), list_schema.clone()),
                    ]),
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .unwrap();

    let valid_view_key = ViewKey::from_bytes(rand16());
    let broken_view_key = ViewKey::from_bytes(rand16());
    let view_note_id = NoteId::from_bytes(rand16());
    let view_carrier = format!(
        "---\ntitle: Board Views\n---\n\n\
         ```nota\nid: {valid_view_key}\ntype: table\nsource: {{scope: space}}\n```\n\n\
         ```nota\nid: {broken_view_key}\ntype: matrix\n```\n"
    );
    store
        .create_note(
            owner_b.clone(),
            mutation(
                &owner_b,
                CreateNote {
                    folder_page: false,
                    note: view_note_id.clone(),
                    parent: None,
                    slug: "board-views".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: view_carrier,
                },
            ),
        )
        .await
        .unwrap();

    let gen1 = ProjectionGeneration::new(1).unwrap();
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root.clone(),
        gen1,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope_a).await;
    sync(&store, &runtime, &scope_b).await;

    let make_cross_agent = || {
        let principal = owner_a.auth().principal().clone();
        let grant = SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let grants = BTreeMap::from([
            (scope_a.space_id.clone(), grant.clone()),
            (scope_b.space_id.clone(), grant),
        ]);
        let human = EngineAuthContext::for_human(VerifiedHuman::attest(
            principal,
            GrantId::from_bytes(rand16()),
            grants.clone(),
            true,
        ));
        let auth = human
            .for_agent_run(
                AgentRunId::from_bytes(rand16()),
                scope_a.space_id.clone(),
                ChatAudience::Personal,
                grants,
            )
            .unwrap();
        let ctx_b = SpaceContext::new(auth.clone(), scope_b.clone(), budget()).unwrap();
        (auth, ctx_b)
    };

    // 1. Admitted cross-Space `event_bus().subscribe` ahead of head must fail
    //    `InvalidCutoff` and commit `BranchTaint` (no zero-taint head oracle).
    let (auth_sub, ctx_b_sub) = make_cross_agent();
    let sub_err = runtime
        .engine()
        .event_bus()
        .subscribe(
            ctx_b_sub,
            ChangeCursor {
                scope: scope_b.clone(),
                after: SpaceSeq::new(999).unwrap(),
            },
        )
        .await;
    assert!(
        matches!(
            sub_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidCutoff
        ),
        "ahead-of-head subscribe must fail InvalidCutoff, got {:?}",
        sub_err.err()
    );
    assert!(
        auth_sub.taint().is_tainted(),
        "ahead-of-head subscribe InvalidCutoff on foreign Space must commit BranchTaint"
    );

    // 2. Cross-Space `query_view(Open)` with `InvalidQuery` and `InvalidView` must
    //    commit `BranchTaint` (no zero-taint schema/view diagnostic oracle).
    let (auth_iq, ctx_b_iq) = make_cross_agent();
    let iq_err = runtime
        .engine()
        .query_view(
            ctx_b_iq,
            ReadRequest::Open {
                query: ViewQuery {
                    view: ViewRef {
                        note: view_note_id.clone(),
                        key: valid_view_key.clone(),
                    },
                    filter: FieldFilterAstV1 {
                        version: 1,
                        predicate: Predicate::Eq {
                            key: "weight".to_owned(),
                            value: ScalarValue::String("wrong-type".to_owned()),
                        },
                    },
                    sort: None,
                    group_by: None,
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await;
    assert!(
        matches!(
            iq_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidQuery
        ),
        "query_view unknown filter field must fail InvalidQuery, got {:?}",
        iq_err.err()
    );
    assert!(
        auth_iq.taint().is_tainted(),
        "query_view(Open) InvalidQuery on foreign Space must commit BranchTaint"
    );

    let (auth_iv, ctx_b_iv) = make_cross_agent();
    let iv_err = runtime
        .engine()
        .query_view(
            ctx_b_iv,
            ReadRequest::Open {
                query: ViewQuery {
                    view: ViewRef {
                        note: view_note_id.clone(),
                        key: broken_view_key,
                    },
                    filter: empty_filter(),
                    sort: None,
                    group_by: None,
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await;
    assert!(
        matches!(
            iv_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidView
        ),
        "query_view broken view block must fail InvalidView, got {:?}",
        iv_err.err()
    );
    assert!(
        auth_iv.taint().is_tainted(),
        "query_view(Open) InvalidView on foreign Space must commit BranchTaint"
    );

    // 3. Cross-Space `list_notes(Open)` and `query_view(Open)` with `UnsupportedSortType`
    //    must commit `BranchTaint` (caller passes a scalar sort schema for `tags_list`,
    //    which Space B's live schema declares as `List(String)`).
    let unsupported_sort = SortSpec::new(vec![SortKey {
        column: SortColumn::Field {
            key: "tags_list".to_owned(),
            schema: FieldSchema {
                kind: FieldType::Scalar(ScalarType::String),
                nullable: true,
            },
        },
        direction: Direction::Asc,
    }])
    .unwrap();
    let (auth_ln_sort, ctx_b_ln_sort) = make_cross_agent();
    let ln_sort_err = runtime
        .engine()
        .list_notes(
            ctx_b_ln_sort,
            ReadRequest::Open {
                query: NoteQuery {
                    tag: None,
                    folder: None,
                    recursive: true,
                    classes: DocClass::all(),
                    lifecycle: LifecycleMask::Active,
                    filter: empty_filter(),
                    sort: unsupported_sort.clone(),
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await;
    assert!(
        matches!(
            ln_sort_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::UnsupportedSortType
        ),
        "list_notes sorting by list field must fail UnsupportedSortType, got {:?}",
        ln_sort_err.err()
    );
    assert!(
        auth_ln_sort.taint().is_tainted(),
        "list_notes(Open) UnsupportedSortType on foreign Space must commit BranchTaint"
    );

    let (auth_qv_sort, ctx_b_qv_sort) = make_cross_agent();
    let qv_sort_err = runtime
        .engine()
        .query_view(
            ctx_b_qv_sort,
            ReadRequest::Open {
                query: ViewQuery {
                    view: ViewRef {
                        note: view_note_id.clone(),
                        key: valid_view_key,
                    },
                    filter: empty_filter(),
                    sort: Some(unsupported_sort),
                    group_by: None,
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await;
    assert!(
        matches!(
            qv_sort_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::UnsupportedSortType
        ),
        "query_view sorting by list field must fail UnsupportedSortType, got {:?}",
        qv_sort_err.err()
    );
    assert!(
        auth_qv_sort.taint().is_tainted(),
        "query_view(Open) UnsupportedSortType on foreign Space must commit BranchTaint"
    );

    // 4a. Cross-Space `note_links` with mismatched cursor (`cursor.note != note`) must fail
    //     `CursorStale` BEFORE checking note visibility and leave `BranchTaint` clean.
    let (auth_nl, ctx_b_nl) = make_cross_agent();
    let mismatched_cursor = notarium_projections::NoteLinkCursor {
        cut: notarium_core::model::SnapshotCut {
            scope: scope_b.clone(),
            generation: gen1,
            canonical_seq: SpaceSeq::new(1).unwrap(),
            projected_seq: SpaceSeq::new(1).unwrap(),
        },
        note: NoteId::from_bytes(rand16()),
        direction: NoteLinkDirection::Outgoing,
        src_dense_id: 0,
        link_ord: 0,
    };
    let nl_err = runtime
        .engine()
        .note_links(
            ctx_b_nl,
            &NoteId::from_bytes(rand16()),
            NoteLinkDirection::Outgoing,
            Some(&mismatched_cursor),
            PageLimit::new(10).unwrap(),
        )
        .await;
    assert!(
        matches!(
            nl_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "note_links with mismatched cursor target must fail CursorStale, got {:?}",
        nl_err.err()
    );
    assert!(
        !auth_nl.taint().is_tainted(),
        "note_links mismatched cursor rejection must not taint BranchTaint"
    );

    // 4b. Cross-Space `note_links` with MATCHING `(scope, note, direction)` but stale `cut`
    //     compares against live foreign-Space sequence state (`permit.head()` / erasure fence),
    //     so it MUST fail `CursorStale` (not `ResourceNotFound`) AND commit cross-Space taint.
    let absent_note = NoteId::from_bytes(rand16());
    let (auth_nl_stale, ctx_b_nl_stale) = make_cross_agent();
    let stale_cut_cursor = notarium_projections::NoteLinkCursor {
        cut: notarium_core::model::SnapshotCut {
            scope: scope_b.clone(),
            generation: gen1,
            canonical_seq: SpaceSeq::new(1).unwrap(),
            projected_seq: SpaceSeq::new(1).unwrap(),
        },
        note: absent_note.clone(),
        direction: NoteLinkDirection::Outgoing,
        src_dense_id: 0,
        link_ord: 0,
    };
    let nl_stale_err = runtime
        .engine()
        .note_links(
            ctx_b_nl_stale,
            &absent_note,
            NoteLinkDirection::Outgoing,
            Some(&stale_cut_cursor),
            PageLimit::new(10).unwrap(),
        )
        .await;
    assert!(
        matches!(
            nl_stale_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "note_links with stale cut on absent note must fail CursorStale (not ResourceNotFound), got {:?}",
        nl_stale_err.err()
    );
    assert!(
        auth_nl_stale.taint().is_tainted(),
        "note_links stale cut rejection compares against live foreign-Space head and must taint BranchTaint"
    );

    // 4c. Cross-Space `chat_backlinks_page`: stale `after.generation` and wrong-incarnation
    //     `causal` fail BEFORE `can_view_active` (zero taint, even on absent note IDs),
    //     while a future target-Space cutoff fails `InvalidCutoff` WITH taint.
    let (auth_cb_gen, ctx_b_cb_gen) = make_cross_agent();
    let stale_gen_cursor = notarium_projections::ChatBacklinkCursor {
        scope: scope_b.clone(),
        note: absent_note.clone(),
        generation: notarium_core::ids::ProjectionGeneration::new(99).unwrap(),
        after: (
            scope_b.space_id.clone(),
            notarium_core::ids::ChatThreadId::from_bytes(rand16()),
            notarium_core::ids::ThreadEntrySeq::new(1).unwrap(),
        ),
    };
    let cb_gen_err = runtime
        .engine()
        .chat_backlinks_page(
            ctx_b_cb_gen,
            &absent_note,
            CausalBasis::Await(AwaitWatermarks::default()),
            Some(&stale_gen_cursor),
            PageLimit::new(10).unwrap(),
        )
        .await;
    assert!(
        matches!(
            cb_gen_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "chat_backlinks_page with stale generation cursor on absent note must fail CursorStale before note check, got {:?}",
        cb_gen_err.err()
    );
    assert!(!auth_cb_gen.taint().is_tainted());

    let wrong_inc_scope_b = HistoryScope {
        space_id: scope_b.space_id.clone(),
        incarnation: HistoryIncarnation::from_bytes(rand16()),
    };
    let (auth_cb_inc, ctx_b_cb_inc) = make_cross_agent();
    let cb_inc_err = runtime
        .engine()
        .chat_backlinks_page(
            ctx_b_cb_inc,
            &absent_note,
            CausalBasis::Await(AwaitWatermarks::at(
                wrong_inc_scope_b.clone(),
                SpaceSeq::new(1).unwrap(),
            )),
            None,
            PageLimit::new(10).unwrap(),
        )
        .await;
    assert!(
        matches!(
            cb_inc_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::HistoryIncarnationMismatch
        ),
        "chat_backlinks_page with wrong causal incarnation on absent note must fail HistoryIncarnationMismatch before note check, got {:?}",
        cb_inc_err.err()
    );
    assert!(!auth_cb_inc.taint().is_tainted());

    let (auth_cb_cut, ctx_b_cb_cut) = make_cross_agent();
    let cb_cut_err = runtime
        .engine()
        .chat_backlinks_page(
            ctx_b_cb_cut,
            &absent_note,
            CausalBasis::Await(AwaitWatermarks::at(scope_b.clone(), SpaceSeq::MAX)),
            None,
            PageLimit::new(10).unwrap(),
        )
        .await;
    assert!(
        matches!(
            cb_cut_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidCutoff
        ),
        "chat_backlinks_page with future cutoff must fail InvalidCutoff before note check, got {:?}",
        cb_cut_err.err()
    );
    assert!(
        auth_cb_cut.taint().is_tainted(),
        "chat_backlinks_page target-Space InvalidCutoff must commit taint"
    );

    // 4c2. `ReadRequest::Continue` with invalid `cursor.version` fails in Phase 0 (zero taint),
    //      while post-boundary `CursorScopeMismatch` (wrong authority on a live cursor) and
    //      unknown `effective_read` (`CursorStale`) on a foreign Space commit cross-Space taint;
    //      and `StructuralReadPort::hydrate` with a future `projected_seq` fails `InvalidCutoff`
    //      WITH cross-Space taint.
    {
        let mut cursor_open_page = runtime
            .engine()
            .list_notes(
                SpaceContext::new(make_cross_agent().0, scope_b.clone(), budget()).unwrap(),
                ReadRequest::Open {
                    query: NoteQuery {
                        tag: None,
                        folder: None,
                        recursive: true,
                        classes: DocClass::all(),
                        lifecycle: LifecycleMask::Active,
                        filter: empty_filter(),
                        sort: SortSpec::default(),
                        limit: PageLimit::new(1).unwrap(),
                    },
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                },
            )
            .await
            .unwrap();
        let valid_cursor = cursor_open_page
            .children
            .next
            .take()
            .expect("Space B must contain >1 note so limit=1 emits a continuation cursor");
        {
            let mut bad_ver = valid_cursor.clone();
            bad_ver.version = 2;
            let (auth_ver, ctx_ver) = make_cross_agent();
            let ver_err = runtime
                .engine()
                .list_notes(ctx_ver, ReadRequest::Continue { cursor: bad_ver })
                .await;
            assert!(
                matches!(
                    ver_err,
                    Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                        if diagnostic.reason == notarium_core::error::ValidationReason::CursorScopeMismatch
                ),
                "bad cursor.version must fail CursorScopeMismatch in Phase 0, got {:?}",
                ver_err.err()
            );
            assert!(
                !auth_ver.taint().is_tainted(),
                "Phase-0 bad cursor.version must not taint"
            );

            // Different authority (different GrantId/AgentRunId) presenting the valid retained
            // cursor observes retained-read existence and MUST commit cross-Space taint on
            // CursorScopeMismatch.
            let (diff_grant_auth, diff_ctx) = make_cross_agent();
            let diff_err = runtime
                .engine()
                .list_notes(
                    diff_ctx,
                    ReadRequest::Continue {
                        cursor: valid_cursor.clone(),
                    },
                )
                .await;
            assert!(
                matches!(
                    diff_err,
                    Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                        if diagnostic.reason == notarium_core::error::ValidationReason::CursorScopeMismatch
                ),
                "mismatched authority on retained cursor must fail CursorScopeMismatch, got {:?}",
                diff_err.err()
            );
            assert!(
                diff_grant_auth.taint().is_tainted(),
                "post-boundary CursorScopeMismatch on live foreign cursor must commit taint"
            );

            // Unknown effective_read on an active foreign Space probes retained-read state
            // and MUST fail CursorStale WITH cross-Space taint committed.
            let mut missing_cursor = valid_cursor.clone();
            missing_cursor.effective_read = EffectiveReadId::from_bytes(rand16());
            let (auth_miss, ctx_miss) = make_cross_agent();
            let miss_err = runtime
                .engine()
                .list_notes(
                    ctx_miss,
                    ReadRequest::Continue {
                        cursor: missing_cursor.clone(),
                    },
                )
                .await;
            assert!(
                matches!(
                    miss_err,
                    Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                        if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
                ),
                "unknown effective_read on active foreign Space must fail CursorStale, got {:?}",
                miss_err.err()
            );
            assert!(
                auth_miss.taint().is_tainted(),
                "post-boundary CursorStale on active foreign Space must commit taint"
            );

            let (auth_vmiss, ctx_vmiss) = make_cross_agent();
            let vmiss_err = runtime
                .engine()
                .query_view(
                    ctx_vmiss,
                    ReadRequest::Continue {
                        cursor: missing_cursor,
                    },
                )
                .await;
            assert!(
                matches!(
                    vmiss_err,
                    Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                        if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
                ),
                "query_view(Continue) unknown effective_read on active foreign Space must fail CursorStale, got {:?}",
                vmiss_err.err()
            );
            assert!(
                auth_vmiss.taint().is_tainted(),
                "query_view(Continue) post-boundary CursorStale on active foreign Space must commit taint"
            );

            // Registration gap (`pre_permit == None` on an unregistered granted Space) must
            // fail closed with `NotReady` and ZERO taint on both `list_notes(Continue)` and
            // `query_view(Continue)` instead of probing retained reads without a live permit.
            let unregistered_scope = HistoryScope {
                space_id: SpaceId::from_bytes(rand16()),
                incarnation: HistoryIncarnation::from_bytes(rand16()),
            };
            let make_unregistered_agent = || {
                let principal = owner_a.auth().principal().clone();
                let grant = SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                };
                let grants = BTreeMap::from([
                    (scope_a.space_id.clone(), grant.clone()),
                    (unregistered_scope.space_id.clone(), grant),
                ]);
                let human = EngineAuthContext::for_human(VerifiedHuman::attest(
                    principal,
                    GrantId::from_bytes(rand16()),
                    grants.clone(),
                    true,
                ));
                let auth = human
                    .for_agent_run(
                        AgentRunId::from_bytes(rand16()),
                        scope_a.space_id.clone(),
                        ChatAudience::Personal,
                        grants,
                    )
                    .unwrap();
                let ctx =
                    SpaceContext::new(auth.clone(), unregistered_scope.clone(), budget()).unwrap();
                (auth, ctx)
            };
            let mut gap_cursor = valid_cursor;
            gap_cursor.scope = unregistered_scope.clone();
            let (auth_ln_gap, ctx_ln_gap) = make_unregistered_agent();
            let ln_gap_err = runtime
                .engine()
                .list_notes(
                    ctx_ln_gap,
                    ReadRequest::Continue {
                        cursor: gap_cursor.clone(),
                    },
                )
                .await;
            assert!(
                matches!(
                    ln_gap_err,
                    Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                        if diagnostic.reason == notarium_core::error::ValidationReason::NotReady
                ),
                "list_notes(Continue) during registration gap must fail closed NotReady, got {:?}",
                ln_gap_err.err()
            );
            assert!(
                !auth_ln_gap.taint().is_tainted(),
                "list_notes(Continue) registration-gap NotReady must leave BranchTaint untainted"
            );

            let (auth_qv_gap, ctx_qv_gap) = make_unregistered_agent();
            let qv_gap_err = runtime
                .engine()
                .query_view(ctx_qv_gap, ReadRequest::Continue { cursor: gap_cursor })
                .await;
            assert!(
                matches!(
                    qv_gap_err,
                    Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                        if diagnostic.reason == notarium_core::error::ValidationReason::NotReady
                ),
                "query_view(Continue) during registration gap must fail closed NotReady, got {:?}",
                qv_gap_err.err()
            );
            assert!(
                !auth_qv_gap.taint().is_tainted(),
                "query_view(Continue) registration-gap NotReady must leave BranchTaint untainted"
            );
        }

        // Cross-Space `StructuralReadPort::hydrate` with a future projected_seq hits
        // canonical fallback `InvalidCutoff` and MUST commit cross-Space taint.
        let (auth_hyd, ctx_hyd) = make_cross_agent();
        let future_cut = notarium_core::model::SnapshotCut {
            scope: scope_b.clone(),
            generation: gen1,
            canonical_seq: SpaceSeq::MAX,
            projected_seq: SpaceSeq::MAX,
        };
        let hyd_err = runtime
            .engine()
            .hydrate(ctx_hyd, future_cut, vec![absent_note.clone()])
            .await;
        assert!(
            matches!(
                hyd_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == notarium_core::error::ValidationReason::InvalidCutoff
            ),
            "hydrate with future cut must fail InvalidCutoff, got {:?}",
            hyd_err.err()
        );
        assert!(
            auth_hyd.taint().is_tainted(),
            "cross-Space StructuralReadPort::hydrate InvalidCutoff must commit taint"
        );
    }

    // 4d. Cross-Space `list_notes(Open)` and `query_view(Open)` check causal incarnation
    //     and pure filter syntax (`InvalidRange` / `UnsupportedQueryVersion`) BEFORE target
    //     folder/note existence checks (zero taint), and `query_view(Open)` commits taint on
    //     `DuplicateViewId` from an authorized foreign view note.
    let (auth_ln_inc, ctx_b_ln_inc) = make_cross_agent();
    let ln_inc_err = runtime
        .engine()
        .list_notes(
            ctx_b_ln_inc,
            ReadRequest::Open {
                query: NoteQuery {
                    tag: None,
                    folder: Some(FolderId::from_bytes(rand16())),
                    recursive: true,
                    classes: DocClass::all(),
                    lifecycle: LifecycleMask::Active,
                    filter: empty_filter(),
                    sort: SortSpec::default(),
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::at(
                    wrong_inc_scope_b,
                    SpaceSeq::new(1).unwrap(),
                )),
            },
        )
        .await;
    assert!(
        matches!(
            ln_inc_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::HistoryIncarnationMismatch
        ),
        "list_notes(Open) with wrong causal incarnation and absent folder must fail HistoryIncarnationMismatch, got {:?}",
        ln_inc_err.err()
    );
    assert!(!auth_ln_inc.taint().is_tainted());

    let (auth_ln_ver, ctx_b_ln_ver) = make_cross_agent();
    let bad_ver_filter = FieldFilterAstV1 {
        version: 2,
        predicate: Predicate::All(Vec::new()),
    };
    let ln_ver_err = runtime
        .engine()
        .list_notes(
            ctx_b_ln_ver,
            ReadRequest::Open {
                query: NoteQuery {
                    tag: None,
                    folder: Some(FolderId::from_bytes(rand16())),
                    recursive: true,
                    classes: DocClass::all(),
                    lifecycle: LifecycleMask::Active,
                    filter: bad_ver_filter,
                    sort: SortSpec::default(),
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await;
    assert!(
        matches!(
            ln_ver_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::UnsupportedQueryVersion
        ),
        "list_notes(Open) with UnsupportedQueryVersion on absent folder must fail UnsupportedQueryVersion before folder check, got {:?}",
        ln_ver_err.err()
    );
    assert!(!auth_ln_ver.taint().is_tainted());

    // DuplicateViewId on an authorized foreign view note must commit BranchTaint.
    let dup_view_key = ViewKey::from_bytes(rand16());
    let dup_view_note_id = NoteId::from_bytes(rand16());
    let dup_view_carrier = format!(
        "---\ntitle: Dup View Note\n---\n\n\
         ```nota\nid: {dup_view_key}\ntype: table\nsource: {{scope: space}}\n```\n\n\
         ```nota\nid: {dup_view_key}\ntype: table\nsource: {{scope: space}}\n```\n"
    );
    store
        .create_note(
            owner_b.clone(),
            mutation(
                &owner_b,
                CreateNote {
                    folder_page: false,
                    note: dup_view_note_id.clone(),
                    parent: None,
                    slug: "dup-view-note".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: dup_view_carrier,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope_b).await;
    let (auth_dup_v, ctx_b_dup_v) = make_cross_agent();
    let dup_v_err = runtime
        .engine()
        .query_view(
            ctx_b_dup_v,
            ReadRequest::Open {
                query: ViewQuery {
                    view: ViewRef {
                        note: dup_view_note_id,
                        key: dup_view_key,
                    },
                    filter: empty_filter(),
                    sort: None,
                    group_by: None,
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await;
    assert!(
        matches!(
            dup_v_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::DuplicateViewId
        ),
        "query_view on duplicate view id note must fail DuplicateViewId, got {:?}",
        dup_v_err.err()
    );
    assert!(
        auth_dup_v.taint().is_tainted(),
        "query_view(Open) DuplicateViewId on foreign Space must commit BranchTaint"
    );

    // 6. `query_graph` `Neighborhood` (non-matching filter -> ResourceNotFound) and
    //    `Lens { cluster }` (missing cluster -> ResourceNotFound) on a foreign Space
    //    must commit BranchTaint (no zero-taint frontmatter/cluster existence oracle).
    let (auth_gn, ctx_b_gn) = make_cross_agent();
    let gn_err = runtime
        .engine()
        .query_graph(
            ctx_b_gn,
            notarium_core::ports::GraphQuery {
                tier: notarium_core::ports::GraphTier::Neighborhood {
                    note: view_note_id.clone(),
                    hops: 1,
                },
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::Eq {
                        key: "nonexistent_flag".to_owned(),
                        value: ScalarValue::String("impossible".to_owned()),
                    },
                },
                causal: Some(CausalBasis::Await(AwaitWatermarks::default())),
            },
        )
        .await;
    assert!(
        matches!(
            gn_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "query_graph Neighborhood non-matching filter must return ResourceNotFound, got {:?}",
        gn_err.err()
    );
    assert!(
        auth_gn.taint().is_tainted(),
        "query_graph Neighborhood ResourceNotFound on foreign Space must commit BranchTaint"
    );

    let (auth_gl, ctx_b_gl) = make_cross_agent();
    let gl_err = runtime
        .engine()
        .query_graph(
            ctx_b_gl,
            notarium_core::ports::GraphQuery {
                tier: notarium_core::ports::GraphTier::Lens {
                    cluster: Some(notarium_core::ids::ClusterId::from_bytes(rand16())),
                    project: None,
                    tags: vec![],
                },
                filter: empty_filter(),
                causal: Some(CausalBasis::Await(AwaitWatermarks::default())),
            },
        )
        .await;
    assert!(
        matches!(
            gl_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "query_graph Lens missing cluster must return ResourceNotFound, got {:?}",
        gl_err.err()
    );
    assert!(
        auth_gl.taint().is_tainted(),
        "query_graph Lens ResourceNotFound on foreign Space must commit BranchTaint"
    );

    // 7. Pure caller-side filter syntax (`__proto__`) fails in Phase 0 with ZERO
    //    taint on `list_notes(Open)`, while `acquire_snapshot` + `filter_notes`
    //    on a foreign Space commits boundary taint.
    let (auth_fb_bad, ctx_b_fb_bad) = make_cross_agent();
    let bad_filter = FieldFilterAstV1 {
        version: 1,
        predicate: Predicate::Eq {
            key: "__proto__".to_owned(),
            value: ScalarValue::String("x".to_owned()),
        },
    };
    let ln_bad_err = runtime
        .engine()
        .list_notes(
            ctx_b_fb_bad,
            ReadRequest::Open {
                query: NoteQuery {
                    folder: None,
                    recursive: true,
                    classes: DocClass::all(),
                    lifecycle: LifecycleMask::Active,
                    tag: None,
                    filter: bad_filter,
                    sort: SortSpec::default(),
                    limit: PageLimit::new(10).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await;
    assert!(
        matches!(
            ln_bad_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidQuery
        ),
        "list_notes with __proto__ must fail InvalidQuery in Phase 0, got {:?}",
        ln_bad_err.err()
    );
    assert!(
        !auth_fb_bad.taint().is_tainted(),
        "Phase 0 pure syntax failure must not taint BranchTaint"
    );
    let (auth_fb_schema, ctx_b_fb_schema) = make_cross_agent();
    let snap_schema = notarium_core::ports::StructuralReadPort::acquire_snapshot(
        runtime.engine().as_ref(),
        ctx_b_fb_schema,
        CausalBasis::Await(AwaitWatermarks::default()),
    )
    .await
    .unwrap();
    assert!(
        auth_fb_schema.taint().is_tainted(),
        "acquire_snapshot on foreign Space must commit boundary taint"
    );
    let schema_filter = FieldFilterAstV1 {
        version: 1,
        predicate: Predicate::Eq {
            key: "weight".to_owned(),
            value: ScalarValue::String("wrong-type".to_owned()),
        },
    };
    let fb_schema_err = snap_schema.filter_notes(&schema_filter).await;
    assert!(
        matches!(
            fb_schema_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidQuery
        ),
        "filter_notes schema type mismatch must fail InvalidQuery, got {:?}",
        fb_schema_err.err()
    );
    assert!(
        auth_fb_schema.taint().is_tainted(),
        "schema-disclosing filter_notes InvalidQuery on foreign Space must commit BranchTaint"
    );

    // 8. `chat_backlinks_page` with non-target causal incarnation mismatch must fail
    //    `HistoryIncarnationMismatch` BEFORE checking target note existence (zero taint).
    let (auth_cb_non_target, ctx_b_cb_non_target) = make_cross_agent();
    let non_target_wm =
        AwaitWatermarks::from_receipts([notarium_core::receipt::MutationReceiptToken::new(
            HistoryScope {
                space_id: scope_a.space_id.clone(),
                incarnation: HistoryIncarnation::from_bytes(rand16()),
            },
            SpaceSeq::new(1).unwrap(),
        )
        .unwrap()]);
    let cb_nt_err = runtime
        .engine()
        .chat_backlinks_page(
            ctx_b_cb_non_target,
            &absent_note,
            CausalBasis::Await(non_target_wm),
            None,
            PageLimit::new(10).unwrap(),
        )
        .await;
    assert!(
        matches!(
            cb_nt_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::HistoryIncarnationMismatch
        ),
        "chat_backlinks_page non-target incarnation mismatch must fail before target check, got {:?}",
        cb_nt_err.err()
    );
    assert!(
        !auth_cb_non_target.taint().is_tainted(),
        "chat_backlinks_page non-target incarnation mismatch must leave BranchTaint untainted"
    );

    // 9. `chat_backlinks_page` with non-zero target cutoff (`required <= head`) + absent note
    //    commits staged taint on `ResourceNotFound`; and interleaved valid + bad foreign
    //    watermarks reject `HistoryIncarnationMismatch` in Phase 1 with ZERO taint.
    let (auth_cb_neg, ctx_b_cb_neg) = make_cross_agent();
    let neg_wm = AwaitWatermarks::at(scope_b.clone(), SpaceSeq::new(1).unwrap());
    let cb_neg_err = runtime
        .engine()
        .chat_backlinks_page(
            ctx_b_cb_neg,
            &absent_note,
            CausalBasis::Await(neg_wm),
            None,
            PageLimit::new(10).unwrap(),
        )
        .await;
    assert!(
        matches!(
            cb_neg_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "chat_backlinks_page with non-zero cutoff and absent note must fail ResourceNotFound, got {:?}",
        cb_neg_err.err()
    );
    assert!(
        auth_cb_neg.taint().is_tainted(),
        "chat_backlinks_page non-zero cutoff + ResourceNotFound on foreign Space must commit BranchTaint"
    );

    // Two distinct foreign Spaces (`scope_b` and `scope_c`), ordered so the
    // valid foreign watermark is visited FIRST in BTreeMap order and the bad
    // foreign incarnation SECOND. Target is `scope_a` (caller's primary Space)
    // so only foreign watermarks can introduce taint:
    // - Interleaved [valid foreign 1, bad incarnation foreign 2] fails
    //   `HistoryIncarnationMismatch` in Phase 0 with ZERO taint.
    // - Paired positive control [valid foreign 1 ahead-of-head, valid foreign 2]
    //   passes Phase 0 and fails `InvalidCutoff` in Phase 1 WITH taint committed.
    let (scope_c, _owner_c) = open_space(&store, SpaceKind::Shared).await;
    sync(&store, &runtime, &scope_c).await;
    let make_three_space_agent_on_a = || {
        let principal = owner_a.auth().principal().clone();
        let grant = SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let grants = BTreeMap::from([
            (scope_a.space_id.clone(), grant.clone()),
            (scope_b.space_id.clone(), grant.clone()),
            (scope_c.space_id.clone(), grant),
        ]);
        let human = EngineAuthContext::for_human(VerifiedHuman::attest(
            principal,
            GrantId::from_bytes(rand16()),
            grants.clone(),
            true,
        ));
        let auth = human
            .for_agent_run(
                AgentRunId::from_bytes(rand16()),
                scope_a.space_id.clone(),
                ChatAudience::Personal,
                grants,
            )
            .unwrap();
        let ctx_a = SpaceContext::new(auth.clone(), scope_a.clone(), budget()).unwrap();
        (auth, ctx_a)
    };
    let (first_foreign, second_foreign) = if scope_b.space_id < scope_c.space_id {
        (scope_b.clone(), scope_c.clone())
    } else {
        (scope_c.clone(), scope_b.clone())
    };
    let (auth_cb_interleaved, ctx_a_cb_interleaved) = make_three_space_agent_on_a();
    let interleaved_wm = AwaitWatermarks::from_receipts([
        notarium_core::receipt::MutationReceiptToken::new(
            first_foreign.clone(),
            SpaceSeq::new(1).unwrap(),
        )
        .unwrap(),
        notarium_core::receipt::MutationReceiptToken::new(
            HistoryScope {
                space_id: second_foreign.space_id.clone(),
                incarnation: HistoryIncarnation::from_bytes(rand16()),
            },
            SpaceSeq::new(1).unwrap(),
        )
        .unwrap(),
    ]);
    let cb_il_err = runtime
        .engine()
        .chat_backlinks_page(
            ctx_a_cb_interleaved,
            &absent_note,
            CausalBasis::Await(interleaved_wm),
            None,
            PageLimit::new(10).unwrap(),
        )
        .await;
    assert!(
        matches!(
            cb_il_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::HistoryIncarnationMismatch
        ),
        "interleaved distinct foreign space incarnations must fail HistoryIncarnationMismatch, got {:?}",
        cb_il_err.err()
    );
    assert!(
        !auth_cb_interleaved.taint().is_tainted(),
        "interleaved bad incarnation across distinct foreign Spaces must leave BranchTaint untainted"
    );

    let (auth_cb_positive, ctx_a_cb_positive) = make_three_space_agent_on_a();
    let positive_wm = AwaitWatermarks::from_receipts([
        notarium_core::receipt::MutationReceiptToken::new(
            first_foreign,
            SpaceSeq::new(999).unwrap(),
        )
        .unwrap(),
        notarium_core::receipt::MutationReceiptToken::new(
            second_foreign,
            SpaceSeq::new(1).unwrap(),
        )
        .unwrap(),
    ]);
    let cb_pos_err = runtime
        .engine()
        .chat_backlinks_page(
            ctx_a_cb_positive,
            &absent_note,
            CausalBasis::Await(positive_wm),
            None,
            PageLimit::new(10).unwrap(),
        )
        .await;
    assert!(
        matches!(
            cb_pos_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidCutoff
        ),
        "paired positive control with valid foreign incarnations and ahead-of-head cutoff must fail InvalidCutoff, got {:?}",
        cb_pos_err.err()
    );
    assert!(
        auth_cb_positive.taint().is_tainted(),
        "paired positive control InvalidCutoff on foreign Space watermark must commit BranchTaint"
    );

    // 10. `project_note_counts` positive-side causal cutoff (`required > 0 && required <= head`)
    //     + absent project folder must commit staged taint on `ResourceNotFound`.
    let (auth_pc_neg, ctx_b_pc_neg) = make_cross_agent();
    let pc_neg_err = runtime
        .engine()
        .note_reads()
        .project_note_counts(
            ctx_b_pc_neg,
            notarium_core::model::FolderRef {
                space_id: scope_b.space_id.clone(),
                folder_id: FolderId::from_bytes(rand16()),
            },
            CausalBasis::Await(AwaitWatermarks::at(
                scope_b.clone(),
                SpaceSeq::new(1).unwrap(),
            )),
            None,
        )
        .await;
    assert!(
        matches!(
            pc_neg_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "project_note_counts on absent folder must fail ResourceNotFound, got {:?}",
        pc_neg_err.err()
    );
    assert!(
        auth_pc_neg.taint().is_tainted(),
        "project_note_counts non-zero cutoff + ResourceNotFound on foreign Space must commit BranchTaint"
    );

    // 11. Cross-Space `StructuralReadPort::hydrate` with a cut predating a hard-purge
    //     erasure fence MUST fail `CursorStale` WITH cross-Space taint committed, while
    //     the paired primary-Space control fails `CursorStale` WITHOUT taint.
    {
        let purge_note_b = NoteId::from_bytes(rand16());
        store
            .create_note(
                owner_b.clone(),
                mutation(
                    &owner_b,
                    CreateNote {
                        folder_page: false,
                        note: purge_note_b.clone(),
                        parent: None,
                        slug: "erasure-fence-target-b".to_owned(),
                        class: DocClass::UserDoc,
                        carrier: "---\ntitle: Erasure Target B\n---\n\nbody\n".to_owned(),
                    },
                ),
            )
            .await
            .unwrap();
        sync(&store, &runtime, &scope_b).await;
        let pre_purge_snap_b = runtime
            .engine()
            .acquire_snapshot(
                owner_b.clone(),
                CausalBasis::Await(AwaitWatermarks::default()),
            )
            .await
            .unwrap();
        let pre_purge_cut_b = pre_purge_snap_b.cut().clone();
        drop(pre_purge_snap_b);
        store
            .delete_note(
                owner_b.clone(),
                mutation(
                    &owner_b,
                    DeleteNote {
                        note: purge_note_b,
                        disposition: DeleteDisposition::Purge,
                    },
                ),
            )
            .await
            .unwrap();
        sync(&store, &runtime, &scope_b).await;

        let (auth_purge_b, ctx_purge_b) = make_cross_agent();
        let purge_b_err = runtime
            .engine()
            .hydrate(ctx_purge_b, pre_purge_cut_b, vec![absent_note.clone()])
            .await;
        assert!(
            matches!(
                purge_b_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
            ),
            "hydrate on foreign Space with pre-purge cut must fail CursorStale, got {:?}",
            purge_b_err.err()
        );
        assert!(
            auth_purge_b.taint().is_tainted(),
            "foreign-Space hydrate pre-purge CursorStale must commit cross-Space taint"
        );

        // Paired primary-Space control: same pre-purge CursorStale on caller's own primary
        // Space must leave BranchTaint untainted.
        let purge_note_a = NoteId::from_bytes(rand16());
        store
            .create_note(
                owner_a.clone(),
                mutation(
                    &owner_a,
                    CreateNote {
                        folder_page: false,
                        note: purge_note_a.clone(),
                        parent: None,
                        slug: "erasure-fence-target-a".to_owned(),
                        class: DocClass::UserDoc,
                        carrier: "---\ntitle: Erasure Target A\n---\n\nbody\n".to_owned(),
                    },
                ),
            )
            .await
            .unwrap();
        sync(&store, &runtime, &scope_a).await;
        let pre_purge_snap_a = runtime
            .engine()
            .acquire_snapshot(
                owner_a.clone(),
                CausalBasis::Await(AwaitWatermarks::default()),
            )
            .await
            .unwrap();
        let pre_purge_cut_a = pre_purge_snap_a.cut().clone();
        drop(pre_purge_snap_a);
        store
            .delete_note(
                owner_a.clone(),
                mutation(
                    &owner_a,
                    DeleteNote {
                        note: purge_note_a,
                        disposition: DeleteDisposition::Purge,
                    },
                ),
            )
            .await
            .unwrap();
        sync(&store, &runtime, &scope_a).await;

        let (auth_purge_a, ctx_purge_a) = make_three_space_agent_on_a();
        let purge_a_err = runtime
            .engine()
            .hydrate(ctx_purge_a, pre_purge_cut_a, vec![absent_note])
            .await;
        assert!(
            matches!(
                purge_a_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
            ),
            "hydrate on primary Space with pre-purge cut must fail CursorStale, got {:?}",
            purge_a_err.err()
        );
        assert!(
            !auth_purge_a.taint().is_tainted(),
            "primary-Space hydrate pre-purge CursorStale must leave BranchTaint untainted"
        );

        // Empty-notes `hydrate` with a future cutoff (`> permit.head()`) MUST still fail
        // `InvalidCutoff` (and commit cross-Space taint on a foreign Space).
        let snap_now_b = runtime
            .engine()
            .acquire_snapshot(
                owner_b.clone(),
                CausalBasis::Await(AwaitWatermarks::default()),
            )
            .await
            .unwrap();
        let mut future_cut_b = snap_now_b.cut().clone();
        drop(snap_now_b);
        future_cut_b.projected_seq =
            SpaceSeq::new(future_cut_b.projected_seq.get().saturating_add(50)).unwrap();
        let (auth_future_b, ctx_future_b) = make_cross_agent();
        let future_empty_err = runtime
            .engine()
            .hydrate(ctx_future_b, future_cut_b, Vec::new())
            .await;
        assert!(
            matches!(
                future_empty_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == notarium_core::error::ValidationReason::InvalidCutoff
            ),
            "empty-notes hydrate with future cutoff must fail InvalidCutoff, got {future_empty_err:?}"
        );
        assert!(
            auth_future_b.taint().has_external_read(),
            "foreign-Space empty-notes future-cutoff InvalidCutoff must commit external taint"
        );

        // Deterministic pause-hook deadlock proofs for `list_notes(Continue)` and
        // `query_view(Continue)`: pause each continuation mid-read (`AfterReadPayload`),
        // then commit a canonical write BEFORE resuming the pause. If `pre_permit` were
        // held across `notes_page`/`view_page` (or `publication` across `live.read()`),
        // the canonical writer (`LiveVisibilityFence::for_write`) would deterministically
        // deadlock until the timeout fires.
        let (cont_dir, _) = create_folder(&store, &owner_a, None, "cont-pause-dir", false).await;
        store
            .create_note(
                owner_a.clone(),
                mutation(
                    &owner_a,
                    CreateNote {
                        folder_page: true,
                        note: NoteId::from_bytes([0xC8; 16]),
                        parent: Some(cont_dir.clone()),
                        slug: "index".into(),
                        class: DocClass::UserDoc,
                        carrier: "---\ntitle: Cont Cover\n---\n\ncover body\n".into(),
                    },
                ),
            )
            .await
            .unwrap();
        for idx in 0..4u8 {
            store
                .create_note(
                    owner_a.clone(),
                    mutation(
                        &owner_a,
                        CreateNote {
                            folder_page: false,
                            note: NoteId::from_bytes([
                                0xC9, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                            ]),
                            parent: Some(cont_dir.clone()),
                            slug: format!("cont-race-note-{idx}"),
                            class: DocClass::UserDoc,
                            carrier: format!(
                                "---\ntitle: Cont Race {idx}\nkind: race\n---\n\nbody {idx}\n"
                            ),
                        },
                    ),
                )
                .await
                .unwrap();
        }
        let race_view_key = ViewKey::from_bytes(rand16());
        let race_view_note = create_note(
            &store,
            &owner_a,
            None,
            "cont-race-view",
            DocClass::UserDoc,
            format!("```nota\nid: {race_view_key}\ntype: table\nsource: {{scope: space}}\n```\n"),
        )
        .await;
        sync(&store, &runtime, &scope_a).await;

        // 1. `list_notes(Continue)` with `folder_page: true` cover note -> hits `AfterReadPayload`.
        let list_page1 = runtime
            .engine()
            .list_notes(
                owner_a.clone(),
                ReadRequest::Open {
                    query: NoteQuery {
                        tag: None,
                        folder: Some(cont_dir.clone()),
                        recursive: false,
                        classes: BTreeSet::from([DocClass::UserDoc]),
                        lifecycle: LifecycleMask::Active,
                        filter: empty_filter(),
                        sort: SortSpec::new(vec![SortKey {
                            column: SortColumn::UpdatedAt,
                            direction: Direction::Desc,
                        }])
                        .unwrap(),
                        limit: PageLimit::new(2).unwrap(),
                    },
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                },
            )
            .await
            .unwrap();
        assert!(
            list_page1.page.is_some(),
            "folder cover note must be hydrated so AfterReadPayload fires deterministically"
        );
        let list_cursor = list_page1
            .children
            .next
            .expect("list_notes Open must return continuation cursor");
        let mut list_pause = runtime
            .engine()
            .pause_after_read_payload_for_test(&scope_a)
            .unwrap();
        let engine_for_list = runtime.engine();
        let list_req = engine_for_list.list_notes(
            owner_a.clone(),
            ReadRequest::Continue {
                cursor: list_cursor,
            },
        );
        let (list_cont_res, ()) = tokio::join!(list_req, async {
            tokio::time::timeout(
                Duration::from_secs(3),
                list_pause.reached_feed_boundary_for_test(),
            )
            .await
            .expect("list_notes(Continue) must reach AfterReadPayload pause hook")
            .unwrap();
            tokio::time::timeout(
                Duration::from_secs(3),
                store.create_note(
                    owner_a.clone(),
                    mutation(
                        &owner_a,
                        CreateNote {
                            folder_page: false,
                            note: NoteId::from_bytes([0xCB; 16]),
                            parent: Some(cont_dir.clone()),
                            slug: "deterministic-list-writer".into(),
                            class: DocClass::UserDoc,
                            carrier: "---\ntitle: Writer\n---\n\nbody\n".into(),
                        },
                    ),
                ),
            )
            .await
            .expect("canonical writer must NOT deadlock behind paused list_notes(Continue)")
            .unwrap();
            list_pause.resume_for_test().await.unwrap();
        });
        assert!(
            matches!(
                list_cont_res,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
            ),
            "resumed list_notes(Continue) after concurrent write must fail CursorStale, got {list_cont_res:?}"
        );

        // 2. `query_view(Continue)` -> hits `AfterReadPayload` in `view_page`.
        sync(&store, &runtime, &scope_a).await;
        let view_page1 = runtime
            .engine()
            .query_view(
                owner_a.clone(),
                ReadRequest::Open {
                    query: ViewQuery {
                        view: ViewRef {
                            note: race_view_note.note.clone(),
                            key: race_view_key.clone(),
                        },
                        filter: empty_filter(),
                        sort: None,
                        group_by: None,
                        limit: PageLimit::new(2).unwrap(),
                    },
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                },
            )
            .await
            .unwrap();
        let view_cursor = view_page1
            .rows
            .next
            .expect("query_view Open must return continuation cursor");
        let mut view_pause = runtime
            .engine()
            .pause_after_read_payload_for_test(&scope_a)
            .unwrap();
        let engine_for_view = runtime.engine();
        let view_req = engine_for_view.query_view(
            owner_a.clone(),
            ReadRequest::Continue {
                cursor: view_cursor,
            },
        );
        let (view_cont_res, ()) = tokio::join!(view_req, async {
            tokio::time::timeout(
                Duration::from_secs(3),
                view_pause.reached_feed_boundary_for_test(),
            )
            .await
            .expect("query_view(Continue) must reach AfterReadPayload pause hook")
            .unwrap();
            tokio::time::timeout(
                Duration::from_secs(3),
                store.create_note(
                    owner_a.clone(),
                    mutation(
                        &owner_a,
                        CreateNote {
                            folder_page: false,
                            note: NoteId::from_bytes([0xCC; 16]),
                            parent: None,
                            slug: "deterministic-view-writer".into(),
                            class: DocClass::UserDoc,
                            carrier: "---\ntitle: View Writer\n---\n\nbody\n".into(),
                        },
                    ),
                ),
            )
            .await
            .expect("canonical writer must NOT deadlock behind paused query_view(Continue)")
            .unwrap();
            view_pause.resume_for_test().await.unwrap();
        });
        assert!(
            matches!(
                view_cont_res,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
            ),
            "resumed query_view(Continue) after concurrent write must fail CursorStale, got {view_cont_res:?}"
        );
    }

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn continue_reads_fail_closed_when_admissions_permanently_closed() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();

    let principal = PrincipalId::from_bytes(rand16());
    let make_space = |slug: &str| {
        let store = store.clone();
        let principal = principal.clone();
        let slug = slug.to_owned();
        async move {
            let scope = HistoryScope {
                space_id: SpaceId::from_bytes(rand16()),
                incarnation: HistoryIncarnation::from_bytes(rand16()),
            };
            store
                .create_space(CreateSpaceSpec {
                    space_id: scope.space_id.clone(),
                    incarnation: scope.incarnation,
                    root_folder_id: FolderId::from_bytes(rand16()),
                    slug,
                    kind: SpaceKind::Personal,
                    owner: principal.clone(),
                    active_epoch: LeaseEpoch::new(1).unwrap(),
                    initial_last_seq: SpaceSeq::ZERO,
                    created_at: None,
                })
                .await
                .unwrap();
            let ctx = owner_ctx(&scope, &principal);
            (scope, ctx)
        }
    };

    // 1. Space for `list_notes(Continue)` (with `folder_page: true` cover note)
    let (scope_list, ctx_list) = make_space("close-list").await;
    let (list_dir, _) = create_folder(&store, &ctx_list, None, "docs", false).await;
    store
        .create_note(
            ctx_list.clone(),
            mutation(
                &ctx_list,
                CreateNote {
                    folder_page: true,
                    note: NoteId::from_bytes(rand16()),
                    parent: Some(list_dir.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "---\ntitle: Cover\n---\n\ncover\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    for i in 0..3u8 {
        create_note(
            &store,
            &ctx_list,
            Some(list_dir.clone()),
            &format!("list-item-{i}"),
            DocClass::UserDoc,
            format!("---\ntitle: List {i}\n---\n\nbody\n"),
        )
        .await;
    }

    // 2. Space for `query_view(Continue)`
    let (scope_view, ctx_view) = make_space("close-view").await;
    for i in 0..3u8 {
        create_note(
            &store,
            &ctx_view,
            None,
            &format!("view-item-{i}"),
            DocClass::UserDoc,
            format!("---\ntitle: View {i}\n---\n\nbody\n"),
        )
        .await;
    }
    let view_key = ViewKey::from_bytes(rand16());
    let view_note = create_note(
        &store,
        &ctx_view,
        None,
        "close-view-def",
        DocClass::UserDoc,
        format!("```nota\nid: {view_key}\ntype: table\nsource: {{scope: space}}\n```\n"),
    )
    .await;

    // 3. Space for `chat_backlinks_page(after = Some)`
    let (scope_bl, ctx_bl) = make_space("close-backlinks").await;
    let target_note = create_note(
        &store,
        &ctx_bl,
        None,
        "bl-target",
        DocClass::UserDoc,
        "---\ntitle: Target\n---\n\nbody\n".into(),
    )
    .await;
    let thread_id = ChatThreadId::from_bytes(rand16());
    store
        .create_chat(
            ctx_bl.clone(),
            mutation(
                &ctx_bl,
                CreateChat {
                    thread: thread_id.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: principal.clone(),
                    project_folder: None,
                    title: "Backlink Thread".into(),
                },
            ),
        )
        .await
        .unwrap();
    let target_ref = NoteRef {
        space_id: scope_bl.space_id.clone(),
        note_id: target_note.note.clone(),
    };
    let mut parent = ThreadEntrySeq::ZERO;
    for i in 0..3u8 {
        parent = store
            .append_chat(
                ctx_bl.clone(),
                mutation(
                    &ctx_bl,
                    AppendChat {
                        tool_calls: Vec::new(),
                        interruption: None,
                        compacts_through: None,
                        egress_delta: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        thread: thread_id.clone(),
                        parent,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text(format!("ref {i}")),
                        referenced_notes: vec![target_ref.clone()],
                        tainted: false,
                    },
                ),
            )
            .await
            .unwrap()
            .value
            .seq;
    }

    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();
    sync(&store, &runtime, &scope_list).await;
    sync(&store, &runtime, &scope_view).await;
    sync(&store, &runtime, &scope_bl).await;

    // Open all 3 page-1 cursors before permanent close.
    let list_cursor = engine
        .list_notes(
            ctx_list.clone(),
            ReadRequest::Open {
                query: NoteQuery {
                    tag: None,
                    folder: Some(list_dir),
                    recursive: false,
                    classes: BTreeSet::from([DocClass::UserDoc]),
                    lifecycle: LifecycleMask::Active,
                    filter: empty_filter(),
                    sort: SortSpec::new(vec![SortKey {
                        column: SortColumn::UpdatedAt,
                        direction: Direction::Desc,
                    }])
                    .unwrap(),
                    limit: PageLimit::new(1).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap()
        .children
        .next
        .expect("list_notes Open must yield continuation cursor");
    let view_cursor = engine
        .query_view(
            ctx_view.clone(),
            ReadRequest::Open {
                query: ViewQuery {
                    view: ViewRef {
                        note: view_note.note,
                        key: view_key,
                    },
                    filter: empty_filter(),
                    sort: None,
                    group_by: None,
                    limit: PageLimit::new(1).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap()
        .rows
        .next
        .expect("query_view Open must yield continuation cursor");
    let backlinks = LinkReadPort::chat_backlinks_page(
        engine.as_ref(),
        ctx_bl.clone(),
        target_note.note.clone(),
        CausalBasis::Await(AwaitWatermarks::default()),
        None,
        PageLimit::new(2).unwrap(),
    )
    .await
    .unwrap();
    // Each occurrence and both title fields must share one allocation per thread.
    assert_eq!(backlinks.links.len(), 2);
    let title = &backlinks.links[0].title;
    assert_eq!(title.as_bytes(), b"Backlink Thread");
    for link in &backlinks.links {
        assert_eq!(link.thread.id, thread_id);
        for field in [&link.title, &link.thread.title] {
            assert_eq!(field.len(), title.len());
            assert_eq!(field.as_ptr(), title.as_ptr());
        }
    }
    let bl_cursor = backlinks
        .next
        .expect("chat_backlinks_page Open must yield continuation cursor");

    // Arm `AfterReadPayload` on all 3 Spaces so all 3 continuations pass pre-admission
    // and pause right before final delivery admission.
    let mut p_list = engine
        .pause_after_read_payload_for_test(&scope_list)
        .unwrap();
    let mut p_view = engine
        .pause_after_read_payload_for_test(&scope_view)
        .unwrap();
    let mut p_bl = engine.pause_after_read_payload_for_test(&scope_bl).unwrap();

    let f_list = engine.list_notes(
        ctx_list,
        ReadRequest::Continue {
            cursor: list_cursor,
        },
    );
    let f_view = engine.query_view(
        ctx_view,
        ReadRequest::Continue {
            cursor: view_cursor,
        },
    );
    let f_bl = LinkReadPort::chat_backlinks_page(
        engine.as_ref(),
        ctx_bl,
        target_note.note,
        CausalBasis::Await(AwaitWatermarks::default()),
        Some(bl_cursor),
        PageLimit::new(1).unwrap(),
    );

    let (r_list, r_view, r_bl, ()) = tokio::join!(f_list, f_view, f_bl, async {
        tokio::time::timeout(
            Duration::from_secs(3),
            p_list.reached_feed_boundary_for_test(),
        )
        .await
        .expect("list_notes(Continue) must hit AfterReadPayload")
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(3),
            p_view.reached_feed_boundary_for_test(),
        )
        .await
        .expect("query_view(Continue) must hit AfterReadPayload")
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(3),
            p_bl.reached_feed_boundary_for_test(),
        )
        .await
        .expect("chat_backlinks_page(after=Some) must hit AfterReadPayload")
        .unwrap();

        engine.close_publication_permanently_for_test();

        p_list.resume_for_test().await.unwrap();
        p_view.resume_for_test().await.unwrap();
        p_bl.resume_for_test().await.unwrap();
    });

    for (label, res) in [
        ("list_notes(Continue)", r_list.map(|_| ())),
        ("query_view(Continue)", r_view.map(|_| ())),
        ("chat_backlinks_page(after=Some)", r_bl.map(|_| ())),
    ] {
        assert!(
            matches!(
                res,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == notarium_core::error::ValidationReason::NotReady
            ),
            "{label} must fail closed with NotReady after permanent publication close, got {res:?}"
        );
    }

    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[path = "projection_regressions/read_windows.rs"]
mod read_windows;
