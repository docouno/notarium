use super::*;

// ============================================================================
// Durable SQL helpers for `backup_holds` and `restore_cursors`
// ============================================================================

pub(super) async fn recover_restored_gc(
    store: CanonicalStore,
    spaces: Vec<(HistoryScope, LeaseEpoch)>,
) {
    use crate::domain::purge::{RetirementRecovery, RetirementSelection};
    use futures_util::StreamExt;
    futures_util::stream::iter(spaces)
        .for_each_concurrent(4, |(scope, epoch)| {
            let store = store.clone();
            async move {
                let mut backoff = Duration::from_millis(50);
                loop {
                    match store
                        .resume_blob_retirements(
                            &scope,
                            epoch,
                            RetirementRecovery::Online,
                            RetirementSelection::GcOnly,
                        )
                        .await
                    {
                        Ok(()) => return,
                        Err(error) => {
                            let Some(minimum) =
                                crate::blobs::retirement_worker::recovery_retry_after(&error)
                            else {
                                tracing::warn!(?error, space = %scope.space_id.as_str(), "restored Space GC stopped");
                                return;
                            };
                            tokio::time::sleep(backoff.max(minimum)).await;
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                }
            }
        })
        .await;
}

pub(super) async fn acquire_owned_hold(
    store: &CanonicalStore,
    id: &BackupId,
    generation: &ArtifactId,
    scope: Option<&HistoryScope>,
    budget: HoldWriteBudget,
    stop: impl std::future::Future<Output = PortError>,
) -> Result<(HoldOwnership, BackupWitness), PortError> {
    tokio::pin!(stop);
    let mut owner = tokio::select! {
        biased;
        reason = &mut stop => return Err(reason),
        result = HoldOwnership::acquire(store, id, generation, budget.deadline) => result?,
    };

    let committing = Arc::new(AtomicBool::new(false));
    let local = matches!(owner, HoldOwnership::Local(..));
    let mut write = Box::pin(acquire_durable_backup_holds(
        store,
        &mut owner,
        id,
        generation,
        scope,
        budget,
        Arc::clone(&committing),
    ));
    let (reason, result) = tokio::select! {
        biased;
        reason = &mut stop => {
            if !local && !committing.load(Ordering::Acquire) {
                drop(write);
                owner.interrupt_acquisition(store, generation).await?;
                return Err(reason);
            }
            (Some(reason), (&mut write).await)
        }
        result = &mut write => (None, result),
    };
    drop(write);
    match result {
        Ok(witness) => {
            if let Some(reason) = reason {
                let deleted = delete_backup_hold_rows(
                    store,
                    &mut owner,
                    id,
                    generation,
                    Some(witness.histories.len() as u64),
                )
                .await;
                if local && deleted.is_err() {
                    defer_local_hold_release(store, owner, id, generation);
                }
                deleted?;
                Err(reason)
            } else {
                Ok((owner, witness))
            }
        }
        Err(error) => {
            if local {
                if matches!(&error, PortError::Unavailable(failure) | PortError::Internal(failure)
                    if failure.effect() == CommitEffect::Unknown)
                {
                    defer_local_hold_release(store, owner, id, generation);
                }
            } else if committing.load(Ordering::Acquire) {
                // A rollback acknowledgement cannot tell whether COMMIT already took effect.
                // End the old session and reacquire its lock before checking that generation.
                let _ = owner.interrupt_acquisition(store, generation).await;
                drop(owner);
                if let Err(cleanup) = reconcile_pg_hold(store, id, generation).await {
                    tracing::warn!(?cleanup, "backup hold remains eligible for recovery");
                }
            }
            Err(error)
        }
    }
}

fn defer_local_hold_release(
    store: &CanonicalStore,
    mut owner: HoldOwnership,
    id: &BackupId,
    generation: &ArtifactId,
) {
    let (store, id, generation) = (store.clone(), id.clone(), generation.clone());
    let inner = Arc::clone(&store.inner);
    register_cleanup_task(
        &inner,
        inner.backup_executor.spawn(async move {
            retry_local_hold_release(&store, &mut owner, &id, &generation).await;
        }),
    );
}

pub(super) async fn retry_local_hold_release(
    store: &CanonicalStore,
    owner: &mut HoldOwnership,
    id: &BackupId,
    generation: &ArtifactId,
) {
    let mut backoff = Duration::from_millis(50);
    loop {
        tokio::select! {
            biased;
            () = store.inner.backup_shutdown.cancelled() => return,
            () = tokio::time::sleep(backoff) => {},
        }
        if delete_backup_hold_rows(store, owner, id, generation, None)
            .await
            .is_ok()
        {
            return;
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

async fn reconcile_pg_hold(
    store: &CanonicalStore,
    id: &BackupId,
    generation: &ArtifactId,
) -> Result<(), PortError> {
    let deadline = tokio::time::Instant::now() + BACKUP_CLEANUP_GRACE;
    let recovery = mint_artifact_id()?;
    let mut owner = tokio::time::timeout_at(
        deadline,
        HoldOwnership::acquire(store, id, &recovery, deadline),
    )
    .await
    .map_err(|_| {
        deadline_not_committed(
            "backup_hold_reconcile",
            "backup hold recovery deadline expired",
        )
    })??;
    delete_backup_hold_rows(store, &mut owner, id, generation, None).await
}

// Keep the export lookup indexable under the SQLite writer lock and in
// PostgreSQL generic plans. Only installation backups enumerate all Spaces.
async fn load_hold_spaces(
    tx: &mut BackendConn<'_>,
    scope: Option<&HistoryScope>,
) -> Result<Vec<(String, Vec<u8>, i64)>, PortError> {
    const ALL: &str = "SELECT space_id, history_incarnation, last_seq
                       FROM spaces ORDER BY space_id LIMIT $1";
    const PG_ALL: &str = "SELECT space_id, history_incarnation, last_seq
                          FROM spaces ORDER BY space_id COLLATE \"C\" LIMIT $1 FOR UPDATE";
    const ONE: &str = include_str!("hold_space.sql");
    const PG_ONE: &str = concat!(include_str!("hold_space.sql"), " FOR UPDATE");
    let limit = MAX_BACKUP_SPACES as i64 + 1;
    match scope {
        Some(scope) => crate::sql_exec::on_backend_sql!(
            tx,
            sqlite: ONE,
            postgres: PG_ONE,
            |conn, sql| {
                sqlx::query_as(sql)
                    .bind(scope.space_id.as_str())
                    .fetch_all(&mut **conn)
                    .await
            }
        ),
        None => crate::sql_exec::on_backend_sql!(
            tx,
            sqlite: ALL,
            postgres: PG_ALL,
            |conn, sql| {
                sqlx::query_as(sql)
                    .bind(limit)
                    .fetch_all(&mut **conn)
                    .await
            }
        ),
    }
    .map_err(|err| internal_not_committed("backup_hold_spaces", err.to_string()))
}

pub(super) async fn acquire_durable_backup_holds(
    store: &CanonicalStore,
    owner: &mut HoldOwnership,
    backup_id: &BackupId,
    generation: &ArtifactId,
    scope: Option<&HistoryScope>,
    budget: HoldWriteBudget,
    committing: Arc<AtomicBool>,
) -> Result<BackupWitness, PortError> {
    let bid = backup_id.clone();
    let inst_id = store.inner.config.installation_id.clone();
    let now_ms = now_unix_ms()?;

    let generation = generation.clone();
    let scope = scope.cloned();
    owner.with_write_tx(store, budget.clone(), |tx| {
            Box::pin(async move {
                budget.check()?;
                // Under the same session lock, only remnants of a disconnected predecessor may exist.
                let stale = "DELETE FROM backup_holds WHERE backup_id = $1";
                on_backend!(tx, |conn| {
                    sqlx::query(stale)
                        .bind(bid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map(|_| ())
                })
                .map_err(|err| internal_not_committed("replace_abandoned_backup_hold", err.to_string()))?;
                budget.check()?;
                let spaces = load_hold_spaces(tx, scope.as_ref()).await?;
                if spaces.len() > MAX_BACKUP_SPACES {
                    return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
                }
                let mut histories = Vec::with_capacity(spaces.len());
                for (sid_raw, inc_bytes, last_seq_i64) in &spaces {
                    let space_id = SpaceId::parse(sid_raw).map_err(|_| {
                        internal_not_committed("corrupt_hold_space_id", "invalid SpaceId")
                    })?;
                    let inc_arr: [u8; 16] = inc_bytes.as_slice().try_into().map_err(|_| {
                        internal_not_committed("corrupt_hold_inc", "history_incarnation != 16B")
                    })?;
                    let after = i64_to_space_seq(*last_seq_i64)?;
                    histories.push(ChangeCursor {
                        scope: HistoryScope {
                            space_id,
                            incarnation: HistoryIncarnation::from_bytes(inc_arr),
                        },
                        after,
                    });
                }

                if let Some(expected) = &scope {
                    let [found] = histories.as_slice() else {
                        return Err(DomainError::ResourceNotFound.into());
                    };
                    found.scope.check(expected)?;
                }

                // Set-based mutual exclusion with incomplete purges and pending CAS retirements
                // (2 constant-time index probes total, avoiding 2*N queries under FOR UPDATE).
                if !histories.is_empty() {
                    let purge_blocked = match &scope {
                        Some(expected) => has_incomplete_pending_purges_tx(tx, &expected.space_id).await?,
                        None => has_any_incomplete_pending_purges_tx(tx).await?,
                    };
                    if purge_blocked {
                        return Err(unavailable_retryable(
                            "backup_blocked_by_active_purge",
                            "cannot acquire backup hold while a purge or CAS retirement is incomplete",
                            Duration::from_millis(100),
                        ));
                    }
                    budget.check()?;
                    let retirement_blocked = match &scope {
                        Some(expected) => {
                            has_pending_blob_retirements_tx(tx, Some(&expected.space_id)).await?
                        }
                        None => has_pending_blob_retirements_tx(tx, None).await?,
                    };
                    if retirement_blocked {
                        return Err(unavailable_retryable(
                            "backup_blocked_by_active_purge",
                            "cannot acquire backup hold while a purge or CAS retirement is incomplete",
                            Duration::from_millis(100),
                        ));
                    }
                }

                let witness = BackupWitness {
                    installation: inst_id.clone(),
                    schema_version: CANONICAL_SCHEMA_VERSION,
                    histories,
                    canaries: Vec::new(),
                };
                if !witness.histories.is_empty() {
                    insert_backup_holds_batch_tx(
                        tx,
                        BackupHoldBatch {
                            backup_id: &bid,
                            installation_id: &inst_id,
                            created_at_ms: now_ms,
                            generation: &generation,
                            scoped_export: scope.is_some(),
                        },
                        &witness.histories,
                        &budget,
                    )
                    .await?;
                    budget.check()?;
                }

                if let BackendConn::Postgres(conn) = tx {
                    sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                        .bind(format!("{}ms", BACKUP_CLEANUP_GRACE.as_millis()))
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_backup_owner_timeout", err.to_string()))?;
                }
                committing.store(true, Ordering::Release);
                Ok(witness)
            })
        })
        .await
}

const SQLITE_INCOMPLETE_PURGES: &str = "SELECT EXISTS (
    SELECT 1 FROM pending_purges INDEXED BY idx_pending_purges_incomplete
    WHERE phase <> 'completed'
)";

async fn has_any_incomplete_pending_purges_tx(tx: &mut BackendConn<'_>) -> Result<bool, PortError> {
    const PG_SQL: &str = "SELECT EXISTS (SELECT 1 FROM pending_purges WHERE phase <> 'completed')";
    crate::sql_exec::on_backend_sql!(
        tx,
        sqlite: SQLITE_INCOMPLETE_PURGES,
        postgres: PG_SQL,
        |conn, sql| sqlx::query_scalar(sql).fetch_one(&mut **conn).await
    )
    .map_err(|err| internal_not_committed("backup_check_incomplete_purges", err.to_string()))
}

pub(super) async fn has_pending_blob_retirements_tx(
    tx: &mut BackendConn<'_>,
    space_id: Option<&SpaceId>,
) -> Result<bool, PortError> {
    const PG_CUT_RETIREMENTS: &str =
        pending_live_retirement!("SELECT EXISTS (SELECT 1 FROM blob_retirements WHERE ", ")");
    const PG_SPACE_RETIREMENTS: &str = pending_live_retirement!(
        "SELECT EXISTS (SELECT 1 FROM blob_retirements WHERE space_id = $1 AND ",
        ")"
    );
    crate::sql_exec::on_backend_sql!(
        tx,
        sqlite: if space_id.is_some() { SQLITE_SPACE_RETIREMENTS } else { SQLITE_CUT_RETIREMENTS },
        postgres: if space_id.is_some() { PG_SPACE_RETIREMENTS } else { PG_CUT_RETIREMENTS },
        |conn, sql| {
            let mut query = sqlx::query_scalar(sql);
            if let Some(sid) = space_id {
                query = query.bind(sid.as_str());
            }
            query.fetch_one(&mut **conn).await
        }
    )
    .map_err(|err| internal_not_committed("backup_check_pending_retirements", err.to_string()))
}

struct BackupHoldBatch<'a> {
    backup_id: &'a BackupId,
    installation_id: &'a InstallationId,
    created_at_ms: i64,
    generation: &'a ArtifactId,
    scoped_export: bool,
}

async fn insert_backup_holds_batch_tx(
    tx: &mut BackendConn<'_>,
    meta: BackupHoldBatch<'_>,
    histories: &[ChangeCursor],
    budget: &HoldWriteBudget,
) -> Result<(), PortError> {
    let scoped = i32::from(meta.scoped_export);
    match tx {
        BackendConn::Sqlite(conn) => {
            // SQLite caps bind parameters; 64 rows * 10 cols = 640 binds/batch.
            for chunk in histories.chunks(64) {
                budget.check()?;
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "INSERT INTO backup_holds (
                        backup_id, space_id, history_incarnation, owner_installation_id,
                        phase, cutoff_seq, witness_json, created_at_ms, owner_generation, scoped_export
                    ) ",
                );
                let mut witnesses = Vec::with_capacity(chunk.len());
                for cur in chunk {
                    witnesses.push(encode_hold_witness(meta.installation_id, cur)?);
                }
                qb.push_values(chunk.iter().zip(witnesses.iter()), |mut b, (cur, wjson)| {
                    b.push_bind(meta.backup_id.as_str())
                        .push_bind(cur.scope.space_id.as_str())
                        .push_bind(cur.scope.incarnation.as_bytes().as_slice())
                        .push_bind(meta.installation_id.as_str())
                        .push("'holding'")
                        .push_bind(cur.after.get() as i64)
                        .push_bind(wjson.as_str())
                        .push_bind(meta.created_at_ms)
                        .push_bind(meta.generation.as_str())
                        .push_bind(scoped);
                });
                qb.build()
                    .persistent(false)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_insert_backup_hold", err.to_string())
                    })?;
            }
        }
        BackendConn::Postgres(conn) => {
            let mut space_ids = Vec::with_capacity(histories.len());
            let mut incarnations = Vec::with_capacity(histories.len());
            let mut cutoffs = Vec::with_capacity(histories.len());
            let mut witnesses = Vec::with_capacity(histories.len());
            for cur in histories {
                space_ids.push(cur.scope.space_id.as_str());
                incarnations.push(cur.scope.incarnation.as_bytes().as_slice());
                cutoffs.push(cur.after.get() as i64);
                witnesses.push(encode_hold_witness(meta.installation_id, cur)?);
            }
            sqlx::query(
                "INSERT INTO backup_holds (
                    backup_id, space_id, history_incarnation, owner_installation_id,
                    phase, cutoff_seq, witness_json, created_at_ms, owner_generation, scoped_export
                 )
                 SELECT $1, t.space_id, t.history_incarnation, $2,
                        'holding', t.cutoff_seq, t.witness_json, $3, $4, $5
                 FROM UNNEST($6::text[], $7::bytea[], $8::bigint[], $9::text[])
                      AS t(space_id, history_incarnation, cutoff_seq, witness_json)",
            )
            .bind(meta.backup_id.as_str())
            .bind(meta.installation_id.as_str())
            .bind(meta.created_at_ms)
            .bind(meta.generation.as_str())
            .bind(scoped)
            .bind(&space_ids)
            .bind(&incarnations)
            .bind(&cutoffs)
            .bind(&witnesses)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_backup_hold", err.to_string()))?;
        }
    }
    Ok(())
}

pub(super) async fn delete_backup_hold_rows(
    store: &CanonicalStore,
    owner: &mut HoldOwnership,
    backup_id: &BackupId,
    generation: &ArtifactId,
    expected_count: Option<u64>,
) -> Result<(), PortError> {
    let bid = backup_id.clone();
    let generation = generation.clone();
    let deadline = tokio::time::Instant::now() + BACKUP_CLEANUP_GRACE;
    let budget = HoldWriteBudget {
        deadline,
        cancellation: None,
    };
    owner
        .with_write_tx(store, budget, |tx| {
            Box::pin(async move {
                let sql = "DELETE FROM backup_holds WHERE backup_id = $1 AND owner_generation = $2";
                let deleted = on_backend!(tx, |conn| {
                    sqlx::query(sql)
                        .bind(bid.as_str())
                        .bind(generation.as_str())
                        .execute(&mut **conn)
                        .await
                        .map(|r| r.rows_affected())
                })
                .map_err(|err| {
                    internal_not_committed("delete_owned_backup_hold", err.to_string())
                })?;
                if expected_count.is_some_and(|expected| deleted != expected) {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                Ok(())
            })
        })
        .await
}

pub(super) async fn validate_restore_cursor_tx(
    tx: &mut BackendConn<'_>,
    target: &ChangeCursor,
) -> Result<LeaseEpoch, PortError> {
    let space_rec = load_space_record_for_update_opt(tx, &target.scope.space_id)
        .await?
        .ok_or(DomainError::ResourceNotFound)?;

    // Restore MUST rotate HistoryIncarnation so old external tokens/receipts at >= ceiling are invalidated.
    if target.scope.incarnation == space_rec.scope.incarnation {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    if target.after != space_rec.last_seq {
        return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
    }

    require_command_end_tx(tx, &space_rec.scope, target.after).await?;

    // Check no active backup hold on this Space.
    let hold_exists: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar("SELECT 1 FROM backup_holds WHERE space_id = ? LIMIT 1")
                .bind(target.scope.space_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_restore_check_hold", err.to_string())
                })?
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar("SELECT 1::BIGINT FROM backup_holds WHERE space_id = $1 LIMIT 1")
                .bind(target.scope.space_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_restore_check_hold", err.to_string()))?
        }
    };
    if hold_exists.is_some() {
        return Err(unavailable_retryable(
            "restore_blocked_by_backup_hold",
            "cannot restore Space cursors while a backup hold is active",
            Duration::from_millis(100),
        ));
    }

    Ok(space_rec.active_epoch.checked_next()?)
}

fn provisional_cleanup_queries(space_filter: &str) -> [String; 6] {
    const IS_PUB_GC: &str = "reason = 'gc' AND substr(retirement_id, 1, 4) = 'pub_'";
    const IS_R_PUB_GC: &str = "r.reason = 'gc' AND substr(r.retirement_id, 1, 4) = 'pub_'";
    // Compute deletable provisional `(space_id, publication_id)` pairs via
    // `(staging UNION pub_* retiring) EXCEPT non-pub_* targets` so both SQLite
    // and PostgreSQL build the candidate set once with primary-key seeks and
    // avoid quadratic `NOT IN` scans when many protected retirements exist.
    let candidate_pubs = format!(
        "SELECT p.space_id, p.publication_id
         FROM blob_publications p
         WHERE p.space_id {space_filter} AND p.state = 'staging'
         UNION
         SELECT p.space_id, p.publication_id
         FROM blob_retirements r
         JOIN blob_retirement_targets t
           ON t.space_id = r.space_id AND t.retirement_id = r.retirement_id
         JOIN blob_publications p
           ON p.space_id = t.space_id AND p.publication_id = t.publication_id
         WHERE r.space_id {space_filter}
           AND {IS_R_PUB_GC}
           AND p.state = 'retiring'
         EXCEPT
         SELECT t.space_id, t.publication_id
         FROM blob_retirements r
         JOIN blob_retirement_targets t
           ON t.space_id = r.space_id AND t.retirement_id = r.retirement_id
         WHERE r.space_id {space_filter}
           AND NOT ({IS_R_PUB_GC})"
    );
    [
        format!(
            "DELETE FROM blob_parts
             WHERE space_id {space_filter}
               AND (space_id, publication_id) IN ({candidate_pubs})"
        ),
        format!(
            "DELETE FROM blob_publications
             WHERE space_id {space_filter}
               AND (space_id, publication_id) IN ({candidate_pubs})"
        ),
        format!(
            "DELETE FROM blob_retirement_targets
             WHERE space_id {space_filter}
               AND EXISTS (
                   SELECT 1 FROM blob_retirements r
                   WHERE r.space_id = blob_retirement_targets.space_id
                     AND r.retirement_id = blob_retirement_targets.retirement_id
                     AND {IS_R_PUB_GC}
               )"
        ),
        format!(
            "DELETE FROM blob_gc_retries
             WHERE space_id {space_filter}
               AND EXISTS (
                   SELECT 1 FROM blob_retirements r
                   WHERE r.space_id = blob_gc_retries.space_id
                     AND r.retirement_id = blob_gc_retries.retirement_id
                     AND {IS_R_PUB_GC}
               )"
        ),
        format!(
            "DELETE FROM blob_retirements
             WHERE space_id {space_filter} AND {IS_PUB_GC}"
        ),
        format!(
            "UPDATE blob_catalog
             SET blob_state = 'retired'
             WHERE space_id {space_filter}
               AND admission_state = 'open'
               AND blob_state = 'staging'
               AND ref_count = 0
               AND current_publication_id IS NULL"
        ),
    ]
}

/// Strip in-flight provisional upload discards (`pub_*`) and their `staging` /
/// `retiring` publications across the restored Space set in one batched step
/// before per-Space cursor rotation.
pub(super) async fn clear_provisional_uploads_tx(
    tx: &mut BackendConn<'_>,
    restored: &[ChangeCursor],
) -> Result<(), PortError> {
    if restored.is_empty() {
        return Ok(());
    }
    let has_provisional: bool = on_backend!(tx, |conn| {
        sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM blob_retirements
                 WHERE reason = 'gc' AND substr(retirement_id, 1, 4) = 'pub_'
             ) OR EXISTS(
                 SELECT 1 FROM blob_publications
                 WHERE state = 'staging'
             ) OR EXISTS(
                 SELECT 1 FROM blob_catalog
                 WHERE admission_state = 'open'
                   AND blob_state = 'staging'
                   AND ref_count = 0
                   AND current_publication_id IS NULL
             )",
        )
        .fetch_one(&mut **conn)
        .await
    })
    .map_err(|err| internal_not_committed("restore_probe_provisional_pub", err.to_string()))?;
    if !has_provisional {
        return Ok(());
    }

    // Delete provisional publications (`staging` or `retiring` owned exclusively by a
    // `pub_*` discard) and their parts BEFORE deleting the `pub_*` retirement rows so
    // the target subqueries see them and foreign keys stay satisfied. Non-correlated
    // `(space_id, publication_id) [NOT] IN (...)` subqueries evaluate the retirement
    // target sets once per batch (all columns are NOT NULL primary-key columns).

    match tx {
        BackendConn::Postgres(conn) => {
            let space_ids: Vec<&str> = restored
                .iter()
                .map(|cur| cur.scope.space_id.as_str())
                .collect();
            for sql in provisional_cleanup_queries("= ANY($1)") {
                sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .bind(&space_ids)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("restore_clear_provisional_pub", err.to_string())
                    })?;
            }
        }
        BackendConn::Sqlite(conn) => {
            for chunk in restored.chunks(500) {
                let placeholders = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                for sql in provisional_cleanup_queries(&format!("IN ({placeholders})")) {
                    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
                    for cur in chunk {
                        query = query.bind(cur.scope.space_id.as_str());
                    }
                    query.execute(&mut **conn).await.map_err(|err| {
                        internal_not_committed("restore_clear_provisional_pub", err.to_string())
                    })?;
                }
            }
        }
    }
    Ok(())
}

pub(super) async fn apply_restore_cursor_tx(
    tx: &mut BackendConn<'_>,
    target: &ChangeCursor,
    next_epoch: LeaseEpoch,
) -> Result<bool, PortError> {
    use crate::schema::manifest::{CANONICAL_TABLES, HistoryIncarnationPolicy};

    let next_epoch_i64 = next_epoch.get() as i64;
    let sid = target.scope.space_id.as_str();
    let new_inc = target.scope.incarnation.as_bytes().as_slice();

    let mut rebound_retirements = false;

    for table in CANONICAL_TABLES {
        match table.history_incarnation {
            HistoryIncarnationPolicy::None | HistoryIncarnationPolicy::PreserveOnRestore => {}
            HistoryIncarnationPolicy::MustBeEmptyOnRestore => {
                // Verified hold-free by `prepare_restore_cursor_tx` prior to rotation.
            }
            HistoryIncarnationPolicy::DeleteOnRestore => {
                let delete_table = format!("DELETE FROM {} WHERE space_id = $1", table.name);
                on_backend!(tx, |conn| {
                    sqlx::query(sqlx::AssertSqlSafe(delete_table.as_str()))
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map(|_| ())
                })
                .map_err(|err| internal_not_committed("restore_clear_receipts", err.to_string()))?;
                if table.name == "command_receipts" {
                    on_backend!(tx, |conn| {
                        sqlx::query(
                            "DELETE FROM payload_owners
                             WHERE space_id = $1 AND payload_kind = 'command_receipt'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map(|_| ())
                    })
                    .map_err(|err| {
                        internal_not_committed("restore_clear_receipt_owners", err.to_string())
                    })?;
                    on_backend!(tx, |conn| {
                        sqlx::query(
                            "DELETE FROM change_payloads
                             WHERE space_id = $1 AND codec = 'receipt_detail_v1'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map(|_| ())
                    })
                    .map_err(|err| {
                        internal_not_committed("restore_clear_receipt_payloads", err.to_string())
                    })?;
                }
            }
            HistoryIncarnationPolicy::RebindOnRestore => {
                let sql = format!(
                    "UPDATE {} SET history_incarnation = $1 WHERE space_id = $2",
                    table.name
                );
                let affected = on_backend!(tx, |conn| {
                    sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                        .bind(new_inc)
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map(|r| r.rows_affected())
                })
                .map_err(|err| internal_not_committed("restore_rebind_inc", err.to_string()))?;
                if table.name == "blob_retirements" {
                    rebound_retirements |= affected > 0;
                }
            }
            HistoryIncarnationPolicy::SpaceRoot => {
                // Updated last after all child history tables are rebound.
            }
        }
    }

    for table in CANONICAL_TABLES {
        if matches!(
            table.history_incarnation,
            HistoryIncarnationPolicy::SpaceRoot
        ) {
            let sql = format!(
                "UPDATE {} SET history_incarnation = $1, active_epoch = $2 WHERE space_id = $3",
                table.name
            );
            on_backend!(tx, |conn| {
                sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                    .bind(new_inc)
                    .bind(next_epoch_i64)
                    .bind(sid)
                    .execute(&mut **conn)
                    .await
                    .map(|_| ())
            })
            .map_err(|err| internal_not_committed("restore_update_space", err.to_string()))?;
        }
    }

    Ok(rebound_retirements)
}

// Stage the replacement in private memory. A read or validation error must roll
// back the SQL rotation before any subscriber can observe the new history.
pub(super) async fn load_restored_room_fences(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    fences: &RoomFenceTable,
) -> Result<(), PortError> {
    const PAGE_SIZE: i64 = 256;
    const LOAD_FIRST_PAGE: &str = "SELECT note_id, lease_epoch, room_state
        FROM collab_sessions
        WHERE space_id = $1 AND room_state <> 'closed'
        ORDER BY note_id ASC
        LIMIT $2";
    const LOAD_NEXT_PAGE: &str = "SELECT note_id, lease_epoch, room_state
        FROM collab_sessions
        WHERE space_id = $1 AND room_state <> 'closed' AND note_id > $2
        ORDER BY note_id ASC
        LIMIT $3";
    let mut after: Option<String> = None;
    loop {
        let rows: Vec<(String, i64, String)> = match &after {
            None => on_backend!(tx, |conn| {
                sqlx::query_as(LOAD_FIRST_PAGE)
                    .bind(scope.space_id.as_str())
                    .bind(PAGE_SIZE)
                    .fetch_all(&mut **conn)
                    .await
            }),
            Some(cursor) => on_backend!(tx, |conn| {
                sqlx::query_as(LOAD_NEXT_PAGE)
                    .bind(scope.space_id.as_str())
                    .bind(cursor.as_str())
                    .bind(PAGE_SIZE)
                    .fetch_all(&mut **conn)
                    .await
            }),
        }
        .map_err(|err| internal_not_committed("restore_load_room_fences", err.to_string()))?;

        let count = rows.len() as i64;
        for (note_raw, epoch, state) in rows {
            let note = notarium_core::ids::NoteId::parse(&note_raw)
                .map_err(|_| internal_not_committed("corrupt_collab_note", "invalid NoteId"))?;
            let epoch = LeaseEpoch::new(u64::try_from(epoch).map_err(|_| {
                internal_not_committed("corrupt_collab_lease", "negative lease_epoch")
            })?)?;
            fences
                .seed_persisted_room(scope, &note, epoch, state == "active")
                .await?;
            fences.set_room_fenced(&scope.space_id, &note, state == "fenced");
            after = Some(note_raw);
        }
        if count < PAGE_SIZE {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod hold_sql_tests {
    use super::*;

    #[tokio::test]
    async fn cancellation_stops_hold_checks_and_inserts_before_the_next_space() {
        use crate::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
        use notarium_core::{
            auth::SpaceKind,
            epoch::DataRoot,
            ids::{FolderId, PrincipalId, SpaceSeq},
        };
        use std::sync::atomic::AtomicUsize;

        let root =
            std::env::temp_dir().join(crate::codec::new_prefixed_hex_id("hold-test-").unwrap());
        fs::create_dir(&root).unwrap();
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            DataRoot::new(&root),
        ))
        .await
        .unwrap();
        for id in 1..=65_u8 {
            store
                .create_space(CreateSpaceSpec {
                    space_id: SpaceId::from_bytes([id; 16]),
                    incarnation: HistoryIncarnation::from_bytes([id; 16]),
                    root_folder_id: FolderId::from_bytes([id; 16]),
                    slug: format!("space-{id}"),
                    kind: SpaceKind::Shared,
                    owner: PrincipalId::from_bytes([id; 16]),
                    active_epoch: LeaseEpoch::new(1).unwrap(),
                    initial_last_seq: SpaceSeq::ZERO,
                    created_at: None,
                })
                .await
                .unwrap();
        }
        let SqlDriverState::Sqlite { writer, .. } = &store.inner.sql else {
            unreachable!()
        };
        for during_scan in [true, false] {
            let cancellation = Cancellation::default();
            let inserted = Arc::new(AtomicUsize::new(0));
            {
                let mut guard = writer.lock().await;
                let conn = guard.as_mut().unwrap();
                let cancel = cancellation.clone();
                let writes = inserted.clone();
                if during_scan {
                    // The purge probe cancels the caller before any retirement probe
                    // or hold batch runs; shadowing `blob_retirements` without its
                    // indexed-by index ensures reaching that probe fails the test.
                    conn.lock_handle()
                        .await
                        .unwrap()
                        .set_update_hook(move |row| {
                            if row.table == "backup_holds" {
                                writes.fetch_add(1, Ordering::SeqCst);
                            }
                        });
                    conn.lock_handle()
                        .await
                        .unwrap()
                        .create_collation("cancel_on_read", move |left, right| {
                            cancel.cancel();
                            left.cmp(right)
                        })
                        .unwrap();
                    sqlx::raw_sql(
                        "CREATE TEMP TABLE pending_purges(space_id TEXT, phase TEXT COLLATE cancel_on_read);
                         CREATE INDEX temp.idx_pending_purges_incomplete ON pending_purges(space_id);
                         INSERT INTO pending_purges SELECT MAX(space_id), 'completed' FROM spaces;
                         CREATE TEMP TABLE blob_retirements(space_id TEXT);",
                    )
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                } else {
                    sqlx::raw_sql(
                        "DROP TABLE temp.pending_purges;
                         DROP TABLE temp.blob_retirements;",
                    )
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                    conn.lock_handle()
                        .await
                        .unwrap()
                        .set_update_hook(move |row| {
                            if row.table == "backup_holds" {
                                writes.fetch_add(1, Ordering::SeqCst);
                                cancel.cancel();
                            }
                        });
                }
            }
            let result = open_cas_hold(
                store.clone(),
                BackupId::from_bytes([3; 16]),
                None,
                cancellation.clone(),
                tokio::time::Instant::now() + Duration::from_secs(30),
            )
            .await;
            assert!(cancellation.is_cancelled());
            assert!(matches!(
                result,
                Err(PortError::Cancelled(e)) if e.effect() == CommitEffect::NotCommitted
            ));
            assert_eq!(
                inserted.load(Ordering::SeqCst),
                if during_scan { 0 } else { 64 }
            );
            let mut guard = writer.lock().await;
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM backup_holds")
                .fetch_one(guard.as_mut().unwrap())
                .await
                .unwrap();
            assert_eq!(count, 0);
        }
        drop(store);
        runtime.shutdown().await.unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn clear_provisional_uploads_handles_standalone_staging_catalog_and_scales_linearly() {
        use notarium_core::{
            ids::{HistoryIncarnation, SpaceId, SpaceSeq},
            model::HistoryScope,
        };
        use rusqlite::{Connection, StatementStatus};
        use sqlx::Connection as _;

        // 1. Standalone zero-ref staging `blob_catalog` row (no publications, no
        //    `pub_*` retirement) must still trigger the probe and flip to `retired`.
        let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(crate::schema::SQLITE_BASELINE_DDL)
            .execute(&mut conn)
            .await
            .unwrap();
        let space = SpaceId::from_bytes([4; 16]);
        let inc = HistoryIncarnation::from_bytes([5; 16]);
        let digest = [9u8; 32];
        sqlx::query(
            "INSERT INTO spaces(space_id,history_incarnation,root_folder_id,slug,slug_fold,
                space_kind,owner_id,lifecycle_state,active_epoch,last_seq,erasure_batch_seq,
                settings_json,created_at_sec,created_at_nsec)
             VALUES($1,$2,'f','s','s','shared','owner','active',1,0,0,'{}',0,0)",
        )
        .bind(space.as_str())
        .bind(inc.as_bytes().as_slice())
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO blob_catalog(space_id,content_blake3,raw_size,compressed_size,ref_count,
                current_publication_id,admission_state,blob_state,touched_at_ms,quarantined_at_ms)
             VALUES($1,$2,10,10,0,NULL,'open','staging',100,NULL)",
        )
        .bind(space.as_str())
        .bind(digest.as_slice())
        .execute(&mut conn)
        .await
        .unwrap();
        let mut tx = conn.begin().await.unwrap();
        let mut backend = BackendConn::Sqlite(&mut tx);
        let cursor = ChangeCursor {
            scope: HistoryScope {
                space_id: space.clone(),
                incarnation: inc,
            },
            after: SpaceSeq::ZERO,
        };
        clear_provisional_uploads_tx(&mut backend, &[cursor])
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let state: String = sqlx::query_scalar(
            "SELECT blob_state FROM blob_catalog WHERE space_id = $1 AND content_blake3 = $2",
        )
        .bind(space.as_str())
        .bind(digest.as_slice())
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(state, "retired");

        // 2. EXCEPT-based cleanup scales linearly on 1,000 provisional `retiring`
        //    publications even when 500 of them are simultaneously protected by
        //    non-`pub_*` purge/GC retirements (where composite `NOT IN` degrades to O(N^2)).
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute_batch(
            "INSERT INTO spaces VALUES('s',zeroblob(16),'f','s','s','shared','o','active',1,0,0,'{}',0,0);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
             INSERT INTO blob_publications(space_id,publication_id,content_blake3,owner_epoch,codec,state,
                 manifest_sealed,part_count,raw_size,compressed_size,created_at_ms,updated_at_ms)
             SELECT 's','pub_'||i,zeroblob(32),1,'local_zstd_v1','retiring',0,1,10,10,1,1 FROM n;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
             INSERT INTO blob_parts(space_id,publication_id,part_index,raw_size,compressed_size,
                 part_blake3,physical_key,observed_version_id,upload_confirmed)
             SELECT 's','pub_'||i,0,10,10,zeroblob(32),'k'||i,NULL,1 FROM n;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
             INSERT INTO blob_retirements(space_id,retirement_id,history_incarnation,owner_epoch,
                 reason,purge_id,status,created_at_ms,completed_at_ms)
             SELECT 's','pub_'||i,zeroblob(16),1,'gc',NULL,'pending',1,NULL FROM n;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
             INSERT INTO blob_retirement_targets(space_id,retirement_id,publication_id,part_index,
                 content_blake3,codec,physical_key,marker_verified,data_version_ids_json,
                 versions_deleted,target_completed)
             SELECT 's','pub_'||i,'pub_'||i,0,zeroblob(32),'local_zstd_v1','k'||i,0,NULL,0,0 FROM n;
             WITH RECURSIVE p(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM p WHERE i<500)
             INSERT INTO blob_retirements(space_id,retirement_id,history_incarnation,owner_epoch,
                 reason,purge_id,status,created_at_ms,completed_at_ms)
             SELECT 's','purge_keep_'||i,zeroblob(16),1,'purge','p'||i,'pending',1,NULL FROM p;
             WITH RECURSIVE p(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM p WHERE i<500)
             INSERT INTO blob_retirement_targets(space_id,retirement_id,publication_id,part_index,
                 content_blake3,codec,physical_key,marker_verified,data_version_ids_json,
                 versions_deleted,target_completed)
             SELECT 's','purge_keep_'||i,'pub_'||i,0,zeroblob(32),'local_zstd_v1','k'||i,0,NULL,0,0 FROM p;",
        )
        .unwrap();
        let mut total_vm_steps = 0_i32;
        for sql in provisional_cleanup_queries("IN (?1)") {
            let mut stmt = db.prepare(&sql).unwrap();
            stmt.execute(["s"]).unwrap();
            total_vm_steps += stmt.get_status(StatementStatus::VmStep);
        }
        assert!(
            total_vm_steps < 1_000_000,
            "provisional cleanup should avoid O(N^2) scans with 500 protected rows, took {total_vm_steps} VM steps"
        );
        let remaining_pubs: i64 = db
            .query_row("SELECT COUNT(*) FROM blob_publications", [], |r| r.get(0))
            .unwrap();
        let remaining_parts: i64 = db
            .query_row("SELECT COUNT(*) FROM blob_parts", [], |r| r.get(0))
            .unwrap();
        let remaining_rets: i64 = db
            .query_row("SELECT COUNT(*) FROM blob_retirements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining_pubs, 500);
        assert_eq!(remaining_parts, 500);
        assert_eq!(remaining_rets, 500);
    }

    #[test]
    fn incomplete_pending_purges_probe_uses_partial_index_in_constant_steps() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys = OFF;
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<10000)
             INSERT INTO pending_purges(
                 space_id, purge_id, history_incarnation, actor_id, idempotency_key, command_hash,
                 old_note_id, new_note_id, new_note_rev_id, canonical_seq, phase,
                 retirement_ids_json, sanitized_response_msgpack, last_safe_error,
                 created_at_ms, updated_at_ms
             )
             SELECT 's1', printf('purge_%05d', n), zeroblob(16), 'actor', printf('k_%05d', n),
                    zeroblob(32), 'n1', NULL, NULL, 1, 'completed', '[]', X'', NULL, 0, 0
             FROM seq;",
        )
        .unwrap();
        for analyze in [false, true] {
            if analyze {
                db.execute_batch("ANALYZE").unwrap();
            }
            let mut stmt = db.prepare(SQLITE_INCOMPLETE_PURGES).unwrap();
            let blocked: bool = stmt.query_row([], |row| row.get(0)).unwrap();
            assert!(!blocked);
            let steps = stmt.get_status(rusqlite::StatementStatus::VmStep);
            assert!(
                steps < 100,
                "expected O(1) partial-index probe (analyze={analyze}), got {steps} VM steps"
            );
        }
    }
}
