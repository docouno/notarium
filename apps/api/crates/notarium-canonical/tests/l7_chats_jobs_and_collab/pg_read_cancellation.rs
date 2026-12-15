use super::*;
use notarium_canonical::SqlBackendConfig;
use notarium_core::error::CommitEffect;
use sqlx::Connection;

async fn waiting_reader_pid(
    observer: &mut sqlx::PgConnection,
    blocker: i32,
    previous: Option<i32>,
) -> i32 {
    loop {
        if let Some(pid) = sqlx::query_scalar::<_, i32>(
            "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) AND pid IS DISTINCT FROM $2::int",
        )
        .bind(blocker)
        .bind(previous)
        .fetch_optional(&mut *observer)
        .await
        .unwrap()
        {
            return pid;
        }
        tokio::task::yield_now().await;
    }
}

async fn assert_session_closed(observer: &mut sqlx::PgConnection, pid: i32) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid=$1)")
                    .bind(pid)
                    .fetch_one(&mut *observer)
                    .await
                    .unwrap();
            if !exists {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the cancelled connection must leave the pool");
}

async fn seed_personal_chat(
    store: &CanonicalStore,
    seed: u8,
) -> (HistoryScope, PrincipalId, ChatThreadId) {
    let owner = sample_principal_id(seed);
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(seed),
            incarnation: sample_incarnation(seed),
            root_folder_id: sample_folder_id(seed),
            slug: "read-cancellation".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let thread = sample_thread_id(seed);
    store
        .create_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    title: "Cancellable read".into(),
                    project_folder: None,
                },
            ),
        )
        .await
        .unwrap();
    (scope, owner, thread)
}

fn human_append(
    scope: &HistoryScope,
    owner: &PrincipalId,
    thread: ChatThreadId,
    body: String,
) -> Mutation<AppendChat> {
    next_mutation(
        scope,
        owner,
        AppendChat {
            thread,
            parent: ThreadEntrySeq::ZERO,
            kind: ChatEntryKind::Human,
            body: ChatInputBody::Text(body),
            referenced_notes: vec![],
            tainted: false,
            tool_calls: vec![],
            compacts_through: None,
            egress_delta: None,
            interruption: None,
            proposed_diff: None,
            proposed_effect: None,
        },
    )
}

#[tokio::test]
async fn fast_pg_chat_read_releases_slots_on_cancel_drop_and_shutdown() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut cfg = fixtures
        .open_pg_s3_config(sample_installation_id(97), &schema)
        .await;
    let SqlBackendConfig::Postgres { pool_size, .. } = &mut cfg.sql else {
        unreachable!()
    };
    *pool_size = 1;
    let (store, runtime) = CanonicalRuntime::open(cfg.clone()).await.unwrap();
    let (scope, owner, thread) = seed_personal_chat(&store, 97).await;
    let ctx = || owner_ctx(&scope, owner.clone());
    let leaf = store
        .append_chat(
            ctx(),
            human_append(&scope, &owner, thread.clone(), "one".into()),
        )
        .await
        .unwrap()
        .value
        .seq;
    let request = ChatRead {
        thread,
        leaf,
        before: None,
        after: None,
        max_entries: PageLimit::new(1).unwrap(),
    };
    let mut blocker = fixtures.open_raw_pg().await;
    let mut observer = fixtures.open_raw_pg().await;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut blocker)
        .await
        .unwrap();
    for drop_caller in [false, true] {
        let mut lock = blocker.begin().await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE {schema}.chat_entries IN ACCESS EXCLUSIVE MODE"
        )))
        .execute(&mut *lock)
        .await
        .unwrap();
        let active = ctx();
        let cancel = active.budget.cancellation.clone();
        let mut read = store.read_chat(active, request.clone());
        let blocked = waiting_reader_pid(&mut observer, blocker_pid, None);
        let pid = tokio::select! {
            result = &mut read => panic!("expected the chat query to block: {result:?}"),
            pid = blocked => pid,
        };
        let waiting = ctx();
        let cancel_wait = waiting.budget.cancellation.clone();
        let mut checkout = store.read_chat(waiting, request.clone());
        assert!(futures_util::poll!(checkout.as_mut()).is_pending());
        cancel_wait.cancel();
        assert!(
            matches!(checkout.await, Err(PortError::Cancelled(e)) if e.effect() == CommitEffect::NotCommitted)
        );
        if drop_caller {
            drop(read);
        } else {
            cancel.cancel();
            assert!(
                matches!(read.await, Err(PortError::Cancelled(e)) if e.effect() == CommitEffect::NotCommitted)
            );
        }
        lock.rollback().await.unwrap();
        let fresh = store.read_chat(ctx(), request.clone()).await.unwrap();
        assert_eq!(fresh.entries.len(), 1);
        assert_session_closed(&mut observer, pid).await;
    }
    runtime.shutdown().await.unwrap();
    // With a cacheable pool, a successful in-flight read must return its
    // connection if shutdown has already drained the idle cache.
    let SqlBackendConfig::Postgres { pool_size, .. } = &mut cfg.sql else {
        unreachable!()
    };
    *pool_size = 3;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let mut lock = blocker.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE {schema}.chat_entries IN ACCESS EXCLUSIVE MODE"
    )))
    .execute(&mut *lock)
    .await
    .unwrap();
    let mut read = store.read_chat(ctx(), request);
    tokio::select! {
        result = &mut read => panic!("expected an in-flight read: {result:?}"),
        _ = waiting_reader_pid(&mut observer, blocker_pid, None) => {}
    }
    let stopping = tokio::spawn(runtime.shutdown());
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match store.read_space(&scope.space_id).await {
                Err(PortError::Unavailable(_)) => break,
                Ok(_) => tokio::task::yield_now().await,
                other => panic!("unexpected Space read during shutdown: {other:?}"),
            }
        }
    })
    .await
    .expect("shutdown must stop new reads");
    lock.rollback().await.unwrap();
    assert_eq!(read.await.unwrap().entries.len(), 1);
    tokio::time::timeout(Duration::from_secs(2), stopping)
        .await
        .expect("shutdown must drain a late cache return")
        .unwrap()
        .unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn pg_pool_returns_foreign_checkout_to_the_store_runtime() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut cfg = fixtures
        .open_pg_s3_config(sample_installation_id(98), &schema)
        .await;
    let SqlBackendConfig::Postgres { pool_size, .. } = &mut cfg.sql else {
        unreachable!()
    };
    *pool_size = 1;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();

    const PID: &str = "SELECT pg_backend_pid()::bigint";
    let initial = store
        .execute_diagnostic_read_sql_for_test(None, PID)
        .await
        .unwrap();
    // A failed transaction discards the one checkout. The foreign caller must
    // now establish a new physical connection, even with an otherwise idle pool.
    assert!(matches!(
        store
            .execute_diagnostic_read_sql_for_test(None, "SELECT 1::bigint / 0")
            .await,
        Err(PortError::Internal(_))
    ));
    let caller = store.clone();
    let foreign_pid = tokio::task::spawn_blocking(move || {
        let foreign = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        foreign
            .block_on(caller.execute_diagnostic_read_sql_for_test(None, PID))
            .unwrap()
    })
    .await
    .unwrap();
    assert_ne!(initial, foreign_pid);
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(None, PID)
            .await
            .unwrap(),
        foreign_pid
    );
    let mut observer = fixtures.open_raw_pg().await;
    let pid = i32::try_from(foreign_pid).unwrap();
    sqlx::query("SELECT pg_advisory_lock(14823,$1)")
        .bind(pid)
        .execute(&mut observer)
        .await
        .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let caller = store.clone();
    let foreign = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            tokio::spawn(async move {
                caller
                    .execute_diagnostic_write_sql_for_test(&format!(
                        "SELECT pg_advisory_xact_lock(14823,{pid})"
                    ))
                    .await
            });
            stopped.await.unwrap();
        });
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT cardinality(pg_blocking_pids($1)) > 0")
                .bind(pid)
                .fetch_one(&mut observer)
                .await
                .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the foreign transaction holds the surviving checkout");
    stop.send(()).unwrap();
    foreign.await.unwrap();
    sqlx::query("SELECT pg_advisory_unlock(14823,$1)")
        .bind(pid)
        .execute(&mut observer)
        .await
        .unwrap();
    let replacement = store
        .execute_diagnostic_read_sql_for_test(None, PID)
        .await
        .unwrap();
    assert_ne!(
        replacement, foreign_pid,
        "a checkout interrupted during SQL must close"
    );
    runtime.shutdown().await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let live: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid IN ($1,$2))",
            )
            .bind(pid)
            .bind(i32::try_from(replacement).unwrap())
            .fetch_one(&mut observer)
            .await
            .unwrap();
            if !live {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown closes the surviving pooled connection");
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn pg_append_chat_rechecks_an_expired_read_before_writer_admission() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(89), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let (scope, owner, thread) = seed_personal_chat(&store, 89).await;
    let ctx = || owner_ctx(&scope, owner.clone());
    let mut blocker = fixtures.open_raw_pg().await;
    let mut observer = fixtures.open_raw_pg().await;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut blocker)
        .await
        .unwrap();
    for (index, table) in ["command_receipts", "spaces"].into_iter().enumerate() {
        let mut lock = blocker.begin().await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "LOCK TABLE {schema}.{table} IN ACCESS EXCLUSIVE MODE"
        )))
        .execute(&mut *lock)
        .await
        .unwrap();
        let command = human_append(&scope, &owner, thread.clone(), format!("branch {index}"));
        let mut append = store.append_chat(ctx(), command.clone());
        let first = tokio::select! {
            result = &mut append => panic!("append must wait at {table}: {result:?}"),
            first = tokio::time::timeout(Duration::from_secs(5), waiting_reader_pid(&mut observer, blocker_pid, None)) => first.unwrap(),
        };
        tokio::select! {
            result = &mut append => panic!("an expired read must leave time for a fresh snapshot at {table}: {result:?}"),
            second = tokio::time::timeout(Duration::from_secs(5), waiting_reader_pid(&mut observer, blocker_pid, Some(first))) => {
                second.expect("the fresh read must reach the locked table");
            }
        }
        lock.rollback().await.unwrap();
        let result = append.await.unwrap();
        assert_eq!(result.value.seq.get(), u64::try_from(index).unwrap() + 1);
        let replay = store.append_chat(ctx(), command).await.unwrap();
        assert_eq!(replay.receipt, result.receipt);
        assert_eq!(replay.value.seq, result.value.seq);
    }
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn pg_chat_staging_releases_the_locked_session_on_cancel() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(0xc1), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, owner, thread) = seed_personal_chat(&store, 0xc1).await;
    let body = "x".repeat(ChatInputBody::INLINE_MAX_BYTES as usize + 1);
    let command = human_append(&scope, &owner, thread, body);
    let mut locker = fixtures.open_raw_pg().await;
    let mut observer = fixtures.open_raw_pg().await;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut locker)
        .await
        .unwrap();
    // A row lock allows the receipt read but stops S3 registration before the first PUT.
    let mut tx = locker.begin().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT space_id FROM {schema}.spaces WHERE space_id=$1 FOR UPDATE"
    )))
    .bind(scope.space_id.as_str())
    .execute(&mut *tx)
    .await
    .unwrap();

    for drop_caller in [false, true] {
        let ctx = owner_ctx(&scope, owner.clone());
        let cancellation = ctx.budget.cancellation.clone();
        let mut append = store.append_chat(ctx, command.clone());
        let waiting = tokio::select! {
            result = &mut append => panic!("append finished before taking the lock: {result:?}"),
            pid = tokio::time::timeout(Duration::from_secs(5), waiting_reader_pid(&mut observer, blocker, None)) => pid.unwrap(),
        };
        if drop_caller {
            drop(append);
        } else {
            cancellation.cancel();
            assert!(matches!(
                append.await,
                Err(PortError::Cancelled(e)) if e.effect() == CommitEffect::NotCommitted
            ));
        }
        // No publication was registered. A discard worker here would take the same lock.
        assert_eq!(store.active_retirement_workers_for_test(), 0);
        assert_session_closed(&mut observer, waiting).await;
    }
    tx.rollback().await.unwrap();
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(None, "SELECT COUNT(*) FROM blob_publications")
            .await
            .unwrap(),
        0
    );
    let retried = store
        .append_chat(owner_ctx(&scope, owner), command)
        .await
        .unwrap();
    assert_eq!(retried.value.seq.get(), 1);
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn local_chat_staging_cannot_publish_after_cancellation_or_lease_turnover() {
    use notarium_canonical::chats::preparation_test::pause_once;
    use tokio::sync::Barrier;

    let root = TempDataRoot::new("local-chat-stage");
    let cfg = CanonicalConfig::local_default(sample_installation_id(0xc2), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, owner, thread) = seed_personal_chat(&store, 0xc2).await;
    let body = "x".repeat(ChatInputBody::INLINE_MAX_BYTES as usize + 1);
    let command = human_append(&scope, &owner, thread, body);
    for cancel in [true, false] {
        let barrier = Arc::new(Barrier::new(2));
        let ctx = owner_ctx(&scope, owner.clone());
        let cancellation = ctx.budget.cancellation.clone();
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                pause_once(barrier.clone(), store.append_chat(ctx, command.clone())),
                async {
                    barrier.wait().await;
                    if cancel {
                        cancellation.cancel();
                    } else {
                        store
                            .advance_space_lease(
                                &support::maintenance_ctx(ServicePurpose::Revocation),
                                &scope,
                                LeaseEpoch::new(2).unwrap(),
                            )
                            .await
                            .unwrap();
                    }
                    barrier.wait().await;
                }
            )
        })
        .await
        .expect("append must stage before writer admission");
        if cancel {
            assert!(matches!(
                result,
                Err(PortError::Cancelled(e)) if e.effect() == CommitEffect::NotCommitted
            ));
        } else {
            assert_validation_err(&result, ValidationReason::InvalidAuthority);
        }
        assert_eq!(
            store
                .execute_diagnostic_read_sql_for_test(
                    None,
                    "SELECT COUNT(*) FROM blob_publications"
                )
                .await
                .unwrap(),
            0
        );
        assert!(
            !root
                .data_root()
                .root()
                .join("blobs")
                .join(scope.space_id.as_str())
                .try_exists()
                .unwrap()
        );
    }
    let retried = store
        .append_chat(owner_ctx(&scope, owner), command)
        .await
        .unwrap();
    assert_eq!(retried.value.seq.get(), 1);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn pg_handoff_export_chunk_cancels_promptly_under_revocation_fence() {
    use notarium_canonical::peers::{
        archive_export::{ExportPublication, StoredExport},
        archive_import::{ArchiveCommitAuthority, ArchiveObject, ArchiveObjectKind},
    };
    use notarium_core::ports::{
        ARCHIVE_REVOCATION_FENCE, ArchiveRevocationLease, RegisteredArchiveReaders, RevocationLease,
    };

    struct StaticLease;
    impl RevocationLease for StaticLease {
        fn check(&self) -> Result<(), PortError> {
            Ok(())
        }
    }
    impl ArchiveRevocationLease for StaticLease {
        fn revalidate_archive(&self) -> PortFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let installation = sample_installation_id(0xc3);
    let mut cfg = fixtures
        .open_pg_s3_config(installation.clone(), &schema)
        .await;
    let SqlBackendConfig::Postgres { pool_size, .. } = &mut cfg.sql else {
        unreachable!()
    };
    *pool_size = 1;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, owner, _) = seed_personal_chat(&store, 0xc3).await;
    let ctx = || with_archive_credential(owner_ctx(&scope, owner.clone()));
    let job = store
        .create_archive_job(
            ctx(),
            next_mutation(
                &scope,
                &owner,
                ContentJobKind::ExportSpace { encrypted: false },
            ),
            Box::new(StaticLease),
        )
        .await
        .unwrap()
        .value;
    let claim = store
        .claim_next_job(
            &make_budget(),
            &scope,
            "export-worker",
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.job.id, job.id);
    let namespace = ContentDigest::from_bytes([0xc3; 32]);
    let artifact_id = ArtifactId::from_bytes([0xc3; 16]);
    let object = ArchiveObject {
        installation,
        namespace,
        scope: scope.clone(),
        id: artifact_id.clone(),
        kind: ArchiveObjectKind::Export,
        digest: ContentDigest::from_bytes([0xc4; 32]),
        bytes: 16,
        segments: Vec::new(),
    };
    store
        .reserve_archive_upload(
            &ctx(),
            &claim,
            artifact_id.clone(),
            ArchiveObjectKind::Export,
            16,
            namespace,
        )
        .await
        .unwrap();
    let space = store.read_space(&scope.space_id).await.unwrap();
    store
        .complete_archive_job(
            &make_budget(),
            &scope,
            &claim,
            notarium_canonical::JobCompletionOutcome::Exported(ExportPublication {
                descriptor: StoredExport {
                    object,
                    chat_taint_mask: 0,
                },
                cut: space.last_seq,
                privacy_generation: 0,
                files: 1,
            }),
            ArchiveCommitAuthority::new(Box::new(StaticLease)),
        )
        .await
        .unwrap();

    let pointer = store
        .open_committed_export(ctx(), &artifact_id, async |_| Ok(ctx()))
        .await
        .unwrap();
    let readers = RegisteredArchiveReaders {
        caller: ctx(),
        origin: None,
        lease: Arc::new(StaticLease),
    };
    let permit = store
        .authorize_export_chunk(&pointer, &make_budget(), &readers)
        .await
        .unwrap();

    // Hold the exclusive revocation fence on a separate PG session so
    // `handoff_export_chunk` blocks inside its shared advisory-lock query.
    let mut blocker = fixtures.open_raw_pg().await;
    let mut observer = fixtures.open_raw_pg().await;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut blocker)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(ARCHIVE_REVOCATION_FENCE)
        .execute(&mut blocker)
        .await
        .unwrap();

    let mut call_budget = make_budget();
    call_budget.remaining = Duration::from_secs(30);
    let cancel = call_budget.cancellation.clone();
    let mut handoff = Box::pin(store.handoff_export_chunk(&call_budget, permit, move || Ok(())));
    let privacy_scope_key = format!("{schema}:{}", scope.space_id);
    let blocked_pid = tokio::select! {
        res = &mut handoff => panic!("handoff must block on revocation fence: {res:?}"),
        pid = tokio::time::timeout(
            Duration::from_secs(5),
            async {
                loop {
                    if let Some(pid) = sqlx::query_scalar::<_, i32>(
                        "WITH kp AS (SELECT hashtextextended($2, 7311231) AS privacy_key)
                         SELECT a.pid
                         FROM pg_stat_activity a
                         CROSS JOIN kp
                         WHERE $1 = ANY(pg_blocking_pids(a.pid))
                           AND EXISTS (
                               SELECT 1 FROM pg_locks l
                               WHERE l.pid = a.pid AND l.locktype = 'advisory'
                                 AND l.objsubid = 1 AND l.mode = 'ShareLock' AND l.granted
                                 AND l.classid = ((kp.privacy_key >> 32) & x'ffffffff'::bigint)::oid
                                 AND l.objid = (kp.privacy_key & x'ffffffff'::bigint)::oid
                           )",
                    )
                    .bind(blocker_pid)
                    .bind(&privacy_scope_key)
                    .fetch_optional(&mut observer)
                    .await
                    .unwrap()
                    {
                        return pid;
                    }
                    tokio::task::yield_now().await;
                }
            },
        ) => pid.unwrap(),
    };

    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), handoff)
        .await
        .expect("cancelled handoff_export_chunk must not hang in tx.rollback().await");
    assert!(
        matches!(result, Err(PortError::Cancelled(e)) if e.effect() == CommitEffect::NotCommitted),
        "expected Cancelled(NotCommitted), got {result:?}"
    );

    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(ARCHIVE_REVOCATION_FENCE)
        .execute(&mut blocker)
        .await
        .unwrap();
    assert_session_closed(&mut observer, blocked_pid).await;
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().scope,
        scope
    );

    // If the Canonical PG connection drops while Control authority revalidation
    // is in flight, verify_handoff_tx runs after revalidate_archive and must
    // reject before delivering any chunk bytes.
    struct TerminateCanonicalOnRevalidate {
        conn: tokio::sync::Mutex<sqlx::PgConnection>,
        privacy_scope_key: String,
        terminated_pid: Arc<std::sync::atomic::AtomicI32>,
    }
    impl RevocationLease for TerminateCanonicalOnRevalidate {
        fn check(&self) -> Result<(), PortError> {
            Ok(())
        }
    }
    impl ArchiveRevocationLease for TerminateCanonicalOnRevalidate {
        fn revalidate_archive(&self) -> PortFuture<'_, ()> {
            Box::pin(async move {
                let mut conn = self.conn.lock().await;
                let pids: Vec<i32> = sqlx::query_scalar(
                    "WITH keys AS (
                         SELECT hashtextextended($1, 7311231) AS privacy_key,
                                $2::bigint AS fence_key
                     )
                     SELECT l1.pid
                     FROM pg_locks l1
                     JOIN pg_locks l2 ON l2.pid = l1.pid
                     CROSS JOIN keys k
                     WHERE l1.locktype = 'advisory' AND l1.objsubid = 1 AND l1.mode = 'ShareLock'
                       AND l1.granted
                       AND l1.classid = ((k.fence_key >> 32) & x'ffffffff'::bigint)::oid
                       AND l1.objid = (k.fence_key & x'ffffffff'::bigint)::oid
                       AND l2.locktype = 'advisory' AND l2.objsubid = 1 AND l2.mode = 'ShareLock'
                       AND l2.granted
                       AND l2.classid = ((k.privacy_key >> 32) & x'ffffffff'::bigint)::oid
                       AND l2.objid = (k.privacy_key & x'ffffffff'::bigint)::oid
                       AND l1.pid <> pg_backend_pid()",
                )
                .bind(&self.privacy_scope_key)
                .bind(ARCHIVE_REVOCATION_FENCE)
                .fetch_all(&mut *conn)
                .await
                .unwrap();
                assert_eq!(
                    pids.len(),
                    1,
                    "expected exactly one PG backend holding this schema+space export handoff locks, got {pids:?}"
                );
                let target_pid = pids[0];
                let ok: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
                    .bind(target_pid)
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
                assert!(
                    ok,
                    "expected pg_terminate_backend({target_pid}, 5000) to succeed"
                );
                assert_session_closed(&mut conn, target_pid).await;
                self.terminated_pid.store(target_pid, Ordering::Release);
                Ok(())
            })
        }
    }
    let terminated_pid = Arc::new(std::sync::atomic::AtomicI32::new(0));
    let drop_readers = RegisteredArchiveReaders {
        caller: ctx(),
        origin: None,
        lease: Arc::new(TerminateCanonicalOnRevalidate {
            conn: tokio::sync::Mutex::new(fixtures.open_raw_pg().await),
            privacy_scope_key,
            terminated_pid: terminated_pid.clone(),
        }),
    };
    let permit2 = store
        .authorize_export_chunk(&pointer, &make_budget(), &drop_readers)
        .await
        .unwrap();
    let delivered = Arc::new(AtomicBool::new(false));
    let delivered_flag = delivered.clone();
    let drop_err = tokio::time::timeout(
        Duration::from_secs(10),
        store.handoff_export_chunk(&make_budget(), permit2, move || {
            delivered_flag.store(true, Ordering::Release);
            Ok(())
        }),
    )
    .await
    .expect("handoff_export_chunk must fail promptly after terminated PG backend")
    .unwrap_err();
    let killed_pid = terminated_pid.load(Ordering::Acquire);
    assert!(killed_pid > 0);
    assert_session_closed(&mut observer, killed_pid).await;
    assert!(
        !delivered.load(Ordering::Acquire),
        "handoff must not deliver bytes after Canonical PG connection drops during revalidate_archive; err={drop_err:?}"
    );
    assert!(
        matches!(
            &drop_err,
            PortError::Unavailable(failure) if failure.effect() == CommitEffect::NotCommitted
        ),
        "dropped PG connection must surface as Unavailable(NotCommitted), got {drop_err:?}"
    );

    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn pg_update_lease_forces_read_committed_under_repeatable_read_default() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut cfg = fixtures
        .open_pg_s3_config(sample_installation_id(0xc5), &schema)
        .await;
    let SqlBackendConfig::Postgres { pool_size, .. } = &mut cfg.sql else {
        unreachable!()
    };
    *pool_size = 1;
    let (store, runtime) = CanonicalRuntime::open(cfg.clone()).await.unwrap();
    let (scope, owner, _) = seed_personal_chat(&store, 0xc5).await;
    let note_id = sample_note_id(0xc5);
    let note_rev = store
        .create_note(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: note_id.clone(),
                    parent: None,
                    slug: "lease-isolation".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Lease Isolation\n".into(),
                },
            ),
        )
        .await
        .unwrap()
        .value
        .revision;

    // Configure session default isolation to REPEATABLE READ on the sole
    // pooled PG connection. Without `BEGIN ISOLATION LEVEL READ COMMITTED`,
    // `update_lease`'s snapshot would be frozen before the advisory lock.
    let applied = store
        .execute_diagnostic_read_sql_for_test(
            None,
            "SELECT CASE WHEN set_config('default_transaction_isolation', 'repeatable read', false) = 'repeatable read' THEN 1::bigint ELSE 0::bigint END",
        )
        .await
        .unwrap();
    assert_eq!(applied, 1);

    let mut blocker = fixtures.open_raw_pg().await;
    let mut observer = fixtures.open_raw_pg().await;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut blocker)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 7311229))")
        .bind(&schema)
        .execute(&mut blocker)
        .await
        .unwrap();

    let rev_ctx = support::maintenance_ctx(ServicePurpose::Revocation);
    let mut advance =
        Box::pin(store.advance_space_lease(&rev_ctx, &scope, LeaseEpoch::new(2).unwrap()));
    tokio::select! {
        res = &mut advance => panic!("advance_space_lease must block on schema advisory lock: {res:?}"),
        pid = tokio::time::timeout(
            Duration::from_secs(5),
            waiting_reader_pid(&mut observer, blocker_pid, None),
        ) => { let _ = pid.unwrap(); }
    }

    // While `advance_space_lease` is already inside its transaction waiting on
    // the advisory lock, commit a concurrent active collab room on a second
    // PG session.
    let mut peer = fixtures.open_raw_pg().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO \"{schema}\".collab_sessions(
            space_id, note_id, lease_epoch, lineage_epoch, carrier_rev_id,
            yrs_snapshot_blob, yrs_snapshot_blake3, room_state, owner_id, updated_seq
         ) VALUES ($1, $2, 1, 1, $3, NULL, NULL, 'active', 'peer-owner', 1)"
    )))
    .bind(scope.space_id.as_str())
    .bind(note_id.as_str())
    .bind(note_rev.as_str())
    .execute(&mut peer)
    .await
    .unwrap();

    sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1, 7311229))")
        .bind(&schema)
        .execute(&mut blocker)
        .await
        .unwrap();

    advance.await.unwrap();

    let room_state: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT room_state FROM \"{schema}\".collab_sessions WHERE space_id=$1 AND note_id=$2"
    )))
    .bind(scope.space_id.as_str())
    .bind(note_id.as_str())
    .fetch_one(&mut peer)
    .await
    .unwrap();
    assert_eq!(
        room_state, "fenced",
        "update_lease must run under READ COMMITTED and fence rooms committed while awaiting the advisory lock"
    );
    assert!(
        store
            .room_fences()
            .is_room_fenced(&scope.space_id, &note_id),
        "in-memory room_fences must reflect the newly fenced room"
    );

    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn sqlite_handoff_export_chunk_revokes_while_waiting_for_read_pool_and_releases_pin() {
    use notarium_canonical::peers::{
        archive_export::{ExportPublication, StoredExport},
        archive_import::{ArchiveCommitAuthority, ArchiveObject, ArchiveObjectKind},
    };
    use notarium_core::ports::{ArchiveRevocationLease, RegisteredArchiveReaders, RevocationLease};

    struct RevocableLease {
        revoked: Cancellation,
    }
    impl RevocationLease for RevocableLease {
        fn check(&self) -> Result<(), PortError> {
            if self.revoked.is_cancelled() {
                Err(DomainError::AuthenticationFailed.into())
            } else {
                Ok(())
            }
        }
    }
    impl ArchiveRevocationLease for RevocableLease {
        fn revalidate_archive(&self) -> PortFuture<'_, ()> {
            Box::pin(async { self.check() })
        }
    }

    let root = TempDataRoot::new("sqlite-handoff-revoke");
    let installation = sample_installation_id(0x7c);
    let mut cfg = CanonicalConfig::local_default(installation.clone(), root.data_root());
    if let SqlBackendConfig::Sqlite { read_pool_size, .. } = &mut cfg.sql {
        *read_pool_size = 1;
    }
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, owner, _) = seed_personal_chat(&store, 0x7d).await;
    let ctx = || with_archive_credential(owner_ctx(&scope, owner.clone()));
    let revoke_token = Cancellation::default();
    let lease_obj = || RevocableLease {
        revoked: revoke_token.clone(),
    };
    let job = store
        .create_archive_job(
            ctx(),
            next_mutation(
                &scope,
                &owner,
                ContentJobKind::ExportSpace { encrypted: false },
            ),
            Box::new(lease_obj()),
        )
        .await
        .unwrap()
        .value;
    let claim = store
        .claim_next_job(
            &make_budget(),
            &scope,
            "worker-sqlite-handoff",
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claim.job.id, job.id);
    let namespace = ContentDigest::from_bytes([0x7e; 32]);
    let artifact_id = ArtifactId::from_bytes([0x7f; 16]);
    let object = ArchiveObject {
        installation,
        namespace,
        scope: scope.clone(),
        id: artifact_id.clone(),
        kind: ArchiveObjectKind::Export,
        digest: ContentDigest::from_bytes([0x80; 32]),
        bytes: 16,
        segments: Vec::new(),
    };
    store
        .reserve_archive_upload(
            &ctx(),
            &claim,
            artifact_id.clone(),
            ArchiveObjectKind::Export,
            16,
            namespace,
        )
        .await
        .unwrap();
    let space = store.read_space(&scope.space_id).await.unwrap();
    store
        .complete_archive_job(
            &make_budget(),
            &scope,
            &claim,
            notarium_canonical::JobCompletionOutcome::Exported(ExportPublication {
                descriptor: StoredExport {
                    object,
                    chat_taint_mask: 0,
                },
                cut: space.last_seq,
                privacy_generation: 0,
                files: 1,
            }),
            ArchiveCommitAuthority::new(Box::new(lease_obj())),
        )
        .await
        .unwrap();

    let pointer = store
        .open_committed_export(ctx(), &artifact_id, async |_| Ok(ctx()))
        .await
        .unwrap();
    let mut reader_ctx = ctx();
    reader_ctx.budget.cancellation = revoke_token.clone();
    let readers = RegisteredArchiveReaders {
        caller: reader_ctx,
        origin: None,
        lease: Arc::new(lease_obj()),
    };
    let permit = store
        .authorize_export_chunk(&pointer, &make_budget(), &readers)
        .await
        .unwrap();

    // Occupy the single SQLite read_pool connection so `handoff_export_chunk`
    // acquires `_pin: DisclosurePin` and blocks awaiting `with_read_tx_budget`.
    let held_reader = store.hold_sqlite_reader_for_test().await;

    let mut call_budget = make_budget();
    call_budget.remaining = Duration::from_secs(30);
    let mut handoff = Box::pin(store.handoff_export_chunk(&call_budget, permit, move || Ok(())));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut handoff)
            .await
            .is_err(),
        "handoff_export_chunk must block on the occupied SQLite read pool"
    );

    // A Space-scoped write transaction acquires `disclosures.mutation` directly
    // without touching `read_pool`, so it must block while `_pin` is held.
    let mut mutation = Box::pin(store.drive_retirement_to_completion(
        &scope,
        LeaseEpoch::new(1).unwrap(),
        "no-such-retirement",
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut mutation)
            .await
            .is_err(),
        "Space mutation must remain blocked while handoff_export_chunk holds DisclosurePin"
    );

    // Revoking the session (without cancelling call_budget) must wake
    // `handoff_export_chunk` promptly with AuthenticationFailed and release `_pin`.
    revoke_token.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), handoff)
        .await
        .expect("revoked SQLite handoff_export_chunk must not wait for caller deadline");
    assert!(
        matches!(
            result,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "expected AuthenticationFailed on revocation, got {result:?}"
    );

    // With `_pin` released, the blocked Space mutation enters its write
    // transaction immediately even while `held_reader` still occupies the sole
    // SQLite read_pool slot, returning ResourceNotFound for the synthetic id.
    let mutation_result = tokio::time::timeout(Duration::from_secs(2), mutation)
        .await
        .expect("DisclosurePin must be released on revoked SQLite handoff");
    assert!(
        matches!(
            mutation_result,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "expected ResourceNotFound after DisclosurePin release, got {mutation_result:?}"
    );

    drop(held_reader);
    runtime.shutdown().await.unwrap();
}
