use super::*;
use notarium_core::error::{CommitEffect, RetryAdvice};
use std::time::Duration;

async fn wait_for_blocked_session(db: &mut sqlx::PgConnection) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM pg_stat_activity WHERE pg_backend_pid()=ANY(pg_blocking_pids(pid)))")
                .fetch_one(&mut *db).await.unwrap();
            if blocked { break; }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }).await.expect("a fixture connection must wait behind this session");
}

#[tokio::test]
async fn postgres_rollback_deadline_covers_safe_point_and_replay() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut config = fixtures
        .open_pg_s3_config(sample_installation_id(76), &schema)
        .await;
    if let notarium_canonical::SqlBackendConfig::Postgres { pool_size, .. } = &mut config.sql {
        *pool_size = 1;
    }
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let owner = sample_principal_id(76);
    let (scope, _) = seed_space(
        &store,
        sample_space_id(76),
        sample_incarnation(76),
        owner.clone(),
    )
    .await;
    let human = owner_ctx(&scope, owner.clone());
    let run = sample_run_id(76);
    let _made = store
        .create_note(
            agent_run_ctx(&human, run.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: sample_note_id(76),
                    parent: None,
                    slug: "sample".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Sample\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let command = next_mutation(&scope, &owner, run);
    let before = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let pause = store.acquire_writer_safe_point().await.unwrap();
    let mut short = human.clone();
    short.budget.remaining = Duration::from_millis(30);
    let failure = tokio::time::timeout(
        Duration::from_secs(2),
        store.rollback_agent_run_by_id(short.clone(), command.clone()),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(failure, PortError::Unavailable(f) if f.effect()==CommitEffect::Unknown && f.retry()==RetryAdvice::RetrySameCommand)
            || matches!(failure, PortError::DeadlineExceeded(f) if f.effect()==CommitEffect::NotCommitted)
    );
    let cancelled = human.clone();
    let token = cancelled.budget.cancellation.clone();
    let mut blocked = Box::pin(store.rollback_agent_run_by_id(cancelled, command.clone()));
    tokio::select! { biased; result=&mut blocked=>panic!("safe point failed to block {result:?}"), _=tokio::time::sleep(Duration::from_millis(5))=>{} }
    token.cancel();
    let failure = tokio::time::timeout(Duration::from_secs(2), blocked)
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(failure, PortError::Unavailable(f) if f.effect()==CommitEffect::Unknown && f.retry()==RetryAdvice::RetrySameCommand)
            || matches!(failure, PortError::Cancelled(f) if f.effect()==CommitEffect::NotCommitted)
    );
    drop(pause);

    let ctx = owner_ctx(&scope, owner.clone());
    let first = store
        .rollback_agent_run_by_id(ctx.clone(), command.clone())
        .await
        .unwrap();
    let retry = store.rollback_agent_run_by_id(ctx, command).await.unwrap();
    assert_eq!(first.receipt, retry.receipt);
    assert_eq!(first.value.trashed.len(), 1);
    assert!(first.receipt.seq() > before);
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn postgres_read_admission_statements_and_snapshot_have_distinct_deadlines() {
    use notarium_core::{
        ids::{ChatThreadId, ThreadEntrySeq},
        ports::{ChangeBroadcast, ChangeRead, ChatPort, ChatRead, PageLimit, ServicePurpose},
    };
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let mut config = fixtures
        .open_pg_s3_config(sample_installation_id(77), &schema)
        .await;
    let statement = Duration::from_millis(95);
    if let notarium_canonical::SqlBackendConfig::Postgres {
        pool_size,
        statement_timeout,
        ..
    } = &mut config.sql
    {
        *pool_size = 1;
        *statement_timeout = statement;
    }
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let owner = sample_principal_id(77);
    let (scope, _) = seed_space(
        &store,
        sample_space_id(77),
        sample_incarnation(77),
        owner.clone(),
    )
    .await;
    let mut ctx = owner_ctx(&scope, owner.clone());
    ctx.budget.remaining = Duration::MAX;
    let note = sample_note_id(77);
    let created = store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: None,
                    slug: "timing".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Timing\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let renamed = store
        .rename_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                RenameNote {
                    note: note.clone(),
                    slug: "new-timing".into(),
                    title: None,
                    plan: None,
                },
            ),
        )
        .await
        .unwrap();
    let historical = GetNote {
        note,
        revision: Some(created.value.revision),
        causal: CausalBasis::Exact(ReceiptSet::new([renamed.receipt]).unwrap()),
    };

    // Three distinct point lookups wait 36 ms each (108 ms total): each stays
    // well below the 95 ms statement limit even under noisy CI scheduling,
    // while their combined snapshot duration exceeds `statement` and leaves
    // >130 ms of headroom below the 240 ms `PG_READ_SNAPSHOT_LIMIT`.
    let mut spaces = fixtures.open_raw_pg().await;
    let mut fences = fixtures.open_raw_pg().await;
    let mut notes = fixtures.open_raw_pg().await;
    for (db, table) in [
        (&mut spaces, "spaces"),
        (&mut fences, "revision_purge_fences"),
        (&mut notes, "note_heads"),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "BEGIN; LOCK TABLE \"{schema}\".{table} IN ACCESS EXCLUSIVE MODE"
        )))
        .execute(db)
        .await
        .unwrap();
    }
    let (locked, wait_for_first) = tokio::sync::oneshot::channel();
    let (diag_queued, wait_for_diag_queued) = tokio::sync::oneshot::channel();
    let release = async {
        wait_for_blocked_session(&mut spaces).await;
        locked.send(()).unwrap();
        // Start the first 36 ms hold only AFTER `wait_for_pool` has started its
        // diagnostic pool-acquire future so preemption between `locked.send` and
        // `started = Instant::now()` cannot cut into the 3x36 ms = 108 ms budget.
        wait_for_diag_queued.await.unwrap();
        let step1 = tokio::time::Instant::now();
        tokio::time::sleep_until(step1 + Duration::from_millis(36)).await;
        sqlx::raw_sql("COMMIT").execute(&mut spaces).await.unwrap();
        wait_for_blocked_session(&mut fences).await;
        let step2 = tokio::time::Instant::now();
        tokio::time::sleep_until(step2 + Duration::from_millis(36)).await;
        sqlx::raw_sql("COMMIT").execute(&mut fences).await.unwrap();
        wait_for_blocked_session(&mut notes).await;
        let step3 = tokio::time::Instant::now();
        tokio::time::sleep_until(step3 + Duration::from_millis(36)).await;
        sqlx::raw_sql("COMMIT").execute(&mut notes).await.unwrap();
    };
    let wait_for_pool = async {
        wait_for_first.await.unwrap();
        let started = std::time::Instant::now();
        let mut diag_fut = std::pin::pin!(
            store.execute_diagnostic_read_sql_for_test(Some(&ctx.budget), "SELECT 1::bigint")
        );
        // Poll once so the acquire request is genuinely queued on the 1-connection pool
        // BEFORE releasing the timer in `release`.
        let mut signal = Some(diag_queued);
        let one = std::future::poll_fn(|cx| match diag_fut.as_mut().poll(cx) {
            std::task::Poll::Ready(res) => std::task::Poll::Ready(res),
            std::task::Poll::Pending => {
                if let Some(tx) = signal.take() {
                    let _ = tx.send(());
                }
                std::task::Poll::Pending
            }
        })
        .await
        .unwrap();
        assert_eq!(one, 1);
        assert!(started.elapsed() >= statement);
    };
    let (read, (), ()) = tokio::join!(
        store.get_note(ctx.clone(), historical.clone()),
        release,
        wait_for_pool
    );
    assert!(read.is_ok(), "{read:?}");
    drop(fences);
    drop(notes);

    // A server-side 57014 must survive the SQL call that consumed it. The
    // diagnostic distinguishes that statement from the outer snapshot timer.
    for (table, stage) in [
        ("space_field_schemas", "pg_load_space_schema"),
        ("note_heads", "pg_seed_note_keys"),
        ("chat_threads", "pg_seed_thread_keys"),
        ("folder_heads", "pg_preload_folder_ancestry"),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "BEGIN; LOCK TABLE \"{schema}\".{table} IN ACCESS EXCLUSIVE MODE"
        )))
        .execute(&mut spaces)
        .await
        .unwrap();
        let error = if table == "space_field_schemas" {
            let current = GetNote {
                revision: None,
                ..historical.clone()
            };
            store.get_note(ctx.clone(), current).await.unwrap_err()
        } else if table == "folder_heads" {
            store
                .is_live_visible(&ctx, &historical.note)
                .await
                .unwrap_err()
        } else {
            store
                .catch_up(
                    crate::support::maintenance_ctx(ServicePurpose::Projection),
                    ChangeRead::Seed {
                        scope: scope.clone(),
                        cutoff: None,
                        limit: PageLimit::new(8).unwrap(),
                    },
                )
                .await
                .unwrap_err()
        };
        sqlx::raw_sql("ROLLBACK")
            .execute(&mut spaces)
            .await
            .unwrap();
        let PortError::DeadlineExceeded(failure) = error else {
            panic!("{stage}: {error:?}");
        };
        assert_eq!(failure.effect(), CommitEffect::NotCommitted);
        assert_eq!(
            failure.diagnostic_ref(),
            notarium_canonical::codec::diagnostic_digest(
                stage,
                "PostgreSQL read statement was canceled"
            ),
        );
    }

    let expired = store
        .execute_diagnostic_read_sql_for_test(
            Some(&ctx.budget),
            "SELECT 1::bigint FROM pg_sleep(2)",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(expired, PortError::DeadlineExceeded(ref failure) if failure.effect()==CommitEffect::NotCommitted),
        "{expired:?}"
    );

    let mut short = ctx.clone();
    short.budget.remaining = Duration::from_millis(30);
    let timeout = store
        .execute_diagnostic_read_sql_for_test(
            Some(&short.budget),
            "SELECT 1::bigint FROM pg_sleep(2)",
        )
        .await
        .unwrap_err();
    assert!(matches!(timeout, PortError::DeadlineExceeded(_)));
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(Some(&ctx.budget), "SELECT 2::bigint")
            .await
            .unwrap(),
        2
    );

    // Cancel a real autocommit ChatRead with the server VM blocked on this lock.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "BEGIN; LOCK TABLE \"{schema}\".chat_threads IN ACCESS EXCLUSIVE MODE"
    )))
    .execute(&mut spaces)
    .await
    .unwrap();
    let mut other = ctx.clone();
    other.budget.cancellation = Cancellation::default();
    let cancel = other.budget.cancellation.clone();
    let release = async {
        wait_for_blocked_session(&mut spaces).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let still_blocked: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity WHERE pg_backend_pid()=ANY(pg_blocking_pids(pid)))")
                    .fetch_one(&mut spaces).await.unwrap();
                if !still_blocked { break; }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }).await.expect("the canceled PostgreSQL reader must release its backend");
        sqlx::raw_sql("COMMIT").execute(&mut spaces).await.unwrap();
    };
    let request = ChatRead {
        thread: ChatThreadId::from_bytes([77; 16]),
        leaf: ThreadEntrySeq::new(1).unwrap(),
        before: None,
        after: None,
        max_entries: PageLimit::new(4).unwrap(),
    };
    let (result, ()) = tokio::join!(store.read_chat(other, request), release);
    assert!(matches!(result, Err(PortError::Cancelled(_))));
    assert!(store.get_note(ctx, historical).await.is_ok());
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}
