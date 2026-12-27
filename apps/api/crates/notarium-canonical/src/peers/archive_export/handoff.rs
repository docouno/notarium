use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, JobDelegation},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ArtifactId, ContentDigest, InstallationId, JobId, SpaceId, SpaceSeq},
    model::HistoryScope,
    ports::{
        ArchiveRevocationLease, CallBudget, Cancellation, RegisteredArchiveReaders, SpaceContext,
    },
};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, Row};

use crate::{
    CanonicalStore,
    codec::{
        MAX_MSGPACK_DECODE_BYTES, cancelled_not_committed, deadline_not_committed,
        decode_msgpack_bounded, doc_class_from_db, encode_msgpack, internal_not_committed,
        unavailable_retryable,
    },
    domain::common::CommandDeadline,
    runtime::{SqlDriverState, load_space_record},
    sql_exec::{BackendConn, PgTransactionLease, on_backend, on_backend_sql},
};

use super::{EXPORT_TTL_MS, invalid, privacy_generation_tx, sql_error};
use crate::peers::{
    ArchiveCleanupCursor, StoredJobPayloadV1,
    archive_import::{ArchiveObject, ArchiveObjectKind},
    authorize_full_space_export, authorize_job_read_on_space, decode_job_delegation,
    decode_job_payload, job_clock_ms,
};

/// The immutable descriptor binds the reader's taint to the exported cut.
/// A descriptor missing the mask cannot authorize a download.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredExport {
    pub object: ArchiveObject,
    pub chat_taint_mask: u32,
}

#[derive(Clone, Debug)]
pub struct ExportPublication {
    pub descriptor: StoredExport,
    pub cut: SpaceSeq,
    pub privacy_generation: u64,
    pub files: u64,
}

/// An opened, immutable publication bound to its two credential ceilings.
pub struct CommittedExport {
    descriptor: StoredExport,
    binding: ExportBinding,
    caller: JobDelegation,
    origin: JobDelegation,
    selection: ExportSelection,
}

#[derive(Clone)]
enum ExportSelection {
    WholeSpace,
    Selected(Arc<SelectedNotes>),
}

struct SelectedNotes {
    count: usize,
    encrypted: bool,
    // This reader has one immutable history and privacy generation. Its
    // canonical visibility facts can be reused only at the same Space sequence.
    visible: Mutex<Option<(SpaceSeq, BTreeSet<DocClass>)>>,
}

struct ExportAccess {
    seq: SpaceSeq,
    caller: EngineAuthContext,
    origin: Option<EngineAuthContext>,
    selection: ExportSelection,
}

#[derive(Clone)]
struct ExportBinding {
    id: ArtifactId,
    job: JobId,
    generation: u64,
    expires: i64,
    namespace: ContentDigest,
}

impl CommittedExport {
    pub fn object(&self) -> &ArchiveObject {
        &self.descriptor.object
    }

    pub fn chat_taint_mask(&self) -> u32 {
        self.descriptor.chat_taint_mask
    }

    pub fn expires_at_ms(&self) -> i64 {
        self.binding.expires
    }

    pub fn caller(&self) -> &JobDelegation {
        &self.caller
    }

    pub fn origin(&self) -> &JobDelegation {
        &self.origin
    }
}

/// Issued after the live visibility check and consumed by one handoff.
pub struct ExportChunkPermit {
    binding: ExportBinding,
    installation: InstallationId,
    scope: HistoryScope,
    access: ExportAccess,
    registration: Arc<dyn ArchiveRevocationLease>,
    revoked: Cancellation,
}

enum ChunkState {
    Pending,
    Delivered,
    Closed,
}

struct ChunkDelivery(Arc<Mutex<ChunkState>>);

impl ChunkDelivery {
    fn settle(&self) -> bool {
        let mut state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if matches!(*state, ChunkState::Delivered) {
            return true;
        }
        *state = ChunkState::Closed;
        false
    }
}

impl Drop for ChunkDelivery {
    fn drop(&mut self) {
        self.settle();
    }
}

pub type ExpiredExport = (ArchiveCleanupCursor, Result<StoredExport, PortError>);

impl CanonicalStore {
    /// Returns a bounded worklist. The committed registry doubles as the
    /// cleanup journal until deletion of the exact sealed generation succeeds.
    pub async fn expired_export_objects(
        &self,
        budget: &CallBudget,
        namespace: ContentDigest,
        after: Option<&ArchiveCleanupCursor>,
    ) -> Result<Vec<ExpiredExport>, PortError> {
        let after = after.cloned();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let now = job_clock_ms(tx).await?;
                let mut cursor = after.unwrap_or_else(|| ArchiveCleanupCursor::start(now));
                // A clock rollback must not expose a live export to retirement.
                let cutoff = cursor.through_ms.min(now);
                const SQL: &str = "SELECT expires_at_ms,space_id,artifact_id,
                    CASE WHEN length(object_msgpack) <= $7 THEN object_msgpack END
                    FROM archive_artifacts
                    WHERE object_namespace=$2 AND expires_at_ms <= $1
                    AND (expires_at_ms,space_id,artifact_id)>($3,$4,$5)
                    ORDER BY expires_at_ms,space_id,artifact_id LIMIT 16 OFFSET $6";
                let payload_limit = MAX_MSGPACK_DECODE_BYTES as i32;
                let rows = on_backend!(tx, |conn| {
                    let rows = sqlx::query(SQL)
                        .bind(cutoff)
                        .bind(namespace.as_bytes().as_slice())
                        .bind(cursor.time)
                        .bind(&cursor.space)
                        .bind(&cursor.artifact)
                        .bind(cursor.skipped)
                        .bind(payload_limit)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(sql_error)?;
                    rows.into_iter()
                        .map(|row| {
                            let bytes = cursor
                                .advance(sqlx::FromRow::from_row(&row))
                                .and_then(|_| row.try_get::<Option<Vec<u8>>, _>(3));
                            (cursor.clone(), bytes)
                        })
                        .collect::<Vec<_>>()
                });
                // Keep the cursor even for an unreadable row. No descriptor may
                // authorize retirement of an object owned by another registry key.
                Ok(rows
                    .into_iter()
                    .map(|(cursor, bytes)| {
                        let descriptor = bytes
                            .map_err(sql_error)
                            .and_then(|bytes| {
                                let bytes = bytes.ok_or_else(|| {
                                    internal_not_committed(
                                        "msgpack_size_limit",
                                        "stored export descriptor exceeds decode limit",
                                    )
                                })?;
                                decode_msgpack_bounded(&bytes, MAX_MSGPACK_DECODE_BYTES)
                            })
                            .and_then(|export: StoredExport| {
                                let object = &export.object;
                                if object.namespace != namespace
                                    || object.scope.space_id.as_str() != cursor.space
                                    || object.id.as_str() != cursor.artifact
                                    || object.kind != ArchiveObjectKind::Export
                                {
                                    return Err(invalid(ValidationReason::InvalidDigest));
                                }
                                Ok(export)
                            });
                        (cursor, descriptor)
                    })
                    .collect())
            })
        })
        .await
    }

    pub async fn forget_expired_export(
        &self,
        budget: &CallBudget,
        descriptor: &StoredExport,
    ) -> Result<(), PortError> {
        let space = descriptor.object.scope.space_id.clone();
        let id = descriptor.object.id.clone();
        let exact = encode_msgpack(descriptor)?;
        let deadline = CommandDeadline::start(budget, "forget_expired_export");
        self.with_standalone_command(space.clone(), Some((budget, deadline)), Ok, move |tx| {
            Box::pin(async move {
                let now = job_clock_ms(tx).await?;
                const SQL: &str =
                    "DELETE FROM archive_artifacts WHERE space_id=$1 AND artifact_id=$2
                    AND object_msgpack=$3 AND expires_at_ms <= $4";
                on_backend!(tx, |conn| {
                    sqlx::query(SQL)
                        .bind(space.as_str())
                        .bind(id.as_str())
                        .bind(exact)
                        .bind(now)
                        .execute(&mut **conn)
                        .await
                        .map(|_| ())
                })
                .map_err(sql_error)
            })
        })
        .await
    }

    pub async fn check_export_generation(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        expected: u64,
    ) -> Result<(), PortError> {
        let scope = scope.clone();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let live = load_space_record(tx, &scope.space_id).await?;
                live.scope.check(&scope)?;
                if privacy_generation_tx(tx, &scope.space_id).await? != expected {
                    return Err(DomainError::ResourceNotFound.into());
                }
                Ok(())
            })
        })
        .await
    }

    /// Linearize a bounded, already-read chunk against privacy commits and
    /// distributed revocation without acquiring `WriteCoordinator` or writing
    /// to WAL. The handoff closure is synchronous and must never do I/O.
    pub async fn handoff_export_chunk(
        &self,
        budget: &CallBudget,
        permit: ExportChunkPermit,
        handoff: impl FnOnce() -> Result<(), PortError> + Send + 'static,
    ) -> Result<(), PortError> {
        self.ensure_open()?;
        if &permit.installation != self.installation_id() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let ExportChunkPermit {
            binding,
            scope,
            access,
            registration,
            revoked,
            ..
        } = permit;
        let deadline = CommandDeadline::start(budget, "handoff_archive_chunk");
        registration.check()?;
        deadline.remaining(budget)?;

        let delivery = ChunkDelivery(Arc::new(Mutex::new(ChunkState::Pending)));
        let result = match &self.inner.sql {
            SqlDriverState::Sqlite { disclosures, .. } => {
                // Pin this Space's disclosure lock so no privacy mutation can
                // commit concurrently, while emitting zero WAL writes and
                // leaving all other Spaces and concurrent readers unblocked.
                let spaces = BTreeSet::from([scope.space_id.clone()]);
                let _pin =
                    wait_for_handoff(budget, deadline, &revoked, registration.as_ref(), async {
                        Ok(disclosures.pin(&spaces).await)
                    })
                    .await?;
                self.ensure_open()?;
                registration.check()?;
                let remaining = deadline.remaining(budget)?;
                let tx_budget = CallBudget {
                    remaining,
                    ..budget.clone()
                };
                let store = self.clone();
                let check = budget.clone();
                let state = Arc::clone(&delivery.0);
                let reg_inner = Arc::clone(&registration);
                let revoked_check = revoked.clone();
                wait_for_handoff(
                    budget,
                    deadline,
                    &revoked,
                    registration.as_ref(),
                    Box::pin(self.with_read_tx_budget(Some(&tx_budget), move |tx| {
                        Box::pin(async move {
                            let expires = store
                                .verify_handoff_tx(tx, &scope, &binding, &access)
                                .await?;
                            if revoked_check.is_cancelled() {
                                return Err(revoked_error(reg_inner.as_ref()));
                            }
                            finish_handoff(
                                &state,
                                &check,
                                deadline,
                                reg_inner.as_ref(),
                                expires,
                                handoff,
                            )
                        })
                    })),
                )
                .await
            }
            SqlDriverState::Postgres {
                pool,
                hold_for_share_sem,
                ..
            } => {
                let _permit =
                    wait_for_handoff(budget, deadline, &revoked, registration.as_ref(), async {
                        hold_for_share_sem
                            .clone()
                            .acquire_owned()
                            .await
                            .map_err(|_| {
                                internal_not_committed(
                                    "handoff_hold_sem_closed",
                                    "PostgreSQL handoff semaphore closed",
                                )
                            })
                    })
                    .await?;
                let mut pooled =
                    wait_for_handoff(budget, deadline, &revoked, registration.as_ref(), async {
                        pool.acquire().await.map_err(|err| {
                            unavailable_retryable(
                                "pg_acquire_handoff",
                                err.to_string(),
                                Duration::from_millis(50),
                            )
                        })
                    })
                    .await?;
                let millis = deadline
                    .remaining(budget)?
                    .as_millis()
                    .clamp(1, i32::MAX as u128);
                let mut lease = PgTransactionLease::new(&mut pooled);
                let begin_sql = format!(
                    "BEGIN TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY; \
                     SET LOCAL statement_timeout = '{millis}ms'; \
                     SET LOCAL lock_timeout = '{millis}ms'; \
                     SET LOCAL idle_in_transaction_session_timeout = '{millis}ms'; \
                     SET LOCAL client_connection_check_interval = '20ms'"
                );
                let mut tx =
                    wait_for_handoff(budget, deadline, &revoked, registration.as_ref(), async {
                        lease
                            .conn()
                            .begin_with(sqlx::AssertSqlSafe(begin_sql))
                            .await
                            .map_err(sql_error)
                    })
                    .await?;
                // Acquire the shared Space privacy lock first, then the global
                // revocation fence, matching privacy triggers and Control settlement.
                let locked = wait_for_handoff_step(
                    budget,
                    deadline,
                    &revoked,
                    registration.as_ref(),
                    async {
                        sqlx::query(
                            "WITH privacy AS MATERIALIZED (
                                SELECT pg_advisory_xact_lock_shared(
                                    hashtextextended(current_schema() || ':' || $1, 7311231))
                             )
                             SELECT pg_advisory_xact_lock_shared($2) FROM privacy",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(notarium_core::ports::ARCHIVE_REVOCATION_FENCE)
                        .execute(&mut *tx)
                        .await
                        .map(|_| ())
                        .map_err(sql_error)
                    },
                )
                .await;
                let (tx_result, conn_clean) = match locked {
                    HandoffStep::Done(Ok(())) => {
                        let verified = wait_for_handoff_step(
                            budget,
                            deadline,
                            &revoked,
                            registration.as_ref(),
                            async {
                                // Cross-node revocation notifications may still be in flight.
                                // Re-read Control authority first so the Canonical DB verification
                                // under the held shared locks is the last async step before handoff;
                                // a dropped Canonical connection then fails verify_handoff_tx instead
                                // of delivering a stale chunk before rollback detects the drop.
                                registration.revalidate_archive().await?;
                                let mut conn = BackendConn::Postgres(&mut tx);
                                self.verify_handoff_tx(&mut conn, &scope, &binding, &access)
                                    .await
                            },
                        )
                        .await;
                        match verified {
                            HandoffStep::Done(Ok(expires)) => (
                                finish_handoff(
                                    &delivery.0,
                                    budget,
                                    deadline,
                                    registration.as_ref(),
                                    expires,
                                    handoff,
                                ),
                                true,
                            ),
                            HandoffStep::Done(Err(err)) => {
                                let clean = matches!(err, PortError::Domain(_));
                                (Err(err), clean)
                            }
                            HandoffStep::Aborted(err) => (Err(err), false),
                        }
                    }
                    HandoffStep::Done(Err(err)) => (Err(err), false),
                    HandoffStep::Aborted(err) => (Err(err), false),
                };
                // Only roll back and recycle the pooled connection when no SQL
                // query was abandoned mid-flight; also bound the rollback wait
                // by deadline/cancellation so a stalled TCP socket drops immediately.
                if conn_clean
                    && matches!(
                        wait_for_handoff_step(
                            budget,
                            deadline,
                            &revoked,
                            registration.as_ref(),
                            async {
                                tx.rollback().await.map_err(|err| {
                                    internal_not_committed("handoff_rollback", err.to_string())
                                })
                            },
                        )
                        .await,
                        HandoffStep::Done(Ok(()))
                    )
                {
                    lease.complete();
                }
                tx_result
            }
        };
        if delivery.settle() { Ok(()) } else { result }
    }

    async fn verify_handoff_tx(
        &self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        binding: &ExportBinding,
        access: &ExportAccess,
    ) -> Result<tokio::time::Instant, PortError> {
        let live = load_space_record(tx, &scope.space_id).await?;
        live.scope.check(scope)?;
        if live.last_seq != access.seq {
            self.authorize_export_selection_tx(
                tx,
                &live,
                &binding.job,
                &access.selection,
                &access.caller,
                access.origin.as_ref(),
            )
            .await?;
        }
        check_publication_tx(tx, &scope.space_id, binding).await
    }

    /// Ask the authentication owner for the original authority after loading
    /// its immutable binding. Release the descriptor only after both authorities
    /// pass visibility checks in a current canonical snapshot.
    pub async fn open_committed_export(
        &self,
        ctx: SpaceContext,
        id: &ArtifactId,
        refresh_origin: impl AsyncFnOnce(&JobDelegation) -> Result<SpaceContext, PortError>,
    ) -> Result<CommittedExport, PortError> {
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let id = id.clone();
        let store = self.clone();
        let pointer = self
            .with_read_tx_budget(Some(&ctx.budget), |tx| {
                Box::pin(async move {
                    let live = load_space_record(tx, &scope.space_id).await?;
                    live.scope.check(&scope)?;
                    authorize_job_read_on_space(&auth, &live.space)?;
                    let caller =
                        JobDelegation::capture(&auth, &scope).ok_or(DomainError::AccessDenied)?;
                    let (descriptor, binding) =
                        store.read_pointer_tx(tx, &scope.space_id, &id).await?;
                    let object = &descriptor.object;
                    if object.installation != *store.installation_id()
                        || object.scope != scope
                        || object.kind != ArchiveObjectKind::Export
                        || object.id != id
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    check_publication_tx(tx, &scope.space_id, &binding).await?;
                    let (origin, selection) =
                        store.read_export_policy_tx(tx, &scope, &binding).await?;
                    if origin.principal() != caller.principal() || origin.scope() != &scope {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    Ok(CommittedExport {
                        descriptor,
                        binding,
                        caller,
                        origin,
                        selection,
                    })
                })
            })
            .await?;
        let origin = if pointer.caller != pointer.origin {
            Some(refresh_origin(&pointer.origin).await?)
        } else {
            None
        };
        self.revalidate_committed_export(&ctx, origin.as_ref(), &ctx.budget, &pointer)
            .await?;
        Ok(pointer)
    }

    /// Validate a registered dual-credential reader set for one chunk transfer.
    /// Borrows the download's registration so repeated chunks require zero
    /// Control write locks.
    pub async fn authorize_export_chunk(
        &self,
        pointer: &CommittedExport,
        budget: &CallBudget,
        readers: &RegisteredArchiveReaders,
    ) -> Result<ExportChunkPermit, PortError> {
        readers.lease.check()?;
        let access = self
            .revalidate_committed_export(&readers.caller, readers.origin.as_ref(), budget, pointer)
            .await?;
        Ok(ExportChunkPermit {
            binding: pointer.binding.clone(),
            installation: self.installation_id().clone(),
            scope: pointer.object().scope.clone(),
            access,
            registration: Arc::clone(&readers.lease),
            revoked: readers.caller.budget.cancellation.clone(),
        })
    }

    /// Check both live authorities against the same snapshot of the selection.
    async fn revalidate_committed_export(
        &self,
        ctx: &SpaceContext,
        origin: Option<&SpaceContext>,
        budget: &CallBudget,
        pointer: &CommittedExport,
    ) -> Result<ExportAccess, PortError> {
        let scope = ctx.scope().clone();
        pointer.object().scope.check(&scope)?;
        if pointer.object().installation != *self.installation_id() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let caller = pointer.caller.limit(ctx.auth())?;
        let origin = if pointer.origin != pointer.caller {
            let source = origin.ok_or(DomainError::AccessDenied)?;
            scope.check(source.scope())?;
            Some(pointer.origin.limit(source.auth())?)
        } else {
            None
        };
        let binding = pointer.binding.clone();
        let selection = pointer.selection.clone();
        let store = self.clone();
        self.with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let live = load_space_record(tx, &scope.space_id).await?;
                live.scope.check(&scope)?;
                check_publication_tx(tx, &scope.space_id, &binding).await?;
                store
                    .authorize_export_selection_tx(
                        tx,
                        &live,
                        &binding.job,
                        &selection,
                        &caller,
                        origin.as_ref(),
                    )
                    .await?;
                Ok(ExportAccess {
                    seq: live.last_seq,
                    caller,
                    origin,
                    selection,
                })
            })
        })
        .await
    }

    async fn read_export_policy_tx(
        &self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        binding: &ExportBinding,
    ) -> Result<(JobDelegation, ExportSelection), PortError> {
        const SQL: &str = "SELECT payload_msgpack, delegation_msgpack, artifacts_json
            FROM content_jobs
            WHERE space_id=$1 AND job_id=$2
              AND payload_erased_by_purge=0 AND delegation_msgpack IS NOT NULL";
        let row: Option<(Vec<u8>, Vec<u8>, String)> = on_backend!(tx, |conn| {
            sqlx::query_as(SQL)
                .bind(scope.space_id.as_str())
                .bind(binding.job.as_str())
                .fetch_optional(&mut **conn)
                .await
        })
        .map_err(sql_error)?;
        let (bytes, delegation_bytes, artifacts) = row.ok_or(DomainError::ResourceNotFound)?;
        #[cfg(feature = "test-support")]
        self.inner
            .export_policy_bytes_read
            .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let ids: Vec<ArtifactId> =
            serde_json::from_str(&artifacts).map_err(|_| DomainError::ResourceNotFound)?;
        if !ids.contains(&binding.id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let kind = decode_job_payload(&bytes)?;
        let origin = decode_job_delegation(&delegation_bytes)?;
        let selection = match kind {
            StoredJobPayloadV1::ExportSpace { .. } => ExportSelection::WholeSpace,
            StoredJobPayloadV1::Export { notes, encrypted } => {
                let selected: BTreeSet<_> = notes.iter().map(|note| note.as_str()).collect();
                const OWNERS: &str = "SELECT note_id FROM payload_owners WHERE space_id=$1
                    AND payload_kind='content_job' AND payload_id=$2 LIMIT $3";
                let owners: Vec<String> = on_backend!(tx, |conn| {
                    sqlx::query_scalar(OWNERS)
                        .bind(scope.space_id.as_str())
                        .bind(binding.job.as_str())
                        .bind(selected.len() as i64 + 1)
                        .fetch_all(&mut **conn)
                        .await
                })
                .map_err(sql_error)?;
                if selected.len() != owners.len()
                    || owners.iter().any(|id| !selected.contains(id.as_str()))
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                ExportSelection::Selected(Arc::new(SelectedNotes {
                    count: selected.len(),
                    encrypted,
                    visible: Mutex::default(),
                }))
            }
            _ => return Err(DomainError::ResourceNotFound.into()),
        };
        Ok((origin, selection))
    }

    async fn authorize_export_selection_tx(
        &self,
        tx: &mut BackendConn<'_>,
        live: &crate::SpaceRecord,
        job: &JobId,
        selection: &ExportSelection,
        caller: &EngineAuthContext,
        origin: Option<&EngineAuthContext>,
    ) -> Result<(), PortError> {
        let accounts = || std::iter::once(caller).chain(origin);
        let ExportSelection::Selected(notes) = selection else {
            for account in accounts() {
                authorize_full_space_export(account, &live.space)?;
            }
            return Ok(());
        };
        for account in accounts() {
            authorize_job_read_on_space(account, &live.space)?;
            // This ceiling belongs to the job even when every selected head
            // happens to be a plain document.
            if notes.encrypted
                && !account.spaces()[&live.space.id]
                    .read_classes
                    .contains(&DocClass::EncryptedNote)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        let cached = notes
            .visible
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(seq, _)| *seq == live.last_seq)
            .map(|(_, classes)| classes.clone());
        let classes = match cached {
            Some(classes) => classes,
            None => {
                let classes = self
                    .live_selected_classes_tx(tx, live, job, notes.count)
                    .await?;
                let mut visible = notes.visible.lock().unwrap_or_else(|e| e.into_inner());
                if visible
                    .as_ref()
                    .is_none_or(|(seq, _)| *seq <= live.last_seq)
                {
                    *visible = Some((live.last_seq, classes.clone()));
                }
                classes
            }
        };
        for account in accounts() {
            if !account.spaces()[&live.space.id]
                .read_classes
                .is_superset(&classes)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
        Ok(())
    }

    async fn live_selected_classes_tx(
        &self,
        tx: &mut BackendConn<'_>,
        live: &crate::SpaceRecord,
        job: &JobId,
        distinct_notes: usize,
    ) -> Result<BTreeSet<DocClass>, PortError> {
        // Owners are inserted with the immutable job payload. Purge erases the
        // job and revokes its generation in the same transaction as owner removal.
        let rows: Vec<(String, i64)> = on_backend_sql!(
            tx,
            sqlite: SQLITE_SELECTED_CLASSES,
            postgres: PG_SELECTED_CLASSES,
            |conn, sql| {
                sqlx::query_as(sql)
                    .bind(live.scope.space_id.as_str())
                    .bind(job.as_str())
                    .bind(crate::domain::common::MAX_FOLDER_DEPTH as i64)
                    .bind(live.root_folder_id.as_str())
                    .fetch_all(&mut **conn)
                    .await
            }
        )
        .map_err(sql_error)?;
        #[cfg(feature = "test-support")]
        self.inner
            .export_selection_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if rows.iter().map(|(_, count)| *count).sum::<i64>() != distinct_notes as i64 {
            return Err(DomainError::ResourceNotFound.into());
        }
        rows.into_iter()
            .map(|(class, _)| doc_class_from_db(&class))
            .collect()
    }

    async fn read_pointer_tx(
        &self,
        tx: &mut BackendConn<'_>,
        space: &SpaceId,
        artifact: &ArtifactId,
    ) -> Result<(StoredExport, ExportBinding), PortError> {
        const SQL: &str = "SELECT job_id, privacy_generation, expires_at_ms,
                CASE WHEN length(object_msgpack) <= $3 THEN object_msgpack END
        FROM archive_artifacts WHERE space_id=$1 AND artifact_id=$2";
        let row: Option<(String, i64, i64, Option<Vec<u8>>)> = on_backend!(tx, |conn| {
            sqlx::query_as(SQL)
                .bind(space.as_str())
                .bind(artifact.as_str())
                .bind(MAX_MSGPACK_DECODE_BYTES as i32)
                .fetch_optional(&mut **conn)
                .await
        })
        .map_err(sql_error)?;
        let (job, generation, expires_at_ms, bytes) = row.ok_or(DomainError::ResourceNotFound)?;
        let bytes = bytes.ok_or_else(|| {
            internal_not_committed(
                "msgpack_size_limit",
                "stored export artifact descriptor exceeds msgpack decode cap",
            )
        })?;
        #[cfg(feature = "test-support")]
        self.inner
            .export_descriptor_bytes_read
            .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        let descriptor: StoredExport = decode_msgpack_bounded(&bytes, MAX_MSGPACK_DECODE_BYTES)?;
        let namespace = descriptor.object.namespace;
        Ok((
            descriptor,
            ExportBinding {
                id: artifact.clone(),
                job: JobId::parse(&job)?,
                generation: generation as u64,
                expires: expires_at_ms,
                namespace,
            },
        ))
    }

    #[cfg(feature = "test-support")]
    pub fn export_policy_reads_for_test(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.inner.export_policy_bytes_read.load(Relaxed),
            self.inner.export_selection_reads.load(Relaxed),
        )
    }

    #[cfg(feature = "test-support")]
    pub fn export_descriptor_bytes_read_for_test(&self) -> u64 {
        self.inner
            .export_descriptor_bytes_read
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

enum HandoffStep<T> {
    Done(Result<T, PortError>),
    Aborted(PortError),
}

fn revoked_error(registration: &dyn ArchiveRevocationLease) -> PortError {
    match registration.check() {
        Ok(()) | Err(PortError::Cancelled(_)) => DomainError::AuthenticationFailed.into(),
        Err(err) => err,
    }
}

async fn wait_for_handoff_step<T>(
    budget: &CallBudget,
    deadline: CommandDeadline,
    revoked: &Cancellation,
    registration: &dyn ArchiveRevocationLease,
    op: impl Future<Output = Result<T, PortError>>,
) -> HandoffStep<T> {
    if revoked.is_cancelled() {
        return HandoffStep::Aborted(revoked_error(registration));
    }
    if let Err(err) = deadline.remaining(budget) {
        return HandoffStep::Aborted(err);
    }
    tokio::select! {
        biased;
        () = revoked.cancelled() => HandoffStep::Aborted(revoked_error(registration)),
        () = budget.cancellation.cancelled() => HandoffStep::Aborted(cancelled_not_committed(
            "handoff_archive_chunk",
            "download cancelled before handoff",
        )),
        () = tokio::time::sleep_until(deadline.at) => HandoffStep::Aborted(deadline_not_committed(
            "handoff_archive_chunk",
            "download handoff deadline exceeded",
        )),
        result = op => HandoffStep::Done(result),
    }
}

async fn wait_for_handoff<T>(
    budget: &CallBudget,
    deadline: CommandDeadline,
    revoked: &Cancellation,
    registration: &dyn ArchiveRevocationLease,
    op: impl Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    match wait_for_handoff_step(budget, deadline, revoked, registration, op).await {
        HandoffStep::Done(result) => result,
        HandoffStep::Aborted(err) => Err(err),
    }
}

fn finish_handoff(
    state: &Mutex<ChunkState>,
    budget: &CallBudget,
    deadline: CommandDeadline,
    registration: &dyn ArchiveRevocationLease,
    expires: tokio::time::Instant,
    handoff: impl FnOnce() -> Result<(), PortError>,
) -> Result<(), PortError> {
    // Serialize the synchronous enqueue with revocation of the caller's wait.
    // An accepted transfer has its own receipt.
    let mut guard = state.lock().unwrap_or_else(|err| err.into_inner());
    if matches!(*guard, ChunkState::Closed) {
        return Err(cancelled_not_committed(
            "handoff_archive_chunk",
            "download closed before handoff",
        ));
    }
    deadline.remaining(budget)?;
    registration.check()?;
    deadline.remaining(budget)?;
    if tokio::time::Instant::now() >= expires {
        return Err(DomainError::ResourceNotFound.into());
    }
    handoff()?;
    *guard = ChunkState::Delivered;
    Ok(())
}

// Resolve only the selected active heads and their active ancestor chains.
// Group by document class in SQL so at most one row per class crosses the port.
macro_rules! selected_classes {
    ($heads:literal, $parent:literal, $root_index:literal) => {
        concat!("WITH RECURSIVE heads AS MATERIALIZED (
    SELECT n.parent_folder_id,n.doc_class FROM payload_owners o ", $heads, "
    WHERE o.space_id=$1 AND o.payload_kind='content_job' AND o.payload_id=$2 AND NOT EXISTS (
        SELECT 1 FROM revision_purge_fences p WHERE p.space_id=o.space_id AND p.note_id=o.note_id)
), ancestry(start_id,folder_id,depth) AS (
    SELECT DISTINCT parent_folder_id,parent_folder_id,0 FROM heads
    UNION ALL SELECT a.start_id,f.parent_folder_id,a.depth+1 FROM ancestry a ", $parent, "
    WHERE a.depth<$3
) SELECT h.doc_class,COUNT(*) FROM heads h
    WHERE h.parent_folder_id IN (SELECT start_id FROM ancestry WHERE folder_id=$4)
      AND EXISTS (SELECT 1 FROM folder_heads f ", $root_index, "
        WHERE f.space_id=$1 AND f.folder_id=$4 AND f.is_root=1 AND f.lifecycle_state='active')
    GROUP BY h.doc_class")
    };
}
const SQLITE_SELECTED_CLASSES: &str = selected_classes!(
    "CROSS JOIN note_heads n INDEXED BY idx_note_heads_export_access
        ON n.space_id=o.space_id AND n.note_id=o.note_id AND n.lifecycle_state='active'",
    "CROSS JOIN folder_heads f INDEXED BY idx_folder_heads_export_access
        ON f.space_id=$1 AND f.folder_id=a.folder_id AND f.lifecycle_state='active' AND f.is_root=0",
    "INDEXED BY idx_folder_heads_export_access"
);
const PG_SELECTED_CLASSES: &str = selected_classes!(
    "JOIN LATERAL (SELECT parent_folder_id,doc_class,lifecycle_state FROM note_heads
        WHERE space_id=o.space_id AND note_id=o.note_id LIMIT 1) n ON n.lifecycle_state='active'",
    "JOIN LATERAL (SELECT parent_folder_id,lifecycle_state,is_root FROM folder_heads
        WHERE space_id=$1 AND folder_id=a.folder_id LIMIT 1) f ON f.lifecycle_state='active' AND f.is_root=0",
    ""
);

// The (Space, artifact) key is insert-only. Match its complete expiry index key
// at handoff to avoid loading the table row's object_msgpack payload.
macro_rules! check_publication {
    ($artifact:literal, $job:literal) => {
        concat!(
            "SELECT EXISTS(
        SELECT 1 FROM archive_artifacts a ",
            $artifact,
            " JOIN content_jobs j ",
            $job,
            "
          ON j.space_id=a.space_id
        LEFT JOIN archive_privacy p ON p.space_id=a.space_id
        WHERE a.space_id=$1 AND a.artifact_id=$2 AND j.job_id=$3
          AND COALESCE(p.generation,0)=$4 AND a.expires_at_ms=$5 AND a.expires_at_ms>$6
          AND a.object_namespace=$7 AND j.state='succeeded' AND j.job_kind='export'
          AND j.payload_erased_by_purge=0)"
        )
    };
}
const SQLITE_CHECK_PUBLICATION: &str = check_publication!(
    "INDEXED BY idx_archive_artifacts_expiry",
    "INDEXED BY idx_content_jobs_export_access"
);
const PG_CHECK_PUBLICATION: &str = check_publication!("", "");

async fn check_publication_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    binding: &ExportBinding,
) -> Result<tokio::time::Instant, PortError> {
    let sampled_at = tokio::time::Instant::now();
    let now = job_clock_ms(tx).await?;
    let current: bool = on_backend_sql!(
        tx,
        sqlite: SQLITE_CHECK_PUBLICATION,
        postgres: PG_CHECK_PUBLICATION,
        |conn, sql| {
            sqlx::query_scalar(sql)
                .bind(space.as_str())
                .bind(binding.id.as_str())
                .bind(binding.job.as_str())
                .bind(binding.generation as i64)
                .bind(binding.expires)
                .bind(now)
                .bind(binding.namespace.as_bytes().as_slice())
                .fetch_one(&mut **conn)
                .await
        }
    )
    .map_err(sql_error)?;
    if !current {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(crate::runtime::database_expiry_deadline(
        sampled_at,
        now,
        binding.expires,
    ))
}

pub(in crate::peers) async fn insert_export_pointer_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    job: &JobId,
    now: i64,
    publication: &ExportPublication,
) -> Result<(), PortError> {
    let object = &publication.descriptor.object;
    object.scope.check(scope)?;
    if object.kind != ArchiveObjectKind::Export
        || publication.privacy_generation != privacy_generation_tx(tx, &scope.space_id).await?
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let encoded = encode_msgpack(&publication.descriptor)?;
    if encoded.len() > MAX_MSGPACK_DECODE_BYTES {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let expires_at = now
        .checked_add(EXPORT_TTL_MS)
        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
    const SQL: &str = "INSERT INTO archive_artifacts(space_id, artifact_id, job_id, privacy_generation, expires_at_ms, object_msgpack, object_namespace)
        VALUES($1,$2,$3,$4,$5,$6,$7)";
    on_backend!(tx, |conn| {
        sqlx::query(SQL)
            .bind(scope.space_id.as_str())
            .bind(object.id.as_str())
            .bind(job.as_str())
            .bind(publication.privacy_generation as i64)
            .bind(expires_at)
            .bind(&encoded)
            .bind(object.namespace.as_bytes().as_slice())
            .execute(&mut **conn)
            .await
            .map(|_| ())
    })
    .map_err(sql_error)
}

#[cfg(test)]
mod tests {
    use super::{SQLITE_CHECK_PUBLICATION, SQLITE_SELECTED_CLASSES};
    use rusqlite::{
        Connection,
        hooks::{AuthAction, AuthContext, Authorization},
        params,
    };

    #[test]
    fn selected_range_reads_one_class_through_its_own_active_ancestry() {
        let db = super::super::capture::tests::space_with_many_sibling_folders();
        let title = format!("b{}aa", "漢".repeat(1_397_971));
        db.execute(
            "UPDATE note_heads SET title=?1,title_fold=?1 WHERE note_id='f1'",
            [&title],
        )
        .unwrap();
        let read = || {
            let mut query = db.prepare(SQLITE_SELECTED_CLASSES).unwrap();
            let rows = query
                .query_map(params!["space", "job", 256, "root"], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(query.get_status(rusqlite::StatementStatus::VmStep) < 2_000);
            rows
        };
        for analyzed in [false, true] {
            if analyzed {
                db.execute_batch("ANALYZE").unwrap();
            }
            db.authorizer(Some(|event: AuthContext<'_>| match event.action {
                AuthAction::Read {
                    table_name: "note_heads",
                    column_name: "title" | "title_fold" | "content_blake3",
                }
                | AuthAction::Read {
                    table_name: "folder_heads",
                    column_name: "display_name" | "description",
                }
                | AuthAction::Read {
                    table_name: "content_jobs" | "archive_artifacts",
                    ..
                } => Authorization::Deny,
                _ => Authorization::Allow,
            }))
            .unwrap();
            assert_eq!(read(), vec![("user-doc".into(), 1)]);
            db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
                .unwrap();
        }
        db.execute(
            "UPDATE note_heads SET doc_class='agent-memory' WHERE note_id='f1'",
            [],
        )
        .unwrap();
        assert_eq!(read(), vec![("agent-memory".into(), 1)]);
        db.execute(
            "UPDATE folder_heads SET lifecycle_state='trashed' WHERE folder_id='f1'",
            [],
        )
        .unwrap();
        assert!(read().is_empty());
        db.execute(
            "UPDATE note_heads SET parent_folder_id='root' WHERE note_id='f1'",
            [],
        )
        .unwrap();
        assert_eq!(read(), vec![("agent-memory".into(), 1)]);
        db.execute("INSERT INTO revision_purge_fences VALUES('space',zeroblob(16),'f1',2,'active',NULL,0,0,0)", []).unwrap();
        assert!(read().is_empty());
    }

    #[test]
    fn range_fence_checks_a_large_publication_without_reading_its_descriptor() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute_batch(
            "INSERT INTO spaces VALUES('space',zeroblob(16),'root','space','space','personal','owner','active',1,0,0,'{}',0,0);
             INSERT INTO content_jobs(space_id,job_id,job_kind,payload_msgpack,delegation_msgpack,state,lease_epoch,artifacts_json,created_seq,updated_seq)
               VALUES('space','job','export',zeroblob(4000000),zeroblob(32),'succeeded',1,'[]',1,2);
             INSERT INTO archive_artifacts(space_id,artifact_id,job_id,privacy_generation,expires_at_ms,object_msgpack,object_namespace)
               VALUES('space','artifact','job',0,1000,zeroblob(647498),zeroblob(32));"
        ).unwrap();
        db.authorizer(Some(|event: AuthContext<'_>| match event.action {
            AuthAction::Read {
                table_name: "archive_artifacts",
                column_name: "object_msgpack",
            }
            | AuthAction::Read {
                table_name: "content_jobs",
                column_name: "payload_msgpack",
            } => Authorization::Deny,
            _ => Authorization::Allow,
        }))
        .unwrap();
        let active = |now| {
            db.query_row(
                SQLITE_CHECK_PUBLICATION,
                params!["space", "artifact", "job", 0, 1000, now, [0u8; 32]],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        };
        assert!(active(999));
        assert!(!active(1000));
        db.execute(
            "UPDATE content_jobs SET payload_erased_by_purge=1, payload_msgpack=NULL, delegation_msgpack=NULL",
            [],
        )
        .unwrap();
        assert!(!active(999));
    }

    #[test]
    fn archive_descriptor_tables_enforce_blob_type_and_msgpack_cap_with_rowid() {
        use super::MAX_MSGPACK_DECODE_BYTES;
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute_batch(
            "INSERT INTO spaces VALUES('space',zeroblob(16),'root','space','space','personal','owner','active',1,0,0,'{}',0,0);
             INSERT INTO content_jobs(space_id,job_id,job_kind,payload_msgpack,delegation_msgpack,state,lease_epoch,artifacts_json,created_seq,updated_seq)
               VALUES('space','job','export',zeroblob(32),zeroblob(32),'succeeded',1,'[]',1,2);"
        ).unwrap();
        // `archive_artifacts` uses a rowid table (not WITHOUT ROWID) so SQLite can
        // check `length(object_msgpack)` without loading oversized overflow pages.
        let is_rowid: i64 = db
            .query_row(
                "SELECT count(*) FROM pragma_table_list('archive_artifacts') WHERE wr = 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(is_rowid, 1);
        // Exact 4 MiB BLOBs are accepted; 4 MiB + 1 BLOBs and TEXT values are rejected.
        db.execute(
            "INSERT INTO archive_artifacts VALUES('space','ok','job',0,1000,zeroblob(?1),zeroblob(32))",
            params![MAX_MSGPACK_DECODE_BYTES as i64],
        )
        .unwrap();
        assert!(
            db.execute(
                "INSERT INTO archive_artifacts VALUES('space','big','job',0,1000,zeroblob(?1),zeroblob(32))",
                params![MAX_MSGPACK_DECODE_BYTES as i64 + 1],
            )
            .is_err()
        );
        assert!(
            db.execute(
                "INSERT INTO archive_artifacts VALUES('space','txt','job',0,1000,'not-a-blob',zeroblob(32))",
                [],
            )
            .is_err()
        );
        db.execute(
            "INSERT INTO archive_import_sources VALUES('space','job','ok',zeroblob(?1))",
            params![MAX_MSGPACK_DECODE_BYTES as i64],
        )
        .unwrap();
        assert!(
            db.execute(
                "UPDATE archive_import_sources SET object_msgpack=zeroblob(?1) WHERE space_id='space' AND job_id='job'",
                params![MAX_MSGPACK_DECODE_BYTES as i64 + 1],
            )
            .is_err()
        );
        assert!(
            db.execute(
                "UPDATE archive_import_sources SET object_msgpack='txt' WHERE space_id='space' AND job_id='job'",
                [],
            )
            .is_err()
        );
        assert!(
            db.execute(
                "INSERT INTO archive_uploads(space_id,artifact_id,history_incarnation,object_kind,object_bytes,state,created_at_ms,object_namespace,source_deadline_ms,source_owner,source_object)
                 VALUES('space','up1',zeroblob(16),'input',1,'pinned',0,zeroblob(32),100,'owner',zeroblob(?1))",
                params![MAX_MSGPACK_DECODE_BYTES as i64 + 1],
            )
            .is_err()
        );
        assert!(
            db.execute(
                "INSERT INTO archive_uploads(space_id,artifact_id,history_incarnation,object_kind,object_bytes,state,created_at_ms,object_namespace,source_deadline_ms,source_owner,source_object)
                 VALUES('space','up2',zeroblob(16),'input',1,'pinned',0,zeroblob(32),100,'owner','txt')",
                [],
            )
            .is_err()
        );
    }
}
