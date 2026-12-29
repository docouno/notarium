//! Canonical import plan and writer fence. Operational storage owns the bytes.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use notarium_core::{
    DomainError,
    auth::BranchTaint,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ArtifactId, ContentDigest, FolderId, InstallationId, JobId, LeaseEpoch, NoteId},
    model::{HistoryScope, PathTarget},
    ports::{
        ArchiveRevocationLease, CallBudget, Committed, ContentJob, ContentJobKind, CreateNote,
        Mutation, RevocationLease, SpaceContext,
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    BlobBackendConfig, CanonicalStore, ClaimedContentJob,
    blobs::{BlobCodecTag, lock_and_check_space_tx},
    codec::{
        MAX_MSGPACK_DECODE_BYTES, decode_msgpack_bounded, doc_class_from_db,
        encode_msgpack_bounded, internal_not_committed, normalize_slug_key,
    },
    domain::{
        common::{
            ActiveNoteSiblingInfo, CommandDeadline, CurrentSpaceSchema, FolderAncestryFacts,
            StoredCommittedNoteRevV1, build_resource_facts_tx,
            check_folder_portable_note_collision_tx, check_note_portable_folder_collision_tx,
            decode_memory_slot, load_current_space_schema_tx,
        },
        notes::{
            analyze_and_prepare_carrier_async, build_create_note_intent, preflight_import_note,
            validate_import_note,
        },
    },
    runtime::{IMPORT_BLOCKING, load_space_record},
    sql_exec::BackendConn,
};

use super::require_active_job_lease_tx;

const IMPORT_BATCH_LIMIT: usize = 200;
const IMPORT_BATCH_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ArchiveObjectKind {
    Source,
    ImportPlan,
    Export,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSegment {
    pub digest: ContentDigest,
    pub bytes: u32,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub version: Option<String>,
}

/// No physical object key or path comes from a user or a restored database.
/// Storage derives it from the trusted namespace and these typed identities.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveObject {
    pub installation: InstallationId,
    pub namespace: ContentDigest,
    pub scope: HistoryScope,
    pub id: ArtifactId,
    pub kind: ArchiveObjectKind,
    pub digest: ContentDigest,
    pub bytes: u64,
    pub segments: Vec<ArchiveSegment>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedImportPlan {
    pub source: ArtifactId,
    pub source_digest: ContentDigest,
    pub object: ArchiveObject,
    pub entries: u64,
}

#[derive(Clone, Debug)]
pub struct ImportProgress {
    pub plan: Option<PinnedImportPlan>,
    pub applied: u64,
}

/// Use the same reserved paths when building a plan and when applying it.
pub fn import_folder_key(slug: &str, root_child: bool) -> Result<String, PortError> {
    notarium_syntax::ability::validate_project_display_name(slug)?;
    let key = normalize_slug_key(slug)?;
    if notarium_syntax::ability::is_reserved_path_component(&key, root_child) {
        return Err(invalid(ValidationReason::UnsupportedArchiveEntry));
    }
    Ok(key)
}

/// An expected rooted path, including the immutable IDs of each ancestor.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ImportParent {
    pub root: FolderId,
    pub ancestors: Vec<(String, FolderId)>,
}

/// One planned archive path checked in a batched preflight lookup.
#[derive(Clone, Debug)]
pub struct ImportPathCheck {
    pub parent: ImportParent,
    pub slug: String,
    pub class: Option<DocClass>,
}

impl ImportParent {
    pub fn folder(&self) -> &FolderId {
        self.ancestors.last().map_or(&self.root, |(_, id)| id)
    }
}

#[derive(Debug)]
pub struct PlannedImportNote {
    pub ordinal: u64,
    pub parent: ImportParent,
    pub note: CreateNote,
}

/// Validates the final carrier under the Space schema observed before plan publication.
pub struct ImportPreflight {
    schema: Option<CurrentSpaceSchema>,
    codec: BlobCodecTag,
    staged_byte_limit: u64,
}

impl ImportPreflight {
    pub fn validate_note(&self, note: &CreateNote, parent: &ImportParent) -> Result<(), PortError> {
        preflight_import_note(
            note,
            parent.folder(),
            parent.ancestors.is_empty(),
            self.schema.as_ref(),
            self.codec,
            self.staged_byte_limit,
        )
    }
}

#[derive(Clone, Debug)]
pub struct PlannedImportFolder {
    pub ordinal: u64,
    pub parent: ImportParent,
    pub id: FolderId,
    pub slug: String,
    pub reuse: bool,
}

/// Keep the Control registration alive through writer settlement, including
/// admitted work whose caller stopped waiting.
#[derive(Clone)]
pub struct ArchiveCommitAuthority(Arc<dyn ArchiveRevocationLease>);

impl ArchiveCommitAuthority {
    pub fn new(lease: Box<dyn ArchiveRevocationLease>) -> Self {
        Self(Arc::from(lease))
    }

    pub fn check(&self) -> Result<(), PortError> {
        self.0.check()
    }

    async fn revalidate(&self, tx: &mut BackendConn<'_>) -> Result<(), PortError> {
        if tx.is_postgres() {
            // The shared transaction fence orders this read with revocation,
            // even if the registry has not received its notification yet.
            self.0.revalidate_archive().await?;
        }
        self.check()
    }

    pub(crate) async fn check_before_commit(
        &self,
        tx: &mut BackendConn<'_>,
        lease_until: i64,
    ) -> Result<(), PortError> {
        let guard = ArchiveCommitGuard::new(Some(self.clone()), lease_until);
        ArchiveCommitGuard::settle(tx, &[guard]).await
    }
}

/// A submission has no worker lease yet. Its original branch and Control
/// registration must remain valid through upload, enqueue or receipt replay.
pub(crate) struct ArchiveAdmission {
    authority: ArchiveCommitAuthority,
    taint: BranchTaint,
    budget: CallBudget,
    deadline: CommandDeadline,
}

impl std::fmt::Debug for ArchiveAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveAdmission").finish_non_exhaustive()
    }
}

impl ArchiveAdmission {
    #[cfg(feature = "test-support")]
    pub(crate) fn cancellation(&self) -> &notarium_core::ports::Cancellation {
        &self.budget.cancellation
    }

    pub(crate) fn new(
        registration: Box<dyn ArchiveRevocationLease>,
        ctx: &SpaceContext,
        deadline: CommandDeadline,
    ) -> Arc<Self> {
        Arc::new(Self {
            authority: ArchiveCommitAuthority::new(registration),
            taint: ctx.auth().taint().clone(),
            budget: ctx.budget.clone(),
            deadline,
        })
    }

    pub(crate) async fn settle(&self, tx: &mut BackendConn<'_>) -> Result<(), PortError> {
        self.check_request()?;
        acquire_archive_commit_fence(tx).await?;
        self.authority.revalidate(tx).await?;
        self.check_request()
    }

    fn check_request(&self) -> Result<(), PortError> {
        self.deadline.remaining(&self.budget)?;
        if self.taint.is_tainted() {
            return Err(DomainError::CrossSpaceTainted.into());
        }
        Ok(())
    }
}

impl RevocationLease for ArchiveAdmission {
    fn check(&self) -> Result<(), PortError> {
        self.authority.check()?;
        self.check_request()
    }
}

/// Cheap, local checks between pages. Settlement also consults live Control
/// authority under the PostgreSQL transaction fence.
pub(crate) fn check_admission(admission: Option<&ArchiveAdmission>) -> Result<(), PortError> {
    admission.map_or(Ok(()), RevocationLease::check)
}

pub(crate) struct ArchiveCommitGuard {
    authority: Option<ArchiveCommitAuthority>,
    lease_until: i64,
}

impl ArchiveCommitGuard {
    pub(crate) fn new(authority: Option<ArchiveCommitAuthority>, lease_until: i64) -> Self {
        Self {
            authority,
            lease_until,
        }
    }

    pub(crate) async fn settle(tx: &mut BackendConn<'_>, guards: &[Self]) -> Result<(), PortError> {
        let Some(first) = guards.first() else {
            return Ok(());
        };
        let mut until = first.lease_until;
        for guard in &guards[1..] {
            // One isolated import batch shares a single Control registration.
            match (&first.authority, &guard.authority) {
                (Some(a), Some(b)) if Arc::ptr_eq(&a.0, &b.0) => {}
                _ => {
                    return Err(internal_not_committed(
                        "archive_commit_group",
                        "mixed archive guards",
                    ));
                }
            }
            until = until.min(guard.lease_until);
        }
        // Acquire the global revocation fence BEFORE sampling the monotonic
        // clock so advisory-lock wait time is never double-counted against
        // `lease_until_ms`.
        if first.authority.is_some() {
            acquire_archive_commit_fence(tx).await?;
        }
        let sampled_at = tokio::time::Instant::now();
        let now = super::job_clock_ms(tx).await?;
        let deadline = crate::runtime::database_expiry_deadline(sampled_at, now, until);
        if let Some(authority) = &first.authority {
            authority.revalidate(tx).await?;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        Ok(())
    }
}

async fn acquire_archive_commit_fence(tx: &mut BackendConn<'_>) -> Result<(), PortError> {
    match tx {
        BackendConn::Sqlite(_) => Ok(()),
        BackendConn::Postgres(conn) => {
            sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
                .bind(notarium_core::ports::ARCHIVE_REVOCATION_FENCE)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("archive_commit_fence", err.to_string()))?;
            Ok(())
        }
    }
}

#[derive(Clone)]
pub(crate) struct ImportFolderCommit {
    pub(crate) fence: ImportFence,
    pub(crate) ordinal: u64,
    pub(crate) parent: ImportParent,
    pub(crate) slug: String,
    pub(crate) auth: notarium_core::auth::EngineAuthContext,
    pub(crate) authority: ArchiveCommitAuthority,
}

impl ImportFolderCommit {
    pub(crate) async fn check_tx(
        &self,
        tx: &mut BackendConn<'_>,
        space: &crate::SpaceRecord,
    ) -> Result<i64, PortError> {
        self.authority.check()?;
        self.auth.authorize_job_write(&space.space, None)?;
        validate_import_parent_tx(tx, &self.fence.scope, &space.root_folder_id, &self.parent)
            .await?;
        let (facts, _) = build_resource_facts_tx(
            tx,
            &space.space,
            self.parent.folder(),
            DocClass::UserDoc,
            None,
            None,
            true,
        )
        .await?;
        self.auth.authorize_direct_write(&facts, &facts)?;
        check_folder_portable_note_collision_tx(
            tx,
            &space.space,
            &space.root_folder_id,
            Some(&self.auth),
            self.parent.folder(),
            &self.slug,
            &import_folder_key(&self.slug, self.parent.ancestors.is_empty())?,
            false,
        )
        .await?;
        self.fence.check_and_apply(tx, self.ordinal).await
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ImportFence {
    pub(crate) scope: HistoryScope,
    job: JobId,
    owner: String,
    epoch: LeaseEpoch,
    plan: ContentDigest,
}

impl ImportFence {
    pub(crate) fn new(
        scope: &HistoryScope,
        claim: &ClaimedContentJob,
        plan: ContentDigest,
    ) -> Self {
        Self {
            scope: scope.clone(),
            job: claim.job.id.clone(),
            owner: claim.lease_owner.clone(),
            epoch: claim.job.lease,
            plan,
        }
    }

    pub(crate) async fn check_and_apply(
        &self,
        tx: &mut BackendConn<'_>,
        ordinal: u64,
    ) -> Result<i64, PortError> {
        let ordinal =
            i64::try_from(ordinal).map_err(|_| invalid(ValidationReason::InvalidRange))?;
        const SQLITE_ADVANCE: &str = "UPDATE content_jobs SET completed_units=$1
            WHERE space_id=$2 AND job_id=$3 AND lease_owner=$4 AND lease_epoch=$5
              AND import_plan_digest=$6 AND completed_units=$1-1
              AND state='running' AND job_kind='import' AND payload_erased_by_purge=0
              AND claim_space_epoch=(SELECT active_epoch FROM spaces WHERE space_id=$2)
              AND total_units >= $1 AND lease_until_ms>CAST(unixepoch('subsec')*1000 AS INTEGER)
            RETURNING lease_until_ms";
        const PG_ADVANCE: &str = "UPDATE content_jobs SET completed_units=$1
            WHERE space_id=$2 AND job_id=$3 AND lease_owner=$4 AND lease_epoch=$5
              AND import_plan_digest=$6 AND completed_units=$1-1
              AND state='running' AND job_kind='import' AND payload_erased_by_purge=0
              AND claim_space_epoch=(SELECT active_epoch FROM spaces WHERE space_id=$2)
              AND total_units >= $1 AND lease_until_ms>floor(extract(epoch from clock_timestamp())*1000)::BIGINT
            RETURNING lease_until_ms";
        let rows: Option<i64> = crate::sql_exec::on_backend_sql!(
            tx,
            sqlite: SQLITE_ADVANCE,
            postgres: PG_ADVANCE,
            |conn, sql| {
                sqlx::query_scalar(sql)
                    .bind(ordinal)
                    .bind(self.scope.space_id.as_str())
                    .bind(self.job.as_str())
                    .bind(&self.owner)
                    .bind(self.epoch.get() as i64)
                    .bind(self.plan.as_bytes().as_slice())
                    .fetch_optional(&mut **conn)
                    .await
            }
        )
        .map_err(|err| internal_not_committed("import_progress", err.to_string()))?;
        rows.ok_or_else(|| invalid(ValidationReason::InvalidAuthority))
    }
}

impl CanonicalStore {
    pub async fn import_preflight(&self, ctx: &SpaceContext) -> Result<ImportPreflight, PortError> {
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let schema = self
            .with_read_tx_budget(Some(&ctx.budget), |tx| {
                Box::pin(async move {
                    let live = load_space_record(tx, &scope.space_id).await?;
                    live.scope.check(&scope)?;
                    auth.authorize_job_write(&live.space, None)?;
                    load_current_space_schema_tx(tx, &scope.space_id).await
                })
            })
            .await?;
        Ok(ImportPreflight {
            schema,
            codec: self.blob_codec(),
            staged_byte_limit: self.inner.config.writer.staged_byte_limit(),
        })
    }

    pub async fn create_archive_job(
        &self,
        ctx: SpaceContext,
        request: Mutation<ContentJobKind>,
        registration: Box<dyn ArchiveRevocationLease>,
    ) -> Result<Committed<ContentJob>, PortError> {
        if !matches!(
            request.input,
            ContentJobKind::Import { .. }
                | ContentJobKind::Export { .. }
                | ContentJobKind::ExportSpace { .. }
        ) || ctx.canonical_effect().is_some()
        {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        Box::pin(super::create_job_impl(
            self,
            ctx,
            request,
            Some(registration),
        ))
        .await
    }

    pub async fn pinned_import_source(
        &self,
        ctx: &SpaceContext,
        claim: &ClaimedContentJob,
    ) -> Result<ArchiveObject, PortError> {
        let scope = ctx.scope().clone();
        let claim = claim.clone();
        let auth = ctx.auth().clone();
        let installation = self.installation_id().clone();
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let live = load_space_record(tx, &scope.space_id).await?;
                live.scope.check(&scope)?;
                auth.authorize_job_write(&live.space, None)?;
                let (job, _, erased, _) = require_active_job_lease_tx(
                    tx,
                    &scope,
                    &claim.job.id,
                    &claim.lease_owner,
                    claim.job.lease,
                )
                .await?;
                let ContentJobKind::Import { artifact } = job.kind else {
                    return Err(invalid(ValidationReason::InvalidAuthority));
                };
                if erased {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let source = import_source_tx(tx, &scope, &claim.job.id).await?;
                if source.scope != scope
                    || source.installation != installation
                    || source.id != artifact
                    || source.kind != ArchiveObjectKind::Source
                {
                    return Err(invalid(ValidationReason::InvalidAuthority));
                }
                Ok(source)
            })
        })
        .await
    }

    pub async fn import_progress(
        &self,
        ctx: &SpaceContext,
        claim: &ClaimedContentJob,
    ) -> Result<ImportProgress, PortError> {
        let scope = ctx.scope().clone();
        let claim = claim.clone();
        let auth = ctx.auth().clone();
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let live = load_space_record(tx, &scope.space_id).await?;
                live.scope.check(&scope)?;
                auth.authorize_job_write(&live.space, None)?;
                check_import_tx(
                    tx,
                    &scope,
                    &claim.job.id,
                    &claim.lease_owner,
                    claim.job.lease,
                )
                .await
                .map(|(progress, _)| progress)
            })
        })
        .await
    }

    /// The first durable plan wins. Retrying after an unknown COMMIT fetches
    /// the original immutable identity and ordinal from canonical storage.
    pub async fn install_import_plan(
        &self,
        ctx: &SpaceContext,
        claim: &ClaimedContentJob,
        plan: PinnedImportPlan,
        authority: ArchiveCommitAuthority,
    ) -> Result<ImportProgress, PortError> {
        let scope = ctx.scope().clone();
        plan.object.scope.check(&scope)?;
        if plan.object.installation != self.inner.config.installation_id
            || plan.object.kind != ArchiveObjectKind::ImportPlan
            || plan.entries > 100_000
            || plan.object.bytes == 0
            || !matches!(&claim.job.kind, ContentJobKind::Import { artifact } if artifact == &plan.source)
        {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        let deadline = CommandDeadline::start(&ctx.budget, "install_import_plan");
        let space = self
            .read_space_fast_or_pool(&scope.space_id, Some(&ctx.budget))
            .await?;
        self.inner
            .check_writer_epoch(&scope.space_id, space.active_epoch)?;
        let claimant = claim.clone();
        let auth = ctx.auth().clone();
        let retained = authority.clone();
        let inner = std::sync::Arc::clone(&self.inner);
        self.with_standalone_command(
            scope.space_id.clone(),
            Some((&ctx.budget, deadline)),
            move |progress| {
                drop(retained);
                Ok(progress)
            },
            move |tx| {
                Box::pin(async move {
                    authority.check()?;
                    let live =
                        lock_and_check_space_tx(&inner, tx, &scope, space.active_epoch).await?;
                    auth.authorize_job_write(&live.space, None)?;
                    let (progress, expires) = check_import_tx(
                        tx,
                        &scope,
                        &claimant.job.id,
                        &claimant.lease_owner,
                        claimant.job.lease,
                    )
                    .await?;
                    if let Some(existing) = &progress.plan {
                        if existing.source != plan.source
                            || existing.source_digest != plan.source_digest
                        {
                            return Err(invalid(ValidationReason::InvalidDigest));
                        }
                        return Ok(progress);
                    }
                    let source = import_source_tx(tx, &scope, &claimant.job.id).await?;
                    if source.id != plan.source || source.digest != plan.source_digest {
                        return Err(invalid(ValidationReason::InvalidDigest));
                    }
                    super::archive_uploads::consume_archive_upload_tx(
                        tx,
                        &plan.object,
                        &claimant.job.id,
                        claimant.job.lease,
                    )
                    .await?;
                    let encoded =
                        encode_msgpack_bounded::<MAX_MSGPACK_DECODE_BYTES>(&plan, "import_plan")?
                            .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
                    let sql = "UPDATE content_jobs
                        SET import_plan_digest=$1, import_plan_msgpack=$2, completed_units=0, total_units=$3
                        WHERE space_id=$4 AND job_id=$5";
                    crate::sql_exec::on_backend!(tx, |conn| {
                        sqlx::query(sql)
                            .bind(plan.object.digest.as_bytes().as_slice())
                            .bind(&encoded)
                            .bind(plan.entries as i64)
                            .bind(scope.space_id.as_str())
                            .bind(claimant.job.id.as_str())
                            .execute(&mut **conn)
                            .await
                            .map(|_| ())
                    })
                    .map_err(|err| {
                        internal_not_committed("install_import_plan", err.to_string())
                    })?;
                    super::bump_job_progress_tx(tx, &scope.space_id, 0).await?;
                    authority.check_before_commit(tx, expires).await?;
                    Ok(ImportProgress {
                        plan: Some(plan),
                        applied: 0,
                    })
                })
            },
        )
        .await
    }

    pub async fn apply_import_folder(
        &self,
        ctx: &SpaceContext,
        claim: &ClaimedContentJob,
        plan: ContentDigest,
        folder: PlannedImportFolder,
        authority: ArchiveCommitAuthority,
    ) -> Result<(), PortError> {
        let deadline = CommandDeadline::start(&ctx.budget, "apply_import_folder");
        let scope = ctx.scope().clone();
        let space = self
            .read_space_fast_or_pool(&scope.space_id, Some(&ctx.budget))
            .await?;
        space.scope.check(&scope)?;
        self.inner
            .check_writer_epoch(&scope.space_id, space.active_epoch)?;
        let guard = ImportFolderCommit {
            fence: ImportFence::new(&scope, claim, plan),
            ordinal: folder.ordinal,
            parent: folder.parent,
            slug: folder.slug.clone(),
            auth: ctx.auth().clone(),
            authority,
        };
        if folder.reuse {
            let slug_fold = import_folder_key(&folder.slug, guard.parent.ancestors.is_empty())?;
            let retained = guard.authority.clone();
            let inner = std::sync::Arc::clone(&self.inner);
            return self
                .with_standalone_command(
                    scope.space_id.clone(),
                    Some((&ctx.budget, deadline)),
                    move |()| {
                        drop(retained);
                        Ok(())
                    },
                    move |tx| {
                        Box::pin(async move {
                            let live =
                                lock_and_check_space_tx(&inner, tx, &scope, space.active_epoch)
                                    .await?;
                            let expires = guard.check_tx(tx, &live).await?;
                            let actual =
                                folder_at_tx(tx, &scope, guard.parent.folder(), &slug_fold).await?;
                            if actual.as_ref() != Some(&folder.id) {
                                return Err(path_conflict(
                                    &scope,
                                    guard.parent.folder(),
                                    &folder.slug,
                                ));
                            }
                            super::bump_job_progress_tx(tx, &scope.space_id, 0).await?;
                            guard.authority.check_before_commit(tx, expires).await?;
                            Ok(())
                        })
                    },
                )
                .await;
        }
        self.create_folder_import(
            crate::CreateFolderSpec {
                scope,
                active_epoch: space.active_epoch,
                folder_id: folder.id,
                parent: Some(guard.parent.folder().clone()),
                slug: folder.slug.clone(),
                display_name: folder.slug,
                is_project: false,
                project_slug: None,
                actor: ctx.auth().principal().clone(),
                timestamp: None,
            },
            &ctx.budget,
            deadline,
            guard,
        )
        .await
        .map(drop)
    }

    /// Validate a batch of archive placements in a single read transaction using
    /// canonical path and class rules. Stops at the first failing item so callers
    /// can attribute the diagnostic to its exact entry path.
    pub async fn inspect_import_paths(
        &self,
        ctx: &SpaceContext,
        items: &[ImportPathCheck],
    ) -> Result<Vec<Result<Option<FolderId>, PortError>>, PortError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        if items.len() > IMPORT_BATCH_LIMIT {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let mut prepared = Vec::with_capacity(items.len());
        for item in items {
            let fold = match item.class {
                Some(DocClass::UserDoc | DocClass::EncryptedNote) => {
                    normalize_slug_key(&item.slug).map_err(PortError::from)
                }
                Some(_) => Err(invalid(ValidationReason::UnsupportedArchiveEntry)),
                None => import_folder_key(&item.slug, item.parent.ancestors.is_empty()),
            };
            match fold {
                Ok(fold) => {
                    prepared.push((item.parent.clone(), item.slug.clone(), item.class, fold))
                }
                Err(err) => {
                    let mut out = Vec::with_capacity(prepared.len() + 1);
                    for _ in 0..prepared.len() {
                        out.push(Ok(None));
                    }
                    out.push(Err(err));
                    return Ok(out);
                }
            }
        }
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let live = load_space_record(tx, &scope.space_id).await?;
                live.scope.check(&scope)?;
                auth.authorize_job_write(&live.space, None)?;

                let mut validated_parents = HashSet::new();
                let mut authorized_classes = HashSet::new();
                let mut parent_ancestry: HashMap<FolderId, FolderAncestryFacts> = HashMap::new();
                let mut note_queries: HashMap<FolderId, HashSet<String>> = HashMap::new();
                let mut folder_queries: HashMap<FolderId, HashSet<String>> = HashMap::new();

                for (index, (parent, _, class, fold)) in prepared.iter().enumerate() {
                    if !validated_parents.contains(parent) {
                        if let Err(err) =
                            validate_import_parent_tx(tx, &scope, &live.root_folder_id, parent)
                                .await
                        {
                            let mut out = Vec::with_capacity(index + 1);
                            out.resize_with(index, || Ok(None));
                            out.push(Err(err));
                            return Ok(out);
                        }
                        validated_parents.insert(parent.clone());
                    }
                    let effective_class = class.unwrap_or(DocClass::UserDoc);
                    let auth_key = (parent.folder().clone(), effective_class);
                    if !authorized_classes.contains(&auth_key) {
                        let res = async {
                            let (facts, anc) = build_resource_facts_tx(
                                tx,
                                &live.space,
                                parent.folder(),
                                effective_class,
                                None,
                                None,
                                true,
                            )
                            .await?;
                            auth.authorize_direct_write(&facts, &facts)?;
                            Ok::<_, PortError>(anc)
                        }
                        .await;
                        let anc = match res {
                            Ok(anc) => anc,
                            Err(err) => {
                                let mut out = Vec::with_capacity(index + 1);
                                out.resize_with(index, || Ok(None));
                                out.push(Err(err));
                                return Ok(out);
                            }
                        };
                        parent_ancestry
                            .entry(parent.folder().clone())
                            .or_insert(anc);
                        authorized_classes.insert(auth_key);
                    }
                    let parent_id = parent.folder().clone();
                    if class.is_some() {
                        note_queries
                            .entry(parent_id.clone())
                            .or_default()
                            .insert(fold.clone());
                        folder_queries
                            .entry(parent_id)
                            .or_default()
                            .insert(format!("{fold}.md"));
                    } else {
                        folder_queries
                            .entry(parent_id.clone())
                            .or_default()
                            .insert(fold.clone());
                        if let Some(note_fold) = fold.strip_suffix(".md")
                            && !note_fold.is_empty()
                        {
                            note_queries
                                .entry(parent_id)
                                .or_default()
                                .insert(note_fold.to_owned());
                        }
                    }
                }

                let mut active_notes: HashMap<FolderId, HashMap<String, ActiveNoteSiblingInfo>> =
                    HashMap::new();
                for (parent_id, folds) in note_queries {
                    let folds: Vec<String> = folds.into_iter().collect();
                    let found =
                        batch_active_note_siblings_tx(tx, &scope.space_id, &parent_id, &folds)
                            .await?;
                    active_notes.insert(parent_id, found);
                }

                let mut active_folders: HashMap<FolderId, HashMap<String, (FolderId, bool)>> =
                    HashMap::new();
                for (parent_id, folds) in folder_queries {
                    let folds: Vec<String> = folds.into_iter().collect();
                    let found =
                        batch_active_folders_tx(tx, &scope.space_id, &parent_id, &folds).await?;
                    active_folders.insert(parent_id, found);
                }

                let note_visible = |parent_id: &FolderId, sibling: &ActiveNoteSiblingInfo| {
                    parent_ancestry.get(parent_id).is_some_and(|anc| {
                        let (facts, _) = anc.clone().for_resource(
                            &live.space,
                            sibling.doc_class,
                            sibling.memory_slot.as_ref(),
                            Some(sibling.note_id.clone()),
                        );
                        auth.can_view_resource(&facts).is_ok()
                    })
                };
                let folder_visible = |folder_id: &FolderId, is_project: bool| {
                    !is_project || auth.can_view_folder(&live.space, Some(folder_id)).is_ok()
                };

                let mut outcomes = Vec::with_capacity(prepared.len());
                let mut hidden_indices = Vec::new();
                for (index, (parent, slug, class, fold)) in prepared.iter().enumerate() {
                    let parent_id = parent.folder();
                    if class.is_some() {
                        let colliding_folder = active_folders
                            .get(parent_id)
                            .and_then(|m| m.get(&format!("{fold}.md")));
                        let colliding_note = active_notes
                            .get(parent_id)
                            .and_then(|m| m.get(fold.as_str()));
                        let visible_folder = colliding_folder
                            .is_some_and(|(fid, is_proj)| folder_visible(fid, *is_proj));
                        let visible_note =
                            colliding_note.is_some_and(|sib| note_visible(parent_id, sib));
                        if visible_folder || visible_note {
                            outcomes.push(Err(path_conflict(&scope, parent_id, slug)));
                            return Ok(outcomes);
                        }
                        if colliding_folder.is_some() || colliding_note.is_some() {
                            hidden_indices.push(index);
                        }
                        outcomes.push(Ok(None));
                    } else {
                        let colliding_note = fold
                            .strip_suffix(".md")
                            .filter(|s| !s.is_empty())
                            .and_then(|note_fold| {
                                active_notes.get(parent_id).and_then(|m| m.get(note_fold))
                            });
                        if let Some(sibling) = colliding_note {
                            if note_visible(parent_id, sibling) {
                                outcomes.push(Err(path_conflict(&scope, parent_id, slug)));
                                return Ok(outcomes);
                            }
                            hidden_indices.push(index);
                            outcomes.push(Ok(None));
                            continue;
                        }
                        match active_folders
                            .get(parent_id)
                            .and_then(|m| m.get(fold.as_str()))
                        {
                            Some((fid, is_proj)) if !folder_visible(fid, *is_proj) => {
                                hidden_indices.push(index);
                                outcomes.push(Ok(None));
                            }
                            Some((fid, _)) => outcomes.push(Ok(Some(fid.clone()))),
                            None => outcomes.push(Ok(None)),
                        }
                    }
                }
                for idx in hidden_indices {
                    outcomes[idx] = Err(DomainError::ResourceNotFound.into());
                }
                Ok(outcomes)
            })
        })
        .await
    }

    /// Upper bound on a physical writer group.
    pub fn import_write_group_limit(&self) -> usize {
        IMPORT_BATCH_LIMIT.min(self.inner.config.writer.max_batch_items.max(1))
    }

    /// Each item and its increasing plan ordinal commit in the same writer
    /// savepoint. A conflicting item prevents every later ordinal from applying.
    pub async fn apply_import_notes(
        &self,
        ctx: SpaceContext,
        claim: &ClaimedContentJob,
        plan: ContentDigest,
        notes: Vec<PlannedImportNote>,
        authority: ArchiveCommitAuthority,
        blocking: Arc<tokio::sync::Semaphore>,
    ) -> Result<Vec<Result<(), PortError>>, PortError> {
        if notes.len() > self.import_write_group_limit()
            || notes
                .iter()
                .map(|note| note.note.carrier.len())
                .try_fold(0_usize, usize::checked_add)
                .is_none_or(|bytes| bytes > IMPORT_BATCH_BYTES)
        {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let mut deadline = CommandDeadline::start(&ctx.budget, "apply_import_notes");
        let single = notes.len() == 1;
        let space = self
            .read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
            .await?;
        space.scope.check(ctx.scope())?;
        if ctx.canonical_effect().is_some() {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        ctx.auth().authorize_job_write(&space.space, None)?;
        let fence = Arc::new(ImportFence::new(ctx.scope(), claim, plan));
        let byte_limit = self.inner.config.writer.staged_byte_limit();
        let mut groups = Vec::new();
        let mut intents = Vec::with_capacity(notes.len());
        let mut group_bytes = 0;
        for PlannedImportNote {
            ordinal,
            parent,
            note,
        } in notes
        {
            deadline.remaining(&ctx.budget)?;
            authority.check()?;
            if note.parent.as_ref() != Some(parent.folder()) {
                return Err(invalid(ValidationReason::InvalidAuthority));
            }
            let slug_fold = validate_import_note(&note)?;
            let prepare = analyze_and_prepare_carrier_async(
                deadline,
                &ctx.budget,
                &note.carrier,
                note.class,
                &note.slug,
                self.blob_codec(),
                None,
            );
            let info = IMPORT_BLOCKING.scope(blocking.clone(), prepare).await?;
            if info.prepared_blob.compressed_size() > byte_limit {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let stage = |sql_budget| {
                let staging = self.stage_blob_for_batch_with_sql_budget(
                    &space.scope,
                    space.active_epoch,
                    &info.prepared_blob,
                    sql_budget,
                    Some(crate::blobs::StagingGuard::Archive(authority.clone())),
                );
                IMPORT_BLOCKING.scope(blocking.clone(), staging)
            };
            let ticket = if single && let BlobBackendConfig::S3(config) = &self.inner.config.blobs {
                // A single note cannot be split again. Allow the bucket check
                // and a PUT plus a possible reconciliation GET per part.
                let requests = 1 + 2 * info.prepared_blob.s3_parts.len() as u32;
                let transfer = CallBudget {
                    remaining: deadline
                        .remaining(&ctx.budget)?
                        .saturating_add(config.request_timeout.saturating_mul(requests)),
                    ..ctx.budget.clone()
                };
                let ticket = CommandDeadline::start(&transfer, "stage_import_note")
                    .prepare(&transfer, || stage(Some(&ctx.budget)))
                    .await?;
                deadline = CommandDeadline::start(&ctx.budget, "apply_import_notes");
                ticket
            } else {
                deadline.prepare(&ctx.budget, || stage(None)).await?
            };
            let auth = ctx.auth().clone();
            let slug = note.slug.clone();
            let mut intent = build_create_note_intent(
                &space.scope,
                space.active_epoch,
                None,
                auth.clone(),
                note,
                None,
                slug_fold.clone(),
                info,
                ticket,
            );
            let execute = intent.execute;
            let fence = fence.clone();
            let authority = authority.clone();
            intent.execute = Box::new(move |tx, item| {
                Box::pin(async move {
                    authority.check()?;
                    validate_import_parent_tx(tx, &fence.scope, &item.root_folder_id, &parent)
                        .await?;
                    check_note_portable_folder_collision_tx(
                        tx,
                        &item.space,
                        &item.root_folder_id,
                        Some(&auth),
                        parent.folder(),
                        &slug,
                        &slug_fold,
                        false,
                    )
                    .await?;
                    let expires = fence.check_and_apply(tx, ordinal).await?;
                    item.guard_archive_commit(Some(authority), expires);
                    execute(tx, item).await
                })
            });
            if intent.staged_bytes > byte_limit {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            if intent.staged_bytes > byte_limit - group_bytes {
                groups.push(std::mem::take(&mut intents));
                group_bytes = 0;
            }
            group_bytes += intent.staged_bytes;
            intents.push(intent);
        }
        groups.push(intents);
        let mut budget = ctx.budget.clone();
        let mut results = Vec::new();
        for group in groups {
            budget.remaining = deadline.remaining(&ctx.budget)?;
            let (outcomes, _) = self
                .submit_archive_write_batch::<StoredCommittedNoteRevV1>(
                    &budget,
                    &space.scope.space_id,
                    group,
                )
                .await?;
            let failed = outcomes.iter().any(Result::is_err);
            results.extend(outcomes.into_iter().map(|outcome| outcome.map(drop)));
            if failed {
                break;
            }
        }
        Ok(results)
    }
}

pub(super) async fn has_pinned_plan_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    job: &JobId,
) -> Result<bool, PortError> {
    const SQL: &str = "SELECT EXISTS(SELECT 1 FROM content_jobs WHERE space_id=$1
         AND job_id=$2 AND import_plan_digest IS NOT NULL)";
    crate::sql_exec::on_backend!(tx, |conn| {
        sqlx::query_scalar(SQL)
            .bind(scope.space_id.as_str())
            .bind(job.as_str())
            .fetch_one(&mut **conn)
            .await
    })
    .map_err(|err| internal_not_committed("check_import_plan", err.to_string()))
}

async fn check_import_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    job_id: &JobId,
    owner: &str,
    epoch: LeaseEpoch,
) -> Result<(ImportProgress, i64), PortError> {
    let (job, _, erased, expires) =
        require_active_job_lease_tx(tx, scope, job_id, owner, epoch).await?;
    if erased || !matches!(job.kind, ContentJobKind::Import { .. }) {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    let sql = "SELECT import_plan_digest,
                      CASE WHEN length(import_plan_msgpack) <= $3 THEN import_plan_msgpack END,
                      length(import_plan_msgpack) > $3
               FROM content_jobs
               WHERE space_id=$1 AND job_id=$2";
    let payload_limit = MAX_MSGPACK_DECODE_BYTES as i32;
    let row: (Option<Vec<u8>>, Option<Vec<u8>>, Option<bool>) =
        crate::sql_exec::on_backend!(tx, |conn| {
            sqlx::query_as(sql)
                .bind(scope.space_id.as_str())
                .bind(job_id.as_str())
                .bind(payload_limit)
                .fetch_one(&mut **conn)
                .await
        })
        .map_err(|err| internal_not_committed("read_import_progress", err.to_string()))?;
    let plan = match row {
        (None, None, None) => None,
        (Some(_), None, Some(true)) => {
            return Err(internal_not_committed(
                "msgpack_size_limit",
                "stored import plan exceeds decode limit",
            ));
        }
        (Some(digest), Some(encoded), Some(false)) => {
            let plan: PinnedImportPlan =
                decode_msgpack_bounded(&encoded, MAX_MSGPACK_DECODE_BYTES)?;
            if digest.as_slice() != plan.object.digest.as_bytes() {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            Some(plan)
        }
        _ => return Err(invalid(ValidationReason::InvalidState)),
    };
    Ok((
        ImportProgress {
            plan,
            applied: job.completed_units,
        },
        expires,
    ))
}

pub(crate) async fn validate_import_parent_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    root: &FolderId,
    parent: &ImportParent,
) -> Result<(), PortError> {
    if &parent.root != root || parent.ancestors.len() > 64 {
        return Err(invalid(ValidationReason::ScopeMismatch));
    }
    let mut current = root;
    for (slug, expected) in &parent.ancestors {
        let slug_fold = import_folder_key(slug, current == root)?;
        if folder_at_tx(tx, scope, current, &slug_fold).await?.as_ref() != Some(expected) {
            return Err(path_conflict(scope, current, slug));
        }
        current = expected;
    }
    Ok(())
}

// The active sibling index covers non-root folders only.
async fn batch_active_note_siblings_tx(
    tx: &mut BackendConn<'_>,
    space_id: &notarium_core::ids::SpaceId,
    parent: &FolderId,
    folds: &[String],
) -> Result<HashMap<String, ActiveNoteSiblingInfo>, PortError> {
    if folds.is_empty() {
        return Ok(HashMap::new());
    }
    type Row = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = match tx {
        BackendConn::Sqlite(conn) => {
            let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT slug_fold, note_id, doc_class, memory_slot_kind, \
                 memory_slot_owner, memory_slot_category \
                 FROM note_heads WHERE space_id = ",
            );
            qb.push_bind(space_id.as_str())
                .push(" AND parent_folder_id = ")
                .push_bind(parent.as_str())
                .push(" AND lifecycle_state = 'active' AND slug_fold IN (");
            let mut sep = qb.separated(", ");
            for fold in folds {
                sep.push_bind(fold.as_str());
            }
            qb.push(")");
            qb.build_query_as().fetch_all(&mut **conn).await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as(
                "SELECT slug_fold, note_id, doc_class, memory_slot_kind, \
                 memory_slot_owner, memory_slot_category \
                 FROM note_heads \
                 WHERE space_id = $1 AND parent_folder_id = $2 \
                   AND lifecycle_state = 'active' AND slug_fold = ANY($3)",
            )
            .bind(space_id.as_str())
            .bind(parent.as_str())
            .bind(folds)
            .fetch_all(&mut **conn)
            .await
        }
    }
    .map_err(|err| crate::runtime::pg_read_error("batch_active_note_siblings", err))?;
    let mut map = HashMap::with_capacity(rows.len());
    for (slug_fold, note_id, doc_class, slot_kind, slot_owner, slot_category) in rows {
        let note_id = NoteId::parse(&note_id)
            .map_err(|_| internal_not_committed("corrupt_note_id", "invalid note_id"))?;
        let doc_class = doc_class_from_db(&doc_class)?;
        let memory_slot = decode_memory_slot(space_id, slot_kind, slot_owner, slot_category)?;
        map.insert(
            slug_fold,
            ActiveNoteSiblingInfo {
                note_id,
                doc_class,
                memory_slot,
            },
        );
    }
    Ok(map)
}

async fn batch_active_folders_tx(
    tx: &mut BackendConn<'_>,
    space_id: &notarium_core::ids::SpaceId,
    parent: &FolderId,
    folds: &[String],
) -> Result<HashMap<String, (FolderId, bool)>, PortError> {
    if folds.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String, i32)> = match tx {
        BackendConn::Sqlite(conn) => {
            let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "SELECT slug_fold, folder_id, is_project FROM folder_heads WHERE space_id = ",
            );
            qb.push_bind(space_id.as_str())
                .push(" AND parent_folder_id = ")
                .push_bind(parent.as_str())
                .push(" AND lifecycle_state = 'active' AND is_root = 0 AND slug_fold IN (");
            let mut sep = qb.separated(", ");
            for fold in folds {
                sep.push_bind(fold.as_str());
            }
            qb.push(")");
            qb.build_query_as().fetch_all(&mut **conn).await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as(
                "SELECT slug_fold, folder_id, is_project FROM folder_heads \
                 WHERE space_id = $1 AND parent_folder_id = $2 \
                   AND lifecycle_state = 'active' AND is_root = 0 AND slug_fold = ANY($3)",
            )
            .bind(space_id.as_str())
            .bind(parent.as_str())
            .bind(folds)
            .fetch_all(&mut **conn)
            .await
        }
    }
    .map_err(|err| crate::runtime::pg_read_error("batch_active_folders", err))?;
    let mut map = HashMap::with_capacity(rows.len());
    for (slug_fold, folder_id, is_project) in rows {
        map.insert(slug_fold, (FolderId::parse(&folder_id)?, is_project != 0));
    }
    Ok(map)
}

const FOLDER_AT_SQL: &str = "SELECT folder_id FROM folder_heads
    WHERE space_id=$1 AND parent_folder_id=$2 AND slug_fold=$3
      AND lifecycle_state='active' AND is_root=0";

pub(crate) async fn folder_at_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    parent: &FolderId,
    slug_fold: &str,
) -> Result<Option<FolderId>, PortError> {
    let result: Option<String> = crate::sql_exec::on_backend!(tx, |conn| {
        sqlx::query_scalar(FOLDER_AT_SQL)
            .bind(scope.space_id.as_str())
            .bind(parent.as_str())
            .bind(slug_fold)
            .fetch_optional(&mut **conn)
            .await
    })
    .map_err(|err| crate::runtime::pg_read_error("read_import_folder_path", err))?;
    Ok(result.as_deref().map(FolderId::parse).transpose()?)
}

fn path_conflict(scope: &HistoryScope, parent: &FolderId, slug: &str) -> PortError {
    DomainError::PathConflict {
        target: PathTarget {
            space_id: scope.space_id.clone(),
            parent: Some(parent.clone()),
            component: slug.to_owned(),
        },
    }
    .into()
}

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}

pub(super) async fn persist_import_source_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    job: &JobId,
    artifact: &ArtifactId,
    payload: Vec<u8>,
) -> Result<(), PortError> {
    const INSERT: &str = "INSERT INTO archive_import_sources(space_id,job_id,artifact_id,object_msgpack) VALUES($1,$2,$3,$4)";
    crate::sql_exec::on_backend!(tx, |conn| {
        sqlx::query(INSERT)
            .bind(scope.space_id.as_str())
            .bind(job.as_str())
            .bind(artifact.as_str())
            .bind(payload)
            .execute(&mut **conn)
            .await
            .map(|_| ())
    })
    .map_err(|err| internal_not_committed("archive_import_source_write", err.to_string()))
}

pub(super) async fn release_import_source_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    job: &JobId,
) -> Result<(), PortError> {
    const DELETE: &str = "DELETE FROM archive_import_sources WHERE space_id=$1 AND job_id=$2";
    crate::sql_exec::on_backend!(tx, |conn| {
        sqlx::query(DELETE)
            .bind(scope.space_id.as_str())
            .bind(job.as_str())
            .execute(&mut **conn)
            .await
            .map(|_| ())
    })
    .map_err(|err| internal_not_committed("archive_import_source_release", err.to_string()))
}

async fn import_source_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    job: &JobId,
) -> Result<ArchiveObject, PortError> {
    const SELECT: &str = "SELECT CASE WHEN length(object_msgpack) <= $3 THEN object_msgpack END
        FROM archive_import_sources WHERE space_id=$1 AND job_id=$2";
    let payload_limit = MAX_MSGPACK_DECODE_BYTES as i32;
    let payload: Option<Vec<u8>> = crate::sql_exec::on_backend!(tx, |conn| {
        sqlx::query_scalar(SELECT)
            .bind(scope.space_id.as_str())
            .bind(job.as_str())
            .bind(payload_limit)
            .fetch_optional(&mut **conn)
            .await
    })
    .map_err(|err| internal_not_committed("archive_import_source_read", err.to_string()))?
    .ok_or(DomainError::ResourceNotFound)?;
    let payload = payload.ok_or_else(|| {
        internal_not_committed(
            "msgpack_size_limit",
            "stored archive import source exceeds decode limit",
        )
    })?;
    decode_msgpack_bounded(&payload, MAX_MSGPACK_DECODE_BYTES)
}

#[test]
fn import_folder_lookup_seeks_hits_and_misses_in_a_wide_parent() {
    use rusqlite::{Connection, OptionalExtension, StatementStatus, named_params};

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
        .unwrap();
    db.execute_batch(
        "INSERT INTO spaces VALUES('s',zeroblob(16),'f0','s','s','shared','owner','active',1,10000,0,'{}',0,0);
         WITH RECURSIVE n(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM n WHERE i<10000)
         INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
             is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
         SELECT 's','f'||i,CASE WHEN i>0 THEN 'f0' END,i=0,'Folder'||i,'folder'||i,'Folder'||i,
             0,'active',1,'rev'||i,i,i,0,0 FROM n;",
    )
    .unwrap();
    for analyzed in [false, true] {
        if analyzed {
            db.execute_batch("ANALYZE").unwrap();
        }
        for (slug, expected) in [("folder9999", Some("f9999")), ("missing.md", None)] {
            let mut query = db.prepare(FOLDER_AT_SQL).unwrap();
            let args = named_params! {"$1": "s", "$2": "f0", "$3": slug};
            let found = query
                .query_row(args, |row| row.get::<_, String>(0))
                .optional()
                .unwrap();
            assert_eq!(found.as_deref(), expected);
            let steps = query.get_status(StatementStatus::VmStep);
            assert!(
                steps < 100,
                "{slug} took {steps} steps with analyzed={analyzed}"
            );
        }
    }
}

#[cfg(test)]
mod settlement_tests {
    use super::*;
    use sqlx::Connection;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountChecks(Arc<AtomicUsize>);
    impl RevocationLease for CountChecks {
        fn check(&self) -> Result<(), PortError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }
    impl ArchiveRevocationLease for CountChecks {
        fn revalidate_archive(&self) -> notarium_core::ports::PortFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn isolated_import_group_checks_one_registration_and_the_earliest_expiry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let registration = ArchiveCommitAuthority::new(Box::new(CountChecks(calls.clone())));
        let mut db = sqlx::SqliteConnection::connect(":memory:").await.unwrap();
        let mut tx = BackendConn::Sqlite(&mut db);
        let mut guards = (0..IMPORT_BATCH_LIMIT)
            .map(|_| ArchiveCommitGuard::new(Some(registration.clone()), i64::MAX))
            .collect::<Vec<_>>();
        ArchiveCommitGuard::settle(&mut tx, &guards).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        guards.last_mut().unwrap().lease_until = 0;
        assert!(matches!(ArchiveCommitGuard::settle(&mut tx, &guards).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidAuthority));
    }
}
