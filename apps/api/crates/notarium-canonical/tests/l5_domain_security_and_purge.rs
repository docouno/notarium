#![forbid(unsafe_code)]

#[path = "l5_domain_security_and_purge/batch.rs"]
mod batch;
#[path = "l5_domain_security_and_purge/collab_schema.rs"]
mod collab_schema;
#[path = "l5_domain_security_and_purge/conflict_authority.rs"]
mod conflict_authority;
#[path = "l5_domain_security_and_purge/folder_authority.rs"]
mod folder_authority;
#[path = "l5_domain_security_and_purge/folder_depth.rs"]
mod folder_depth;
#[path = "l5_domain_security_and_purge/folder_pages.rs"]
mod folder_pages;
#[path = "l5_domain_security_and_purge/memory_writes.rs"]
mod memory_writes;
#[path = "l5_domain_security_and_purge/observations.rs"]
mod observations;
#[path = "l5_domain_security_and_purge/preconditions.rs"]
mod preconditions;
#[path = "l5_domain_security_and_purge/projects.rs"]
mod projects;
#[path = "l5_domain_security_and_purge/staging.rs"]
mod staging;
mod support;

use notarium_canonical::blobs::s3::{ReqwestS3Transport, S3RawRequest, S3RawResponse, S3Transport};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateFolderSpec, CreateSpaceSpec,
    S3BucketModePolicy, SpaceSchemaRevision, UpdateSpaceSchema, blobs::s3::admin_ensure_bucket,
};
use notarium_core::{
    DomainError,
    auth::{ChatAudience, EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
    classes::{AbilityKind, DocClass},
    error::{CommitEffect, PortError, ValidationReason},
    ids::{
        AgentRunId, CommandKey, ContentDigest, FolderId, GrantId, HistoryIncarnation, LeaseEpoch,
        NoteId, PrincipalId, ProjectionGeneration, RequestId, RevisionId, SpaceId, SpaceSeq,
    },
    model::{FolderRef, HistoryScope, NoteRef, SnapshotCut},
    ports::{
        AbilityIdentity, AbilityRef, AbilityScope, AcceptBatch, AppendMemory, BatchItem,
        CallBudget, Cancellation, ChangeRead, ChangeReadResult, Committed, ControlCatalogPort,
        CreateNote, CreateNoteAt, DeleteDisposition, DeleteNote, EditNote, ExternalObservation,
        ExternalObservationResult, GetNote, Link, LinkBatch, LinkTarget, MemoryTarget,
        MemoryWriteMode, MintAndPurge, MoveFolder, MoveNote, Mutation, NoteDestination,
        NoteRevision, NoteWritePort, ObservedContent, PageLimit, Preconditions,
        ProviderEgressCatalogPort, ProviderEgressRequest, RenameFolder, RenameNote, RenameProject,
        ResolvedMemoryTarget, SpaceContext,
    },
    query::{FieldObservation, FieldSchema, FieldType, FieldValue, ScalarType},
    receipt::{
        AwaitReason, CausalBasis, ChangeCursor, CommandIdentity, MutationEffect, ReceiptSet,
    },
    value::{ExactNumber, ScalarValue, YamlValue},
};
use notarium_syntax::{extract, frontmatter::FieldEdit};

use crate::support::{
    StorageTestFixtures, TempDataRoot, assert_validation_err, random_bytes_16, sample_folder_id,
    sample_incarnation, sample_installation_id, sample_note_id, sample_principal_id, sample_run_id,
    sample_space_id,
};

const AGE_ARMOR_FIXTURE: &str = "-----BEGIN AGE ENCRYPTED FILE-----\n\
YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBURWlGMHlwcXIrYnB2Y3FY\n\
TnlDVkpwTDdPdXdQZFZ3UEw3S1FFYkZET0NjCmhqYWJHWHdTTFE5YzNTNkx3Mmkr\n\
UzJUdTJmaXdRSEhzbGJCTjZCNDFGTEUKLS0tIFd5SnA5Ri85Rk9aaDdnSmRoZXEy\n\
V0lKY3dIZ1ljOE5JVmgzZGR3aHJjTmcK7s9ix86RtDMnTmjU8vkTTLdMW/73vqpS\n\
yPC8DpksHoMx+2Y=\n\
-----END AGE ENCRYPTED FILE-----\n";

fn make_budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes(random_bytes_16()),
        cancellation: Cancellation::default(),
        remaining: std::time::Duration::from_secs(30),
    }
}

fn make_human_ctx(
    scope: &HistoryScope,
    principal: PrincipalId,
    grant: SpaceGrant,
    ability_write: bool,
    human_management: bool,
) -> SpaceContext {
    let verified = VerifiedHuman::attest(
        principal,
        GrantId::from_bytes([7u8; 16]),
        BTreeMap::from([(scope.space_id.clone(), grant)]),
        ability_write,
    )
    .with_human_management(human_management);
    let auth = EngineAuthContext::for_human(verified);
    SpaceContext::new(auth, scope.clone(), make_budget()).expect("valid human SpaceContext")
}

fn owner_ctx(
    scope: &HistoryScope,
    principal: PrincipalId,
    ability_write: bool,
    human_management: bool,
) -> SpaceContext {
    make_human_ctx(
        scope,
        principal,
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
        ability_write,
        human_management,
    )
}

fn next_mutation<T>(scope: &HistoryScope, actor: &PrincipalId, input: T) -> Mutation<T> {
    Mutation {
        identity: CommandIdentity {
            scope: scope.clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes(random_bytes_16()),
            hash: ContentDigest::from_bytes(*blake3::hash(&random_bytes_16()).as_bytes()),
        },
        preconditions: Preconditions::default(),
        input,
    }
}

fn next_mutation_rev<T>(
    scope: &HistoryScope,
    actor: &PrincipalId,
    expected_rev: RevisionId,
    input: T,
) -> Mutation<T> {
    let mut m = next_mutation(scope, actor, input);
    m.preconditions.revision = Some(expected_rev);
    m
}

fn valid_encrypted_carrier(title: &str) -> String {
    format!(
        "---\nclass: encrypted-note\ntitle: {title}\n---\n# {title}\n\n```age\n{AGE_ARMOR_FIXTURE}```\n"
    )
}

async fn seed_default_space(
    store: &CanonicalStore,
    space_id: SpaceId,
    incarnation: HistoryIncarnation,
    owner: PrincipalId,
) -> (HistoryScope, FolderId) {
    let root_folder_id = sample_folder_id(1);
    let rec = store
        .create_space(CreateSpaceSpec {
            space_id,
            incarnation,
            root_folder_id: root_folder_id.clone(),
            slug: "main-space".to_owned(),
            kind: SpaceKind::Personal,
            owner,
            active_epoch: LeaseEpoch::new(1).expect("epoch 1"),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .expect("create_space");
    (rec.scope, root_folder_id)
}

async fn check_encrypted_field_budget(store: &CanonicalStore) {
    use notarium_core::{patch::CarrierEditOrigin, span::ByteSpan};
    use notarium_syntax::{carrier::Carrier, encrypted, patch};

    let owner = sample_principal_id(1);
    let (scope, _) = seed_default_space(
        store,
        sample_space_id(1),
        sample_incarnation(1),
        owner.clone(),
    )
    .await;
    let ctx = owner_ctx(&scope, owner.clone(), false, false);
    let note = sample_note_id(1);
    let create = |carrier| {
        next_mutation(
            &scope,
            &owner,
            CreateNote {
                note: note.clone(),
                parent: None,
                slug: "secret".to_owned(),
                class: DocClass::EncryptedNote,
                carrier,
                folder_page: false,
            },
        )
    };

    // The root, three keys, two scalar values and the list account for seven nodes.
    let exact = valid_encrypted_carrier("Vault Key").replacen(
        "title:",
        &format!("items: [{}]\ntitle:", "a,".repeat(8185)),
        1,
    );
    let at = exact.find(']').unwrap();
    let insert = ByteSpan::new(at, at).unwrap();
    let plan = patch::plan(
        &exact,
        Carrier::scan(&exact).unwrap().body,
        vec![(CarrierEditOrigin::Header, insert, "a,".to_owned())],
    )
    .unwrap();
    let over = patch::apply(&exact, &plan).unwrap();
    // Existing carriers must remain readable regardless of the write limit.
    encrypted::validate(&over).unwrap();

    let rejected = store.create_note(ctx.clone(), create(over)).await;
    assert_validation_err(&rejected, ValidationReason::BudgetExceeded);
    let created = store
        .create_note(ctx.clone(), create(exact.clone()))
        .await
        .unwrap();
    let edit = next_mutation_rev(
        &scope,
        &owner,
        created.value.revision.clone(),
        EditNote {
            note: note.clone(),
            plan,
        },
    );
    let rejected = store.edit_note(ctx.clone(), edit).await;
    assert_validation_err(&rejected, ValidationReason::BudgetExceeded);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        created.receipt.seq()
    );
    let saved = store
        .get_note(
            ctx.clone(),
            GetNote {
                note,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(saved.document.revision(), &created.value.revision);
    assert_eq!(saved.document.class(), DocClass::EncryptedNote);
    assert!(saved.document.explicit_read(ctx.auth()).unwrap() == exact);
    assert!(saved.fields.is_empty());
    assert_eq!(saved.provenance.unwrap().title, "secret");
}

#[tokio::test]
async fn sqlite_encrypted_field_budget() {
    let root = TempDataRoot::new("encrypted-field-budget");
    let cfg = CanonicalConfig::local_default(sample_installation_id(1), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    check_encrypted_field_budget(&store).await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_encrypted_field_budget() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(2), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    check_encrypted_field_budget(&store).await;
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

/// Stops one real object GET after receiving its bytes, before the reader can return them.
#[derive(Debug)]
struct PausedObjectRead {
    transport: ReqwestS3Transport,
    armed: AtomicBool,
    data_puts: AtomicUsize,
    fail_put: AtomicUsize,
    received: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    paused: tokio::sync::Semaphore,
}

impl PausedObjectRead {
    fn new(config: &notarium_canonical::S3Config) -> Self {
        Self {
            transport: ReqwestS3Transport::new(config).unwrap(),
            armed: AtomicBool::new(false),
            data_puts: AtomicUsize::new(0),
            fail_put: AtomicUsize::new(0),
            received: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
            paused: tokio::sync::Semaphore::new(1),
        }
    }
}

impl S3Transport for PausedObjectRead {
    fn send<'a>(
        &'a self,
        request: S3RawRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<S3RawResponse, PortError>> + Send + 'a>,
    > {
        Box::pin(async move {
            if request.method == http::Method::PUT
                && request
                    .key
                    .as_ref()
                    .is_some_and(|key| key.contains("/cas-v1/"))
                && !notarium_canonical::blobs::TerminalMarkerMeta::is_terminal_marker(&request.body)
            {
                let count = self.data_puts.fetch_add(1, Ordering::SeqCst) + 1;
                if self.fail_put.load(Ordering::SeqCst) == count {
                    return Ok(S3RawResponse {
                        status: 503,
                        headers: BTreeMap::new(),
                        body: bytes::Bytes::new(),
                    });
                }
            }
            let object_get = request.method == http::Method::GET && request.key.is_some();
            let response = self.transport.send(request).await?;
            if object_get && self.armed.swap(false, Ordering::SeqCst) {
                let _paused = self.paused.acquire().await.unwrap();
                self.received.notify_one();
                self.resume.notified().await;
            }
            Ok(response)
        })
    }
}

async fn check_folder_and_note_history(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    epoch: LeaseEpoch,
) -> (FolderId, FolderId, NoteId) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();

    // 1. Folder and project invariants: nesting, depth <= 256, cycles, and single-row moves.
    let proj_a = sample_folder_id(10);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: epoch,
            folder_id: proj_a.clone(),
            parent: None,
            slug: "alpha-proj".to_owned(),
            display_name: "Alpha Project".to_owned(),
            is_project: true,
            project_slug: Some("alpha".to_owned()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create root-child project");

    // Nested projects have their own logical address.
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: epoch,
            folder_id: sample_folder_id(11),
            parent: Some(proj_a.clone()),
            slug: "nested-proj".to_owned(),
            display_name: "Nested Project".to_owned(),
            is_project: true,
            project_slug: Some("nested".to_owned()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create nested project");

    let docs_folder = sample_folder_id(12);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: epoch,
            folder_id: docs_folder.clone(),
            parent: Some(proj_a.clone()),
            slug: "docs".to_owned(),
            display_name: "Docs".to_owned(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create docs child folder");

    let sub_folder = sample_folder_id(13);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: epoch,
            folder_id: sub_folder.clone(),
            parent: Some(docs_folder.clone()),
            slug: "specs".to_owned(),
            display_name: "Specs".to_owned(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create specs grandchild folder");

    // Cycle check: moving `docs_folder` under its own child `sub_folder` must fail.
    let cycle_res = store
        .move_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                MoveFolder {
                    folder: docs_folder.clone(),
                    new_parent: Some(sub_folder.clone()),
                },
            ),
        )
        .await;
    assert_validation_err(&cycle_res, ValidationReason::InvalidState);

    // Move the branch with its nested project into a project and back.
    let archive_root = sample_folder_id(14);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: epoch,
            folder_id: archive_root.clone(),
            parent: None,
            slug: "archive".to_owned(),
            display_name: "Archive".to_owned(),
            is_project: true,
            project_slug: Some("archive".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create archive root child");

    store
        .move_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                MoveFolder {
                    folder: proj_a.clone(),
                    new_parent: Some(archive_root.clone()),
                },
            ),
        )
        .await
        .expect("move project into another project");
    store
        .move_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                MoveFolder {
                    folder: proj_a.clone(),
                    new_parent: None,
                },
            ),
        )
        .await
        .expect("return project to Space root");

    // Depth <= 256 check on create_folder and subtree move_folder:
    // Build a 255-deep chain under `archive_root` (total depth 256 below root), verify 257th fails!
    let mut tip = archive_root.clone();
    for depth in 2..=256u16 {
        let mut raw = [0u8; 16];
        raw[0] = 0xAA;
        raw[1..3].copy_from_slice(&depth.to_be_bytes());
        let fid = FolderId::from_bytes(raw);
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: epoch,
                folder_id: fid.clone(),
                parent: Some(tip),
                slug: format!("d{depth}"),
                display_name: format!("D{depth}"),
                is_project: false,
                project_slug: None,
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .expect("create folder up to depth 256");
        tip = fid;
    }
    projects::mark_at_depth_limit(store, ctx, &tip).await;
    let over_depth_create = store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: epoch,
            folder_id: FolderId::from_bytes([0xAB; 16]),
            parent: Some(tip.clone()),
            slug: "d257".to_owned(),
            display_name: "D257".to_owned(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await;
    assert_validation_err(&over_depth_create, ValidationReason::InvalidState);

    // Moving `docs_folder` (which has child `sub_folder`, subtree rel_depth = 1) onto `tip` (depth 256)
    // would produce depth 258 > 256 -> rejected!
    let over_depth_move = store
        .move_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                MoveFolder {
                    folder: docs_folder.clone(),
                    new_parent: Some(tip),
                },
            ),
        )
        .await;
    assert_validation_err(&over_depth_move, ValidationReason::InvalidState);

    // Rename project succeeds on root-child project and fails on non-project folder.
    store
        .rename_project(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameProject {
                    folder: proj_a.clone(),
                    project_slug: Some("alpha-prime".to_owned()),
                    display_name: Some("Alpha Prime".to_owned()),
                },
            ),
        )
        .await
        .expect("rename_project on root-child project");

    let bad_rename_project = store
        .rename_project(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameProject {
                    folder: docs_folder.clone(),
                    project_slug: Some("not-a-proj".to_owned()),
                    display_name: Some("Not A Project".to_owned()),
                },
            ),
        )
        .await;
    assert_validation_err(&bad_rename_project, ValidationReason::InvalidState);

    // 2. Note CRUD, O(1) subtree move (0 descendant note rewrites), aliases, historical get_note, hydrate_cards.
    let note_1 = sample_note_id(20);
    let c1_carrier = "---\ntitle: Architecture Overview\nstatus: draft\n---\n# Architecture Overview\n\nInitial body.\n";
    let c1 = store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: note_1.clone(),
                    parent: Some(sub_folder.clone()),
                    slug: "arch-overview".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: c1_carrier.to_owned(),
                },
            ),
        )
        .await
        .expect("create_note note_1");
    let rev_1 = c1.value.revision.clone();

    let note_1_updated_seq_before_folder_move = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT updated_seq FROM note_heads WHERE space_id = '{}' AND note_id = '{}'",
                scope.space_id.as_str(),
                note_1.as_str()
            ),
        )
        .await
        .expect("read note_1 updated_seq");

    for (id, parent) in [(91, None), (92, Some(proj_a.clone()))] {
        let note = sample_note_id(id);
        store
            .create_note(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    CreateNote {
                        folder_page: false,
                        note: note.clone(),
                        parent: parent.clone(),
                        slug: format!("parent-{id}"),
                        class: DocClass::UserDoc,
                        carrier: format!("# Parent {id}\n"),
                    },
                ),
            )
            .await
            .unwrap();
        let snapshot = store
            .get_note(
                ctx.clone(),
                GetNote {
                    note: note.clone(),
                    revision: None,
                    causal: CausalBasis::Exact(ReceiptSet::default()),
                },
            )
            .await
            .unwrap();
        assert_eq!(snapshot.parent, parent);
        let ChangeReadResult::Seed(seed) = store
            .read_changes(
                ctx.clone(),
                ChangeRead::Seed {
                    scope: scope.clone(),
                    cutoff: None,
                    limit: PageLimit::new(20).unwrap(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected seed")
        };
        assert_eq!(
            seed.notes
                .iter()
                .find(|item| item.document.reference().note_id == note)
                .unwrap()
                .parent,
            parent
        );
        assert_eq!(
            seed.notes
                .iter()
                .find(|item| item.document.reference().note_id == note_1)
                .unwrap()
                .parent,
            Some(sub_folder.clone())
        );
    }

    // Move `docs_folder` under `archive_root`: O(1) folder head update, 0 descendant note_heads writes!
    store
        .move_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                MoveFolder {
                    folder: docs_folder.clone(),
                    new_parent: Some(archive_root.clone()),
                },
            ),
        )
        .await
        .expect("move docs_folder under archive_root");

    let note_1_updated_seq_after_folder_move = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT updated_seq FROM note_heads WHERE space_id = '{}' AND note_id = '{}'",
                scope.space_id.as_str(),
                note_1.as_str()
            ),
        )
        .await
        .expect("read note_1 updated_seq after folder move");
    assert_eq!(
        note_1_updated_seq_before_folder_move, note_1_updated_seq_after_folder_move,
        "moving ancestor folder must rewrite 0 descendant note_heads rows"
    );

    // The note has not changed. Its ancestors and path at the old cut still belong to alpha.
    let cut = SnapshotCut {
        scope: scope.clone(),
        generation: ProjectionGeneration::new(1).unwrap(),
        canonical_seq: c1.receipt.seq(),
        projected_seq: c1.receipt.seq(),
    };
    let historical = store
        .hydrate_cards(ctx.clone(), cut.clone(), vec![note_1.clone()])
        .await
        .unwrap();
    assert_eq!(
        historical[0].as_ref().unwrap().path,
        "alpha-proj/docs/specs/arch-overview.md"
    );
    let portable = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: note_1.clone(),
                revision: Some(rev_1.clone()),
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap()
        .document;
    let ChangeReadResult::Seed(seed) = store
        .read_changes(
            ctx.clone(),
            ChangeRead::Seed {
                scope: scope.clone(),
                cutoff: Some(cut.canonical_seq),
                limit: PageLimit::new(20).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected seed")
    };
    let seeded = seed
        .notes
        .into_iter()
        .find(|n| n.document.reference().note_id == note_1)
        .unwrap()
        .document;
    let current = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: note_1.clone(),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap()
        .document
        .metadata();
    use notarium_core::classes::{
        ClassEgressFence, ProviderAudience, ProviderCurrentContent, ProviderMessage, ProviderPolicy,
    };
    let policy = ProviderPolicy {
        provider: notarium_core::ids::ProviderResourceId::from_bytes([1; 16]),
        audience: ProviderAudience::Personal { consented: true },
        allowed_classes: DocClass::all(),
    };
    let live_origin = ProviderCurrentContent::Note(current);
    for root in [&proj_a, &archive_root] {
        let pinned = make_human_ctx(
            scope,
            owner.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: DocClass::all(),
                write_classes: BTreeSet::new(),
                project_root: Some(root.clone()),
            },
            false,
            false,
        );
        let portable_card = historical[0].as_ref().unwrap().document.provenance();
        assert!(portable_card.listing(ctx.auth()).is_ok());
        assert!(matches!(
            portable_card.listing(pinned.auth()),
            Err(DomainError::ResourceNotFound)
        ));
        assert!(matches!(
            ClassEgressFence::search_metadata(portable_card.clone(), pinned.auth()),
            Err(DomainError::ResourceNotFound)
        ));
        // A structural move changes the current head's project in place.
        // An event snapshot still requires both historical and live access.
        for (doc, current_head) in [(&portable, true), (&seeded, false)] {
            assert_eq!(doc.explicit_read(ctx.auth()).unwrap(), c1_carrier);
            let project = FolderRef {
                space_id: scope.space_id.clone(),
                folder_id: root.clone(),
            };
            assert_eq!(live_origin.in_project(&project), root == &archive_root);
            if current_head && root == &archive_root {
                assert_eq!(doc.explicit_read(pinned.auth()).unwrap(), c1_carrier);
                doc.listing(pinned.auth()).unwrap();
                ClassEgressFence::search_metadata(doc.metadata(), pinned.auth()).unwrap();
                ClassEgressFence::projection(doc.clone(), pinned.auth()).unwrap();
                ClassEgressFence::search(doc.clone(), pinned.auth()).unwrap();
                let message = ProviderMessage::Document(
                    ClassEgressFence::provider(doc.clone(), pinned.auth(), &policy).unwrap(),
                );
                assert!(message.in_project(&project));
                ClassEgressFence::revalidate(&message, pinned.auth(), &policy, &live_origin)
                    .unwrap();
                continue;
            }
            assert!(matches!(
                doc.explicit_read(pinned.auth()),
                Err(DomainError::ResourceNotFound)
            ));
            assert!(matches!(
                doc.listing(pinned.auth()),
                Err(DomainError::ResourceNotFound)
            ));
            assert!(matches!(
                ClassEgressFence::search_metadata(doc.metadata(), pinned.auth()),
                Err(DomainError::ResourceNotFound)
            ));
            assert!(matches!(
                ClassEgressFence::projection(doc.clone(), pinned.auth()),
                Err(DomainError::ResourceNotFound)
            ));
            assert!(matches!(
                ClassEgressFence::search(doc.clone(), pinned.auth()),
                Err(DomainError::ResourceNotFound)
            ));
            assert!(matches!(
                ClassEgressFence::provider(doc.clone(), pinned.auth(), &policy),
                Err(DomainError::ResourceNotFound)
            ));
            let message = ProviderMessage::Document(
                ClassEgressFence::provider(doc.clone(), ctx.auth(), &policy).unwrap(),
            );
            assert!(!message.in_project(&project));
            ClassEgressFence::revalidate(&message, ctx.auth(), &policy, &live_origin).unwrap();
            assert!(matches!(
                ClassEgressFence::revalidate(&message, pinned.auth(), &policy, &live_origin),
                Err(DomainError::ResourceNotFound)
            ));
        }
        let cards = store
            .hydrate_cards(pinned.clone(), cut.clone(), vec![note_1.clone()])
            .await
            .unwrap();
        assert!(cards[0].is_none());
        let ChangeReadResult::Seed(seed) = store
            .read_changes(
                pinned,
                ChangeRead::Seed {
                    scope: scope.clone(),
                    cutoff: Some(cut.canonical_seq),
                    limit: PageLimit::new(20).unwrap(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected seed")
        };
        assert!(
            seed.notes
                .iter()
                .all(|note| note.document.reference().note_id != note_1)
        );
    }

    // Folder alias under old parent `proj_a` resolves to `docs_folder`, and rename_folder records alias too.
    let resolved_moved_folder = store
        .resolve_folder_alias(ctx.clone(), Some(proj_a.clone()), "DOCS")
        .await
        .expect("resolve_folder_alias after move");
    assert_eq!(
        resolved_moved_folder,
        Some(FolderRef {
            space_id: scope.space_id.clone(),
            folder_id: docs_folder.clone(),
        })
    );

    store
        .rename_folder(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameFolder {
                    folder: docs_folder.clone(),
                    name: "handbook".to_owned(),
                },
            ),
        )
        .await
        .expect("rename_folder");

    let resolved_renamed_folder = store
        .resolve_folder_alias(ctx.clone(), Some(archive_root.clone()), "docs")
        .await
        .expect("resolve_folder_alias after rename");
    assert_eq!(
        resolved_renamed_folder.map(|f| f.folder_id),
        Some(docs_folder.clone())
    );

    // Edit note_1 via syntax finalized plan.
    let edit_plan = extract::finalize_document(
        c1_carrier,
        DocClass::UserDoc,
        &note_1,
        &[FieldEdit::Set {
            key: "status".to_owned(),
            value: YamlValue::String("published".to_owned()),
        }],
    )
    .expect("build edit plan");

    let edited = store
        .edit_note(
            ctx.clone(),
            next_mutation_rev(
                scope,
                owner,
                rev_1.clone(),
                EditNote {
                    note: note_1.clone(),
                    plan: edit_plan,
                },
            ),
        )
        .await
        .expect("edit_note note_1");
    let rev_2 = edited.value.revision.clone();
    assert_ne!(rev_1, rev_2);

    // Historical `get_note` at `rev_1` sees `status: draft`, while latest `get_note` sees `status: published`!
    let snap_v1 = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: note_1.clone(),
                revision: Some(rev_1.clone()),
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .expect("get_note historical rev_1");
    assert!(
        snap_v1
            .document
            .explicit_read(ctx.auth())
            .expect("explicit_read")
            .contains("status: draft")
    );

    let snap_latest = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: note_1.clone(),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .expect("get_note latest");
    assert!(
        snap_latest
            .document
            .explicit_read(ctx.auth())
            .expect("explicit_read")
            .contains("status: published")
    );

    // Move & rename note_1 -> alias lookup resolves old slug and title!
    store
        .move_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                MoveNote {
                    note: note_1.clone(),
                    parent: Some(proj_a.clone()),
                    slug: "arch-v2".to_owned(),
                },
            ),
        )
        .await
        .expect("move_note");

    store
        .rename_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                RenameNote {
                    note: note_1.clone(),
                    slug: "arch-final".to_owned(),
                    title: Some("Architecture Final".to_owned()),
                    plan: None,
                },
            ),
        )
        .await
        .expect("rename_note");

    let alias_from_sub = store
        .resolve_note_alias(ctx.clone(), Some(sub_folder.clone()), "arch-overview")
        .await
        .expect("resolve_note_alias from old folder");
    assert_eq!(alias_from_sub.map(|r| r.note_id), Some(note_1.clone()));

    let alias_from_proj = store
        .resolve_note_alias(ctx.clone(), Some(proj_a.clone()), "arch-v2")
        .await
        .expect("resolve_note_alias from old slug");
    assert_eq!(alias_from_proj.map(|r| r.note_id), Some(note_1.clone()));

    // Trash & Restore + `is_live_visible`.
    assert!(store.is_live_visible(ctx, &note_1).await.expect("live vis"));
    store
        .delete_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: note_1.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .expect("trash note_1");
    let active_revision = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: note_1.clone(),
                revision: Some(rev_1.clone()),
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap()
        .document;
    let ChangeReadResult::Seed(seed) = store
        .read_changes(
            ctx.clone(),
            ChangeRead::Seed {
                scope: scope.clone(),
                cutoff: Some(cut.canonical_seq),
                limit: PageLimit::new(20).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected seed")
    };
    let old_seed = seed
        .notes
        .into_iter()
        .find(|n| n.document.reference().note_id == note_1)
        .unwrap()
        .document;
    for historical in [active_revision, old_seed] {
        assert_eq!(historical.explicit_read(ctx.auth()).unwrap(), c1_carrier);
        assert!(matches!(
            ClassEgressFence::projection(historical.clone(), ctx.auth()),
            Err(DomainError::ResourceNotFound)
        ));
        assert!(matches!(
            ClassEgressFence::search(historical.clone(), ctx.auth()),
            Err(DomainError::ResourceNotFound)
        ));
        assert!(matches!(
            ClassEgressFence::search_metadata(historical.metadata(), ctx.auth()),
            Err(DomainError::ResourceNotFound)
        ));
        assert!(matches!(
            ClassEgressFence::provider(historical, ctx.auth(), &policy),
            Err(DomainError::ResourceNotFound)
        ));
    }

    assert!(
        !store
            .is_live_visible(ctx, &note_1)
            .await
            .expect("trashed vis")
    );

    store
        .delete_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                DeleteNote {
                    note: note_1.clone(),
                    disposition: DeleteDisposition::Restore,
                },
            ),
        )
        .await
        .expect("restore note_1");
    assert!(
        store
            .is_live_visible(ctx, &note_1)
            .await
            .expect("restored vis")
    );

    (proj_a, archive_root, note_1)
}

async fn check_batch_and_document_mutations(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    proj_a: &FolderId,
    note_1: &NoteId,
    postgres: bool,
) -> RevisionId {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();

    // 3. EncryptedNote validation & hydrate_cards non-leakage + order preservation.
    let enc_note = sample_note_id(21);
    let bad_enc = "---\nclass: encrypted-note\ntitle: Leak\n---\n# Leak\n\nPlaintext leak outside fence!\n\n```age\n"
        .to_owned()
        + AGE_ARMOR_FIXTURE
        + "```\n";
    let bad_enc_res = store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: enc_note.clone(),
                    parent: Some(proj_a.clone()),
                    slug: "secret-bad".to_owned(),
                    class: DocClass::EncryptedNote,
                    carrier: bad_enc,
                },
            ),
        )
        .await;
    assert!(matches!(
        bad_enc_res,
        Err(PortError::Domain(
            DomainError::UnsafePlaintextOutsideAgeFence
        ))
    ));

    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: enc_note.clone(),
                    parent: Some(proj_a.clone()),
                    slug: "secret-ok".to_owned(),
                    class: DocClass::EncryptedNote,
                    carrier: valid_encrypted_carrier("Vault Key"),
                },
            ),
        )
        .await
        .expect("create valid EncryptedNote");

    let cur_space = store.read_space(&scope.space_id).await.expect("read_space");
    let cut = SnapshotCut {
        scope: scope.clone(),
        generation: ProjectionGeneration::new(1).expect("gen 1"),
        canonical_seq: cur_space.last_seq,
        projected_seq: cur_space.last_seq,
    };
    let cards = store
        .hydrate_cards(
            ctx.clone(),
            cut,
            vec![
                sample_note_id(99), // absent
                enc_note.clone(),   // EncryptedNote -> never hydrated as SearchMetadata card!
                note_1.clone(),     // active UserDoc
            ],
        )
        .await
        .expect("hydrate_cards");
    assert_eq!(cards.len(), 3);
    assert!(cards[0].is_none(), "absent note must hydrate as None");
    assert!(
        cards[1].is_none(),
        "EncryptedNote must never leak into secondary SearchMetadata NoteCard"
    );
    let card_note_1 = cards[2].as_ref().expect("active UserDoc hydrated");
    assert_eq!(card_note_1.title, "Architecture Final");
    assert!(card_note_1.path.ends_with("arch-final.md"));

    // 4. Forged-hash idempotency collision -> DomainError::IdempotencyKeyReused.
    let reused_key = CommandKey::from_bytes([0x55; 16]);
    let forged_hash = ContentDigest::from_bytes([0x66; 32]);
    let idemp_note_a = sample_note_id(22);
    let idemp_note_b = sample_note_id(23);

    let mut m_first = next_mutation(
        scope,
        owner,
        CreateNote {
            folder_page: false,
            note: idemp_note_a.clone(),
            parent: Some(proj_a.clone()),
            slug: "idemp-a".to_owned(),
            class: DocClass::UserDoc,
            carrier: "# Idemp A\n".to_owned(),
        },
    );
    m_first.identity.key = reused_key.clone();
    m_first.identity.hash = forged_hash;

    let first_ok = store
        .create_note(ctx.clone(), m_first.clone())
        .await
        .expect("first create_note");
    let replay_ok = store
        .create_note(ctx.clone(), m_first)
        .await
        .expect("exact retry replay");
    assert_eq!(first_ok.value, replay_ok.value);
    assert!(!first_ok.replayed);
    assert!(replay_ok.replayed);
    assert_eq!(first_ok.receipt, replay_ok.receipt);

    let mut m_forged = next_mutation(
        scope,
        owner,
        CreateNote {
            folder_page: false,
            note: idemp_note_b,
            parent: Some(proj_a.clone()),
            slug: "idemp-b".to_owned(),
            class: DocClass::UserDoc,
            carrier: "# Idemp B\n".to_owned(),
        },
    );
    m_forged.identity.key = reused_key;
    m_forged.identity.hash = forged_hash; // Caller lies and supplies the exact same hash!
    let forged_res = store.create_note(ctx.clone(), m_forged).await;
    assert!(
        matches!(
            forged_res,
            Err(PortError::Domain(DomainError::IdempotencyKeyReused))
        ),
        "forged identical caller hash on distinct input must trigger IdempotencyKeyReused, got {forged_res:?}"
    );

    batch::check(store, ctx, scope, owner, postgres).await;

    // 5. `accept_batch`: intra-batch `Create(N) -> Edit(N)` + per-item savepoint isolation.
    let batch_note = sample_note_id(24);
    let batch_carrier = "---\ntitle: Batch Item\n---\n# Batch Item\n\nStep one.\n";
    let batch_plan = extract::finalize_document(
        batch_carrier,
        DocClass::UserDoc,
        &batch_note,
        &[FieldEdit::Set {
            key: "tag".to_owned(),
            value: YamlValue::String("batched".to_owned()),
        }],
    )
    .expect("batch edit plan");

    let batch_res = store
        .accept_batch(
            ctx.clone(),
            AcceptBatch {
                items: vec![
                    next_mutation(
                        scope,
                        owner,
                        BatchItem::Create(CreateNote {
                            folder_page: false,
                            note: batch_note.clone(),
                            parent: Some(proj_a.clone()),
                            slug: "batch-seq".to_owned(),
                            class: DocClass::UserDoc,
                            carrier: batch_carrier.to_owned(),
                        }),
                    ),
                    // Bad middle item: edits non-existent note -> rolls back ONLY its savepoint!
                    next_mutation(
                        scope,
                        owner,
                        BatchItem::Edit(EditNote {
                            note: sample_note_id(98),
                            plan: batch_plan.clone(),
                        }),
                    ),
                    // Subsequent item in SAME batch sees `batch_note` created by item 0!
                    next_mutation(
                        scope,
                        owner,
                        BatchItem::Edit(EditNote {
                            note: batch_note.clone(),
                            plan: batch_plan,
                        }),
                    ),
                ],
            },
        )
        .await
        .expect("accept_batch");
    assert_eq!(batch_res.items.len(), 3);
    assert!(batch_res.items[0].is_ok());
    assert!(matches!(
        batch_res.items[1],
        Err(DomainError::ResourceNotFound)
    ));
    assert!(batch_res.items[2].is_ok());
    let snap_batched = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: batch_note.clone(),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .expect("get_note batch_note");
    assert_eq!(
        snap_batched.fields.get("tag"),
        Some(&FieldObservation::Ok(FieldValue::Scalar(
            ScalarValue::String("batched".to_owned())
        )))
    );
    assert!(
        snap_batched
            .document
            .explicit_read(ctx.auth())
            .expect("explicit_read")
            .contains("batched")
    );

    // 6. `append_memory`, `link` & `link_many`, `accept_external_observation`, `update_space_schema`.
    let memory = notarium_core::ports::ControlCatalogPort::inspect_memory_target(
        store,
        notarium_core::ports::AccountContext::new(ctx.auth().clone(), ctx.budget.clone()),
        MemoryTarget::Project {
            folder: FolderRef {
                space_id: scope.space_id.clone(),
                folder_id: proj_a.clone(),
            },
        },
        "architecture".to_owned(),
    )
    .await
    .expect("inspect project memory")
    .resolved;
    store
        .append_memory(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                AppendMemory {
                    summary: None,
                    mode: MemoryWriteMode::CreateIfMissing,
                    target: memory,
                    text: "Canonical store owns CAS references.".to_owned(),
                },
            ),
        )
        .await
        .expect("append_memory");

    // `append_memory` against a non-AgentMemory note must fail.
    let bad_mem = store
        .append_memory(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                AppendMemory {
                    summary: None,
                    mode: MemoryWriteMode::RequireExisting,
                    target: ResolvedMemoryTarget {
                        target: MemoryTarget::Project {
                            folder: FolderRef {
                                space_id: scope.space_id.clone(),
                                folder_id: proj_a.clone(),
                            },
                        },
                        note: NoteRef {
                            space_id: scope.space_id.clone(),
                            note_id: note_1.clone(),
                        },
                        category: "Oops".to_owned(),
                    },
                    text: "Wrong class.".to_owned(),
                },
            ),
        )
        .await;
    assert!(bad_mem.is_err(), "append_memory on UserDoc must fail");

    // `link` & `link_many`.
    store
        .link(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                Link {
                    target_title: None,
                    source: note_1.clone(),
                    target: LinkTarget::Note(batch_note.clone()),
                    relation: "related".to_owned(),
                },
            ),
        )
        .await
        .expect("link note_1 -> batch_note");

    let lm = store
        .link_many(
            ctx.clone(),
            LinkBatch {
                items: vec![
                    next_mutation(
                        scope,
                        owner,
                        Link {
                            target_title: None,
                            source: note_1.clone(),
                            target: LinkTarget::Folder(proj_a.clone()),
                            relation: "belongs_to".to_owned(),
                        },
                    ),
                    next_mutation(
                        scope,
                        owner,
                        Link {
                            target_title: None,
                            source: note_1.clone(),
                            target: LinkTarget::Note(sample_note_id(97)), // missing target
                            relation: "broken".to_owned(),
                        },
                    ),
                ],
            },
        )
        .await
        .expect("link_many");
    assert!(lm.items[0].is_ok());
    assert!(matches!(lm.items[1], Err(DomainError::ResourceNotFound)));

    // `accept_external_observation`: Committed -> NoChange -> Conflict.
    let snap_for_obs = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: batch_note.clone(),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .expect("get_note before external observation");
    let base_rev_obs = snap_for_obs.document.metadata().revision().clone();
    let ext_carrier =
        "---\ntitle: Batch Item\ntag: synced\n---\n# Batch Item\n\nSynced from vault.\n";
    let ext_digest = notarium_syntax::content_digest(ext_carrier);
    let disk_id = ContentDigest::from_bytes([0x77; 32]);

    let obs_committed = store
        .accept_external_observation(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                ExternalObservation {
                    note: batch_note.clone(),
                    observed_digest: ext_digest,
                    base_revision: base_rev_obs.clone(),
                    disk_identity: disk_id,
                    content: ObservedContent::Carrier(ext_carrier.to_owned()),
                },
            ),
        )
        .await
        .expect("external observation commit");
    let committed_obs_rev = match obs_committed {
        ExternalObservationResult::Committed(c) => c.value.revision,
        other => panic!("expected Committed, got {other:?}"),
    };

    let obs_no_change = store
        .accept_external_observation(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                ExternalObservation {
                    note: batch_note.clone(),
                    observed_digest: ext_digest,
                    base_revision: committed_obs_rev.clone(),
                    disk_identity: disk_id,
                    content: ObservedContent::Carrier(ext_carrier.to_owned()),
                },
            ),
        )
        .await
        .expect("external observation no_change");
    assert!(matches!(
        obs_no_change,
        ExternalObservationResult::NoChange { revision } if revision == committed_obs_rev
    ));

    let diverged_carrier =
        "---\ntitle: Batch Item\ntag: diverged\n---\n# Batch Item\n\nDiverged.\n";
    let obs_conflict = store
        .accept_external_observation(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                ExternalObservation {
                    note: batch_note.clone(),
                    observed_digest: notarium_syntax::content_digest(diverged_carrier),
                    base_revision: base_rev_obs, // stale base revision!
                    disk_identity: disk_id,
                    content: ObservedContent::Carrier(diverged_carrier.to_owned()),
                },
            ),
        )
        .await
        .expect("external observation conflict");
    assert!(matches!(
        obs_conflict,
        ExternalObservationResult::Conflict { current } if current == committed_obs_rev
    ));

    // `update_space_schema` flips typed schema & emits `AwaitProjection { Structural }`.
    let schema_note_id = sample_note_id(26);
    let mut schema_map = BTreeMap::new();
    schema_map.insert(
        "priority".to_owned(),
        FieldSchema {
            kind: FieldType::Scalar(ScalarType::Number),
            nullable: true,
        },
    );
    let schema_input = UpdateSpaceSchema {
        schema_note: schema_note_id,
        parent: None,
        slug: "space-schema".to_owned(),
        carrier: "---\ntitle: Space Schema\n---\n# Space Schema\n".to_owned(),
        schema: schema_map,
        expected_schema_revision: None,
    };
    let schema_committed =
        collab_schema::write_and_reconcile_schema(store, ctx, scope, owner, schema_input).await;
    let resolved_eff = store
        .resolve_receipt_effects(
            scope,
            &ReceiptSet::new([schema_committed.receipt.clone()]).expect("receipt set"),
        )
        .await
        .expect("resolve_receipt_effects for schema change");
    assert_eq!(resolved_eff.len(), 1);
    assert!(matches!(
        resolved_eff[0].effect,
        MutationEffect::AwaitProjection {
            reason: AwaitReason::Structural
        }
    ));

    // Typed coercion check: creating a note with `priority: 42` observes `FieldObservation::Ok(FieldValue::Scalar(ScalarValue::Number(_)))`!
    let typed_note = sample_note_id(27);
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: typed_note.clone(),
                    parent: Some(proj_a.clone()),
                    slug: "typed-prio".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: "---\ntitle: Typed Note\npriority: 42\n---\n# Typed Note\n".to_owned(),
                },
            ),
        )
        .await
        .expect("create typed note");
    let typed_snap = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: typed_note,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .expect("get typed note");
    assert_eq!(
        typed_snap.fields.get("priority"),
        Some(&FieldObservation::Ok(FieldValue::Scalar(
            ScalarValue::Number(ExactNumber::from(42i64))
        )))
    );

    schema_committed.value.schema_revision
}

async fn check_ability_notes_and_instance_space(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    proj_a: &FolderId,
    viewer: &PrincipalId,
    gate: Option<&PausedObjectRead>,
    local: Option<&TempDataRoot>,
    epoch: LeaseEpoch,
) -> NoteId {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();

    // 7. Plain `.abilities/*.md` `DocClass::Skill` notes + Cap::AbilityWrite + ControlCatalogPort ability queries.
    let skill_entry_note = sample_note_id(28);
    let skill_md_v1 = "---\nclass: skill\nkind: skill\nname: audit-skill\ndescription: Audit helper\n---\n# Audit Skill\n\nVersion 1.\n";

    // Both independent attestations are required to create a DocClass::Skill note.
    for (ability_write, human_management) in [(false, true), (true, false)] {
        let denied = store
            .create_note_at(
                owner_ctx(scope, owner.clone(), ability_write, human_management),
                next_mutation(
                    scope,
                    owner,
                    CreateNoteAt {
                        folder_page: false,
                        note: skill_entry_note.clone(),
                        destination: NoteDestination::EnsureSuffix {
                            base: Some(proj_a.clone()),
                            suffix: ".abilities".to_owned(),
                        },
                        slug: "audit-skill".to_owned(),
                        class: DocClass::Skill,
                        carrier: skill_md_v1.to_owned(),
                    },
                ),
            )
            .await;
        assert!(matches!(
            denied,
            Err(PortError::Domain(DomainError::AbilityWriteForbidden))
        ));
    }

    let created = store
        .create_note_at(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNoteAt {
                    folder_page: false,
                    note: skill_entry_note.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: Some(proj_a.clone()),
                        suffix: ".abilities".to_owned(),
                    },
                    slug: "audit-skill".to_owned(),
                    class: DocClass::Skill,
                    carrier: skill_md_v1.to_owned(),
                },
            ),
        )
        .await
        .expect("create DocClass::Skill note in .abilities/");

    staging::verify_write_admission(store, scope, owner, gate, local).await;

    let account = |reader: &SpaceContext| {
        notarium_core::ports::AccountContext::new(reader.auth().clone(), make_budget())
    };
    let listed = store
        .list_space_abilities(ctx.clone(), Some(proj_a.clone()))
        .await
        .expect("list_space_abilities");
    let expected_identity = AbilityIdentity::Note {
        note: NoteRef {
            space_id: scope.space_id.clone(),
            note_id: skill_entry_note.clone(),
        },
    };
    let expected_ref = AbilityRef {
        identity: expected_identity.clone(),
        scope: AbilityScope::Project(FolderRef {
            space_id: scope.space_id.clone(),
            folder_id: proj_a.clone(),
        }),
        revision: created.value.revision.clone(),
    };
    assert!(listed.iter().any(|item| {
        item.reference == expected_ref
            && item.kind == AbilityKind::Skill
            && item.name == "audit-skill"
            && item.healthy
    }));

    let summary = store
        .ability_summary(account(ctx), expected_identity.clone())
        .await
        .expect("ability_summary");
    assert_eq!(summary.name, "audit-skill");
    assert!(summary.healthy);

    let project_b = sample_folder_id(95);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: epoch,
            folder_id: project_b.clone(),
            parent: None,
            slug: "ability-project-b".into(),
            display_name: "Ability Project B".into(),
            is_project: true,
            project_slug: Some("ability-project-b".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();

    let project_reader = |project: &FolderId| {
        make_human_ctx(
            scope,
            viewer.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: BTreeSet::from([DocClass::Skill]),
                write_classes: BTreeSet::new(),
                project_root: Some(project.clone()),
            },
            false,
            false,
        )
    };
    let b_reader = project_reader(&project_b);
    assert!(matches!(
        store
            .ability_summary(account(&b_reader), expected_identity.clone())
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let a_reader = project_reader(proj_a);
    assert_eq!(
        store
            .ability_summary(account(&a_reader), expected_identity.clone())
            .await
            .expect("project A reader sees project A ability")
            .reference,
        expected_ref
    );

    let keeper_auth = ctx
        .auth()
        .for_keeper(
            AgentRunId::from_bytes([0x41; 16]),
            scope.space_id.clone(),
            Some(proj_a.clone()),
            BTreeSet::from([NoteRef {
                space_id: scope.space_id.clone(),
                note_id: skill_entry_note.clone(),
            }]),
        )
        .expect("keeper auth");
    let lease = store
        .pin_schedule_abilities(
            notarium_core::ports::AccountContext::new(keeper_auth, make_budget()),
            vec![expected_ref.clone()],
            BTreeSet::new(),
        )
        .await
        .expect("pin_schedule_abilities");
    assert_eq!(lease.abilities().len(), 1);
    assert_eq!(lease.abilities()[0].reference, expected_ref);
    drop(lease);

    // Space-root approved ability pinned for a project-scoped Keeper:
    // - When Space-wide approved pins are permitted (`!readonly_abilities_in_project_only()`),
    //   `list_space_abilities` surfaces the pinned Space-root ability alongside project abilities
    //   and `pin_schedule_abilities` checks `<root>/.abilities/` for shadowing.
    // - When narrowed to project-only (`restrict_to_project`), `<root>/.abilities/` is neither
    //   listed nor scanned for shadowing.
    let space_root_skill = sample_note_id(0xD6);
    let space_root_skill_created = store
        .create_note_at(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNoteAt {
                    folder_page: false,
                    note: space_root_skill.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".to_owned(),
                    },
                    slug: "space-wide-skill".to_owned(),
                    class: DocClass::Skill,
                    carrier: "---\nclass: skill\nkind: skill\nname: space-wide-skill\ndescription: Space wide approved skill\n---\n# Space Wide Skill\n".to_owned(),
                },
            ),
        )
        .await
        .expect("create Space-root DocClass::Skill note in .abilities/");
    let space_root_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: scope.space_id.clone(),
                note_id: space_root_skill.clone(),
            },
        },
        scope: AbilityScope::Space(scope.space_id.clone()),
        revision: space_root_skill_created.value.revision.clone(),
    };
    let proj_role_note = sample_note_id(0xD7);
    let proj_role_created = store
        .create_note_at(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNoteAt {
                    folder_page: false,
                    note: proj_role_note.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: Some(proj_a.clone()),
                        suffix: ".abilities".to_owned(),
                    },
                    slug: "proj-shadow-role".to_owned(),
                    class: DocClass::Skill,
                    carrier: "---\nclass: skill\nkind: role\nname: proj-shadow-role\ndescription: Role with slug link\nskills:\n  - space-wide-skill\n---\n# Role\n".to_owned(),
                },
            ),
        )
        .await
        .expect("create project-scoped Role note in .abilities/");
    let proj_role_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: scope.space_id.clone(),
                note_id: proj_role_note.clone(),
            },
        },
        scope: AbilityScope::Project(FolderRef {
            space_id: scope.space_id.clone(),
            folder_id: proj_a.clone(),
        }),
        revision: proj_role_created.value.revision.clone(),
    };
    let space_pin_keeper_auth = ctx
        .auth()
        .for_keeper(
            AgentRunId::from_bytes([0x42; 16]),
            scope.space_id.clone(),
            Some(proj_a.clone()),
            BTreeSet::from([
                NoteRef {
                    space_id: scope.space_id.clone(),
                    note_id: skill_entry_note.clone(),
                },
                NoteRef {
                    space_id: scope.space_id.clone(),
                    note_id: space_root_skill.clone(),
                },
                NoteRef {
                    space_id: scope.space_id.clone(),
                    note_id: proj_role_note.clone(),
                },
            ]),
        )
        .expect("space-pin keeper auth");
    let space_pin_keeper_ctx =
        SpaceContext::new(space_pin_keeper_auth.clone(), scope.clone(), make_budget())
            .expect("space-pin keeper space ctx");
    let keeper_listed = store
        .list_space_abilities(space_pin_keeper_ctx, Some(proj_a.clone()))
        .await
        .expect("project-scoped keeper with space-wide pin must list approved space-root skill");
    assert!(
        keeper_listed
            .iter()
            .any(|item| item.reference == expected_ref)
            && keeper_listed
                .iter()
                .any(|item| item.reference == space_root_ref),
        "project-scoped keeper with space-wide pins must see both project and approved space-root abilities, got: {keeper_listed:?}"
    );
    match store
        .pin_schedule_abilities_checked(
            notarium_core::ports::AccountContext::new(space_pin_keeper_auth.clone(), make_budget()),
            vec![proj_role_ref.clone()],
            BTreeSet::new(),
        )
        .await
        .expect("space-pin keeper pin_schedule_abilities_checked")
    {
        notarium_core::ports::ScheduleAbilityPin::Mismatched(mut lease) => {
            lease.close().await.unwrap();
        }
        notarium_core::ports::ScheduleAbilityPin::Ready(mut lease) => {
            lease.close().await.unwrap();
            panic!(
                "visible Space-root ability must shadow matching slug during pin_schedule_abilities_checked"
            );
        }
        notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(mut lease) => {
            lease.close().await.unwrap();
            panic!("unexpected ProjectUnavailable");
        }
    }
    let project_only_keeper_auth = space_pin_keeper_auth
        .restrict_to_project(&FolderRef {
            space_id: scope.space_id.clone(),
            folder_id: proj_a.clone(),
        })
        .expect("restrict keeper to project");
    let project_only_keeper_ctx = SpaceContext::new(
        project_only_keeper_auth.clone(),
        scope.clone(),
        make_budget(),
    )
    .expect("project-only keeper space ctx");
    let restricted_listed = store
        .list_space_abilities(project_only_keeper_ctx, Some(proj_a.clone()))
        .await
        .expect("project-only keeper list_space_abilities");
    assert!(
        restricted_listed
            .iter()
            .any(|item| item.reference == expected_ref)
            && restricted_listed
                .iter()
                .all(|item| item.reference != space_root_ref),
        "project-only keeper must exclude Space-root abilities, got: {restricted_listed:?}"
    );
    match store
        .pin_schedule_abilities_checked(
            notarium_core::ports::AccountContext::new(project_only_keeper_auth, make_budget()),
            vec![proj_role_ref],
            BTreeSet::new(),
        )
        .await
        .expect("project-only keeper pin_schedule_abilities_checked")
    {
        notarium_core::ports::ScheduleAbilityPin::Ready(mut lease) => {
            lease.close().await.unwrap();
        }
        notarium_core::ports::ScheduleAbilityPin::Mismatched(mut lease) => {
            lease.close().await.unwrap();
            panic!("project-only keeper shadowing check must skip hidden Space-root .abilities");
        }
        notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(mut lease) => {
            lease.close().await.unwrap();
            panic!("unexpected ProjectUnavailable");
        }
    }

    // Instance Space enforces DocClass::Skill-only writes and exposes Instance-scoped abilities.
    let instance_space_id = sample_space_id(99);
    let instance_scope = HistoryScope {
        space_id: instance_space_id.clone(),
        incarnation: sample_incarnation(99),
    };
    let instance_root = sample_folder_id(99);
    store
        .create_space(CreateSpaceSpec {
            space_id: instance_space_id.clone(),
            incarnation: instance_scope.incarnation,
            root_folder_id: instance_root.clone(),
            slug: "instance".into(),
            kind: SpaceKind::Instance,
            owner: owner.clone(),
            active_epoch: epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .expect("create singleton Instance Space");
    let inst_admin = SpaceContext::new(
        EngineAuthContext::for_human(
            VerifiedHuman::attest(
                owner.clone(),
                GrantId::from_bytes([99; 16]),
                BTreeMap::from([(
                    instance_space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Editor,
                        read_classes: BTreeSet::from([DocClass::Skill]),
                        write_classes: BTreeSet::from([DocClass::Skill]),
                        project_root: None,
                    },
                )]),
                true,
            )
            .with_human_management(true)
            .with_instance_space(Some(instance_space_id.clone())),
        ),
        instance_scope.clone(),
        make_budget(),
    )
    .expect("instance admin ctx");
    projects::reject_instance(store, &inst_admin, &instance_root).await;
    let bad_user_doc = store
        .create_note(
            inst_admin.clone(),
            next_mutation(
                &instance_scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(98),
                    parent: None,
                    slug: "not-allowed".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Not Allowed\n".into(),
                },
            ),
        )
        .await;
    assert!(matches!(
        bad_user_doc,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let inst_skill = sample_note_id(97);
    let inst_created = store
        .create_note_at(
            inst_admin.clone(),
            next_mutation(
                &instance_scope,
                owner,
                CreateNoteAt {
                    folder_page: false,
                    note: inst_skill.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".to_owned(),
                    },
                    slug: "shared-rule".into(),
                    class: DocClass::Skill,
                    carrier: "---\nclass: skill\nkind: skill\nname: shared-rule\ndescription: Global rule\n---\n# Global Rule\n".into(),
                },
            ),
        )
        .await
        .expect("create skill in Instance Space");
    let inst_listed = store
        .list_space_abilities(inst_admin.clone(), None)
        .await
        .expect("list Instance Space abilities");
    assert!(inst_listed.iter().any(|item| {
        item.reference.scope == AbilityScope::Instance
            && item.reference.revision == inst_created.value.revision
            && item.name == "shared-rule"
            && item.healthy
    }));

    // Verify ProviderEgressCatalogPort accepts a DocClass::Skill note from Instance Space under project scope.
    let doc = store
        .get_note(
            inst_admin.clone(),
            GetNote {
                note: inst_skill,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .expect("read Instance skill note")
        .document;
    let combined_auth = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([98; 16]),
            BTreeMap::from([
                (
                    scope.space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                ),
                (
                    instance_space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Viewer,
                        read_classes: BTreeSet::from([DocClass::Skill]),
                        write_classes: BTreeSet::new(),
                        project_root: None,
                    },
                ),
            ]),
            false,
        )
        .with_instance_space(Some(instance_space_id)),
    );
    let current_project = FolderRef {
        space_id: scope.space_id.clone(),
        folder_id: project_b,
    };
    assert!(doc.in_project(&current_project));
    let egress = store
        .acquire_egress(
            notarium_core::ports::AccountContext::new(combined_auth, make_budget()),
            ProviderEgressRequest {
                origins: vec![doc.origin()],
                primary: scope.clone(),
                project: Some(current_project.clone()),
                project_folders: BTreeSet::new(),
                extra_spaces: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("acquire egress for Instance skill note");
    assert!(egress.current()[0].in_project(&current_project));
    drop(egress);

    skill_entry_note
}

async fn check_mutation_authority(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    viewer: &PrincipalId,
    proj_a: &FolderId,
    archive_root: &FolderId,
    schema_revision: &RevisionId,
) -> SpaceContext {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();

    // 8. Authorization fences: Viewer role, folder_write_lock, project_root scope, CrossSpaceTainted.
    let viewer_ctx = make_human_ctx(
        scope,
        viewer.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: BTreeSet::from([DocClass::UserDoc]),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
        false,
        false,
    );
    let viewer_write = store
        .create_note(
            viewer_ctx.clone(),
            next_mutation(
                scope,
                viewer,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(40),
                    parent: Some(proj_a.clone()),
                    slug: "viewer-denied".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: "# Denied\n".to_owned(),
                },
            ),
        )
        .await;
    assert!(viewer_write.is_err(), "Viewer must not create notes");

    let replay_note = NoteId::from_bytes(*b"receipt-authz-v1");
    let create_again = next_mutation(
        scope,
        owner,
        CreateNote {
            folder_page: false,
            note: replay_note.clone(),
            parent: Some(proj_a.clone()),
            slug: "receipt-authority".into(),
            class: DocClass::UserDoc,
            carrier: "# Receipt authority\n".into(),
        },
    );
    let original = store
        .create_note(ctx.clone(), create_again.clone())
        .await
        .unwrap();
    let rename_again = next_mutation(
        scope,
        owner,
        RenameNote {
            note: replay_note.clone(),
            slug: "receipt-authority-updated".into(),
            title: Some("Updated".into()),
            plan: None,
        },
    );
    let renamed = store
        .rename_note(ctx.clone(), rename_again.clone())
        .await
        .unwrap();
    assert_eq!(
        store
            .create_note(ctx.clone(), create_again.clone())
            .await
            .unwrap()
            .receipt,
        original.receipt
    );
    assert_eq!(
        store
            .rename_note(ctx.clone(), rename_again.clone())
            .await
            .unwrap()
            .receipt,
        renamed.receipt
    );
    let reduced = make_human_ctx(
        scope,
        owner.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: DocClass::all(),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
        false,
        false,
    );
    assert!(matches!(
        store
            .create_note(reduced.clone(), create_again.clone())
            .await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    assert!(matches!(
        store.rename_note(reduced, rename_again).await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));

    let stale_edit = next_mutation_rev(
        scope,
        owner,
        original.value.revision.clone(),
        EditNote {
            note: replay_note.clone(),
            plan: extract::finalize_document(
                &create_again.input.carrier,
                DocClass::UserDoc,
                &replay_note,
                &[],
            )
            .unwrap(),
        },
    );
    assert!(matches!(
        store.edit_note(ctx.clone(), stale_edit.clone()).await,
        Err(PortError::Domain(DomainError::RevisionConflict { current, .. }))
            if current == renamed.value.revision
    ));

    conflict_authority::check(
        store,
        ctx,
        &replay_note,
        &original.value.revision,
        &renamed.value.revision,
        proj_a,
        false,
    )
    .await;
    // Folder write lock blocks descendant writes until unlocked!
    store
        .set_folder_write_lock(ctx.clone(), proj_a.clone(), true)
        .await
        .expect("lock proj_a");
    conflict_authority::check(
        store,
        ctx,
        &replay_note,
        &original.value.revision,
        &renamed.value.revision,
        proj_a,
        true,
    )
    .await;
    let locked_cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert!(matches!(
        store.edit_note(ctx.clone(), stale_edit.clone()).await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let batch = store
        .accept_batch(
            ctx.clone(),
            AcceptBatch {
                items: vec![next_mutation_rev(
                    scope,
                    owner,
                    original.value.revision.clone(),
                    BatchItem::Edit(stale_edit.input),
                )],
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        batch.items.as_slice(),
        [Err(DomainError::SpaceReadOnly)]
    ));
    assert_eq!(batch.committed_high_watermark, locked_cut);
    assert!(matches!(
        store.create_note(ctx.clone(), create_again).await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let schema_relocation = next_mutation(
        scope,
        owner,
        UpdateSpaceSchema {
            schema_note: replay_note.clone(),
            parent: None,
            slug: "schema-relocation".into(),
            carrier: "# Schema relocation\n".into(),
            schema: BTreeMap::new(),
            expected_schema_revision: Some(schema_revision.clone()),
        },
    );
    assert!(matches!(
        store
            .update_space_schema(ctx.clone(), schema_relocation.clone())
            .await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let locked_write = store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(41),
                    parent: Some(proj_a.clone()),
                    slug: "locked-denied".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: "# Locked\n".to_owned(),
                },
            ),
        )
        .await;
    assert!(
        matches!(
            locked_write,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "expected SpaceReadOnly on locked folder, got {locked_write:?}"
    );
    store
        .set_folder_write_lock(ctx.clone(), proj_a.clone(), false)
        .await
        .expect("unlock proj_a");

    // Project-pinned context cannot read or write outside `proj_a` (`archive_root`).
    let pinned_ctx = make_human_ctx(
        scope,
        owner.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: Some(proj_a.clone()),
        },
        false,
        false,
    );
    let mut pinned_schema = schema_relocation;
    pinned_schema.input.parent = Some(proj_a.clone());
    assert!(matches!(
        store
            .update_space_schema(pinned_ctx.clone(), pinned_schema)
            .await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let outside_proj_write = store
        .create_note(
            pinned_ctx,
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(42),
                    parent: Some(archive_root.clone()),
                    slug: "outside-proj".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: "# Outside\n".to_owned(),
                },
            ),
        )
        .await;
    assert!(
        outside_proj_write.is_err(),
        "project_root pin must block outside writes"
    );

    let mover = sample_run_id(208);
    let move_auth = ctx
        .auth()
        .for_agent_run(
            mover.clone(),
            scope.space_id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    let _moved = store
        .move_note(
            SpaceContext::new(move_auth, scope.clone(), make_budget()).unwrap(),
            next_mutation(
                scope,
                owner,
                MoveNote {
                    note: replay_note,
                    parent: Some(archive_root.clone()),
                    slug: "current-rollback-authority".into(),
                },
            ),
        )
        .await
        .unwrap();
    let rollback = next_mutation(scope, owner, mover);
    store
        .set_folder_write_lock(ctx.clone(), archive_root.clone(), true)
        .await
        .unwrap();
    let before = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert!(matches!(
        store
            .rollback_agent_run_by_id(ctx.clone(), rollback.clone())
            .await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        before
    );
    store
        .set_folder_write_lock(ctx.clone(), archive_root.clone(), false)
        .await
        .unwrap();
    assert_eq!(
        store
            .rollback_agent_run_by_id(ctx.clone(), rollback)
            .await
            .unwrap()
            .value
            .restored
            .len(),
        1
    );

    // Tainted agent run (`CrossSpaceTainted`) cannot write!
    let run_id: AgentRunId = sample_run_id(50);
    let run_auth = ctx
        .auth()
        .for_agent_run(
            run_id,
            scope.space_id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .expect("derive agent run auth");
    run_auth.taint().mark_external_read();
    let tainted_ctx =
        SpaceContext::new(run_auth, scope.clone(), make_budget()).expect("tainted ctx");
    let tainted_write = store
        .create_note(
            tainted_ctx,
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(43),
                    parent: Some(proj_a.clone()),
                    slug: "tainted-write".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: "# Tainted\n".to_owned(),
                },
            ),
        )
        .await;
    assert!(matches!(
        tainted_write,
        Err(PortError::Domain(DomainError::CrossSpaceTainted))
    ));

    viewer_ctx
}

async fn run_domain_and_security_suite(
    store: &CanonicalStore,
    gate: Option<&PausedObjectRead>,
    local: Option<&TempDataRoot>,
) {
    let owner = sample_principal_id(10);
    let viewer = sample_principal_id(11);
    let (scope, _root_folder) = seed_default_space(
        store,
        sample_space_id(1),
        sample_incarnation(1),
        owner.clone(),
    )
    .await;
    let epoch = LeaseEpoch::new(1).expect("epoch 1");
    let ctx = owner_ctx(&scope, owner.clone(), true, true);

    let (proj_a, archive_root, note_1) = check_folder_and_note_history(store, &ctx, epoch).await;
    let schema_revision =
        check_batch_and_document_mutations(store, &ctx, &proj_a, &note_1, gate.is_some()).await;

    let skill_entry_note =
        check_ability_notes_and_instance_space(store, &ctx, &proj_a, &viewer, gate, local, epoch)
            .await;
    let viewer_ctx = check_mutation_authority(
        store,
        &ctx,
        &viewer,
        &proj_a,
        &archive_root,
        &schema_revision,
    )
    .await;

    // `recent_activity` / `read_changes` filters unauthorized classes for `viewer_ctx` (only `UserDoc` granted).
    let latest_space = store.read_space(&scope.space_id).await.expect("read_space");
    let ChangeReadResult::Log(viewer_log) = store
        .recent_activity(
            viewer_ctx,
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: scope.clone(),
                    after: SpaceSeq::ZERO,
                },
                through: latest_space.last_seq,
                limit: PageLimit::new(200).expect("limit"),
            },
        )
        .await
        .expect("recent_activity for viewer")
    else {
        panic!("expected ChangeReadResult::Log");
    };
    assert!(
        viewer_log.changes.iter().all(
            |ch| ch.class != Some(DocClass::EncryptedNote) && ch.class != Some(DocClass::Skill)
        ),
        "viewer without EncryptedNote/Skill read grant must not see protected classes in recent_activity"
    );

    if let Some(gate) = gate {
        let container = sample_folder_id(93);
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: epoch,
                folder_id: container.clone(),
                parent: Some(proj_a.clone()),
                slug: "read-race".into(),
                display_name: "Read race".into(),
                is_project: false,
                project_slug: None,
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        store
            .move_note(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    MoveNote {
                        note: skill_entry_note.clone(),
                        parent: Some(container.clone()),
                        slug: "audit-skill".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let restricted = make_human_ctx(
            &scope,
            owner.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: DocClass::all(),
                write_classes: BTreeSet::new(),
                project_root: Some(proj_a.clone()),
            },
            false,
            false,
        );
        #[derive(Clone, Copy, Debug)]
        enum Reader {
            Note,
            Seed,
        }
        for operation in [Reader::Note, Reader::Seed] {
            gate.armed.store(true, Ordering::SeqCst);
            let read = async {
                match operation {
                    Reader::Note => store
                        .get_note(
                            restricted.clone(),
                            GetNote {
                                note: skill_entry_note.clone(),
                                revision: None,
                                causal: CausalBasis::Exact(ReceiptSet::default()),
                            },
                        )
                        .await
                        .map(|_| ()),
                    Reader::Seed => store
                        .read_changes(
                            restricted.clone(),
                            ChangeRead::Seed {
                                scope: scope.clone(),
                                cutoff: None,
                                limit: PageLimit::new(200).unwrap(),
                            },
                        )
                        .await
                        .map(|_| ()),
                }
            };
            let move_while_reading = async {
                tokio::time::timeout(std::time::Duration::from_secs(10), gate.received.notified())
                    .await
                    .expect("CAS read must reach the barrier");
                store
                    .move_folder(
                        ctx.clone(),
                        next_mutation(
                            &scope,
                            &owner,
                            MoveFolder {
                                folder: container.clone(),
                                new_parent: Some(archive_root.clone()),
                            },
                        ),
                    )
                    .await
                    .unwrap();
                gate.resume.notify_one();
            };
            let (result, ()) = tokio::join!(read, move_while_reading);
            assert!(
                matches!(
                    result,
                    Err(PortError::Domain(DomainError::ResourceNotFound))
                ),
                "{operation:?}: {result:?}"
            );
            store
                .move_folder(
                    ctx.clone(),
                    next_mutation(
                        &scope,
                        &owner,
                        MoveFolder {
                            folder: container.clone(),
                            new_parent: Some(proj_a.clone()),
                        },
                    ),
                )
                .await
                .unwrap();
        }
        // Record an ordinary note, then grant this project reader access to
        // its current head by marking the containing folder.
        enum RenameReader {
            Seed,
            Note,
            Index,
            Search,
            Cards,
            ExplicitMove,
            ExplicitMark,
        }
        for (index, operation) in [
            (94, RenameReader::Seed),
            (96, RenameReader::Note),
            (117, RenameReader::Index),
            (118, RenameReader::Search),
            (119, RenameReader::Cards),
            (120, RenameReader::ExplicitMove),
            (121, RenameReader::ExplicitMark),
        ] {
            let isolated = sample_folder_id(index);
            let (_, revision, _) = store
                .create_folder(CreateFolderSpec {
                    scope: scope.clone(),
                    active_epoch: epoch,
                    folder_id: isolated.clone(),
                    parent: None,
                    slug: format!("purge-read-race-{index}"),
                    display_name: "Purge read race".into(),
                    is_project: false,
                    project_slug: None,
                    actor: owner.clone(),
                    timestamp: None,
                })
                .await
                .unwrap();
            let doomed = sample_note_id(index);
            let created = store
                .create_note(
                    ctx.clone(),
                    next_mutation(
                        &scope,
                        &owner,
                        CreateNote {
                            folder_page: false,
                            note: doomed.clone(),
                            parent: Some(isolated.clone()),
                            slug: "purge-target".into(),
                            class: DocClass::UserDoc,
                            carrier: "# Purge during seed\n".into(),
                        },
                    ),
                )
                .await
                .unwrap();
            let mark = store.mark_project(
                ctx.clone(),
                next_mutation_rev(
                    &scope,
                    &owner,
                    revision,
                    notarium_core::ports::MarkProject {
                        folder: isolated.clone(),
                        project_slug: format!("purge-read-race-{index}"),
                        display_name: None,
                    },
                ),
            );
            if matches!(operation, RenameReader::ExplicitMark) {
                gate.armed.store(true, Ordering::SeqCst);
                let fetch = store.get_note(
                    ctx.clone(),
                    GetNote {
                        note: doomed.clone(),
                        revision: Some(created.value.revision.clone()),
                        causal: CausalBasis::Await(Default::default()),
                    },
                );
                let promote = async {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        gate.received.notified(),
                    )
                    .await
                    .expect("the explicit read must reach storage before the mark");
                    mark.await.unwrap();
                    gate.resume.notify_one();
                };
                let (result, ()) = tokio::join!(fetch, promote);
                let document = result.unwrap().document;
                assert_eq!(document.revision(), &created.value.revision);
                assert!(document.explicit_read(ctx.auth()).is_ok());
                continue;
            }
            let mark = mark.await.unwrap();
            let isolated_reader = make_human_ctx(
                &scope,
                owner.clone(),
                SpaceGrant {
                    role: SpaceRole::Viewer,
                    read_classes: DocClass::all(),
                    write_classes: BTreeSet::new(),
                    project_root: Some(isolated),
                },
                false,
                false,
            );
            // In both races, pause after S3 has returned the only visible carrier.
            // A failed download cannot satisfy either check.
            let read = |cutoff| {
                store.read_changes(
                    isolated_reader.clone(),
                    ChangeRead::Seed {
                        scope: scope.clone(),
                        cutoff: Some(cutoff),
                        limit: PageLimit::new(200).unwrap(),
                    },
                )
            };
            gate.armed.store(true, Ordering::SeqCst);
            if matches!(operation, RenameReader::ExplicitMove) {
                let fetch = store.get_note(
                    ctx.clone(),
                    GetNote {
                        note: doomed.clone(),
                        revision: Some(created.value.revision.clone()),
                        causal: CausalBasis::Await(Default::default()),
                    },
                );
                let relocate = async {
                    tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        gate.received.notified(),
                    )
                    .await
                    .expect("the explicit read must reach storage before the move");
                    store
                        .move_note(
                            ctx.clone(),
                            next_mutation(
                                &scope,
                                &owner,
                                MoveNote {
                                    note: doomed.clone(),
                                    parent: None,
                                    slug: "moved-during-read".into(),
                                },
                            ),
                        )
                        .await
                        .unwrap();
                    gate.resume.notify_one();
                };
                let (result, ()) = tokio::join!(fetch, relocate);
                let document = result.unwrap().document;
                assert_eq!(document.revision(), &created.value.revision);
                assert!(document.explicit_read(isolated_reader.auth()).is_err());
                continue;
            }
            let rename = async {
                tokio::time::timeout(std::time::Duration::from_secs(10), gate.received.notified())
                    .await
                    .expect("seed must load the note before rename");
                let renamed = store
                    .rename_note(
                        ctx.clone(),
                        next_mutation_rev(
                            &scope,
                            &owner,
                            created.value.revision.clone(),
                            RenameNote {
                                note: doomed.clone(),
                                slug: "purge-renamed".into(),
                                title: None,
                                plan: None,
                            },
                        ),
                    )
                    .await
                    .unwrap();
                gate.resume.notify_one();
                renamed.receipt.seq()
            };
            // At delivery, the old head is historical and was recorded outside
            // this reader's project. Reopening at the same cut must omit it.
            if matches!(operation, RenameReader::Cards) {
                let cut = SnapshotCut {
                    scope: scope.clone(),
                    generation: ProjectionGeneration::new(1).unwrap(),
                    canonical_seq: mark.receipt.seq(),
                    projected_seq: mark.receipt.seq(),
                };
                let fetch = store.hydrate_cards(ctx.clone(), cut, vec![doomed.clone()]);
                let (result, _) = tokio::join!(fetch, rename);
                let card = result
                    .unwrap()
                    .pop()
                    .unwrap()
                    .expect("owner retains the selected card");
                let metadata = card.document.provenance();
                assert_eq!(metadata.revision(), &created.value.revision);
                assert!(metadata.can_view(isolated_reader.auth()).is_err());
                continue;
            }
            if matches!(operation, RenameReader::Search) {
                let fetch = store.read_authorized_documents_for_search_bounded(
                    ctx.clone(),
                    vec![notarium_canonical::changes::search::SearchDocumentTarget {
                        note_id: doomed.clone(),
                        revision: created.value.revision.clone(),
                        projected_at: Some(mark.receipt.seq()),
                    }],
                    16 * 1024 * 1024,
                );
                let (result, _) = tokio::join!(fetch, rename);
                let document = result
                    .unwrap()
                    .pop()
                    .unwrap()
                    .expect("owner retains access to the selected revision");
                assert_eq!(document.revision(), &created.value.revision);
                assert!(
                    document
                        .metadata()
                        .can_view(isolated_reader.auth())
                        .is_err()
                );
                continue;
            }
            if matches!(operation, RenameReader::Index) {
                let search = support::maintenance_ctx(notarium_core::ports::ServicePurpose::Search);
                let fetch = store.read_note_documents_at_cutoff(
                    &search.authority,
                    search.budget,
                    scope.clone(),
                    mark.receipt.seq(),
                    vec![doomed.clone()],
                );
                let (result, _) = tokio::join!(fetch, rename);
                // Indexing retains the immutable cut and must not signal a
                // purge. The former head now needs its original placement.
                let row = result.unwrap().pop().unwrap().1.unwrap();
                assert_eq!(row.document.revision(), &created.value.revision);
                assert!(
                    row.document
                        .metadata()
                        .can_view(isolated_reader.auth())
                        .is_err()
                );
                assert!(row.document.metadata().can_view(ctx.auth()).is_ok());
                assert!(!row.remote_indexable);
                continue;
            }
            if matches!(operation, RenameReader::Note) {
                let fetch = store.get_note(
                    isolated_reader.clone(),
                    GetNote {
                        note: doomed.clone(),
                        revision: Some(created.value.revision.clone()),
                        causal: CausalBasis::Await(Default::default()),
                    },
                );
                let (result, _) = tokio::join!(fetch, rename);
                assert!(matches!(
                    result,
                    Err(PortError::Domain(DomainError::ResourceNotFound))
                ));
                continue;
            }
            let (result, new_head) = tokio::join!(read(mark.receipt.seq()), rename);
            assert_validation_err(&result, ValidationReason::CursorStale);
            let ChangeReadResult::Seed(reopened) = read(mark.receipt.seq()).await.unwrap() else {
                panic!("expected seed")
            };
            assert!(reopened.notes.is_empty());

            gate.armed.store(true, Ordering::SeqCst);
            let seed = read(new_head);
            let purge = async {
                tokio::time::timeout(std::time::Duration::from_secs(10), gate.received.notified())
                    .await
                    .expect("seed must load the note before purge");
                store
                    .delete_note(
                        ctx.clone(),
                        next_mutation(
                            &scope,
                            &owner,
                            DeleteNote {
                                note: doomed,
                                disposition: DeleteDisposition::Purge,
                            },
                        ),
                    )
                    .await
                    .unwrap();
                gate.resume.notify_one();
            };
            let (result, ()) = tokio::join!(seed, purge);
            assert_validation_err(&result, ValidationReason::CursorStale);
        }
    }
    folder_authority::check(store, &scope, &owner).await;
    Box::pin(folder_pages::check(
        store,
        &scope,
        &owner,
        &schema_revision,
        local.is_none(),
    ))
    .await;
    Box::pin(memory_writes::check(store, &scope, &owner, proj_a)).await;
}

#[tokio::test]
async fn l5_domain_crud_batches_packages_and_security_parity() {
    // 1. SQLite + LocalZstdV1
    {
        let root = TempDataRoot::new("l5-domain-sqlite");
        let cfg = CanonicalConfig::local_default(sample_installation_id(1), root.data_root());
        let (store, runtime) = CanonicalRuntime::open(cfg).await.expect("open sqlite");
        Box::pin(run_domain_and_security_suite(&store, None, Some(&root))).await;
        runtime.shutdown().await.expect("shutdown sqlite");
    }

    // 2. PostgreSQL 16 + MinIO CE S3ChunkedV1
    {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let bucket = fixtures.fresh_s3_bucket("l5dom");
        let s3_cfg = fixtures.s3_config(&bucket, S3BucketModePolicy::DetectFromBucket);
        admin_ensure_bucket(&s3_cfg, Some("Enabled"))
            .await
            .expect("ensure versioned S3 bucket");
        let gate = Arc::new(PausedObjectRead::new(&s3_cfg));
        let cfg = fixtures.pg_s3_config(sample_installation_id(2), &schema, s3_cfg);
        let (store, runtime) = CanonicalRuntime::open_with_s3_transport(cfg, Some(gate.clone()))
            .await
            .expect("open pg+s3");
        Box::pin(run_domain_and_security_suite(&store, Some(&gate), None)).await;
        runtime.shutdown().await.expect("shutdown pg+s3");
        fixtures.drop_pg_schema(&schema).await;
    }
}

async fn check_mint_slug_limits(store: &CanonicalStore, ctx: &SpaceContext) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let old = sample_note_id(83);
    let successor = sample_note_id(84);
    let plaintext = "# Before encryption\n";
    let created = store
        .create_note(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    note: old.clone(),
                    parent: None,
                    slug: "before-encryption".into(),
                    class: DocClass::UserDoc,
                    carrier: plaintext.into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    let mint = |new_slug| {
        next_mutation(
            scope,
            owner,
            MintAndPurge {
                old_note: old.clone(),
                expected_revision: created.value.revision.clone(),
                new_note: successor.clone(),
                new_slug,
                encrypted_carrier: valid_encrypted_carrier("Portable name"),
            },
        )
    };
    let read = |note| GetNote {
        note,
        revision: None,
        causal: CausalBasis::Exact(ReceiptSet::default()),
    };
    let too_long = "x".repeat(253);
    let rejected = store
        .mint_and_purge(ctx.clone(), mint(Some(too_long.clone())))
        .await;
    assert_validation_err(&rejected, ValidationReason::FilenameTooLong);

    // Simulate a corrupted head whose slug fits only without the Markdown extension.
    let changed = store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE note_heads SET slug='{too_long}', slug_fold='{too_long}'
             WHERE space_id='{}' AND note_id='{}'",
            scope.space_id.as_str(),
            old.as_str()
        ))
        .await
        .unwrap();
    assert_eq!(changed, 1);
    let rejected = store.mint_and_purge(ctx.clone(), mint(None)).await;
    assert_validation_err(&rejected, ValidationReason::FilenameTooLong);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        created.receipt.seq()
    );
    let saved = store
        .get_note(ctx.clone(), read(old.clone()))
        .await
        .unwrap();
    assert_eq!(saved.document.revision(), &created.value.revision);
    assert_eq!(saved.document.explicit_read(ctx.auth()).unwrap(), plaintext);

    let exact = "x".repeat(252);
    store
        .mint_and_purge(ctx.clone(), mint(Some(exact.clone())))
        .await
        .unwrap();
    let saved = store.get_note(ctx.clone(), read(successor)).await.unwrap();
    assert_eq!(saved.provenance.unwrap().path, format!("{exact}.md"));
}

async fn run_purge_and_mint_suite(
    store: &CanonicalStore,
) -> (
    HistoryScope,
    SpaceContext,
    Mutation<DeleteNote>,
    Committed<NoteRevision>,
    ContentDigest,
) {
    let owner = sample_principal_id(70);
    let (scope, _root) = seed_default_space(
        store,
        sample_space_id(7),
        sample_incarnation(7),
        owner.clone(),
    )
    .await;
    let ctx = owner_ctx(&scope, owner.clone(), true, true);

    let shared_carrier = "---\ntitle: Shared Carrier\n---\n# Shared Carrier\n\nCommon text.\n";
    let shared_digest = notarium_syntax::content_digest(shared_carrier);

    let note_keep = sample_note_id(71);
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: note_keep.clone(),
                    parent: None,
                    slug: "shared-keep".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: shared_carrier.to_owned(),
                },
            ),
        )
        .await
        .expect("create note_keep");

    let note_purge = sample_note_id(0xa0);
    let created_purge = store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: note_purge.clone(),
                    parent: None,
                    slug: "to-be-purged".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: shared_carrier.to_owned(),
                },
            ),
        )
        .await
        .expect("create note_purge");

    // A historical import may retain this same canonical key in other incarnations,
    // a duplicate pointer owned by another key, and a newer binding to a different detail.
    let neighbor_space = sample_space_id(97);
    let detail = "rcpt_pay:import-owner:import-key";
    let source = format!(
        "SELECT r.* FROM command_receipts r JOIN spaces s ON s.space_id=r.space_id
           AND s.history_incarnation=r.history_incarnation WHERE r.space_id='{space}' AND r.expires_at_ms>=0
         ORDER BY r.canonical_seq,r.idempotency_key LIMIT 1", space=scope.space_id,
    );
    let payload=format!("INSERT INTO change_payloads(space_id,payload_id,codec,erased_by_purge,effect_msgpack,created_seq)
        SELECT space_id,'{detail}','receipt_detail_v1',0,sanitized_envelope_msgpack,canonical_seq FROM ({source}) src");
    assert_eq!(
        store
            .execute_diagnostic_write_sql_for_test(&payload)
            .await
            .unwrap(),
        1
    );
    let attach = format!(
        "INSERT INTO payload_owners(space_id,payload_kind,payload_id,note_id)
        VALUES ('{}','command_receipt','import-owner:import-key','{note_purge}')",
        scope.space_id
    );
    assert_eq!(
        store
            .execute_diagnostic_write_sql_for_test(&attach)
            .await
            .unwrap(),
        1
    );
    for (sid, inc, actor, pointer, marker) in [
        (
            &scope.space_id,
            "history_incarnation",
            "import-owner",
            detail,
            -970,
        ),
        (
            &scope.space_id,
            "substr(command_hash,1,16)",
            "import-owner",
            detail,
            -971,
        ),
        (
            &scope.space_id,
            "history_incarnation",
            "imported-alias",
            detail,
            -972,
        ),
        (
            &scope.space_id,
            "substr(command_hash,17,16)",
            "import-owner",
            "other-detail",
            -973,
        ),
        (
            &neighbor_space,
            "history_incarnation",
            "import-owner",
            detail,
            -974,
        ),
    ] {
        let sql=format!("INSERT INTO command_receipts
             SELECT '{sid}',{inc},'{actor}','import-key',command_hash,status,envelope_version,'{pointer}',
                    sanitized_envelope_msgpack,canonical_seq,{marker} FROM ({source}) src");
        assert_eq!(
            store
                .execute_diagnostic_write_sql_for_test(&sql)
                .await
                .unwrap(),
            1
        );
    }

    // Rank membership uses both ends of view:key:target, matching exact note IDs
    // without confusing neighboring note IDs or underscore separators.
    let neighbor_note = sample_note_id(0xa1);
    let neighbor_keys = [
        format!("{neighbor_note}:view:other"),
        format!("other:view:{neighbor_note}"),
    ];
    let owned_keys = [
        format!("{note_purge}:view:other"),
        format!("other:view:{note_purge}"),
    ];
    for (i, key) in neighbor_keys.iter().chain(&owned_keys).enumerate() {
        store
            .execute_diagnostic_write_sql_for_test(&format!(
                "INSERT INTO revisions (space_id,history_incarnation,rev_id,entity_type,entity_key,
                space_seq,visibility_seq,metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
             SELECT space_id,history_incarnation,'{}','rank','{key}',space_seq,visibility_seq,
                metadata_msgpack,actor_id,created_at_sec,created_at_nsec
             FROM revisions WHERE space_id = '{}' AND rev_id = '{}'",
                RevisionId::from_bytes([150 + i as u8; 16]),
                scope.space_id,
                created_purge.value.revision
            ))
            .await
            .unwrap();
    }

    // Advance `note_purge` to a unique secret revision + external observation row.
    let unique_secret = "---\ntitle: Secret Purge Target\n---\n# Secret Purge Target\n\nTOP_SECRET_PURGE_TOKEN_9911\n";
    let unique_digest = notarium_syntax::content_digest(unique_secret);
    let obs_res = store
        .accept_external_observation(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                ExternalObservation {
                    note: note_purge.clone(),
                    observed_digest: unique_digest,
                    base_revision: created_purge.value.revision.clone(),
                    disk_identity: ContentDigest::from_bytes([0x88; 32]),
                    content: ObservedContent::Carrier(unique_secret.to_owned()),
                },
            ),
        )
        .await
        .expect("external observation on note_purge");
    let purge_head_rev = match obs_res {
        ExternalObservationResult::Committed(c) => c.value.revision,
        other => panic!("expected Committed, got {other:?}"),
    };

    // Active `backup_holds` row MUST block `Purge` before any erasure!
    store
        .execute_diagnostic_write_sql_for_test(&format!(
            "INSERT INTO backup_holds (backup_id, space_id, history_incarnation, owner_installation_id, \
             phase, cutoff_seq, witness_json, created_at_ms) \
             SELECT 'hold_test_1', space_id, history_incarnation, 'inst_test_hold', 'holding', last_seq, '{{}}', 1000 \
             FROM spaces WHERE space_id = '{}'",
            scope.space_id.as_str()
        ))
        .await
        .expect("insert active backup_hold");

    let blocked_by_hold = store
        .delete_note(
            ctx.clone(),
            next_mutation_rev(
                &scope,
                &owner,
                purge_head_rev.clone(),
                DeleteNote {
                    note: note_purge.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            blocked_by_hold,
            Err(PortError::Unavailable(f)) if f.effect() == CommitEffect::NotCommitted
        ),
        "active backup hold must block Purge, got {blocked_by_hold:?}"
    );

    // Release backup hold -> `Purge` succeeds!
    store
        .execute_diagnostic_write_sql_for_test(
            "DELETE FROM backup_holds WHERE backup_id = 'hold_test_1'",
        )
        .await
        .expect("release backup_hold");

    let purge = next_mutation_rev(
        &scope,
        &owner,
        purge_head_rev,
        DeleteNote {
            note: note_purge.clone(),
            disposition: DeleteDisposition::Purge,
        },
    );
    let mut short = ctx.clone();
    short.budget.remaining = std::time::Duration::from_millis(300);
    let hold = store.acquire_writer_safe_point().await.unwrap();
    let stalled = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        store.delete_note(short, purge.clone()),
    )
    .await;
    drop(hold);
    let error = stalled
        .expect("admitted purge exceeded the caller budget")
        .unwrap_err();
    assert!(
        matches!(error, PortError::Unavailable(ref f) if f.effect() == CommitEffect::Unknown && f.retry() == notarium_core::error::RetryAdvice::RetrySameCommand),
        "{error:?}"
    );
    let purged_res = store
        .delete_note(ctx.clone(), purge)
        .await
        .expect("Purge note_purge after hold release");

    for (marker, expected) in [(-970, 0), (-971, 0), (-972, 0), (-973, 1), (-974, 1)] {
        let sql = format!(
            "SELECT count(*) FROM command_receipts WHERE expires_at_ms={marker} AND response_payload_id IS NOT NULL"
        );
        assert_eq!(
            store
                .execute_diagnostic_read_sql_for_test(None, &sql)
                .await
                .unwrap(),
            expected
        );
    }

    for (keys, count) in [(&neighbor_keys, 1), (&owned_keys, 0)] {
        for key in keys {
            assert_eq!(store.execute_diagnostic_read_sql_for_test(None, &format!(
                "SELECT COUNT(*) FROM revisions WHERE space_id = '{}' AND entity_type = 'rank' AND entity_key = '{key}'",
                scope.space_id
            )).await.unwrap(), count, "rank revision {key}");
        }
    }

    // Shared digest is retained and readable; unique secret digest is physically retired and unreadable!
    let kept_bytes = store
        .read_verified_blob(&scope, shared_digest)
        .await
        .expect("shared_digest must remain readable for note_keep");
    assert_eq!(kept_bytes, shared_carrier.as_bytes());
    assert!(
        store
            .read_verified_blob(&scope, unique_digest)
            .await
            .is_err(),
        "unique purged digest must no longer be readable"
    );

    // SQL erasure verification on `note_purge`:
    let rev_rows = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM revisions WHERE space_id = '{}' AND entity_key = '{}'",
                scope.space_id.as_str(),
                note_purge.as_str()
            ),
        )
        .await
        .expect("count revisions");
    assert_eq!(
        rev_rows, 0,
        "all historical revisions of purged note must be deleted"
    );

    let purged_head = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM note_heads \
                 WHERE space_id = '{}' AND note_id = '{}' \
                   AND lifecycle_state = 'purged' AND content_blake3 IS NULL AND byte_size = 0",
                scope.space_id.as_str(),
                note_purge.as_str()
            ),
        )
        .await
        .expect("check tombstoned note_head");
    assert_eq!(
        purged_head, 1,
        "note_heads for purged note must be scrubbed to a purged tombstone"
    );

    let unerased_cp = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM change_payloads cp \
                 JOIN payload_owners po ON cp.space_id = po.space_id AND cp.payload_id = po.payload_id \
                 WHERE po.space_id = '{}' AND po.note_id = '{}' AND po.payload_kind = 'change_payload' \
                   AND (cp.erased_by_purge = 0 OR cp.effect_msgpack IS NOT NULL)",
                scope.space_id.as_str(),
                note_purge.as_str()
            ),
        )
        .await
        .expect("count unerased change_payloads");
    assert_eq!(
        unerased_cp, 0,
        "change_payloads owned by purged note must be erased"
    );

    let unsanitized_receipts = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM command_receipts cr \
                 JOIN payload_owners po ON cr.space_id = po.space_id \
                  AND cr.response_payload_id = ('rcpt_pay:' || po.payload_id) \
                 WHERE po.space_id = '{}' AND po.note_id = '{}' AND po.payload_kind = 'command_receipt'",
                scope.space_id.as_str(),
                note_purge.as_str()
            ),
        )
        .await
        .expect("count unsanitized command_receipts");
    assert_eq!(
        unsanitized_receipts, 0,
        "command_receipts response_payload_id must be cleared and detail payload erased"
    );

    let purge_eff = store
        .resolve_receipt_effects(
            &scope,
            &ReceiptSet::new([purged_res.receipt]).expect("receipt set"),
        )
        .await
        .expect("resolve_receipt_effects for purge");
    assert!(matches!(
        purge_eff[0].effect,
        MutationEffect::AwaitProjection {
            reason: AwaitReason::Structural
        }
    ));

    check_mint_slug_limits(store, &ctx).await;

    // `MintAndPurge`: active room blocks BEFORE creating `new_note`; once closed, atomically mints + purges + replays idempotently!
    let old_plain = sample_note_id(73);
    let plain_secret =
        "---\ntitle: Plain Before Encrypt\n---\n# Plain Before Encrypt\n\nMINT_SECRET_4455\n";
    let plain_digest = notarium_syntax::content_digest(plain_secret);
    let old_created = store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: old_plain.clone(),
                    parent: None,
                    slug: "s".repeat(252),
                    class: DocClass::UserDoc,
                    carrier: plain_secret.to_owned(),
                },
            ),
        )
        .await
        .expect("create old_plain");

    let successor = sample_note_id(74);
    store
        .room_fences()
        .open_room(&scope, &old_plain)
        .await
        .expect("open collaborative room on old_plain");

    let blocked_mint = store
        .mint_and_purge(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                MintAndPurge {
                    old_note: old_plain.clone(),
                    expected_revision: old_created.value.revision.clone(),
                    new_note: successor.clone(),
                    new_slug: None,
                    encrypted_carrier: valid_encrypted_carrier("Encrypted Successor"),
                },
            ),
        )
        .await;
    assert!(
        matches!(
            blocked_mint,
            Err(PortError::Unavailable(f)) if f.effect() == CommitEffect::NotCommitted
        ),
        "active collaborative room must block MintAndPurge before creating successor"
    );
    let succ_lookup = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: successor.clone(),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await;
    assert!(
        matches!(
            succ_lookup,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "successor note must NOT be created when MintAndPurge is blocked by active room"
    );

    store
        .room_fences()
        .close_room(&scope, &old_plain)
        .await
        .expect("close room on old_plain");

    let mint_mut = next_mutation(
        &scope,
        &owner,
        MintAndPurge {
            old_note: old_plain.clone(),
            expected_revision: old_created.value.revision,
            new_note: successor.clone(),
            new_slug: None,
            encrypted_carrier: valid_encrypted_carrier("Encrypted Successor"),
        },
    );
    let minted = store
        .mint_and_purge(ctx.clone(), mint_mut.clone())
        .await
        .expect("mint_and_purge");
    assert_eq!(minted.value.old_note, old_plain);
    assert_eq!(minted.value.new_note.note, successor);
    assert!(
        store
            .read_verified_blob(&scope, plain_digest)
            .await
            .is_err(),
        "old plaintext digest must be physically retired by MintAndPurge"
    );

    // Idempotent retry of `mint_and_purge` replays sanitized outcome without duplicate successor!
    let minted_replay = store
        .mint_and_purge(ctx.clone(), mint_mut.clone())
        .await
        .expect("idempotent replay of mint_and_purge");
    assert_eq!(minted.value, minted_replay.value);
    assert!(!minted.replayed);
    assert!(minted_replay.replayed);
    assert_eq!(minted.receipt, minted_replay.receipt);
    let mut invalid = mint_mut.clone();
    invalid.preconditions.schema_revision = Some(None);
    assert_validation_err(
        &store.mint_and_purge(ctx.clone(), invalid).await,
        ValidationReason::InvalidState,
    );

    // Calling `mint_and_purge` with a read-only viewer context must fail uniformly with
    // `SpaceReadOnly` across live, already-purged, and nonexistent notes (no purge-existence
    // oracle), while a writable caller on an Active Space hitting an already-purged note
    // receives `ResourceNotFound` before placement write checks.
    let viewer_ctx = make_human_ctx(
        &scope,
        owner.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: [DocClass::UserDoc, DocClass::EncryptedNote].into(),
            write_classes: std::collections::BTreeSet::new(),
            project_root: None,
        },
        false,
        false,
    );
    for (probe_label, probe_note) in [
        ("live", successor.clone()),
        ("purged", old_plain.clone()),
        ("missing", sample_note_id(77)),
    ] {
        let viewer_probe = store
            .mint_and_purge(
                viewer_ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    MintAndPurge {
                        old_note: probe_note,
                        expected_revision: minted.value.new_note.revision.clone(),
                        new_note: sample_note_id(78),
                        new_slug: None,
                        encrypted_carrier: valid_encrypted_carrier("Probe"),
                    },
                ),
            )
            .await;
        assert!(
            matches!(
                viewer_probe,
                Err(PortError::Domain(DomainError::SpaceReadOnly))
            ),
            "viewer mint_and_purge on {probe_label} note must return uniform SpaceReadOnly, got {viewer_probe:?}"
        );
    }
    let writable_pinned_ctx = make_human_ctx(
        &scope,
        owner.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: [DocClass::UserDoc, DocClass::EncryptedNote].into(),
            write_classes: [DocClass::UserDoc, DocClass::EncryptedNote].into(),
            project_root: Some(sample_folder_id(79)),
        },
        false,
        false,
    );
    let purged_probe = store
        .mint_and_purge(
            writable_pinned_ctx,
            next_mutation(
                &scope,
                &owner,
                MintAndPurge {
                    old_note: old_plain.clone(),
                    expected_revision: minted.value.new_note.revision.clone(),
                    new_note: sample_note_id(78),
                    new_slug: None,
                    encrypted_carrier: valid_encrypted_carrier("Probe"),
                },
            ),
        )
        .await;
    assert!(
        matches!(
            purged_probe,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "writable caller mint_and_purge on already-purged note must return ResourceNotFound before placement auth, got {purged_probe:?}"
    );

    // Hard-purging the minted successor must invalidate idempotent replay of `mint_mut`
    // (never disclose a purged successor's NoteRevision via receipt replay).
    store
        .delete_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                DeleteNote {
                    note: successor.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .expect("hard-purge minted successor");
    let replay_after_successor_purge = store.mint_and_purge(ctx.clone(), mint_mut).await;
    assert!(
        matches!(
            replay_after_successor_purge,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "replaying mint_and_purge after hard-purging new_note must return ResourceNotFound, got {replay_after_successor_purge:?}"
    );
    let residual_purge_metadata = store
        .execute_diagnostic_read_sql_for_test(
            None,
            "SELECT COUNT(*) FROM pending_purges WHERE phase = 'completed' AND (new_note_rev_id IS NOT NULL OR length(sanitized_response_msgpack) > 0)",
        )
        .await
        .expect("check scrubbed pending_purges rows");
    assert_eq!(
        residual_purge_metadata, 0,
        "completed pending_purges rows must scrub new_note_rev_id and sanitized_response_msgpack"
    );

    // Post-purge receipt replay invalidation for Create, Edit, Move, Rename, and Link,
    // while DeleteNote(Purge) remains idempotently replayable.
    let replay_folder = sample_folder_id(77);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: replay_folder.clone(),
            parent: None,
            slug: "replay-purge-folder".into(),
            display_name: "Replay Purge Folder".into(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create replay_folder");
    let replay_note = sample_note_id(77);
    let replay_link_target = sample_note_id(78);
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: replay_link_target.clone(),
                    parent: None,
                    slug: "replay-link-target".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Target\n".into(),
                },
            ),
        )
        .await
        .expect("create replay link target");
    let replay_carrier = "# Replay Purge\nBody.\n";
    let create_replay_mut = next_mutation(
        &scope,
        &owner,
        CreateNote {
            folder_page: false,
            note: replay_note.clone(),
            parent: None,
            slug: "replay-purge-note".into(),
            class: DocClass::UserDoc,
            carrier: replay_carrier.into(),
        },
    );
    let created_r = store
        .create_note(ctx.clone(), create_replay_mut.clone())
        .await
        .expect("create replay_note");
    let edit_replay_plan = extract::finalize_document(
        replay_carrier,
        DocClass::UserDoc,
        &replay_note,
        &[FieldEdit::Set {
            key: "status".to_owned(),
            value: YamlValue::String("edited".to_owned()),
        }],
    )
    .expect("edit replay plan");
    let edit_replay_mut = next_mutation_rev(
        &scope,
        &owner,
        created_r.value.revision.clone(),
        EditNote {
            note: replay_note.clone(),
            plan: edit_replay_plan,
        },
    );
    let edited_r = store
        .edit_note(ctx.clone(), edit_replay_mut.clone())
        .await
        .expect("edit replay_note");
    let move_replay_mut = next_mutation_rev(
        &scope,
        &owner,
        edited_r.value.revision.clone(),
        MoveNote {
            note: replay_note.clone(),
            parent: Some(replay_folder.clone()),
            slug: "replay-purge-note".into(),
        },
    );
    let moved_r = store
        .move_note(ctx.clone(), move_replay_mut.clone())
        .await
        .expect("move replay_note");
    let rename_replay_mut = next_mutation_rev(
        &scope,
        &owner,
        moved_r.value.revision.clone(),
        RenameNote {
            note: replay_note.clone(),
            slug: "replay-purge-renamed".into(),
            title: Some("Replay Purge Renamed".into()),
            plan: None,
        },
    );
    let _renamed_r = store
        .rename_note(ctx.clone(), rename_replay_mut.clone())
        .await
        .expect("rename replay_note");
    let link_replay_mut = next_mutation(
        &scope,
        &owner,
        Link {
            source: replay_note.clone(),
            target: LinkTarget::Note(replay_link_target),
            relation: "references".into(),
            target_title: None,
        },
    );
    let linked_r = store
        .link(ctx.clone(), link_replay_mut.clone())
        .await
        .expect("link replay_note");
    let linked_doc = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: replay_note.clone(),
                revision: None,
                causal: notarium_core::receipt::CausalBasis::Exact(
                    notarium_core::receipt::ReceiptSet::new([linked_r.receipt.clone()]).unwrap(),
                ),
            },
        )
        .await
        .expect("read replay_note after link");
    let purge_replay_mut = next_mutation_rev(
        &scope,
        &owner,
        linked_doc.document.revision().clone(),
        DeleteNote {
            note: replay_note.clone(),
            disposition: DeleteDisposition::Purge,
        },
    );
    let purged_r = store
        .delete_note(ctx.clone(), purge_replay_mut.clone())
        .await
        .expect("purge replay_note");
    let purge_replay_ok = store
        .delete_note(ctx.clone(), purge_replay_mut)
        .await
        .expect("purge replay must remain idempotent");
    assert!(!purged_r.replayed);
    assert!(purge_replay_ok.replayed);
    assert_eq!(purge_replay_ok.receipt, purged_r.receipt);
    assert!(matches!(
        store.create_note(ctx.clone(), create_replay_mut).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store.edit_note(ctx.clone(), edit_replay_mut).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store.move_note(ctx.clone(), move_replay_mut).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store.rename_note(ctx.clone(), rename_replay_mut).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store.link(ctx.clone(), link_replay_mut).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    // Reusing an existing non-purge command's idempotency key (`create_note`) for
    // `delete_note(Purge)` must return `IdempotencyKeyReused` and leave the target note intact.
    let intact_note = sample_note_id(82);
    let intact_create_mut = next_mutation(
        &scope,
        &owner,
        CreateNote {
            folder_page: false,
            note: intact_note.clone(),
            parent: None,
            slug: "purge-key-collision-guard".into(),
            class: DocClass::UserDoc,
            carrier: "# Must Stay Intact\nBody preserved.\n".into(),
        },
    );
    let intact_created = store
        .create_note(ctx.clone(), intact_create_mut.clone())
        .await
        .expect("create intact_note");
    let colliding_purge_mut = Mutation {
        identity: CommandIdentity {
            scope: scope.clone(),
            actor: owner.clone(),
            key: intact_create_mut.identity.key.clone(),
            hash: ContentDigest::from_bytes([0xD9; 32]),
        },
        preconditions: Preconditions {
            revision: Some(intact_created.value.revision),
            ..Preconditions::default()
        },
        input: DeleteNote {
            note: intact_note.clone(),
            disposition: DeleteDisposition::Purge,
        },
    };
    let collision_err = store.delete_note(ctx.clone(), colliding_purge_mut).await;
    assert!(
        matches!(
            collision_err,
            Err(PortError::Domain(DomainError::IdempotencyKeyReused))
        ),
        "delete_note(Purge) reusing a create_note idempotency key must fail with IdempotencyKeyReused, got {collision_err:?}"
    );
    let still_alive = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: intact_note,
                revision: None,
                causal: notarium_core::receipt::CausalBasis::Exact(
                    notarium_core::receipt::ReceiptSet::new([intact_created.receipt]).unwrap(),
                ),
            },
        )
        .await
        .expect("target note must remain intact after colliding purge rejection");
    assert!(
        still_alive
            .document
            .explicit_read(ctx.auth())
            .unwrap()
            .contains("Body preserved.")
    );

    // Dual-DB parity on `provenance.modified_at` after `rollback_agent_run`:
    // Head, pinned revision and single metadata reads must all agree on T1.
    let rb_note = sample_note_id(79);
    let rb_carrier = "# Rollback TS\nInitial.\n";
    let rb_created = store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: rb_note.clone(),
                    parent: None,
                    slug: "rollback-ts-parity".into(),
                    class: DocClass::UserDoc,
                    carrier: rb_carrier.into(),
                },
            ),
        )
        .await
        .expect("create rb_note");
    let t1_doc = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: rb_note.clone(),
                revision: None,
                causal: notarium_core::receipt::CausalBasis::Exact(
                    notarium_core::receipt::ReceiptSet::new([rb_created.receipt.clone()]).unwrap(),
                ),
            },
        )
        .await
        .expect("read rb_note at T1");
    let t1_modified = t1_doc.provenance.unwrap().modified_at;
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    let rb_run = sample_run_id(79);
    let rb_agent_ctx = SpaceContext::new(
        ctx.auth()
            .for_agent_run(
                rb_run.clone(),
                scope.space_id.clone(),
                ChatAudience::Personal,
                ctx.auth().spaces().clone(),
            )
            .unwrap(),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let rb_edit_plan = extract::finalize_document(
        rb_carrier,
        DocClass::UserDoc,
        &rb_note,
        &[FieldEdit::Set {
            key: "tag".to_owned(),
            value: YamlValue::String("agent".to_owned()),
        }],
    )
    .expect("rb edit plan");
    let rb_edited = store
        .edit_note(
            rb_agent_ctx,
            next_mutation_rev(
                &scope,
                &owner,
                rb_created.value.revision,
                EditNote {
                    note: rb_note.clone(),
                    plan: rb_edit_plan,
                },
            ),
        )
        .await
        .expect("agent edit rb_note");
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    let rb_done = store
        .rollback_agent_run_by_id(ctx.clone(), next_mutation(&scope, &owner, rb_run))
        .await
        .expect("rollback agent edit");
    assert_eq!(rb_done.value.restored.len(), 1);
    let causal_rb = notarium_core::receipt::CausalBasis::Exact(
        notarium_core::receipt::ReceiptSet::new([rb_done.receipt.clone()]).unwrap(),
    );
    let head_doc = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: rb_note.clone(),
                revision: None,
                causal: causal_rb.clone(),
            },
        )
        .await
        .expect("get_note(None) after rollback");
    let pinned_doc = store
        .get_note(
            ctx.clone(),
            GetNote {
                note: rb_note.clone(),
                revision: Some(head_doc.document.revision().clone()),
                causal: causal_rb.clone(),
            },
        )
        .await
        .expect("get_note(Some(head)) after rollback");
    let meta_one = store
        .get_note_metadata(
            ctx.clone(),
            GetNote {
                note: rb_note.clone(),
                revision: None,
                causal: causal_rb.clone(),
            },
        )
        .await
        .expect("get_note_metadata after rollback");
    let pinned = GetNote {
        note: rb_note.clone(),
        revision: Some(head_doc.document.revision().clone()),
        causal: causal_rb,
    };
    let edited = GetNote {
        revision: Some(rb_edited.value.revision.clone()),
        ..pinned.clone()
    };
    let edited_one = store
        .get_note_metadata(ctx.clone(), edited.clone())
        .await
        .expect("metadata for the agent revision before rollback");
    // A receipt needs only classified facts, even for repeated historical revisions.
    let meta_batch: Vec<Option<notarium_core::classes::ClassifiedMetadata>> = store
        .get_note_metadata_batch(
            ctx.clone(),
            vec![
                edited.clone(),
                GetNote {
                    revision: None,
                    ..pinned.clone()
                },
                GetNote {
                    note: sample_note_id(80),
                    ..pinned.clone()
                },
                pinned,
                edited,
            ],
        )
        .await
        .expect("get_note_metadata_batch after rollback");
    assert_ne!(head_doc.document.revision(), &rb_edited.value.revision);
    assert_eq!(head_doc.provenance.unwrap().modified_at, t1_modified);
    assert_eq!(pinned_doc.provenance.unwrap().modified_at, t1_modified);
    let provenance = meta_one.provenance.as_ref().unwrap();
    assert_eq!(provenance.modified_at, t1_modified);
    assert_eq!(meta_batch.len(), 5);
    assert!(meta_batch[2].is_none());
    assert_eq!(edited_one.metadata.revision(), &rb_edited.value.revision);
    for (index, expected) in [
        (0, &edited_one.metadata),
        (1, &meta_one.metadata),
        (3, &meta_one.metadata),
        (4, &edited_one.metadata),
    ] {
        let actual = meta_batch[index].as_ref().unwrap();
        assert_eq!(actual.origin(), expected.origin());
        assert_eq!(actual.lifecycle(), expected.lifecycle());
        assert_eq!(actual.current_lifecycle(), expected.current_lifecycle());
        assert_eq!(actual.current_class(), expected.current_class());
        assert_eq!(actual.current_project(), expected.current_project());
    }
    let ChangeReadResult::Log(rb_log) = store
        .recent_activity(
            ctx.clone(),
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: scope.clone(),
                    after: rb_edited.receipt.seq(),
                },
                through: rb_done.receipt.seq(),
                limit: PageLimit::new(20).unwrap(),
            },
        )
        .await
        .expect("recent_activity Log after rollback")
    else {
        panic!("expected ChangeReadResult::Log");
    };
    let rb_log_change = rb_log
        .changes
        .iter()
        .find(|ch| ch.entity == notarium_core::ports::EntityId::Note(rb_note.clone()))
        .expect("rollback restore change present in ChangeRead::Log");
    assert_eq!(
        rb_log_change
            .provenance
            .as_ref()
            .expect("rollback change provenance")
            .modified_at,
        t1_modified,
        "ChangeRead::Log provenance.modified_at must match logical_updated_at after rollback"
    );
    let ChangeReadResult::Seed(rb_seed) = store
        .read_changes(
            ctx.clone(),
            ChangeRead::Seed {
                scope: scope.clone(),
                cutoff: Some(rb_done.receipt.seq()),
                limit: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .expect("read_changes Seed after rollback")
    else {
        panic!("expected ChangeReadResult::Seed");
    };
    let rb_seed_entry = rb_seed
        .notes
        .iter()
        .find(|n| n.document.reference().note_id == rb_note)
        .expect("rollback note present in ChangeRead::Seed");
    assert_eq!(
        rb_seed_entry
            .provenance
            .as_ref()
            .expect("seed provenance")
            .modified_at,
        t1_modified,
        "ChangeRead::Seed provenance.modified_at must match logical_updated_at after rollback"
    );

    // `update_space_schema` relocating/renaming an existing schema note onto an active sibling
    // must return `DomainError::PathConflict` (never an unhandled unique-constraint Internal error).
    let schema_note_id = sample_note_id(80);
    let sibling_note_id = sample_note_id(81);
    store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: sibling_note_id,
                    parent: Some(replay_folder.clone()),
                    slug: "occupied-schema-slug".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Occupied\n".into(),
                },
            ),
        )
        .await
        .expect("create occupied sibling");
    let schema_init = store
        .update_space_schema(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                UpdateSpaceSchema {
                    schema_note: schema_note_id.clone(),
                    parent: None,
                    slug: "space-schema-initial".into(),
                    carrier: "---\ntitle: Schema\n---\n# Schema\n".into(),
                    schema: BTreeMap::new(),
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .expect("create initial schema note");
    let schema_conflict = store
        .update_space_schema(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                UpdateSpaceSchema {
                    schema_note: schema_note_id.clone(),
                    parent: Some(replay_folder),
                    slug: "occupied-schema-slug".into(),
                    carrier: "---\ntitle: Schema\n---\n# Schema\n".into(),
                    schema: BTreeMap::new(),
                    expected_schema_revision: Some(schema_init.value.schema_revision.clone()),
                },
            ),
        )
        .await;
    assert!(
        matches!(
            schema_conflict,
            Err(PortError::Domain(DomainError::PathConflict { .. }))
        ),
        "update_space_schema existing-note sibling collision must return PathConflict, got {schema_conflict:?}"
    );

    // 1. `existing_prefix_tx` must authorize `base` visibility: a project-pinned caller
    //    calling `ensure_folder_path(base: None, path: "<proj>/sub")` must fail closed with
    //    `ResourceNotFound`, whereas `base: Some(proj)` succeeds and replays cleanly.
    let epoch = store
        .read_space(&scope.space_id)
        .await
        .expect("read active epoch")
        .active_epoch;
    let pinned_proj_folder = sample_folder_id(83);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: epoch,
            folder_id: pinned_proj_folder.clone(),
            parent: None,
            slug: "pinned-prefix-proj".into(),
            display_name: "Pinned Prefix Proj".into(),
            is_project: true,
            project_slug: Some("pinned-prefix-proj".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create pinned_proj_folder");
    let pinned_auth = ctx
        .auth()
        .restrict_to_project(&notarium_core::model::FolderRef {
            space_id: scope.space_id.clone(),
            folder_id: pinned_proj_folder.clone(),
        })
        .expect("restrict_to_project");
    let pinned_ctx = SpaceContext::new(pinned_auth, scope.clone(), make_budget()).unwrap();
    let root_base_ensure = store
        .ensure_folder_path(
            pinned_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                notarium_core::ports::EnsureFolderPath {
                    base: None,
                    path: "pinned-prefix-proj/sub-via-root".into(),
                },
            ),
        )
        .await;
    assert!(
        matches!(
            root_base_ensure,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "project-pinned ensure_folder_path(base: None) must fail closed on unreadable root, got {root_base_ensure:?}"
    );
    let pinned_base_mut = next_mutation(
        &scope,
        &owner,
        notarium_core::ports::EnsureFolderPath {
            base: Some(pinned_proj_folder),
            path: "sub-via-proj".into(),
        },
    );
    let pinned_ensured = store
        .ensure_folder_path(pinned_ctx.clone(), pinned_base_mut.clone())
        .await
        .expect("project-pinned ensure_folder_path(base: Some(proj)) must succeed");
    assert!(pinned_ensured.created);
    let pinned_ensured_replay = store
        .ensure_folder_path(pinned_ctx, pinned_base_mut)
        .await
        .expect("project-pinned ensure_folder_path(base: Some(proj)) must replay cleanly");
    assert_eq!(pinned_ensured_replay.folder, pinned_ensured.folder);

    // 2. `update_space_schema` must check `try_replay_completed_receipt` before active-folder
    //    placement preflight so retries after trashing the folder replay cleanly (and mismatched
    //    payloads return `IdempotencyKeyReused`, never `ResourceNotFound`).
    let trash_schema_folder = sample_folder_id(84);
    let (_, trash_schema_folder_rev, _) = store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: epoch,
            folder_id: trash_schema_folder.clone(),
            parent: None,
            slug: "trashable-schema-folder".into(),
            display_name: "Trashable Schema Folder".into(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create trash_schema_folder");
    let schema_replay_mut = next_mutation(
        &scope,
        &owner,
        UpdateSpaceSchema {
            schema_note: schema_note_id.clone(),
            parent: Some(trash_schema_folder.clone()),
            slug: "space-schema-in-trashable".into(),
            carrier: "---\ntitle: Schema Moved\n---\n# Schema Moved\n".into(),
            schema: BTreeMap::new(),
            expected_schema_revision: Some(schema_init.value.schema_revision),
        },
    );
    let schema_moved = store
        .update_space_schema(ctx.clone(), schema_replay_mut.clone())
        .await
        .expect("move schema note into trash_schema_folder");
    store
        .set_folder_lifecycle(
            &scope,
            epoch,
            &trash_schema_folder,
            &trash_schema_folder_rev,
            notarium_core::model::Lifecycle::Trashed,
            &owner,
            None,
        )
        .await
        .expect("trash trash_schema_folder");
    let schema_replayed = store
        .update_space_schema(ctx.clone(), schema_replay_mut.clone())
        .await
        .expect("update_space_schema replay after folder trash must succeed");
    assert!(!schema_moved.replayed);
    assert!(schema_replayed.replayed);
    assert_eq!(schema_replayed.receipt, schema_moved.receipt);
    assert_eq!(
        schema_replayed.value.schema_revision,
        schema_moved.value.schema_revision
    );
    let mut schema_key_reuse = schema_replay_mut;
    schema_key_reuse.input.slug = "different-schema-slug".into();
    let schema_reuse_err = store
        .update_space_schema(ctx.clone(), schema_key_reuse)
        .await;
    assert!(
        matches!(
            schema_reuse_err,
            Err(PortError::Domain(DomainError::IdempotencyKeyReused))
        ),
        "update_space_schema reusing key with different payload after folder trash must return IdempotencyKeyReused, got {schema_reuse_err:?}"
    );

    // Execute Step-1 SQL erasure of `note_crash` and simulate process crash right before Step-2/3 CAS retirement!
    let note_crash = sample_note_id(75);
    let crash_secret =
        "---\ntitle: Crash Purge\n---\n# Crash Purge\n\nCRASH_RECOVERY_SECRET_8822\n";
    let crash_digest = notarium_syntax::content_digest(crash_secret);
    let crash_created = store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: note_crash.clone(),
                    parent: None,
                    slug: "crash-purge".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: crash_secret.to_owned(),
                },
            ),
        )
        .await
        .expect("create note_crash");

    let crash_purge_mut = next_mutation_rev(
        &scope,
        &owner,
        crash_created.value.revision,
        DeleteNote {
            note: note_crash,
            disposition: DeleteDisposition::Purge,
        },
    );
    let step1_committed = store
        .simulate_interrupted_purge_step1_for_test(ctx.clone(), crash_purge_mut.clone())
        .await
        .expect("commit step 1 of interrupted purge");

    let pending_before_restart = store
        .execute_diagnostic_read_sql_for_test(
            None,
            "SELECT COUNT(*) FROM pending_purges WHERE phase <> 'completed'",
        )
        .await
        .expect("count incomplete pending_purges before restart");
    assert_eq!(
        pending_before_restart, 1,
        "interrupted purge must leave 1 incomplete pending_purges row"
    );

    (scope, ctx, crash_purge_mut, step1_committed, crash_digest)
}

#[tokio::test]
async fn l5_purge_and_mint_and_purge_erasure_and_crash_recovery_parity() {
    // 1. SQLite + LocalZstdV1 (including restart recovery + idempotent replay)
    {
        let root = TempDataRoot::new("l5-purge-sqlite");
        let cfg = CanonicalConfig::local_default(sample_installation_id(1), root.data_root());
        let (store, runtime) = CanonicalRuntime::open(cfg.clone())
            .await
            .expect("open sqlite");
        let (scope, ctx, crash_purge_mut, step1_committed, crash_digest) =
            run_purge_and_mint_suite(&store).await;
        runtime.shutdown().await.expect("shutdown before reopen");

        // Reopen runtime -> `resume_pending_purges_on_startup` drives interrupted purge to `completed`!
        let (store2, runtime2) = CanonicalRuntime::open(cfg).await.expect("reopen sqlite");
        let pending_left = store2
            .execute_diagnostic_read_sql_for_test(
                None,
                "SELECT COUNT(*) FROM pending_purges WHERE phase <> 'completed'",
            )
            .await
            .expect("count incomplete pending_purges");
        assert_eq!(
            pending_left, 0,
            "startup recovery must complete interrupted pending_purges"
        );
        assert!(
            store2
                .read_verified_blob(&scope, crash_digest)
                .await
                .is_err(),
            "startup recovery must physically retire crash_digest"
        );
        let replay_after_recovery = store2
            .delete_note(ctx, crash_purge_mut)
            .await
            .expect("idempotent replay of recovered purge");
        assert_eq!(replay_after_recovery.value, step1_committed.value);
        assert_eq!(replay_after_recovery.receipt, step1_committed.receipt);
        runtime2.shutdown().await.expect("shutdown reopened sqlite");
    }

    // 2. PostgreSQL 16 + MinIO CE S3ChunkedV1 (including restart recovery + idempotent replay)
    {
        let fixtures = StorageTestFixtures::load_required();
        let schema = fixtures.fresh_pg_schema();
        let bucket = fixtures.fresh_s3_bucket("l5prg");
        let s3_cfg = fixtures.s3_config(&bucket, S3BucketModePolicy::DetectFromBucket);
        admin_ensure_bucket(&s3_cfg, Some("Enabled"))
            .await
            .expect("ensure S3 bucket");
        let cfg = fixtures.pg_s3_config(sample_installation_id(2), &schema, s3_cfg);

        let (store, runtime) = CanonicalRuntime::open(cfg.clone())
            .await
            .expect("open pg+s3");
        let (scope, ctx, crash_purge_mut, step1_committed, crash_digest) =
            run_purge_and_mint_suite(&store).await;
        runtime
            .shutdown()
            .await
            .expect("shutdown pg+s3 before reopen");

        let (store2, runtime2) = CanonicalRuntime::open(cfg).await.expect("reopen pg+s3");
        let current_epoch = store2
            .read_space(&scope.space_id)
            .await
            .unwrap()
            .active_epoch;
        store2
            .advance_space_lease(
                &support::maintenance_ctx(notarium_core::ports::ServicePurpose::Revocation),
                &scope,
                current_epoch.checked_next().unwrap(),
            )
            .await
            .expect("take over the pending purge");
        let pending_left = store2
            .execute_diagnostic_read_sql_for_test(
                None,
                "SELECT COUNT(*) FROM pending_purges WHERE phase <> 'completed'",
            )
            .await
            .expect("count incomplete pending_purges pg");
        assert_eq!(
            pending_left, 0,
            "PG startup recovery must complete interrupted pending_purges"
        );
        assert!(
            store2
                .read_verified_blob(&scope, crash_digest)
                .await
                .is_err(),
            "PG startup recovery must physically retire crash_digest from S3"
        );
        let replay_after_recovery = store2
            .delete_note(ctx, crash_purge_mut)
            .await
            .expect("idempotent replay of recovered purge on PG+S3");
        assert_eq!(replay_after_recovery.value, step1_committed.value);
        assert_eq!(replay_after_recovery.receipt, step1_committed.receipt);
        runtime2.shutdown().await.expect("shutdown reopened pg+s3");
        fixtures.drop_pg_schema(&schema).await;
    }
}
