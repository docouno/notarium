//! Exercise MCP reads against current and deliberately lagging projections.
use super::*;
use notarium_canonical::CreateFolderSpec;
use notarium_core::model::FolderRef;
use notarium_projections::{
    ProjectedNoteReadPort, ProjectionConfig, ProjectionEngine, ProjectorRuntime,
};
use notarium_search::{
    SearchDependencies, SearchEngine,
    config::{SearchConfig, VectorMode},
};

pub(super) async fn wait_projected(fixture: &RuntimeFixture, ctx: &SpaceContext) {
    let head = fixture
        .canonical
        .space(budget(), ctx.scope().space_id.clone())
        .await
        .unwrap()
        .last_seq;
    fixture
        .projections
        .real
        .get()
        .unwrap()
        .projection
        .wait_for_projected(ctx.scope(), head, &budget())
        .await
        .unwrap();
}

pub(super) struct DerivedReads {
    pub projection_calls: std::sync::Mutex<Vec<(std::time::Duration, Option<SpaceSeq>)>>,
    pub notes: ProjectedNoteReadPort,
    pub projection: Arc<ProjectionEngine>,
    pub search: Arc<SearchEngine>,
}

async fn create(
    fixture: &RuntimeFixture,
    key: u8,
    project: &str,
    title: &str,
    body: &str,
) -> Value {
    let created = call(
        fixture,
        &fixture.human,
        key,
        "create_note",
        json!({"project": project, "title": title, "body": body}),
    )
    .await
    .unwrap();
    created.structured_content["noteId"].clone()
}

pub(super) struct ProjectorHarness {
    pub root: DataRoot,
    pub projector: ProjectorRuntime,
    pg_pool: Option<sqlx::PgPool>,
    schema_prefix: &'static str,
}

impl ProjectorHarness {
    pub(super) async fn open(fixture: &RuntimeFixture, schema_prefix: &'static str) -> Self {
        let root = DataRoot::new(
            fixture
                .storage
                .root
                .as_ref()
                .or(fixture.temporary_blob_root.as_ref())
                .unwrap(),
        );
        Self::open_for(
            &fixture.canonical,
            &fixture.canonical_config,
            root,
            schema_prefix,
        )
        .await
    }

    pub(super) async fn open_for(
        canonical: &CanonicalStore,
        config: &CanonicalConfig,
        root: DataRoot,
        schema_prefix: &'static str,
    ) -> Self {
        match &config.sql {
            SqlBackendConfig::Postgres { connect, .. } => {
                let options = notarium_canonical::build_pg_connect_options(connect);
                let pool = sqlx::PgPool::connect_with(options).await.unwrap();
                let projector = ProjectorRuntime::start_postgres_ephemeral(
                    canonical.clone(),
                    MaintenanceContext {
                        authority: ServiceAuthority::admit(ServicePurpose::Projection),
                        budget: budget(),
                    },
                    pool.clone(),
                    schema_prefix,
                    root.clone(),
                    ProjectionGeneration::new(1).unwrap(),
                    ProjectionConfig::default(),
                )
                .await
                .unwrap();
                Self {
                    root,
                    projector,
                    pg_pool: Some(pool),
                    schema_prefix,
                }
            }
            SqlBackendConfig::Sqlite { .. } => {
                let projector = ProjectorRuntime::start_sqlite(
                    canonical.clone(),
                    MaintenanceContext {
                        authority: ServiceAuthority::admit(ServicePurpose::Projection),
                        budget: budget(),
                    },
                    root.clone(),
                    ProjectionGeneration::new(1).unwrap(),
                    ProjectionConfig::default(),
                )
                .await
                .unwrap();
                Self {
                    root,
                    projector,
                    pg_pool: None,
                    schema_prefix,
                }
            }
        }
    }

    pub(super) async fn bind_reads(
        fixture: &RuntimeFixture,
        schema_prefix: &'static str,
        scope: &notarium_core::model::HistoryScope,
    ) -> (Self, Arc<ProjectionEngine>, Arc<SearchEngine>) {
        let proj_harness = Self::open(fixture, schema_prefix).await;
        let root = proj_harness.root.clone();
        let projection = proj_harness.projector.engine();
        let search = Arc::new(SearchEngine::start(
            SearchConfig::new(root, VectorMode::Disabled),
            SearchDependencies::new(Arc::new(fixture.canonical.clone()), projection.clone()),
        ));
        search.start_space(scope.clone()).unwrap();
        assert!(
            fixture
                .projections
                .real
                .set(DerivedReads {
                    projection_calls: Default::default(),
                    notes: projection.note_reads(),
                    projection: projection.clone(),
                    search: search.clone(),
                })
                .is_ok()
        );
        (proj_harness, projection, search)
    }

    pub(super) async fn shutdown(self) {
        self.projector.shutdown().await.unwrap();
        if let Some(pool) = self.pg_pool {
            for suffix in ["g1", "ctrl"] {
                let stmt = format!(
                    "DROP SCHEMA IF EXISTS \"{}_{suffix}\" CASCADE",
                    self.schema_prefix
                );
                let _ = sqlx::query(sqlx::AssertSqlSafe(stmt)).execute(&pool).await;
            }
            pool.close().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_project_scoped_mcp_reads_follow_committed_changes() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_project_scoped_mcp_reads_follow_committed_changes(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_project_scoped_mcp_reads_follow_committed_changes() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_project_scoped_mcp_reads_follow_committed_changes(true).await;
}

async fn exercise_project_scoped_mcp_reads_follow_committed_changes(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "mcp_derived_reads").await;
    let space = fixture.personal_scope().await;
    let (proj_harness, projection, search) =
        ProjectorHarness::bind_reads(&fixture, "proj_derived_reads", space.scope()).await;

    let home = fixture
        .canonical
        .read_space(&space.scope().space_id)
        .await
        .unwrap();
    let project_id = FolderId::from_bytes([61; 16]);
    for (id, slug) in [
        (project_id.clone(), "guides"),
        (FolderId::from_bytes([62; 16]), "private"),
    ] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: space.scope().clone(),
                active_epoch: home.active_epoch,
                folder_id: id,
                parent: None,
                slug: slug.into(),
                display_name: slug.into(),
                is_project: true,
                project_slug: Some(slug.into()),
                actor: fixture.human.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let project = format!("{}/guides", home.slug);
    let sibling = format!("{}/private", home.slug);
    let views = [64, 65]
        .into_iter()
        .map(|byte| {
            let key = ViewKey::from_bytes([byte; 16]);
            format!(
                "```nota\nid: {key}\ntype: table\nsource: {{scope: space, tags: [library]}}\n```\n"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let view = create(&fixture, 1, &project, "Reading list", &views).await;
    let body = "---\ntags: [library]\n---\nA concordance for archival research.\n";
    let inside = create(&fixture, 2, &project, "Available", body).await;
    let outside = create(&fixture, 3, &sibling, "Restricted", body).await;
    let reader = fixture.pat(BearerScope::Read, false).await;
    let scoped = AccountContext::new(
        reader
            .auth()
            .restrict_to_project(&FolderRef {
                space_id: home.space.id.clone(),
                folder_id: project_id.clone(),
            })
            .unwrap(),
        budget(),
    );
    let denied = call(&fixture, &scoped, 4, "get_note", json!({"ref": outside})).await;
    assert!(matches!(
        denied,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    let bootstrap = call(
        &fixture,
        &scoped,
        12,
        "start_session",
        json!({"project":project}),
    )
    .await
    .unwrap();
    let overview = &bootstrap.structured_content["project"];
    assert_eq!(overview["index"]["noteCount"], 2);
    assert_eq!(overview["knownValues"]["tags"], json!(["library"]));

    // A project index can exceed its metadata budget after the episode commits.
    *fixture.projections.fail_next_project_counts.lock().unwrap() = Some(DomainError::validation(
        notarium_core::error::ValidationReason::BudgetExceeded,
    ));
    let start = |key| {
        call(
            &fixture,
            &scoped,
            key,
            "start_session",
            json!({"project":project}),
        )
    };
    let limited = start(15).await.unwrap().structured_content;
    assert!(limited["session"]["id"].is_string());
    assert_eq!(limited["project"]["id"], json!(project_id));
    assert_eq!(limited["project"]["index"]["countsAvailable"], false);
    assert!(limited["project"]["index"].get("noteCount").is_none());
    assert!(limited["project"].get("knownValues").is_none());
    let replay = start(15).await.unwrap().structured_content;
    assert_eq!(replay["session"]["id"], limited["session"]["id"]);
    assert_eq!(replay["project"]["index"]["noteCount"], 2);

    // A folder page can exceed its own budget independently of the counts.
    *fixture.projections.fail_next_child_folders.lock().unwrap() = Some(DomainError::validation(
        notarium_core::error::ValidationReason::BudgetExceeded,
    ));
    let limited = start(16).await.unwrap().structured_content;
    assert!(limited["session"]["id"].is_string());
    let index = &limited["project"]["index"];
    assert_eq!(index["folders"], json!([]));
    assert_eq!(index["truncated"], true);
    assert_eq!(index["noteCount"], 2);
    let replay = start(16).await.unwrap().structured_content;
    assert_eq!(replay["session"]["id"], limited["session"]["id"]);
    assert_eq!(replay["project"]["index"]["truncated"], false);

    let directory = call(
        &fixture,
        &scoped,
        5,
        "list_notes",
        json!({"project": project, "tag":"library"}),
    )
    .await
    .unwrap();
    assert_eq!(directory.structured_content["total"], 1);
    assert_eq!(directory.structured_content["items"][0]["noteId"], inside);
    let rendered = call(&fixture, &scoped, 6, "get_note", json!({"ref": view}))
        .await
        .unwrap();
    let table = &rendered.structured_content["views"][0];
    assert_eq!(table["status"], "ready", "{table}");
    assert_eq!(table["rows"].as_array().unwrap().len(), 1);
    assert_eq!(table["rows"][0]["id"], inside);

    for (key, tool, field) in [(7, "search", "results"), (8, "recall", "sources")] {
        let mut input = json!({"query":"concordance", "project":project});
        if tool == "recall" {
            input["depth"] = json!(3);
        }
        let result = call(&fixture, &scoped, key, tool, input).await.unwrap();
        let hits = result.structured_content[field].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0]["noteId"], inside);
    }

    let mut pause = projection
        .pause_before_projection_for_test(space.scope(), 1)
        .unwrap();
    let added = create(
        &fixture,
        13,
        &project,
        "Further reading",
        "---\ntags: [library]\n---\nNew material.\n",
    )
    .await;
    let held = tokio::time::timeout(budget().remaining, pause.reached())
        .await
        .unwrap()
        .unwrap();

    // View evaluation waits briefly for the newly added member. The graph's
    // best-effort port can still return its older cut during this same call.
    let observed = &fixture.projections.real.get().unwrap().projection_calls;
    observed.lock().unwrap().clear();
    let pending = call(&fixture, &scoped, 14, "get_note", json!({"ref":view}))
        .await
        .unwrap();
    assert_eq!(
        pending.structured_content["views"][0]["status"],
        "incomplete"
    );
    assert_eq!(pending.structured_content["links"]["status"], "incomplete");
    {
        let calls = observed.lock().unwrap();
        assert_eq!(calls.len(), 3, "two views followed by a graph request");
        assert_eq!(calls[0].1, Some(held.last_seq));
        assert_eq!(calls[1].1, Some(held.last_seq));
        assert_eq!(calls[2].1, Some(held.last_seq));
        assert!(
            calls.windows(2).all(|pair| pair[1].0 < pair[0].0),
            "each read must receive only the remaining call budget"
        );
    }
    pause.resume_for_test().await.unwrap();

    call(
        &fixture,
        &fixture.human,
        9,
        "delete_note",
        json!({"ref":inside}),
    )
    .await
    .unwrap();
    let after = call(
        &fixture,
        &scoped,
        10,
        "search",
        json!({"query":"concordance", "project":project}),
    )
    .await
    .unwrap();
    assert_eq!(after.structured_content["results"], json!([]));
    let after = call(&fixture, &scoped, 11, "get_note", json!({"ref": view}))
        .await
        .unwrap();
    let table = &after.structured_content["views"][0];
    assert_eq!(table["status"], "ready");
    assert_eq!(table["rows"].as_array().unwrap().len(), 1);
    assert_eq!(table["rows"][0]["id"], added);
    assert_eq!(after.structured_content["links"]["status"], "ready");

    recall_packs_after_recipient_consent(&fixture, &space, &project, &project_id).await;

    search.shutdown().await;
    proj_harness.shutdown().await;
    fixture.close().await;
}

async fn recall_packs_after_recipient_consent(
    fixture: &RuntimeFixture,
    space: &SpaceContext,
    project: &str,
    project_id: &FolderId,
) {
    use notarium_core::{auth::ChatAudience, classes::DocClass};
    use runtime_ability_cases::{approve_disclosure, loopback_provider};
    let allowed = NoteId::from_bytes([73; 16]);
    let mut creates = Vec::new();
    let ranked = [
        (
            71,
            DocClass::AgentMemory,
            "Recallrank triorank alpha",
            "triorank closedquorum",
        ),
        (
            72,
            DocClass::AgentMemory,
            "Recallrank triorank bravo",
            "triorank closedquorum",
        ),
        (73, DocClass::UserDoc, "Available evidence", "triorank"),
    ]
    .into_iter()
    .chain((100..198).map(|tag| {
        let extra = match tag {
            100..110 => "tenquorum",
            110 => "onlyweaklink [[ranked-00000000000000000000000000000001]]",
            _ => "",
        };
        (tag, DocClass::AgentMemory, "Recallrank memory", extra)
    }))
    .map(|(tag, class, title, extra)| {
        let body = format!(
            "recallrank {extra} windowprobe exactprobe {}",
            "evidence ".repeat(18)
        );
        ([tag; 16], class, title, body)
    });
    // Of 801 notes matching windowprobe, exactly 800 also match exactprobe.
    let boundary = (1_u128..=700).map(|index| {
        let body = if index < 700 {
            "windowprobe exactprobe"
        } else {
            "windowprobe"
        };
        (
            index.to_be_bytes(),
            DocClass::AgentMemory,
            "Memory",
            body.to_owned(),
        )
    });
    for (key, class, title, body) in ranked.chain(boundary) {
        let note = NoteId::from_bytes(key);
        creates.push(Mutation {
            identity: CommandIdentity {
                scope: space.scope().clone(),
                actor: space.auth().principal().clone(),
                key: CommandKey::from_bytes(key),
                hash: ContentDigest::from_bytes(*blake3::hash(&key).as_bytes()),
            },
            preconditions: Preconditions::default(),
            input: BatchItem::Create(CreateNote {
                slug: format!("ranked-{:032x}", u128::from_be_bytes(key)),
                note,
                parent: Some(project_id.clone()),
                class,
                carrier: format!("# {title}\n\n{body}\n"),
                folder_page: false,
            }),
        });
    }
    let mut head = SpaceSeq::ZERO;
    for items in creates.chunks(50) {
        let batch = fixture
            .canonical
            .accept_batch(
                space.clone(),
                AcceptBatch {
                    items: items.to_vec(),
                },
            )
            .await
            .unwrap();
        assert!(batch.items.iter().all(Result::is_ok), "{:?}", batch.items);
        head = batch.committed_high_watermark;
    }
    let reads = fixture.projections.real.get().unwrap();
    reads
        .projection
        .wait_for_projected(space.scope(), head, &budget())
        .await
        .unwrap();
    let query = SearchQuery {
        exclude_space_service: false,
        text: "recallrank".into(),
        filter: notarium_core::query::FieldFilterAstV1 {
            version: 1,
            predicate: notarium_core::query::Predicate::All(vec![]),
        },
        classes: [DocClass::AgentMemory, DocClass::UserDoc].into(),
        folder: Some(project_id.clone()),
        causal: CausalBasis::Await(notarium_core::receipt::AwaitWatermarks::at(
            space.scope().clone(),
            head,
        )),
        include_chats: false,
        top_k: PageLimit::new(200).unwrap(),
        model: None,
    };
    let all = reads
        .search
        .search(space.clone(), query.clone())
        .await
        .unwrap();
    assert_eq!(all.hits.len(), 101);
    assert_eq!(
        all.hits[100].card.document.provenance().reference().note_id,
        allowed
    );
    assert!(!all.truncated);

    struct OnlyClass {
        class: DocClass,
        inspected: std::sync::atomic::AtomicUsize,
    }
    impl OnlyClass {
        fn new(class: DocClass) -> Self {
            Self {
                class,
                inspected: Default::default(),
            }
        }
    }
    impl SearchRecipient for OnlyClass {
        fn admit<'a>(
            &'a self,
            card: &'a notarium_core::classes::ClassifiedMetadata,
        ) -> PortFuture<'a, bool> {
            self.inspected
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async move { Ok(card.class() == self.class) })
        }
    }
    recipient_graph_paths(
        fixture,
        space,
        project_id,
        &query,
        &OnlyClass::new(DocClass::UserDoc),
    )
    .await;
    let first = SearchQuery {
        top_k: PageLimit::new(1).unwrap(),
        ..query
    };
    for text in [
        "recallrank neverpresentz neverpresentq",
        "recallrank closedquorum neverpresentq",
    ] {
        // The best admitted one-clause match ranks behind 100 closed notes.
        let recipient = OnlyClass::new(DocClass::UserDoc);
        let relaxed = reads
            .search
            .search_for(
                space.clone(),
                SearchQuery {
                    text: text.into(),
                    ..first.clone()
                },
                Some(&recipient),
            )
            .await
            .unwrap();
        assert_eq!(relaxed.hits.len(), 1, "{text}");
        assert_eq!(
            relaxed.hits[0]
                .card
                .document
                .provenance()
                .reference()
                .note_id,
            allowed
        );
        assert!(!relaxed.truncated);
        assert_eq!(recipient.inspected.into_inner(), 101);
    }
    for (term, depth) in [("neverpresentz", 0), ("closedquorum", 0), ("tenquorum", 1)] {
        let recipient = OnlyClass::new(DocClass::AgentMemory);
        let mixed = reads
            .search
            .recall_for(
                space.clone(),
                RecallQuery {
                    query: SearchQuery {
                        text: format!("recallrank {term} neverpresentq"),
                        top_k: PageLimit::new(20).unwrap(),
                        ..first.clone()
                    },
                    graph_depth: depth,
                    token_budget: 32_768,
                    max_per_source: None,
                },
                Some(&recipient),
            )
            .await
            .unwrap();
        // Zero, two, or ten strict notes fill the same floor. Once full,
        // additional weak matches cannot contribute RRF votes or graph seeds.
        assert_eq!(mixed.hits.len(), 10, "{term}");
        assert!(!mixed.truncated, "{term}");
        if term == "tenquorum" {
            let ids: BTreeSet<_> = mixed
                .hits
                .iter()
                .map(|hit| hit.card.document.provenance().reference().note_id.clone())
                .collect();
            assert_eq!(
                ids,
                (100..110)
                    .map(|tag| NoteId::from_bytes([tag; 16]))
                    .collect()
            );
            assert_eq!(recipient.inspected.into_inner(), 10);
        }
    }
    let recalled = reads
        .search
        .recall_for(
            space.clone(),
            RecallQuery {
                query: first.clone(),
                graph_depth: 0,
                token_budget: 4096,
                max_per_source: None,
            },
            Some(&OnlyClass::new(DocClass::UserDoc)),
        )
        .await
        .unwrap();
    assert_eq!(recalled.hits.len(), 1);
    assert_eq!(
        recalled.hits[0]
            .card
            .document
            .provenance()
            .reference()
            .note_id,
        allowed
    );
    assert!(!recalled.truncated);
    for (text, overflow) in [("exactprobe", false), ("windowprobe", true)] {
        // The extra note is only a rank witness and never reaches admission.
        let recipient = OnlyClass::new(DocClass::Skill);
        let denied = reads
            .search
            .search_for(
                space.clone(),
                SearchQuery {
                    text: text.into(),
                    ..first.clone()
                },
                Some(&recipient),
            )
            .await
            .unwrap();
        assert!(denied.hits.is_empty());
        assert_eq!(denied.truncated, overflow, "{text}");
        assert_eq!(recipient.inspected.into_inner(), 800);
    }
    let first = SearchQuery {
        text: "triorank".into(),
        ..first
    };
    for (class, has_more) in [(DocClass::UserDoc, false), (DocClass::AgentMemory, true)] {
        let admitted = reads
            .search
            .search_for(space.clone(), first.clone(), Some(&OnlyClass::new(class)))
            .await
            .unwrap();
        assert_eq!(admitted.hits.len(), 1);
        assert_eq!(admitted.hits[0].card.document.provenance().class(), class);
        assert_eq!(admitted.truncated, has_more);
    }

    let all = call(
        fixture,
        &fixture.human,
        74,
        "search",
        json!({"query":"triorank", "project":project}),
    )
    .await
    .unwrap();
    let ranked = all.structured_content["results"].as_array().unwrap();
    assert_eq!(ranked.len(), 3);
    assert_eq!(ranked[2]["noteId"], json!(allowed));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(fixture, &fixture.human, &listener, 75, true).await;
    approve_disclosure(
        fixture,
        &fixture.human,
        &local,
        78,
        ProviderAttachmentTarget::Personal {
            owner: fixture.human.auth().principal().clone(),
            space: space.scope().space_id.clone(),
        },
        [DocClass::UserDoc].into(),
    )
    .await;
    let run = fixture
        .human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([81; 16]),
            space.scope().space_id.clone(),
            ChatAudience::Personal,
            fixture.human.auth().spaces().clone(),
        )
        .unwrap();
    for (tag, name, field) in [(82, "search", "results"), (83, "recall", "sources")] {
        let args = if name == "recall" {
            json!({"query":"recallrank closedquorum neverpresentq", "project":project, "depth":0, "budgetTokens":200, "maxPerSource":100})
        } else {
            json!({"query":"recallrank neverpresentz neverpresentq", "project":project, "limit":1})
        };
        let result = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(run.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([tag; 16]),
                },
                name,
                args,
            )
            .await
            .unwrap()
            .structured_content;
        assert!(result.get("truncated").is_none());
        let hits = result[field].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{result}");
        assert_eq!(hits[0]["noteId"], json!(allowed));
        if name == "recall" {
            assert!(
                result["context"]
                    .as_str()
                    .unwrap()
                    .contains("Available evidence")
            );
            let tokens = result["tokens"].as_u64().unwrap();
            assert!((100..=200).contains(&tokens), "{result}");
        }
    }

    // A retained search cut still applies the current folder boundary after a move.
    fixture
        .canonical
        .move_note(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: space.auth().principal().clone(),
                    key: CommandKey::from_bytes([84; 16]),
                    hash: ContentDigest::from_bytes([84; 32]),
                },
                preconditions: Preconditions::default(),
                input: MoveNote {
                    note: allowed.clone(),
                    parent: None,
                    slug: "moved-evidence".into(),
                },
            },
        )
        .await
        .unwrap();
    let metadata = fixture
        .canonical
        .read_search_candidate_metadata(space, head, vec![allowed.clone()])
        .await
        .unwrap();
    let moved = metadata[&allowed].provenance();
    assert_eq!(moved.current_project(), None);
    assert!(!moved.in_project(&FolderRef {
        space_id: space.scope().space_id.clone(),
        folder_id: project_id.clone()
    }));
}

async fn recipient_graph_paths(
    fixture: &RuntimeFixture,
    space: &SpaceContext,
    folder: &FolderId,
    base: &SearchQuery,
    recipient: &dyn SearchRecipient,
) {
    use notarium_core::classes::DocClass::{AgentMemory, UserDoc};
    let id = |n: u8| NoteId::from_bytes((10_000 + u128::from(n)).to_be_bytes());
    let nodes = [
        (1, UserDoc, "exit", "End", ""),
        (
            2,
            AgentMemory,
            "hidden-seed",
            "Hiddenseedmarker",
            "[[gated-exit]]",
        ),
        (3, UserDoc, "deep-exit", "Deep exit", ""),
        (4, AgentMemory, "bridge", "Bridge", "[[gated-deep-exit]]"),
        (5, UserDoc, "friend", "Friend", ""),
        (
            6,
            UserDoc,
            "start",
            "Visiblepathmarker",
            "[[gated-bridge]] [[gated-friend]]",
        ),
        (7, UserDoc, "late-exit", "Late exit", ""),
        (
            8,
            UserDoc,
            "late-start",
            "Late start",
            "lateseedmarker latecontrol [[gated-late-exit]]",
        ),
    ];
    let notes = nodes
        .into_iter()
        .map(|(n, class, slug, title, body)| (n, class, slug.to_owned(), title, body))
        .chain((16..32).map(|n| {
            (
                n,
                AgentMemory,
                format!("closed-{n}"),
                "Lateseedmarker",
                "lateseedmarker",
            )
        }));
    let items = notes
        .map(|(n, class, slug, title, body)| {
            let key = (10_000 + u128::from(n)).to_be_bytes();
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: space.auth().principal().clone(),
                    key: CommandKey::from_bytes(key),
                    hash: ContentDigest::from_bytes(*blake3::hash(&key).as_bytes()),
                },
                preconditions: Preconditions::default(),
                input: BatchItem::Create(CreateNote {
                    note: id(n),
                    parent: Some(folder.clone()),
                    slug: format!("gated-{slug}"),
                    class,
                    carrier: format!("---\ntitle: {title}\n---\n{body}\n"),
                    folder_page: false,
                }),
            }
        })
        .collect();
    let committed = fixture
        .canonical
        .accept_batch(space.clone(), AcceptBatch { items })
        .await
        .unwrap();
    assert!(
        committed.items.iter().all(Result::is_ok),
        "{:?}",
        committed.items
    );
    let engine = &fixture.projections.real.get().unwrap().search;
    let query = |text: &str| SearchQuery {
        text: text.into(),
        causal: CausalBasis::Await(notarium_core::receipt::AwaitWatermarks::at(
            space.scope().clone(),
            committed.committed_high_watermark,
        )),
        ..base.clone()
    };
    let ranked = engine
        .search(space.clone(), query("lateseedmarker"))
        .await
        .unwrap();
    assert_eq!(ranked.hits.len(), 17);
    assert_eq!(
        ranked.hits[16]
            .card
            .document
            .provenance()
            .reference()
            .note_id,
        id(8)
    );
    for (text, depth, ordinary_goal, expected) in [
        ("hiddenseedmarker", 1, 1, vec![]),
        ("visiblepathmarker", 2, 3, vec![5, 6]),
        ("visiblepathmarker", 3, 3, vec![5, 6]),
        ("latecontrol", 1, 7, vec![7, 8]),
        ("lateseedmarker", 1, 8, vec![7, 8]),
    ] {
        let request = RecallQuery {
            query: query(text),
            graph_depth: depth,
            token_budget: 16_384,
            max_per_source: None,
        };
        let ordinary = engine.recall(space.clone(), request.clone()).await.unwrap();
        assert!(
            ordinary
                .hits
                .iter()
                .any(|hit| hit.card.document.provenance().reference().note_id == id(ordinary_goal)),
            "ordinary {text}"
        );
        let delivered = engine
            .recall_for(space.clone(), request, Some(recipient))
            .await
            .unwrap();
        let ids: BTreeSet<_> = delivered
            .hits
            .iter()
            .map(|hit| hit.card.document.provenance().reference().note_id.clone())
            .collect();
        assert_eq!(
            ids,
            expected.into_iter().map(id).collect(),
            "{text} at depth {depth}"
        );
        if text == "visiblepathmarker" {
            let friend = delivered
                .hits
                .iter()
                .find(|hit| hit.card.document.provenance().reference().note_id == id(5))
                .unwrap();
            let expected_score = 0.25_f64 / (61.0 * (1.0 + 2.0_f64.ln()));
            assert!(
                (friend.score - expected_score).abs() < 1e-9,
                "a denied neighbor must not affect the boost"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_incremental_folder_cover_and_predicates() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_incremental_folder_cover_and_predicates(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_incremental_folder_cover_and_predicates() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_incremental_folder_cover_and_predicates(true).await;
}

async fn exercise_incremental_folder_cover_and_predicates(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "mcp_incremental_cover").await;
    let space = fixture.personal_scope().await;
    let root = DataRoot::new(
        fixture
            .storage
            .root
            .as_ref()
            .or(fixture.temporary_blob_root.as_ref())
            .unwrap(),
    );
    let mut pg_pool = None;
    let projector = if pg {
        let descriptor = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../../.artifacts/control-db-fixture/active.json");
        let desc: Value = serde_json::from_slice(&std::fs::read(descriptor).unwrap()).unwrap();
        let socket = desc["socket"].as_str().unwrap();
        let options = sqlx::postgres::PgConnectOptions::new_without_pgpass()
            .socket(socket)
            .port(5432)
            .username("postgres")
            .database("auth_mcp_incremental_cover");
        let pool = sqlx::PgPool::connect_with(options).await.unwrap();
        let proj = ProjectorRuntime::start_postgres_ephemeral(
            fixture.canonical.clone(),
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Projection),
                budget: budget(),
            },
            pool.clone(),
            "proj_inc_cover",
            root.clone(),
            ProjectionGeneration::new(1).unwrap(),
            ProjectionConfig::default(),
        )
        .await
        .unwrap();
        pg_pool = Some(pool);
        proj
    } else {
        ProjectorRuntime::start_sqlite(
            fixture.canonical.clone(),
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Projection),
                budget: budget(),
            },
            root.clone(),
            ProjectionGeneration::new(1).unwrap(),
            ProjectionConfig::default(),
        )
        .await
        .unwrap()
    };
    let projection = projector.engine();
    let search = Arc::new(SearchEngine::start(
        SearchConfig::new(root, VectorMode::Disabled),
        SearchDependencies::new(Arc::new(fixture.canonical.clone()), projection.clone()),
    ));
    search.start_space(space.scope().clone()).unwrap();
    assert!(
        fixture
            .projections
            .real
            .set(DerivedReads {
                projection_calls: Default::default(),
                notes: projection.note_reads(),
                projection: projection.clone(),
                search: search.clone(),
            })
            .is_ok()
    );

    let home = fixture
        .canonical
        .read_space(&space.scope().space_id)
        .await
        .unwrap();
    let project_id = FolderId::from_bytes([71; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: space.scope().clone(),
            active_epoch: home.active_epoch,
            folder_id: project_id.clone(),
            parent: None,
            slug: "atlas".into(),
            display_name: "Atlas".into(),
            is_project: true,
            project_slug: Some("atlas".into()),
            actor: fixture.human.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let project = format!("{}/atlas", home.slug);

    // 1. Space-root cover note must surface `folderPage.status == "present"` in `get_note`.
    let root_cover_id = NoteId::from_bytes([72; 16]);
    fixture
        .canonical
        .create_note(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([72; 16]),
                    hash: ContentDigest::from_bytes([72; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: root_cover_id.clone(),
                    parent: None,
                    slug: "index".into(),
                    class: notarium_core::classes::DocClass::UserDoc,
                    carrier: "# Space Home\n\nRoot cover.\n".into(),
                    folder_page: true,
                },
            },
        )
        .await
        .unwrap();
    let root_get = call(
        &fixture,
        &fixture.human,
        72,
        "get_note",
        json!({"ref": root_cover_id}),
    )
    .await
    .unwrap();
    assert_eq!(
        root_get.structured_content["folderPage"]["status"],
        "present"
    );

    // 2. Project folder page assignment must propagate incrementally via `"folder"` change_log event.
    let cover = call(
        &fixture,
        &fixture.human,
        73,
        "create_note",
        json!({
            "project": project,
            "path": "docs",
            "title": "Docs Cover",
            "body": "# Docs Cover\n",
            "folderPage": true,
        }),
    )
    .await
    .unwrap();
    let cover_id = cover.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let listed = call(
        &fixture,
        &fixture.human,
        74,
        "list_notes",
        json!({"project": project, "path": "docs"}),
    )
    .await
    .unwrap();
    assert_eq!(
        listed.structured_content["folderPage"]["status"], "present",
        "{}",
        listed.structured_content
    );
    assert_eq!(listed.structured_content["folderPage"]["noteId"], cover_id);
    assert_eq!(listed.structured_content["items"], json!([]));
    assert_eq!(listed.structured_content["total"], 0);

    // Trashing the cover note clears projected_folders.cover_note_id incrementally.
    call(
        &fixture,
        &fixture.human,
        75,
        "delete_note",
        json!({"ref": cover_id}),
    )
    .await
    .unwrap();
    let after_trash = call(
        &fixture,
        &fixture.human,
        76,
        "list_notes",
        json!({"project": project, "path": "docs"}),
    )
    .await
    .unwrap();
    assert_eq!(
        after_trash.structured_content["folderPage"]["status"],
        "missing"
    );

    // 3. Space schema field predicates + keyset pagination cursors on both SQLite and PG16.
    fixture
        .canonical
        .update_space_schema(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([76; 16]),
                    hash: ContentDigest::from_bytes([76; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_canonical::UpdateSpaceSchema {
                    schema_note: NoteId::from_bytes([76; 16]),
                    parent: None,
                    slug: "schema".into(),
                    carrier: "---\ntitle: Schema\n---\n".into(),
                    schema: std::collections::BTreeMap::from([(
                        "status".into(),
                        notarium_core::query::FieldSchema {
                            kind: notarium_core::query::FieldType::Scalar(
                                notarium_core::query::ScalarType::String,
                            ),
                            nullable: false,
                        },
                    )]),
                    expected_schema_revision: None,
                },
            },
        )
        .await
        .unwrap();
    let n1 = create(
        &fixture,
        77,
        &project,
        "Alpha",
        "---\nstatus: open\n---\nAlpha body.\n",
    )
    .await;
    let n2 = create(
        &fixture,
        78,
        &project,
        "Beta",
        "---\nstatus: open\n---\nBeta body.\n",
    )
    .await;
    let _n3 = create(
        &fixture,
        79,
        &project,
        "Gamma",
        "---\nstatus: closed\n---\nGamma body.\n",
    )
    .await;
    let page1 = call(
        &fixture,
        &fixture.human,
        80,
        "list_notes",
        json!({"project": project, "field": ["note.status:open"], "limit": 1}),
    )
    .await
    .unwrap();
    assert_eq!(page1.structured_content["total"], 2);
    assert_eq!(
        page1.structured_content["items"].as_array().unwrap().len(),
        1
    );
    let next_cursor = page1.structured_content["nextCursor"].as_str().unwrap();
    let page2 = call(
        &fixture,
        &fixture.human,
        81,
        "list_notes",
        json!({"project": project, "field": ["note.status:open"], "limit": 1, "cursor": next_cursor}),
    )
    .await
    .unwrap();
    assert_eq!(
        page2.structured_content["items"].as_array().unwrap().len(),
        1
    );
    let collected: BTreeSet<String> = [
        page1.structured_content["items"][0]["noteId"]
            .as_str()
            .unwrap()
            .to_owned(),
        page2.structured_content["items"][0]["noteId"]
            .as_str()
            .unwrap()
            .to_owned(),
    ]
    .into_iter()
    .collect();
    let expected_ids: BTreeSet<String> = [
        n1.as_str().unwrap().to_owned(),
        n2.as_str().unwrap().to_owned(),
    ]
    .into_iter()
    .collect();
    assert_eq!(collected, expected_ids);

    // 4. CausalBasis::Exact on query_graph waits for exact visibility and fails
    // closed instead of returning a stale cut when the target seq is absent.
    let n1_id = NoteId::parse(n1.as_str().unwrap()).unwrap();
    let exact_ok = notarium_core::ports::ViewGraphPort::query_graph(
        &*projection,
        space.clone(),
        GraphQuery {
            tier: GraphTier::Neighborhood {
                note: n1_id.clone(),
                hops: 1,
            },
            filter: notarium_core::query::FieldFilterAstV1 {
                version: 1,
                predicate: notarium_core::query::Predicate::All(Vec::new()),
            },
            causal: Some(CausalBasis::Exact(
                notarium_core::receipt::ReceiptSet::new([
                    notarium_core::receipt::MutationReceiptToken::new(
                        space.scope().clone(),
                        SpaceSeq::new(1).unwrap(),
                    )
                    .unwrap(),
                ])
                .unwrap(),
            )),
        },
    )
    .await
    .unwrap();
    assert!(
        exact_ok
            .nodes
            .iter()
            .any(|node| node.id == GraphNodeId::Note(n1_id.clone())),
        "CausalBasis::Exact query_graph must include committed note"
    );
    let mut short_space = space.clone();
    short_space.budget.remaining = std::time::Duration::from_millis(60);
    let exact_miss = notarium_core::ports::ViewGraphPort::query_graph(
        &*projection,
        short_space,
        GraphQuery {
            tier: GraphTier::Neighborhood {
                note: n1_id,
                hops: 1,
            },
            filter: notarium_core::query::FieldFilterAstV1 {
                version: 1,
                predicate: notarium_core::query::Predicate::All(Vec::new()),
            },
            causal: Some(CausalBasis::Exact(
                notarium_core::receipt::ReceiptSet::new([
                    notarium_core::receipt::MutationReceiptToken::new(
                        space.scope().clone(),
                        SpaceSeq::new(500_000).unwrap(),
                    )
                    .unwrap(),
                ])
                .unwrap(),
            )),
        },
    )
    .await;
    assert!(
        matches!(exact_miss, Err(PortError::DeadlineExceeded(_))),
        "CausalBasis::Exact with unreachable receipt must fail instead of returning stale cut: {exact_miss:?}"
    );

    // 5. MCP list_notes child folder pagination stays pinned to its opening cut
    // and returns CursorStale when a sibling folder is added after the cut.
    for (tag, sub) in [(82u8, "sub-a"), (83, "sub-b")] {
        call(
            &fixture,
            &fixture.human,
            tag,
            "create_note",
            json!({
                "project": project,
                "path": format!("cut-dir/{sub}"),
                "title": format!("Folder {sub}"),
                "body": format!("# Folder {sub}\n\nBody.\n"),
            }),
        )
        .await
        .unwrap();
    }
    let dir_page1 = call(
        &fixture,
        &fixture.human,
        84,
        "list_notes",
        json!({"project": project, "path": "cut-dir", "limit": 1}),
    )
    .await
    .unwrap();
    let dir_cursor = dir_page1.structured_content["nextCursor"]
        .as_str()
        .expect("page 1 must return nextCursor")
        .to_owned();
    let dir_page2 = call(
        &fixture,
        &fixture.human,
        85,
        "list_notes",
        json!({"project": project, "path": "cut-dir", "limit": 1, "cursor": dir_cursor}),
    )
    .await
    .unwrap();
    assert!(
        dir_page2.structured_content.get("nextCursor").is_none(),
        "page 2 must end the initial 2-folder cut"
    );
    call(
        &fixture,
        &fixture.human,
        86,
        "create_note",
        json!({
            "project": project,
            "path": "cut-dir/sub-z",
            "title": "Folder sub-z",
            "body": "# Folder sub-z\n\nBody.\n",
        }),
    )
    .await
    .unwrap();
    let stale_dir = call(
        &fixture,
        &fixture.human,
        87,
        "list_notes",
        json!({"project": project, "path": "cut-dir", "limit": 1, "cursor": dir_cursor}),
    )
    .await
    .map(|_| ());
    assert!(
        matches!(
            stale_dir,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
        ),
        "reusing list_notes folder cursor after adding sibling folder must return CursorStale: {stale_dir:?}"
    );

    // 6. Empty folder-scoped view (`status: "ready", rows: []`) must still emit a
    //    `FolderEgressWitness` for its authorized source folder so marking that folder
    //    as a nested project invalidates egress re-authorization and degrades subsequent
    //    project-pinned `get_note` views to `"incomplete"`.
    let atlas_ref = FolderRef {
        space_id: space.scope().space_id.clone(),
        folder_id: project_id.clone(),
    };
    let empty_view_id = FolderId::from_bytes([88; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: space.scope().clone(),
            active_epoch: home.active_epoch,
            folder_id: empty_view_id.clone(),
            parent: Some(project_id.clone()),
            slug: "empty-view-dir".into(),
            display_name: "Empty View Dir".into(),
            is_project: false,
            project_slug: None,
            actor: fixture.human.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let empty_view_key = ViewKey::from_bytes([88; 16]);
    let empty_view_note_created = call(
        &fixture,
        &fixture.human,
        88,
        "create_note",
        json!({
            "project": project,
            "title": "Empty Folder View",
            "body": format!(
                "# Empty View\n\n```nota\nid: {empty_view_key}\ntype: table\nsource: {{scope: folder, folder: \"/atlas/empty-view-dir\"}}\n```\n"
            ),
        }),
    )
    .await
    .unwrap();
    let empty_view_note = NoteId::parse(
        empty_view_note_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    wait_projected(&fixture, &space).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let human_acct = AccountContext::new(fixture.human.auth().clone(), budget());
    let local_provider =
        super::runtime_ability_cases::loopback_provider(&fixture, &human_acct, &listener, 89, true)
            .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human_acct,
        &local_provider,
        94,
        notarium_core::ports::ProviderAttachmentTarget::Personal {
            owner: human_acct.auth().principal().clone(),
            space: space.scope().space_id.clone(),
        },
        [notarium_core::classes::DocClass::UserDoc].into(),
    )
    .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human_acct,
        &local_provider,
        95,
        notarium_core::ports::ProviderAttachmentTarget::Project(atlas_ref.clone()),
        [notarium_core::classes::DocClass::UserDoc].into(),
    )
    .await;
    let pinned_auth = fixture
        .human
        .auth()
        .restrict_to_project(&atlas_ref)
        .unwrap()
        .for_agent_run(
            notarium_core::ids::AgentRunId::from_bytes([89; 16]),
            space.scope().space_id.clone(),
            notarium_core::auth::ChatAudience::Personal,
            fixture
                .human
                .auth()
                .restrict_to_project(&atlas_ref)
                .unwrap()
                .spaces()
                .clone(),
        )
        .unwrap();
    let empty_get = local_provider
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(pinned_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local_provider.resource.id.clone(),
                    model: local_provider.model.clone(),
                    primary_project: Some(atlas_ref.clone()),
                },
                request_key: CommandKey::from_bytes([89; 16]),
            },
            "get_note",
            json!({"ref": empty_view_note}),
        )
        .await
        .unwrap();
    assert_eq!(empty_get.structured_content["views"][0]["status"], "ready");
    assert_eq!(empty_get.structured_content["views"][0]["rows"], json!([]));
    assert!(
        empty_get
            .egress
            .folder_scopes
            .contains(&notarium_core::ports::FolderEgressScope {
                space_id: space.scope().space_id.clone(),
                project: Some(project_id.clone()),
            }),
        "empty folder-scoped view must record project folder scope: {:?}",
        empty_get.egress
    );
    assert!(
        empty_get
            .egress
            .disclosed_notes
            .contains(&notarium_core::model::NoteRef {
                space_id: space.scope().space_id.clone(),
                note_id: empty_view_note.clone(),
            }),
        "get_note must record disclosed note in disclosed_notes: {:?}",
        empty_get.egress
    );

    // Record the captured `empty_get.egress` on a chat branch before `empty-view-dir`
    // becomes a nested project, then verify live `acquire_egress` rejects it afterward.
    let thread = notarium_core::ids::ChatThreadId::from_bytes([91; 16]);
    fixture
        .canonical
        .create_chat(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([91; 16]),
                    hash: ContentDigest::from_bytes([91; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateChat {
                    thread: thread.clone(),
                    kind: notarium_core::ports::ChatThreadKind::Personal,
                    owner: fixture.human.auth().principal().clone(),
                    project_folder: Some(project_id.clone()),
                    title: "Empty View Egress".into(),
                },
            },
        )
        .await
        .unwrap();
    let pinned_run_scope =
        SpaceContext::new(pinned_auth.clone(), space.scope().clone(), budget()).unwrap();
    let claim = fixture
        .canonical
        .claim_active_run(
            pinned_run_scope.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: thread.clone(),
                run: notarium_core::ids::AgentRunId::from_bytes([89; 16]),
                expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(claim, notarium_core::ports::ClaimChatRunOutcome::Claimed);
    let appended = fixture
        .canonical
        .append_chat(
            pinned_run_scope,
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: pinned_auth.principal().clone(),
                    key: CommandKey::from_bytes([92; 16]),
                    hash: ContentDigest::from_bytes([92; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::AppendChat {
                    thread: thread.clone(),
                    parent: notarium_core::ids::ThreadEntrySeq::ZERO,
                    kind: notarium_core::ports::ChatEntryKind::Model,
                    body: notarium_core::ports::ChatInputBody::Text("recorded".into()),
                    tool_calls: vec![],
                    compacts_through: None,
                    egress_delta: Some(empty_get.egress.clone()),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: vec![],
                    tainted: false,
                },
            },
        )
        .await
        .unwrap();

    let entry_origin = notarium_core::classes::ProviderOrigin::Chat {
        space: space.scope().space_id.clone(),
        thread: thread.clone(),
        entry: appended.value.seq,
        digest: ContentDigest::from_bytes(*blake3::hash(b"recorded").as_bytes()),
        project: Some(project_id.clone()),
    };
    let control_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(pinned_auth.clone(), budget()),
            notarium_core::ports::ProviderEgressRequest {
                origins: vec![entry_origin.clone()],
                primary: space.scope().clone(),
                project: Some(atlas_ref.clone()),
                extra_spaces: std::collections::BTreeSet::new(),
                project_folders: std::collections::BTreeSet::new(),
                approved_abilities: None,
            },
            notarium_core::ports::Cancellation::default(),
        )
        .await
        .expect(
            "positive control: acquire_egress must succeed before folder becomes nested project",
        );
    drop(control_lease);

    // Mark `empty-view-dir` as a nested project: live folder disclosure under `atlas`
    // must now reject the folder and a fresh `get_note` must degrade the view to `"incomplete"`.
    let empty_snap = fixture
        .canonical
        .resolve_folder_path(space.clone(), Some(empty_view_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    fixture
        .canonical
        .mark_project(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([90; 16]),
                    hash: ContentDigest::from_bytes([90; 32]),
                },
                preconditions: Preconditions {
                    revision: Some(empty_snap.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::MarkProject {
                    folder: empty_view_id.clone(),
                    project_slug: "empty-nested".into(),
                    display_name: None,
                },
            },
        )
        .await
        .unwrap();
    wait_projected(&fixture, &space).await;

    let reauth = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(pinned_auth.clone(), budget()),
            notarium_core::ports::ProviderEgressRequest {
                origins: vec![entry_origin.clone()],
                primary: space.scope().clone(),
                project: Some(atlas_ref.clone()),
                extra_spaces: std::collections::BTreeSet::new(),
                project_folders: std::collections::BTreeSet::new(),
                approved_abilities: None,
            },
            notarium_core::ports::Cancellation::default(),
        )
        .await;
    assert!(
        reauth.is_ok(),
        "empty folder becoming a nested project keeps disclosed atlas note & atlas project scope valid: {:?}",
        reauth.err()
    );
    drop(reauth);

    let after_mark_get = local_provider
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(pinned_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local_provider.resource.id.clone(),
                    model: local_provider.model.clone(),
                    primary_project: Some(atlas_ref.clone()),
                },
                request_key: CommandKey::from_bytes([93; 16]),
            },
            "get_note",
            json!({"ref": empty_view_note}),
        )
        .await
        .unwrap();
    assert_eq!(
        after_mark_get.structured_content["views"][0]["status"], "incomplete",
        "project-pinned get_note must degrade view targeting newly nested project to incomplete: {}",
        after_mark_get.structured_content
    );

    // Space-wide `nota` view targeting top-level project `/atlas` (which now contains
    // nested project `empty-nested`) must emit `space_metadata`, preventing later
    // re-egress when narrowed to `project = Some(atlas_ref)`.
    let wide_view_key = ViewKey::from_bytes([94; 16]);
    let wide_subtree_view = NoteId::from_bytes([94; 16]);
    fixture
        .canonical
        .create_note(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([94; 16]),
                    hash: ContentDigest::from_bytes([94; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: wide_subtree_view.clone(),
                    parent: Some(project_id.clone()),
                    slug: "wide-subtree-view".into(),
                    class: notarium_core::classes::DocClass::UserDoc,
                    folder_page: false,
                    carrier: format!(
                        "# Wide Subtree\n\n```nota\nid: {wide_view_key}\ntype: table\nsource: {{scope: folder, folder: \"/atlas\"}}\n```\n"
                    ),
                },
            },
        )
        .await
        .unwrap();
    wait_projected(&fixture, &space).await;
    let wide_auth = fixture
        .human
        .auth()
        .for_agent_run(
            notarium_core::ids::AgentRunId::from_bytes([94; 16]),
            space.scope().space_id.clone(),
            notarium_core::auth::ChatAudience::Personal,
            fixture.human.auth().spaces().clone(),
        )
        .unwrap();
    let wide_get = local_provider
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(wide_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local_provider.resource.id.clone(),
                    model: local_provider.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([94; 16]),
            },
            "get_note",
            json!({"ref": wide_subtree_view}),
        )
        .await
        .unwrap();
    assert_eq!(
        wide_get.structured_content["views"][0]["status"], "ready",
        "Space-wide subtree view must render ready: {}",
        wide_get.structured_content
    );
    assert!(
        wide_get
            .egress
            .folder_scopes
            .contains(&notarium_core::ports::FolderEgressScope {
                space_id: space.scope().space_id.clone(),
                project: None,
            }),
        "Space-wide nota view over top-level project must record Space-wide folder_scopes: {:?}",
        wide_get.egress
    );

    // Lagged projection + empty moved folder across two top-level projects (`docs` -> `team`):
    // `ViewResult.source_project` preserves the cut project (`docs`), so live origin (`team`)
    // triggers `witness_folder_project_change` (`space_metadata` + `space_projects`).
    let docs_id = FolderId::from_bytes([95; 16]);
    let team_id = FolderId::from_bytes([96; 16]);
    let api_id = FolderId::from_bytes([97; 16]);
    for (fid, parent, slug, is_project, pslug) in [
        (docs_id.clone(), None, "docs", true, Some("docs")),
        (team_id.clone(), None, "team", true, Some("team")),
        (api_id.clone(), Some(docs_id.clone()), "api", false, None),
    ] {
        fixture
            .canonical
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: space.scope().clone(),
                active_epoch: fixture
                    .canonical
                    .read_space(&space.scope().space_id)
                    .await
                    .unwrap()
                    .active_epoch,
                folder_id: fid,
                parent,
                slug: slug.into(),
                display_name: slug.into(),
                is_project,
                project_slug: pslug.map(str::to_owned),
                actor: fixture.human.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let lagged_view_key = ViewKey::from_bytes([98; 16]);
    let lagged_view_note = NoteId::from_bytes([98; 16]);
    fixture
        .canonical
        .create_note(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([98; 16]),
                    hash: ContentDigest::from_bytes([98; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: lagged_view_note.clone(),
                    parent: Some(team_id.clone()),
                    slug: "lagged-empty-view".into(),
                    class: notarium_core::classes::DocClass::UserDoc,
                    folder_page: false,
                    carrier: format!(
                        "# Lagged Empty\n\n```nota\nid: {lagged_view_key}\ntype: table\nsource: {{scope: folder, folder: \"/docs/api\"}}\n```\n"
                    ),
                },
            },
        )
        .await
        .unwrap();
    wait_projected(&fixture, &space).await;

    let pause_proj = projector
        .engine()
        .pause_before_projection_for_test(space.scope(), 1)
        .unwrap();
    let api_snap = fixture
        .canonical
        .resolve_folder_path(space.clone(), Some(api_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    fixture
        .canonical
        .move_folder(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([99; 16]),
                    hash: ContentDigest::from_bytes([99; 32]),
                },
                preconditions: Preconditions {
                    revision: Some(api_snap.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::MoveFolder {
                    folder: api_id.clone(),
                    new_parent: Some(team_id.clone()),
                },
            },
        )
        .await
        .unwrap();
    let lagged_get = local_provider
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(wide_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local_provider.resource.id.clone(),
                    model: local_provider.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([99; 16]),
            },
            "get_note",
            json!({"ref": lagged_view_note}),
        )
        .await
        .unwrap();
    assert!(
        lagged_get
            .egress
            .folder_scopes
            .contains(&notarium_core::ports::FolderEgressScope {
                space_id: space.scope().space_id.clone(),
                project: None,
            }),
        "lagged-projection empty moved-folder view must record Space-wide folder_scopes: {:?}",
        lagged_get.egress
    );
    // Directly assert `ViewResult.{source_folder, source_project}` on the paused lagging cut.
    let direct_lagged_view = projector
        .engine()
        .query_view(
            space.clone(),
            notarium_core::query::ReadRequest::Open {
                query: notarium_core::ports::ViewQuery {
                    view: notarium_core::ports::ViewRef {
                        note: lagged_view_note.clone(),
                        key: lagged_view_key.clone(),
                    },
                    filter: notarium_core::query::FieldFilterAstV1 {
                        version: 1,
                        predicate: notarium_core::query::Predicate::All(Vec::new()),
                    },
                    sort: None,
                    group_by: None,
                    limit: notarium_core::ports::PageLimit::new(20).unwrap(),
                },
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(direct_lagged_view.source_folder.folder_id, api_id);
    assert_eq!(direct_lagged_view.source_project, Some(docs_id.clone()));
    drop(pause_proj);

    // Lagging-cut `project_root`-pinned `view_page` must not leak an enclosing parent
    // project's `FolderId` via `ViewResult.source_project` when the child folder was
    // marked as a project after `projected_seq`.
    let abilities_dir_id = FolderId::from_bytes([100; 16]);
    let child_proj_id = FolderId::from_bytes([103; 16]);
    let active_epoch = fixture
        .canonical
        .read_space(&space.scope().space_id)
        .await
        .unwrap()
        .active_epoch;
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: space.scope().clone(),
            active_epoch,
            folder_id: abilities_dir_id.clone(),
            parent: None,
            slug: ".abilities".into(),
            display_name: ".abilities".into(),
            is_project: false,
            project_slug: None,
            actor: fixture.human.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: space.scope().clone(),
            active_epoch,
            folder_id: child_proj_id.clone(),
            parent: Some(docs_id.clone()),
            slug: "lagged-child".into(),
            display_name: "lagged-child".into(),
            is_project: false,
            project_slug: None,
            actor: fixture.human.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let child_view_key = ViewKey::from_bytes([101; 16]);
    let child_view_note = NoteId::from_bytes([101; 16]);
    fixture
        .canonical
        .create_note(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([101; 16]),
                    hash: ContentDigest::from_bytes([101; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: child_view_note.clone(),
                    parent: Some(abilities_dir_id),
                    slug: "lagged-child-view".into(),
                    class: notarium_core::classes::DocClass::Skill,
                    folder_page: false,
                    carrier: format!(
                        "---\nkind: skill\nname: lagged-child-view\n---\n\n```nota\nid: {child_view_key}\ntype: table\nsource: {{scope: space}}\n```\n"
                    ),
                },
            },
        )
        .await
        .unwrap();
    wait_projected(&fixture, &space).await;
    let pause_child_proj = projector
        .engine()
        .pause_before_projection_for_test(space.scope(), 1)
        .unwrap();
    let child_snap = fixture
        .canonical
        .resolve_folder_path(space.clone(), Some(child_proj_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    fixture
        .canonical
        .mark_project(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([102; 16]),
                    hash: ContentDigest::from_bytes([102; 32]),
                },
                preconditions: Preconditions {
                    revision: Some(child_snap.revision),
                    ..Default::default()
                },
                input: notarium_core::ports::MarkProject {
                    folder: child_proj_id.clone(),
                    project_slug: "lagged-child".into(),
                    display_name: None,
                },
            },
        )
        .await
        .unwrap();
    let keeper_view_ref = notarium_core::model::NoteRef {
        space_id: space.scope().space_id.clone(),
        note_id: child_view_note.clone(),
    };
    let keeper_auth = fixture
        .human
        .auth()
        .for_keeper(
            notarium_core::ids::AgentRunId::from_bytes([104; 16]),
            space.scope().space_id.clone(),
            Some(child_proj_id.clone()),
            std::collections::BTreeSet::from([keeper_view_ref]),
        )
        .unwrap();
    let pinned_child_space =
        SpaceContext::new(keeper_auth, space.scope().clone(), budget()).unwrap();
    let view_query = || notarium_core::query::ReadRequest::Open {
        query: notarium_core::ports::ViewQuery {
            view: notarium_core::ports::ViewRef {
                note: child_view_note.clone(),
                key: child_view_key.clone(),
            },
            filter: notarium_core::query::FieldFilterAstV1 {
                version: 1,
                predicate: notarium_core::query::Predicate::All(Vec::new()),
            },
            sort: None,
            group_by: None,
            limit: notarium_core::ports::PageLimit::new(20).unwrap(),
        },
        causal: CausalBasis::Await(Default::default()),
    };
    let pinned_lag_err = projector
        .engine()
        .query_view(pinned_child_space.clone(), view_query())
        .await
        .expect_err("project_root-pinned lagging cut view_page must fail closed instead of leaking parent project_folder_id");
    assert_eq!(
        pinned_lag_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    drop(pause_child_proj);
    wait_projected(&fixture, &space).await;
    let caught_up_view = projector
        .engine()
        .query_view(pinned_child_space, view_query())
        .await
        .expect("once projection catches up, pinned Keeper must read its own view_page");
    assert_eq!(caught_up_view.source_folder.folder_id, child_proj_id);
    assert_eq!(caught_up_view.source_project, Some(child_proj_id));

    search.shutdown().await;
    projector.shutdown().await.unwrap();
    if let Some(pool) = pg_pool {
        for stmt in [
            "DROP SCHEMA IF EXISTS \"proj_inc_cover_g1\" CASCADE",
            "DROP SCHEMA IF EXISTS \"proj_inc_cover_ctrl\" CASCADE",
        ] {
            let _ = sqlx::query(stmt).execute(&pool).await;
        }
        pool.close().await;
    }
    fixture.close().await;
}
