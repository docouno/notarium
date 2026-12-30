use std::{path::PathBuf, sync::Arc, time::Duration};

use notarium_canonical::{
    CanonicalStore, JobCompletionOutcome,
    peers::archive_import::{ArchiveObject, ArchiveObjectKind, PinnedImportPlan},
};
use notarium_control::service::ControlService;
use notarium_core::{
    auth::JobDelegation,
    error::{PortError, ValidationReason},
    ids::{ArtifactId, FolderId, JobId},
    ports::{
        ArchiveRevocationLease, CancelJob, Cancellation, Committed, ContentJob, ContentJobKind,
        ContentJobPort, JobQuery, Mutation, PageLimit, PortFuture, SpaceContext,
    },
    query::{CursorPage, ReadRequest},
};
use tokio::{io::AsyncRead, sync::Semaphore};

use crate::{
    ArchiveRunner, ArchiveStorage, ImportLimits, JobWorkerConfig,
    artifacts::ScratchDirectory,
    backup_format::invalid,
    import::{ImportBatch, bind_paths, prepare_import, read_batch, validate_plan},
    request_deadline::RequestDeadline,
    worker::{ArchiveOperation, BlockingIo, JobExecution, command_budget},
};

const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);
// The Local writer is shared by all Spaces. Bound the time foreground
// edits can spend behind one group without changing the plan page size.
const LOCAL_IMPORT_GROUP_LIMIT: usize = 4;
// Remote preparation performs network I/O before the writer admits the group.
const CLOUD_IMPORT_GROUP_LIMIT: usize = 32;
const CONCURRENT_SOURCE_UPLOADS: usize = 2;

/// Library entry points for archive admission, execution and export downloads.
///
/// Implements [`ContentJobPort`] by routing archive mutations (`Import`,
/// `Export`, `ExportSpace`) through registered delegation admission while
/// delegating non-archive job kinds and job queries directly to
/// [`CanonicalStore`].
///
/// Future HTTP adapters can expose bounded uploads and downloads through
/// transport traits in `notarium-http`. The composition root in `notarium-bin`
/// can then map the metadata without exposing paths or object keys.
#[derive(Clone)]
pub struct ArchiveJobs(Arc<ArchiveJobsInner>);

pub(crate) struct ArchiveJobsInner {
    pub(crate) store: CanonicalStore,
    pub(crate) control: Arc<ControlService>,
    pub(crate) artifacts: ArchiveStorage,
    import_limits: ImportLimits,
    source_uploads: Arc<Semaphore>,
}

impl ArchiveJobs {
    pub fn new(
        store: CanonicalStore,
        control: Arc<ControlService>,
        artifacts: ArchiveStorage,
        import_limits: ImportLimits,
    ) -> Result<Self, PortError> {
        import_limits.check()?;
        if !artifacts.matches_store(&store) {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        Ok(Self(Arc::new(ArchiveJobsInner {
            store,
            control,
            artifacts,
            import_limits,
            source_uploads: Arc::new(Semaphore::new(CONCURRENT_SOURCE_UPLOADS)),
        })))
    }

    pub(crate) fn store(&self) -> &CanonicalStore {
        &self.0.store
    }

    pub(crate) fn control(&self) -> &Arc<ControlService> {
        &self.0.control
    }

    pub(crate) fn artifacts(&self) -> &ArchiveStorage {
        &self.0.artifacts
    }

    pub fn runner(&self, config: JobWorkerConfig) -> Result<ArchiveRunner, PortError> {
        ArchiveRunner::new_internal(
            self.0.store.clone(),
            self.0.control.clone(),
            Arc::new(self.clone()),
            config,
        )
    }

    pub async fn sweep_maintenance(&self, shutdown: &Cancellation) -> Result<(), PortError> {
        // Every stage observes shutdown before new work. Run the independent
        // stages in order even on failure, reporting the first error.
        let scratch = self.0.artifacts.reap_scratch(shutdown).await;
        scratch
            .and(self.reap_holds(shutdown).await)
            .and(self.reap_exports(shutdown).await)
            .and(self.reap_uploads(shutdown).await)
            .and(self.sweep_spaces(shutdown).await)
    }

    async fn reap_holds(&self, shutdown: &Cancellation) -> Result<(), PortError> {
        let mut hold = String::new();
        while let Some(after) = self
            .0
            .store
            .reap_abandoned_backup_holds(&command_budget(shutdown)?, hold)
            .await?
        {
            hold = after;
        }
        Ok(())
    }

    async fn reap_exports(&self, shutdown: &Cancellation) -> Result<(), PortError> {
        let mut cleanup_error = None;
        let pages = async {
            let mut after = None;
            loop {
                let expired = self
                    .0
                    .store
                    .expired_export_objects(
                        &command_budget(shutdown)?,
                        self.0.artifacts.namespace,
                        after.as_ref(),
                    )
                    .await?;
                if expired.is_empty() {
                    return Ok(());
                }
                for (cursor, descriptor) in expired {
                    after = Some(cursor);
                    let cleanup = async {
                        let descriptor = descriptor?;
                        self.0
                            .artifacts
                            .retire_export(&descriptor.object, shutdown)
                            .await?;
                        self.0
                            .store
                            .forget_expired_export(&command_budget(shutdown)?, &descriptor)
                            .await
                    };
                    if let Err(err) = cleanup.await {
                        cleanup_error.get_or_insert(err);
                    }
                }
            }
        }
        .await;
        cleanup_error.map_or(pages, Err)
    }

    async fn reap_uploads(&self, shutdown: &Cancellation) -> Result<(), PortError> {
        let mut cleanup_error = None;
        let pages = async {
            let mut after = None;
            loop {
                let page = self
                    .0
                    .store
                    .take_abandoned_archive_uploads(
                        &command_budget(shutdown)?,
                        self.0.artifacts.namespace,
                        after.as_ref(),
                    )
                    .await?;
                if let Some(error) = page.failure {
                    cleanup_error.get_or_insert(error);
                }
                for upload in page.uploads {
                    let cleanup = async {
                        if !self.0.artifacts.retire_abandoned(&upload, shutdown).await? {
                            return Ok(());
                        }
                        self.0
                            .store
                            .finish_archive_upload_cleanup(&command_budget(shutdown)?, upload)
                            .await
                    };
                    if let Err(err) = cleanup.await {
                        cleanup_error.get_or_insert(err);
                    }
                }
                let Some(next) = page.next else {
                    return Ok(());
                };
                after = Some(next);
            }
        }
        .await;
        cleanup_error.map_or(pages, Err)
    }

    async fn sweep_spaces(&self, shutdown: &Cancellation) -> Result<(), PortError> {
        let mut cleanup_error = None;
        let pages = async {
            let mut after = None;
            let s3_timeout = self.0.store.s3_request_timeout().unwrap_or_default();
            loop {
                let scopes = self
                    .0
                    .store
                    .archive_gc_scopes(
                        &command_budget(shutdown)?,
                        after.as_ref(),
                        PageLimit::new(64)?,
                    )
                    .await?;
                if scopes.is_empty() {
                    return Ok(());
                }
                for scope in scopes {
                    after = Some(scope.space_id.clone());
                    let budget = command_budget(shutdown)?;
                    let sweep = async {
                        let space = self
                            .0
                            .store
                            .read_space_with_budget(&scope.space_id, &budget)
                            .await?;
                        let mut next = None;
                        loop {
                            let mut gc_budget = command_budget(shutdown)?;
                            gc_budget.remaining = gc_budget.remaining.saturating_add(s3_timeout);
                            let page = self
                                .0
                                .store
                                .sweep_blob_gc(&gc_budget, &scope, space.active_epoch, next)
                                .await?;
                            if let Some(error) = page.failure {
                                cleanup_error.get_or_insert(error);
                            }
                            next = page.next;
                            if next.is_none() {
                                return Ok::<(), PortError>(());
                            }
                        }
                    };
                    if let Err(err) = sweep.await
                        && !matches!(
                            &err,
                            PortError::Domain(notarium_core::DomainError::ValidationFailed {
                                diagnostic
                            }) if diagnostic.reason == ValidationReason::InvalidAuthority
                        )
                    {
                        cleanup_error.get_or_insert(err);
                    }
                }
            }
        }
        .await;
        cleanup_error.map_or(pages, Err)
    }

    /// Seal an upload before it can be named by a runnable import. The returned
    /// identifier is opaque and can only be enqueued by the admitted principal.
    pub async fn stage_import(
        &self,
        ctx: SpaceContext,
        input: impl AsyncRead + Unpin,
    ) -> Result<ArtifactId, PortError> {
        let caller_cancel = ctx.budget.cancellation.clone();
        let request = Self::archive_request(&ctx)?;
        let (mut verified, registration) = self.fresh_writer(&ctx, &request).await?;
        let upload = self
            .0
            .source_uploads
            .clone()
            .try_acquire_owned()
            .map(Arc::new)
            .map_err(|_| invalid(ValidationReason::BudgetExceeded))?;
        let io_cancel = request.budget.cancellation.child();
        let _stop_io = crate::worker::StopOnDrop(io_cancel.clone());
        let io = BlockingIo::Upload(&upload, &io_cancel);
        let staged = self
            .0
            .artifacts
            .stage_source(
                input,
                self.0.import_limits.compressed_bytes,
                &request,
                io,
                |layout| async {
                    registration.check()?;
                    verified.budget = request.remaining().map_err(|err| {
                        map_registration_cancel(err, &caller_cancel, registration.as_ref())
                    })?;
                    // Wait for settlement on caller cancellation, independently
                    // of revocation of the registration's child token.
                    verified.budget.cancellation = caller_cancel.clone();
                    self.0
                        .store
                        .reserve_archive_source_upload(
                            &verified,
                            layout.id.clone(),
                            layout.bytes,
                            self.0.artifacts.namespace,
                        )
                        .await?;
                    request
                        .run_io(
                            &io_cancel,
                            self.0.artifacts.seal(
                                verified.scope(),
                                ArchiveObjectKind::Source,
                                layout,
                                io,
                                Some(&self.0.store),
                            ),
                        )
                        .await
                },
            )
            .await;
        let artifact = staged
            .map_err(|err| map_registration_cancel(err, &caller_cancel, registration.as_ref()))?;
        registration.check()?;
        verified.budget = request
            .remaining()
            .map_err(|err| map_registration_cancel(err, &caller_cancel, registration.as_ref()))?;
        // A revocation cancels the registration's child token. Keep waiting
        // for the writer's rollback unless the caller itself stops waiting.
        verified.budget.cancellation = caller_cancel;
        let id = artifact.id.clone();
        self.0
            .store
            .finish_archive_source_upload(&verified, artifact, registration)
            .await?;
        Ok(id)
    }

    pub async fn enqueue(
        &self,
        ctx: SpaceContext,
        request: Mutation<ContentJobKind>,
    ) -> Result<Committed<ContentJob>, PortError> {
        if !matches!(
            request.input,
            ContentJobKind::Import { .. }
                | ContentJobKind::Export { .. }
                | ContentJobKind::ExportSpace { .. }
        ) {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        let deadline = Self::archive_request(&ctx)?;
        let (mut verified, registration) = self.fresh_writer(&ctx, &deadline).await?;
        // A revocation cancels the registration's child token. Keep waiting
        // for the writer's rollback unless the caller itself stops waiting.
        verified.budget.cancellation = ctx.budget.cancellation;
        self.0
            .store
            .create_archive_job(verified, request, registration)
            .await
    }

    pub(crate) fn archive_request(ctx: &SpaceContext) -> Result<RequestDeadline, PortError> {
        // A confirmed step or an existing effect guard admits a specific
        // operation. A new archive request cannot inherit that admission.
        if ctx.confirmed_chat_step().is_some() || ctx.canonical_effect().is_some() {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        let mut budget = ctx.budget.clone();
        budget.cancellation = budget.cancellation.child();
        RequestDeadline::new(budget)
    }

    async fn fresh_writer(
        &self,
        ctx: &SpaceContext,
        deadline: &RequestDeadline,
    ) -> Result<(SpaceContext, Box<dyn ArchiveRevocationLease>), PortError> {
        let delegation = JobDelegation::capture(ctx.auth(), ctx.scope())
            .ok_or_else(|| invalid(ValidationReason::InvalidAuthority))?;
        let (current, registration) = self
            .0
            .control
            .register_archive_job(deadline.remaining()?, &delegation)
            .await?;
        // Keep the original branch's live taint through the writer handoff.
        let auth = ctx.auth().intersect_current(current.auth())?;
        let caller_cancel = &ctx.budget.cancellation;
        let read_budget = deadline
            .remaining()
            .map_err(|err| map_registration_cancel(err, caller_cancel, registration.as_ref()))?;
        let space = self
            .0
            .store
            .read_space_with_budget(&ctx.scope().space_id, &read_budget)
            .await
            .map_err(|err| map_registration_cancel(err, caller_cancel, registration.as_ref()))?;
        space.scope.check(ctx.scope())?;
        registration.check()?;
        auth.authorize_job_write(&space.space, None)?;
        let verified_budget = deadline
            .remaining()
            .map_err(|err| map_registration_cancel(err, caller_cancel, registration.as_ref()))?;
        let verified = SpaceContext::new(auth, space.scope, verified_budget)?;
        Ok((verified, registration))
    }

    pub(crate) async fn seal_attempt(
        &self,
        job: &JobExecution,
        scratch: Arc<ScratchDirectory>,
        name: &'static str,
        kind: ArchiveObjectKind,
        limit: u64,
        io: BlockingIo<'_>,
    ) -> Result<ArchiveObject, PortError> {
        let layout = self
            .0
            .artifacts
            .measure_upload(scratch, name, limit, io)
            .await?;
        let ctx = job.authorize().await?;
        self.0
            .store
            .reserve_archive_upload(
                &ctx,
                job.claim(),
                layout.id.clone(),
                kind.clone(),
                layout.bytes,
                self.0.artifacts.namespace,
            )
            .await?;
        self.0
            .artifacts
            .seal(job.scope(), kind, layout, io, Some(&self.0.store))
            .await
    }

    async fn import(
        &self,
        job: &JobExecution,
        source_id: &ArtifactId,
        scratch: Arc<ScratchDirectory>,
    ) -> Result<JobCompletionOutcome, PortError> {
        let ctx = job.authorize().await?;
        let root = self
            .0
            .store
            .read_space_with_budget(&ctx.scope().space_id, &ctx.budget)
            .await?
            .root_folder_id;
        let source = self.0.store.pinned_import_source(&ctx, job.claim()).await?;
        let mut progress = self.0.store.import_progress(&ctx, job.claim()).await?;
        let plan_path;
        if let Some(pinned) = &progress.plan {
            if pinned.source != *source_id || pinned.source_digest != source.digest {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            // A resumed import already pinned its sealed plan; skip re-materializing
            // the original source ZIP.
            plan_path = self.read_pinned_plan(job, &scratch, pinned).await?;
        } else {
            let archive = self
                .0
                .artifacts
                .materialize(&source, &scratch, "source.zip", job.io())
                .await?;
            let path = scratch.file("plan.sqlite");
            let preflight = scratch
                .run(job.io(), {
                    let path = path.clone();
                    let scope = job.scope().clone();
                    let id = job.claim().job.id.clone();
                    let limits = self.0.import_limits;
                    let digest = source.digest;
                    move |_, cancellation| {
                        Ok(prepare_import(
                            archive,
                            &path,
                            &scope,
                            &id,
                            digest,
                            limits,
                            cancellation,
                        ))
                    }
                })
                .await?;
            if let Err(failure) = preflight {
                return failure.outcome();
            }
            let entries =
                match bind_paths(&self.0.store, job, &scratch, path.clone(), root.clone()).await? {
                    Ok(entries) => entries,
                    Err(failure) => return failure.outcome(),
                };
            let object = self
                .seal_attempt(
                    job,
                    scratch.clone(),
                    "plan.sqlite",
                    ArchiveObjectKind::ImportPlan,
                    ArchiveStorage::plan_limit(),
                    job.io(),
                )
                .await?;
            let id = object.id.clone();
            let ctx = job.authorize().await?;
            progress = self
                .0
                .store
                .install_import_plan(
                    &ctx,
                    job.claim(),
                    PinnedImportPlan {
                        source: source.id,
                        source_digest: source.digest,
                        object,
                        entries,
                    },
                    job.commit_authority(),
                )
                .await?;
            let pinned = progress
                .plan
                .as_ref()
                .ok_or_else(|| invalid(ValidationReason::NotReady))?;
            if (cfg!(unix) || self.0.artifacts.is_cloud()) && pinned.object.id == id {
                plan_path = path;
            } else {
                plan_path = self.read_pinned_plan(job, &scratch, pinned).await?;
            }
        }
        let plan = progress
            .plan
            .ok_or_else(|| invalid(ValidationReason::NotReady))?;
        scratch
            .run(job.io(), {
                let plan_path = plan_path.clone();
                let scope = job.scope().clone();
                let id = job.claim().job.id.clone();
                let digest = plan.source_digest;
                let count = plan.entries;
                move |_, _| validate_plan(&plan_path, &scope, &id, digest, count)
            })
            .await?;
        self.apply_plan(job, &scratch, root, plan_path, progress.applied, &plan)
            .await?;
        Ok(JobCompletionOutcome::Succeeded {
            completed_units: plan.entries,
            total_units: Some(plan.entries),
            artifacts: Vec::new(),
            result_msgpack: None,
        })
    }

    async fn read_pinned_plan(
        &self,
        job: &JobExecution,
        scratch: &Arc<ScratchDirectory>,
        plan: &PinnedImportPlan,
    ) -> Result<PathBuf, PortError> {
        self.0
            .artifacts
            .materialize(&plan.object, scratch, "pinned.sqlite", job.io())
            .await?;
        Ok(scratch.file("pinned.sqlite"))
    }

    async fn apply_plan(
        &self,
        job: &JobExecution,
        scratch: &Arc<ScratchDirectory>,
        root: FolderId,
        path: PathBuf,
        mut applied: u64,
        plan: &PinnedImportPlan,
    ) -> Result<(), PortError> {
        let mut group_limit =
            self.0
                .store
                .import_write_group_limit()
                .min(if self.0.artifacts.is_cloud() {
                    CLOUD_IMPORT_GROUP_LIMIT
                } else {
                    LOCAL_IMPORT_GROUP_LIMIT
                });
        // A lost writer acknowledgement can mean either commit or rollback.
        // A new claim fences the old writer before we reload the pinned ordinal.
        // Halve the cap on every reclaim, stopping at one note.
        let reclaims = job.claim().attempts.saturating_sub(1);
        group_limit >>= reclaims.min(u64::from(group_limit.ilog2()));
        while applied < plan.entries {
            let batch = scratch
                .run(job.io(), {
                    let path = path.clone();
                    let root = root.clone();
                    move |_, cancellation| read_batch(&path, &root, applied + 1, cancellation)
                })
                .await?
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            match batch {
                ImportBatch::Folder(folder) => {
                    let ctx = job.authorize().await?;
                    self.0
                        .store
                        .apply_import_folder(
                            &ctx,
                            job.claim(),
                            plan.object.digest,
                            folder,
                            job.commit_authority(),
                        )
                        .await?;
                    applied += 1;
                    job.report_progress(applied, Some(plan.entries));
                }
                ImportBatch::Notes(notes) => {
                    let mut notes = notes.into_iter();
                    while notes.len() > 0 {
                        let ctx = job.authorize().await?;
                        let size = notes.len().min(group_limit);
                        let last = applied + size as u64;
                        let group = notes.by_ref().take(size).collect();
                        let result = self
                            .0
                            .store
                            .apply_import_notes(
                                ctx,
                                job.claim(),
                                plan.object.digest,
                                group,
                                job.commit_authority(),
                                job.blocking_pool(),
                            )
                            .await
                            .and_then(|outcomes| {
                                for outcome in outcomes {
                                    outcome?;
                                    applied += 1;
                                    job.report_progress(applied, Some(plan.entries));
                                }
                                Ok(())
                            });
                        if matches!(result, Err(PortError::DeadlineExceeded(_))) && size > 1 {
                            // Preparation shares a deadline across the group. The
                            // writer may already have committed a byte-limited prefix.
                            // Resume from the pinned plan, halving down to one item.
                            let ctx = job.authorize().await?;
                            let progress = self.0.store.import_progress(&ctx, job.claim()).await?;
                            if progress.plan.as_ref() != Some(plan)
                                || !(applied..=last).contains(&progress.applied)
                            {
                                return Err(invalid(ValidationReason::InvalidState));
                            }
                            applied = progress.applied;
                            job.report_progress(applied, Some(plan.entries));
                            group_limit = size / 2;
                            break;
                        }
                        result?;
                        tokio::task::yield_now().await;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        Ok(())
    }
}

impl ContentJobPort for ArchiveJobs {
    fn create_job(
        &self,
        ctx: SpaceContext,
        request: Mutation<ContentJobKind>,
    ) -> PortFuture<'_, Committed<ContentJob>> {
        match &request.input {
            ContentJobKind::Import { .. }
            | ContentJobKind::Export { .. }
            | ContentJobKind::ExportSpace { .. } => Box::pin(self.enqueue(ctx, request)),
            _ => self.0.store.create_job(ctx, request),
        }
    }

    fn get_job(&self, ctx: SpaceContext, job: JobId) -> PortFuture<'_, ContentJob> {
        self.0.store.get_job(ctx, job)
    }

    fn list_jobs(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<JobQuery, JobId>,
    ) -> PortFuture<'_, CursorPage<ContentJob, JobId>> {
        self.0.store.list_jobs(ctx, request)
    }

    fn cancel_job(
        &self,
        ctx: SpaceContext,
        request: Mutation<CancelJob>,
    ) -> PortFuture<'_, Committed<ContentJob>> {
        self.0.store.cancel_job(ctx, request)
    }
}

impl ArchiveOperation for ArchiveJobs {
    fn execute<'a>(&'a self, job: &'a JobExecution) -> PortFuture<'a, JobCompletionOutcome> {
        match &job.claim().job.kind {
            ContentJobKind::Import { artifact } => Box::pin(
                self.0
                    .artifacts
                    .with_scratch(job.io(), move |scratch| self.import(job, artifact, scratch)),
            ),
            ContentJobKind::Export { .. } | ContentJobKind::ExportSpace { .. } => {
                Box::pin(self.export(job))
            }
            _ => Box::pin(std::future::ready(Err(invalid(ValidationReason::NotReady)))),
        }
    }

    fn maintain<'a>(&'a self, shutdown: &'a Cancellation) -> PortFuture<'a, ()> {
        Box::pin(async move {
            while !shutdown.is_cancelled() {
                let _ = self.sweep_maintenance(shutdown).await;
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(MAINTENANCE_INTERVAL) => {}
                }
            }
            Ok(())
        })
    }
}

fn map_registration_cancel(
    err: PortError,
    caller_cancel: &Cancellation,
    registration: &dyn ArchiveRevocationLease,
) -> PortError {
    if matches!(err, PortError::Cancelled(_)) && !caller_cancel.is_cancelled() {
        registration.check().err().unwrap_or(err)
    } else {
        err
    }
}
