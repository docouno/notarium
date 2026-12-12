use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use notarium_core::{
    DomainError,
    auth::{ResourceFacts, Space, SpaceKind, SpaceLifecycle},
    classes::{ClassifiedDocument, DocClass},
    error::{PortError, ValidationReason},
    ids::{
        ContentDigest, FolderId, HistoryIncarnation, LeaseEpoch, NoteId, PrincipalId, RevisionId,
        SpaceId, SpaceSeq,
    },
    model::{HistoryScope, Lifecycle, NoteRef},
    ports::{CallBudget, GetNote, NoteSnapshot, SpaceContext},
    query::{FieldObservation, FieldSchema, FieldValue},
    receipt::CausalBasis,
};
use rusqlite::{OptionalExtension, params};
use tokio::sync::Semaphore;

use crate::{
    CanonicalStore, SpaceRecord,
    blobs::FastLocalBlobReadPlan,
    codec::{
        MAX_MSGPACK_DECODE_BYTES, RevisionMetadataEnvelope, RevisionMetadataPayload,
        cancelled_not_committed, deadline_not_committed, decode_msgpack_bounded,
        decode_timestamp_parts, doc_class_from_db, evaluate_fields_with_schema, i64_to_space_seq,
        internal_not_committed, lifecycle_from_db, unavailable_retryable,
    },
    dialect::sqlite::open_rusqlite_readonly_connection,
    domain::common::{CurrentSpaceSchema, FolderAncestryFacts, MAX_FOLDER_DEPTH, NoteHeadRow},
    runtime::{FolderHeadRow, SqlDriverState},
    wal::{SqliteWalCoordinator, read_cancelled},
};

#[cfg(test)]
mod tests;

#[cfg(test)]
type AfterCheckoutReleaseHook = Arc<StdMutex<Option<Box<dyn FnOnce() + Send>>>>;

pub(crate) struct SqliteFastReadPool {
    db_path: PathBuf,
    sem: Arc<Semaphore>,
    checkouts: Arc<tokio::sync::RwLock<()>>,
    writer_active_read_sem: Arc<Semaphore>,
    conns: Arc<StdMutex<Vec<rusqlite::Connection>>>,
    #[cfg(test)]
    after_checkout_release_hook: AfterCheckoutReleaseHook,
}

#[derive(Default)]
struct WorkerReadState {
    dropped: AtomicBool,
    interrupt: StdMutex<Option<rusqlite::InterruptHandle>>,
}

impl WorkerReadState {
    fn interrupt_active(&self) -> bool {
        let active = self.interrupt.lock().expect("worker read interrupt mutex");
        if let Some(handle) = active.as_ref() {
            handle.interrupt();
            return true;
        }
        false
    }
}

struct OuterReadCancelGuard(Arc<WorkerReadState>);

impl Drop for OuterReadCancelGuard {
    fn drop(&mut self) {
        self.0.dropped.store(true, Ordering::Release);
        self.0.interrupt_active();
    }
}

fn native_pool_closed() -> PortError {
    unavailable_retryable(
        "sqlite_fast_pool_closed",
        "SQLite fast read pool closed",
        Duration::from_millis(50),
    )
}

fn native_read_cancelled() -> PortError {
    cancelled_not_committed("sqlite_read_cancelled", "ordinary SQLite read cancelled")
}

fn native_snapshot_deadline() -> PortError {
    deadline_not_committed(
        "sqlite_read_interrupted_deadline",
        "ordinary SQLite read interrupted at deadline",
    )
}

fn native_caller_deadline() -> PortError {
    deadline_not_committed(
        "sqlite_read_caller_deadline",
        "SQLite read exceeded caller deadline",
    )
}

impl SqliteFastReadPool {
    pub fn new(db_path: PathBuf, initial: Vec<rusqlite::Connection>) -> Self {
        let cap = initial.len().max(1);
        Self {
            db_path,
            sem: Arc::new(Semaphore::new(cap)),
            checkouts: Arc::new(tokio::sync::RwLock::new(())),
            writer_active_read_sem: Arc::new(Semaphore::new(1)),
            conns: Arc::new(StdMutex::new(initial)),
            #[cfg(test)]
            after_checkout_release_hook: Arc::new(StdMutex::new(None)),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_after_checkout_release_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .after_checkout_release_hook
            .lock()
            .expect("after checkout release hook mutex") = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn hold_idle_slots(&self) -> tokio::sync::OwnedSemaphorePermit {
        let permits = u32::try_from(self.sem.available_permits()).unwrap();
        assert!(permits > 0);
        Arc::clone(&self.sem)
            .try_acquire_many_owned(permits)
            .unwrap()
    }

    pub async fn close_all(&self) {
        self.sem.close();
        let _drained = self.checkouts.write().await;
        let drained: Vec<rusqlite::Connection> = {
            let mut guard = self.conns.lock().expect("fast read pool mutex");
            std::mem::take(&mut *guard)
        };
        if !drained.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for conn in drained {
                    let _ = conn.close();
                }
            })
            .await;
        }
    }

    pub async fn with_read_conn<F, T>(
        &self,
        wal: &Arc<SqliteWalCoordinator>,
        budget: Option<&CallBudget>,
        op: F,
    ) -> Result<T, PortError>
    where
        F: FnOnce(&rusqlite::Connection) -> Result<T, PortError> + Send + 'static,
        T: Send + 'static,
    {
        self.with_read_conn_and_post(wal, budget, op, Ok).await
    }

    pub async fn with_read_conn_and_post<F, P, T, U>(
        &self,
        wal: &Arc<SqliteWalCoordinator>,
        budget: Option<&CallBudget>,
        op: F,
        post_after_release: P,
    ) -> Result<U, PortError>
    where
        F: FnOnce(&rusqlite::Connection) -> Result<T, PortError> + Send + 'static,
        P: FnOnce(T) -> Result<U, PortError> + Send + 'static,
        T: Send + 'static,
        U: Send + 'static,
    {
        let (mut gate_guard, caller_deadline_tokio) = wal.acquire_reader_gate_slot(budget).await?;

        let permit = match Arc::clone(&self.sem).try_acquire_owned() {
            Ok(p) => p,
            Err(tokio::sync::TryAcquireError::Closed) => {
                return Err(native_pool_closed());
            }
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                tokio::select! {
                    biased;
                    error = read_cancelled(budget) => return Err(error),
                    res = Arc::clone(&self.sem).acquire_owned() => match res {
                        Ok(p) => p,
                        Err(_) => {
                            return Err(native_pool_closed());
                        }
                    },
                    _ = tokio::time::sleep_until(caller_deadline_tokio) => {
                        gate_guard.mark_timeout();
                        return Err(deadline_not_committed(
                            "sqlite_fast_pool_acquire_deadline",
                            "read deadline exceeded waiting for fast SQLite reader slot",
                        ));
                    }
                }
            }
        };

        if budget.is_some_and(|b| b.cancellation.is_cancelled()) {
            return Err(cancelled_not_committed(
                "sqlite_read_cancelled_post_acquire",
                "read cancelled after fast pool checkout",
            ));
        }

        // Shutdown drains actual checkouts. A client parked while waiting for a slot
        // owns no database connection and can resume after the DataRoot has reopened.
        let checkout = Arc::clone(&self.checkouts)
            .try_read_owned()
            .map_err(|_| native_pool_closed())?;
        if self.sem.is_closed() {
            return Err(native_pool_closed());
        }
        let conn_opt = {
            let mut guard = self.conns.lock().expect("fast read pool mutex");
            guard.pop()
        };
        let conn = match conn_opt {
            Some(c) => c,
            None => open_rusqlite_readonly_connection(&self.db_path)?,
        };

        let caller_deadline = caller_deadline_tokio.into_std();
        let caller_cancel = budget.map(|b| b.cancellation.clone());

        #[cfg(test)]
        let after_checkout_release_hook = Arc::clone(&self.after_checkout_release_hook);
        let run = move |wal: &SqliteWalCoordinator,
                        pool: &StdMutex<Vec<rusqlite::Connection>>,
                        db_path: &std::path::Path,
                        worker_state: Arc<WorkerReadState>,
                        started: tokio::sync::oneshot::Sender<Instant>| {
            let cancelled = || {
                caller_cancel.as_ref().is_some_and(|c| c.is_cancelled())
                    || worker_state.dropped.load(Ordering::Acquire)
            };
            let tx_deadline = Instant::now()
                .checked_add(wal.read_deadline())
                .map_or(caller_deadline, |read| caller_deadline.min(read));
            let sql = (|| {
                *worker_state
                    .interrupt
                    .lock()
                    .expect("worker read interrupt mutex") = Some(conn.get_interrupt_handle());
                let _ = started.send(tx_deadline);
                if cancelled() {
                    return Err(native_read_cancelled());
                }
                if Instant::now() >= caller_deadline {
                    return Err(native_caller_deadline());
                }

                let cancel_token = caller_cancel.clone();
                let drop_state = Arc::clone(&worker_state);
                conn.progress_handler(
                    256,
                    Some(move || {
                        cancel_token.as_ref().is_some_and(|c| c.is_cancelled())
                            || drop_state.dropped.load(Ordering::Acquire)
                            || Instant::now() >= tx_deadline
                    }),
                )
                .map_err(|err| {
                    internal_not_committed("sqlite_progress_handler", err.to_string())
                })?;

                let transaction_stmt = |stmt, stage| {
                    conn.prepare_cached(stmt)
                        .and_then(|mut s| s.execute([]))
                        .map_err(|err| {
                            record_rusqlite_busy(wal, &err);
                            map_interrupt_or_internal(err, stage)
                        })
                };
                transaction_stmt("BEGIN DEFERRED", "sqlite_fast_begin_read")?;
                let value = op(&conn)?;
                if cancelled() {
                    return Err(native_read_cancelled());
                }
                if Instant::now() >= tx_deadline {
                    return Err(native_snapshot_deadline());
                }
                transaction_stmt("COMMIT", "sqlite_fast_commit_read")?;
                if Instant::now() >= tx_deadline {
                    return Err(native_snapshot_deadline());
                }
                Ok(value)
            })();

            let _ = conn.progress_handler(0, None::<fn() -> bool>);
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK");
            }
            // Revoke this checkout's interrupt capability before another reader can use it.
            worker_state
                .interrupt
                .lock()
                .expect("worker read interrupt mutex")
                .take();
            if conn.is_autocommit() {
                pool.lock().expect("fast read pool mutex").push(conn);
            } else {
                let _ = conn.close();
                if let Ok(fresh) = open_rusqlite_readonly_connection(db_path) {
                    pool.lock().expect("fast read pool mutex").push(fresh);
                }
            }
            drop(permit);
            let value = match sql {
                Ok(value) => {
                    gate_guard.finish_cleanly();
                    value
                }
                Err(_) if caller_cancel.as_ref().is_some_and(|c| c.is_cancelled()) => {
                    return Err(native_read_cancelled());
                }
                Err(err) => {
                    if matches!(err, PortError::DeadlineExceeded(_)) {
                        gate_guard.mark_timeout();
                    }
                    return Err(err);
                }
            };
            drop(checkout);
            #[cfg(test)]
            {
                let hook = after_checkout_release_hook
                    .lock()
                    .expect("after checkout release hook mutex")
                    .take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            if cancelled() {
                return Err(native_read_cancelled());
            }
            if Instant::now() >= caller_deadline {
                return Err(native_caller_deadline());
            }
            let result = post_after_release(value);
            if cancelled() {
                return Err(native_read_cancelled());
            }
            if Instant::now() >= caller_deadline {
                return Err(native_caller_deadline());
            }
            result
        };

        let state = Arc::new(WorkerReadState::default());
        let _cancel_on_drop = OuterReadCancelGuard(Arc::clone(&state));
        let (started, start) = tokio::sync::oneshot::channel();
        let worker_state = Arc::clone(&state);
        let pool = Arc::clone(&self.conns);
        let db_path = self.db_path.clone();
        let wal = Arc::clone(wal);
        let executor = wal.storage_executor.clone();
        let task =
            executor.spawn_blocking(move || run(&wal, &pool, &db_path, worker_state, started));

        let snapshot_timeout = async {
            if let Ok(deadline) = start.await {
                tokio::time::sleep_until(deadline.into()).await;
                if state.interrupt_active() {
                    return;
                }
            }
            // SQL has already released this checkout. Only the caller can cancel post-processing.
            std::future::pending::<()>().await;
        };
        tokio::select! {
            biased;
            error = read_cancelled(budget) => Err(error),
            result = task => result.map_err(|err| internal_not_committed("sqlite_fast_read_join", err.to_string()))?,
            _ = tokio::time::sleep_until(caller_deadline_tokio) => Err(native_caller_deadline()),
            _ = snapshot_timeout => Err(native_snapshot_deadline()),
        }
    }
}

fn record_rusqlite_busy(wal: &SqliteWalCoordinator, err: &rusqlite::Error) {
    if let rusqlite::Error::SqliteFailure(ffi_err, _) = err
        && matches!(
            ffi_err.code,
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
        )
    {
        wal.record_busy_if_any("SQLITE_BUSY");
        return;
    }
    wal.record_busy_if_any(&err.to_string());
}

pub(crate) async fn get_note_sqlite_local_fast(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: GetNote,
) -> Result<NoteSnapshot, PortError> {
    if request.revision.is_some() {
        return Err(internal_not_committed(
            "sqlite_fast_historical_disallowed",
            "live-head SQLite fast path does not serve historical revisions",
        ));
    }
    let caller_deadline =
        crate::runtime::deadline_after(tokio::time::Instant::now(), ctx.budget.remaining);
    store.ensure_open()?;
    let SqlDriverState::Sqlite { fast_read_pool, .. } = &store.inner.sql else {
        return Err(internal_not_committed(
            "sqlite_fast_wrong_driver",
            "expected Sqlite driver",
        ));
    };
    let wal = store.inner.wal_coord.get().ok_or_else(|| {
        internal_not_committed(
            "sqlite_wal_coord_missing",
            "SqliteWalCoordinator not initialized",
        )
    })?;
    let local_store = store.local_store_arc().ok_or_else(|| {
        internal_not_committed("sqlite_fast_missing_local_cas", "expected LocalBlobStore")
    })?;

    // When `WriteBatchActor` has active write operations in flight, bound concurrent CPU/IO-heavy
    // external `get_note` snapshots (SQLite + Zstd + BLAKE3) via FIFO `writer_active_read_sem`
    // so hundreds of concurrent reader tasks never starve the single-threaded SQLite writer or Phase-1!
    let writer_active = store
        .inner
        .writer_coord
        .get()
        .is_some_and(|w| w.has_active_sqlite_ops());
    let _active_read_permit = if writer_active {
        if ctx.budget.cancellation.is_cancelled() {
            return Err(cancelled_not_committed(
                "sqlite_read_cancelled_pre_acquire",
                "ordinary SQLite read cancelled before acquire",
            ));
        }
        if ctx.budget.remaining.is_zero() {
            return Err(deadline_not_committed(
                "sqlite_read_zero_budget",
                "ordinary SQLite read budget expired",
            ));
        }
        let permit = match Arc::clone(&fast_read_pool.writer_active_read_sem).try_acquire_owned() {
            Ok(p) => Some(p),
            Err(tokio::sync::TryAcquireError::Closed) => None,
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                tokio::select! {
                    biased;
                    error = read_cancelled(Some(&ctx.budget)) => return Err(error),
                    res = Arc::clone(&fast_read_pool.writer_active_read_sem).acquire_owned() => res.ok(),
                    _ = tokio::time::sleep_until(caller_deadline) => {
                        return Err(deadline_not_committed(
                            "sqlite_read_lane_deadline",
                            "ordinary SQLite read exceeded deadline waiting for active read lane",
                        ));
                    }
                }
            }
        };
        if let Some(w) = store.inner.writer_coord.get() {
            w.yield_during_sqlite_phase1_burst(&ctx.budget).await;
        }
        permit
    } else {
        None
    };

    ctx.budget.remaining = caller_deadline.saturating_duration_since(tokio::time::Instant::now());
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let req_note = request.note.clone();
    let causal = request.causal.clone();
    let wal_for_err = Arc::clone(wal);

    let (tx_result, mut boundary) = fast_read_pool
        .with_read_conn_and_post(
            wal,
            Some(&ctx.budget),
            move |conn| {
                let space_rec =
                    load_space_record_rusqlite_read(conn, &scope.space_id, &wal_for_err)?;
                space_rec.scope.check(&scope)?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut boundary = auth.check_space_boundary(&space_rec.space)?;

                let inner = (|| -> Result<_, PortError> {
                    let required_seq = match &causal {
                        CausalBasis::Exact(receipts) => {
                            let mut max_s = SpaceSeq::ZERO;
                            for r in receipts.for_scope(&scope)? {
                                let s = r.seq();
                                if s > SpaceSeq::ZERO {
                                    if s > space_rec.last_seq {
                                        return Err(DomainError::validation(
                                            ValidationReason::InvalidCutoff,
                                        )
                                        .into());
                                    }
                                    let mut cstmt = conn
                                        .prepare_cached(
                                            "SELECT 1 FROM change_commands
                                             WHERE space_id = ?1 AND history_incarnation = ?2 AND last_seq = ?3
                                             LIMIT 1",
                                        )
                                        .map_err(|err| {
                                            internal_not_committed(
                                                "sqlite_check_cutoff",
                                                err.to_string(),
                                            )
                                        })?;
                                    let found: Option<i64> = cstmt
                                        .query_row(
                                            params![
                                                scope.space_id.as_str(),
                                                scope.incarnation.as_bytes().as_slice(),
                                                s.get() as i64,
                                            ],
                                            |row| row.get(0),
                                        )
                                        .optional()
                                        .map_err(|err| {
                                            map_interrupt_or_internal(err, "sqlite_check_cutoff")
                                        })?;
                                    if found.is_none() {
                                        return Err(DomainError::validation(
                                            ValidationReason::InvalidCutoff,
                                        )
                                        .into());
                                    }
                                }
                                max_s = max_s.max(s);
                            }
                            max_s
                        }
                        CausalBasis::Await(wm) => {
                            let s = wm.required(&scope)?;
                            if s > space_rec.last_seq {
                                return Err(
                                    DomainError::validation(ValidationReason::InvalidCutoff).into(),
                                );
                            }
                            s
                        }
                    };
                    if required_seq > space_rec.last_seq {
                        return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
                    }

                    if is_note_purge_fenced_rusqlite(conn, &scope.space_id, req_note.as_str())? {
                        return Err(DomainError::ResourceNotFound.into());
                    }

                    let live_head = load_note_head_row_rusqlite(conn, &scope.space_id, &req_note)?;
                    if live_head.lifecycle == Lifecycle::Purged {
                        return Err(DomainError::ResourceNotFound.into());
                    }

                    let (live_facts, ancestry) = build_resource_facts_rusqlite(
                        conn,
                        &space_rec.space,
                        &live_head.parent_folder_id,
                        live_head.doc_class,
                        Some(live_head.note_id.clone()),
                        false,
                    )?;
                    let live_effective_lc = crate::domain::common::combine_lifecycle(
                        live_head.lifecycle,
                        ancestry.folder_lifecycle,
                    );
                    if live_effective_lc == Lifecycle::Purged {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    boundary.merge(auth.check_read(&live_facts)?);

                    let target_rev_id = live_head.head_rev_id.clone();
                    let raw_meta: Option<Vec<u8>> = {
                        let mut rstmt = conn
                            .prepare_cached(
                                "SELECT metadata_msgpack FROM revisions
                                 WHERE space_id = ?1 AND rev_id = ?2 AND entity_type = 'note' AND entity_key = ?3",
                            )
                            .map_err(|err| {
                                internal_not_committed("sqlite_get_note_rev", err.to_string())
                            })?;
                        rstmt
                            .query_row(
                                params![
                                    scope.space_id.as_str(),
                                    target_rev_id.as_str(),
                                    req_note.as_str(),
                                ],
                                |row| row.get(0),
                            )
                            .optional()
                            .map_err(|err| map_interrupt_or_internal(err, "sqlite_get_note_rev"))?
                    };
                    let Some(raw_meta) = raw_meta else {
                        return Err(DomainError::ResourceNotFound.into());
                    };
                    let env = RevisionMetadataEnvelope::decode(&raw_meta)?;
                    let RevisionMetadataPayload::Note(nm) = env.payload else {
                        return Err(internal_not_committed(
                            "corrupt_note_rev_payload",
                            "expected Note metadata payload",
                        ));
                    };
                    if nm.lifecycle == Lifecycle::Purged {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let digest = nm.content_digest.ok_or_else(|| {
                        internal_not_committed(
                            "note_rev_missing_digest",
                            "note revision lacks digest",
                        )
                    })?;
                    let provenance = ancestry.note_provenance(
                        &req_note,
                        &nm.slug,
                        nm.title,
                        live_head.last_actor_id,
                        live_head.updated_at,
                    );
                    let parent_opt = (nm.parent_folder_id != space_rec.root_folder_id)
                        .then_some(nm.parent_folder_id);
                    let effective_lc = live_effective_lc;

                    let fields: BTreeMap<String, FieldObservation<FieldValue>> =
                        if live_head.doc_class == DocClass::EncryptedNote {
                            BTreeMap::new()
                        } else {
                            let cur_schema =
                                load_current_space_schema_rusqlite(conn, &scope.space_id)?;
                            if cur_schema.as_ref().map(|s| &s.schema_revision)
                                == nm.schema_revision.as_ref()
                            {
                                nm.evaluated_fields
                            } else {
                                evaluate_fields_with_schema(
                                    nm.raw_fields.as_ref(),
                                    nm.diagnostics.first(),
                                    cur_schema.as_ref().map(|s| &s.fields),
                                )
                            }
                        };

                    let (raw_size, pub_id) =
                        load_active_blob_meta_rusqlite(conn, &scope.space_id, digest)?;
                    let fast_local_read = FastLocalBlobReadPlan::new(
                        Arc::clone(&local_store),
                        scope.space_id.clone(),
                        pub_id,
                        digest,
                        raw_size,
                    );

                    Ok((
                        target_rev_id,
                        live_facts,
                        effective_lc,
                        digest,
                        parent_opt,
                        nm.byte_size,
                        fields,
                        nm.diagnostics,
                        provenance,
                        fast_local_read,
                    ))
                })();

                Ok((inner, boundary))
            },
            move |(inner, boundary)| match inner {
                Err(err) => Ok((Err(err), boundary)),
                Ok((
                    rev_id,
                    live_facts,
                    lifecycle,
                    digest,
                    parent_opt,
                    byte_size,
                    fields,
                    diagnostics,
                    provenance,
                    fast_local_read,
                )) => {
                    let (eager_raw, deferred) = if byte_size <= 64 * 1024 {
                        let pub_id = fast_local_read.publication_id().to_owned();
                        match fast_local_read.read_verified_or_not_found() {
                            Ok(outcome) => (Some((pub_id, outcome)), None),
                            Err(err) => return Ok((Err(err), boundary)),
                        }
                    } else {
                        (None, Some(fast_local_read))
                    };
                    Ok((
                        Ok((
                            rev_id,
                            live_facts,
                            lifecycle,
                            digest,
                            parent_opt,
                            byte_size,
                            fields,
                            diagnostics,
                            provenance,
                            eager_raw,
                            deferred,
                        )),
                        boundary,
                    ))
                }
            },
        )
        .await?;

    let (
        rev_id,
        initial_facts,
        lifecycle,
        digest,
        parent_opt,
        byte_size,
        fields,
        diagnostics,
        provenance,
        eager_raw_bytes,
        deferred_plan,
    ) = match tx_result {
        Ok(found) => found,
        Err(err) => {
            if ctx.budget.cancellation.is_cancelled() {
                boundary.discard();
                return Err(native_read_cancelled());
            }
            if tokio::time::Instant::now() >= caller_deadline {
                boundary.discard();
                return Err(native_caller_deadline());
            }
            return boundary.finish_boundary(ctx.auth(), Err(err));
        }
    };

    let post_res: Result<(ClassifiedDocument, notarium_core::auth::PendingTaint), PortError> = async {
        let raw_bytes = match (eager_raw_bytes, deferred_plan) {
            (Some((pub_id, outcome)), _) => {
                ctx.budget.remaining =
                    caller_deadline.saturating_duration_since(tokio::time::Instant::now());
                store
                    .resolve_local_read_outcome(
                        &ctx.scope().space_id,
                        &pub_id,
                        outcome,
                        Some(&ctx.budget),
                    )
                    .await?
            }
            (None, Some(plan)) => {
                let pub_id = plan.publication_id().to_owned();
                let outcome = tokio::select! {
                    biased;
                    _ = ctx.budget.cancellation.cancelled() => return Err(native_read_cancelled()),
                    _ = tokio::time::sleep_until(caller_deadline) => return Err(native_caller_deadline()),
                    res = plan.read_verified_or_not_found_async() => res?,
                };
                ctx.budget.remaining =
                    caller_deadline.saturating_duration_since(tokio::time::Instant::now());
                store
                    .resolve_local_read_outcome(
                        &ctx.scope().space_id,
                        &pub_id,
                        outcome,
                        Some(&ctx.budget),
                    )
                    .await?
            }
            (None, None) => unreachable!("local fast path always builds FastLocalBlobReadPlan"),
        };
        let content = String::from_utf8(raw_bytes).map_err(|_| {
            internal_not_committed("get_note_utf8", "note carrier is not valid UTF-8")
        })?;

        ctx.budget.remaining =
            caller_deadline.saturating_duration_since(tokio::time::Instant::now());
        let (live_facts, live_lifecycle, recheck_taint) =
            crate::domain::notes::recheck_note_read(store, &ctx, &request.note, false).await?;
        if live_facts.class != initial_facts.class || live_facts.project != initial_facts.project {
            recheck_taint.discard();
            return Err(DomainError::ResourceNotFound.into());
        }

        let mut document = ClassifiedDocument::from_canonical(
            NoteRef {
                space_id: ctx.scope().space_id.clone(),
                note_id: request.note,
            },
            rev_id,
            initial_facts,
            lifecycle,
            content,
            digest,
        )?;
        document.bind_current(live_facts, live_lifecycle)?;
        Ok((document, recheck_taint))
    }
    .await;
    let (document, recheck_taint) = match post_res {
        Ok(found) => found,
        Err(err) => {
            drop(_active_read_permit);
            if ctx.budget.cancellation.is_cancelled() {
                boundary.discard();
                return Err(native_read_cancelled());
            }
            if tokio::time::Instant::now() >= caller_deadline {
                boundary.discard();
                return Err(native_caller_deadline());
            }
            return boundary.finish_boundary(ctx.auth(), Err(err));
        }
    };
    boundary.merge(recheck_taint);

    if writer_active {
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }
    drop(_active_read_permit);
    if ctx.budget.cancellation.is_cancelled() {
        boundary.discard();
        return Err(native_read_cancelled());
    }
    if tokio::time::Instant::now() >= caller_deadline {
        boundary.discard();
        return Err(native_caller_deadline());
    }

    boundary.commit(ctx.auth());
    Ok(NoteSnapshot {
        document,
        parent: parent_opt,
        byte_size,
        fields,
        diagnostics,
        provenance: Some(provenance),
    })
}

// ============================================================================
// Synchronous `rusqlite::Connection::prepare_cached` Read Helpers
// ============================================================================

fn load_space_record_rusqlite_read(
    conn: &rusqlite::Connection,
    space_id: &SpaceId,
    wal: &SqliteWalCoordinator,
) -> Result<SpaceRecord, PortError> {
    match load_space_record_rusqlite(conn, space_id) {
        Ok(rec) => Ok(rec),
        Err(err) => {
            wal.record_busy_if_any(&format!("{err:?}"));
            Err(err)
        }
    }
}

pub(crate) fn load_space_record_rusqlite(
    conn: &rusqlite::Connection,
    space_id: &SpaceId,
) -> Result<SpaceRecord, PortError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT history_incarnation, root_folder_id, slug, space_kind, owner_id,
                    lifecycle_state, active_epoch, last_seq, created_at_sec, created_at_nsec
             FROM spaces WHERE space_id = ?1",
        )
        .map_err(|err| internal_not_committed("sqlite_load_space", err.to_string()))?;

    let row_opt = stmt
        .query_row(params![space_id.as_str()], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)? as i32,
            ))
        })
        .optional()
        .map_err(|err| map_interrupt_or_internal(err, "sqlite_load_space"))?;

    let (
        inc_bytes,
        root_raw,
        slug,
        kind_raw,
        owner_raw,
        lc_raw,
        active_epoch_raw,
        last_seq_raw,
        sec,
        nsec,
    ) = row_opt.ok_or(DomainError::ResourceNotFound)?;

    let inc_arr: [u8; 16] = inc_bytes
        .try_into()
        .map_err(|_| internal_not_committed("corrupt_incarnation", "incarnation not 16 bytes"))?;
    let incarnation = HistoryIncarnation::from_bytes(inc_arr);
    let root_folder_id = FolderId::parse(&root_raw)
        .map_err(|_| internal_not_committed("corrupt_root_folder", "invalid root_folder_id"))?;
    let owner = PrincipalId::parse(&owner_raw)
        .map_err(|_| internal_not_committed("corrupt_owner_id", "invalid owner_id"))?;
    let kind = match kind_raw.as_str() {
        "personal" => SpaceKind::Personal,
        "shared" => SpaceKind::Shared,
        "instance" => SpaceKind::Instance,
        other => {
            return Err(internal_not_committed(
                "corrupt_space_kind",
                format!("unexpected space_kind '{other}'"),
            ));
        }
    };
    let lifecycle = match lc_raw.as_str() {
        "active" => SpaceLifecycle::Active,
        "closing" => SpaceLifecycle::Closing,
        "archived" => SpaceLifecycle::Archived,
        other => {
            return Err(internal_not_committed(
                "corrupt_space_lifecycle",
                format!("unexpected space lifecycle '{other}'"),
            ));
        }
    };
    let active_epoch = LeaseEpoch::new(
        u64::try_from(active_epoch_raw)
            .map_err(|_| internal_not_committed("corrupt_epoch", "negative active_epoch"))?,
    )?;
    let last_seq = i64_to_space_seq(last_seq_raw)?;
    let created_at = decode_timestamp_parts(sec, nsec)?;

    Ok(SpaceRecord {
        space: Space {
            id: space_id.clone(),
            lifecycle,
            kind,
        },
        scope: HistoryScope {
            space_id: space_id.clone(),
            incarnation,
        },
        root_folder_id,
        slug,
        owner,
        active_epoch,
        last_seq,
        created_at,
    })
}

pub(crate) fn map_interrupt_or_internal(err: rusqlite::Error, code: &'static str) -> PortError {
    if let rusqlite::Error::SqliteFailure(ffi_err, _) = &err
        && ffi_err.code == rusqlite::ErrorCode::OperationInterrupted
    {
        return deadline_not_committed(
            "sqlite_read_interrupted_deadline",
            "ordinary SQLite read interrupted at deadline",
        );
    }
    internal_not_committed(code, err.to_string())
}

fn is_note_purge_fenced_rusqlite(
    conn: &rusqlite::Connection,
    space_id: &SpaceId,
    note_id: &str,
) -> Result<bool, PortError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT 1 FROM revision_purge_fences WHERE space_id = ?1 AND note_id = ?2 LIMIT 1",
        )
        .map_err(|err| internal_not_committed("sqlite_check_purge_fence", err.to_string()))?;
    let found: Option<i64> = stmt
        .query_row(params![space_id.as_str(), note_id], |r| r.get(0))
        .optional()
        .map_err(|err| map_interrupt_or_internal(err, "sqlite_check_purge_fence"))?;
    Ok(found.is_some())
}

fn load_note_head_row_opt_rusqlite(
    conn: &rusqlite::Connection,
    space_id: &SpaceId,
    note_id: &NoteId,
) -> Result<Option<NoteHeadRow>, PortError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT parent_folder_id, slug, slug_fold, title, title_fold, doc_class,
                    head_rev_id, content_blake3, byte_size, lifecycle_state,
                    visibility_mask, settlement_successor_id, created_seq, updated_seq,
                    created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id
             FROM note_heads WHERE space_id = ?1 AND note_id = ?2",
        )
        .map_err(|err| internal_not_committed("sqlite_load_note_head", err.to_string()))?;

    let raw_opt = stmt
        .query_row(params![space_id.as_str(), note_id.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<Vec<u8>>>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, i64>(10)? as i32,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, i64>(12)?,
                r.get::<_, i64>(13)?,
                r.get::<_, i64>(14)?,
                r.get::<_, i64>(15)? as i32,
                r.get::<_, i64>(16)?,
                r.get::<_, i64>(17)? as i32,
                r.get::<_, String>(18)?,
            ))
        })
        .optional()
        .map_err(|err| map_interrupt_or_internal(err, "sqlite_load_note_head"))?;

    let Some((
        parent_raw,
        slug,
        slug_fold,
        title,
        title_fold,
        class_raw,
        head_rev_raw,
        digest_raw,
        byte_size_raw,
        lc_raw,
        visibility_mask,
        succ_raw,
        created_seq_raw,
        updated_seq_raw,
        c_sec,
        c_nsec,
        u_sec,
        u_nsec,
        actor_raw,
    )) = raw_opt
    else {
        return Ok(None);
    };

    let parent_folder_id = FolderId::parse(&parent_raw)
        .map_err(|_| internal_not_committed("corrupt_note_parent", "invalid parent_folder_id"))?;
    let doc_class = doc_class_from_db(&class_raw)?;
    let head_rev_id = RevisionId::parse(&head_rev_raw)
        .map_err(|_| internal_not_committed("corrupt_note_rev", "invalid head_rev_id"))?;
    let content_digest = match digest_raw {
        Some(b) => {
            let arr: [u8; 32] = b.try_into().map_err(|_| {
                internal_not_committed("corrupt_note_digest", "content_blake3 != 32B")
            })?;
            Some(ContentDigest::from_bytes(arr))
        }
        None => None,
    };
    let byte_size = u64::try_from(byte_size_raw)
        .map_err(|_| internal_not_committed("corrupt_byte_size", "negative byte_size"))?;
    let lifecycle = lifecycle_from_db(&lc_raw)?;
    let settlement_successor_id = match succ_raw {
        Some(s) => Some(
            NoteId::parse(&s)
                .map_err(|_| internal_not_committed("corrupt_successor_id", "invalid successor"))?,
        ),
        None => None,
    };
    let created_seq = i64_to_space_seq(created_seq_raw)?;
    let updated_seq = i64_to_space_seq(updated_seq_raw)?;
    let created_at = decode_timestamp_parts(c_sec, c_nsec)?;
    let updated_at = decode_timestamp_parts(u_sec, u_nsec)?;
    let last_actor_id = PrincipalId::parse(&actor_raw)
        .map_err(|_| internal_not_committed("corrupt_last_actor", "invalid last_actor_id"))?;

    Ok(Some(NoteHeadRow {
        note_id: note_id.clone(),
        parent_folder_id,
        slug,
        slug_fold,
        title,
        title_fold,
        doc_class,
        head_rev_id,
        content_digest,
        byte_size,
        lifecycle,
        visibility_mask,
        settlement_successor_id,
        created_seq,
        updated_seq,
        created_at,
        updated_at,
        last_actor_id,
    }))
}

fn load_note_head_row_rusqlite(
    conn: &rusqlite::Connection,
    space_id: &SpaceId,
    note_id: &NoteId,
) -> Result<NoteHeadRow, PortError> {
    load_note_head_row_opt_rusqlite(conn, space_id, note_id)?
        .ok_or_else(|| DomainError::ResourceNotFound.into())
}

fn load_folder_head_row_rusqlite(
    conn: &rusqlite::Connection,
    space_id: &SpaceId,
    folder_id: &FolderId,
) -> Result<FolderHeadRow, PortError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT parent_folder_id, is_root, slug, slug_fold, display_name,
                    is_project, project_slug, project_slug_fold, description,
                    cover_note_id, write_lock_json, lifecycle_state, head_rev_id
             FROM folder_heads WHERE space_id = ?1 AND folder_id = ?2",
        )
        .map_err(|err| internal_not_committed("sqlite_load_folder", err.to_string()))?;

    let row_opt = stmt
        .query_row(params![space_id.as_str(), folder_id.as_str()], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, i64>(1)? as i32,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)? as i32,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, String>(11)?,
                r.get::<_, String>(12)?,
            ))
        })
        .optional()
        .map_err(|err| map_interrupt_or_internal(err, "sqlite_load_folder"))?;

    let (
        parent_raw,
        is_root_raw,
        slug,
        slug_fold,
        display_name,
        is_proj_raw,
        project_slug,
        project_slug_fold,
        description,
        cover_raw,
        write_lock_json,
        lc_raw,
        head_rev_raw,
    ) = row_opt.ok_or(DomainError::ResourceNotFound)?;

    let parent_folder_id = match parent_raw {
        Some(s) => Some(FolderId::parse(&s).map_err(|_| {
            internal_not_committed("corrupt_parent_folder", "invalid parent_folder_id")
        })?),
        None => None,
    };
    let cover_note_id =
        match cover_raw {
            Some(s) => Some(NoteId::parse(&s).map_err(|_| {
                internal_not_committed("corrupt_cover_note", "invalid cover_note_id")
            })?),
            None => None,
        };
    let head_rev_id = RevisionId::parse(&head_rev_raw)
        .map_err(|_| internal_not_committed("corrupt_folder_rev", "invalid head_rev_id"))?;
    let lifecycle = lifecycle_from_db(&lc_raw)?;

    Ok(FolderHeadRow {
        folder_id: folder_id.clone(),
        parent_folder_id,
        is_root: is_root_raw != 0,
        slug,
        slug_fold,
        display_name,
        is_project: is_proj_raw != 0,
        project_slug,
        project_slug_fold,
        description,
        cover_note_id,
        write_locked: write_lock_json.is_some(),
        lifecycle,
        head_rev_id,
        updated_seq: None,
    })
}

fn load_folder_ancestry_rusqlite(
    conn: &rusqlite::Connection,
    space_id: &SpaceId,
    folder_id: &FolderId,
    require_all_active: bool,
) -> Result<FolderAncestryFacts, PortError> {
    let mut ancestors = Vec::new();
    let mut ancestor_revisions = Vec::new();
    let mut segments_rev = Vec::new();
    let mut visited = BTreeSet::new();
    let mut write_locked = false;
    let mut current = folder_id.clone();
    let mut project = None;
    let mut cover_note = None;
    let mut folder_lifecycle = Lifecycle::Active;

    for _depth in 0..=MAX_FOLDER_DEPTH {
        if !visited.insert(current.clone()) {
            return Err(internal_not_committed(
                "folder_cycle_detected",
                "corrupt cycle in folder_heads",
            ));
        }
        let row = load_folder_head_row_rusqlite(conn, space_id, &current)?;
        if require_all_active && row.lifecycle != Lifecycle::Active {
            return Err(DomainError::ResourceNotFound.into());
        }
        folder_lifecycle =
            crate::domain::common::combine_lifecycle(folder_lifecycle, row.lifecycle);
        if row.write_locked {
            write_locked = true;
        }
        if ancestors.is_empty() {
            cover_note = row.cover_note_id;
        }
        if row.is_project && project.is_none() {
            project = Some(row.folder_id.clone());
        }
        ancestors.push(row.folder_id.clone());
        ancestor_revisions.push(row.head_rev_id.clone());
        if row.is_root {
            segments_rev.reverse();
            let folder_path = if segments_rev.is_empty() {
                String::new()
            } else {
                segments_rev.join("/")
            };
            let is_root_child = ancestors.len() == 1;
            return Ok(FolderAncestryFacts {
                ancestors,
                ancestor_revisions,
                write_locked,
                is_root_child,
                folder_path,
                project,
                cover_note,
                folder_lifecycle,
            });
        }
        segments_rev.push(row.slug);
        current = row.parent_folder_id.ok_or_else(|| {
            internal_not_committed(
                "non_root_missing_parent",
                "non-root folder missing parent_folder_id",
            )
        })?;
    }

    Err(internal_not_committed(
        "folder_depth_exceeded",
        "folder tree exceeded MAX_FOLDER_DEPTH",
    ))
}

pub(crate) fn build_resource_facts_rusqlite(
    conn: &rusqlite::Connection,
    space: &Space,
    parent_folder_id: &FolderId,
    class: DocClass,
    note: Option<NoteId>,
    require_active_folders: bool,
) -> Result<(ResourceFacts, FolderAncestryFacts), PortError> {
    let anc =
        load_folder_ancestry_rusqlite(conn, &space.id, parent_folder_id, require_active_folders)?;
    let facts = ResourceFacts {
        space: space.clone(),
        class,
        project: anc.project.clone(),
        ancestor_folders: anc.ancestors.clone(),
        folder_write_locked: anc.write_locked,
        note,
    };
    Ok((facts, anc))
}

fn load_active_blob_meta_rusqlite(
    conn: &rusqlite::Connection,
    space_id: &SpaceId,
    digest: ContentDigest,
) -> Result<(u64, String), PortError> {
    let row_opt = {
        let mut stmt = conn
            .prepare_cached(
                "SELECT raw_size, blob_state, current_publication_id
                 FROM blob_catalog WHERE space_id = ?1 AND content_blake3 = ?2 AND admission_state='open' AND ref_count > 0",
            )
            .map_err(|err| internal_not_committed("sqlite_load_blob_meta", err.to_string()))?;
        stmt.query_row(
            params![space_id.as_str(), digest.as_bytes().as_slice()],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|err| map_interrupt_or_internal(err, "sqlite_load_blob_meta"))?
    };

    let Some((raw_size, state, pub_opt)) = row_opt else {
        return Err(DomainError::ResourceNotFound.into());
    };
    if state != "active" {
        return Err(DomainError::ResourceNotFound.into());
    }
    let pub_id = pub_opt.ok_or_else(|| {
        internal_not_committed(
            "missing_local_publication_id",
            "active local blob missing current_publication_id",
        )
    })?;
    let mut pstmt = conn
        .prepare_cached(
            "SELECT state, part_count FROM blob_publications WHERE space_id = ?1 AND publication_id = ?2",
        )
        .map_err(|err| internal_not_committed("sqlite_load_pub_meta", err.to_string()))?;
    let p_opt: Option<(String, i64)> = pstmt
        .query_row(params![space_id.as_str(), &pub_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()
        .map_err(|err| map_interrupt_or_internal(err, "sqlite_load_pub_meta"))?;
    let Some((p_state, p_cnt)) = p_opt else {
        return Err(internal_not_committed(
            "corrupt_active_pub",
            "active publication missing",
        ));
    };
    if p_state != "active" {
        return Err(DomainError::ResourceNotFound.into());
    }
    let _ = u32::try_from(p_cnt)
        .map_err(|_| internal_not_committed("corrupt_part_count", "negative part_count"))?;

    let raw_size = u64::try_from(raw_size)
        .map_err(|_| internal_not_committed("corrupt_raw_size", "negative raw_size"))?;
    Ok((raw_size, pub_id))
}

fn load_current_space_schema_rusqlite(
    conn: &rusqlite::Connection,
    space_id: &SpaceId,
) -> Result<Option<CurrentSpaceSchema>, PortError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT schema_rev_id, schema_note_id, descriptor_msgpack, descriptor_fingerprint
             FROM space_field_schemas
             WHERE space_id = ?1 AND is_current = 1
             LIMIT 1",
        )
        .map_err(|err| internal_not_committed("sqlite_load_space_schema", err.to_string()))?;

    let raw_opt = stmt
        .query_row(params![space_id.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })
        .optional()
        .map_err(|err| map_interrupt_or_internal(err, "sqlite_load_space_schema"))?;

    let Some((rev_raw, note_raw, msgpack, fp_bytes)) = raw_opt else {
        return Ok(None);
    };
    let schema_revision = RevisionId::parse(&rev_raw)
        .map_err(|_| internal_not_committed("corrupt_schema_rev", "invalid schema_rev_id"))?;
    let schema_note_id = NoteId::parse(&note_raw)
        .map_err(|_| internal_not_committed("corrupt_schema_note", "invalid schema_note_id"))?;
    let arr: [u8; 32] = fp_bytes.try_into().map_err(|_| {
        internal_not_committed("corrupt_schema_fp", "descriptor_fingerprint != 32B")
    })?;
    let fields: BTreeMap<String, FieldSchema> =
        decode_msgpack_bounded(&msgpack, MAX_MSGPACK_DECODE_BYTES)?;

    Ok(Some(CurrentSpaceSchema {
        schema_revision,
        schema_note_id,
        descriptor_fingerprint: ContentDigest::from_bytes(arr),
        fields,
    }))
}
