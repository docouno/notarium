//! Pins the canonical source snapshot through provider admission and dispatch.
use std::collections::{BTreeMap, BTreeSet};

use notarium_core::classes::{
    CanonicalMetadataContent, ClassEgressFence, ClassifiedMetadata, ProviderCurrentContent,
    ProviderOrigin,
};
use tokio::time::Instant;

use super::*;
use crate::{
    chats::DerivedChatEntryMeta,
    codec::{
        RevisionMetadataEnvelope, RevisionMetadataPayload, cancelled_not_committed,
        deadline_not_committed, i64_to_space_seq,
    },
    dialect::postgres::StorePgConnection,
    domain::common::FolderAncestryCache,
    runtime::{SqlDriverState, pg_read_error},
};

const ROLLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

trait CloseOnDropConn {
    fn close_conn_on_drop(&mut self);
}

impl CloseOnDropConn for StorePgConnection {
    fn close_conn_on_drop(&mut self) {
        self.close_on_drop();
    }
}

impl CloseOnDropConn for sqlx::pool::PoolConnection<sqlx::Sqlite> {
    fn close_conn_on_drop(&mut self) {
        self.close_on_drop();
    }
}

struct CloseOnAbort<C: CloseOnDropConn>(Option<C>);

impl<C: CloseOnDropConn> CloseOnAbort<C> {
    fn new(conn: C) -> Self {
        Self(Some(conn))
    }

    fn as_mut(&mut self) -> &mut C {
        self.0.as_mut().expect("active database connection")
    }

    fn disarm(mut self) -> C {
        self.0.take().expect("active database connection")
    }
}

impl<C: CloseOnDropConn> Drop for CloseOnAbort<C> {
    fn drop(&mut self) {
        if let Some(mut conn) = self.0.take() {
            conn.close_conn_on_drop();
        }
    }
}

async fn rollback_sqlite_clean(conn: sqlx::pool::PoolConnection<sqlx::Sqlite>) {
    let mut guarded = CloseOnAbort::new(conn);
    if matches!(
        tokio::time::timeout(
            ROLLBACK_TIMEOUT,
            sqlx::raw_sql("ROLLBACK").execute(&mut **guarded.as_mut()),
        )
        .await,
        Ok(Ok(_))
    ) {
        drop(guarded.disarm());
    }
}

async fn rollback_pg_clean(conn: StorePgConnection) {
    let mut guarded = CloseOnAbort::new(conn);
    if matches!(
        tokio::time::timeout(
            ROLLBACK_TIMEOUT,
            sqlx::raw_sql("ROLLBACK").execute(&mut **guarded.as_mut()),
        )
        .await,
        Ok(Ok(_))
    ) {
        drop(guarded.disarm());
    }
}

pub(super) enum PgDisclosureMode {
    /// Short read-only snapshot released before Control TXs or external LLM I/O.
    ShortSnapshot,
    /// Short `FOR SHARE` Space pin held only across a Control DB schedule/ability commit.
    HoldForShare,
}

enum DisclosureConnection {
    Sqlite {
        snapshot: Option<sqlx::pool::PoolConnection<sqlx::Sqlite>>,
        wal_guard: Option<crate::wal::ReaderGateGuard>,
        _pin: crate::runtime::disclosure::DisclosurePin,
    },
    Postgres {
        conn: Option<StorePgConnection>,
        hold_for_share: bool,
        _hold_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    },
}

pub(crate) struct CanonicalDisclosureGuard {
    connection: DisclosureConnection,
    deadline: Instant,
    snapshot_deadline: Instant,
    cancellation: Cancellation,
}

impl Drop for CanonicalDisclosureGuard {
    fn drop(&mut self) {
        match &mut self.connection {
            DisclosureConnection::Sqlite {
                snapshot,
                wal_guard,
                ..
            } => {
                if let Some(mut conn) = snapshot.take() {
                    conn.close_on_drop();
                }
                let _ = wal_guard.take();
            }
            DisclosureConnection::Postgres {
                conn, _hold_permit, ..
            } => {
                if let Some(mut conn) = conn.take() {
                    conn.close_on_drop();
                }
                let _ = _hold_permit.take();
            }
        }
    }
}

impl CanonicalDisclosureGuard {
    pub(crate) fn connection(&mut self) -> BackendConn<'_> {
        match &mut self.connection {
            DisclosureConnection::Sqlite { snapshot, .. } => {
                BackendConn::Sqlite(snapshot.as_mut().expect("open SQLite disclosure snapshot"))
            }
            DisclosureConnection::Postgres { conn, .. } => {
                BackendConn::Postgres(conn.as_mut().expect("open PostgreSQL disclosure snapshot"))
            }
        }
    }

    pub(super) async fn finish_snapshot(&mut self) {
        match &mut self.connection {
            DisclosureConnection::Sqlite {
                snapshot,
                wal_guard,
                ..
            } => {
                if let Some(conn) = snapshot.take() {
                    rollback_sqlite_clean(conn).await;
                }
                if let Some(guard) = wal_guard.take() {
                    guard.finish_cleanly();
                }
            }
            DisclosureConnection::Postgres {
                conn,
                hold_for_share,
                _hold_permit,
            } => {
                // Provider egress returns the PostgreSQL connection to the pool immediately
                // after snapshot verification so LLM I/O never holds PG transactions/locks.
                // Short Control DB schedule pins retain FOR SHARE until `release_clean`.
                if !*hold_for_share {
                    if let Some(conn) = conn.take() {
                        rollback_pg_clean(conn).await;
                    }
                    let _ = _hold_permit.take();
                }
            }
        }
    }

    pub(super) async fn release_clean(mut self) {
        match &mut self.connection {
            DisclosureConnection::Sqlite {
                snapshot,
                wal_guard,
                ..
            } => {
                if let Some(conn) = snapshot.take() {
                    rollback_sqlite_clean(conn).await;
                }
                if let Some(guard) = wal_guard.take() {
                    guard.finish_cleanly();
                }
            }
            DisclosureConnection::Postgres {
                conn, _hold_permit, ..
            } => {
                if let Some(conn) = conn.take() {
                    rollback_pg_clean(conn).await;
                }
                let _ = _hold_permit.take();
            }
        }
    }

    pub(crate) fn check(&self) -> notarium_core::DomainResult<()> {
        if self.cancellation.is_cancelled() || Instant::now() >= self.deadline {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded));
        }
        Ok(())
    }

    pub(super) fn snapshot_deadline(&self) -> Instant {
        self.snapshot_deadline
    }
}

pub(super) fn expired() -> PortError {
    deadline_not_committed("canonical_disclosure", "canonical disclosure deadline")
}

pub(super) fn cancelled() -> PortError {
    cancelled_not_committed("canonical_disclosure", "canonical disclosure cancelled")
}

impl CanonicalStore {
    pub(super) async fn pin_disclosure(
        &self,
        budget: &CallBudget,
        spaces: &BTreeSet<SpaceId>,
        cancellation: &Cancellation,
        pg_mode: PgDisclosureMode,
    ) -> Result<CanonicalDisclosureGuard, PortError> {
        self.ensure_open()?;
        let deadline = Instant::now()
            .checked_add(budget.remaining)
            .unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(365 * 24 * 3600));
        let acquire = async {
            let (connection, snapshot_deadline) = match &self.inner.sql {
                SqlDriverState::Sqlite {
                    read_pool,
                    disclosures,
                    ..
                } => {
                    let pin = disclosures.pin(spaces).await;
                    self.ensure_open()?;
                    let (wal_guard, snapshot_deadline) =
                        if let Some(wal) = self.inner.wal_coord.get() {
                            let (guard, read_deadline) =
                                wal.acquire_reader_gate_slot(Some(budget)).await?;
                            let wal_cap = Instant::now()
                                .checked_add(wal.read_deadline())
                                .unwrap_or(read_deadline);
                            (Some(guard), deadline.min(read_deadline).min(wal_cap))
                        } else {
                            (None, deadline)
                        };
                    let conn = read_pool
                        .acquire()
                        .await
                        .map_err(|e| internal_not_committed("egress_acquire", e.to_string()))?;
                    let mut guarded = CloseOnAbort::new(conn);
                    sqlx::raw_sql("BEGIN DEFERRED")
                        .execute(&mut **guarded.as_mut())
                        .await
                        .map_err(|e| internal_not_committed("egress_begin", e.to_string()))?;
                    (
                        DisclosureConnection::Sqlite {
                            snapshot: Some(guarded.disarm()),
                            wal_guard,
                            _pin: pin,
                        },
                        snapshot_deadline,
                    )
                }
                SqlDriverState::Postgres {
                    pool,
                    hold_for_share_sem,
                    ..
                } => {
                    let hold_for_share = matches!(pg_mode, PgDisclosureMode::HoldForShare);
                    let hold_permit =
                        if hold_for_share {
                            Some(hold_for_share_sem.clone().acquire_owned().await.map_err(
                                |_| {
                                    internal_not_committed(
                                        "egress_hold_sem_closed",
                                        "hold_for_share semaphore closed",
                                    )
                                },
                            )?)
                        } else {
                            None
                        };
                    let conn = pool
                        .acquire()
                        .await
                        .map_err(|e| pg_read_error("egress_acquire", e))?;
                    let mut guarded = CloseOnAbort::new(conn);
                    let begin_sql = if hold_for_share {
                        // READ COMMITTED lets `FOR SHARE` wait via EvalPlanQual across
                        // concurrent `spaces.last_seq` updates without 40001 aborts; once
                        // the Space lock is acquired, no writer for those Spaces can commit.
                        "BEGIN ISOLATION LEVEL READ COMMITTED"
                    } else {
                        "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY"
                    };
                    sqlx::raw_sql(begin_sql)
                        .execute(&mut **guarded.as_mut())
                        .await
                        .map_err(|e| pg_read_error("egress_begin", e))?;
                    if !spaces.is_empty() {
                        let space_ids: Vec<&str> = spaces.iter().map(SpaceId::as_str).collect();
                        let found: usize = if hold_for_share {
                            let locked: Vec<String> = sqlx::query_scalar(
                                "SELECT space_id FROM spaces WHERE space_id = ANY($1) ORDER BY space_id FOR SHARE",
                            )
                            .bind(&space_ids)
                            .fetch_all(&mut **guarded.as_mut())
                            .await
                            .map_err(|e| pg_read_error("egress_lock_spaces", e))?;
                            locked.len()
                        } else {
                            let count: i64 = sqlx::query_scalar(
                                "SELECT COUNT(*) FROM spaces WHERE space_id = ANY($1)",
                            )
                            .bind(&space_ids)
                            .fetch_one(&mut **guarded.as_mut())
                            .await
                            .map_err(|e| pg_read_error("egress_check_spaces", e))?;
                            usize::try_from(count).unwrap_or(0)
                        };
                        if found != space_ids.len() {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    }
                    (
                        DisclosureConnection::Postgres {
                            conn: Some(guarded.disarm()),
                            hold_for_share,
                            _hold_permit: hold_permit,
                        },
                        deadline,
                    )
                }
            };
            Ok(CanonicalDisclosureGuard {
                connection,
                deadline,
                snapshot_deadline,
                cancellation: cancellation.clone(),
            })
        };
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(cancelled()),
            _ = budget.cancellation.cancelled() => Err(cancelled()),
            _ = tokio::time::sleep_until(deadline) => Err(expired()),
            result = acquire => result,
        }
    }
}

struct EgressLease {
    guard: Option<CanonicalDisclosureGuard>,
    cancellation: Cancellation,
    current: Vec<ProviderCurrentContent>,
    project: Option<FolderRef>,
    secondary_projects: Vec<FolderRef>,
    project_folders: BTreeSet<FolderId>,
    verified_spaces: Vec<notarium_core::auth::Space>,
}

impl ProviderEgressLease for EgressLease {
    fn current(&self) -> &[ProviderCurrentContent] {
        &self.current
    }

    fn project(&self) -> Option<&FolderRef> {
        self.project.as_ref()
    }

    fn secondary_projects(&self) -> &[FolderRef] {
        &self.secondary_projects
    }

    fn project_folders(&self) -> &BTreeSet<FolderId> {
        &self.project_folders
    }

    fn verified_spaces(&self) -> &[notarium_core::auth::Space] {
        &self.verified_spaces
    }

    fn mark_dispatched(&mut self) -> PortFuture<'_, ()> {
        let guard = self.guard.take();
        Box::pin(async move {
            if let Some(guard) = guard {
                guard.release_clean().await;
            }
            Ok(())
        })
    }

    fn close(&mut self) -> PortFuture<'_, ()> {
        let guard = self.guard.take();
        Box::pin(async move {
            if let Some(guard) = guard {
                guard.release_clean().await;
            }
            Ok(())
        })
    }

    fn check(&self) -> notarium_core::DomainResult<()> {
        if self.cancellation.is_cancelled() {
            return Err(DomainError::AccessDenied);
        }
        self.guard
            .as_ref()
            .map_or(Ok(()), CanonicalDisclosureGuard::check)
    }
}

impl ProviderEgressCatalogPort for CanonicalStore {
    fn acquire_egress(
        &self,
        ctx: AccountContext,
        request: ProviderEgressRequest,
        cancellation: Cancellation,
    ) -> PortFuture<'_, Box<dyn ProviderEgressLease>> {
        Box::pin(async move {
            if request.origins.len() > MAX_PROVIDER_ORIGINS
                || request.secondary_projects.len() > MAX_PROVIDER_SECONDARY_PROJECTS
                || request.extra_spaces.len() > MAX_PROVIDER_SOURCE_SPACES
                || request.project_folders.len() > MAX_PROVIDER_ORIGINS
            {
                return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
            }
            let mut spaces = request
                .origins
                .iter()
                .map(|origin| {
                    origin
                        .space_id()
                        .cloned()
                        .ok_or(DomainError::ResourceNotFound)
                })
                .chain(std::iter::once(Ok(request.primary.space_id.clone())))
                .collect::<Result<BTreeSet<_>, _>>()?;
            spaces.extend(request.extra_spaces.iter().cloned());
            if spaces.len() > MAX_PROVIDER_SOURCE_SPACES {
                return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
            }
            if spaces
                .iter()
                .any(|space| !ctx.auth().spaces().contains_key(space))
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            if request
                .project
                .as_ref()
                .is_some_and(|project| project.space_id != request.primary.space_id)
                || request.secondary_projects.iter().any(|project| {
                    project.space_id == request.primary.space_id
                        || !spaces.contains(&project.space_id)
                })
            {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
            }

            let mut guard = self
                .pin_disclosure(
                    &ctx.budget,
                    &spaces,
                    &cancellation,
                    PgDisclosureMode::ShortSnapshot,
                )
                .await?;
            let deadline = guard.snapshot_deadline;
            let snapshot_result = {
                let mut connection = guard.connection();
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => Err(cancelled()),
                    _ = ctx.budget.cancellation.cancelled() => Err(cancelled()),
                    _ = tokio::time::sleep_until(deadline) => Err(expired()),
                    rows = snapshot(&mut connection, &ctx, &request, spaces) => rows,
                }
            };
            let (current, verified_spaces) = match snapshot_result {
                Ok(ok) => ok,
                Err(error) => {
                    guard.release_clean().await;
                    return Err(error);
                }
            };
            guard.finish_snapshot().await;
            Ok(Box::new(EgressLease {
                guard: Some(guard),
                cancellation,
                current,
                project: request.project,
                secondary_projects: request.secondary_projects,
                project_folders: request.project_folders,
                verified_spaces,
            }) as Box<dyn ProviderEgressLease>)
        })
    }
}

async fn snapshot(
    tx: &mut BackendConn<'_>,
    ctx: &AccountContext,
    request: &ProviderEgressRequest,
    spaces: BTreeSet<SpaceId>,
) -> Result<(Vec<ProviderCurrentContent>, Vec<notarium_core::auth::Space>), PortError> {
    let mut records = BTreeMap::new();
    for id in spaces {
        let space = load_space_record(tx, &id).await?;
        if space.space.lifecycle != SpaceLifecycle::Active {
            return Err(DomainError::ResourceNotFound.into());
        }
        records.insert(id, space);
    }
    records
        .get(&request.primary.space_id)
        .ok_or(DomainError::ResourceNotFound)?
        .scope
        .check(&request.primary)?;
    for project in request.project.iter().chain(&request.secondary_projects) {
        let record = records
            .get(&project.space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        let (_, row) = folder_metadata(tx, ctx.auth(), record, project.clone()).await?;
        if !row.is_project {
            return Err(DomainError::ResourceNotFound.into());
        }
    }

    let mut live_ancestry = FolderAncestryCache::default();
    let mut historical_ancestry = crate::domain::common::HistoricalFolderCache::default();

    if !request.project_folders.is_empty() {
        let project = request.project.as_ref().ok_or(DomainError::AccessDenied)?;
        let record = records
            .get(&project.space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        for folder in &request.project_folders {
            let facts = live_ancestry
                .load_ancestry_tx(tx, &project.space_id, folder, true)
                .await?;
            ctx.auth()
                .can_view_folder(&record.space, folder, &facts.ancestors)?;
            if !facts.ancestors.contains(&project.folder_id) {
                return Err(DomainError::AccessDenied.into());
            }
        }
    }

    // Pre-batch chat origins by (space_id, thread_id) and note origins by space_id
    // so acquire_egress runs O(spaces + threads) SQL queries instead of O(origins).
    let mut chats_by_thread: BTreeMap<
        (SpaceId, notarium_core::ids::ChatThreadId),
        Vec<notarium_core::ids::ThreadEntrySeq>,
    > = BTreeMap::new();
    let mut notes_by_space: BTreeMap<SpaceId, (Vec<NoteId>, Vec<RevisionId>)> = BTreeMap::new();
    let mut folders_by_space: BTreeMap<SpaceId, Vec<FolderId>> = BTreeMap::new();
    for origin in &request.origins {
        match origin {
            ProviderOrigin::Chat {
                space,
                thread,
                entry,
                ..
            } => {
                chats_by_thread
                    .entry((space.clone(), thread.clone()))
                    .or_default()
                    .push(*entry);
            }
            ProviderOrigin::Note {
                reference,
                revision,
                ..
            } => {
                let entry = notes_by_space
                    .entry(reference.space_id.clone())
                    .or_default();
                entry.0.push(reference.note_id.clone());
                entry.1.push(revision.clone());
            }
            ProviderOrigin::Folder { reference, .. } => {
                folders_by_space
                    .entry(reference.space_id.clone())
                    .or_default()
                    .push(reference.folder_id.clone());
            }
            _ => {}
        }
    }

    let mut preloaded_chats: BTreeMap<
        (
            SpaceId,
            notarium_core::ids::ChatThreadId,
            notarium_core::ids::ThreadEntrySeq,
        ),
        (ProviderCurrentContent, Option<DerivedChatEntryMeta>),
    > = BTreeMap::new();
    for ((space_id, thread_id), entries) in chats_by_thread {
        let record = records
            .get(&space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        let batch = crate::chats::load_current_chats_for_egress_batch_tx(
            tx,
            ctx.auth(),
            record,
            &thread_id,
            &entries,
        )
        .await?;
        for (seq, pair) in batch {
            preloaded_chats.insert((space_id.clone(), thread_id.clone(), seq), pair);
        }
    }

    let mut preloaded_note_fences: BTreeMap<SpaceId, BTreeSet<NoteId>> = BTreeMap::new();
    let mut preloaded_note_heads: BTreeMap<
        SpaceId,
        BTreeMap<NoteId, crate::domain::common::NoteHeadRow>,
    > = BTreeMap::new();
    let mut preloaded_note_revs: BTreeMap<
        SpaceId,
        BTreeMap<RevisionId, crate::domain::common::NoteRevisionMetaRow>,
    > = BTreeMap::new();
    for (space_id, (mut note_ids, mut rev_ids)) in notes_by_space {
        let record = records
            .get(&space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        if !ctx.auth().spaces().contains_key(&space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        note_ids.sort();
        note_ids.dedup();
        rev_ids.sort();
        rev_ids.dedup();
        let fenced =
            crate::domain::common::load_purge_fenced_notes_batch_tx(tx, &space_id, &note_ids)
                .await?;
        if !fenced.is_empty() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let heads =
            crate::domain::common::load_note_heads_batch_tx(tx, &space_id, &note_ids).await?;
        for head in heads.values() {
            folders_by_space
                .entry(space_id.clone())
                .or_default()
                .push(head.parent_folder_id.clone());
        }
        let revs = crate::domain::common::load_note_revisions_batch_tx(
            tx,
            &space_id,
            &rev_ids,
            Some(record.scope.incarnation.as_bytes().as_slice()),
        )
        .await?;
        preloaded_note_fences.insert(space_id.clone(), fenced);
        preloaded_note_heads.insert(space_id.clone(), heads);
        preloaded_note_revs.insert(space_id, revs);
    }
    let mut preloaded_folder_heads: BTreeMap<(SpaceId, FolderId), crate::runtime::FolderHeadRow> =
        BTreeMap::new();
    for (space_id, mut folder_ids) in folders_by_space {
        folder_ids.sort();
        folder_ids.dedup();
        let rows =
            crate::domain::common::load_folder_heads_batch_tx(tx, &space_id, &folder_ids).await?;
        for (fid, row) in rows {
            live_ancestry.insert_preloaded_row(space_id.clone(), row.clone());
            preloaded_folder_heads.insert((space_id.clone(), fid), row);
        }
    }

    let mut result = Vec::with_capacity(request.origins.len());
    let mut derived_entries: Vec<DerivedChatEntryMeta> = Vec::new();
    for origin in &request.origins {
        let record = records
            .get(origin.space_id().ok_or(DomainError::ResourceNotFound)?)
            .ok_or(DomainError::ResourceNotFound)?;
        let current = match origin {
            ProviderOrigin::Note {
                reference,
                revision,
                ..
            } => {
                note_current_batched(
                    tx,
                    ctx.auth(),
                    record,
                    reference,
                    revision,
                    preloaded_note_fences.get(&reference.space_id),
                    preloaded_note_heads.get(&reference.space_id),
                    preloaded_note_revs.get(&reference.space_id),
                    &mut live_ancestry,
                    &mut historical_ancestry,
                )
                .await?
            }
            ProviderOrigin::Chat {
                space,
                thread,
                entry,
                ..
            } => {
                let (current, derived) = preloaded_chats
                    .get(&(space.clone(), thread.clone(), *entry))
                    .ok_or(DomainError::ResourceNotFound)?;
                if let Some(meta) = derived {
                    derived_entries.push(DerivedChatEntryMeta {
                        space_id: meta.space_id.clone(),
                        thread_id: meta.thread_id.clone(),
                        entry_seq: meta.entry_seq,
                        created_space_seq: meta.created_space_seq,
                        branch_depth: meta.branch_depth,
                    });
                }
                current.clone()
            }
            ProviderOrigin::Folder { reference, .. } => {
                let row = preloaded_folder_heads
                    .get(&(reference.space_id.clone(), reference.folder_id.clone()))
                    .ok_or(DomainError::ResourceNotFound)?;
                folder_content_with_row(
                    tx,
                    ctx.auth(),
                    record,
                    reference.clone(),
                    row,
                    &mut live_ancestry,
                )
                .await?
                .current()
                .clone()
            }
            ProviderOrigin::Space { .. } => space_content(ctx.auth(), record)?.current().clone(),
            ProviderOrigin::SpaceProjects { .. } => space_projects_content(tx, ctx.auth(), record)
                .await?
                .current()
                .clone(),
            ProviderOrigin::SystemAbility { .. } => {
                return Err(DomainError::ResourceNotFound.into());
            }
        };
        if &current.origin() != origin {
            return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
        }
        result.push(current);
    }

    verify_chat_branch_egress_scopes_tx(
        tx,
        ctx.auth(),
        request,
        &records,
        &result,
        &mut live_ancestry,
    )
    .await?;
    verify_derived_chat_redacted_ancestors_tx(tx, &derived_entries).await?;

    let verified_spaces = records.into_values().map(|record| record.space).collect();
    Ok((result, verified_spaces))
}

async fn verify_chat_branch_egress_scopes_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    request: &ProviderEgressRequest,
    records: &BTreeMap<SpaceId, SpaceRecord>,
    current: &[ProviderCurrentContent],
    live_ancestry: &mut FolderAncestryCache,
) -> Result<(), PortError> {
    use notarium_core::{
        auth::SpaceKind,
        classes::DocClass,
        ports::{
            FolderBucketEgressWitness, FolderEgressWitness, NoteBucketEgressWitness,
            NoteEgressWitness,
        },
    };
    let mismatch = || PortError::from(DomainError::validation(ValidationReason::SourceMismatch));
    let mut seen_ptrs = BTreeSet::<usize>::new();
    let mut notes = BTreeSet::<&NoteEgressWitness>::new();
    let mut note_buckets = BTreeSet::<&NoteBucketEgressWitness>::new();
    let mut folders = BTreeSet::<&FolderEgressWitness>::new();
    let mut folder_buckets = BTreeSet::<&FolderBucketEgressWitness>::new();
    let mut space_wide = BTreeSet::<&SpaceId>::new();
    let mut skill_spaces = BTreeSet::<&SpaceId>::new();
    let mut skill_projects = BTreeSet::<&FolderRef>::new();
    for item in current {
        let Some(scope_arc) = item.egress_scope_arc() else {
            continue;
        };
        if !seen_ptrs.insert(std::sync::Arc::as_ptr(scope_arc) as usize) {
            continue;
        }
        let scope = scope_arc.as_ref();
        scope.validate(notarium_core::ports::BranchEgressScope::MAX_WITNESSES)?;
        for space_id in scope.spaces() {
            if !records.contains_key(&space_id) {
                return Err(mismatch());
            }
        }
        for sec_project in scope.secondary_projects(&request.primary.space_id) {
            if !request.secondary_projects.contains(&sec_project) {
                return Err(mismatch());
            }
        }
        notes.extend(scope.notes.iter());
        note_buckets.extend(scope.note_buckets.iter());
        folders.extend(scope.folders.iter());
        folder_buckets.extend(scope.folder_buckets.iter());
        space_wide.extend(scope.space_metadata.iter());
        space_wide.extend(scope.space_projects.iter());
        skill_spaces.extend(scope.skill_spaces.iter());
        skill_projects.extend(scope.skill_projects.iter());
    }

    for space_id in space_wide {
        let record = records.get(space_id).ok_or_else(mismatch)?;
        auth.authorize_folder_read(&record.space, &record.root_folder_id, &[])?;
    }
    for space_id in skill_spaces {
        let record = records.get(space_id).ok_or_else(mismatch)?;
        auth.authorize_folder_read(&record.space, &record.root_folder_id, &[])?;
        if !auth
            .readable_classes_for_project(space_id, None)
            .contains(&DocClass::Skill)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    if !skill_projects.is_empty() {
        let mut skill_folders_by_space: BTreeMap<&SpaceId, Vec<FolderId>> = BTreeMap::new();
        for proj in &skill_projects {
            skill_folders_by_space
                .entry(&proj.space_id)
                .or_default()
                .push(proj.folder_id.clone());
        }
        for (space_id, mut folder_ids) in skill_folders_by_space {
            folder_ids.sort();
            folder_ids.dedup();
            let rows = crate::domain::common::load_folder_heads_batch_tx(tx, space_id, &folder_ids)
                .await?;
            for (_, row) in rows {
                live_ancestry.insert_preloaded_row(space_id.clone(), row);
            }
        }
        for proj in skill_projects {
            let record = records.get(&proj.space_id).ok_or_else(mismatch)?;
            let ancestry = live_ancestry
                .load_ancestry_tx(tx, &proj.space_id, &proj.folder_id, true)
                .await?;
            if ancestry.project.as_ref() != Some(&proj.folder_id) {
                return Err(mismatch());
            }
            auth.authorize_folder_read(&record.space, &proj.folder_id, &ancestry.ancestors)?;
            if !auth
                .readable_classes_for_project(&proj.space_id, Some(&proj.folder_id))
                .contains(&DocClass::Skill)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
    }

    verify_exact_witnesses_live_tx(tx, auth, records, &notes, &folders, live_ancestry).await?;

    if !note_buckets.is_empty() || !folder_buckets.is_empty() {
        // Conservative fail-closed watermark check: any structural note/folder
        // mutation after `verified_at_seq` in a bucket's Space invalidates that
        // collapsed bucket (`SourceMismatch`) so moved/trashed/purged/re-minted
        // items can never slip through a collapsed bucket.
        let mut min_verified_by_space: BTreeMap<&SpaceId, SpaceSeq> = BTreeMap::new();
        for bucket in &note_buckets {
            min_verified_by_space
                .entry(&bucket.space_id)
                .and_modify(|seq| *seq = (*seq).min(bucket.verified_at_seq))
                .or_insert(bucket.verified_at_seq);
        }
        for bucket in &folder_buckets {
            min_verified_by_space
                .entry(&bucket.space_id)
                .and_modify(|seq| *seq = (*seq).min(bucket.verified_at_seq))
                .or_insert(bucket.verified_at_seq);
        }
        for (space_id, min_seq) in min_verified_by_space {
            if has_structural_egress_change_after_tx(tx, space_id, min_seq).await? {
                return Err(mismatch());
            }
        }

        let mut bucket_folders_by_space: BTreeMap<&SpaceId, Vec<FolderId>> = BTreeMap::new();
        for bucket in &note_buckets {
            if let Some(proj) = &bucket.project {
                bucket_folders_by_space
                    .entry(&bucket.space_id)
                    .or_default()
                    .push(proj.clone());
            }
            if let Some(po) = &bucket.project_only {
                bucket_folders_by_space
                    .entry(&bucket.space_id)
                    .or_default()
                    .push(po.clone());
            }
        }
        for bucket in &folder_buckets {
            if let Some(proj) = &bucket.project {
                bucket_folders_by_space
                    .entry(&bucket.space_id)
                    .or_default()
                    .push(proj.clone());
            }
            if let Some(po) = &bucket.project_only {
                bucket_folders_by_space
                    .entry(&bucket.space_id)
                    .or_default()
                    .push(po.clone());
            }
        }
        for (space_id, mut folder_ids) in bucket_folders_by_space {
            folder_ids.sort();
            folder_ids.dedup();
            let rows = crate::domain::common::load_folder_heads_batch_tx(tx, space_id, &folder_ids)
                .await?;
            for (_, row) in rows {
                live_ancestry.insert_preloaded_row(space_id.clone(), row);
            }
        }
    }

    // Revalidate collapsed conservative note buckets against live Space/project grants.
    for bucket in note_buckets {
        let record = records.get(&bucket.space_id).ok_or_else(mismatch)?;
        if bucket.class == DocClass::EncryptedNote {
            return Err(DomainError::validation(ValidationReason::ClassEgressForbidden).into());
        }
        if record.space.kind == SpaceKind::Instance && bucket.class != DocClass::Skill {
            return Err(DomainError::AccessDenied.into());
        }
        let anchor_folder = bucket.project.as_ref().unwrap_or(&record.root_folder_id);
        let ancestry = live_ancestry
            .load_ancestry_tx(tx, &bucket.space_id, anchor_folder, true)
            .await?;
        if ancestry.project != bucket.project {
            return Err(mismatch());
        }
        let in_space_abilities = bucket.in_space_abilities
            && live_ancestry
                .allows_provider_space_abilities_tx(tx, auth, &record.space, &record.root_folder_id)
                .await?;
        let facts = notarium_core::auth::ResourceFacts {
            space: record.space.clone(),
            note: None,
            class: bucket.class,
            project: ancestry.project,
            ancestor_folders: ancestry.ancestors,
            folder_write_locked: ancestry.write_locked,
            in_space_abilities,
        };
        auth.can_view_resource(&facts)?;
        auth.authorize_read(&facts)?;
        if let Some(po) = &bucket.project_only {
            let space_ability_in_proj = bucket.class == DocClass::Skill
                && bucket.project.is_none()
                && facts.in_space_abilities;
            if space_ability_in_proj {
                let po_anc = live_ancestry
                    .load_ancestry_tx(tx, &bucket.space_id, po, true)
                    .await?;
                auth.authorize_folder_read(&record.space, po, &po_anc.ancestors)?;
            } else if !facts.ancestor_folders.contains(po) {
                return Err(mismatch());
            }
        }
    }

    for bucket in folder_buckets {
        let record = records.get(&bucket.space_id).ok_or_else(mismatch)?;
        let anchor_folder = bucket.project.as_ref().unwrap_or(&record.root_folder_id);
        let ancestry = live_ancestry
            .load_ancestry_tx(tx, &bucket.space_id, anchor_folder, true)
            .await?;
        auth.authorize_folder_read(&record.space, anchor_folder, &ancestry.ancestors)?;
        if ancestry.project != bucket.project {
            return Err(mismatch());
        }
        if let Some(po) = &bucket.project_only
            && anchor_folder != po
            && !ancestry.ancestors.contains(po)
        {
            return Err(mismatch());
        }
    }
    Ok(())
}

/// Live-verify exact note and folder witnesses before collapsing or absorbing
/// them into a conservative bucket during `append_chat_tx`, returning the
/// pre-read `SpaceSeq` watermark for every involved Space.
pub(crate) async fn verify_witnesses_for_collapse_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    chat_space_id: &SpaceId,
    chat_space_seq: SpaceSeq,
    notes: &[notarium_core::ports::NoteEgressWitness],
    folders: &[notarium_core::ports::FolderEgressWitness],
) -> Result<BTreeMap<SpaceId, SpaceSeq>, PortError> {
    let mut all_spaces = BTreeSet::new();
    for note in notes {
        all_spaces.insert(note.reference.space_id.clone());
    }
    for folder in folders {
        all_spaces.insert(folder.reference.space_id.clone());
    }
    // Capture `spaces.last_seq` BEFORE inspecting live entity heads so any
    // concurrent structural mutation in a foreign Space under PG READ COMMITTED
    // either lands at `seq > watermark` (caught fail-closed at dispatch) or is
    // already visible in `note_heads`/`folder_heads`/`revision_purge_fences`.
    // On SQLite, a coalesced multi-Space batch defers `UPDATE spaces SET last_seq`
    // until batch end, so taking `max(record.last_seq, max_change_log_seq)` captures
    // earlier items in the same SQLite write tx without false-positive invalidation.
    let mut records = BTreeMap::new();
    let mut watermarks = BTreeMap::new();
    for space_id in all_spaces {
        let record = load_space_record(tx, &space_id).await?;
        if record.space.lifecycle != SpaceLifecycle::Active {
            return Err(DomainError::ResourceNotFound.into());
        }
        let seq = if &space_id == chat_space_id {
            chat_space_seq
        } else {
            let mut seq = record.last_seq;
            if let BackendConn::Sqlite(conn) = &mut *tx {
                let max_logged: Option<i64> =
                    sqlx::query_scalar("SELECT MAX(space_seq) FROM change_log WHERE space_id = ?1")
                        .bind(space_id.as_str())
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_egress_collapse_seq", err.to_string())
                        })?;
                if let Some(raw) = max_logged
                    && let Ok(u) = u64::try_from(raw)
                    && let Ok(logged_seq) = SpaceSeq::new(u)
                {
                    seq = seq.max(logged_seq);
                }
            }
            seq
        };
        watermarks.insert(space_id.clone(), seq);
        records.insert(space_id, record);
    }

    let note_refs: BTreeSet<&notarium_core::ports::NoteEgressWitness> = notes.iter().collect();
    let folder_refs: BTreeSet<&notarium_core::ports::FolderEgressWitness> =
        folders.iter().collect();
    let mut live_ancestry = FolderAncestryCache::default();
    verify_exact_witnesses_live_tx(
        tx,
        auth,
        &records,
        &note_refs,
        &folder_refs,
        &mut live_ancestry,
    )
    .await?;
    Ok(watermarks)
}

async fn verify_exact_witnesses_live_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    records: &BTreeMap<SpaceId, SpaceRecord>,
    notes: &BTreeSet<&notarium_core::ports::NoteEgressWitness>,
    folders: &BTreeSet<&notarium_core::ports::FolderEgressWitness>,
    live_ancestry: &mut FolderAncestryCache,
) -> Result<(), PortError> {
    use notarium_core::{auth::SpaceKind, classes::DocClass};
    let mismatch = || PortError::from(DomainError::validation(ValidationReason::SourceMismatch));

    let mut witness_notes_by_space: BTreeMap<&SpaceId, Vec<NoteId>> = BTreeMap::new();
    for witness in notes {
        witness_notes_by_space
            .entry(&witness.reference.space_id)
            .or_default()
            .push(witness.reference.note_id.clone());
    }
    let mut witness_heads: BTreeMap<(&SpaceId, NoteId), crate::domain::common::NoteHeadRow> =
        BTreeMap::new();
    let mut witness_folders_by_space: BTreeMap<&SpaceId, Vec<FolderId>> = BTreeMap::new();
    for witness in notes {
        if let Some(po) = &witness.project_only {
            witness_folders_by_space
                .entry(&witness.reference.space_id)
                .or_default()
                .push(po.clone());
        }
    }
    for (space_id, mut note_ids) in witness_notes_by_space {
        note_ids.sort();
        note_ids.dedup();
        let fenced =
            crate::domain::common::load_purge_fenced_notes_batch_tx(tx, space_id, &note_ids)
                .await?;
        if !fenced.is_empty() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let heads =
            crate::domain::common::load_note_heads_batch_tx(tx, space_id, &note_ids).await?;
        for (nid, head) in heads {
            witness_folders_by_space
                .entry(space_id)
                .or_default()
                .push(head.parent_folder_id.clone());
            witness_heads.insert((space_id, nid), head);
        }
    }
    for witness in folders {
        witness_folders_by_space
            .entry(&witness.reference.space_id)
            .or_default()
            .push(witness.reference.folder_id.clone());
    }
    for (space_id, mut folder_ids) in witness_folders_by_space {
        folder_ids.sort();
        folder_ids.dedup();
        let rows =
            crate::domain::common::load_folder_heads_batch_tx(tx, space_id, &folder_ids).await?;
        for (_, row) in rows {
            live_ancestry.insert_preloaded_row(space_id.clone(), row);
        }
    }

    let mut note_facts_cache = BTreeMap::<&NoteRef, notarium_core::auth::ResourceFacts>::new();
    for witness in notes {
        let record = records
            .get(&witness.reference.space_id)
            .ok_or_else(mismatch)?;
        let live_facts = if let Some(cached) = note_facts_cache.get(&witness.reference) {
            cached
        } else {
            let live_row = witness_heads
                .get(&(
                    &witness.reference.space_id,
                    witness.reference.note_id.clone(),
                ))
                .ok_or(DomainError::ResourceNotFound)?;
            if live_row.lifecycle != Lifecycle::Active {
                return Err(DomainError::ResourceNotFound.into());
            }
            if live_row.doc_class == DocClass::EncryptedNote {
                return Err(DomainError::validation(ValidationReason::ClassEgressForbidden).into());
            }
            if record.space.kind == SpaceKind::Instance && live_row.doc_class != DocClass::Skill {
                return Err(DomainError::AccessDenied.into());
            }
            let (facts, _) = live_ancestry
                .build_resource_facts_tx(
                    tx,
                    &record.space,
                    &live_row.parent_folder_id,
                    live_row.doc_class,
                    Some(witness.reference.note_id.clone()),
                    true,
                    Some(auth),
                )
                .await?;
            auth.can_view_resource(&facts)?;
            auth.authorize_read(&facts)?;
            note_facts_cache.insert(&witness.reference, facts);
            note_facts_cache
                .get(&witness.reference)
                .expect("inserted live facts")
        };
        if live_facts.class != witness.class
            || live_facts.project != witness.project
            || live_facts.in_space_abilities != witness.in_space_abilities
        {
            return Err(mismatch());
        }
        if let Some(po) = &witness.project_only {
            let space_ability_in_proj = live_facts.class == DocClass::Skill
                && live_facts.project.is_none()
                && live_facts.in_space_abilities;
            if space_ability_in_proj {
                let po_anc = live_ancestry
                    .load_ancestry_tx(tx, &witness.reference.space_id, po, true)
                    .await?;
                auth.authorize_folder_read(&record.space, po, &po_anc.ancestors)?;
            } else if !live_facts.ancestor_folders.contains(po) {
                return Err(mismatch());
            }
        }
    }

    let mut folder_cache = BTreeMap::<&FolderRef, (Option<FolderId>, Vec<FolderId>)>::new();
    for witness in folders {
        let record = records
            .get(&witness.reference.space_id)
            .ok_or_else(mismatch)?;
        let (live_project, live_ancestors) =
            if let Some(cached) = folder_cache.get(&witness.reference) {
                cached
            } else {
                let ancestry = live_ancestry
                    .load_ancestry_tx(
                        tx,
                        &witness.reference.space_id,
                        &witness.reference.folder_id,
                        true,
                    )
                    .await?;
                auth.authorize_folder_read(
                    &record.space,
                    &witness.reference.folder_id,
                    &ancestry.ancestors,
                )?;
                folder_cache.insert(&witness.reference, (ancestry.project, ancestry.ancestors));
                folder_cache
                    .get(&witness.reference)
                    .expect("inserted folder ancestry")
            };
        if live_project != &witness.project {
            return Err(mismatch());
        }
        if let Some(po) = &witness.project_only
            && &witness.reference.folder_id != po
            && !live_ancestors.contains(po)
        {
            return Err(mismatch());
        }
    }
    Ok(())
}

async fn has_structural_egress_change_after_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    verified_at_seq: SpaceSeq,
) -> Result<bool, PortError> {
    let seq_i64 = i64::try_from(verified_at_seq.get()).unwrap_or(i64::MAX);
    let hit: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT 1 FROM change_log
             WHERE space_id = ?1 AND space_seq > ?2
               AND (
                     (entity_type = 'note' AND op_kind IN ('move', 'trash', 'restore', 'purge'))
                  OR (entity_type = 'folder' AND op_kind IN ('edit', 'move', 'rename', 'trash', 'restore', 'purge'))
               )
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(seq_i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_egress_bucket_fence", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT 1::bigint FROM change_log
             WHERE space_id = $1 AND space_seq > $2
               AND (
                     (entity_type = 'note' AND op_kind IN ('move', 'trash', 'restore', 'purge'))
                  OR (entity_type = 'folder' AND op_kind IN ('edit', 'move', 'rename', 'trash', 'restore', 'purge'))
               )
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(seq_i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_egress_bucket_fence", err))?,
    };
    Ok(hit.is_some())
}

async fn verify_derived_chat_redacted_ancestors_tx(
    tx: &mut BackendConn<'_>,
    derived_entries: &[DerivedChatEntryMeta],
) -> Result<(), PortError> {
    if derived_entries.is_empty() {
        return Ok(());
    }
    let mut by_thread: BTreeMap<
        (&SpaceId, &notarium_core::ids::ChatThreadId),
        Vec<&DerivedChatEntryMeta>,
    > = BTreeMap::new();
    for entry in derived_entries {
        by_thread
            .entry((&entry.space_id, &entry.thread_id))
            .or_default()
            .push(entry);
    }
    for ((space_id, thread_id), entries) in by_thread {
        let min_created = entries
            .iter()
            .map(|e| e.created_space_seq)
            .min()
            .unwrap_or(i64::MAX);
        let max_entry_seq = entries
            .iter()
            .map(|e| e.entry_seq.get() as i64)
            .max()
            .unwrap_or(0);
        let max_branch_depth = entries.iter().map(|e| e.branch_depth).max().unwrap_or(0);
        // Uses idx_chat_entries_redacted_change: returns 0 rows on the common non-redacted path.
        let redacted: Vec<(i64, i32, i64)> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(
                "SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
                 FROM chat_entries
                 WHERE space_id = ? AND thread_id = ? AND redacted_at_seq > ?
                   AND entry_seq < ? AND branch_depth < ?",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(min_created)
            .bind(max_entry_seq)
            .bind(max_branch_depth)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| {
                crate::codec::internal_not_committed("sqlite_egress_redacted", err.to_string())
            })?,
            BackendConn::Postgres(conn) => sqlx::query_as(
                "SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
                 FROM chat_entries
                 WHERE space_id = $1 AND thread_id = $2 AND redacted_at_seq > $3
                   AND entry_seq < $4 AND branch_depth < $5",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(min_created)
            .bind(max_entry_seq)
            .bind(max_branch_depth)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_egress_redacted", err))?,
        };
        if redacted.is_empty() {
            continue;
        }
        // Check in one batched CTE whether all derived entries share a single
        // ancestor chain terminating at the deepest entry. On a single prompt
        // branch, this collapses O(|redacted| * |derived|) jumps to O(|redacted|)
        // in one batched CTE query with identical tree-ancestry semantics.
        let tip = entries
            .iter()
            .copied()
            .max_by_key(|e| (e.branch_depth, e.entry_seq))
            .expect("non-empty derived entries");
        let chain_reqs: Vec<(
            notarium_core::ids::ChatThreadId,
            notarium_core::ids::ThreadEntrySeq,
            u32,
        )> = entries
            .iter()
            .filter(|e| e.entry_seq != tip.entry_seq && e.branch_depth >= 0)
            .map(|e| (thread_id.clone(), tip.entry_seq, e.branch_depth as u32))
            .collect();
        let single_chain = if chain_reqs.is_empty() {
            true
        } else {
            let resolved =
                crate::chats::jump_to_ancestors_at_depth_batch_tx(tx, space_id, &chain_reqs)
                    .await?;
            entries.iter().all(|e| {
                e.entry_seq == tip.entry_seq
                    || (e.branch_depth >= 0
                        && resolved.get(&(thread_id.clone(), tip.entry_seq, e.branch_depth as u32))
                            == Some(&e.entry_seq))
            })
        };

        let mut checks: BTreeSet<(
            notarium_core::ids::ChatThreadId,
            notarium_core::ids::ThreadEntrySeq,
            u32,
        )> = BTreeSet::new();
        let mut expected_by_depth_and_start: BTreeMap<
            (notarium_core::ids::ThreadEntrySeq, u32),
            BTreeSet<notarium_core::ids::ThreadEntrySeq>,
        > = BTreeMap::new();
        for (r_seq_raw, r_depth, r_redacted_at) in redacted {
            if r_depth < 0 || r_seq_raw <= 0 {
                continue;
            }
            let r_seq = notarium_core::ids::ThreadEntrySeq::new(r_seq_raw as u64)?;
            let depth_u32 = r_depth as u32;
            if single_chain {
                let any_affected = entries.iter().any(|derived| {
                    r_seq < derived.entry_seq
                        && r_redacted_at > derived.created_space_seq
                        && r_depth < derived.branch_depth
                });
                if any_affected {
                    checks.insert((thread_id.clone(), tip.entry_seq, depth_u32));
                    expected_by_depth_and_start
                        .entry((tip.entry_seq, depth_u32))
                        .or_default()
                        .insert(r_seq);
                }
            } else {
                for derived in &entries {
                    if r_seq < derived.entry_seq
                        && r_redacted_at > derived.created_space_seq
                        && r_depth < derived.branch_depth
                    {
                        checks.insert((thread_id.clone(), derived.entry_seq, depth_u32));
                        expected_by_depth_and_start
                            .entry((derived.entry_seq, depth_u32))
                            .or_default()
                            .insert(r_seq);
                    }
                }
            }
        }
        if checks.is_empty() {
            continue;
        }
        let check_vec: Vec<_> = checks.into_iter().collect();
        let jumped =
            crate::chats::jump_to_ancestors_at_depth_batch_tx(tx, space_id, &check_vec).await?;
        for ((start_seq, depth_u32), forbidden_seqs) in expected_by_depth_and_start {
            if let Some(landed) = jumped.get(&(thread_id.clone(), start_seq, depth_u32))
                && forbidden_seqs.contains(landed)
            {
                return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn note_current_batched(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: &NoteRef,
    revision: &RevisionId,
    fenced: Option<&BTreeSet<NoteId>>,
    heads: Option<&BTreeMap<NoteId, crate::domain::common::NoteHeadRow>>,
    revs: Option<&BTreeMap<RevisionId, crate::domain::common::NoteRevisionMetaRow>>,
    live_ancestry: &mut FolderAncestryCache,
    historical_ancestry: &mut crate::domain::common::HistoricalFolderCache,
) -> Result<ProviderCurrentContent, PortError> {
    if !auth.spaces().contains_key(&reference.space_id) || reference.space_id != space.space.id {
        return Err(DomainError::ResourceNotFound.into());
    }
    if fenced.is_some_and(|set| set.contains(&reference.note_id)) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let live_row = heads
        .and_then(|map| map.get(&reference.note_id))
        .ok_or(DomainError::ResourceNotFound)?;
    if live_row.lifecycle != Lifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    let (live_facts, _) = live_ancestry
        .build_resource_facts_tx(
            tx,
            &space.space,
            &live_row.parent_folder_id,
            live_row.doc_class,
            Some(reference.note_id.clone()),
            true,
            Some(auth),
        )
        .await?;
    auth.can_view_resource(&live_facts)?;
    let rev_row = revs
        .and_then(|map| map.get(revision))
        .ok_or(DomainError::ResourceNotFound)?;
    let entity_key = &rev_row.entity_key;
    let raw_metadata = &rev_row.raw_metadata;
    let visible = &rev_row.visibility_seq;
    if entity_key != reference.note_id.as_str() {
        return Err(DomainError::ResourceNotFound.into());
    }
    let RevisionMetadataPayload::Note(snapshot) =
        RevisionMetadataEnvelope::decode(raw_metadata)?.payload
    else {
        return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
    };
    let digest = snapshot
        .content_digest
        .ok_or(DomainError::ResourceNotFound)?;
    let visibility = i64_to_space_seq(*visible)?;
    let (recorded, _) = historical_ancestry
        .build_resource_facts_at_cut_tx(
            tx,
            &space.scope,
            &space.space,
            visibility,
            live_ancestry,
            &snapshot.parent_folder_id,
            snapshot.doc_class,
            Some(reference.note_id.clone()),
            true,
            auth,
        )
        .await?;
    let mut metadata = ClassifiedMetadata::from_canonical(
        reference.clone(),
        revision.clone(),
        recorded,
        snapshot.lifecycle,
        digest,
    )?;
    metadata.bind_current(live_facts, live_row.lifecycle)?;
    ClassEgressFence::search_metadata(metadata.clone(), auth)?;
    Ok(ProviderCurrentContent::Note(metadata))
}

pub(super) async fn metadata(
    store: &CanonicalStore,
    ctx: AccountContext,
    source: CatalogDisclosure,
) -> Result<CanonicalMetadataContent, PortError> {
    let budget = ctx.budget.clone();
    store
        .with_read_tx_budget(Some(&budget), move |tx| {
            Box::pin(async move {
                match source {
                    CatalogDisclosure::Folder(reference) => {
                        let space = load_space_record(tx, &reference.space_id).await?;
                        let mut ancestry = FolderAncestryCache::default();
                        folder_content(tx, ctx.auth(), &space, reference, &mut ancestry).await
                    }
                    CatalogDisclosure::Space(scope) => {
                        if !ctx.auth().spaces().contains_key(&scope.space_id) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let space = load_space_record(tx, &scope.space_id).await?;
                        space.scope.check(&scope)?;
                        space_content(ctx.auth(), &space)
                    }
                    CatalogDisclosure::SpaceProjects(scope) => {
                        if !ctx.auth().spaces().contains_key(&scope.space_id) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let space = load_space_record(tx, &scope.space_id).await?;
                        space.scope.check(&scope)?;
                        space_projects_content(tx, ctx.auth(), &space).await
                    }
                }
            })
        })
        .await
}

pub(super) async fn folder_disclosures(
    store: &CanonicalStore,
    ctx: AccountContext,
    folders: Vec<FolderRef>,
) -> Result<Vec<CanonicalMetadataContent>, PortError> {
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    let budget = ctx.budget.clone();
    store
        .with_read_tx_budget(Some(&budget), move |tx| {
            Box::pin(async move {
                let mut spaces = std::collections::BTreeMap::<SpaceId, SpaceRecord>::new();
                let mut by_space = std::collections::BTreeMap::<SpaceId, Vec<FolderId>>::new();
                for reference in &folders {
                    if ctx.auth().spaces().contains_key(&reference.space_id) {
                        by_space
                            .entry(reference.space_id.clone())
                            .or_default()
                            .push(reference.folder_id.clone());
                    }
                }
                let mut ancestry = FolderAncestryCache::default();
                let mut preloaded =
                    BTreeMap::<(SpaceId, FolderId), crate::runtime::FolderHeadRow>::new();
                for (space_id, mut folder_ids) in by_space {
                    match load_space_record(tx, &space_id).await {
                        Ok(record) => {
                            spaces.insert(space_id.clone(), record);
                        }
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                        Err(error) => return Err(error),
                    }
                    folder_ids.sort();
                    folder_ids.dedup();
                    for chunk in folder_ids.chunks(200) {
                        let rows =
                            crate::domain::common::load_folder_heads_batch_tx(tx, &space_id, chunk)
                                .await?;
                        for (fid, row) in rows {
                            ancestry.insert_preloaded_row(space_id.clone(), row.clone());
                            preloaded.insert((space_id.clone(), fid), row);
                        }
                    }
                }
                let mut out = Vec::with_capacity(folders.len());
                for reference in folders {
                    let Some(space) = spaces.get(&reference.space_id) else {
                        continue;
                    };
                    let Some(row) =
                        preloaded.get(&(reference.space_id.clone(), reference.folder_id.clone()))
                    else {
                        continue;
                    };
                    match folder_content_with_row(
                        tx,
                        ctx.auth(),
                        space,
                        reference,
                        row,
                        &mut ancestry,
                    )
                    .await
                    {
                        Ok(proof) => out.push(proof),
                        Err(PortError::Domain(
                            DomainError::ResourceNotFound | DomainError::AccessDenied,
                        )) => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok(out)
            })
        })
        .await
}

async fn folder_content(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: FolderRef,
    ancestry_cache: &mut FolderAncestryCache,
) -> Result<CanonicalMetadataContent, PortError> {
    if reference.space_id != space.space.id {
        return Err(DomainError::ResourceNotFound.into());
    }
    let row = load_folder_head_row(tx, &reference.space_id, &reference.folder_id).await?;
    ancestry_cache.insert_preloaded_row(space.space.id.clone(), row.clone());
    folder_content_with_row(tx, auth, space, reference, &row, ancestry_cache).await
}

async fn folder_content_with_row(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: FolderRef,
    row: &crate::runtime::FolderHeadRow,
    ancestry_cache: &mut FolderAncestryCache,
) -> Result<CanonicalMetadataContent, PortError> {
    if reference.space_id != space.space.id {
        return Err(DomainError::ResourceNotFound.into());
    }
    let ancestry = ancestry_cache
        .load_ancestry_tx(tx, &reference.space_id, &reference.folder_id, true)
        .await?;
    auth.authorize_folder_read(&space.space, &reference.folder_id, &ancestry.ancestors)?;
    let text = serde_json::json!({
        "id": reference.folder_id,
        "name": row.display_name,
        "path": ancestry.folder_path,
        "parent": row.parent_folder_id,
        "project": ancestry.project,
        "projectSlug": row.project_slug,
        "spaceSlug": space.slug,
    })
    .to_string();
    let current = ProviderCurrentContent::Folder {
        history: space.scope.clone(),
        reference,
        revision: row.head_rev_id.clone(),
        digest: ContentDigest::from_bytes(*blake3::hash(text.as_bytes()).as_bytes()),
        space: space.space.clone(),
        lifecycle: row.lifecycle,
        project: ancestry.project,
        ancestor_folders: ancestry.ancestors,
    };
    Ok(CanonicalMetadataContent::from_canonical(current, text)?)
}

fn space_content(
    auth: &EngineAuthContext,
    space: &SpaceRecord,
) -> Result<CanonicalMetadataContent, PortError> {
    auth.authorize_folder_read(&space.space, &space.root_folder_id, &[])?;
    let text = serde_json::json!({
        "id": space.space.id,
        "slug": space.slug,
        "kind": space.space.kind,
    })
    .to_string();
    let current = ProviderCurrentContent::Space {
        history: space.scope.clone(),
        digest: ContentDigest::from_bytes(*blake3::hash(text.as_bytes()).as_bytes()),
        space: space.space.clone(),
        root: space.root_folder_id.clone(),
    };
    Ok(CanonicalMetadataContent::from_canonical(current, text)?)
}

const MAX_SPACE_PROJECTS_DISCLOSURE: usize = 4096;

async fn space_projects_content(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
) -> Result<CanonicalMetadataContent, PortError> {
    auth.authorize_folder_read(&space.space, &space.root_folder_id, &[])?;
    let fetch_limit = (MAX_SPACE_PROJECTS_DISCLOSURE + 1) as i64;
    let rows: Vec<(String, String, String, Option<String>)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT folder_id, head_rev_id, display_name, project_slug
             FROM folder_heads
             WHERE space_id = ? AND lifecycle_state = 'active' AND is_project = 1
             ORDER BY folder_id ASC
             LIMIT ?",
        )
        .bind(space.space.id.as_str())
        .bind(fetch_limit)
        .fetch_all(&mut **conn)
        .await
        .map_err(|e| internal_not_committed("sqlite_space_projects_digest", e.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT folder_id, head_rev_id, display_name, project_slug
             FROM folder_heads
             WHERE space_id = $1 AND lifecycle_state = 'active' AND is_project = 1
             ORDER BY folder_id COLLATE \"C\" ASC
             LIMIT $2",
        )
        .bind(space.space.id.as_str())
        .bind(fetch_limit)
        .fetch_all(&mut **conn)
        .await
        .map_err(|e| pg_read_error("pg_space_projects_digest", e))?,
    };
    if rows.len() > MAX_SPACE_PROJECTS_DISCLOSURE {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    let mut projects_json = Vec::with_capacity(rows.len());
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium.egress.space-projects.v1\0");
    let kind_str = match space.space.kind {
        notarium_core::auth::SpaceKind::Personal => "personal",
        notarium_core::auth::SpaceKind::Shared => "shared",
        notarium_core::auth::SpaceKind::Instance => "instance",
    };
    for header in [space.space.id.as_str(), space.slug.as_str(), kind_str] {
        hasher.update(&(header.len() as u64).to_le_bytes());
        hasher.update(header.as_bytes());
    }
    hasher.update(&(rows.len() as u64).to_le_bytes());
    for (folder_id, head_rev_id, display_name, project_slug) in &rows {
        let slug = project_slug.as_deref().unwrap_or("");
        for field in [
            folder_id.as_str(),
            head_rev_id.as_str(),
            display_name.as_str(),
            slug,
        ] {
            hasher.update(&(field.len() as u64).to_le_bytes());
            hasher.update(field.as_bytes());
        }
        projects_json.push(serde_json::json!({
            "folderId": folder_id,
            "projectSlug": slug,
            "name": display_name,
        }));
    }
    let text = serde_json::json!({
        "id": space.space.id,
        "slug": space.slug,
        "kind": space.space.kind,
        "projects": projects_json,
    })
    .to_string();
    let digest = ContentDigest::from_bytes(*hasher.finalize().as_bytes());
    let current = ProviderCurrentContent::SpaceProjects {
        history: space.scope.clone(),
        digest,
        space: space.space.clone(),
        root: space.root_folder_id.clone(),
    };
    Ok(CanonicalMetadataContent::from_canonical(current, text)?)
}
