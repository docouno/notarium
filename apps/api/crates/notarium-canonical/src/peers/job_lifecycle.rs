use super::*;

#[cfg(any(test, feature = "test-support"))]
impl CanonicalStore {
    /// Returns the joined `EXPLAIN QUERY PLAN` (SQLite) or `EXPLAIN (COSTS OFF)`
    /// (PostgreSQL, with `SET LOCAL enable_seqscan = off`) output for the exact
    /// production `list_jobs` page SQL.
    pub async fn explain_list_jobs_plan_for_test(
        &self,
        space_id: &SpaceId,
        base_cut: SpaceSeq,
        caller_mask: i32,
        states: &[JobState],
        after_key: Option<(SpaceSeq, JobId)>,
        limit: u16,
    ) -> Result<String, PortError> {
        let space_str = space_id.as_str().to_owned();
        let base_cut_i64 = base_cut.get() as i64;
        let states_owned = states.to_vec();
        let after_owned = after_key.map(|(s, id)| (s.get() as i64, id.as_str().to_owned()));
        let fetch_limit = i64::from(limit) + 1;
        self.with_read_tx(|tx| {
            Box::pin(async move {
                let state_strs = unique_job_state_strs(&states_owned);
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
                        push_sqlite_jobs_page_sql(
                            &mut qb,
                            &space_str,
                            base_cut_i64,
                            caller_mask,
                            &state_strs,
                            after_owned.as_ref(),
                            fetch_limit,
                        );
                        let rows: Vec<(i64, i64, i64, String)> = qb
                            .build_query_as()
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_explain_list_jobs", err.to_string())
                            })?;
                        Ok(rows
                            .into_iter()
                            .map(|(_, _, _, detail)| detail)
                            .collect::<Vec<_>>()
                            .join("\n"))
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query("SET LOCAL enable_seqscan = off")
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_disable_seqscan", err)
                            })?;
                        let mut qb =
                            sqlx::QueryBuilder::<sqlx::Postgres>::new("EXPLAIN (COSTS OFF) ");
                        push_pg_jobs_page_sql(
                            &mut qb,
                            &space_str,
                            base_cut_i64,
                            caller_mask,
                            &state_strs,
                            after_owned.as_ref(),
                            fetch_limit,
                        );
                        let rows: Vec<String> = qb
                            .build_query_scalar()
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_list_jobs", err)
                            })?;
                        Ok(rows.join("\n"))
                    }
                }
            })
        })
        .await
    }

    /// Returns the joined `EXPLAIN QUERY PLAN` (SQLite) or `EXPLAIN (COSTS OFF)`
    /// (PostgreSQL, with `SET LOCAL enable_seqscan = off`) output for the exact
    /// production `job_progress_digest` SQL.
    pub async fn explain_job_progress_digest_plan_for_test(
        &self,
        space_id: &SpaceId,
        _caller_mask: i32,
    ) -> Result<String, PortError> {
        let space_str = space_id.as_str().to_owned();
        self.with_read_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
                        qb.push(SQLITE_JOB_PROGRESS_DIGEST_SQL);
                        let rows: Vec<(i64, i64, i64, String)> = qb
                            .build_query_as()
                            .bind(&space_str)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed(
                                    "sqlite_explain_job_progress_digest",
                                    err.to_string(),
                                )
                            })?;
                        Ok(rows
                            .into_iter()
                            .map(|(_, _, _, detail)| detail)
                            .collect::<Vec<_>>()
                            .join("\n"))
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query("SET LOCAL enable_seqscan = off")
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_disable_seqscan", err)
                            })?;
                        let mut qb =
                            sqlx::QueryBuilder::<sqlx::Postgres>::new("EXPLAIN (COSTS OFF) ");
                        qb.push(PG_JOB_PROGRESS_DIGEST_SQL);
                        let rows: Vec<String> = qb
                            .build_query_scalar()
                            .bind(&space_str)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_job_progress_digest", err)
                            })?;
                        Ok(rows.join("\n"))
                    }
                }
            })
        })
        .await
    }

    /// Returns the joined `EXPLAIN QUERY PLAN` (SQLite) or `EXPLAIN (COSTS OFF)`
    /// (PostgreSQL, with `SET LOCAL enable_seqscan = off`) output for the exact
    /// production `claim_next_job` candidate-selection SQL.
    pub async fn explain_claim_next_job_plan_for_test(
        &self,
        space_id: &SpaceId,
        now_ms: i64,
    ) -> Result<String, PortError> {
        let space_str = space_id.as_str().to_owned();
        self.with_read_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let mut sections = Vec::with_capacity(3);
                        let q_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
                            sqlx::AssertSqlSafe(format!(
                                "EXPLAIN QUERY PLAN {SQLITE_CLAIM_QUEUED_SQL}"
                            )),
                        )
                        .bind(&space_str)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_explain_claim_queued", err.to_string())
                        })?;
                        sections.extend(q_rows.into_iter().map(|(_, _, _, d)| d));

                        let p_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
                            sqlx::AssertSqlSafe(format!(
                                "EXPLAIN QUERY PLAN {SQLITE_CLAIM_EXPIRED_PROBE_SQL}"
                            )),
                        )
                        .bind(&space_str)
                        .bind(now_ms)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_explain_claim_probe", err.to_string())
                        })?;
                        sections.extend(p_rows.into_iter().map(|(_, _, _, d)| d));

                        let f_rows: Vec<(i64, i64, i64, String)> =
                            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                                "EXPLAIN QUERY PLAN {SQLITE_CLAIM_EXPIRED_FIFO_SQL}"
                            )))
                            .bind(&space_str)
                            .bind(now_ms)
                            .bind(i64::MAX)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_explain_claim_fifo", err.to_string())
                            })?;
                        sections.extend(f_rows.into_iter().map(|(_, _, _, d)| d));

                        Ok(sections.join("\n"))
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query("SET LOCAL enable_seqscan = off")
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                crate::runtime::pg_read_error("pg_explain_disable_seqscan", err)
                            })?;
                        let mut sections = Vec::with_capacity(3);
                        let q_rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                            "EXPLAIN (COSTS OFF) {PG_CLAIM_QUEUED_SQL}"
                        )))
                        .bind(&space_str)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_explain_claim_queued", err)
                        })?;
                        sections.extend(q_rows);

                        let p_rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                            "EXPLAIN (COSTS OFF) {PG_CLAIM_EXPIRED_PROBE_SQL}"
                        )))
                        .bind(&space_str)
                        .bind(now_ms)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_explain_claim_probe", err)
                        })?;
                        sections.extend(p_rows);

                        let f_rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                            "EXPLAIN (COSTS OFF) {PG_CLAIM_EXPIRED_FIFO_SQL}"
                        )))
                        .bind(&space_str)
                        .bind(now_ms)
                        .bind(i64::MAX)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_explain_claim_fifo", err)
                        })?;
                        sections.extend(f_rows);

                        Ok(sections.join("\n"))
                    }
                }
            })
        })
        .await
    }

    /// Explains the production `collab_sessions` recovery/takeover SQL constants on
    /// SQLite (all 4 queries) or PostgreSQL (all 3 dual-DB queries) so tests assert
    /// `idx_collab_sessions_unclosed` usage against the real SQL strings.
    pub async fn explain_collab_unclosed_plans_for_test(
        &self,
        space_id: &SpaceId,
    ) -> Result<Vec<(&'static str, String)>, PortError> {
        let space_str = space_id.as_str().to_owned();
        self.with_read_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let mut plans = Vec::with_capacity(4);
                        for (label, rows) in [
                            (
                                "LIST_FENCED_COLLAB_LEASES_SQL",
                                sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
                                    format!(
                                        "EXPLAIN QUERY PLAN {}",
                                        admission::LIST_FENCED_COLLAB_LEASES_SQL
                                    ),
                                ))
                                .bind(&space_str)
                                .bind(64i64)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|e| internal_not_committed("eqp_fenced", e.to_string()))?,
                            ),
                            (
                                "LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL",
                                sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
                                    format!(
                                        "EXPLAIN QUERY PLAN {}",
                                        admission::LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL
                                    ),
                                ))
                                .bind(&space_str)
                                .bind("owner-1")
                                .bind(64i64)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|e| internal_not_committed("eqp_owned", e.to_string()))?,
                            ),
                            (
                                "FENCE_ROOMS_ON_TAKEOVER_SQL",
                                sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
                                    format!("EXPLAIN QUERY PLAN {FENCE_ROOMS_ON_TAKEOVER_SQL}"),
                                ))
                                .bind(&space_str)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|e| {
                                    internal_not_committed("eqp_takeover", e.to_string())
                                })?,
                            ),
                            (
                                "RECONCILE_SQLITE_ACTIVE_COLLAB_SQL",
                                sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(
                                    format!(
                                        "EXPLAIN QUERY PLAN {RECONCILE_SQLITE_ACTIVE_COLLAB_SQL}"
                                    ),
                                ))
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(|e| {
                                    internal_not_committed("eqp_reconcile", e.to_string())
                                })?,
                            ),
                        ] {
                            let joined = rows
                                .into_iter()
                                .map(|(_, _, _, detail)| detail)
                                .collect::<Vec<_>>()
                                .join(" | ");
                            plans.push((label, joined));
                        }
                        Ok(plans)
                    }
                    BackendConn::Postgres(conn) => {
                        let mut plans = Vec::with_capacity(3);
                        let p_fenced: Vec<String> =
                            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                                "EXPLAIN (COSTS OFF) {}",
                                admission::LIST_FENCED_COLLAB_LEASES_SQL
                            )))
                            .bind(&space_str)
                            .bind(64i64)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|e| crate::runtime::pg_read_error("pg_eqp_fenced", e))?;
                        plans.push(("LIST_FENCED_COLLAB_LEASES_SQL", p_fenced.join("\n")));

                        let p_owned: Vec<String> =
                            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                                "EXPLAIN (COSTS OFF) {}",
                                admission::LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL
                            )))
                            .bind(&space_str)
                            .bind("owner-1")
                            .bind(64i64)
                            .fetch_all(&mut **conn)
                            .await
                            .map_err(|e| crate::runtime::pg_read_error("pg_eqp_owned", e))?;
                        plans.push(("LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL", p_owned.join("\n")));

                        let p_takeover: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(
                            format!("EXPLAIN (COSTS OFF) {FENCE_ROOMS_ON_TAKEOVER_SQL}"),
                        ))
                        .bind(&space_str)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|e| crate::runtime::pg_read_error("pg_eqp_takeover", e))?;
                        plans.push(("FENCE_ROOMS_ON_TAKEOVER_SQL", p_takeover.join("\n")));

                        Ok(plans)
                    }
                }
            })
        })
        .await
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredClaimedJobV1 {
    job: StoredContentJobV1,
    lease_owner: String,
    lease_until_ms: i64,
    attempts: u64,
    payload_erased_by_purge: bool,
}

impl crate::writer::replay::VerifyReplayedOutcome for StoredClaimedJobV1 {
    fn verify_replayed(
        &self,
        _scope: &HistoryScope,
        _canonical_seq: SpaceSeq,
        _idemp: &crate::writer::CommandIdentitySpec,
    ) -> Result<(), PortError> {
        Err(crate::writer::replay::corrupt_replayed_target(
            "non-idempotent job claim cannot replay a stored receipt",
        ))
    }
}

pub(crate) async fn job_clock_ms(tx: &mut BackendConn<'_>) -> Result<i64, PortError> {
    match tx {
        BackendConn::Sqlite(_) => now_unix_ms(),
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar("SELECT floor(extract(epoch from clock_timestamp()) * 1000)::BIGINT")
                .fetch_one(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_job_clock", err))
        }
    }
}

async fn next_claimable_job(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    class: Option<ArchiveJobClass>,
    lock: bool,
) -> Result<Option<JobId>, PortError> {
    let now = job_clock_ms(tx).await?;
    let epoch = active_epoch.get() as i64;
    let mut after = (0_i64, String::new());
    loop {
        let head = if class.is_none() && after.0 == 0 {
            // Keep the generic adaptive FIFO path for backlog recovery.
            // A lease from another Space epoch can also be reclaimed before its deadline.
            let ordinary = select_claim_next_job_tx(tx, &scope.space_id, now, !lock).await?;
            let stale: Option<(String, i64)> = crate::sql_exec::on_backend_sql!(
                tx,
                sqlite: job_queue::stale_epoch_sql(true),
                postgres: job_queue::stale_epoch_sql(false),
                |conn, sql| {
                    sqlx::query_as(sql)
                        .bind(scope.space_id.as_str())
                        .bind(epoch)
                        .fetch_optional(&mut **conn)
                        .await
                }
            )
            .map_err(|err| crate::runtime::pg_read_error("job_epoch_probe", err))?;
            [ordinary, stale]
                .into_iter()
                .flatten()
                .min_by(|(ja, sa), (jb, sb)| sa.cmp(sb).then_with(|| ja.cmp(jb)))
        } else {
            crate::sql_exec::on_backend_sql!(
                tx,
                sqlite: candidate_sql(class, true, lock),
                postgres: candidate_sql(class, false, lock),
                |conn, sql| {
                    sqlx::query_as::<_, (String, i64)>(sql)
                        .bind(scope.space_id.as_str())
                        .bind(now)
                        .bind(after.0)
                        .bind(&after.1)
                        .bind(epoch)
                        .fetch_optional(&mut **conn)
                        .await
                }
            )
            .map_err(|err| crate::runtime::pg_read_error("select_claim_job", err))?
        };
        let Some((id, seq)) = head else {
            return Ok(None);
        };
        // Generic claims still lock only the FIFO winner. Archive claims lock
        // each range head during selection and skip locked rows in index order.
        if lock
            && class.is_none()
            && let BackendConn::Postgres(conn) = tx
        {
            let locked = sqlx::query_scalar::<_, i32>(
                "SELECT 1 FROM content_jobs WHERE space_id=$1 AND job_id=$2
                 AND (state='queued' OR (state='running' AND
                      (lease_until_ms<=$3 OR claim_space_epoch<>$4)))
                 FOR UPDATE SKIP LOCKED",
            )
            .bind(scope.space_id.as_str())
            .bind(&id)
            .bind(now)
            .bind(epoch)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|e| crate::runtime::pg_read_error("pg_lock_claim_job", e))?;
            if locked.is_none() {
                after = (seq, id);
                continue;
            }
        }
        return JobId::parse(&id)
            .map(Some)
            .map_err(|_| internal_not_committed("corrupt_claim_id", "invalid JobId"));
    }
}

fn lease_duration_ms(duration: Duration) -> Result<i64, PortError> {
    i64::try_from(duration.as_millis())
        .ok()
        .filter(|&millis| millis > 0)
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange).into())
}

fn checked_lease_end(now: i64, duration_ms: i64) -> Result<i64, PortError> {
    now.checked_add(duration_ms)
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidRange).into())
}

pub(super) async fn require_active_job_lease_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    id: &JobId,
    owner: &str,
    epoch: LeaseEpoch,
) -> Result<(ContentJob, i64, bool, i64), PortError> {
    let LoadedJobRow {
        job,
        lease_owner: current_owner,
        lease_until_ms: until,
        payload_erased_by_purge: erased,
        ..
    } = load_job_row_opt_tx(tx, &scope.space_id, id)
        .await?
        .ok_or(DomainError::ResourceNotFound)?;
    if job.state != JobState::Running {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let now = job_clock_ms(tx).await?;
    let until = until
        .filter(|until| *until > now)
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidAuthority))?;
    if job.lease != epoch || current_owner.as_deref() != Some(owner) {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    const LIVE_SPACE: &str = "SELECT EXISTS(
        SELECT 1 FROM content_jobs j JOIN spaces s ON s.space_id=j.space_id
        WHERE j.space_id=$1 AND j.job_id=$2 AND j.claim_space_epoch=s.active_epoch
    )";
    let same_space_epoch = crate::sql_exec::on_backend!(tx, |conn| {
        sqlx::query_scalar::<_, bool>(LIVE_SPACE)
            .bind(scope.space_id.as_str())
            .bind(id.as_str())
            .fetch_one(&mut **conn)
            .await
    })
    .map_err(|err| crate::runtime::pg_read_error("check_job_space_epoch", err))?;
    if !same_space_epoch {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    Ok((job, now, erased, until))
}

fn claim_artifacts(
    id: &JobId,
    seq: SpaceSeq,
    claim: StoredClaimedJobV1,
) -> Result<ItemCommitArtifacts, PortError> {
    let response_bytes = CanonicalStore::encode_command_outcome(&claim)?;
    Ok(ItemCommitArtifacts {
        command_id: new_prefixed_hex_id("cmd_")?,
        command_kind: "claim_job".to_owned(),
        events: vec![BatchEventDraft {
            space_seq: seq,
            entity_type: "job".to_owned(),
            entity_id: id.as_str().to_owned(),
            op_kind: "edit".to_owned(),
            rev_id: new_revision_id()?,
            lifecycle: Lifecycle::Active,
            doc_class: None,
        }],
        change_payload: None,
        receipt_detail_blob: None,
        receipt_sanitized_blob: Vec::new(),
        receipt_owner_note_ids: Vec::new(),
        response_bytes,
    })
}

pub(super) async fn claim_next_job_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    scope: &HistoryScope,
    worker_id: &str,
    lease_duration: Duration,
    class: Option<ArchiveJobClass>,
) -> Result<Option<ClaimedContentJob>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "claim_next_job");
    if worker_id.trim().is_empty() || worker_id.len() > 128 {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    let duration_ms = lease_duration_ms(lease_duration)?;
    let scope_read = scope.clone();

    // Quick read precheck so empty queues do not allocate sequence numbers or write transactions.
    let candidate_opt: Option<JobId> = deadline
        .prepare(budget, || {
            store.with_read_tx_budget(Some(budget), |tx| {
                Box::pin(async move {
                    let srec = load_space_record(tx, &scope_read.space_id).await?;
                    srec.scope.check(&scope_read)?;
                    if srec.space.lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    next_claimable_job(tx, &scope_read, srec.active_epoch, class, false).await
                })
            })
        })
        .await?;

    if candidate_opt.is_none() {
        return Ok(None);
    }

    let space_rec = deadline
        .prepare(budget, || {
            store.read_space_fast_or_pool(&scope.space_id, Some(budget))
        })
        .await?;
    space_rec.scope.check(scope)?;
    if space_rec.space.lifecycle != SpaceLifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    let scope_cl = space_rec.scope.clone();
    let worker_owned = worker_id.to_owned();

    let intent = PreparedWriteIntent {
        scope: scope_cl.clone(),
        active_epoch: space_rec.active_epoch,
        idempotency: None,
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                if item_ctx.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let Some(jid) =
                    next_claimable_job(tx, &scope_cl, item_ctx.active_epoch, class, true).await?
                else {
                    return Err(DomainError::validation(ValidationReason::NotReady).into());
                };
                let seq = item_ctx.alloc_next_seq()?;
                let LoadedJobRow {
                    mut job,
                    attempts: prev_attempts,
                    payload_erased_by_purge: erased,
                    ..
                } = load_job_row_opt_tx(tx, &scope_cl.space_id, &jid)
                    .await?
                    .ok_or(DomainError::ResourceNotFound)?;

                let new_lease = job.lease.checked_next()?;
                let new_attempts = prev_attempts.saturating_add(1);
                let lease_until_ms = checked_lease_end(job_clock_ms(tx).await?, duration_ms)?;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = 'running',
                                 lease_owner = ?,
                                 lease_epoch = ?,
                                 lease_until_ms = ?,
                                 attempts = ?,
                                 updated_seq = ?,
                                 claim_space_epoch = ?
                             WHERE space_id = ? AND job_id = ?",
                        )
                        .bind(&worker_owned)
                        .bind(new_lease.get() as i64)
                        .bind(lease_until_ms)
                        .bind(new_attempts as i64)
                        .bind(seq.get() as i64)
                        .bind(item_ctx.active_epoch.get() as i64)
                        .bind(scope_cl.space_id.as_str())
                        .bind(jid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_claim_job", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = 'running',
                                 lease_owner = $1,
                                 lease_epoch = $2,
                                 lease_until_ms = $3,
                                 attempts = $4,
                                 updated_seq = $5,
                                 claim_space_epoch = $6
                             WHERE space_id = $7 AND job_id = $8",
                        )
                        .bind(&worker_owned)
                        .bind(new_lease.get() as i64)
                        .bind(lease_until_ms)
                        .bind(i32::try_from(new_attempts).unwrap_or(i32::MAX))
                        .bind(seq.get() as i64)
                        .bind(item_ctx.active_epoch.get() as i64)
                        .bind(scope_cl.space_id.as_str())
                        .bind(jid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_claim_job", err.to_string()))?;
                    }
                }

                job.state = JobState::Running;
                job.lease = new_lease;

                let wire = StoredClaimedJobV1 {
                    job: (&job).into(),
                    lease_owner: worker_owned,
                    lease_until_ms,
                    attempts: new_attempts,
                    payload_erased_by_purge: erased,
                };
                claim_artifacts(&jid, seq, wire)
            })
        }),
    };

    let result: Result<StoredClaimedJobV1, _> = if let Some(class) = class {
        store
            .submit_archive_claim(budget, deadline, class, intent)
            .await
    } else {
        deadline.submit(store, budget, intent).await
    };
    match result {
        Ok(claimed) => Ok(Some(ClaimedContentJob {
            job: claimed.job.into(),
            lease_owner: claimed.lease_owner,
            lease_until_ms: claimed.lease_until_ms,
            attempts: claimed.attempts,
            payload_erased_by_purge: claimed.payload_erased_by_purge,
        })),
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::NotReady =>
        {
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

fn checked_job_progress(
    completed: u64,
    total: Option<u64>,
) -> Result<(i64, Option<i64>), PortError> {
    let invalid = || DomainError::validation(ValidationReason::InvalidRange);
    if total.is_some_and(|units| completed > units) {
        return Err(invalid().into());
    }
    Ok((
        i64::try_from(completed).map_err(|_| invalid())?,
        total
            .map(i64::try_from)
            .transpose()
            .map_err(|_| invalid())?,
    ))
}

// Standalone writes that change visible progress without a SpaceSeq must
// invalidate retained cursors for readers of this mask in the same commit.
pub(super) async fn bump_job_progress_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    mask: i32,
) -> Result<(), PortError> {
    const SQL: &str = "INSERT INTO space_job_progress_versions
        (space_id, required_classes_mask, progress_version) VALUES ($1, $2, 1)
        ON CONFLICT (space_id, required_classes_mask)
        DO UPDATE SET progress_version = space_job_progress_versions.progress_version + 1";
    crate::sql_exec::on_backend!(tx, |conn| {
        sqlx::query(SQL)
            .bind(space.as_str())
            .bind(mask)
            .execute(&mut **conn)
            .await
            .map(drop)
    })
    .map_err(|err| internal_not_committed("bump_job_progress_version", err.to_string()))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn heartbeat_job_lease_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    scope: &HistoryScope,
    job_id: &JobId,
    worker_id: &str,
    expected_lease: LeaseEpoch,
    lease_duration: Duration,
    completed_units: u64,
    total_units: Option<u64>,
    authority: Option<archive_import::ArchiveCommitAuthority>,
) -> Result<ContentJob, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "heartbeat_job_lease");
    if worker_id.trim().is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    let duration_ms = lease_duration_ms(lease_duration)?;
    let (comp_i64, tot_i64) = checked_job_progress(completed_units, total_units)?;
    let scope = scope.clone();
    let jid = job_id.clone();
    let worker_owned = worker_id.to_owned();
    let inner = std::sync::Arc::clone(&store.inner);
    let retained = authority.clone();
    #[cfg(feature = "test-support")]
    let faults = store.writer_faults()?;
    store
        .with_standalone_command(scope.space_id.clone(), Some((budget, deadline)), move |job| {
            drop(retained);
            Ok(job)
        }, move |tx| {
            Box::pin(async move {
                let srec = lock_peer_space(tx, &inner, &scope).await?;
                if srec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if let Some(authority) = &authority {
                    authority.check()?;
                }
                let (mut cur_job, now, erased, until) =
                    require_active_job_lease_tx(tx, &scope, &jid, &worker_owned, expected_lease)
                        .await?;
                if erased {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                let new_until = checked_lease_end(now, duration_ms)?;
                // Import progress is written only by plan installation and ordinal
                // commit transactions. Never let a pre-plan or mid-run heartbeat
                // overwrite counters and block ImportRejected or replay.
                const RENEW: &str = "UPDATE content_jobs SET lease_until_ms=$1,
                    completed_units=CASE WHEN job_kind='import'
                        THEN completed_units WHEN completed_units>$2 THEN completed_units ELSE $2 END,
                    total_units=CASE WHEN job_kind='import'
                        THEN total_units ELSE coalesce($3, total_units) END
                    WHERE space_id=$4 AND job_id=$5 AND lease_epoch=$6
                    RETURNING completed_units, total_units, required_classes_mask";
                let (completed, total, mask) = crate::sql_exec::on_backend!(tx, |conn| {
                    sqlx::query_as::<_, (i64, Option<i64>, i32)>(RENEW)
                        .bind(new_until)
                        .bind(comp_i64)
                        .bind(tot_i64)
                        .bind(scope.space_id.as_str())
                        .bind(jid.as_str())
                        .bind(expected_lease.get() as i64)
                        .fetch_one(&mut **conn)
                        .await
                })
                .map_err(|err| internal_not_committed("heartbeat_job", err.to_string()))?;
                if total.is_some_and(|units| completed > units) {
                    return Err(DomainError::validation(ValidationReason::InvalidRange).into());
                }
                if completed != cur_job.completed_units as i64 || total != cur_job.total_units.map(|n| n as i64) {
                    bump_job_progress_tx(tx, &scope.space_id, mask).await?;
                    cur_job.completed_units = completed as u64;
                    cur_job.total_units = total.map(|n| n as u64);
                }
                // Standalone writes already have a private transaction. Check the
                // original lease after the UPDATE, even for an ordinary renewal.
                #[cfg(feature = "test-support")]
                faults.delay_before_commit(&scope.space_id).await;
                let guard = archive_import::ArchiveCommitGuard::new(authority, until);
                archive_import::ArchiveCommitGuard::settle(tx, &[guard]).await?;
                Ok(cur_job)
            })
        })
        .await
}

pub(super) async fn complete_job_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    scope: &HistoryScope,
    claim: (&JobId, &str, LeaseEpoch),
    settlement: JobSettlement,
) -> Result<Committed<ContentJob>, PortError> {
    let (job_id, worker_id, expected_lease) = claim;
    let deadline = crate::domain::common::CommandDeadline::start(budget, "complete_job");
    if worker_id.trim().is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    let space_rec = deadline
        .prepare(budget, || {
            store.read_space_fast_or_pool(&scope.space_id, Some(budget))
        })
        .await?;
    space_rec.scope.check(scope)?;
    if space_rec.space.lifecycle != SpaceLifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }

    let scope_cl = space_rec.scope.clone();
    let jid = job_id.clone();
    let worker_owned = worker_id.to_owned();
    let installation = store.installation_id().clone();

    let delegated = matches!(&settlement, JobSettlement::Delegated(..));
    let intent = PreparedWriteIntent {
        scope: scope_cl.clone(),
        active_epoch: space_rec.active_epoch,
        idempotency: None,
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                if item_ctx.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if matches!(
                    &settlement,
                    JobSettlement::Ordinary(JobCompletionOutcome::Exported(_))
                ) {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                let (mut cur_job, now, erased, until) =
                    require_active_job_lease_tx(tx, &scope_cl, &jid, &worker_owned, expected_lease)
                        .await?;
                let outcome = match settlement {
                    JobSettlement::Ordinary(outcome) => {
                        item_ctx.guard_archive_commit(None, until);
                        outcome
                    }
                    JobSettlement::Delegated(outcome, authority) => {
                        authority.check()?;
                        item_ctx.guard_archive_commit(Some(authority), until);
                        outcome
                    }
                    JobSettlement::RejectedArchive(error_ref) => {
                        if !matches!(
                            &cur_job.kind,
                            ContentJobKind::Import { .. }
                                | ContentJobKind::Export { .. }
                                | ContentJobKind::ExportSpace { .. }
                        ) {
                            return Err(DomainError::validation(
                                ValidationReason::InvalidAuthority,
                            )
                            .into());
                        }
                        item_ctx.guard_archive_commit(None, until);
                        JobCompletionOutcome::Failed {
                            completed_units: cur_job.completed_units,
                            total_units: cur_job.total_units,
                            error_ref,
                        }
                    }
                };

                let new_lease = cur_job.lease.checked_next()?;
                let seq = item_ctx.alloc_next_seq()?;
                let rev_id = new_revision_id()?;

                let (new_state, mut comp_u64, mut tot_opt, final_artifacts, res_msgpack, err_ref) =
                    match outcome {
                        JobCompletionOutcome::Exported(publication) => {
                            if erased
                                || !matches!(
                                    cur_job.kind,
                                    ContentJobKind::Export { .. }
                                        | ContentJobKind::ExportSpace { .. }
                                )
                                || publication.descriptor.object.installation != installation
                                || publication.cut > item_ctx.effective_cut_before()
                            {
                                return Err(DomainError::validation(
                                    ValidationReason::InvalidAuthority,
                                )
                                .into());
                            }
                            archive_export::insert_export_pointer_tx(
                                tx,
                                &scope_cl,
                                &jid,
                                now,
                                &publication,
                            )
                            .await?;
                            archive_uploads::consume_archive_upload_tx(
                                tx,
                                &publication.descriptor.object,
                                &jid,
                                expected_lease,
                            )
                            .await?;
                            (
                                JobState::Succeeded,
                                publication.files,
                                Some(publication.files),
                                vec![publication.descriptor.object.id],
                                Some(encode_msgpack(&publication.cut)?),
                                None,
                            )
                        }
                        JobCompletionOutcome::Succeeded {
                            completed_units,
                            total_units,
                            artifacts,
                            result_msgpack,
                        } => {
                            let eff_art = if erased { Vec::new() } else { artifacts };
                            let eff_res = if erased { None } else { result_msgpack };
                            (
                                JobState::Succeeded,
                                completed_units,
                                total_units,
                                eff_art,
                                eff_res,
                                None::<ContentDigest>,
                            )
                        }
                        JobCompletionOutcome::ImportRejected(diagnostic) => {
                            if !delegated
                                || erased
                                || !matches!(cur_job.kind, ContentJobKind::Import { .. })
                                || cur_job.completed_units != 0
                                || cur_job.total_units.is_some()
                            {
                                return Err(DomainError::validation(
                                    ValidationReason::InvalidState,
                                )
                                .into());
                            }
                            validate_import_diagnostic(&diagnostic)?;
                            let error_ref = crate::codec::diagnostic_digest(
                                "archive_preflight",
                                &format!("{:?}", diagnostic.reason),
                            );
                            (
                                JobState::Failed,
                                0,
                                None,
                                Vec::new(),
                                Some(encode_msgpack(&diagnostic)?),
                                Some(error_ref),
                            )
                        }
                        JobCompletionOutcome::Failed {
                            completed_units,
                            total_units,
                            error_ref,
                        } => (
                            JobState::Failed,
                            completed_units,
                            total_units,
                            Vec::new(),
                            None,
                            Some(error_ref),
                        ),
                    };

                if matches!(cur_job.kind, ContentJobKind::Import { .. })
                    && archive_import::has_pinned_plan_tx(tx, &scope_cl, &jid).await?
                {
                    comp_u64 = cur_job.completed_units;
                    tot_opt = cur_job.total_units;
                    if new_state == JobState::Succeeded && tot_opt != Some(comp_u64) {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }
                }

                let (comp_i64, tot_i64) = checked_job_progress(comp_u64, tot_opt)?;
                let art_json = serde_json::to_string(&final_artifacts).map_err(|err| {
                    internal_not_committed("encode_job_artifacts", err.to_string())
                })?;
                let state_str = job_state_to_db(new_state);
                let err_slice = err_ref.as_ref().map(|d| d.as_bytes().as_slice());

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = ?,
                                 lease_owner = NULL,
                                 lease_until_ms = NULL,
                                 claim_space_epoch = NULL,
                                 import_plan_digest = NULL,
                                 import_plan_msgpack = NULL,
                                 lease_epoch = ?,
                                 completed_units = ?,
                                 total_units = ?,
                                 artifacts_json = ?,
                                 result_msgpack = ?,
                                 error_ref = ?,
                                 updated_seq = ?
                             WHERE space_id = ? AND job_id = ?",
                        )
                        .bind(state_str)
                        .bind(new_lease.get() as i64)
                        .bind(comp_i64)
                        .bind(tot_i64)
                        .bind(&art_json)
                        .bind(res_msgpack.as_deref())
                        .bind(err_slice)
                        .bind(seq.get() as i64)
                        .bind(scope_cl.space_id.as_str())
                        .bind(jid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_complete_job", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = $1,
                                 lease_owner = NULL,
                                 lease_until_ms = NULL,
                                 claim_space_epoch = NULL,
                                 import_plan_digest = NULL,
                                 import_plan_msgpack = NULL,
                                 lease_epoch = $2,
                                 completed_units = $3,
                                 total_units = $4,
                                 artifacts_json = $5,
                                 result_msgpack = $6,
                                 error_ref = $7,
                                 updated_seq = $8
                             WHERE space_id = $9 AND job_id = $10",
                        )
                        .bind(state_str)
                        .bind(new_lease.get() as i64)
                        .bind(comp_i64)
                        .bind(tot_i64)
                        .bind(&art_json)
                        .bind(res_msgpack.as_deref())
                        .bind(err_slice)
                        .bind(seq.get() as i64)
                        .bind(scope_cl.space_id.as_str())
                        .bind(jid.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_complete_job", err.to_string())
                        })?;
                    }
                }

                if matches!(cur_job.kind, ContentJobKind::Import { .. }) {
                    archive_import::release_import_source_tx(tx, &scope_cl, &jid).await?;
                }
                cur_job.state = new_state;
                cur_job.lease = new_lease;
                cur_job.completed_units = comp_u64;
                cur_job.total_units = tot_opt;
                cur_job.artifacts = final_artifacts;

                let receipt = MutationReceiptToken::new(scope_cl, seq)?;
                let stored = StoredCommittedJobV1 {
                    value: (&cur_job).into(),
                    receipt,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored)?;
                let cmd_id = new_prefixed_hex_id("cmd_")?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "complete_job".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "job".to_owned(),
                        entity_id: jid.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                    }],
                    change_payload: None,
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: Vec::new(),
                    response_bytes: resp_bytes,
                })
            })
        }),
    };

    // Every completion can lose its lease at commit. A rollback must not
    // abort unrelated commands batched by the writer.
    let stored: StoredCommittedJobV1 = store
        .submit_archive_command(budget, deadline, intent)
        .await?;
    Ok(stored.into_committed(false))
}
