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
                          FROM spaces ORDER BY space_id LIMIT $1 FOR UPDATE";
    let limit = MAX_BACKUP_SPACES as i64 + 1;
    match tx {
        BackendConn::Sqlite(conn) => {
            let query = match scope {
                Some(scope) => {
                    sqlx::query_as(include_str!("hold_space.sql")).bind(scope.space_id.as_str())
                }
                None => sqlx::query_as(ALL).bind(limit),
            };
            query.fetch_all(&mut **conn).await
        }
        BackendConn::Postgres(conn) => {
            let query = match scope {
                Some(scope) => {
                    sqlx::query_as(concat!(include_str!("hold_space.sql"), " FOR UPDATE"))
                        .bind(scope.space_id.as_str())
                }
                None => sqlx::query_as(PG_ALL).bind(limit),
            };
            query.fetch_all(&mut **conn).await
        }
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

async fn has_any_incomplete_pending_purges_tx(tx: &mut BackendConn<'_>) -> Result<bool, PortError> {
    const SQL: &str = "SELECT EXISTS (SELECT 1 FROM pending_purges WHERE phase <> 'completed')";
    on_backend!(tx, |conn| {
        sqlx::query_scalar(SQL).fetch_one(&mut **conn).await
    })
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
            HistoryIncarnationPolicy::None => {}
            HistoryIncarnationPolicy::MustBeEmptyOnRestore => {
                // Verified hold-free by `prepare_restore_cursor_tx` prior to rotation.
            }
            HistoryIncarnationPolicy::DeleteOnRestore => match tx {
                BackendConn::Sqlite(conn) => {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "DELETE FROM {} WHERE space_id = ?",
                        table.name
                    )))
                    .bind(sid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_restore_clear_receipts", err.to_string())
                    })?;
                    if table.name == "command_receipts" {
                        sqlx::query(
                            "DELETE FROM payload_owners
                             WHERE space_id = ? AND payload_kind = 'command_receipt'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed(
                                "sqlite_restore_clear_receipt_owners",
                                err.to_string(),
                            )
                        })?;
                        sqlx::query(
                            "DELETE FROM change_payloads
                             WHERE space_id = ? AND codec = 'receipt_detail_v1'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed(
                                "sqlite_restore_clear_receipt_payloads",
                                err.to_string(),
                            )
                        })?;
                    }
                }
                BackendConn::Postgres(conn) => {
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "DELETE FROM {} WHERE space_id = $1",
                        table.name
                    )))
                    .bind(sid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("pg_restore_clear_receipts", err.to_string())
                    })?;
                    if table.name == "command_receipts" {
                        sqlx::query(
                            "DELETE FROM payload_owners
                             WHERE space_id = $1 AND payload_kind = 'command_receipt'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed(
                                "pg_restore_clear_receipt_owners",
                                err.to_string(),
                            )
                        })?;
                        sqlx::query(
                            "DELETE FROM change_payloads
                             WHERE space_id = $1 AND codec = 'receipt_detail_v1'",
                        )
                        .bind(sid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed(
                                "pg_restore_clear_receipt_payloads",
                                err.to_string(),
                            )
                        })?;
                    }
                }
            },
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
    const LOAD_FENCES: &str = "SELECT note_id, lease_epoch, room_state FROM collab_sessions WHERE space_id = $1 AND room_state <> 'closed'";
    let rows: Vec<(String, i64, String)> = on_backend!(tx, |conn| {
        sqlx::query_as(LOAD_FENCES)
            .bind(scope.space_id.as_str())
            .fetch_all(&mut **conn)
            .await
    })
    .map_err(|err| internal_not_committed("restore_load_room_fences", err.to_string()))?;

    for (note, epoch, state) in rows {
        let note = notarium_core::ids::NoteId::parse(&note)
            .map_err(|_| internal_not_committed("corrupt_collab_note", "invalid NoteId"))?;
        let epoch = LeaseEpoch::new(u64::try_from(epoch).map_err(|_| {
            internal_not_committed("corrupt_collab_lease", "negative lease_epoch")
        })?)?;
        fences
            .seed_persisted_room(scope, &note, epoch, state == "active")
            .await?;
        fences.set_room_fenced(&scope.space_id, &note, state == "fenced");
    }
    Ok(())
}

#[cfg(test)]
mod witness_tests {
    use super::*;
    use notarium_core::ids::SpaceSeq;

    fn spool_with_witness(wire: &[u8], include_clear: bool) -> Vec<u8> {
        let mut spool = POSTGRES_SPOOL_V1_MAGIC.to_vec();
        spool.extend_from_slice(&CANONICAL_SCHEMA_VERSION.to_be_bytes());
        spool.extend_from_slice(manifest_checksum().as_bytes());
        spool.extend_from_slice(&(wire.len() as u32).to_be_bytes());
        spool.extend_from_slice(wire);
        spool.extend_from_slice(&(CANONICAL_TABLES.len() as u32).to_be_bytes());
        for table in CANONICAL_TABLES {
            spool.extend_from_slice(&(table.name.len() as u16).to_be_bytes());
            spool.extend_from_slice(table.name.as_bytes());
            spool.extend_from_slice(&(table.columns.len() as u16).to_be_bytes());
            let clear = table.name == "space_schema_clears" && include_clear;
            if clear {
                spool.push(1);
                for value in [b"space".as_slice(), &[1; 16][..]] {
                    spool.push(1);
                    spool.extend_from_slice(&(value.len() as u64).to_be_bytes());
                    spool.extend_from_slice(&(value.len() as u32).to_be_bytes());
                    spool.extend_from_slice(value);
                }
                spool.push(1);
                spool.extend_from_slice(&1u64.to_be_bytes());
            }
            spool.push(0);
            spool.extend_from_slice(&u64::from(clear).to_be_bytes());
        }
        let digest = blake3::hash(&spool);
        spool.extend_from_slice(digest.as_bytes());
        spool
    }

    #[test]
    fn streaming_pg_budget_counts_only_the_current_row() {
        let wire = encode_pg_witness(&BackupWitness {
            installation: InstallationId::from_bytes([1; 16]),
            schema_version: CANONICAL_SCHEMA_VERSION,
            canaries: Vec::new(),
            histories: Vec::new(),
        })
        .unwrap();
        let data = spool_with_witness(&wire, true);
        let len = data.len() as u64;
        let size = (size_of::<Vec<PostgresSpoolValue>>()
            + 3 * size_of::<PostgresSpoolValue>()
            + b"space".len()
            + 16) as u64;
        let scan = |limit| {
            scan_postgres_spool_v1(&data[..], len, len, limit, |table, row| {
                assert_eq!(table.name, "space_schema_clears");
                assert_eq!(row.len(), 3);
                Ok(())
            })
        };
        scan(size).unwrap();
        assert!(
            matches!(scan(size-1), Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded)
        );
    }

    #[test]
    fn full_pg_witness_round_trips_with_a_smaller_row_budget() {
        let mut witness = BackupWitness {
            installation: InstallationId::from_bytes([255; 16]),
            schema_version: CANONICAL_SCHEMA_VERSION,
            canaries: Vec::new(),
            histories: (0..MAX_BACKUP_SPACES)
                .map(|index| ChangeCursor {
                    scope: HistoryScope {
                        space_id: SpaceId::from_bytes((index as u128).to_be_bytes()),
                        incarnation: HistoryIncarnation::from_bytes([255; 16]),
                    },
                    after: SpaceSeq::new(i64::MAX as u64).unwrap(),
                })
                .collect(),
        };
        let wire = encode_pg_witness(&witness).unwrap();
        let spool = spool_with_witness(&wire, false);
        let len = spool.len() as u64;
        assert!(wire.len() > 4 * 1024 * 1024);
        let decoded = scan_postgres_spool_v1(&spool[..], len, len, 1024, |_, _| Ok(())).unwrap();
        assert_eq!(decoded.histories, witness.histories);
        witness.histories.push(witness.histories[0].clone());
        assert!(encode_pg_witness(&witness).is_err());
    }
}

#[cfg(test)]
mod sqlite_sync_tests {
    use super::*;
    use crate::dialect::sqlite::{
        open_rusqlite_checkpoint_connection, open_sqlite_writer_connection,
    };

    #[test]
    fn backup_probes_skip_completed_retirements_and_private_upload_discards() {
        for spaces in [1, 64] {
            let db = rusqlite::Connection::open_in_memory().unwrap();
            db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
                .unwrap();
            db.execute(
                "WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i+1<?1)
                 INSERT INTO spaces SELECT 's'||i,zeroblob(16),'root','s'||i,'s'||i,
                    'shared','owner','active',1,0,0,'{}',0,0 FROM n",
                [spaces],
            )
            .unwrap();
            db.execute(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100000)
                 INSERT INTO blob_retirements SELECT 's'||(i%?1),'ret_'||i,zeroblob(16),
                    1,'gc',NULL,'completed',0,1 FROM n",
                [spaces],
            )
            .unwrap();
            if spaces > 1 {
                db.execute_batch(
                    "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
                     INSERT INTO blob_retirements SELECT 's0','pub_'||i,zeroblob(16),
                        1,'gc',NULL,'pending',0,NULL FROM n",
                )
                .unwrap();
            }
            for analyzed in [false, true] {
                if analyzed {
                    db.execute_batch("ANALYZE").unwrap();
                }
                let check = |pending| {
                    for (sql, space, expected) in [
                        (SQLITE_CUT_RETIREMENTS, None, pending),
                        (SQLITE_SPACE_RETIREMENTS, Some("s0"), pending),
                        (SQLITE_SPACE_RETIREMENTS, Some("s1"), false),
                    ] {
                        let mut probe = db.prepare(sql).unwrap();
                        let found: bool = probe
                            .query_row(rusqlite::params_from_iter(space), |row| row.get(0))
                            .unwrap();
                        assert_eq!(found, expected);
                        let steps = probe.get_status(rusqlite::StatementStatus::VmStep);
                        assert!(
                            steps < 100,
                            "{steps} steps for {space:?}, {spaces} Spaces, analyzed={analyzed}"
                        );
                    }
                };
                check(false);
                for (id, reason) in [("ret_live", "gc"), ("pub_purge", "purge")] {
                    db.execute(
                        "INSERT INTO blob_retirements VALUES
                         ('s0',?1,zeroblob(16),1,?2,NULL,'pending',0,NULL)",
                        [id, reason],
                    )
                    .unwrap();
                    check(true);
                    db.execute(
                        "DELETE FROM blob_retirements WHERE space_id='s0' AND retirement_id=?1",
                        [id],
                    )
                    .unwrap();
                }
            }
        }
    }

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
                if during_scan {
                    // The purge probe cancels the caller before any retirement probe
                    // or hold batch runs.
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
                         INSERT INTO pending_purges SELECT MAX(space_id), 'completed' FROM spaces",
                    )
                    .execute(&mut *conn)
                    .await
                    .unwrap();
                } else {
                    sqlx::raw_sql("DROP TABLE temp.pending_purges")
                        .execute(&mut *conn)
                        .await
                        .unwrap();
                    let writes = inserted.clone();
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

    #[test]
    fn schema_warm_returns_while_an_exclusive_writer_owns_the_file() {
        let root =
            std::env::temp_dir().join(crate::codec::new_prefixed_hex_id("schema-warm-").unwrap());
        std::fs::create_dir(&root).unwrap();
        let path = root.join("main.sqlite");
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE data(v INTEGER);
             PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; INSERT INTO data VALUES(1);",
            )
            .unwrap();

        let reader = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader.busy_timeout(Duration::ZERO).unwrap();
        let blocked = reader
            .query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
            .unwrap_err();
        assert_eq!(
            blocked.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        let initial_timeout_ms = 30_000_u32;
        reader
            .busy_timeout(Duration::from_millis(initial_timeout_ms.into()))
            .unwrap();

        let (started, start) = mpsc::sync_channel(0);
        let (finished, finish) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started.send(()).unwrap();
            let result = warm_sqlite_backup_schema(
                &reader,
                &[
                    SQLITE_CUT_SCHEMA,
                    SQLITE_CUT_HISTORIES,
                    SQLITE_CUT_RETIREMENTS,
                ],
            );
            let restored: u32 = reader
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .unwrap();
            finished
                .send((result, restored, reader.is_autocommit()))
                .unwrap();
        });
        start.recv().unwrap();
        let observed = finish.recv_timeout(Duration::from_secs(3));
        // An unguarded schema read may still be waiting. Release its writer before joining.
        drop(writer);
        let joined = worker.join();
        std::fs::remove_dir_all(root).unwrap();
        joined.unwrap();
        let (result, timeout_ms, autocommit) = observed.expect("schema warm waited for the writer");
        result.unwrap();
        assert_eq!(timeout_ms, initial_timeout_ms);
        assert!(autocommit);
    }

    #[tokio::test]
    async fn disk_writers_and_checkpoint_request_full_hardware_sync() {
        let root = std::env::temp_dir().join(format!(
            "notarium-sync-{}",
            hex::encode(crate::codec::csprng_16().unwrap())
        ));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("main.sqlite");
        let mut sql = open_sqlite_writer_connection(&path).await.unwrap();
        const FLAGS: &str =
            "SELECT synchronous, fullfsync FROM pragma_synchronous, pragma_fullfsync";
        let flags: (i64, i64) = sqlx::query_as(FLAGS).fetch_one(&mut sql).await.unwrap();
        assert_eq!(flags, (2, 1));
        let target = root.join("backup.sqlite");
        std::fs::File::create(&target).unwrap();
        for conn in [
            open_rusqlite_checkpoint_connection(&path).unwrap(),
            open_sqlite_backup_destination(&target).unwrap(),
        ] {
            let flags: (i64, i64) = conn
                .query_row(FLAGS, [], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(flags, (2, 1));
        }
        sqlx::Connection::close(sql).await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
