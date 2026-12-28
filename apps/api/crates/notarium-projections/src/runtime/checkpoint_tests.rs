mod link_invalidation;
mod postgres_erasure;
mod project_boundaries;
mod retained_schema;
mod sqlite_erasure;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use notarium_canonical::{
    BlobBackendConfig, CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateSpaceSpec,
    PgConnectConfig, PgTransport, SqlBackendConfig, WriterConfig,
    config::default_postgres_backup_budget,
};
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
    classes::DocClass,
    epoch::DataRoot,
    error::{PortError, ValidationReason},
    ids::*,
    model::HistoryScope,
    ports::{
        CallBudget, Cancellation, CommandSeqRange, Committed, CreateNote, DeleteDisposition,
        DeleteNote, MaintenanceContext, Mutation, NoteRevision, NoteWritePort, Preconditions,
        ServiceAuthority, ServicePurpose, SpaceContext, StructuralReadPort,
    },
    receipt::{CausalBasis, CommandIdentity},
};
use serde::Deserialize;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use super::{ProjectionConfig, ProjectorRuntime, apply};
use crate::{
    derived::{DerivedStore, TrustedCheckpoint},
    index::FastIndexBuilder,
    mmap::{BaseIndexHandle, FORMAT_VERSION, IndexIdentity, platform_abi},
};

const GENERATION: u64 = 1;

fn find_checkpoint_file(
    root: &DataRoot,
    generation: ProjectionGeneration,
    space: &SpaceId,
    seq: SpaceSeq,
) -> Option<PathBuf> {
    let dir = root.space_fast_index_dir(generation, space);
    let prefix = format!("fast_index_{}", seq.get());
    std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?;
        let rest = name.strip_prefix(&prefix)?;
        let matches = rest.starts_with('_')
            && rest.ends_with(".mmap")
            && rest.len() == 1 + 32 + 5
            && rest[1..33]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        matches.then(|| entry.path())
    })
}

pub(super) struct Scratch(PathBuf);

impl Scratch {
    pub(super) fn new() -> Self {
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        let dir = tmp.join(format!(
            "notarium-checkpoint-orphan-{}",
            hex::encode(entropy())
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    pub(super) fn root(&self) -> DataRoot {
        DataRoot::new(&self.0)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn entropy() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).unwrap();
    bytes
}

fn budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes(entropy()),
        remaining: Duration::from_secs(15),
        cancellation: Cancellation::default(),
    }
}

fn projection_context() -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Projection),
        budget: budget(),
    }
}

async fn start(
    canonical: &CanonicalStore,
    derived: &DerivedStore,
    root: &DataRoot,
) -> ProjectorRuntime {
    ProjectorRuntime::start_for_test(
        canonical.clone(),
        projection_context(),
        derived.clone(),
        root.clone(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap()
}

async fn owner(canonical: &CanonicalStore) -> SpaceContext {
    let owner = PrincipalId::from_bytes(entropy());
    let created = canonical
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes(entropy()),
            incarnation: HistoryIncarnation::from_bytes(entropy()),
            root_folder_id: FolderId::from_bytes(entropy()),
            slug: format!("checkpoint-{}", hex::encode(entropy())),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner,
        GrantId::from_bytes(entropy()),
        [(
            created.scope.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                project_root: None,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
            },
        )]
        .into(),
        false,
    ));
    SpaceContext::new(auth, created.scope, budget()).unwrap()
}

async fn create(
    canonical: &CanonicalStore,
    ctx: &SpaceContext,
    slug: &str,
    carrier: String,
) -> Committed<NoteRevision> {
    create_with_id(canonical, ctx, NoteId::from_bytes(entropy()), slug, carrier).await
}

async fn create_with_id(
    canonical: &CanonicalStore,
    ctx: &SpaceContext,
    note: NoteId,
    slug: &str,
    carrier: String,
) -> Committed<NoteRevision> {
    canonical
        .create_note(
            ctx.clone(),
            Mutation {
                identity: command_identity(ctx),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note,
                    parent: None,
                    slug: slug.to_owned(),
                    class: DocClass::UserDoc,
                    carrier,
                },
            },
        )
        .await
        .unwrap()
}

fn command_identity(ctx: &SpaceContext) -> CommandIdentity {
    CommandIdentity {
        scope: ctx.scope().clone(),
        actor: ctx.auth().principal().clone(),
        key: CommandKey::from_bytes(entropy()),
        hash: ContentDigest::from_bytes(*blake3::hash(&entropy()).as_bytes()),
    }
}

#[tokio::test]
async fn idle_projection_rebinds_after_unknown_rollback_without_another_write() {
    use notarium_core::error::CommitEffect;

    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, writer) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let ctx = owner(&canonical).await;
    let original = create(&canonical, &ctx, "original", "Original".into()).await;
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let runtime = start(&canonical, &derived, &root).await;
    let engine = runtime.engine();
    engine
        .wait_for_projected(ctx.scope(), original.receipt.seq(), &budget())
        .await
        .unwrap();

    canonical
        .writer_faults()
        .unwrap()
        .rollback_commit_response_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let absent = NoteId::from_bytes(entropy());
    let result = canonical
        .create_note(
            ctx.clone(),
            Mutation {
                identity: command_identity(&ctx),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: absent.clone(),
                    parent: None,
                    slug: "rolled-back".into(),
                    class: DocClass::UserDoc,
                    carrier: "Rolled back".into(),
                },
            },
        )
        .await;
    assert!(
        matches!(result, Err(PortError::Unavailable(f)) if f.effect() == CommitEffect::Unknown)
    );

    // No resubmission, manual admission or follow-up command can wake the worker.
    let cut = engine
        .wait_for_projected(ctx.scope(), SpaceSeq::ZERO, &budget())
        .await
        .unwrap();
    assert_eq!(cut.projected_seq, original.receipt.seq());
    let snapshot = engine
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(snapshot.lookup(&original.value.note).unwrap().is_some());
    assert!(snapshot.lookup(&absent).unwrap().is_none());
    drop(snapshot);
    runtime.shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
}

#[tokio::test]
async fn closing_publication_interrupts_history_verification_behind_a_writer() {
    use notarium_core::{
        ports::{EventBusPort, PageLimit},
        receipt::ChangeCursor,
    };
    use std::{future::poll_fn, pin::pin, task::Poll};

    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, writer) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let ctx = owner(&canonical).await;
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let runtime = start(&canonical, &derived, &root).await;
    let engine = runtime.engine();
    engine
        .wait_for_projected(ctx.scope(), SpaceSeq::ZERO, &budget())
        .await
        .unwrap();

    {
        let fence = canonical.live_visibility_fence();
        let permit = fence.try_read(ctx.scope()).unwrap();
        let projection = projection_context();
        let mut suspend = pin!(canonical.suspend_projection_space(&projection, ctx.scope()));
        let other = HistoryScope {
            space_id: ctx.scope().space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes(entropy()),
        };
        let request = budget();
        let mut wait = pin!(engine.wait_for_projected(&other, SpaceSeq::ZERO, &request));
        let bus = engine.event_bus();
        let mut subscription = bus.subscribe(
            ctx.clone(),
            ChangeCursor {
                scope: ctx.scope().clone(),
                after: SpaceSeq::ZERO,
            },
        );
        let mut snapshot =
            engine.acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()));
        let note = NoteId::from_bytes(entropy());
        let mut backlinks = Box::pin(engine.chat_backlinks_page(
            ctx.clone(),
            &note,
            CausalBasis::Await(Default::default()),
            None,
            PageLimit::new(1).unwrap(),
        ));
        let mut handle = pin!(engine.live_handle_async(ctx.scope(), &request));
        let cut = engine.published_cut(ctx.scope()).unwrap();
        let mut delivery = pin!(engine.finalize_delivery(
            &cut.live,
            &request,
            super::DeliveryAdmission::Current,
            None,
        ));
        poll_fn(|cx| {
            assert!(suspend.as_mut().poll(cx).is_pending());
            assert!(fence.try_read(ctx.scope()).is_err());
            assert!(wait.as_mut().poll(cx).is_pending());
            assert!(subscription.as_mut().poll(cx).is_pending());
            assert!(snapshot.as_mut().poll(cx).is_pending());
            assert!(backlinks.as_mut().poll(cx).is_pending());
            assert!(handle.as_mut().poll(cx).is_pending());
            assert!(delivery.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        engine.close_publication_permanently();
        tokio::time::timeout(Duration::from_secs(1), async {
            for result in [
                wait.await.map(|_| ()),
                subscription.await.map(|_| ()),
                snapshot.await.map(|_| ()),
                backlinks.await.map(|_| ()),
                handle.await.map(|_| ()),
                delivery.await.map(|_| ()),
            ] {
                assert!(
                    matches!(result, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::NotReady)
                );
            }
        })
        .await
        .expect("all admissions must finish before the writer releases the gate");
        drop(permit);
    }
    runtime.shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
}

#[tokio::test]
async fn drained_projection_cannot_acknowledge_a_pre_purge_cut() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, writer) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let ctx = owner(&canonical).await;
    let victim = create(&canonical, &ctx, "victim", "Victim".into()).await;
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let runtime = start(&canonical, &derived, &root).await;
    let engine = runtime.engine();
    engine
        .wait_for_projected(ctx.scope(), victim.receipt.seq(), &budget())
        .await
        .unwrap();
    let mut held = engine.pause_before_catch_up_for_test(ctx.scope()).unwrap();
    // Hold an ordinary catch-up before purge can request a resync.
    create(&canonical, &ctx, "pending", "Pending".into()).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        held.reached_feed_boundary_for_test(),
    )
    .await
    .unwrap()
    .unwrap();
    let purge = canonical
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: command_identity(&ctx),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: victim.value.note,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    assert!(purge.receipt.seq() > victim.receipt.seq());
    canonical
        .drain_projection_owner(
            &MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                budget: budget(),
            },
            ctx.scope(),
        )
        .await
        .unwrap();
    let result = engine
        .wait_for_projected(ctx.scope(), SpaceSeq::ZERO, &budget())
        .await;
    assert!(
        matches!(result, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
        if diagnostic.reason == ValidationReason::NotReady)
    );
    held.resume_for_test().await.unwrap();
    runtime.shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
}

#[tokio::test]
async fn cluster_lens_survives_forced_compaction_and_generation_rotation() {
    use std::{collections::BTreeSet, sync::Arc};

    use notarium_core::{
        ports::{GraphNodeId, GraphQuery, GraphTier, ViewGraphPort},
        query::{FieldFilterAstV1, Predicate},
    };

    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, canonical_runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let ctx = owner(&canonical).await;
    let scope = ctx.scope();
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let [a, b, c, d, f, g] = [1, 2, 3, 4, 6, 7].map(|value| NoteId::from_bytes([value; 16]));
    create_with_id(&canonical, &ctx, b.clone(), "b", format!("[[{c}]]")).await;
    create_with_id(&canonical, &ctx, c.clone(), "c", "C".into()).await;
    create_with_id(&canonical, &ctx, d.clone(), "d", format!("[[{f}]]")).await;
    create_with_id(&canonical, &ctx, f.clone(), "f", "F".into()).await;
    let isolated = create_with_id(&canonical, &ctx, g.clone(), "g", "G".into()).await;
    let stop = Cancellation::default();
    let (stable, second_cluster, latest) = {
        let runtime = start(&canonical, &derived, &root).await;
        let engine = runtime.engine();
        engine
            .wait_for_projected(scope, isolated.receipt.seq(), &budget())
            .await
            .unwrap();
        let previous = engine.published_cut(scope).unwrap();
        let index = engine.open_index(&previous).unwrap();
        let cluster = |id: &NoteId| index.cluster(index.dense_id(id).unwrap()).unwrap();
        let stable = cluster(&b);
        assert_eq!(cluster(&c), stable);
        let second_cluster = cluster(&d);
        assert_eq!(cluster(&f), second_cluster);
        assert_ne!(second_cluster, stable);
        assert_eq!(
            index.cluster(index.dense_id(&g).unwrap()),
            None,
            "isolated degree-0 notes must remain unclustered"
        );
        runtime.shutdown().await.unwrap();

        // Install the adjacency first, then settle at the same sequence. Only
        // the durable memberships and settlement overlay know A joined B and C.
        let added =
            create_with_id(&canonical, &ctx, a.clone(), "a", format!("[[{b}]] [[{c}]]")).await;
        let q = added.receipt.seq();
        let command = apply::command(
            &engine,
            &previous,
            CommandSeqRange::new(q, q).unwrap(),
            &stop,
        )
        .await
        .unwrap();
        let compacted = apply::checkpoint(&engine, &command.cut, false, &stop)
            .await
            .unwrap();
        let index = engine.open_index(&compacted).unwrap();
        let a_dense = index.dense_id(&a).unwrap();
        assert_eq!(index.cluster(a_dense), None);
        let mut settled = apply::checkpoint(&engine, &compacted, true, &stop)
            .await
            .unwrap();
        assert_eq!(
            engine.open_index(&settled).unwrap().cluster(a_dense),
            Some(stable.clone())
        );

        // Count an empty CSR row's reserved capacity against L0. The next
        // ordinary command must discard that delta and checkpoint immediately.
        let delta = &mut Arc::get_mut(&mut settled).unwrap().delta;
        Arc::make_mut(delta).replace_adjacency(
            index.dense_id(&g).unwrap(),
            Some(Vec::with_capacity(
                crate::index::L0_BYTE_LIMIT / size_of::<u32>(),
            )),
            None,
        );
        let added = create(&canonical, &ctx, "e", "E".into()).await;
        let r = added.receipt.seq();
        let forced = apply::command(
            &engine,
            &settled,
            CommandSeqRange::new(r, r).unwrap(),
            &stop,
        )
        .await
        .unwrap();
        assert_eq!(forced.cut.watermark.snapshot_seq, r);
        assert_eq!(forced.cut.watermark.graph_settled_seq, q);
        assert_eq!(
            engine.open_index(&forced.cut).unwrap().cluster(a_dense),
            Some(stable.clone())
        );
        (stable, second_cluster, r)
    };

    // The candidate seeds in NoteId order, so A is now the first dense slot.
    let mut runtime = start(&canonical, &derived, &root).await;
    let engine = runtime.engine();
    engine
        .wait_for_projected(scope, latest, &budget())
        .await
        .unwrap();
    runtime
        .rotate(generation.checked_next().unwrap(), &budget())
        .await
        .unwrap();
    engine
        .wait_for_projected(scope, latest, &budget())
        .await
        .unwrap();
    let lenses = [(stable, vec![a, b, c]), (second_cluster, vec![d, f])];
    let check_lenses = async |engine: &super::ProjectionEngine| {
        let cut = engine.published_cut(scope).unwrap();
        let index = engine.open_index(&cut).unwrap();
        assert_eq!(index.cluster(index.dense_id(&g).unwrap()), None);
        for (id, expected) in &lenses {
            let result = engine
                .query_graph(
                    ctx.clone(),
                    GraphQuery {
                        tier: GraphTier::Lens {
                            cluster: Some(id.clone()),
                            project: None,
                            tags: Vec::new(),
                        },
                        filter: FieldFilterAstV1 {
                            version: 1,
                            predicate: Predicate::All(Vec::new()),
                        },
                        causal: None,
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                result
                    .nodes
                    .into_iter()
                    .map(|node| node.id)
                    .collect::<BTreeSet<_>>(),
                expected.iter().cloned().map(GraphNodeId::Note).collect(),
            );
        }
    };
    check_lenses(&engine).await;
    runtime.shutdown().await.unwrap();
    drop(engine);
    let reopened = ProjectorRuntime::start_sqlite(
        canonical.clone(),
        projection_context(),
        root.clone(),
        generation,
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = reopened.engine();
    engine
        .wait_for_projected(scope, latest, &budget())
        .await
        .unwrap();
    check_lenses(&engine).await;
    reopened.shutdown().await.unwrap();
    canonical_runtime.shutdown().await.unwrap();
}

#[derive(Clone, Copy)]
enum Orphan {
    Unregistered,
    Registered,
    PreviousHistory,
    DamagedHeader,
}

const ORPHANS: [Orphan; 4] = [
    Orphan::Unregistered,
    Orphan::Registered,
    Orphan::PreviousHistory,
    Orphan::DamagedHeader,
];

async fn exercise(
    canonical: &CanonicalStore,
    derived: &DerivedStore,
    root: &DataRoot,
    orphan: Orphan,
) {
    let ctx = owner(canonical).await;
    let scope = ctx.scope();
    let first = create(canonical, &ctx, "first", "# First\n".into()).await;
    let p = first.receipt.seq();
    let generation = derived.generation();

    let original = start(canonical, derived, root).await;
    let engine = original.engine();
    engine
        .wait_for_projected(scope, p, &budget())
        .await
        .unwrap();
    let retained = engine
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(retained.lookup(&first.value.note).unwrap().is_some());
    let published = engine.published_cut(scope).unwrap();
    assert_eq!(published.watermark.snapshot_seq, p);
    let path_p = published.base.path().to_owned();
    original.shutdown().await.unwrap();

    // Commit the usual command and drive the production apply path after the
    // old worker stops, so the following on-disk crash state is deterministic.
    let second = create(
        canonical,
        &ctx,
        "second",
        format!("# Second\n\n[[{}]]\n", first.value.note),
    )
    .await;
    let q = second.receipt.seq();
    let applied = apply::command(
        &engine,
        &published,
        CommandSeqRange::new(q, q).unwrap(),
        &Cancellation::default(),
    )
    .await
    .unwrap();
    assert_eq!(applied.cut.watermark.snapshot_seq, p);
    assert_eq!(applied.cut.watermark.projected_seq, q);
    let tail = derived
        .replay_page(&applied.cut.watermark, p)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!((tail[0].after, tail[0].through), (p, q));

    // The writer has placed Q at its immutable name but never committed the
    // snapshot watermark. The wrong contents distinguish rebuilding from
    // installing an uncommitted file simply because its digest is known.
    let orphan_nonce = "00000000000000000000000000000005";
    let path_q = root.space_fast_index_with_nonce(generation, &scope.space_id, q, orphan_nonce);
    let mut file_scope = scope.clone();
    if matches!(orphan, Orphan::PreviousHistory) {
        file_scope.incarnation = HistoryIncarnation::from_bytes(entropy());
    }
    let (handle, trust) = FastIndexBuilder::default()
        .publish(
            &path_q,
            IndexIdentity {
                generation,
                scope: file_scope,
                seq: q,
            },
        )
        .unwrap();
    let cache = engine.cache_identity.clone();
    if matches!(orphan, Orphan::Registered) {
        derived
            .register_checkpoint(&TrustedCheckpoint {
                space_id: scope.space_id.clone(),
                history_incarnation: scope.incarnation,
                seq: q,
                format_version: u32::from(FORMAT_VERSION),
                platform_abi: trust.abi,
                publication_id: cache.clone(),
                file_nonce: orphan_nonce.to_owned(),
                size_bytes: trust.size,
                digest: ContentDigest::from_bytes(trust.digest),
                graph_seq: q,
            })
            .await
            .unwrap();
    }
    let wrong_digest = trust.digest;
    if matches!(orphan, Orphan::PreviousHistory) {
        handle.register_for_erasure(&engine.pool);
        assert!(
            !BaseIndexHandle::discard_unpublished_name(&path_q, q).unwrap(),
            "a live vnode from another history must retain its name"
        );
    }
    drop(handle);
    if matches!(orphan, Orphan::DamagedHeader) {
        BaseIndexHandle::discard_unleased(&path_q).unwrap();
        std::fs::write(&path_q, b"interrupted checkpoint header").unwrap();
    }
    drop(applied);
    drop(published);
    drop(engine);

    let restarted = start(canonical, derived, root).await;
    let engine = restarted.engine();
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let row = derived.watermarks(&scope.space_id).await.unwrap().unwrap();
            if row.snapshot_seq == q
                && row.graph_settled_seq == q
                && engine
                    .published_cut(scope)
                    .is_ok_and(|cut| cut.base.identity().seq == q)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("quiet checkpoint Q must be installed without another write");
    let registered = derived
        .trusted_checkpoint(scope, q, u32::from(FORMAT_VERSION), &platform_abi(), &cache)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(registered.digest.as_bytes(), &wrong_digest);
    assert_eq!(registered.graph_seq, q);
    assert!(!registered.file_nonce.is_empty());
    let published_q = engine
        .checkpoint_path(generation, &scope.space_id, q, &registered.file_nonce)
        .expect("registered checkpoint must have valid hex file_nonce");
    assert_eq!(
        canonical
            .read_space(&scope.space_id)
            .await
            .unwrap()
            .last_seq,
        q
    );

    let snapshot = engine
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    let source = snapshot.lookup(&second.value.note).unwrap().unwrap();
    let target = snapshot.lookup(&first.value.note).unwrap().unwrap();
    assert_eq!(
        snapshot.outgoing(source).unwrap().collect::<Vec<_>>(),
        [target]
    );
    assert_eq!(
        snapshot.incoming(target).unwrap().collect::<Vec<_>>(),
        [source]
    );
    assert!(path_p.is_file());
    let crash_image =
        matches!(orphan, Orphan::Unregistered).then(|| std::fs::read(&path_p).unwrap());
    drop(retained);
    // Lazy drop offloads nonce-named retired unlink onto spawn_blocking; wait briefly.
    tokio::time::timeout(Duration::from_secs(5), async {
        while path_p.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the last old runtime lease must reclaim P");
    assert!(!path_q.exists(), "orphan file at Q must be swept");
    assert!(published_q.is_file());
    drop(snapshot);
    restarted.shutdown().await.unwrap();
    drop(engine);

    if let Some(bytes) = crash_image {
        // Model a process exiting after durable Q while a reader still held P.
        // Restore that exact writer image without any surviving file leases.
        std::fs::write(&path_p, &bytes).unwrap();
        std::fs::set_permissions(
            &path_p,
            std::fs::metadata(&published_q).unwrap().permissions(),
        )
        .unwrap();
        let neighbor = owner(canonical).await;
        let survivor = create(canonical, &neighbor, "neighbor", "# Neighbor".into()).await;
        let runtime = start(canonical, derived, root).await;
        let engine = runtime.engine();
        engine
            .wait_for_projected(scope, q, &budget())
            .await
            .unwrap();
        assert!(!path_p.exists(), "restart must reclaim the unleased P");
        assert!(published_q.is_file());
        engine
            .wait_for_projected(neighbor.scope(), survivor.receipt.seq(), &budget())
            .await
            .unwrap();
        let held = engine
            .acquire_snapshot(neighbor, CausalBasis::Await(Default::default()))
            .await
            .unwrap();
        runtime.shutdown().await.unwrap();
        drop(engine);

        // Both names still contain the purged note. The truncated named
        // checkpoint retains its complete ownership header.
        assert!(
            bytes
                .windows(first.value.note.as_str().len())
                .any(|chunk| chunk == first.value.note.as_str().as_bytes())
        );
        let abandoned =
            path_p.with_file_name(format!(".fast-index-{}.tmp", hex::encode(entropy())));
        std::fs::write(&path_p, &bytes[..bytes.len() - 1]).unwrap();
        std::fs::write(&abandoned, &bytes).unwrap();
        let purged = canonical
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: command_identity(&ctx),
                    preconditions: Preconditions {
                        revision: Some(first.value.revision),
                        ..Preconditions::default()
                    },
                    input: DeleteNote {
                        note: first.value.note,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let recovered = start(canonical, derived, root).await;
        let cut = recovered
            .engine()
            .wait_for_projected(scope, SpaceSeq::ZERO, &budget())
            .await
            .unwrap();
        assert!(cut.projected_seq >= purged.receipt.seq());
        assert!(
            !path_p.exists(),
            "projector restart after offline purge must reclaim a truncated named checkpoint"
        );
        assert!(
            !abandoned.exists(),
            "projector restart after offline purge must finish its filesystem sweep"
        );
        assert!(held.lookup(&survivor.value.note).unwrap().is_some());
        recovered.shutdown().await.unwrap();
    }
}

async fn exercise_purge_publication(
    canonical: &CanonicalStore,
    derived: &DerivedStore,
    root: &DataRoot,
) {
    let ctx = owner(canonical).await;
    let scope = ctx.scope();
    let first = create(canonical, &ctx, "first", "# First\n".into()).await;
    let p = first.receipt.seq();
    let runtime = start(canonical, derived, root).await;
    let engine = runtime.engine();
    engine
        .wait_for_projected(scope, p, &budget())
        .await
        .unwrap();
    let published = engine.published_cut(scope).unwrap();
    runtime.shutdown().await.unwrap();

    // Drive the ordinary command to durable Q while the runtime is quiet.
    let second = create(canonical, &ctx, "second", "# Second\n".into()).await;
    let q = second.receipt.seq();
    let applied = apply::command(
        &engine,
        &published,
        CommandSeqRange::new(q, q).unwrap(),
        &Cancellation::default(),
    )
    .await
    .unwrap();
    let store = &applied.cut.store;
    assert_eq!(applied.cut.watermark.snapshot_seq, p);
    let generation = store.generation();
    let identity = IndexIdentity {
        generation,
        scope: scope.clone(),
        seq: q,
    };

    // A completed native publication has no SQL writer row yet. Keep the
    // producing lease alive across a real canonical Purge.
    let prepared = FastIndexBuilder::default()
        .prepare(identity.clone())
        .unwrap();
    let (pending, _, nonce) = apply::publish_checkpoint_file(&engine, store, prepared)
        .await
        .unwrap();
    assert!(!nonce.is_empty());
    let path = pending.path().to_owned();
    assert!(path.is_file());
    assert!(pending.open(&engine.pool).is_err());
    assert!(
        store
            .trusted_checkpoint(
                scope,
                q,
                u32::from(FORMAT_VERSION),
                &platform_abi(),
                &engine.cache_identity,
            )
            .await
            .unwrap()
            .is_none()
    );

    // A crash from an older runtime could also have left an unregistered
    // immutable file in the resident generation.
    let orphan = root.space_fast_index_with_nonce(
        generation,
        &scope.space_id,
        SpaceSeq::ZERO,
        "00000000000000000000000000000006",
    );
    drop(
        FastIndexBuilder::default()
            .publish(
                &orphan,
                IndexIdentity {
                    seq: SpaceSeq::ZERO,
                    ..identity.clone()
                },
            )
            .unwrap(),
    );

    let temp = |nonce: u8| path.with_file_name(format!(".fast-index-{nonce:032x}.tmp"));
    let complete = temp(1);
    let partial = temp(2);
    let linked = temp(3);
    let later = temp(4);
    let foreign = temp(5);
    let contents = std::fs::read(published.base.path()).unwrap();
    std::fs::write(&complete, &contents).unwrap();
    std::fs::write(&partial, &contents[..contents.len() - 1]).unwrap();
    std::fs::hard_link(&orphan, &linked).unwrap();
    for (file, identity) in [
        (
            &later,
            IndexIdentity {
                seq: SpaceSeq::MAX,
                ..identity.clone()
            },
        ),
        (
            &foreign,
            IndexIdentity {
                scope: HistoryScope {
                    space_id: SpaceId::from_bytes(entropy()),
                    ..scope.clone()
                },
                ..identity.clone()
            },
        ),
    ] {
        let prepared = FastIndexBuilder::default().prepare(identity).unwrap();
        std::fs::write(file, prepared.bytes()).unwrap();
    }
    #[cfg(unix)]
    let symlink = {
        let link = temp(6);
        std::os::unix::fs::symlink(published.base.path(), &link).unwrap();
        link
    };

    let purged = canonical
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: command_identity(&ctx),
                preconditions: Preconditions {
                    revision: Some(first.value.revision),
                    ..Preconditions::default()
                },
                input: DeleteNote {
                    note: first.value.note,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    assert!(purged.receipt.seq() > q);
    // Restarting the projector reconciles offline purges asynchronously and sweeps
    // pre-purge checkpoints, orphans, and matching staging temps.
    let recovered = start(canonical, derived, root).await;
    let recovered_engine = recovered.engine();
    let recovered_cut = recovered_engine
        .wait_for_projected(scope, SpaceSeq::ZERO, &budget())
        .await
        .unwrap();
    assert!(recovered_cut.projected_seq >= purged.receipt.seq());
    assert!(
        !path.exists(),
        "purge must unlink even a held pending vnode"
    );
    assert!(
        !orphan.exists(),
        "resident purge must sweep matching orphans"
    );
    assert!(!complete.exists(), "purge must sweep a fully written temp");
    assert!(!partial.exists(), "purge must sweep a truncated temp");
    assert!(!linked.exists(), "purge must sweep the orphan's temp link");
    assert!(later.is_file());
    assert!(foreign.is_file());
    #[cfg(unix)]
    assert!(std::fs::symlink_metadata(symlink).unwrap().is_symlink());
    assert!(pending.finish_publication().is_err());

    // The same pre-purge checkpoint cannot materialize at the physical name
    // after async erasure and its durable floor have completed.
    let late = FastIndexBuilder::default().prepare(identity).unwrap();
    let error = apply::publish_checkpoint_file(&recovered_engine, store, late)
        .await
        .unwrap_err();
    assert!(
        matches!(error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::CursorStale)
    );
    assert!(!path.exists());
    assert!(find_checkpoint_file(root, generation, &scope.space_id, q).is_none());
    exercise_late_candidate_publication(&recovered, &ctx, &second.value.note).await;
    drop(recovered_engine);
    recovered.shutdown().await.unwrap();
}

async fn exercise_late_candidate_publication(
    runtime: &ProjectorRuntime,
    ctx: &SpaceContext,
    victim: &NoteId,
) {
    use notarium_core::ports::{ChatPort, PageLimit};
    use std::sync::Arc;

    let engine = runtime.engine();
    let canonical = engine.canonical();
    let scope = ctx.scope();
    let (entry, redaction) = sqlite_erasure::prepare_redaction(canonical, ctx, victim).await;
    engine
        .wait_for_projected(scope, entry, &budget())
        .await
        .unwrap();
    let active = &runtime.descriptor;
    let generation = active.generation.checked_next().unwrap();
    let reservation = crate::derived::GenerationDescriptor {
        generation,
        publication_epoch: active.publication_epoch + 1,
        cut_fingerprint: active.cut_fingerprint,
    };
    assert!(
        runtime
            .control
            .reserve_candidate(Some(active), &reservation)
            .await
            .unwrap()
    );
    let store = engine
        .generation
        .load_full()
        .store
        .related_generation(&engine.cache_root, generation)
        .await
        .unwrap();
    let candidate = Arc::new(super::Generation::new(store));
    engine
        .known_generations
        .write()
        .unwrap()
        .insert(generation, Arc::clone(&candidate));
    let (slot, _) = candidate.ensure_slot_for_scope(scope);
    let store = &candidate.store;
    let seeded = apply::seed(&engine, store, scope, &slot, None, &Cancellation::default())
        .await
        .unwrap();
    let seq = seeded.cut.projected_seq;
    assert!(
        store
            .note_by_id(scope, seq, victim)
            .await
            .unwrap()
            .is_some()
    );
    let prepare = || {
        FastIndexBuilder::default()
            .prepare(seeded.base.identity().clone())
            .unwrap()
    };
    // Keep the candidate at its seed cut while the serving generation catches
    // up. A chat redaction advances delivery but leaves this checkpoint valid.
    let refs = || store.chat_ref_page(scope, victim, None, PageLimit::new(1).unwrap());
    assert_eq!(refs().await.unwrap().len(), 1);
    let redacted = canonical
        .redact_chat_entry(
            ctx.clone(),
            Mutation {
                identity: command_identity(ctx),
                preconditions: Preconditions::default(),
                input: redaction,
            },
        )
        .await
        .unwrap();
    assert!(redacted.receipt.seq() > seq);
    engine
        .wait_for_projected(scope, redacted.receipt.seq(), &budget())
        .await
        .unwrap();
    assert!(refs().await.unwrap().is_empty());
    let (pending, _, _) = apply::publish_checkpoint_file(&engine, store, prepare())
        .await
        .unwrap();
    let late = prepare();
    let mut held = engine.pause_before_catch_up_for_test(scope).unwrap();
    let purged = canonical
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: command_identity(ctx),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: victim.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        held.reached_feed_boundary_for_test(),
    )
    .await
    .unwrap()
    .unwrap();
    // The local checkpoint floor has not moved yet.
    store
        .validate_checkpoint_publication(scope, seq)
        .await
        .unwrap();
    assert!(matches!(
        apply::publish_checkpoint_file(&engine, store, prepare()).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::CursorStale
    ));
    held.resume_for_test().await.unwrap();
    engine
        .wait_for_projected(scope, purged.receipt.seq(), &budget())
        .await
        .unwrap();
    assert!(!pending.path().exists());
    assert!(!seeded.base.path().exists());
    assert!(
        store
            .note_by_id(scope, seq, victim)
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        apply::publish_checkpoint_file(&engine, store, late).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::CursorStale
    ));
    assert!(find_checkpoint_file(&engine.cache_root, generation, &scope.space_id, seq).is_none());
    engine
        .known_generations
        .write()
        .unwrap()
        .remove(&generation);
    assert!(
        runtime
            .control
            .cancel_candidate(&reservation)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn unpublished_checkpoint_replays_and_compacts_on_sqlite() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let derived = DerivedStore::open_sqlite(&root, ProjectionGeneration::new(GENERATION).unwrap())
        .await
        .unwrap();
    for orphan in ORPHANS {
        exercise(&canonical, &derived, &root, orphan).await;
    }
    exercise_purge_publication(&canonical, &derived, &root).await;
    runtime.shutdown().await.unwrap();
}

#[derive(Deserialize)]
struct PgFixture {
    pg_socket_dir_container: PathBuf,
    pg_socket_dir_host: PathBuf,
    pg_port: u16,
    pg_user: String,
    pg_password: String,
    pg_database: String,
}

fn storage_fixture<T: serde::de::DeserializeOwned>() -> T {
    let manifest = std::env::var_os("NOTARIUM_STORAGE_FIXTURES_MANIFEST")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(4)
                .unwrap()
                .join(".artifacts/storage-tests/current.json")
        });
    serde_json::from_slice(
        &std::fs::read(manifest).expect("run through the required storage fixture"),
    )
    .unwrap()
}

async fn postgres_fixture(_root: &DataRoot) -> (CanonicalConfig, sqlx::PgPool, String, String) {
    let fixture: PgFixture = storage_fixture();
    let socket = format!(".s.PGSQL.{}", fixture.pg_port);
    let directory = [
        &fixture.pg_socket_dir_container,
        &fixture.pg_socket_dir_host,
    ]
    .into_iter()
    .find(|directory| directory.join(&socket).exists())
    .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect_with(
            PgConnectOptions::new()
                .socket(directory)
                .port(fixture.pg_port)
                .username(&fixture.pg_user)
                .password(&fixture.pg_password)
                .database(&fixture.pg_database),
        )
        .await
        .unwrap();
    let canonical_schema = format!("test_checkpoint_{}", hex::encode(&entropy()[..6]));
    let prefix = format!("{canonical_schema}_d");
    let config = CanonicalConfig {
        installation_id: InstallationId::from_bytes(entropy()),
        sql: SqlBackendConfig::postgres_default(
            PgConnectConfig {
                transport: PgTransport::UnixSocket {
                    socket_dir: directory.to_path_buf(),
                    port: fixture.pg_port,
                },
                username: fixture.pg_user.clone(),
                password: fixture.pg_password.clone(),
                database: fixture.pg_database.clone(),
            },
            &canonical_schema,
        ),
        blobs: postgres_erasure::s3_blob_backend_for_prefix(&canonical_schema).await,
        writer: WriterConfig::default(),
        snapshot_retention: Duration::from_secs(60),
        default_backup_budget: default_postgres_backup_budget(),
    };
    (config, pool, canonical_schema, prefix)
}

#[tokio::test]
async fn unpublished_checkpoint_replays_and_compacts_on_postgres() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (config, pool, canonical_schema, prefix) = postgres_fixture(&root).await;
    let (canonical, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let derived = DerivedStore::open_postgres(
        pool.clone(),
        &prefix,
        ProjectionGeneration::new(GENERATION).unwrap(),
    )
    .await
    .unwrap();
    for orphan in ORPHANS {
        exercise(&canonical, &derived, &root, orphan).await;
    }
    exercise_purge_publication(&canonical, &derived, &root).await;
    runtime.shutdown().await.unwrap();
    for schema in [
        canonical_schema,
        format!("{prefix}_g1"),
        format!("{prefix}_g2"),
        format!("{prefix}_ctrl"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE"
        )))
        .execute(&pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_late_old_history_worker_cannot_withdraw_the_restored_cut() {
    use std::sync::Arc;

    use notarium_core::{
        ports::{BackupParticipantPort, EventBusPort, SpaceEventKind},
        receipt::ChangeCursor,
    };

    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, canonical_runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let old_context = owner(&canonical).await;
    let old_scope = old_context.scope().clone();
    let retained = create(&canonical, &old_context, "retained", "# Retained".into()).await;
    let cutoff = retained.receipt.seq();
    let derived = DerivedStore::open_sqlite(&root, ProjectionGeneration::new(GENERATION).unwrap())
        .await
        .unwrap();
    let runtime = start(&canonical, &derived, &root).await;
    let engine = runtime.engine();
    engine
        .wait_for_projected(&old_scope, cutoff, &budget())
        .await
        .unwrap();
    let old_slot = Arc::downgrade(&engine.generation.load().slot(&old_scope.space_id).unwrap());
    let mut stream = engine
        .event_bus()
        .subscribe(
            old_context.clone(),
            ChangeCursor {
                scope: old_scope.clone(),
                // Leave the non-empty initial cut pending across restore.
                after: SpaceSeq::ZERO,
            },
        )
        .await
        .unwrap();

    // Hold the old task after it has entered catch-up. The database read
    // takes place after restore even if cancellation has reached the task.
    let mut held = engine.pause_before_catch_up_for_test(&old_scope).unwrap();
    let pending = create(&canonical, &old_context, "pending", "# Pending".into()).await;
    let restored_head = pending.receipt.seq();
    assert!(restored_head > cutoff);
    tokio::time::timeout(
        Duration::from_secs(5),
        held.reached_feed_boundary_for_test(),
    )
    .await
    .unwrap()
    .unwrap();
    let restored = HistoryScope {
        space_id: old_scope.space_id.clone(),
        incarnation: HistoryIncarnation::from_bytes(entropy()),
    };
    canonical
        .restore_cursors(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Restore),
                budget: budget(),
            },
            vec![ChangeCursor {
                scope: restored.clone(),
                after: restored_head,
            }],
        )
        .await
        .unwrap();

    let terminal = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            if matches!(event.kind, SpaceEventKind::ResyncRequired) {
                break event;
            }
        }
    })
    .await
    .expect("restore ends the old subscription while its worker is held");
    assert_eq!(terminal.seq, SpaceSeq::ZERO);
    assert_eq!(terminal.scope, old_scope);
    assert!(stream.next().await.unwrap().is_none());
    // The canonical change can end the stream before the supervisor has
    // detached the old cut. Check the replacement after that handoff.
    {
        let withdrawn = old_slot.upgrade().unwrap();
        tokio::time::timeout(Duration::from_secs(5), withdrawn.history_ended.cancelled())
            .await
            .expect("catalog discovery detaches the previous history");
    }
    engine
        .wait_for_projected(&restored, restored_head, &budget())
        .await
        .unwrap();
    assert!(old_slot.upgrade().unwrap().is_detached());

    held.resume_for_test().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while old_slot.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the stale worker completes against its detached slot");
    let restored_context =
        SpaceContext::new(old_context.auth().clone(), restored.clone(), budget()).unwrap();
    let snapshot = engine
        .acquire_snapshot(restored_context, CausalBasis::Await(Default::default()))
        .await
        .expect("the quiet replacement remains publicly readable after the old worker exits");
    assert_eq!(snapshot.cut().scope, restored);
    assert_eq!(snapshot.cut().projected_seq, restored_head);
    assert!(snapshot.lookup(&retained.value.note).unwrap().is_some());
    assert!(snapshot.lookup(&pending.value.note).unwrap().is_some());
    runtime.shutdown().await.unwrap();
    canonical_runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn rebind_waits_for_a_cut_withdrawn_during_admission() {
    use notarium_core::{
        ports::{EventBusPort, SpaceEventKind},
        receipt::ChangeCursor,
    };

    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, canonical_runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let context = owner(&canonical).await;
    let scope = context.scope();
    let note = create(&canonical, &context, "rebind", "# Rebind".into()).await;
    let seq = note.receipt.seq();
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let mut runtime = start(&canonical, &derived, &root).await;
    let engine = runtime.engine();
    engine
        .wait_for_projected(scope, seq, &budget())
        .await
        .unwrap();
    let mut stream = engine
        .event_bus()
        .subscribe(
            context.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after: seq,
            },
        )
        .await
        .unwrap();

    let next_generation = generation.checked_next().unwrap();
    runtime.rotate(next_generation, &budget()).await.unwrap();
    engine
        .wait_for_projected(scope, seq, &budget())
        .await
        .unwrap();
    let mut admission = engine
        .pause_before_rebind_admission_for_test(scope)
        .unwrap();
    let mut rebind = tokio::spawn(async move { stream.next().await });
    tokio::time::timeout(
        Duration::from_secs(5),
        admission.reached_feed_boundary_for_test(),
    )
    .await
    .expect("rebind holds a verified generation lease before final delivery")
    .unwrap();

    let mut recovery = engine.pause_before_recovery_for_test(scope).unwrap();
    let cut = engine.published_cut(scope).unwrap();
    assert_eq!(cut.cut.generation, next_generation);
    let slot = engine.generation.load().slot(&scope.space_id).unwrap();
    assert!(slot.request_repair(&cut.base));
    tokio::time::timeout(
        Duration::from_secs(5),
        recovery.reached_feed_boundary_for_test(),
    )
    .await
    .expect("the worker withdraws the cut and pauses before rebuilding")
    .unwrap();
    assert!(slot.admitted_cut().is_none());
    admission.resume_for_test().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut rebind)
            .await
            .is_err(),
        "rebind must wait even while the live owner remains available"
    );

    recovery.resume_for_test().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rebind)
        .await
        .expect("the repaired cut completes the rebind")
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(event.kind, SpaceEventKind::ResyncRequired));
    assert_eq!(event.seq, seq);
    let snapshot = engine
        .acquire_snapshot(context, CausalBasis::Await(Default::default()))
        .await
        .expect("the first read after rebind sees the repaired generation");
    assert_eq!(snapshot.cut().generation, next_generation);
    assert_eq!(snapshot.cut().projected_seq, seq);
    assert!(snapshot.lookup(&note.value.note).unwrap().is_some());
    runtime.shutdown().await.unwrap();
    canonical_runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_checkpoint_nonce_is_forgotten_and_rebuilt_and_legacy_name_rejected() {
    assert_eq!(
        crate::mmap::parse_checkpoint_seq("fast_index_17.mmap"),
        None,
        "legacy checkpoint filename without 32-hex nonce must be rejected"
    );
    assert_eq!(
        crate::mmap::parse_checkpoint_seq("fast_index_17_0123456789abcdef0123456789abcdef.mmap"),
        Some(SpaceSeq::new(17).unwrap())
    );

    // Direct negative checks against `mmap::publish` and `BaseIndexHandle::restore`:
    // both must reject nonceless filenames and sequence-mismatched filenames even
    // when bypassing `apply::open_checkpoint`.
    {
        let direct_scratch = Scratch::new();
        let direct_dir = direct_scratch.root().root().join("direct-mmap-checks");
        std::fs::create_dir_all(&direct_dir).unwrap();
        let direct_scope = HistoryScope {
            space_id: SpaceId::from_bytes([0x91; 16]),
            incarnation: HistoryIncarnation::from_bytes([0x92; 16]),
        };
        let direct_gen = ProjectionGeneration::new(GENERATION).unwrap();
        let seq17 = SpaceSeq::new(17).unwrap();
        let identity = IndexIdentity {
            generation: direct_gen,
            scope: direct_scope,
            seq: seq17,
        };
        let make_prepared = || {
            FastIndexBuilder::default()
                .prepare(identity.clone())
                .unwrap()
        };
        for (label, filename) in [
            ("nonceless filename", "fast_index_17.mmap"),
            (
                "mismatched sequence filename",
                "fast_index_18_0123456789abcdef0123456789abcdef.mmap",
            ),
        ] {
            let bad_path = direct_dir.join(filename);
            let prepared = make_prepared();
            let err = crate::mmap::publish(prepared, &bad_path, None, None)
                .expect_err(&format!("mmap::publish must reject {label}"));
            assert!(
                matches!(err, crate::index::IndexError::Untrusted(_)),
                "expected Untrusted from mmap::publish on {label}, got {err:?}"
            );
            let prepared2 = make_prepared();
            std::fs::write(&bad_path, prepared2.bytes()).unwrap();
            let restore_err = BaseIndexHandle::restore(
                &bad_path,
                identity.clone(),
                crate::mmap::TrustedCheckpoint {
                    size: prepared2.bytes().len() as u64,
                    digest: [0u8; 32],
                    abi: platform_abi(),
                },
                None,
            )
            .expect_err(&format!("BaseIndexHandle::restore must reject {label}"));
            assert!(
                matches!(restore_err, crate::index::IndexError::Untrusted(_)),
                "expected Untrusted from BaseIndexHandle::restore on {label}, got {restore_err:?}"
            );
        }
    }

    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, canonical_runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let context = owner(&canonical).await;
    let scope = context.scope();
    let note = create(&canonical, &context, "nonce-heal", "# Nonce Heal".into()).await;
    let seq_p = note.receipt.seq();
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let runtime = start(&canonical, &derived, &root).await;
    let engine = runtime.engine();
    engine
        .wait_for_projected(scope, seq_p, &budget())
        .await
        .unwrap();
    let published = engine.published_cut(scope).unwrap();
    assert_eq!(published.watermark.snapshot_seq, seq_p);
    let cache = engine.cache_identity.clone();
    let checkpoint_p = derived
        .trusted_checkpoint(
            scope,
            seq_p,
            u32::from(FORMAT_VERSION),
            &platform_abi(),
            &cache,
        )
        .await
        .unwrap()
        .expect("checkpoint at P must be registered after initial projection");
    assert_eq!(checkpoint_p.file_nonce.len(), 32);
    runtime.shutdown().await.unwrap();

    // Advance projection to Q > P via `apply::command` while keeping
    // `watermark.snapshot_seq == P < Q == watermark.projected_seq` so the first
    // restart deterministically exercises the `snapshot_seq < projected_seq`
    // recovery path (forgetting corrupt checkpoint P and rebuilding at Q).
    let note2 = create(
        &canonical,
        &context,
        "nonce-heal-q",
        "# Nonce Heal Q".into(),
    )
    .await;
    let seq_q = note2.receipt.seq();
    assert!(seq_q > seq_p);
    let applied = apply::command(
        &engine,
        &published,
        CommandSeqRange::new(seq_q, seq_q).unwrap(),
        &Cancellation::default(),
    )
    .await
    .unwrap();
    assert_eq!(applied.cut.watermark.snapshot_seq, seq_p);
    assert_eq!(applied.cut.watermark.projected_seq, seq_q);
    drop(applied);
    drop(published);
    drop(engine);

    let mut current = checkpoint_p;
    for (idx, bad_nonce) in [
        "",
        "short",
        "GGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGG",
        "0123456789ABCDEF0123456789ABCDEF",
    ]
    .into_iter()
    .enumerate()
    {
        derived.forget_checkpoint(&current).await.unwrap();
        let mut corrupt = current.clone();
        corrupt.file_nonce = bad_nonce.to_owned();
        derived.register_checkpoint(&corrupt).await.unwrap();

        let restarted = start(&canonical, &derived, &root).await;
        let engine = restarted.engine();
        engine
            .wait_for_projected(scope, seq_q, &budget())
            .await
            .unwrap();
        let rebuilt = derived
            .trusted_checkpoint(
                scope,
                seq_q,
                u32::from(FORMAT_VERSION),
                &platform_abi(),
                &cache,
            )
            .await
            .unwrap()
            .expect(
                "restarted projection must forget corrupt nonce and register a fresh checkpoint",
            );
        assert_eq!(
            rebuilt.seq, seq_q,
            "rebuilt checkpoint must be registered at projected_seq Q"
        );
        assert_eq!(
            rebuilt.file_nonce.len(),
            32,
            "rebuilt checkpoint must have a valid 32-hex nonce (was {bad_nonce:?})"
        );
        assert!(
            rebuilt
                .file_nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "rebuilt checkpoint nonce must be lowercase hex: {:?}",
            rebuilt.file_nonce
        );
        if idx == 0 {
            assert!(
                derived
                    .trusted_checkpoint(
                        scope,
                        seq_p,
                        u32::from(FORMAT_VERSION),
                        &platform_abi(),
                        &cache,
                    )
                    .await
                    .unwrap()
                    .is_none(),
                "corrupt checkpoint at P (snapshot_seq < projected_seq) must be forgotten after rebuild"
            );
        }
        let expected_path = root
            .space_fast_index_dir(generation, &scope.space_id)
            .join(format!(
                "fast_index_{}_{}.mmap",
                seq_q.get(),
                rebuilt.file_nonce
            ));
        assert!(
            expected_path.exists(),
            "rebuilt checkpoint file at exact rebuilt.file_nonce must exist: {expected_path:?}"
        );
        let snapshot = engine
            .acquire_snapshot(context.clone(), CausalBasis::Await(Default::default()))
            .await
            .unwrap();
        assert!(snapshot.lookup(&note.value.note).unwrap().is_some());
        assert!(snapshot.lookup(&note2.value.note).unwrap().is_some());
        restarted.shutdown().await.unwrap();
        current = rebuilt;
    }

    // Legacy non-v1 ClusterId must be rejected by `DerivedStore::apply`.
    let legacy_cluster = ClusterId::parse("abcdefghijkl").unwrap();
    let wm = derived.watermarks(&scope.space_id).await.unwrap().unwrap();
    let legacy_err = derived
        .apply(&crate::derived::SpaceApply {
            expected: Some(wm.projected_seq),
            watermark: wm.clone(),
            mutations: vec![crate::derived::DerivedMutation::UpsertCluster(
                crate::derived::ProjectedCluster {
                    space_id: scope.space_id.clone(),
                    cluster_id: legacy_cluster,
                    member_count: 1,
                    anchor_note_id: note.value.note.clone(),
                    members_roaring: Vec::new(),
                    inter_edges_msgpack: Vec::new(),
                    updated_seq: wm.graph_settled_seq,
                },
            )],
        })
        .await
        .expect_err("DerivedStore::apply must reject legacy non-v1 ClusterId");
    assert!(
        matches!(
            legacy_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidId
        ),
        "expected InvalidId for legacy ClusterId in DerivedStore::apply, got {legacy_err:?}"
    );

    canonical_runtime.shutdown().await.unwrap();
}
