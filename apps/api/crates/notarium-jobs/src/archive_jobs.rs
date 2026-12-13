use std::{path::PathBuf, sync::Arc, time::Duration};

use notarium_canonical::{
    CanonicalStore, JobCompletionOutcome, codec,
    peers::archive_import::{ArchiveObject, ArchiveObjectKind, PinnedImportPlan},
};
use notarium_control::service::ControlService;
use notarium_core::{
    DomainError,
    auth::JobDelegation,
    error::{PortError, ValidationReason},
    ids::{ArtifactId, FolderId},
    ports::{
        Cancellation, Committed, ContentJob, ContentJobKind, Mutation, PageLimit, PortFuture,
        RevocationLease, SpaceContext,
    },
};
use tokio::{io::AsyncRead, sync::Semaphore};

use crate::{
    ArchiveOperation, ArchiveRunner, ArchiveStorage, ImportLimits, JobExecution, JobWorkerConfig,
    artifacts::ScratchDirectory,
    import::{ImportBatch, bind_paths, prepare_import, read_batch, validate_plan},
    request_deadline::RequestDeadline,
    worker::{BlockingIo, command_budget},
};

const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);
// The Local writer is shared by all Spaces. Bound the time foreground
// edits can spend behind one group without changing the plan page size.
const LOCAL_IMPORT_GROUP_LIMIT: usize = 4;
// Remote preparation performs network I/O before the writer admits the group.
const CLOUD_IMPORT_GROUP_LIMIT: usize = 32;
const CONCURRENT_SOURCE_UPLOADS: usize = 2;

/// Library entry points for archive admission and execution. Transport owns
/// authentication, request deadlines and upload/download protocol.
pub struct ArchiveJobs {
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
        Ok(Self {
            store,
            control,
            artifacts,
            import_limits,
            source_uploads: Arc::new(Semaphore::new(CONCURRENT_SOURCE_UPLOADS)),
        })
    }

    pub fn runner(self: &Arc<Self>, config: JobWorkerConfig) -> Result<ArchiveRunner, PortError> {
        ArchiveRunner::new(
            self.store.clone(),
            self.control.clone(),
            self.clone(),
            config,
        )
    }

    pub async fn sweep_maintenance(&self, shutdown: &Cancellation) -> Result<(), PortError> {
        // Every stage observes shutdown before new work. Run the independent
        // stages in order even on failure, reporting the first error.
        let scratch = self.artifacts.reap_scratch(shutdown).await;
        scratch
            .and(self.reap_holds(shutdown).await)
            .and(self.reap_exports(shutdown).await)
            .and(self.reap_uploads(shutdown).await)
            .and(self.sweep_spaces(shutdown).await)
    }

    async fn reap_holds(&self, shutdown: &Cancellation) -> Result<(), PortError> {
        let mut hold = String::new();
        while let Some(after) = self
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
        let mut after = None;
        loop {
            let expired = self
                .store
                .expired_export_objects(
                    &command_budget(shutdown)?,
                    self.artifacts.namespace,
                    after.as_ref(),
                )
                .await?;
            if expired.is_empty() {
                return cleanup_error.map_or(Ok(()), Err);
            }
            for (cursor, descriptor) in expired {
                after = Some(cursor);
                let cleanup = async {
                    let descriptor = descriptor?;
                    self.artifacts
                        .retire_export(&descriptor.object, shutdown)
                        .await?;
                    self.store
                        .forget_expired_export(&command_budget(shutdown)?, &descriptor)
                        .await
                };
                if let Err(err) = cleanup.await {
                    cleanup_error.get_or_insert(err);
                }
            }
        }
    }

    async fn reap_uploads(&self, shutdown: &Cancellation) -> Result<(), PortError> {
        let mut cleanup_error = None;
        let mut after = None;
        loop {
            let page = self
                .store
                .take_abandoned_archive_uploads(
                    &command_budget(shutdown)?,
                    self.artifacts.namespace,
                    after.as_ref(),
                )
                .await?;
            if let Some(error) = page.failure {
                cleanup_error.get_or_insert(error);
            }
            for upload in page.uploads {
                let cleanup = async {
                    self.artifacts.retire_abandoned(&upload, shutdown).await?;
                    self.store
                        .finish_archive_upload_cleanup(&command_budget(shutdown)?, upload)
                        .await
                };
                if let Err(err) = cleanup.await {
                    cleanup_error.get_or_insert(err);
                }
            }
            let Some(next) = page.next else {
                return cleanup_error.map_or(Ok(()), Err);
            };
            after = Some(next);
        }
    }

    async fn sweep_spaces(&self, shutdown: &Cancellation) -> Result<(), PortError> {
        let mut cleanup_error = None;
        let mut after = None;
        loop {
            let scopes = self
                .store
                .archive_gc_scopes(
                    &command_budget(shutdown)?,
                    after.as_ref(),
                    PageLimit::new(64)?,
                )
                .await?;
            if scopes.is_empty() {
                return cleanup_error.map_or(Ok(()), Err);
            }
            for scope in scopes {
                after = Some(scope.space_id.clone());
                let budget = command_budget(shutdown)?;
                let sweep = async {
                    let space = self
                        .store
                        .read_space_with_budget(&scope.space_id, &budget)
                        .await?;
                    let mut next = None;
                    loop {
                        let page = self
                            .store
                            .sweep_archive_blob_gc(
                                &command_budget(shutdown)?,
                                &scope,
                                space.active_epoch,
                                next,
                            )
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
                if let Err(err) = sweep.await {
                    cleanup_error.get_or_insert(err);
                }
            }
        }
    }

    /// Seal an upload before it can be named by a runnable import. The returned
    /// identifier is opaque and can only be enqueued by the admitted principal.
    pub async fn stage_import(
        &self,
        ctx: SpaceContext,
        input: impl AsyncRead + Unpin,
    ) -> Result<ArtifactId, PortError> {
        let request = Self::archive_request(&ctx)?;
        let (mut ctx, registration) = self.fresh_writer(&ctx, &request).await?;
        let upload = self
            .source_uploads
            .clone()
            .try_acquire_owned()
            .map(Arc::new)
            .map_err(|_| invalid(ValidationReason::BudgetExceeded))?;
        let artifact = request
            .wait(self.artifacts.stage_source(
                ctx.scope(),
                input,
                self.import_limits.compressed_bytes,
                BlockingIo::Upload(&upload, &request.budget.cancellation),
                |id, bytes| {
                    let mut ctx = ctx.clone();
                    let request = &request;
                    let registration = &registration;
                    async move {
                        registration.check()?;
                        ctx.budget = request.remaining()?;
                        self.store
                            .reserve_archive_source_upload(
                                &ctx,
                                id,
                                bytes,
                                self.artifacts.namespace,
                            )
                            .await
                    }
                },
            ))
            .await?;
        registration.check()?;
        ctx.budget = request.remaining()?;
        let id = artifact.id.clone();
        self.store
            .finish_archive_source_upload(&ctx, artifact, registration)
            .await?;
        Ok(id)
    }

    pub async fn enqueue(
        &self,
        ctx: SpaceContext,
        request: Mutation<ContentJobKind>,
    ) -> Result<Committed<ContentJob>, PortError> {
        let deadline = Self::archive_request(&ctx)?;
        let (mut verified, registration) = self.fresh_writer(&ctx, &deadline).await?;
        // A revocation cancels the registration's child token. Keep waiting
        // for the writer's rollback unless the caller itself stops waiting.
        verified.budget.cancellation = ctx.budget.cancellation;
        self.store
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
    ) -> Result<(SpaceContext, Box<dyn RevocationLease>), PortError> {
        let delegation = JobDelegation::capture(ctx.auth(), ctx.scope())
            .ok_or_else(|| invalid(ValidationReason::InvalidAuthority))?;
        let (current, registration) = self
            .control
            .register_archive_job(deadline.remaining()?, &delegation)
            .await?;
        // Keep the original branch's live taint through the writer handoff.
        let auth = ctx.auth().intersect_current(current.auth())?;
        let space = self
            .store
            .read_space_with_budget(&ctx.scope().space_id, &deadline.remaining()?)
            .await?;
        space.scope.check(ctx.scope())?;
        registration.check()?;
        auth.authorize_job_write(&space.space, None)?;
        let verified = SpaceContext::new(auth, space.scope, deadline.remaining()?)?;
        Ok((verified, registration))
    }

    pub(crate) async fn seal_attempt(
        &self,
        job: &JobExecution,
        scratch: Arc<ScratchDirectory>,
        name: &'static str,
        kind: ArchiveObjectKind,
        limit: u64,
    ) -> Result<ArchiveObject, PortError> {
        let layout = self
            .artifacts
            .measure_upload(scratch, name, limit, job.io())
            .await?;
        let ctx = job.authorize().await?;
        self.store
            .reserve_archive_upload(
                &ctx,
                job.claim(),
                layout.id.clone(),
                kind.clone(),
                layout.bytes,
                self.artifacts.namespace,
            )
            .await?;
        self.artifacts
            .seal(job.scope(), kind, layout, job.io())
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
            .store
            .read_space_with_budget(&ctx.scope().space_id, &ctx.budget)
            .await?
            .root_folder_id;
        let source = self.store.pinned_import_source(&ctx, job.claim()).await?;
        let archive = self
            .artifacts
            .materialize(&source, &scratch, "source.zip", job.io())
            .await?;
        let mut progress = self.store.import_progress(&ctx, job.claim()).await?;
        let plan_path;
        if let Some(pinned) = &progress.plan {
            if pinned.source != *source_id || pinned.source_digest != source.digest {
                return Err(invalid(ValidationReason::InvalidDigest));
            }
            drop(archive);
            plan_path = self.read_pinned_plan(job, &scratch, pinned).await?;
        } else {
            let path = scratch.file("plan.sqlite");
            let preflight = scratch
                .run(job.io(), {
                    let path = path.clone();
                    let scope = job.scope().clone();
                    let id = job.claim().job.id.clone();
                    let limits = self.import_limits;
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
                match bind_paths(&self.store, job, &scratch, path.clone(), root.clone()).await {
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
                )
                .await?;
            let id = object.id.clone();
            let ctx = job.authorize().await?;
            progress = self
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
            if pinned.object.id == id {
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
            result_msgpack: Some(codec::encode_msgpack(&plan)?),
        })
    }

    async fn read_pinned_plan(
        &self,
        job: &JobExecution,
        scratch: &Arc<ScratchDirectory>,
        plan: &PinnedImportPlan,
    ) -> Result<PathBuf, PortError> {
        self.artifacts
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
            self.store
                .import_write_group_limit()
                .min(if self.artifacts.is_cloud() {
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
                    self.store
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
                            let progress = self.store.import_progress(&ctx, job.claim()).await?;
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

impl ArchiveOperation for ArchiveJobs {
    fn execute<'a>(&'a self, job: &'a JobExecution) -> PortFuture<'a, JobCompletionOutcome> {
        match &job.claim().job.kind {
            ContentJobKind::Import { artifact } => Box::pin(
                self.artifacts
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

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}
