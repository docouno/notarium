use super::*;

pub(crate) const DELETE_SCHEDULE_RUNS_RETENTION_SQLITE_SQL: &str = "DELETE FROM agent_schedule_runs WHERE run_id IN (SELECT r.run_id FROM agent_schedule_runs r WHERE r.status IN ('succeeded','failed','unknown') AND r.finished_at IS NOT NULL AND r.finished_at<=$1 AND NOT EXISTS(SELECT 1 FROM agent_schedules s WHERE s.schedule_id=r.schedule_id AND s.deleted_at IS NULL AND r.slot_utc_ms BETWEEN s.next_slot_utc_ms-$3 AND s.next_slot_utc_ms) ORDER BY r.finished_at,r.run_id LIMIT $2)";
pub(crate) const DELETE_SCHEDULE_RUNS_RETENTION_POSTGRES_SQL: &str = "DELETE FROM v1_control.agent_schedule_runs WHERE run_id IN (SELECT r.run_id FROM v1_control.agent_schedule_runs r WHERE r.status IN ('succeeded','failed','unknown') AND r.finished_at IS NOT NULL AND r.finished_at<=$1 AND NOT EXISTS(SELECT 1 FROM v1_control.agent_schedules s WHERE s.schedule_id=r.schedule_id AND s.deleted_at IS NULL AND r.slot_utc_ms BETWEEN s.next_slot_utc_ms-$3 AND s.next_slot_utc_ms) ORDER BY r.finished_at,r.run_id LIMIT $2 FOR UPDATE OF r SKIP LOCKED)";
pub(crate) const DELETE_SCHEDULES_RETENTION_SQLITE_SQL: &str = "DELETE FROM agent_schedules WHERE schedule_id IN (SELECT s.schedule_id FROM agent_schedules s WHERE s.deleted_at IS NOT NULL AND s.deleted_at<=$1 AND NOT EXISTS(SELECT 1 FROM agent_schedule_runs r WHERE r.schedule_id=s.schedule_id) ORDER BY s.deleted_at,s.schedule_id LIMIT $2) RETURNING revision";
pub(crate) const DELETE_SCHEDULES_RETENTION_POSTGRES_SQL: &str = "DELETE FROM v1_control.agent_schedules WHERE schedule_id IN (SELECT s.schedule_id FROM v1_control.agent_schedules s WHERE s.deleted_at IS NOT NULL AND s.deleted_at<=$1 AND NOT EXISTS(SELECT 1 FROM v1_control.agent_schedule_runs r WHERE r.schedule_id=s.schedule_id) ORDER BY s.deleted_at,s.schedule_id LIMIT $2 FOR UPDATE OF s SKIP LOCKED) RETURNING revision";

pub(crate) const DELETE_CONTROL_OPERATIONS_RETENTION_SQLITE_SQL: &str = "DELETE FROM control_operations WHERE operation_id IN (SELECT o.operation_id FROM control_operations o WHERE o.state='committed' AND o.updated_at<=$1 AND NOT EXISTS(SELECT 1 FROM control_commands c WHERE c.operation_id IS NOT NULL AND c.operation_id=o.operation_id) ORDER BY o.updated_at,o.operation_id LIMIT $2)";
pub(crate) const DELETE_CONTROL_OPERATIONS_RETENTION_POSTGRES_SQL: &str = "DELETE FROM v1_control.control_operations WHERE operation_id IN (SELECT o.operation_id FROM v1_control.control_operations o WHERE o.state='committed' AND o.updated_at<=$1 AND NOT EXISTS(SELECT 1 FROM v1_control.control_commands c WHERE c.operation_id IS NOT NULL AND c.operation_id=o.operation_id) ORDER BY o.updated_at,o.operation_id LIMIT $2 FOR UPDATE OF o SKIP LOCKED)";
pub(crate) const DELETE_CONTROL_COMMANDS_RETENTION_SQLITE_SQL: &str = "DELETE FROM control_commands WHERE (owner,actor,command_key) IN (SELECT c.owner,c.actor,c.command_key FROM control_commands c WHERE c.state='committed' AND c.expires_at<=$1 AND NOT EXISTS(SELECT 1 FROM revocation_events e WHERE e.delivered_at IS NULL AND e.committed_at<=c.expires_at) AND (c.operation_id IS NULL OR NOT EXISTS(SELECT 1 FROM control_operations o WHERE o.operation_id=c.operation_id AND o.state IN ('pending','canonical'))) ORDER BY c.expires_at,c.owner,c.actor,c.command_key LIMIT $2)";
pub(crate) const DELETE_CONTROL_COMMANDS_RETENTION_POSTGRES_SQL: &str = "DELETE FROM v1_control.control_commands WHERE (owner,actor,command_key) IN (SELECT c.owner,c.actor,c.command_key FROM v1_control.control_commands c WHERE c.state='committed' AND c.expires_at<=$1 AND NOT EXISTS(SELECT 1 FROM v1_control.revocation_events e WHERE e.delivered_at IS NULL AND e.committed_at<=c.expires_at) AND (c.operation_id IS NULL OR NOT EXISTS(SELECT 1 FROM v1_control.control_operations o WHERE o.operation_id=c.operation_id AND o.state IN ('pending','canonical'))) ORDER BY c.expires_at,c.owner,c.actor,c.command_key LIMIT $2 FOR UPDATE OF c SKIP LOCKED)";
pub(crate) const OLDEST_PENDING_REVOCATION_SQLITE_SQL: &str = "SELECT committed_at FROM revocation_events WHERE delivered_at IS NULL ORDER BY committed_at,event_id LIMIT 1";
pub(crate) const OLDEST_PENDING_REVOCATION_POSTGRES_SQL: &str = "SELECT committed_at FROM v1_control.revocation_events WHERE delivered_at IS NULL ORDER BY committed_at,event_id LIMIT 1";
pub(crate) const OLDEST_SCHEDULE_RECEIPT_SQLITE_SQL: &str = "SELECT expires_at FROM control_commands WHERE state='committed' AND target IN ('create-schedule','update-schedule','delete-schedule') ORDER BY expires_at LIMIT 1";
pub(crate) const OLDEST_SCHEDULE_RECEIPT_POSTGRES_SQL: &str = "SELECT expires_at FROM v1_control.control_commands WHERE state='committed' AND target IN ('create-schedule','update-schedule','delete-schedule') ORDER BY expires_at LIMIT 1";

pub(crate) const CLEANUP_FINISHED_AGENT_CALLS_SQLITE_SQL: &str = "DELETE FROM agent_calls WHERE call_id IN (SELECT c.call_id FROM agent_calls c WHERE c.finished_at IS NOT NULL AND c.finished_at<=$1 AND NOT EXISTS(SELECT 1 FROM agent_retrievals r WHERE r.call_id=c.call_id) AND NOT EXISTS(SELECT 1 FROM agent_call_details d WHERE d.call_id=c.call_id) ORDER BY c.finished_at,c.call_id LIMIT $2)";
pub(crate) const CLEANUP_FINISHED_AGENT_CALLS_POSTGRES_SQL: &str = "DELETE FROM v1_control.agent_calls WHERE call_id IN (SELECT c.call_id FROM v1_control.agent_calls c WHERE c.finished_at IS NOT NULL AND c.finished_at<=$1 AND NOT EXISTS(SELECT 1 FROM v1_control.agent_retrievals r WHERE r.call_id=c.call_id) AND NOT EXISTS(SELECT 1 FROM v1_control.agent_call_details d WHERE d.call_id=c.call_id) ORDER BY c.finished_at,c.call_id LIMIT $2 FOR UPDATE OF c SKIP LOCKED)";
pub(crate) const CLEANUP_PENDING_AGENT_CALLS_SQLITE_SQL: &str = "DELETE FROM agent_calls WHERE call_id IN (SELECT c.call_id FROM agent_calls c WHERE c.finished_at IS NULL AND c.started_at<=$1 AND NOT EXISTS(SELECT 1 FROM agent_retrievals r WHERE r.call_id=c.call_id) AND NOT EXISTS(SELECT 1 FROM agent_call_details d WHERE d.call_id=c.call_id) ORDER BY c.finished_at,c.started_at LIMIT $2)";
pub(crate) const CLEANUP_PENDING_AGENT_CALLS_POSTGRES_SQL: &str = "DELETE FROM v1_control.agent_calls WHERE call_id IN (SELECT c.call_id FROM v1_control.agent_calls c WHERE c.finished_at IS NULL AND c.started_at<=$1 AND NOT EXISTS(SELECT 1 FROM v1_control.agent_retrievals r WHERE r.call_id=c.call_id) AND NOT EXISTS(SELECT 1 FROM v1_control.agent_call_details d WHERE d.call_id=c.call_id) ORDER BY c.finished_at,c.started_at LIMIT $2 FOR UPDATE OF c SKIP LOCKED)";

impl ControlService {
    pub async fn cleanup_telemetry(
        &self,
        ctx: MaintenanceContext,
        limit: u16,
    ) -> Result<TelemetryCleanup, PortError> {
        ctx.authority.require(ServicePurpose::Telemetry)?;
        if !(1..=200).contains(&limit) {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let budget = OperationBudget::new(ctx.budget);
        let mut tx = self.store.write(budget.clone()).await?;
        let result = budget
            .run(
                async {
                    let config = configuration(tx.inner_mut(), false).await?;
                    let now = self.clock.now_ms()?;
                    let compact = now
                        .checked_sub(config.compact_retention_days * DAY)
                        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                    let detailed = now
                        .checked_sub(config.detailed_retention_days * DAY)
                        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                    let cutoff_24h = now
                        .checked_sub(DAY)
                        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                    let cutoff_7d = now
                        .checked_sub(7 * DAY)
                        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                    let cutoff_30d = now
                        .checked_sub(30 * DAY)
                        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                    let mut remaining = i64::from(limit);
                    let mut result = TelemetryCleanup {
                        details: 0,
                        retrievals: 0,
                        calls: 0,
                        commands: 0,
                        has_more: false,
                    };

                    // Fair budget distribution across all 5 operational cleanup buckets
                    // (`details`, `retrievals`, `pending_calls`, `finished_calls`, `commands`)
                    // with round-robin priority rotation for small limits (`limit < 5`) so
                    // steady churn in one category never starves another (even at `limit = 1`).
                    const BUCKETS: usize = 5;
                    let start = self
                        .telemetry_cleanup_cursor
                        .load(std::sync::atomic::Ordering::Relaxed)
                        % BUCKETS;
                    let total_limit = usize::from(limit);
                    let base_share = (total_limit / BUCKETS) as i64;
                    let extra = total_limit % BUCKETS;
                    let mut hit_cap = [false; BUCKETS];
                    // Buckets 2 (`pending_calls`) and 3 (`finished_calls`) require child
                    // `details` (0) and `retrievals` (1) to be pruned first. When rotated
                    // bucket order runs 2/3 before 0/1 (or 0/1 delete children during
                    // spillover), track newly unlocked parent-call buckets so we never
                    // return `has_more = false` while unlocked expired `agent_calls` remain.
                    let mut unlocked_calls = [false; 2];
                    let mut last_active: Option<usize> = None;

                    // Query the oldest undelivered revocation once before Bucket 4 so
                    // `command_pending` bounds the range scan in O(log R) instead of
                    // scanning all expired receipts blocked behind a delivery stall.
                    let pending_before: Option<i64> = rows!(
                        tx.inner_mut(),
                        (i64,),
                        fetch_optional,
                        OLDEST_PENDING_REVOCATION_SQLITE_SQL,
                        OLDEST_PENDING_REVOCATION_POSTGRES_SQL;
                    )?
                    .map(|(ts,)| ts);
                    let command_cutoff = pending_before
                        .map_or(now, |min_pending| now.min(min_pending.saturating_sub(1)));

                    let cutoffs = CleanupCutoffs {
                        now,
                        command_cutoff,
                        compact,
                        detailed,
                        cutoff_24h,
                    };
                    for offset in 0..BUCKETS {
                        if remaining <= 0 {
                            break;
                        }
                        let bucket = (start + offset) % BUCKETS;
                        let share = base_share + i64::from(offset < extra);
                        if share <= 0 {
                            continue;
                        }
                        let cap = share.min(remaining);
                        let deleted = run_telemetry_cleanup_bucket(
                            tx.inner_mut(),
                            bucket,
                            cap,
                            cutoffs,
                            &mut result,
                        )
                        .await?;
                        remaining -= deleted;
                        if deleted > 0 {
                            last_active = Some(bucket);
                            if matches!(bucket, 0 | 1) {
                                unlocked_calls = [true, true];
                            }
                        }
                        if matches!(bucket, 2 | 3) {
                            unlocked_calls[bucket - 2] = false;
                        }
                        if deleted == cap {
                            hit_cap[bucket] = true;
                        }
                    }

                    // Spill unused budget fairly across any buckets that still have work
                    // (were skipped with `share == 0`, hit their cap, or are parent-call
                    // buckets unlocked by child deletions in buckets 0/1), preserving exact
                    // `limit` throughput while alternating fairly at `limit = 1`.
                    for pass in 0..3 {
                        if remaining <= 0 {
                            break;
                        }
                        let candidates: Vec<usize> = (0..BUCKETS)
                            .map(|offset| (start + offset) % BUCKETS)
                            .filter(|&bucket| {
                                let unlocked =
                                    matches!(bucket, 2 | 3) && unlocked_calls[bucket - 2];
                                match pass {
                                    0 => {
                                        let offset = (bucket + BUCKETS - start) % BUCKETS;
                                        let had_share = base_share > 0 || offset < extra;
                                        !had_share || hit_cap[bucket] || unlocked
                                    }
                                    1 => hit_cap[bucket] || unlocked,
                                    _ => unlocked,
                                }
                            })
                            .collect();
                        if candidates.is_empty() {
                            break;
                        }
                        let mut active_left = candidates.len() as i64;
                        for bucket in candidates {
                            if remaining <= 0 {
                                break;
                            }
                            let cap = if pass == 0 && active_left > 1 {
                                (remaining / active_left).max(1)
                            } else {
                                remaining
                            };
                            active_left -= 1;
                            let deleted = run_telemetry_cleanup_bucket(
                                tx.inner_mut(),
                                bucket,
                                cap,
                                cutoffs,
                                &mut result,
                            )
                            .await?;
                            remaining -= deleted;
                            if deleted > 0 {
                                last_active = Some(bucket);
                                if matches!(bucket, 0 | 1) {
                                    unlocked_calls = [true, true];
                                }
                            }
                            if matches!(bucket, 2 | 3) {
                                unlocked_calls[bucket - 2] = false;
                            }
                            hit_cap[bucket] = deleted == cap;
                        }
                    }

                    if let Some(bucket) = last_active {
                        self.telemetry_cleanup_cursor.store(
                            (bucket + 1) % BUCKETS,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }

                    // 24h after expiry: ephemeral tokens, OIDC transactions, MCP dedup, and closed 1-minute provider budget buckets.
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM one_time_tokens WHERE token_hash IN (SELECT token_hash FROM one_time_tokens WHERE expires_at<=$1 ORDER BY expires_at,token_hash LIMIT $2)",
                            "DELETE FROM v1_control.one_time_tokens WHERE token_hash IN (SELECT token_hash FROM v1_control.one_time_tokens WHERE expires_at<=$1 ORDER BY expires_at,token_hash LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            cutoff_24h, remaining
                        )? as i64;
                    }
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM oauth_auth_codes WHERE code_hash IN (SELECT code_hash FROM oauth_auth_codes WHERE expires_at<=$1 ORDER BY expires_at,code_hash LIMIT $2)",
                            "DELETE FROM v1_control.oauth_auth_codes WHERE code_hash IN (SELECT code_hash FROM v1_control.oauth_auth_codes WHERE expires_at<=$1 ORDER BY expires_at,code_hash LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            cutoff_24h, remaining
                        )? as i64;
                    }
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM oauth_access_tokens WHERE token_id IN (SELECT token_id FROM oauth_access_tokens WHERE expires_at<=$1 ORDER BY expires_at,token_id LIMIT $2)",
                            "DELETE FROM v1_control.oauth_access_tokens WHERE token_id IN (SELECT token_id FROM v1_control.oauth_access_tokens WHERE expires_at<=$1 ORDER BY expires_at,token_id LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            cutoff_24h, remaining
                        )? as i64;
                    }
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM oidc_transactions WHERE transaction_id IN (SELECT transaction_id FROM oidc_transactions WHERE expires_at<=$1 ORDER BY expires_at,transaction_id LIMIT $2)",
                            "DELETE FROM v1_control.oidc_transactions WHERE transaction_id IN (SELECT transaction_id FROM v1_control.oidc_transactions WHERE expires_at<=$1 ORDER BY expires_at,transaction_id LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            cutoff_24h, remaining
                        )? as i64;
                    }
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM mcp_dedup WHERE (owner,actor,request_key) IN (SELECT owner,actor,request_key FROM mcp_dedup WHERE expires_at<=$1 ORDER BY expires_at,owner,actor,request_key LIMIT $2)",
                            "DELETE FROM v1_control.mcp_dedup WHERE (owner,actor,request_key) IN (SELECT owner,actor,request_key FROM v1_control.mcp_dedup WHERE expires_at<=$1 ORDER BY expires_at,owner,actor,request_key LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            cutoff_24h, remaining
                        )? as i64;
                    }
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM provider_budget_buckets WHERE (budget_kind,budget_owner,window_start_ms) IN (SELECT budget_kind,budget_owner,window_start_ms FROM provider_budget_buckets WHERE window_end_ms<=$1 ORDER BY window_end_ms,budget_kind,budget_owner,window_start_ms LIMIT $2)",
                            "DELETE FROM v1_control.provider_budget_buckets WHERE (budget_kind,budget_owner,window_start_ms) IN (SELECT budget_kind,budget_owner,window_start_ms FROM v1_control.provider_budget_buckets WHERE window_end_ms<=$1 ORDER BY window_end_ms,budget_kind,budget_owner,window_start_ms LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            cutoff_24h, remaining
                        )? as i64;
                    }

                    // 7 days after expiry/revocation/delivery: sessions, refresh tokens/families, delivered revocations.
                    // Never delete rotated (`used_at`) refresh tokens before `expires_at + 7d`:
                    // retaining used tombstones until token expiry preserves OAuth 2.1 reuse detection.
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM sessions WHERE session_id IN (SELECT session_id FROM sessions WHERE expires_at<=$1 ORDER BY expires_at,session_id LIMIT $2)",
                            "DELETE FROM v1_control.sessions WHERE session_id IN (SELECT session_id FROM v1_control.sessions WHERE expires_at<=$1 ORDER BY expires_at,session_id LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            cutoff_7d, remaining
                        )? as i64;
                    }
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM sessions WHERE session_id IN (SELECT session_id FROM sessions WHERE revoked_at IS NOT NULL AND revoked_at<=$1 ORDER BY revoked_at,session_id LIMIT $2)",
                            "DELETE FROM v1_control.sessions WHERE session_id IN (SELECT session_id FROM v1_control.sessions WHERE revoked_at IS NOT NULL AND revoked_at<=$1 ORDER BY revoked_at,session_id LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            cutoff_7d, remaining
                        )? as i64;
                    }
                    let mut touched_families = std::collections::BTreeSet::new();
                    if remaining > 0 {
                        let deleted_families: Vec<(String,)> = rows!(
                            tx.inner_mut(),
                            (String,),
                            fetch_all,
                            "DELETE FROM oauth_refresh_tokens WHERE token_id IN (SELECT token_id FROM oauth_refresh_tokens WHERE expires_at<=$1 ORDER BY expires_at,token_id LIMIT $2) RETURNING family_id",
                            "DELETE FROM v1_control.oauth_refresh_tokens WHERE token_id IN (SELECT token_id FROM v1_control.oauth_refresh_tokens WHERE expires_at<=$1 ORDER BY expires_at,token_id LIMIT $2 FOR UPDATE SKIP LOCKED) RETURNING family_id";
                            cutoff_7d, remaining
                        )?;
                        remaining -= deleted_families.len() as i64;
                        for (fid,) in deleted_families {
                            touched_families.insert(fid);
                        }
                    }
                    for fid in touched_families {
                        execute!(
                            tx.inner_mut(),
                            "UPDATE oauth_refresh_families SET revoked_at=$1,reason_code='expired' WHERE family_id=$2 AND revoked_at IS NULL AND NOT EXISTS(SELECT 1 FROM oauth_refresh_tokens t WHERE t.family_id=$2)",
                            "UPDATE v1_control.oauth_refresh_families SET revoked_at=$1,reason_code='expired' WHERE family_id IN (SELECT f.family_id FROM v1_control.oauth_refresh_families f WHERE f.family_id=$2 AND f.revoked_at IS NULL AND NOT EXISTS(SELECT 1 FROM v1_control.oauth_refresh_tokens t WHERE t.family_id=f.family_id) FOR UPDATE OF f SKIP LOCKED)";
                            cutoff_7d, &fid
                        )?;
                    }
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM oauth_refresh_families WHERE family_id IN (SELECT f.family_id FROM oauth_refresh_families f WHERE f.revoked_at IS NOT NULL AND f.revoked_at<=$1 AND NOT EXISTS(SELECT 1 FROM oauth_refresh_tokens t WHERE t.family_id=f.family_id) AND NOT EXISTS(SELECT 1 FROM oauth_access_tokens a WHERE a.family_id=f.family_id) ORDER BY f.revoked_at,f.family_id LIMIT $2)",
                            "DELETE FROM v1_control.oauth_refresh_families WHERE family_id IN (SELECT f.family_id FROM v1_control.oauth_refresh_families f WHERE f.revoked_at IS NOT NULL AND f.revoked_at<=$1 AND NOT EXISTS(SELECT 1 FROM v1_control.oauth_refresh_tokens t WHERE t.family_id=f.family_id) AND NOT EXISTS(SELECT 1 FROM v1_control.oauth_access_tokens a WHERE a.family_id=f.family_id) ORDER BY f.revoked_at,f.family_id LIMIT $2 FOR UPDATE OF f SKIP LOCKED)";
                            cutoff_7d, remaining
                        )? as i64;
                    }
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM oauth_refresh_families WHERE family_id IN (SELECT f.family_id FROM oauth_refresh_families f WHERE f.revoked_at IS NULL AND f.created_at<=$1 AND NOT EXISTS(SELECT 1 FROM oauth_refresh_tokens t WHERE t.family_id=f.family_id) AND NOT EXISTS(SELECT 1 FROM oauth_access_tokens a WHERE a.family_id=f.family_id) ORDER BY f.created_at,f.family_id LIMIT $2)",
                            "DELETE FROM v1_control.oauth_refresh_families WHERE family_id IN (SELECT f.family_id FROM v1_control.oauth_refresh_families f WHERE f.revoked_at IS NULL AND f.created_at<=$1 AND NOT EXISTS(SELECT 1 FROM v1_control.oauth_refresh_tokens t WHERE t.family_id=f.family_id) AND NOT EXISTS(SELECT 1 FROM v1_control.oauth_access_tokens a WHERE a.family_id=f.family_id) ORDER BY f.created_at,f.family_id LIMIT $2 FOR UPDATE OF f SKIP LOCKED)";
                            cutoff_7d, remaining
                        )? as i64;
                    }
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM revocation_events WHERE event_id IN (SELECT event_id FROM revocation_events WHERE delivered_at IS NOT NULL AND delivered_at<=$1 ORDER BY delivered_at,event_id LIMIT $2)",
                            "DELETE FROM v1_control.revocation_events WHERE event_id IN (SELECT event_id FROM v1_control.revocation_events WHERE delivered_at IS NOT NULL AND delivered_at<=$1 ORDER BY delivered_at,event_id LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            cutoff_7d, remaining
                        )? as i64;
                    }
                    // 30 days after completion (once no referencing command receipt remains): committed control operations.
                    // Exact covering-index probe via `command_operation_ref(operation_id) WHERE operation_id IS NOT NULL`.
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            DELETE_CONTROL_OPERATIONS_RETENTION_SQLITE_SQL,
                            DELETE_CONTROL_OPERATIONS_RETENTION_POSTGRES_SQL;
                            cutoff_30d, remaining
                        )? as i64;
                    }

                    // compact_retention_days: settled provider calls, terminal schedule runs, and childless deleted schedule tombstones.
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            "DELETE FROM provider_call_log WHERE call_id IN (SELECT call_id FROM provider_call_log WHERE delivery_state='settled' AND settled_at IS NOT NULL AND settled_at<=$1 ORDER BY settled_at,call_id LIMIT $2)",
                            "DELETE FROM v1_control.provider_call_log WHERE call_id IN (SELECT call_id FROM v1_control.provider_call_log WHERE delivery_state='settled' AND settled_at IS NOT NULL AND settled_at<=$1 ORDER BY settled_at,call_id LIMIT $2 FOR UPDATE SKIP LOCKED)";
                            compact, remaining
                        )? as i64;
                    }
                    // A legacy due may be the late UTC instant of a repeated civil
                    // time. Each Chrono offset has absolute value below 24 hours,
                    // so the two instants differ by less than 48 hours. Preserve
                    // this small window across configuration changes until the
                    // schedule advances; claims resolve the exact civil instant.
                    if remaining > 0 {
                        remaining -= execute!(
                            tx.inner_mut(),
                            DELETE_SCHEDULE_RUNS_RETENTION_SQLITE_SQL,
                            DELETE_SCHEDULE_RUNS_RETENTION_POSTGRES_SQL;
                            compact, remaining, 2 * DAY
                        )? as i64;
                    }
                    if remaining > 0 {
                        let mut schedule_tombstone_cutoff = compact.min(cutoff_30d);
                        // An ordinary MVCC read still sees schedule receipts skipped by
                        // the PostgreSQL cleanup lock or held for revocation delivery.
                        // Their 30-day expiry and monotonic deleted_at bound the oldest
                        // tombstone needed for replay. Other commands never replay schedules.
                        let oldest_schedule_expiry: Option<i64> = rows!(
                            tx.inner_mut(),
                            (i64,),
                            fetch_optional,
                            OLDEST_SCHEDULE_RECEIPT_SQLITE_SQL,
                            OLDEST_SCHEDULE_RECEIPT_POSTGRES_SQL;
                        )?
                        .map(|(ts,)| ts);
                        if let Some(min_expires) = oldest_schedule_expiry {
                            let command_floor =
                                min_expires.saturating_sub(30 * DAY).saturating_sub(1);
                            schedule_tombstone_cutoff =
                                schedule_tombstone_cutoff.min(command_floor);
                        }
                        // Keep one high-water mark, not a row per deleted ID. The
                        // ordinary revision also covers the last config revocation.
                        let retired = rows!(
                            tx.inner_mut(), (i64,), fetch_all,
                            DELETE_SCHEDULES_RETENTION_SQLITE_SQL,
                            DELETE_SCHEDULES_RETENTION_POSTGRES_SQL;
                            schedule_tombstone_cutoff, remaining
                        )?;
                        remaining -= retired.len() as i64;
                        if let Some((revision,)) = retired.into_iter().max() {
                            execute!(
                                tx.inner_mut(),
                                "INSERT INTO schedule_revision_floor(singleton,retired_revision) VALUES(1,$1)
                                 ON CONFLICT(singleton) DO UPDATE SET retired_revision=excluded.retired_revision
                                 WHERE retired_revision<excluded.retired_revision",
                                "INSERT INTO v1_control.schedule_revision_floor AS f(singleton,retired_revision) VALUES(1,$1)
                                 ON CONFLICT(singleton) DO UPDATE SET retired_revision=excluded.retired_revision
                                 WHERE f.retired_revision<excluded.retired_revision";
                                revision
                            )?;
                        }
                    }

                    result.has_more = remaining == 0;
                    Ok(result)
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget.commit_tx(tx).await?;
        Ok(result)
    }
}

#[derive(Clone, Copy)]
struct CleanupCutoffs {
    now: i64,
    command_cutoff: i64,
    compact: i64,
    detailed: i64,
    cutoff_24h: i64,
}

async fn run_telemetry_cleanup_bucket(
    tx: &mut crate::store::Transaction,
    bucket: usize,
    cap: i64,
    cutoffs: CleanupCutoffs,
    result: &mut TelemetryCleanup,
) -> Result<i64, PortError> {
    if cap <= 0 {
        return Ok(0);
    }
    match bucket {
        0 => {
            let mut deleted = execute!(
                tx,
                "DELETE FROM agent_call_details WHERE call_id IN (SELECT d.call_id FROM agent_call_details d WHERE d.expires_at<=$1 AND EXISTS(SELECT 1 FROM agent_calls c WHERE c.call_id=d.call_id AND (c.finished_at IS NOT NULL OR c.started_at<=$2)) ORDER BY d.expires_at,d.call_id LIMIT $3)",
                "DELETE FROM v1_control.agent_call_details WHERE call_id IN (SELECT d.call_id FROM v1_control.agent_call_details d WHERE d.expires_at<=$1 AND EXISTS(SELECT 1 FROM v1_control.agent_calls c WHERE c.call_id=d.call_id AND (c.finished_at IS NOT NULL OR c.started_at<=$2)) ORDER BY d.expires_at,d.call_id LIMIT $3 FOR UPDATE OF d SKIP LOCKED)";
                cutoffs.now, cutoffs.cutoff_24h, cap
            )? as i64;
            let left = cap - deleted;
            if left > 0 {
                deleted += execute!(
                    tx,
                    "DELETE FROM agent_call_details WHERE call_id IN (SELECT d.call_id FROM agent_call_details d WHERE d.created_at<=$1 AND EXISTS(SELECT 1 FROM agent_calls c WHERE c.call_id=d.call_id AND (c.finished_at IS NOT NULL OR c.started_at<=$2)) ORDER BY d.created_at,d.call_id LIMIT $3)",
                    "DELETE FROM v1_control.agent_call_details WHERE call_id IN (SELECT d.call_id FROM v1_control.agent_call_details d WHERE d.created_at<=$1 AND EXISTS(SELECT 1 FROM v1_control.agent_calls c WHERE c.call_id=d.call_id AND (c.finished_at IS NOT NULL OR c.started_at<=$2)) ORDER BY d.created_at,d.call_id LIMIT $3 FOR UPDATE OF d SKIP LOCKED)";
                    cutoffs.detailed, cutoffs.cutoff_24h, left
                )? as i64;
            }
            result.details += deleted as u16;
            Ok(deleted)
        }
        1 => {
            let deleted = execute!(
                tx,
                "DELETE FROM agent_retrievals WHERE retrieval_id IN (SELECT r.retrieval_id FROM agent_retrievals r WHERE r.created_at<=$1 AND (r.call_id IS NULL OR EXISTS(SELECT 1 FROM agent_calls c WHERE c.call_id=r.call_id AND (c.finished_at IS NOT NULL OR c.started_at<=$2))) ORDER BY r.created_at,r.retrieval_id LIMIT $3)",
                "DELETE FROM v1_control.agent_retrievals WHERE retrieval_id IN (SELECT r.retrieval_id FROM v1_control.agent_retrievals r WHERE r.created_at<=$1 AND (r.call_id IS NULL OR EXISTS(SELECT 1 FROM v1_control.agent_calls c WHERE c.call_id=r.call_id AND (c.finished_at IS NOT NULL OR c.started_at<=$2))) ORDER BY r.created_at,r.retrieval_id LIMIT $3 FOR UPDATE OF r SKIP LOCKED)";
                cutoffs.compact, cutoffs.cutoff_24h, cap
            )? as i64;
            result.retrievals += deleted as u16;
            Ok(deleted)
        }
        2 => {
            let deleted = execute!(
                tx,
                CLEANUP_PENDING_AGENT_CALLS_SQLITE_SQL,
                CLEANUP_PENDING_AGENT_CALLS_POSTGRES_SQL;
                cutoffs.cutoff_24h, cap
            )? as i64;
            result.calls += deleted as u16;
            Ok(deleted)
        }
        3 => {
            let deleted = execute!(
                tx,
                CLEANUP_FINISHED_AGENT_CALLS_SQLITE_SQL,
                CLEANUP_FINISHED_AGENT_CALLS_POSTGRES_SQL;
                cutoffs.compact, cap
            )? as i64;
            result.calls += deleted as u16;
            Ok(deleted)
        }
        4 => {
            // Conservatively preserve command receipts while their own canonical
            // operation or any contemporaneous revocation obligation is pending.
            let deleted = execute!(
                tx,
                DELETE_CONTROL_COMMANDS_RETENTION_SQLITE_SQL,
                DELETE_CONTROL_COMMANDS_RETENTION_POSTGRES_SQL;
                cutoffs.command_cutoff, cap
            )? as i64;
            result.commands += deleted as u16;
            Ok(deleted)
        }
        _ => Ok(0),
    }
}
