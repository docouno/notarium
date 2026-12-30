use super::*;
use crate::{CanonicalConfig, CanonicalRuntime, domain::common::CommandDeadline};
use notarium_core::{
    epoch::DataRoot,
    ids::{InstallationId, RequestId},
    ports::Cancellation,
};
use std::sync::mpsc;
use tokio::sync::oneshot;

async fn fixture() -> (
    CanonicalStore,
    CanonicalRuntime,
    SqliteFastReadPool,
    PathBuf,
) {
    let mut id = [0; 16];
    getrandom::fill(&mut id).unwrap();
    let path = std::env::temp_dir().join(format!("notarium-native-read-{}", hex::encode(id)));
    std::fs::create_dir_all(&path).unwrap();
    let config =
        CanonicalConfig::local_default(InstallationId::from_bytes(id), DataRoot::new(&path));
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let pool = SqliteFastReadPool::new(
        path.join("v1/canonical.sqlite"),
        vec![rusqlite::Connection::open_in_memory().unwrap()],
    );
    (store, runtime, pool, path)
}

fn budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes([71; 16]),
        cancellation: Cancellation::default(),
        remaining: Duration::from_secs(10),
    }
}

#[tokio::test]
async fn edit_preparation_restarts_one_expired_snapshot_within_the_original_budget() {
    let budget = budget();
    let deadline = CommandDeadline::start(&budget, "edit_note");
    let attempts = std::cell::Cell::new(0);
    let (store, runtime, pool, path) = fixture().await;
    let wal = store.inner.wal_coord.get().unwrap();
    let result = deadline.prepare_read(&budget, || async {
        attempts.set(attempts.get() + 1);
        let mut current = budget.clone();
        current.remaining = deadline.remaining(&budget)?;
        let expire = attempts.get() == 1;
        pool.with_read_conn(wal, Some(&current), move |conn| {
            if expire {
                // This read runs until the ordinary SQLite VM progress deadline.
                conn.query_row("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n) SELECT sum(i) FROM n", [], |row| row.get::<_, i64>(0))
            } else {
                conn.query_row("SELECT 17", [], |row| row.get::<_, i64>(0))
            }
            .map_err(|err| map_interrupt_or_internal(err, "edit_preparation_read"))
        })
        .await
    })
    .await;
    assert_eq!(result.unwrap(), 17);
    assert_eq!(attempts.get(), 2);
    assert_eq!(wal.telemetry().timed_out_reads, 1);
    assert_eq!(wal.telemetry().active_readers, 0);
    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn edit_preparation_preserves_terminal_errors_and_limits_attempts() {
    for mode in ["repeated_timeout", "domain_error", "cancelled", "expired"] {
        let mut budget = budget();
        if mode == "expired" {
            budget.remaining = Duration::ZERO;
        }
        let deadline = CommandDeadline::start(&budget, "edit_note");
        let attempts = std::cell::Cell::new(0);
        let result: Result<(), _> = deadline
            .prepare_read(&budget, || async {
                attempts.set(attempts.get() + 1);
                if mode == "domain_error" {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if mode == "cancelled" {
                    budget.cancellation.cancel();
                }
                Err(deadline_not_committed(
                    "test_read_timeout",
                    "snapshot expired",
                ))
            })
            .await;
        match mode {
            "repeated_timeout" => {
                assert!(matches!(result, Err(PortError::DeadlineExceeded(_))));
                assert_eq!(attempts.get(), 2);
            }
            "domain_error" => {
                assert!(matches!(
                    result,
                    Err(PortError::Domain(DomainError::ResourceNotFound))
                ));
                assert_eq!(attempts.get(), 1);
            }
            "cancelled" => {
                assert!(matches!(result, Err(PortError::Cancelled(_))));
                assert_eq!(attempts.get(), 1);
            }
            "expired" => {
                assert!(matches!(result, Err(PortError::DeadlineExceeded(_))));
                assert_eq!(attempts.get(), 0);
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn cancelled_post_cannot_interrupt_the_next_checkout() {
    let (store, runtime, pool, path) = fixture().await;
    let wal = store.inner.wal_coord.get().unwrap();
    let first_budget = budget();
    let next_budget = budget();
    let (entered_post, post_started) = oneshot::channel();
    let (end_post, await_end_post) = mpsc::channel();
    let (entered_next_vm, next_vm_started) = oneshot::channel();
    let (resume_vm, await_resume_vm) = mpsc::channel();

    let first = pool.with_read_conn_and_post(
        wal,
        Some(&first_budget),
        |_| Ok(()),
        move |_| {
            entered_post.send(()).unwrap();
            await_end_post.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        },
    );
    let next = async {
        post_started.await.unwrap();
        assert_eq!(wal.telemetry().active_readers, 0);
        let result = pool
            .with_read_conn(wal, Some(&next_budget), move |conn| {
                let mut entered_next_vm = Some(entered_next_vm);
                conn.progress_handler(
                    1,
                    Some(move || {
                        if let Some(sender) = entered_next_vm.take() {
                            sender.send(()).unwrap();
                            await_resume_vm
                                .recv_timeout(Duration::from_secs(5))
                                .unwrap();
                        }
                        false
                    }),
                )
                .unwrap();
                conn.query_row("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 32) SELECT sum(i) FROM n", [], |row| {
                    row.get::<_, i64>(0)
                })
                .map_err(|err| map_interrupt_or_internal(err, "next_checkout"))
            })
            .await;
        end_post.send(()).unwrap();
        result
    };
    let cancel = async {
        next_vm_started.await.unwrap();
        first_budget.cancellation.cancel();
    };
    let release_next_vm = async {
        let (result, ()) = tokio::join!(first, cancel);
        assert!(matches!(result, Err(PortError::Cancelled(_))));
        resume_vm.send(()).unwrap();
    };
    let ((), result) = tokio::join!(release_next_vm, next);
    assert_eq!(result.unwrap(), 528);

    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn worker_queue_and_post_use_the_caller_deadline() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    rt.block_on(async {
        let (store, runtime, pool, path) = fixture().await;
        let wal = store.inner.wal_coord.get().unwrap();
        let budget = budget();
        let pause = wal.read_deadline() + Duration::from_millis(25);
        let (queued, ready) = oneshot::channel();
        let (unblock_worker, resume_worker) = mpsc::channel();
        let occupied = tokio::task::spawn_blocking(move || {
            queued.send(()).unwrap();
            resume_worker.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        ready.await.unwrap();

        let (post_entered, in_post) = oneshot::channel();
        let (finish_post, resume_post) = mpsc::channel();
        let read = pool.with_read_conn_and_post(
            wal,
            Some(&budget),
            |conn| {
                conn.query_row("SELECT 17", [], |row| row.get::<_, i64>(0))
                    .map_err(|err| map_interrupt_or_internal(err, "queued_read"))
            },
            move |val| {
                post_entered.send(()).unwrap();
                resume_post.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(val)
            },
        );
        let drive = async {
            tokio::time::sleep(pause).await;
            unblock_worker.send(()).unwrap();
            in_post.await.unwrap();
            assert_eq!(wal.telemetry().active_readers, 0);
            tokio::time::sleep(pause).await;
            finish_post.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(read, drive);
        assert_eq!(result.unwrap(), 17);
        occupied.await.unwrap();

        let mut short_budget = budget.clone();
        short_budget.remaining = pause;
        let (post_entered, in_post) = oneshot::channel();
        let (finish_post, resume_post) = mpsc::channel();
        let read = pool.with_read_conn_and_post(
            wal,
            Some(&short_budget),
            |_| Ok(()),
            move |_| {
                post_entered.send(()).unwrap();
                resume_post.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            },
        );
        let (result, ()) = tokio::join!(read, async { in_post.await.unwrap() });
        assert!(matches!(result, Err(PortError::DeadlineExceeded(_))));
        assert_eq!(wal.telemetry().active_readers, 0);
        finish_post.send(()).unwrap();

        // A live snapshot still expires while the SQL body owns it.
        let (started, in_sql) = oneshot::channel();
        let (release_sql, finish_sql) = mpsc::channel();
        let read = pool.with_read_conn(wal, Some(&budget), move |conn| {
            conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap();
            started.send(()).unwrap();
            finish_sql.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        });
        let bounded = async {
            in_sql.await.unwrap();
            tokio::time::sleep(pause).await;
        };
        let (result, ()) = tokio::join!(read, bounded);
        assert!(matches!(result, Err(PortError::DeadlineExceeded(_))));
        release_sql.send(()).unwrap();
        pool.with_read_conn(wal, Some(&budget), |_| Ok(()))
            .await
            .unwrap();

        runtime.shutdown().await.unwrap();
        std::fs::remove_dir_all(path).unwrap();
    });
}

#[test]
fn native_sqlite_checkout_finishes_before_owner_handoff() {
    use tokio::runtime::Builder;

    let owner = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let client = Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (store, runtime, _, path) = owner.block_on(fixture());
    let SqlDriverState::Sqlite { fast_read_pool, .. } = &store.inner.sql else {
        unreachable!()
    };
    let wal = store.inner.wal_coord.get().unwrap();
    let (occupied, ready) = mpsc::channel();
    let (resume_client, blocked_client) = mpsc::channel();
    let client_worker = client.spawn_blocking(move || {
        occupied.send(()).unwrap();
        let _ = blocked_client.recv_timeout(Duration::from_secs(10));
    });
    ready.recv_timeout(Duration::from_secs(2)).unwrap();

    let (started, reading) = mpsc::channel();
    let (finish, finish_read) = mpsc::channel();
    let mut read = Box::pin(fast_read_pool.with_read_conn(wal, None, move |conn| {
        let count = conn
            .query_row("SELECT count(*) FROM schema_meta", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        started.send(count).unwrap();
        let _ = finish_read.recv_timeout(Duration::from_secs(5));
        Ok(count)
    }));
    client.block_on(async {
        tokio::select! {
            biased;
            result = &mut read => panic!("read returned before release: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
    });
    assert_eq!(
        reading
            .recv_timeout(Duration::from_secs(2))
            .expect("a native checkout must progress on the storage executor"),
        1
    );
    let stopping = owner.spawn(runtime.shutdown());
    owner.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !fast_read_pool.sem.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown must close native admission");
    });
    assert!(!stopping.is_finished());
    assert!(
        owner
            .block_on(CanonicalRuntime::open(store.inner.config.clone()))
            .is_err()
    );
    finish.send(()).unwrap();
    owner.block_on(stopping).unwrap().unwrap();
    assert_eq!(wal.telemetry().active_readers, 0);
    assert!(matches!(
        client.block_on(read),
        Ok(1) | Err(PortError::DeadlineExceeded(_))
    ));
    resume_client.send(()).unwrap();
    client.block_on(client_worker).unwrap();

    let (_next, runtime) = owner
        .block_on(CanonicalRuntime::open(store.inner.config.clone()))
        .unwrap();
    assert!(matches!(
        owner.block_on(fast_read_pool.with_read_conn(wal, None, |_| Ok(()))),
        Err(PortError::Unavailable(_))
    ));
    owner.block_on(runtime.shutdown()).unwrap();
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn native_sqlite_shutdown_releases_waiters_without_a_checkout() {
    let (store, runtime, _, path) = fixture().await;
    let SqlDriverState::Sqlite { fast_read_pool, .. } = &store.inner.sql else {
        unreachable!()
    };
    let wal = store.inner.wal_coord.get().unwrap();
    let reserved = fast_read_pool.hold_idle_slots();
    let mut read = Box::pin(fast_read_pool.with_read_conn(wal, None, |_| Ok(())));
    tokio::select! {
        biased;
        result = &mut read => panic!("read returned before checkout: {result:?}"),
        () = tokio::task::yield_now() => {}
    }
    assert_eq!(wal.telemetry().active_readers, 1);
    tokio::time::timeout(Duration::from_secs(2), runtime.shutdown())
        .await
        .expect("a parked client does not own a SQLite connection")
        .unwrap();
    drop(reserved);
    assert!(matches!(read.await, Err(PortError::Unavailable(_))));
    assert_eq!(wal.telemetry().active_readers, 0);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_thread_fast_read_interrupt_cancels_slow_query() {
    let (store, runtime, _, path) = fixture().await;
    let cancel = Cancellation::default();
    let budget = CallBudget {
        request: RequestId::from_bytes([0x88; 16]),
        cancellation: cancel.clone(),
        remaining: Duration::from_secs(10),
    };
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let inner = Arc::clone(&store.inner);
    let reader = tokio::spawn(async move {
        let SqlDriverState::Sqlite { fast_read_pool, .. } = &inner.sql else {
            unreachable!()
        };
        let wal = inner.wal_coord.get().unwrap();
        fast_read_pool
            .with_read_conn(wal, Some(&budget), move |conn| {
                let _ = started_tx.send(());
                // Heavy recursive SQL query that runs until sqlite3_interrupt triggers.
                let mut stmt = conn
                    .prepare("WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n < 50000000) SELECT count(*) FROM r")
                    .map_err(|e| internal_not_committed("prep", e.to_string()))?;
                let _: i64 = stmt
                    .query_row([], |r| r.get(0))
                    .map_err(|e| map_interrupt_or_internal(e, "slow_query"))?;
                Ok(())
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .expect("query started on blocking pool")
        .unwrap();
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(2), reader)
        .await
        .expect("multi-thread SqliteFastReadPool must interrupt query promptly")
        .unwrap();
    assert!(
        matches!(outcome, Err(PortError::Cancelled(_))),
        "cancelled fast read must return PortError::Cancelled, got {outcome:?}"
    );
    let wal = store.inner.wal_coord.get().unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while wal.telemetry().active_readers != 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        wal.telemetry().active_readers,
        0,
        "interrupted blocking reader must release its WAL reader gate promptly"
    );
    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn small_note_eager_cas_read_after_checkout_release_respects_shutdown_without_taint() {
    use crate::CreateSpaceSpec;
    use notarium_core::{
        auth::{ChatAudience, EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman},
        ids::{AgentRunId, CommandKey, GrantId, SpaceSeq},
        ports::{CreateNote, Mutation, NoteWritePort, Preconditions},
        receipt::CommandIdentity,
    };

    let (store, runtime, _, path) = fixture().await;
    let owner = PrincipalId::from_bytes([0xA1; 16]);
    let primary_space_id = SpaceId::from_bytes([0xA2; 16]);
    let primary_scope = store
        .create_space(CreateSpaceSpec {
            space_id: primary_space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([0xA2; 16]),
            root_folder_id: FolderId::from_bytes([0xA2; 16]),
            slug: "eager-cas-primary".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let foreign_space_id = SpaceId::from_bytes([0xA3; 16]);
    let foreign_root = FolderId::from_bytes([0xA3; 16]);
    let foreign_scope = store
        .create_space(CreateSpaceSpec {
            space_id: foreign_space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([0xA3; 16]),
            root_folder_id: foreign_root.clone(),
            slug: "eager-cas-foreign".to_owned(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let full_grants = BTreeMap::from([
        (
            primary_space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
        (
            foreign_space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
    ]);
    let human = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([0xA4; 16]),
        full_grants.clone(),
        true,
    ));
    let note_id = NoteId::from_bytes([0xA5; 16]);
    let small_carrier = "---\ntitle: Small Eager Note\n---\n# Small Eager Note\nhello\n";
    assert!(small_carrier.len() <= 64 * 1024);
    store
        .create_note(
            SpaceContext::new(human.clone(), foreign_scope.clone(), budget()).unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: foreign_scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0xA6; 16]),
                    hash: ContentDigest::from_bytes([0xA6; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: note_id.clone(),
                    class: DocClass::UserDoc,
                    parent: Some(foreign_root),
                    slug: "small-eager-note".to_owned(),
                    carrier: small_carrier.to_owned(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    // Baseline: an agent run pinned to `primary_space_id` reading `foreign_space_id`
    // commits non-zero external-space taint on a normal fast-path `get_note`.
    let baseline_auth = human
        .for_agent_run(
            AgentRunId::from_bytes([0xA7; 16]),
            primary_scope.space_id.clone(),
            ChatAudience::Personal,
            full_grants.clone(),
        )
        .unwrap();
    let baseline_ctx =
        SpaceContext::new(baseline_auth.clone(), foreign_scope.clone(), budget()).unwrap();
    let baseline_snap = store
        .get_note(
            baseline_ctx,
            GetNote {
                note: note_id.clone(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(baseline_snap.byte_size as usize, small_carrier.len());
    assert_ne!(
        baseline_auth.taint().bits(),
        0,
        "baseline foreign get_note must commit external taint"
    );

    // Pause a second `<= 64 KiB` fast-path `get_note` strictly AFTER `drop(checkout)`
    // and BEFORE eager `FastLocalBlobReadPlan::read_verified_or_not_found()`.
    let SqlDriverState::Sqlite { fast_read_pool, .. } = &store.inner.sql else {
        unreachable!()
    };
    let (paused_tx, paused_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    fast_read_pool.set_after_checkout_release_hook(move || {
        paused_tx.send(()).unwrap();
        let _ = resume_rx.recv_timeout(Duration::from_secs(5));
    });

    let shutdown_auth = human
        .for_agent_run(
            AgentRunId::from_bytes([0xA8; 16]),
            primary_scope.space_id.clone(),
            ChatAudience::Personal,
            full_grants,
        )
        .unwrap();
    let shutdown_ctx =
        SpaceContext::new(shutdown_auth.clone(), foreign_scope.clone(), budget()).unwrap();
    let store_reader = store.clone();
    let note_reader = note_id.clone();
    let reader = tokio::spawn(async move {
        store_reader
            .get_note(
                shutdown_ctx,
                GetNote {
                    note: note_reader,
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
    });

    paused_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("get_note must reach post-checkout hook before eager CAS read");

    // Because `checkout` was already released, `runtime.shutdown()` must finish
    // cleanly without waiting on the paused eager CAS reader, while flipping the
    // local CAS shutdown gate.
    tokio::time::timeout(Duration::from_secs(2), runtime.shutdown())
        .await
        .expect("runtime.shutdown() must not block after fast-read checkout release")
        .unwrap();

    resume_tx.send(()).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), reader)
        .await
        .expect("resumed eager CAS reader must terminate promptly")
        .unwrap();
    let expected = unavailable_retryable(
        "local_cas_shutting_down",
        "canonical storage is shutting down",
        Duration::from_millis(50),
    );
    assert_eq!(
        outcome.unwrap_err(),
        expected,
        "eager CAS read after shutdown must fail with local_cas_shutting_down"
    );
    assert_eq!(
        shutdown_auth.taint().bits(),
        0,
        "transient local_cas_shutting_down failure must not commit external taint"
    );
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marking_a_project_between_checkout_and_delivery_revokes_the_parent_reader() {
    use crate::{CreateFolderSpec, CreateSpaceSpec};
    use notarium_core::{
        auth::{EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman},
        ids::{CommandKey, GrantId},
        ports::{CreateNote, MarkProject, Mutation, NoteWritePort, Preconditions, RenameNote},
        receipt::CommandIdentity,
    };

    let (store, runtime, _, path) = fixture().await;
    let owner = PrincipalId::from_bytes([1; 16]);
    let record = store
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes([1; 16]),
            incarnation: HistoryIncarnation::from_bytes([1; 16]),
            root_folder_id: FolderId::from_bytes([1; 16]),
            slug: "demo".into(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let folder = |id, parent, slug: &str, is_project: bool| CreateFolderSpec {
        scope: record.scope.clone(),
        active_epoch: record.active_epoch,
        folder_id: FolderId::from_bytes([id; 16]),
        parent,
        slug: slug.into(),
        display_name: slug.into(),
        is_project,
        project_slug: is_project.then(|| slug.to_lowercase()),
        actor: owner.clone(),
        timestamp: None,
    };
    let (team, _, _) = store
        .create_folder(folder(2, None, "Team", true))
        .await
        .unwrap();
    let (docs, base, _) = store
        .create_folder(folder(3, Some(team.folder_id.clone()), "Docs", false))
        .await
        .unwrap();

    let grant = SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let human = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([1; 16]),
            BTreeMap::from([(record.scope.space_id.clone(), grant)]),
            true,
        )
        .with_human_management(true),
    );
    let context = |auth| SpaceContext::new(auth, record.scope.clone(), budget()).unwrap();
    let identity = |id| CommandIdentity {
        scope: record.scope.clone(),
        actor: owner.clone(),
        key: CommandKey::from_bytes([id; 16]),
        hash: ContentDigest::from_bytes([id; 32]),
    };
    let note = NoteId::from_bytes([2; 16]);
    let created = store
        .create_note(
            context(human.clone()),
            Mutation {
                identity: identity(1),
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: note.clone(),
                    parent: Some(docs.folder_id.clone()),
                    slug: "api".into(),
                    class: DocClass::UserDoc,
                    carrier: "# API\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let request = GetNote {
        note,
        revision: None,
        causal: CausalBasis::Await(Default::default()),
    };
    let parent = context(human.restrict_to_project(&team).unwrap());
    let before = store
        .get_note(parent.clone(), request.clone())
        .await
        .unwrap();
    assert_eq!(before.provenance.unwrap().path, "Team/Docs/api.md");

    // Release the database snapshot, then change the boundary before the
    // reader can deliver the body it already has a CAS read plan for.
    let SqlDriverState::Sqlite { fast_read_pool, .. } = &store.inner.sql else {
        unreachable!()
    };
    let (paused_tx, paused_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    fast_read_pool.set_after_checkout_release_hook(move || {
        paused_tx.send(()).unwrap();
        resume_rx.recv_timeout(Duration::from_secs(8)).unwrap();
    });
    let pending = {
        let store = store.clone();
        let request = request.clone();
        tokio::spawn(async move { store.get_note(parent, request).await })
    };
    tokio::time::timeout(Duration::from_secs(5), paused_rx)
        .await
        .unwrap()
        .unwrap();
    store
        .mark_project(
            context(human.clone()),
            Mutation {
                identity: identity(2),
                preconditions: Preconditions {
                    revision: Some(base),
                    ..Default::default()
                },
                input: MarkProject {
                    folder: docs.folder_id.clone(),
                    project_slug: "team-docs".into(),
                    display_name: None,
                },
            },
        )
        .await
        .unwrap();
    resume_tx.send(()).unwrap();
    assert!(matches!(
        pending.await.unwrap(),
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    for revision in [None, Some(created.value.revision.clone())] {
        let now = store
            .get_note(
                context(human.restrict_to_project(&docs).unwrap()),
                GetNote {
                    revision,
                    ..request.clone()
                },
            )
            .await
            .unwrap();
        assert_eq!(now.document.revision(), &created.value.revision);
        let provenance = now.provenance.unwrap();
        assert_eq!(provenance.path, "Docs/api.md");
        assert_eq!(provenance.project.as_ref(), Some(&docs.folder_id));
    }
    // Once superseded, the same revision requires both its original Team
    // grant and its current Docs grant, and carries its original provenance.
    store
        .rename_note(
            context(human.clone()),
            Mutation {
                identity: identity(3),
                preconditions: Preconditions {
                    revision: Some(created.value.revision.clone()),
                    ..Default::default()
                },
                input: RenameNote {
                    note: request.note.clone(),
                    slug: "revised".into(),
                    title: None,
                    plan: None,
                },
            },
        )
        .await
        .unwrap();
    let historical = GetNote {
        revision: Some(created.value.revision),
        ..request
    };
    for pin in [&team, &docs] {
        let reader = context(human.restrict_to_project(pin).unwrap());
        assert!(matches!(
            store.get_note(reader, historical.clone()).await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
    }
    let old = store.get_note(context(human), historical).await.unwrap();
    let provenance = old.provenance.unwrap();
    assert_eq!(provenance.path, "Team/Docs/api.md");
    assert_eq!(provenance.project.as_ref(), Some(&team.folder_id));
    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(path).unwrap();
}
