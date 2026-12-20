//! Pins the canonical source snapshot through provider admission and dispatch.
use std::collections::{BTreeMap, BTreeSet};

use notarium_core::classes::{
    CanonicalMetadataContent, ClassEgressFence, ClassifiedMetadata, ProviderCurrentContent,
    ProviderOrigin,
};
use notarium_core::ports::NoteBucketKey;
use tokio::time::Instant;

use super::*;
use crate::{
    chats::DerivedChatEntryMeta,
    codec::{cancelled_not_committed, deadline_not_committed, i64_to_space_seq},
    dialect::postgres::StorePgConnection,
    domain::common::{FolderAncestryCache, NoteRevisionFacts},
    runtime::{SqlDriverState, pg_read_error, taint::BoundaryTaint},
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

enum SqliteDisclosureSnapshot {
    Managed(crate::wal::ActiveSqliteSnapshotGuard),
    Unmanaged(CloseOnAbort<sqlx::pool::PoolConnection<sqlx::Sqlite>>),
}

impl SqliteDisclosureSnapshot {
    fn conn_mut(&mut self) -> &mut sqlx::SqliteConnection {
        match self {
            Self::Managed(guard) => guard.conn_mut(),
            Self::Unmanaged(conn) => conn.as_mut(),
        }
    }

    async fn finish_clean(self) {
        match self {
            Self::Managed(guard) => guard.rollback_and_finish_cleanly(ROLLBACK_TIMEOUT).await,
            Self::Unmanaged(conn) => rollback_sqlite_clean(conn.disarm()).await,
        }
    }

    fn mark_timeout(&mut self) {
        if let Self::Managed(guard) = self {
            guard.mark_timeout();
        }
    }
}

enum DisclosureConnection {
    Sqlite {
        snapshot: Option<SqliteDisclosureSnapshot>,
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
            DisclosureConnection::Sqlite { snapshot, .. } => {
                let _ = snapshot.take();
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
            DisclosureConnection::Sqlite { snapshot, .. } => BackendConn::Sqlite(
                snapshot
                    .as_mut()
                    .expect("open SQLite disclosure snapshot")
                    .conn_mut(),
            ),
            DisclosureConnection::Postgres { conn, .. } => {
                BackendConn::Postgres(conn.as_mut().expect("open PostgreSQL disclosure snapshot"))
            }
        }
    }

    pub(super) async fn finish_snapshot(&mut self) {
        match &mut self.connection {
            DisclosureConnection::Sqlite { snapshot, .. } => {
                if let Some(snap) = snapshot.take() {
                    snap.finish_clean().await;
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
            DisclosureConnection::Sqlite { snapshot, .. } => {
                if let Some(snap) = snapshot.take() {
                    snap.finish_clean().await;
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

    pub(super) fn pg_hold_deadline(&self) -> Option<Instant> {
        match self.connection {
            DisclosureConnection::Postgres {
                hold_for_share: true,
                ..
            } => Some(self.snapshot_deadline),
            _ => None,
        }
    }

    fn mark_timeout(&mut self) {
        if let DisclosureConnection::Sqlite {
            snapshot: Some(snap),
            ..
        } = &mut self.connection
        {
            snap.mark_timeout();
        }
    }

    /// Finalizes a failed snapshot attempt: abort-drops on cancellation, deadline,
    /// or non-domain I/O errors (reclassifying SQLite `SQLITE_INTERRUPT` and
    /// recording WAL timeout telemetry) instead of stalling on a synchronous `ROLLBACK`.
    pub(super) async fn finish_snapshot_error(
        mut self,
        error: PortError,
        budget_cancel: &Cancellation,
    ) -> PortError {
        if self.cancellation.is_cancelled() || budget_cancel.is_cancelled() {
            drop(self);
            return cancelled();
        }
        if Instant::now() >= self.snapshot_deadline
            || matches!(error, PortError::DeadlineExceeded(_))
        {
            self.mark_timeout();
            drop(self);
            return expired();
        }
        if matches!(error, PortError::Cancelled(_)) {
            drop(self);
            return error;
        }
        if matches!(error, PortError::Domain(_)) {
            self.release_clean().await;
        } else {
            drop(self);
        }
        error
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
                    let (snapshot, snapshot_deadline) = if let Some(wal) =
                        self.inner.wal_coord.get()
                    {
                        let (guard, snap_deadline) = wal
                            .open_snapshot_guard(read_pool, budget, cancellation, deadline)
                            .await?;
                        (SqliteDisclosureSnapshot::Managed(guard), snap_deadline)
                    } else {
                        let conn = read_pool
                            .acquire()
                            .await
                            .map_err(|e| internal_not_committed("egress_acquire", e.to_string()))?;
                        let mut guarded = CloseOnAbort::new(conn);
                        sqlx::raw_sql("BEGIN DEFERRED")
                            .execute(&mut **guarded.as_mut())
                            .await
                            .map_err(|e| internal_not_committed("egress_begin", e.to_string()))?;
                        (SqliteDisclosureSnapshot::Unmanaged(guarded), deadline)
                    };
                    (
                        DisclosureConnection::Sqlite {
                            snapshot: Some(snapshot),
                            _pin: pin,
                        },
                        snapshot_deadline,
                    )
                }
                SqlDriverState::Postgres {
                    pool,
                    hold_for_share_sem,
                    statement_timeout,
                    ..
                } => {
                    const PG_DISCLOSURE_HOLD_LIMIT: std::time::Duration =
                        std::time::Duration::from_secs(30);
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
                    let conn = pool.acquire().await.map_err(|e| {
                        crate::codec::unavailable_retryable(
                            "egress_acquire",
                            e.to_string(),
                            std::time::Duration::from_millis(25),
                        )
                    })?;
                    let mut guarded = CloseOnAbort::new(conn);
                    let now = Instant::now();
                    let snapshot_deadline = if hold_for_share {
                        deadline.min(now + PG_DISCLOSURE_HOLD_LIMIT)
                    } else {
                        deadline.min(now + crate::runtime::PG_READ_SNAPSHOT_LIMIT)
                    };
                    let remaining_snap = snapshot_deadline.saturating_duration_since(now);
                    if remaining_snap.is_zero() {
                        return Err(expired());
                    }
                    let idle_ms = remaining_snap.as_millis().clamp(1, i32::MAX as u128);
                    let stmt_ms = if hold_for_share {
                        remaining_snap.as_millis().clamp(1, i32::MAX as u128)
                    } else {
                        (*statement_timeout)
                            .min(remaining_snap)
                            .as_millis()
                            .clamp(1, i32::MAX as u128)
                    };
                    let begin_sql = if hold_for_share {
                        // READ COMMITTED lets `FOR SHARE` wait via EvalPlanQual across
                        // concurrent `spaces.last_seq` updates without 40001 aborts; once
                        // the Space lock is acquired, no writer for those Spaces can commit.
                        // Server-side statement/lock/idle timeouts guarantee a dead or
                        // partitioned API node never leaves `FOR SHARE` stuck on `spaces`.
                        format!(
                            "BEGIN ISOLATION LEVEL READ COMMITTED; \
                             SET LOCAL statement_timeout = '{stmt_ms}ms'; \
                             SET LOCAL lock_timeout = '{stmt_ms}ms'; \
                             SET LOCAL idle_in_transaction_session_timeout = '{idle_ms}ms'; \
                             SET LOCAL client_connection_check_interval = '20ms'"
                        )
                    } else {
                        format!(
                            "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY; \
                             SET LOCAL statement_timeout = '{stmt_ms}ms'; \
                             SET LOCAL lock_timeout = '{stmt_ms}ms'; \
                             SET LOCAL idle_in_transaction_session_timeout = '{idle_ms}ms'; \
                             SET LOCAL client_connection_check_interval = '20ms'"
                        )
                    };
                    sqlx::raw_sql(sqlx::AssertSqlSafe(begin_sql))
                        .execute(&mut **guarded.as_mut())
                        .await
                        .map_err(|e| pg_read_error("egress_begin", e))?;
                    if !spaces.is_empty() {
                        let space_ids: Vec<&str> = spaces.iter().map(SpaceId::as_str).collect();
                        if hold_for_share {
                            let _locked: Vec<String> = sqlx::query_scalar(
                                "SELECT space_id FROM spaces WHERE space_id = ANY($1) ORDER BY space_id COLLATE \"C\" FOR SHARE",
                            )
                            .bind(&space_ids)
                            .fetch_all(&mut **guarded.as_mut())
                            .await
                            .map_err(|e| pg_read_error("egress_lock_spaces", e))?;
                        } else {
                            // Anchor the REPEATABLE READ snapshot on Postgres without
                            // rejecting optional shadow-check spaces; `load_egress_spaces_tx`
                            // immediately validates every required Space inside this tx.
                            let _count: i64 = sqlx::query_scalar(
                                "SELECT COUNT(*) FROM spaces WHERE space_id = ANY($1)",
                            )
                            .bind(&space_ids)
                            .fetch_one(&mut **guarded.as_mut())
                            .await
                            .map_err(|e| pg_read_error("egress_check_spaces", e))?;
                        }
                    }
                    (
                        DisclosureConnection::Postgres {
                            conn: Some(guarded.disarm()),
                            hold_for_share,
                            _hold_permit: hold_permit,
                        },
                        snapshot_deadline,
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

/// Active `SpaceRecord`s strictly for disclosure (`primary`, `extra_spaces`,
/// `origins`), authorized under `ctx.auth()`. Ability-only Spaces cannot enter
/// this type, preventing cross-contamination with `verified_spaces` or chat
/// `BranchEgressScope` verification.
struct DisclosureSpaces(BTreeMap<SpaceId, SpaceRecord>);

impl DisclosureSpaces {
    fn get(&self, id: &SpaceId) -> Option<&SpaceRecord> {
        self.0.get(id)
    }

    fn contains(&self, id: &SpaceId) -> bool {
        self.0.contains_key(id)
    }

    fn into_verified_spaces(self) -> Vec<notarium_core::auth::Space> {
        self.0.into_values().map(|record| record.space).collect()
    }
}

/// Active `SpaceRecord`s strictly for Keeper `approved_abilities` verification,
/// authorized under `abilities_auth`.
struct AbilitySpaces(BTreeMap<SpaceId, SpaceRecord>);

impl AbilitySpaces {
    fn get(&self, id: &SpaceId) -> Option<&SpaceRecord> {
        self.0.get(id)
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
                || request.extra_spaces.len() > MAX_PROVIDER_SOURCE_SPACES
                || request.project_folders.len() > MAX_PROVIDER_ORIGINS
            {
                return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
            }
            let resolved_abilities = request.resolve_approved_abilities(ctx.auth())?;
            let abilities_auth = resolved_abilities.map(|resolved| resolved.auth.clone());
            let mut disclosure_space_ids = request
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
            disclosure_space_ids.extend(request.extra_spaces.iter().cloned());
            if disclosure_space_ids
                .iter()
                .any(|space| !ctx.auth().spaces().contains_key(space))
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let mut ability_space_ids = BTreeSet::new();
            let mut optional_shadow_instance: Option<SpaceId> = None;
            if let Some(resolved) = resolved_abilities {
                for approved in resolved.abilities {
                    match &approved.identity {
                        notarium_core::ports::AbilityIdentity::Note { note } => {
                            if !resolved.auth.spaces().contains_key(&note.space_id) {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            ability_space_ids.insert(note.space_id.clone());
                        }
                        notarium_core::ports::AbilityIdentity::System { .. } => {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    }
                }
                if resolved.shadow_check_mutes.is_some() {
                    if !resolved
                        .auth
                        .spaces()
                        .contains_key(&request.primary.space_id)
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    ability_space_ids.insert(request.primary.space_id.clone());
                    if let Some(inst) = resolved.auth.instance_space() {
                        let has_inst_skill_grant =
                            resolved.auth.spaces().get(inst).is_some_and(|grant| {
                                grant.read_classes.contains(&DocClass::Skill)
                                    && grant.project_root.is_none()
                            });
                        if !has_inst_skill_grant {
                            return Err(DomainError::AccessDenied.into());
                        }
                        if !disclosure_space_ids.contains(inst) && !ability_space_ids.contains(inst)
                        {
                            optional_shadow_instance = Some(inst.clone());
                        }
                        ability_space_ids.insert(inst.clone());
                    }
                }
            }
            let pin_spaces: BTreeSet<SpaceId> = disclosure_space_ids
                .iter()
                .chain(ability_space_ids.iter())
                .cloned()
                .collect();
            if pin_spaces.len() > MAX_PROVIDER_SOURCE_SPACES {
                return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
            }
            if request
                .project
                .as_ref()
                .is_some_and(|project| project.space_id != request.primary.space_id)
            {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
            }

            // Check every repeated Space before fetching the first page.
            // A conflicting origin cannot depend on the ordering of sources.
            let mut histories = BTreeMap::from([(&request.primary.space_id, &request.primary)]);
            for origin in &request.origins {
                if let ProviderOrigin::SpaceProjects { history, .. }
                | ProviderOrigin::Space { history, .. }
                | ProviderOrigin::Folder { history, .. } = origin
                    && let Some(previous) = histories.insert(&history.space_id, history)
                {
                    previous.check(history)?;
                }
            }

            // Only folder IDs cross the short reads. The pinned snapshot
            // checks their history, authorization and exact disclosure digest.
            let mut ctx = ctx;
            let scan_deadline =
                crate::domain::common::CommandDeadline::start(&ctx.budget, "project_origins");
            let boundary = BoundaryTaint::new();
            // The first collector already validates its own Space and the
            // primary one. Validate additional histories before pagination.
            if let Some(first) = request.origins.iter().find_map(|origin| match origin {
                ProviderOrigin::SpaceProjects { history, .. } => Some(&history.space_id),
                _ => None,
            }) && histories
                .keys()
                .any(|id| *id != first && *id != &request.primary.space_id)
            {
                let primary = request.primary.clone();
                let expected: Vec<_> = histories.into_values().cloned().collect();
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Err(cancelled()),
                    checked = self.with_read_tx_budget(Some(&ctx.budget), move |tx| Box::pin(async move {
                        let space = load_space_record(tx, &primary.space_id).await?;
                        space.scope.check(&primary)?;
                        if space.space.lifecycle != SpaceLifecycle::Active {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        for history in expected {
                            if history.space_id != primary.space_id {
                                load_space_record(tx, &history.space_id).await?.scope.check(&history)?;
                            }
                        }
                        Ok(())
                    })) => checked?,
                }
            }
            let mut projects_by_space = BTreeMap::<SpaceId, projects::ProjectSet>::new();
            for origin in &request.origins {
                if let ProviderOrigin::SpaceProjects { history, .. } = origin {
                    if projects_by_space.contains_key(&history.space_id) {
                        continue;
                    }
                    let found = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => return Err(cancelled()),
                        result = projects::collect(
                            self, ctx.clone(), history.space_id.clone(),
                            projects::Selection::Active { limit: MAX_SPACE_PROJECTS_DISCLOSURE, primary: request.primary.clone(), history: history.clone(), boundary: boundary.clone() }, scan_deadline
                        ) => match result {
                            Ok(found) => found,
                            Err(error) => return boundary.finish_err(ctx.auth(), error),
                        },
                    };
                    projects_by_space.insert(history.space_id.clone(), found);
                }
            }
            ctx.budget.remaining = scan_deadline.remaining(&ctx.budget)?;
            let guard = self
                .pin_disclosure(
                    &ctx.budget,
                    &pin_spaces,
                    &cancellation,
                    PgDisclosureMode::ShortSnapshot,
                )
                .await;
            let mut guard = match guard {
                Ok(guard) => guard,
                Err(error) => return boundary.finish_err(ctx.auth(), error),
            };
            let deadline = guard.snapshot_deadline;
            let snapshot_result = {
                let mut connection = guard.connection();
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => Err(cancelled()),
                    _ = ctx.budget.cancellation.cancelled() => Err(cancelled()),
                    _ = tokio::time::sleep_until(deadline) => Err(expired()),
                    rows = snapshot(
                        &mut connection,
                        &ctx,
                        abilities_auth.as_ref(),
                        &request,
                        &disclosure_space_ids,
                        &ability_space_ids,
                        optional_shadow_instance.as_ref(),
                        &projects_by_space,
                        &boundary,
                    ) => rows,
                }
            };
            let (current, verified_spaces, pending_taint) = match snapshot_result {
                Ok(ok) => ok,
                Err(error) => {
                    let err = guard
                        .finish_snapshot_error(error, &ctx.budget.cancellation)
                        .await;
                    return boundary.finish_err(ctx.auth(), err);
                }
            };
            guard.finish_snapshot().await;
            boundary.stage(pending_taint);
            boundary.to_pending().commit(ctx.auth());
            Ok(Box::new(EgressLease {
                guard: Some(guard),
                cancellation,
                current,
                project: request.project,
                project_folders: request.project_folders,
                verified_spaces,
            }) as Box<dyn ProviderEgressLease>)
        })
    }
}

async fn load_egress_spaces_tx(
    tx: &mut BackendConn<'_>,
    primary: &HistoryScope,
    disclosure_space_ids: &BTreeSet<SpaceId>,
    ability_space_ids: &BTreeSet<SpaceId>,
    optional_shadow_instance: Option<&SpaceId>,
) -> Result<(DisclosureSpaces, AbilitySpaces), PortError> {
    let mut disclosure = BTreeMap::new();
    let mut abilities = BTreeMap::new();
    let primary_space_id = &primary.space_id;
    // Load and validate primary Space incarnation BEFORE checking lifecycle or
    // loading secondary Spaces so stale incarnations never act as a zero-taint
    // foreign Space lifecycle oracle.
    let primary_record = load_space_record(tx, primary_space_id).await?;
    primary_record.scope.check(primary)?;
    if primary_record.space.lifecycle != SpaceLifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    let primary_in_disclosure = disclosure_space_ids.contains(primary_space_id);
    let primary_in_abilities = ability_space_ids.contains(primary_space_id);
    match (primary_in_disclosure, primary_in_abilities) {
        (true, true) => {
            abilities.insert(primary_space_id.clone(), primary_record.clone());
            disclosure.insert(primary_space_id.clone(), primary_record);
        }
        (true, false) => {
            disclosure.insert(primary_space_id.clone(), primary_record);
        }
        (false, true) => {
            abilities.insert(primary_space_id.clone(), primary_record);
        }
        (false, false) => {}
    }

    let all_ids: BTreeSet<&SpaceId> = disclosure_space_ids
        .iter()
        .chain(ability_space_ids.iter())
        .filter(|id| *id != primary_space_id)
        .collect();
    for id in all_ids {
        let is_optional_shadow_inst = optional_shadow_instance == Some(id);
        let space = match load_space_record(tx, id).await {
            Ok(space) => space,
            Err(PortError::Domain(DomainError::ResourceNotFound)) if is_optional_shadow_inst => {
                continue;
            }
            Err(error) => return Err(error),
        };
        if space.space.lifecycle != SpaceLifecycle::Active {
            if is_optional_shadow_inst {
                continue;
            }
            return Err(DomainError::ResourceNotFound.into());
        }
        let in_disclosure = disclosure_space_ids.contains(id);
        let in_abilities = ability_space_ids.contains(id);
        if in_abilities
            && id != primary_space_id
            && space.space.kind != notarium_core::auth::SpaceKind::Instance
        {
            if is_optional_shadow_inst {
                continue;
            }
            return Err(DomainError::ResourceNotFound.into());
        }
        match (in_disclosure, in_abilities) {
            (true, true) => {
                abilities.insert(id.clone(), space.clone());
                disclosure.insert(id.clone(), space);
            }
            (true, false) => {
                disclosure.insert(id.clone(), space);
            }
            (false, true) => {
                abilities.insert(id.clone(), space);
            }
            (false, false) => {}
        }
    }
    Ok((DisclosureSpaces(disclosure), AbilitySpaces(abilities)))
}

#[allow(clippy::too_many_arguments)]
async fn verify_approved_abilities_tx(
    tx: &mut BackendConn<'_>,
    abilities_auth: &EngineAuthContext,
    primary_space_id: &SpaceId,
    ability_spaces: &AbilitySpaces,
    approved: &[notarium_core::ports::AbilityRef],
    shadow_check_mutes: Option<&BTreeSet<notarium_core::ports::AbilityIdentity>>,
    live_ancestry: &mut FolderAncestryCache,
) -> Result<(), PortError> {
    if approved.is_empty() {
        return Ok(());
    }
    let mut notes_by_space: BTreeMap<SpaceId, Vec<NoteId>> = BTreeMap::new();
    for item in approved {
        let notarium_core::ports::AbilityIdentity::Note { note } = &item.identity else {
            return Err(DomainError::ResourceNotFound.into());
        };
        notes_by_space
            .entry(note.space_id.clone())
            .or_default()
            .push(note.note_id.clone());
    }
    let mut preloaded_batches: BTreeMap<SpaceId, super::abilities::PreloadedAbilityNotes> =
        BTreeMap::new();
    let mut preloaded_heads: BTreeMap<
        SpaceId,
        BTreeMap<NoteId, crate::domain::common::BatchNoteHead>,
    > = BTreeMap::new();
    let mut remaining = notarium_core::document::MAX_BATCH_METADATA_BYTES;
    for (space_id, mut note_ids) in notes_by_space {
        let Some(record) = ability_spaces.get(&space_id) else {
            return Err(DomainError::ResourceNotFound.into());
        };
        if !abilities_auth.spaces().contains_key(&space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        note_ids.sort();
        note_ids.dedup();
        if shadow_check_mutes.is_some() {
            let batch = super::abilities::preload_ability_notes_batch_tx(
                tx,
                record,
                &note_ids,
                live_ancestry,
                &mut remaining,
            )
            .await?;
            if !batch.fenced.is_empty() {
                return Err(DomainError::ResourceNotFound.into());
            }
            preloaded_batches.insert(space_id, batch);
        } else {
            let fenced =
                crate::domain::common::load_purge_fenced_notes_batch_tx(tx, &space_id, &note_ids)
                    .await?;
            if !fenced.is_empty() {
                return Err(DomainError::ResourceNotFound.into());
            }
            let heads =
                crate::domain::common::load_note_heads_batch_tx(tx, &space_id, &note_ids).await?;
            let parents: Vec<FolderId> =
                heads.values().map(|h| h.parent_folder_id.clone()).collect();
            if !parents.is_empty() {
                live_ancestry
                    .preload_batch_tx(tx, &space_id, &parents)
                    .await?;
            }
            preloaded_heads.insert(space_id, heads);
        }
    }

    let mut summaries = Vec::with_capacity(if shadow_check_mutes.is_some() {
        approved.len()
    } else {
        0
    });
    for item in approved {
        let notarium_core::ports::AbilityIdentity::Note { note } = &item.identity else {
            return Err(DomainError::ResourceNotFound.into());
        };
        let record = ability_spaces
            .get(&note.space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        let (live_row, preloaded_meta) = if let Some(batch) = preloaded_batches.get(&note.space_id)
        {
            let head = batch
                .heads
                .get(&note.note_id)
                .ok_or(DomainError::ResourceNotFound)?;
            let meta = batch
                .revs
                .get(&head.head_rev_id)
                .filter(|rev| rev.entity_key == note.note_id.as_str())
                .map(|rev| Some(rev.raw_metadata.clone()));
            (head, meta)
        } else {
            let head = preloaded_heads
                .get(&note.space_id)
                .and_then(|map| map.get(&note.note_id))
                .ok_or(DomainError::ResourceNotFound)?;
            (head, None)
        };
        if live_row.lifecycle != Lifecycle::Active
            || live_row.doc_class != DocClass::Skill
            || live_row.head_rev_id != item.revision
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let (live_facts, ancestry) = live_ancestry
            .build_resource_facts_tx(
                tx,
                &record.space,
                &live_row.parent_folder_id,
                live_row.doc_class,
                live_row.memory_slot.as_ref(),
                Some(note.note_id.clone()),
                true,
            )
            .await?;
        super::abilities::check_ability_scope(&live_facts, &ancestry, Some(&item.scope))?;
        abilities_auth.can_view_resource(&live_facts)?;
        if shadow_check_mutes.is_some() {
            let summary = super::abilities::summary_from_note_tx(
                tx,
                abilities_auth,
                record,
                &note.note_id,
                &live_row.parent_folder_id,
                &live_row.slug,
                &live_row.head_rev_id,
                live_row.doc_class,
                live_row.lifecycle,
                live_row.content_digest,
                live_row.updated_seq,
                preloaded_meta,
                live_ancestry,
                false,
            )
            .await?
            .ok_or(DomainError::ResourceNotFound)?;
            summaries.push(summary);
        }
    }
    if let Some(mutes) = shadow_check_mutes {
        let project_root = abilities_auth
            .spaces()
            .get(primary_space_id)
            .and_then(|grant| grant.project_root.as_ref());
        if super::abilities::verify_schedule_shadowing_tx(
            tx,
            abilities_auth,
            primary_space_id,
            project_root,
            &ability_spaces.0,
            &summaries,
            approved,
            mutes,
            live_ancestry,
            &mut remaining,
        )
        .await?
        {
            return Err(DomainError::AccessDenied.into());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn snapshot(
    tx: &mut BackendConn<'_>,
    ctx: &AccountContext,
    abilities_auth: Option<&EngineAuthContext>,
    request: &ProviderEgressRequest,
    disclosure_space_ids: &BTreeSet<SpaceId>,
    ability_space_ids: &BTreeSet<SpaceId>,
    optional_shadow_instance: Option<&SpaceId>,
    projects_by_space: &BTreeMap<SpaceId, projects::ProjectSet>,
    boundary: &BoundaryTaint,
) -> Result<
    (
        Vec<ProviderCurrentContent>,
        Vec<notarium_core::auth::Space>,
        notarium_core::auth::PendingTaint,
    ),
    PortError,
> {
    let (disclosure_spaces, ability_spaces) = load_egress_spaces_tx(
        tx,
        &request.primary,
        disclosure_space_ids,
        ability_space_ids,
        optional_shadow_instance,
    )
    .await?;
    // Stage the cross-space boundary once for every active disclosure Space
    // (primary, origins, extra_spaces, project) before probing live entities.
    for record in disclosure_spaces.0.values() {
        boundary.stage(ctx.auth().check_space_boundary(&record.space)?);
    }

    let mut live_ancestry = FolderAncestryCache::default();
    if let (Some(auth), Some(pin)) = (abilities_auth, request.approved_abilities.as_ref()) {
        verify_approved_abilities_tx(
            tx,
            auth,
            &request.primary.space_id,
            &ability_spaces,
            &pin.abilities,
            pin.shadow_check_mutes.as_ref(),
            &mut live_ancestry,
        )
        .await?;
    }

    verify_disclosure_origins_tx(
        tx,
        ctx,
        disclosure_spaces,
        request,
        &mut live_ancestry,
        projects_by_space,
        boundary,
    )
    .await
}

async fn verify_disclosure_origins_tx(
    tx: &mut BackendConn<'_>,
    ctx: &AccountContext,
    disclosure_spaces: DisclosureSpaces,
    request: &ProviderEgressRequest,
    live_ancestry: &mut FolderAncestryCache,
    projects_by_space: &BTreeMap<SpaceId, projects::ProjectSet>,
    boundary: &BoundaryTaint,
) -> Result<
    (
        Vec<ProviderCurrentContent>,
        Vec<notarium_core::auth::Space>,
        notarium_core::auth::PendingTaint,
    ),
    PortError,
> {
    if let Some(project) = &request.project {
        let record = disclosure_spaces
            .get(&project.space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        let (_, row) = folder_metadata(tx, ctx.auth(), record, project.clone()).await?;
        if !row.is_project {
            return Err(DomainError::ResourceNotFound.into());
        }
    }

    let mut historical_ancestry = crate::domain::common::HistoricalFolderCache::default();

    if !request.project_folders.is_empty() {
        let project = request.project.as_ref().ok_or(DomainError::AccessDenied)?;
        let record = disclosure_spaces
            .get(&project.space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        let seeds: Vec<FolderId> = request.project_folders.iter().cloned().collect();
        live_ancestry
            .preload_batch_tx(tx, &project.space_id, &seeds)
            .await?;
        for folder in &request.project_folders {
            let facts = live_ancestry
                .load_ancestry_tx(tx, &project.space_id, folder, true)
                .await?;
            ctx.auth()
                .can_view_folder(&record.space, facts.project.as_ref())?;
            if facts.project.as_ref() != Some(&project.folder_id) {
                return Err(DomainError::AccessDenied.into());
            }
        }
    }

    // Pre-batch chat origins and note origins by space_id so acquire_egress runs
    // O(spaces) batched SQL queries instead of O(origins) or O(threads) queries.
    let mut chats_by_space: BTreeMap<
        SpaceId,
        BTreeMap<notarium_core::ids::ChatThreadId, Vec<notarium_core::ids::ThreadEntrySeq>>,
    > = BTreeMap::new();
    let mut notes_by_space: BTreeMap<SpaceId, (Vec<NoteId>, Vec<RevisionId>)> = BTreeMap::new();
    let mut origin_folders_by_space: BTreeMap<SpaceId, Vec<FolderId>> = BTreeMap::new();
    let mut ancestry_seeds_by_space: BTreeMap<SpaceId, Vec<FolderId>> = BTreeMap::new();
    for origin in &request.origins {
        match origin {
            ProviderOrigin::Chat {
                space,
                thread,
                entry,
                ..
            } => {
                chats_by_space
                    .entry(space.clone())
                    .or_default()
                    .entry(thread.clone())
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
                origin_folders_by_space
                    .entry(reference.space_id.clone())
                    .or_default()
                    .push(reference.folder_id.clone());
                ancestry_seeds_by_space
                    .entry(reference.space_id.clone())
                    .or_default()
                    .push(reference.folder_id.clone());
            }
            _ => {}
        }
    }

    let mut taint = notarium_core::auth::TaintScope::new(ctx.auth());
    let mut aggregate_anchor_bytes = 0usize;
    let mut preloaded_chats: BTreeMap<
        (
            SpaceId,
            notarium_core::ids::ChatThreadId,
            notarium_core::ids::ThreadEntrySeq,
        ),
        (ProviderCurrentContent, Option<DerivedChatEntryMeta>),
    > = BTreeMap::new();
    for (space_id, entries_by_thread) in chats_by_space {
        let record = disclosure_spaces
            .get(&space_id)
            .ok_or(DomainError::ResourceNotFound)?;
        let batch = crate::chats::load_current_chats_for_egress_space_batch_tx(
            tx,
            ctx.auth(),
            record,
            &entries_by_thread,
            &mut taint,
            boundary,
            &mut aggregate_anchor_bytes,
        )
        .await?;
        for ((thread_id, seq), pair) in batch {
            preloaded_chats.insert((space_id.clone(), thread_id, seq), pair);
        }
    }

    let mut preloaded_note_heads: BTreeMap<
        SpaceId,
        BTreeMap<NoteId, crate::domain::common::BatchNoteHead>,
    > = BTreeMap::new();
    let mut preloaded_note_revs: BTreeMap<SpaceId, BTreeMap<RevisionId, NoteRevisionFacts>> =
        BTreeMap::new();
    for (space_id, (mut note_ids, mut rev_ids)) in notes_by_space {
        let record = disclosure_spaces
            .get(&space_id)
            .ok_or(DomainError::ResourceNotFound)?;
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
            ancestry_seeds_by_space
                .entry(space_id.clone())
                .or_default()
                .push(head.parent_folder_id.clone());
        }
        let revs = crate::domain::common::load_note_revision_facts_batch_tx(
            tx,
            &space_id,
            &rev_ids,
            Some(record.scope.incarnation.as_bytes().as_slice()),
        )
        .await?;
        preloaded_note_heads.insert(space_id.clone(), heads);
        preloaded_note_revs.insert(space_id, revs);
    }

    // Preload full recursive ancestor chains BEFORE loading individual folder
    // head rows so depth > 1 ancestors never fall back to per-hop SQL lookups.
    for (space_id, seeds) in ancestry_seeds_by_space {
        live_ancestry
            .preload_batch_tx(tx, &space_id, &seeds)
            .await?;
    }
    let mut preloaded_folder_heads: BTreeMap<(SpaceId, FolderId), crate::runtime::FolderHeadRow> =
        BTreeMap::new();
    let mut folder_remaining = notarium_core::document::MAX_BATCH_METADATA_BYTES;
    for (space_id, mut folder_ids) in origin_folders_by_space {
        folder_ids.sort();
        folder_ids.dedup();
        let rows = crate::domain::common::load_folder_heads_batch_tx(
            tx,
            &space_id,
            &folder_ids,
            &mut folder_remaining,
        )
        .await?;
        for (fid, row) in rows {
            preloaded_folder_heads.insert((space_id.clone(), fid), row);
        }
    }

    let mut result = Vec::with_capacity(request.origins.len());
    let mut derived_entries: Vec<DerivedChatEntryMeta> = Vec::new();
    for origin in &request.origins {
        let record = disclosure_spaces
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
                    preloaded_note_heads.get(&reference.space_id),
                    preloaded_note_revs.get(&reference.space_id),
                    live_ancestry,
                    &mut historical_ancestry,
                    &mut taint,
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
                let (meta, item_taint, _) = folder_content_with_row(
                    tx,
                    ctx.auth(),
                    record,
                    reference.clone(),
                    row,
                    live_ancestry,
                )
                .await?;
                taint.stage(item_taint);
                meta.into_current()
            }
            ProviderOrigin::Space { .. } => {
                let (meta, item_taint) = space_content(ctx.auth(), record)?;
                taint.stage(item_taint);
                meta.into_current()
            }
            ProviderOrigin::SpaceProjects { .. } => {
                let found = projects_by_space
                    .get(&record.space.id)
                    .ok_or(DomainError::ResourceNotFound)?;
                let (meta, item_taint) =
                    space_projects_content(tx, ctx.auth(), record, found).await?;
                taint.stage(item_taint);
                meta.into_current()
            }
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
        &disclosure_spaces,
        &result,
        live_ancestry,
        &mut taint,
    )
    .await?;
    verify_derived_chat_redacted_ancestors_tx(tx, &derived_entries).await?;

    let verified_spaces = disclosure_spaces.into_verified_spaces();
    Ok((result, verified_spaces, taint.into_pending()))
}

async fn verify_chat_branch_egress_scopes_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    records: &DisclosureSpaces,
    current: &[ProviderCurrentContent],
    live_ancestry: &mut FolderAncestryCache,
    taint: &mut notarium_core::auth::TaintScope<'_>,
) -> Result<(), PortError> {
    use notarium_core::{
        auth::SpaceKind,
        classes::DocClass,
        ports::{
            FolderBucketEgressWitness, FolderEgressWitness, NoteBucketEgressWitness,
            NoteEgressWitness,
        },
    };
    const MAX_AGGREGATE_BRANCH_WITNESSES: usize =
        notarium_core::ports::BranchEgressScope::MAX_WITNESSES * 2;
    let mismatch = || PortError::from(DomainError::validation(ValidationReason::SourceMismatch));
    let mut seen_ptrs = BTreeSet::<usize>::new();
    let mut notes = BTreeSet::<&NoteEgressWitness>::new();
    let mut note_buckets = BTreeSet::<&NoteBucketEgressWitness>::new();
    let mut folders = BTreeSet::<&FolderEgressWitness>::new();
    let mut folder_buckets = BTreeSet::<&FolderBucketEgressWitness>::new();
    let mut space_wide = BTreeSet::<&SpaceId>::new();
    let mut skill_spaces = BTreeSet::<&SpaceId>::new();
    let mut any_system_ability = false;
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
            if !records.contains(&space_id) {
                return Err(mismatch());
            }
        }
        any_system_ability |= scope.system_ability;
        notes.extend(scope.notes.iter());
        note_buckets.extend(scope.note_buckets.iter());
        folders.extend(scope.folders.iter());
        folder_buckets.extend(scope.folder_buckets.iter());
        if notes.len() + note_buckets.len() + folders.len() + folder_buckets.len()
            > MAX_AGGREGATE_BRANCH_WITNESSES
        {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        space_wide.extend(scope.space_metadata.iter());
        space_wide.extend(scope.space_projects.iter());
        skill_spaces.extend(scope.skill_spaces.iter());
    }

    if any_system_ability && !auth.can_view_any_system_ability() {
        return Err(DomainError::ResourceNotFound.into());
    }

    for space_id in space_wide {
        let record = records.get(space_id).ok_or_else(mismatch)?;
        taint.stage(auth.check_space_wide_read(&record.space)?);
    }
    for space_id in skill_spaces {
        let record = records.get(space_id).ok_or_else(mismatch)?;
        if matches!(auth.kind(), notarium_core::auth::PrincipalKind::Keeper(_))
            || !auth
                .readable_classes_for_project(space_id, None)
                .contains(&DocClass::Skill)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        taint.stage(auth.check_space_wide_read(&record.space)?);
    }

    verify_exact_witnesses_live_tx(tx, auth, records, &notes, &folders, live_ancestry, taint)
        .await?;

    if !note_buckets.is_empty() || !folder_buckets.is_empty() {
        // Space services retain their own scope when the root becomes a project.
        // Check their watermark separately so that exemption never masks a change
        // to an ordinary note or folder in the same Space.
        let mut min_verified_by_space = BTreeMap::new();
        for bucket in &note_buckets {
            let record = records.get(&bucket.space_id).ok_or_else(mismatch)?;
            if bucket.verified_incarnation != record.scope.incarnation
                || record.last_seq < bucket.verified_at_seq
            {
                return Err(mismatch());
            }
            let exempt_root = bucket.all_space_service.then_some(&record.root_folder_id);
            min_verified_by_space
                .entry((&bucket.space_id, exempt_root))
                .and_modify(|seq: &mut SpaceSeq| *seq = (*seq).min(bucket.verified_at_seq))
                .or_insert(bucket.verified_at_seq);
        }
        for bucket in &folder_buckets {
            let record = records.get(&bucket.space_id).ok_or_else(mismatch)?;
            if bucket.verified_incarnation != record.scope.incarnation
                || record.last_seq < bucket.verified_at_seq
            {
                return Err(mismatch());
            }
            min_verified_by_space
                .entry((&bucket.space_id, None))
                .and_modify(|seq| *seq = (*seq).min(bucket.verified_at_seq))
                .or_insert(bucket.verified_at_seq);
        }
        for ((space_id, exempt_root), min_seq) in min_verified_by_space {
            if has_structural_egress_change_after_tx(tx, space_id, min_seq, exempt_root).await? {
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
        }
        for bucket in &folder_buckets {
            if let Some(proj) = &bucket.project {
                bucket_folders_by_space
                    .entry(&bucket.space_id)
                    .or_default()
                    .push(proj.clone());
            }
        }
        for (space_id, folder_ids) in bucket_folders_by_space {
            live_ancestry
                .preload_batch_tx(tx, space_id, &folder_ids)
                .await?;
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
        let (ancestor_folders, folder_write_locked) = if let Some(project) = &bucket.project {
            let ancestry = live_ancestry
                .load_ancestry_tx(tx, &bucket.space_id, project, true)
                .await?;
            if ancestry.project != bucket.project {
                return Err(mismatch());
            }
            (ancestry.ancestors, ancestry.write_locked)
        } else {
            // An unscoped witness is authorized by the Space grant, even when
            // the physical root also hosts a project.
            (Vec::new(), false)
        };
        let facts = notarium_core::auth::ResourceFacts {
            space: record.space.clone(),
            note: None,
            class: bucket.class,
            project: bucket.project.clone(),
            ancestor_folders,
            space_ability: false,
            folder_write_locked,
        };
        taint.stage(auth.check_read(&facts)?);
    }

    for bucket in folder_buckets {
        let record = records.get(&bucket.space_id).ok_or_else(mismatch)?;
        if let Some(project) = &bucket.project {
            let ancestry = live_ancestry
                .load_ancestry_tx(tx, &bucket.space_id, project, true)
                .await?;
            if ancestry.project != bucket.project {
                return Err(mismatch());
            }
            taint.stage(auth.check_folder_read(&record.space, Some(project))?);
        } else {
            taint.stage(auth.check_space_wide_read(&record.space)?);
        }
    }
    Ok(())
}

/// Placement and pre-read watermarks from one live witness verification.
pub(crate) struct WitnessVerification {
    pub watermarks: BTreeMap<SpaceId, (notarium_core::ids::HistoryIncarnation, SpaceSeq)>,
    pub note_bucket_services: BTreeMap<NoteBucketKey, bool>,
    pub taint: notarium_core::auth::PendingTaint,
}

/// Verify exact witnesses before collapsing or absorbing them, including the
/// actual placement of every note represented by a bucket.
pub(crate) async fn verify_witnesses_for_collapse_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    chat_space_id: &SpaceId,
    chat_space_seq: SpaceSeq,
    notes: &[notarium_core::ports::NoteEgressWitness],
    folders: &[notarium_core::ports::FolderEgressWitness],
    boundary: &BoundaryTaint,
) -> Result<WitnessVerification, PortError> {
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
        boundary.stage(auth.check_space_boundary(&record.space)?);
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
        watermarks.insert(space_id.clone(), (record.scope.incarnation, seq));
        records.insert(space_id, record);
    }

    let note_refs: BTreeSet<&notarium_core::ports::NoteEgressWitness> = notes.iter().collect();
    let folder_refs: BTreeSet<&notarium_core::ports::FolderEgressWitness> =
        folders.iter().collect();
    let mut taint = notarium_core::auth::TaintScope::new(auth);
    let mut live_ancestry = FolderAncestryCache::default();
    let disclosure = DisclosureSpaces(records);
    let note_bucket_services = verify_exact_witnesses_live_tx(
        tx,
        auth,
        &disclosure,
        &note_refs,
        &folder_refs,
        &mut live_ancestry,
        &mut taint,
    )
    .await?;
    Ok(WitnessVerification {
        watermarks,
        note_bucket_services,
        taint: taint.into_pending(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn verify_exact_witnesses_live_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    records: &DisclosureSpaces,
    notes: &BTreeSet<&notarium_core::ports::NoteEgressWitness>,
    folders: &BTreeSet<&notarium_core::ports::FolderEgressWitness>,
    live_ancestry: &mut FolderAncestryCache,
    taint: &mut notarium_core::auth::TaintScope<'_>,
) -> Result<BTreeMap<NoteBucketKey, bool>, PortError> {
    use notarium_core::classes::DocClass;
    let mismatch = || PortError::from(DomainError::validation(ValidationReason::SourceMismatch));

    let mut witness_notes_by_space: BTreeMap<&SpaceId, Vec<NoteId>> = BTreeMap::new();
    for witness in notes {
        witness_notes_by_space
            .entry(&witness.reference.space_id)
            .or_default()
            .push(witness.reference.note_id.clone());
    }
    let mut witness_heads: BTreeMap<(&SpaceId, NoteId), crate::domain::common::BatchNoteHead> =
        BTreeMap::new();
    let mut witness_folders_by_space: BTreeMap<&SpaceId, Vec<FolderId>> = BTreeMap::new();
    for (space_id, mut note_ids) in witness_notes_by_space {
        let _record = records.get(space_id).ok_or_else(mismatch)?;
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
    for (space_id, folder_ids) in witness_folders_by_space {
        live_ancestry
            .preload_batch_tx(tx, space_id, &folder_ids)
            .await?;
    }

    let mut note_facts_cache =
        BTreeMap::<&NoteRef, (notarium_core::auth::ResourceFacts, bool)>::new();
    let mut note_bucket_services = BTreeMap::<NoteBucketKey, bool>::new();
    for witness in notes {
        let record = records
            .get(&witness.reference.space_id)
            .ok_or_else(mismatch)?;
        let (live_facts, space_service) = if let Some(cached) =
            note_facts_cache.get(&witness.reference)
        {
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
            let (facts, placement) = live_ancestry
                .build_resource_facts_tx(
                    tx,
                    &record.space,
                    &live_row.parent_folder_id,
                    live_row.doc_class,
                    live_row.memory_slot.as_ref(),
                    Some(witness.reference.note_id.clone()),
                    true,
                )
                .await?;
            let read_taint = auth.check_read(&facts)?;
            if live_row.doc_class == DocClass::EncryptedNote {
                read_taint.discard();
                return Err(DomainError::validation(ValidationReason::ClassEgressForbidden).into());
            }
            if facts.class != witness.class || facts.project != witness.project {
                read_taint.discard();
                return Err(mismatch());
            }
            taint.stage(read_taint);
            note_facts_cache.insert(&witness.reference, (facts, placement.space_service));
            note_facts_cache
                .get(&witness.reference)
                .expect("inserted live facts")
        };
        if live_facts.class != witness.class || live_facts.project != witness.project {
            return Err(mismatch());
        }
        note_bucket_services
            .entry(witness.bucket_key())
            .and_modify(|all| *all &= *space_service)
            .or_insert(*space_service);
    }

    let mut folder_cache = BTreeMap::<&FolderRef, Option<FolderId>>::new();
    for witness in folders {
        let record = records
            .get(&witness.reference.space_id)
            .ok_or_else(mismatch)?;
        let live_project = if let Some(cached) = folder_cache.get(&witness.reference) {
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
            let folder_taint = auth.check_folder_read(&record.space, ancestry.project.as_ref())?;
            if ancestry.project != witness.project {
                folder_taint.discard();
                return Err(mismatch());
            }
            taint.stage(folder_taint);
            folder_cache.insert(&witness.reference, ancestry.project);
            folder_cache
                .get(&witness.reference)
                .expect("inserted folder ancestry")
        };
        if live_project != &witness.project {
            return Err(mismatch());
        }
    }
    Ok(note_bucket_services)
}

async fn has_structural_egress_change_after_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    verified_at_seq: SpaceSeq,
    exempt_root: Option<&FolderId>,
) -> Result<bool, PortError> {
    // Keep the partial-index predicate intact. Archiving changes discovery only.
    // The sole other exemption is marking the root for Space-level services.
    const SQL: &str = "SELECT CAST(1 AS BIGINT) FROM change_log AS c
        WHERE space_id = $1 AND space_seq > $2
          AND (
                (entity_type = 'note' AND op_kind IN ('move', 'trash', 'restore', 'purge'))
             OR (entity_type = 'folder' AND op_kind IN ('edit', 'move', 'rename', 'trash', 'restore', 'purge'))
          )
          AND NOT (
              entity_type = 'folder' AND op_kind = 'edit' AND EXISTS (
                  SELECT 1 FROM change_commands AS cmd
                  WHERE cmd.space_id = c.space_id AND cmd.history_incarnation = c.history_incarnation
                    AND cmd.command_id = c.command_id
                    AND (cmd.command_kind = 'set_project_archived'
                         OR (c.entity_id = $3 AND cmd.command_kind = 'mark_project'))
              )
          )
        LIMIT 1";
    let hit: Option<i64> = db!(
        read tx,
        sqlx::query_scalar(SQL),
        fetch_optional,
        space_id.as_str(),
        i64::try_from(verified_at_seq.get()).unwrap_or(i64::MAX),
        exempt_root.map(FolderId::as_str)
    )?;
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
    const REDACTED_PAGE_LIMIT: i64 = 256;
    const MAX_CHAIN_COLLAPSE_PASSES: usize = 16;
    const MAX_JUMP_CHECKS_PER_BATCH: usize = 256;

    struct DerivedChain<'a> {
        tip: &'a DerivedChatEntryMeta,
        members: Vec<&'a DerivedChatEntryMeta>,
        min_created: i64,
        max_entry_seq: notarium_core::ids::ThreadEntrySeq,
        max_branch_depth: i32,
    }

    impl<'a> DerivedChain<'a> {
        fn from_members(
            tip: &'a DerivedChatEntryMeta,
            members: Vec<&'a DerivedChatEntryMeta>,
        ) -> Self {
            let min_created = members
                .iter()
                .map(|e| e.created_space_seq)
                .min()
                .unwrap_or(i64::MAX);
            let max_entry_seq = members
                .iter()
                .map(|e| e.entry_seq)
                .max()
                .unwrap_or(tip.entry_seq);
            let max_branch_depth = members
                .iter()
                .map(|e| e.branch_depth)
                .max()
                .unwrap_or(tip.branch_depth);
            Self {
                tip,
                members,
                min_created,
                max_entry_seq,
                max_branch_depth,
            }
        }
    }

    async fn flush_redacted_ancestor_checks_tx(
        tx: &mut BackendConn<'_>,
        space_id: &SpaceId,
        thread_id: &notarium_core::ids::ChatThreadId,
        checks: &mut Vec<(
            notarium_core::ids::ChatThreadId,
            notarium_core::ids::ThreadEntrySeq,
            u32,
        )>,
        expected: &mut BTreeMap<
            (notarium_core::ids::ThreadEntrySeq, u32),
            BTreeSet<notarium_core::ids::ThreadEntrySeq>,
        >,
    ) -> Result<(), PortError> {
        if checks.is_empty() {
            return Ok(());
        }
        let jumped =
            crate::chats::jump_to_ancestors_at_depth_batch_tx(tx, space_id, checks).await?;
        for ((start_seq, depth_u32), forbidden_seqs) in std::mem::take(expected) {
            if let Some(landed) = jumped.get(&(thread_id.clone(), start_seq, depth_u32))
                && forbidden_seqs.contains(landed)
            {
                return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
            }
        }
        checks.clear();
        Ok(())
    }

    for ((space_id, thread_id), raw_entries) in by_thread {
        let mut by_seq: BTreeMap<notarium_core::ids::ThreadEntrySeq, &DerivedChatEntryMeta> =
            BTreeMap::new();
        for entry in raw_entries {
            by_seq
                .entry(entry.entry_seq)
                .and_modify(|existing| {
                    if entry.created_space_seq < existing.created_space_seq {
                        *existing = entry;
                    }
                })
                .or_insert(entry);
        }
        let mut entries: Vec<&DerivedChatEntryMeta> = by_seq.into_values().collect();
        entries.sort_by_key(|e| std::cmp::Reverse((e.branch_depth, e.entry_seq)));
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
        let mut chains: Option<Vec<DerivedChain<'_>>> = None;
        let mut cursor: Option<(i64, i64)> = None;

        loop {
            // Uses thread-leading partial index `idx_chat_entries_thread_redacted`
            // `(space_id, thread_id, redacted_at_seq, entry_seq) WHERE redacted_at_seq IS NOT NULL`
            // with bounded keyset pagination so worst-case memory and batched jump
            // CTE input stay bounded per chunk and return immediately on first hit.
            let redacted: Vec<(i64, i32, i64)> = match (&mut *tx, cursor) {
                (BackendConn::Sqlite(conn), None) => sqlx::query_as(
                    "SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
                     FROM chat_entries
                     WHERE space_id = ?1 AND thread_id = ?2
                       AND redacted_at_seq IS NOT NULL AND redacted_at_seq > ?3
                       AND entry_seq < ?4 AND branch_depth < ?5
                     ORDER BY redacted_at_seq ASC, entry_seq ASC
                     LIMIT ?6",
                )
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(min_created)
                .bind(max_entry_seq)
                .bind(max_branch_depth)
                .bind(REDACTED_PAGE_LIMIT)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    crate::codec::internal_not_committed("sqlite_egress_redacted", err.to_string())
                })?,
                (BackendConn::Sqlite(conn), Some((after_redacted_at, after_entry_seq))) => {
                    sqlx::query_as(
                        "SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
                         FROM chat_entries
                         WHERE space_id = ?1 AND thread_id = ?2
                           AND redacted_at_seq IS NOT NULL
                           AND (redacted_at_seq, entry_seq) > (?3, ?4)
                           AND entry_seq < ?5 AND branch_depth < ?6
                         ORDER BY redacted_at_seq ASC, entry_seq ASC
                         LIMIT ?7",
                    )
                    .bind(space_id.as_str())
                    .bind(thread_id.as_str())
                    .bind(after_redacted_at)
                    .bind(after_entry_seq)
                    .bind(max_entry_seq)
                    .bind(max_branch_depth)
                    .bind(REDACTED_PAGE_LIMIT)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|err| {
                        crate::codec::internal_not_committed(
                            "sqlite_egress_redacted_page",
                            err.to_string(),
                        )
                    })?
                }
                (BackendConn::Postgres(conn), None) => sqlx::query_as(
                    "SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
                     FROM chat_entries
                     WHERE space_id = $1 AND thread_id = $2
                       AND redacted_at_seq IS NOT NULL AND redacted_at_seq > $3
                       AND entry_seq < $4 AND branch_depth < $5
                     ORDER BY redacted_at_seq ASC, entry_seq ASC
                     LIMIT $6",
                )
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(min_created)
                .bind(max_entry_seq)
                .bind(max_branch_depth)
                .bind(REDACTED_PAGE_LIMIT)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| pg_read_error("pg_egress_redacted", err))?,
                (BackendConn::Postgres(conn), Some((after_redacted_at, after_entry_seq))) => {
                    sqlx::query_as(
                        "SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
                         FROM chat_entries
                         WHERE space_id = $1 AND thread_id = $2
                           AND redacted_at_seq IS NOT NULL
                           AND (redacted_at_seq, entry_seq) > ($3, $4)
                           AND entry_seq < $5 AND branch_depth < $6
                         ORDER BY redacted_at_seq ASC, entry_seq ASC
                         LIMIT $7",
                    )
                    .bind(space_id.as_str())
                    .bind(thread_id.as_str())
                    .bind(after_redacted_at)
                    .bind(after_entry_seq)
                    .bind(max_entry_seq)
                    .bind(max_branch_depth)
                    .bind(REDACTED_PAGE_LIMIT)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|err| pg_read_error("pg_egress_redacted_page", err))?
                }
            };
            if redacted.is_empty() {
                break;
            }
            let full_page = redacted.len() == REDACTED_PAGE_LIMIT as usize;
            let last_key = redacted
                .last()
                .map(|(entry_seq, _, redacted_at)| (*redacted_at, *entry_seq));

            let chains = match chains.as_ref() {
                Some(c) => c,
                None => {
                    let mut built: Vec<DerivedChain<'_>> = Vec::new();
                    let mut remaining = entries.clone();
                    for _ in 0..MAX_CHAIN_COLLAPSE_PASSES {
                        let Some(&tip) = remaining.first() else {
                            break;
                        };
                        if remaining.len() == 1 {
                            built.push(DerivedChain::from_members(tip, remaining));
                            remaining = Vec::new();
                            break;
                        }
                        let distinct_depths: BTreeSet<u32> = remaining[1..]
                            .iter()
                            .filter(|e| e.branch_depth >= 0 && e.branch_depth < tip.branch_depth)
                            .map(|e| e.branch_depth as u32)
                            .collect();
                        let mut resolved: BTreeMap<
                            (
                                notarium_core::ids::ChatThreadId,
                                notarium_core::ids::ThreadEntrySeq,
                                u32,
                            ),
                            notarium_core::ids::ThreadEntrySeq,
                        > = BTreeMap::new();
                        let depth_vec: Vec<u32> = distinct_depths.into_iter().collect();
                        for chunk in depth_vec.chunks(MAX_JUMP_CHECKS_PER_BATCH) {
                            let reqs: Vec<_> = chunk
                                .iter()
                                .map(|&d| (thread_id.clone(), tip.entry_seq, d))
                                .collect();
                            let part = crate::chats::jump_to_ancestors_at_depth_batch_tx(
                                tx, space_id, &reqs,
                            )
                            .await?;
                            resolved.extend(part);
                        }
                        let mut on_chain = Vec::new();
                        let mut off_chain = Vec::new();
                        for entry in remaining {
                            let is_ancestor = entry.entry_seq == tip.entry_seq
                                || (entry.branch_depth >= 0
                                    && entry.branch_depth < tip.branch_depth
                                    && resolved.get(&(
                                        thread_id.clone(),
                                        tip.entry_seq,
                                        entry.branch_depth as u32,
                                    )) == Some(&entry.entry_seq));
                            if is_ancestor {
                                on_chain.push(entry);
                            } else {
                                off_chain.push(entry);
                            }
                        }
                        built.push(DerivedChain::from_members(tip, on_chain));
                        remaining = off_chain;
                    }
                    for entry in remaining {
                        built.push(DerivedChain::from_members(entry, vec![entry]));
                    }
                    built.sort_by_key(|a| std::cmp::Reverse(a.max_branch_depth));
                    chains.insert(built)
                }
            };

            let mut redacted_by_depth: BTreeMap<
                i32,
                Vec<(notarium_core::ids::ThreadEntrySeq, i64)>,
            > = BTreeMap::new();
            for (r_seq_raw, r_depth, r_redacted_at) in redacted {
                if r_depth < 0 || r_seq_raw <= 0 {
                    continue;
                }
                let r_seq = notarium_core::ids::ThreadEntrySeq::new(r_seq_raw as u64)?;
                redacted_by_depth
                    .entry(r_depth)
                    .or_default()
                    .push((r_seq, r_redacted_at));
            }
            let mut checks: Vec<(
                notarium_core::ids::ChatThreadId,
                notarium_core::ids::ThreadEntrySeq,
                u32,
            )> = Vec::with_capacity(MAX_JUMP_CHECKS_PER_BATCH);
            let mut expected: BTreeMap<
                (notarium_core::ids::ThreadEntrySeq, u32),
                BTreeSet<notarium_core::ids::ThreadEntrySeq>,
            > = BTreeMap::new();
            let mut inspected: usize = 0;

            for (r_depth, r_entries) in redacted_by_depth {
                let depth_u32 = r_depth as u32;
                let min_r_seq = r_entries.iter().map(|(s, _)| *s).min().expect("non-empty");
                let max_r_redacted_at = r_entries.iter().map(|(_, t)| *t).max().expect("non-empty");
                for chain in chains {
                    if chain.max_branch_depth <= r_depth {
                        break;
                    }
                    inspected += 1;
                    if inspected >= 4096 {
                        inspected = 0;
                        tokio::task::yield_now().await;
                    }
                    if min_r_seq >= chain.max_entry_seq || max_r_redacted_at <= chain.min_created {
                        continue;
                    }
                    let mut forbidden: BTreeSet<notarium_core::ids::ThreadEntrySeq> =
                        BTreeSet::new();
                    for &(r_seq, r_redacted_at) in &r_entries {
                        if r_seq >= chain.max_entry_seq || r_redacted_at <= chain.min_created {
                            continue;
                        }
                        if chain.members.iter().any(|derived| {
                            r_seq < derived.entry_seq
                                && r_redacted_at > derived.created_space_seq
                                && r_depth < derived.branch_depth
                        }) {
                            forbidden.insert(r_seq);
                        }
                    }
                    if !forbidden.is_empty() {
                        checks.push((thread_id.clone(), chain.tip.entry_seq, depth_u32));
                        expected.insert((chain.tip.entry_seq, depth_u32), forbidden);
                        if checks.len() >= MAX_JUMP_CHECKS_PER_BATCH {
                            flush_redacted_ancestor_checks_tx(
                                tx,
                                space_id,
                                thread_id,
                                &mut checks,
                                &mut expected,
                            )
                            .await?;
                        }
                    }
                }
            }
            flush_redacted_ancestor_checks_tx(tx, space_id, thread_id, &mut checks, &mut expected)
                .await?;
            if !full_page {
                break;
            }
            cursor = last_key;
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
    heads: Option<&BTreeMap<NoteId, crate::domain::common::BatchNoteHead>>,
    revs: Option<&BTreeMap<RevisionId, NoteRevisionFacts>>,
    live_ancestry: &mut FolderAncestryCache,
    historical_ancestry: &mut crate::domain::common::HistoricalFolderCache,
    taint: &mut notarium_core::auth::TaintScope<'_>,
) -> Result<ProviderCurrentContent, PortError> {
    if !auth.spaces().contains_key(&reference.space_id) || reference.space_id != space.space.id {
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
            live_row.memory_slot.as_ref(),
            Some(reference.note_id.clone()),
            true,
        )
        .await?;
    auth.can_view_resource(&live_facts)?;
    let rev_row = revs
        .and_then(|map| map.get(revision))
        .ok_or(DomainError::ResourceNotFound)?;
    if rev_row.entity_key != reference.note_id.as_str() {
        return Err(DomainError::ResourceNotFound.into());
    }
    let Some(snapshot) = rev_row.snapshot()? else {
        return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
    };
    let digest = snapshot
        .content_digest
        .ok_or(DomainError::ResourceNotFound)?;
    // Structural writes change live placement without minting new note revisions.
    // Only earlier revisions need a second check against their original tree.
    let metadata = if revision == &live_row.head_rev_id {
        if snapshot.parent_folder_id != live_row.parent_folder_id
            || snapshot.doc_class != live_row.doc_class
            || snapshot.lifecycle != live_row.lifecycle
            || snapshot.memory_slot != live_row.memory_slot
            || snapshot.content_digest != live_row.content_digest
        {
            return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
        }
        ClassifiedMetadata::from_canonical(
            reference.clone(),
            revision.clone(),
            live_facts,
            live_row.lifecycle,
            digest,
        )?
    } else {
        let visibility = i64_to_space_seq(rev_row.visibility_seq)?;
        let (recorded, _) = historical_ancestry
            .build_resource_facts_at_cut_tx(
                tx,
                &space.scope,
                &space.space,
                visibility,
                live_ancestry,
                &snapshot.parent_folder_id,
                snapshot.doc_class,
                snapshot.memory_slot.as_ref(),
                Some(reference.note_id.clone()),
                true,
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
        metadata
    };
    let (_, note_taint) = ClassEgressFence::search_metadata_staged(metadata.clone(), auth)?;
    taint.stage(note_taint);
    Ok(ProviderCurrentContent::Note(metadata))
}

pub(super) async fn metadata(
    store: &CanonicalStore,
    ctx: AccountContext,
    source: CatalogDisclosure,
) -> Result<CanonicalMetadataContent, PortError> {
    let boundary = BoundaryTaint::new();
    let mut budget = ctx.budget.clone();
    let projects = if let CatalogDisclosure::SpaceProjects(scope) = &source {
        if !ctx.auth().spaces().contains_key(&scope.space_id) {
            return Err(DomainError::ResourceNotFound.into());
        }
        let deadline = crate::domain::common::CommandDeadline::start(&budget, "space_projects");
        let found = projects::collect(
            store,
            ctx.clone(),
            scope.space_id.clone(),
            projects::Selection::Active {
                limit: MAX_SPACE_PROJECTS_DISCLOSURE,
                primary: scope.clone(),
                history: scope.clone(),
                boundary: boundary.clone(),
            },
            deadline,
        )
        .await;
        let found = match found {
            Ok(found) => found,
            Err(error) => return boundary.finish_err(ctx.auth(), error),
        };
        budget.remaining = deadline.remaining(&budget)?;
        Some(found)
    } else {
        None
    };
    let auth = ctx.auth().clone();
    let read = store
        .with_read_tx_budget(Some(&budget), move |tx| {
            Box::pin(async move {
                match source {
                    CatalogDisclosure::Folder(reference) => {
                        if !auth.spaces().contains_key(&reference.space_id) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let space = load_space_record(tx, &reference.space_id).await?;
                        if space.space.lifecycle != SpaceLifecycle::Active {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let boundary = auth.check_space_boundary(&space.space)?;
                        let mut ancestry = FolderAncestryCache::default();
                        let inner =
                            folder_content(tx, &auth, &space, reference, &mut ancestry).await;
                        Ok((inner, boundary))
                    }
                    CatalogDisclosure::Space(scope) => {
                        if !auth.spaces().contains_key(&scope.space_id) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let space = load_space_record(tx, &scope.space_id).await?;
                        space.scope.check(&scope)?;
                        if space.space.lifecycle != SpaceLifecycle::Active {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let boundary = auth.check_space_boundary(&space.space)?;
                        let inner = space_content(&auth, &space);
                        Ok((inner, boundary))
                    }
                    CatalogDisclosure::SpaceProjects(scope) => {
                        let found = projects.ok_or(DomainError::ResourceNotFound)?;
                        let space = load_space_record(tx, &scope.space_id).await?;
                        space.scope.check(&scope)?;
                        if space.space.lifecycle != SpaceLifecycle::Active {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let boundary = auth.check_space_boundary(&space.space)?;
                        let inner = space_projects_content(tx, &auth, &space, &found).await;
                        Ok((inner, boundary))
                    }
                }
            })
        })
        .await;
    let (result, observed) = match read {
        Ok(result) => result,
        Err(error) => return boundary.finish_err(ctx.auth(), error),
    };
    boundary.stage(observed);
    boundary.finish(
        ctx.auth(),
        result.map(|(content, item_taint)| {
            boundary.stage(item_taint);
            content
        }),
    )
}

pub(super) async fn folder_disclosures(
    store: &CanonicalStore,
    ctx: AccountContext,
    folders: Vec<FolderRef>,
    limit: usize,
) -> Result<Vec<CanonicalMetadataContent>, PortError> {
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    let budget = ctx.budget.clone();
    let auth = ctx.auth().clone();
    let (tx_result, mut boundary) = store
        .with_read_tx_budget(Some(&budget), move |tx| {
            Box::pin(async move {
                let mut spaces = std::collections::BTreeMap::<SpaceId, SpaceRecord>::new();
                let mut by_space = std::collections::BTreeMap::<SpaceId, Vec<FolderId>>::new();
                for reference in &folders {
                    if auth.spaces().contains_key(&reference.space_id) {
                        by_space
                            .entry(reference.space_id.clone())
                            .or_default()
                            .push(reference.folder_id.clone());
                    }
                }
                let mut ancestry = FolderAncestryCache::default();
                let mut preloaded =
                    BTreeMap::<(SpaceId, FolderId), crate::runtime::FolderHeadRow>::new();
                let mut boundary = notarium_core::auth::PendingTaint::CLEAN;
                let mut input_remaining = limit;
                for (space_id, mut folder_ids) in by_space {
                    let record = match load_space_record(tx, &space_id).await {
                        Ok(record) => record,
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                        Err(error) => return Err(error),
                    };
                    if record.space.lifecycle != SpaceLifecycle::Active {
                        continue;
                    }
                    let Ok(space_boundary) = auth.check_space_boundary(&record.space) else {
                        continue;
                    };
                    boundary.merge(space_boundary);
                    spaces.insert(space_id.clone(), record);
                    folder_ids.sort();
                    folder_ids.dedup();
                    // Preload full recursive ancestor chains BEFORE loading leaf rows
                    // so `folder_content_with_row` never falls back to per-hop SQL queries.
                    ancestry
                        .preload_batch_tx(tx, &space_id, &folder_ids)
                        .await?;
                    let rows = match crate::domain::common::load_folder_heads_batch_tx(
                        tx,
                        &space_id,
                        &folder_ids,
                        &mut input_remaining,
                    )
                    .await
                    {
                        Ok(rows) => rows,
                        Err(err) => return Ok((Err(err), boundary)),
                    };
                    for (fid, row) in rows {
                        preloaded.insert((space_id.clone(), fid), row);
                    }
                }
                let inner: Result<
                    (
                        Vec<CanonicalMetadataContent>,
                        notarium_core::auth::PendingTaint,
                    ),
                    PortError,
                > = async {
                    let mut taint = notarium_core::auth::TaintScope::new(&auth);
                    let mut output_remaining = limit;
                    let mut out = Vec::with_capacity(folders.len());
                    for reference in folders {
                        let Some(space) = spaces.get(&reference.space_id) else {
                            continue;
                        };
                        let Some(row) = preloaded
                            .get(&(reference.space_id.clone(), reference.folder_id.clone()))
                        else {
                            continue;
                        };
                        match folder_content_with_row(
                            tx,
                            &auth,
                            space,
                            reference,
                            row,
                            &mut ancestry,
                        )
                        .await
                        {
                            Ok((proof, item_taint, bytes)) => {
                                taint.stage(item_taint);
                                notarium_core::document::charge_metadata(
                                    &mut output_remaining,
                                    bytes,
                                )?;
                                out.push(proof);
                            }
                            Err(PortError::Domain(
                                DomainError::ResourceNotFound | DomainError::AccessDenied,
                            )) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    Ok((out, taint.into_pending()))
                }
                .await;
                Ok((inner, boundary))
            })
        })
        .await?;
    match tx_result {
        Ok((out, item_taint)) => {
            boundary.merge(item_taint);
            boundary.commit(ctx.auth());
            Ok(out)
        }
        Err(err) => boundary.finish_boundary(ctx.auth(), Err(err)),
    }
}

async fn folder_content(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: FolderRef,
    ancestry_cache: &mut FolderAncestryCache,
) -> Result<(CanonicalMetadataContent, notarium_core::auth::PendingTaint), PortError> {
    if reference.space_id != space.space.id {
        return Err(DomainError::ResourceNotFound.into());
    }
    let row = load_folder_head_row(tx, &reference.space_id, &reference.folder_id).await?;
    ancestry_cache.insert_preloaded_row(space.space.id.clone(), &row);
    if let Some(parent) = &row.parent_folder_id {
        ancestry_cache
            .preload_batch_tx(tx, &reference.space_id, std::slice::from_ref(parent))
            .await?;
    }
    folder_content_with_row(tx, auth, space, reference, &row, ancestry_cache)
        .await
        .map(|(meta, taint, _)| (meta, taint))
}

async fn folder_content_with_row(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    reference: FolderRef,
    row: &crate::runtime::FolderHeadRow,
    ancestry_cache: &mut FolderAncestryCache,
) -> Result<
    (
        CanonicalMetadataContent,
        notarium_core::auth::PendingTaint,
        usize,
    ),
    PortError,
> {
    if reference.space_id != space.space.id {
        return Err(DomainError::ResourceNotFound.into());
    }
    let mut ancestry = ancestry_cache
        .load_ancestry_tx(tx, &reference.space_id, &reference.folder_id, true)
        .await?;
    let folder_taint = auth.check_folder_read(&space.space, ancestry.project.as_ref())?;
    let name = if row.is_root && row.is_project {
        row.root_project_display_name
            .as_deref()
            .unwrap_or(&space.slug)
    } else {
        &row.display_name
    };
    let mut proof = serde_json::json!({
        "id": reference.folder_id,
        "name": name,
        "isRoot": row.is_root,
        "path": ancestry.folder_path,
        "parent": row.parent_folder_id,
        "project": ancestry.project,
        "projectSlug": row.project_slug,
        "projectArchived": row.project_archived,
        "spaceSlug": space.slug,
    });
    // The owner and the provider may have different grants. Bind the origin
    // to the canonical path, then clip only what this recipient can see.
    let mut text = proof.to_string();
    let digest = ContentDigest::from_bytes(*blake3::hash(text.as_bytes()).as_bytes());
    let visible = auth.visible_ancestor_count(&reference.space_id, &ancestry.ancestors)?;
    if visible < ancestry.ancestors.len() {
        proof["path"] = auth
            .visible_folder_path(
                &reference.space_id,
                &ancestry.ancestors,
                &ancestry.folder_path,
            )?
            .into();
        if visible == 1 {
            proof["parent"] = serde_json::Value::Null;
        }
        text = proof.to_string();
        ancestry.ancestors.truncate(visible);
        ancestry.ancestor_revisions.truncate(visible);
    }
    let current = ProviderCurrentContent::Folder {
        history: space.scope.clone(),
        reference,
        revision: row.head_rev_id.clone(),
        digest,
        space: space.space.clone(),
        lifecycle: row.lifecycle,
        project: ancestry.project,
        ancestor_folders: ancestry.ancestors,
        ancestor_revisions: ancestry.ancestor_revisions,
    };
    let bytes = text.len();
    let meta = match CanonicalMetadataContent::from_canonical(current, text) {
        Ok(meta) => meta,
        Err(err) => {
            folder_taint.discard();
            return Err(err.into());
        }
    };
    Ok((meta, folder_taint, bytes))
}

fn space_content(
    auth: &EngineAuthContext,
    space: &SpaceRecord,
) -> Result<(CanonicalMetadataContent, notarium_core::auth::PendingTaint), PortError> {
    let space_taint = auth.check_space_wide_read(&space.space)?;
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
    };
    let meta = match CanonicalMetadataContent::from_canonical(current, text) {
        Ok(meta) => meta,
        Err(err) => {
            space_taint.discard();
            return Err(err.into());
        }
    };
    Ok((meta, space_taint))
}

const MAX_SPACE_PROJECTS_DISCLOSURE: usize = 4096;

async fn space_projects_content(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    found: &projects::ProjectSet,
) -> Result<(CanonicalMetadataContent, notarium_core::auth::PendingTaint), PortError> {
    let space_taint = auth.check_space_wide_read(&space.space)?;
    let encoded = projects::active_headers(tx, space, MAX_SPACE_PROJECTS_DISCLOSURE, found)
        .await
        .and_then(|rows| build_project_disclosure(&space.space, &space.slug, rows));
    let meta = encoded.and_then(|(text, digest)| {
        let current = ProviderCurrentContent::SpaceProjects {
            history: space.scope.clone(),
            digest,
            space: space.space.clone(),
        };
        CanonicalMetadataContent::from_canonical(current, text).map_err(Into::into)
    });
    match meta {
        Ok(meta) => Ok((meta, space_taint)),
        Err(err) => {
            space_taint.discard();
            Err(err)
        }
    }
}

fn build_project_disclosure(
    space: &Space,
    slug: &str,
    rows: Vec<projects::ProjectHeader>,
) -> Result<(String, ContentDigest), PortError> {
    use notarium_core::document::{MAX_BATCH_METADATA_BYTES, charge_metadata};
    let mut proof = serde_json::json!({
        "id": space.id,
        "slug": slug,
        "kind": space.kind,
        "projects": [],
    });
    let mut encoded_remaining = MAX_BATCH_METADATA_BYTES;
    charge_metadata(&mut encoded_remaining, proof.to_string().len())?;
    let mut projects_json = Vec::with_capacity(rows.len());
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium.egress.space-projects.v1\0");
    let kind_str = match space.kind {
        notarium_core::auth::SpaceKind::Personal => "personal",
        notarium_core::auth::SpaceKind::Shared => "shared",
        notarium_core::auth::SpaceKind::Instance => "instance",
    };
    for header in [space.id.as_str(), slug, kind_str] {
        hasher.update(&(header.len() as u64).to_le_bytes());
        hasher.update(header.as_bytes());
    }
    hasher.update(&(rows.len() as u64).to_le_bytes());
    for row in rows {
        let name = projects::project_name(
            row.is_root,
            row.root_project_display_name.as_deref(),
            slug,
            &row.display_name,
        );
        let id = FolderId::parse(&row.folder_id)?;
        let revision = RevisionId::parse(&row.head_rev_id)?;
        hasher.update(&[u8::from(row.is_root), 0]);
        for field in [
            id.as_str(),
            revision.as_str(),
            name,
            row.project_slug.as_str(),
        ] {
            hasher.update(&(field.len() as u64).to_le_bytes());
            hasher.update(field.as_bytes());
        }
        let project = serde_json::json!({
            "folderId": id,
            "projectSlug": row.project_slug,
            "name": name,
            "isRoot": row.is_root,
            "projectArchived": false,
        });
        let separator = usize::from(!projects_json.is_empty());
        charge_metadata(
            &mut encoded_remaining,
            project.to_string().len() + separator,
        )?;
        projects_json.push(project);
    }
    proof["projects"] = serde_json::Value::Array(projects_json);
    let text = proof.to_string();
    let digest = ContentDigest::from_bytes(*hasher.finalize().as_bytes());
    Ok((text, digest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
    use notarium_core::{
        auth::SpaceKind,
        epoch::DataRoot,
        ids::{FolderId, HistoryIncarnation, InstallationId, LeaseEpoch, PrincipalId, SpaceSeq},
    };
    use std::time::Duration;

    #[test]
    fn space_projects_budget_counts_json_escaping() {
        let space = Space {
            id: SpaceId::from_bytes([1; 16]),
            kind: SpaceKind::Personal,
            lifecycle: SpaceLifecycle::Active,
        };
        // Raw names total 24 MiB. Each control byte uses six bytes in JSON.
        // Test the production encoder independently of the SQLite read deadline.
        let rows = (1..=8)
            .map(|id| projects::ProjectHeader {
                folder_id: FolderId::from_bytes([id; 16]).to_string(),
                head_rev_id: RevisionId::from_bytes([id; 16]).to_string(),
                display_name: "\u{1}".repeat(3 * 1024 * 1024),
                root_project_display_name: None,
                project_slug: format!("project-{id}"),
                is_root: false,
            })
            .collect();
        assert!(matches!(
            build_project_disclosure(&space, "projects", rows),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
    }

    #[tokio::test]
    async fn sqlite_disclosure_snapshot_error_reclassifies_interrupt_and_records_wal_timeout() {
        let id = crate::codec::csprng_16().unwrap();
        let path = std::env::temp_dir().join(format!("notarium-egress-err-{}", hex::encode(id)));
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes(id),
            DataRoot::new(&path),
        ))
        .await
        .unwrap();

        let space_id = SpaceId::from_bytes([0xE1; 16]);
        let incarnation = HistoryIncarnation::from_bytes([0xE2; 16]);
        store
            .create_space(CreateSpaceSpec {
                space_id: space_id.clone(),
                incarnation,
                root_folder_id: FolderId::from_bytes([0xE3; 16]),
                slug: "egress-timeout".to_owned(),
                kind: SpaceKind::Personal,
                owner: PrincipalId::from_bytes([0xE4; 16]),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();

        let wal = store.inner.wal_coord.get().expect("sqlite wal_coord");
        let spaces = BTreeSet::from([space_id.clone()]);

        // 1. Simulated SQLITE_INTERRUPT (`PortError::Internal`) after `snapshot_deadline`
        //    must reclassify to `DeadlineExceeded`, abort-drop without stalling, and
        //    increment WAL `timed_out_reads` telemetry.
        let before_timeouts = wal.telemetry().timed_out_reads;
        let budget = CallBudget {
            request: RequestId::from_bytes([0xE5; 16]),
            remaining: Duration::from_millis(15),
            cancellation: Cancellation::default(),
        };
        let cancel = Cancellation::default();
        let guard = store
            .pin_disclosure(&budget, &spaces, &cancel, PgDisclosureMode::ShortSnapshot)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        let err = guard
            .finish_snapshot_error(
                internal_not_committed("simulated_sqlite_interrupt", "interrupted"),
                &budget.cancellation,
            )
            .await;
        assert!(
            matches!(err, PortError::DeadlineExceeded(_)),
            "expected DeadlineExceeded on post-deadline SQLITE_INTERRUPT, got {err:?}"
        );
        // Wait briefly for detached storage_executor cleanup to complete and record telemetry.
        tokio::time::timeout(Duration::from_secs(2), async {
            while wal.telemetry().timed_out_reads <= before_timeouts {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("detached snapshot abort must record WAL timed_out_reads telemetry");

        // 2. Cancellation reclassifies `Internal` to `Cancelled` and releases the WAL slot cleanly.
        let before_cancels = wal.telemetry().cancelled_or_dropped_reads;
        let budget2 = CallBudget {
            request: RequestId::from_bytes([0xE6; 16]),
            remaining: Duration::from_secs(5),
            cancellation: Cancellation::default(),
        };
        let cancel2 = Cancellation::default();
        let guard2 = store
            .pin_disclosure(&budget2, &spaces, &cancel2, PgDisclosureMode::ShortSnapshot)
            .await
            .unwrap();
        cancel2.cancel();
        let err2 = guard2
            .finish_snapshot_error(
                internal_not_committed("simulated_sqlite_interrupt", "interrupted"),
                &budget2.cancellation,
            )
            .await;
        assert!(
            matches!(err2, PortError::Cancelled(_)),
            "expected Cancelled on cancelled SQLITE_INTERRUPT, got {err2:?}"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while wal.telemetry().cancelled_or_dropped_reads <= before_cancels {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("detached snapshot cancel must record WAL cancelled_or_dropped_reads telemetry");

        // 3. Subsequent disclosure pin succeeds cleanly (no leaked WAL reader slot).
        let budget3 = CallBudget {
            request: RequestId::from_bytes([0xE7; 16]),
            remaining: Duration::from_secs(5),
            cancellation: Cancellation::default(),
        };
        let cancel3 = Cancellation::default();
        let guard3 = store
            .pin_disclosure(&budget3, &spaces, &cancel3, PgDisclosureMode::ShortSnapshot)
            .await
            .unwrap();
        guard3.release_clean().await;

        runtime.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&path);
    }

    #[tokio::test]
    async fn folder_disclosure_budget_counts_duplicate_proofs() {
        let id = crate::codec::csprng_16().unwrap();
        let path = std::env::temp_dir().join(format!("notarium-folder-budget-{}", hex::encode(id)));
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes(id),
            DataRoot::new(&path),
        ))
        .await
        .unwrap();
        let space_id = SpaceId::from_bytes(id);
        let owner = PrincipalId::from_bytes(id);
        let folder = FolderRef {
            space_id: space_id.clone(),
            folder_id: FolderId::from_bytes(id),
        };
        store
            .create_space(CreateSpaceSpec {
                space_id: space_id.clone(),
                incarnation: HistoryIncarnation::from_bytes(id),
                root_folder_id: folder.folder_id.clone(),
                slug: "folder-budget".to_owned(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner,
            GrantId::from_bytes(id),
            BTreeMap::from([(
                space_id,
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            )]),
            false,
        ));
        let ctx = AccountContext::new(
            auth,
            CallBudget {
                request: RequestId::from_bytes(id),
                remaining: Duration::from_secs(5),
                cancellation: Cancellation::default(),
            },
        );
        let proof = store
            .disclosure(ctx.clone(), CatalogDisclosure::Folder(folder.clone()))
            .await
            .unwrap();
        let size = ClassEgressFence::mcp_metadata(&proof, ctx.auth())
            .unwrap()
            .len();
        let refs = vec![folder; 2];
        let exact = folder_disclosures(&store, ctx.clone(), refs.clone(), 2 * size)
            .await
            .unwrap();
        assert_eq!(exact.len(), 2);
        let overflow = folder_disclosures(&store, ctx, refs, 2 * size - 1).await;
        assert!(matches!(overflow,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
        runtime.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&path);
    }
}
