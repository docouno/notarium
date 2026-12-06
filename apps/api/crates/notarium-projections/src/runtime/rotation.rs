use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use notarium_canonical::codec::{
    cancelled_not_committed, deadline_not_committed, encode_msgpack, unknown_commit_outcome,
};
use notarium_core::{
    DomainError,
    auth::Space,
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::{ContentDigest, FolderId, ProjectionGeneration, SpaceSeq},
    model::HistoryScope,
    ports::{CallBudget, Cancellation},
};

use crate::derived::{GenerationControl, GenerationDescriptor};

use super::{Generation, ProjectionEngine, ProjectorRuntime, PublishedCut, apply, worker};

type Catalog = [(Space, HistoryScope, FolderId, SpaceSeq)];

pub(super) async fn start_generation(
    control: &GenerationControl,
    generation: ProjectionGeneration,
    spaces: &Catalog,
) -> Result<GenerationDescriptor, PortError> {
    let active = match control.active().await? {
        Some(active) => active,
        None => {
            let first = GenerationDescriptor {
                generation,
                publication_epoch: 1,
                cut_fingerprint: fingerprint(spaces)?,
            };
            if control.compare_and_swap(None, &first).await? {
                first
            } else {
                control.active().await?.ok_or_else(not_ready)?
            }
        }
    };
    Ok(active)
}

impl ProjectorRuntime {
    /// Builds the candidate while the active generation serves readers.
    pub async fn rotate(
        &mut self,
        candidate: ProjectionGeneration,
        budget: &CallBudget,
    ) -> Result<(), PortError> {
        if self.local_rotation.is_some() {
            let previous = self.finish_local_rotation().await;
            if self.descriptor.generation == candidate {
                // Rejoining after a dropped request is idempotent once active.
                if previous.as_ref().is_err_and(commit_unknown) {
                    return self.confirm_activation().await;
                }
                return previous;
            }
            if !self.engine.is_publication_serving() {
                return previous;
            }
        }
        if !self.engine.is_publication_serving() {
            return Err(not_ready());
        }
        if candidate == self.descriptor.generation {
            return self.confirm_activation().await;
        }
        if candidate != self.descriptor.generation.checked_next()? {
            return Err(DomainError::validation(ValidationReason::GenerationMismatch).into());
        }
        let stop = Cancellation::default();
        let previous = LocalWorker {
            stop: self.shutdown.clone(),
            worker: self.worker.take(),
        };
        let engine = Arc::clone(&self.engine);
        let descriptor = self.descriptor.clone();
        let caller = budget.clone();
        let task_stop = stop.clone();
        let owners = RuntimeOwners {
            _local_owner: self.local_owner.clone(),
            _pg_guard: self.postgres_runtime_guard.clone(),
        };
        let task = tokio::spawn(async move {
            // The cache owner survives cancellation/destruction of the API
            // object while an in-flight file operation is being resolved.
            rotate_local(
                engine, previous, descriptor, candidate, caller, task_stop, owners,
            )
            .await
        });
        self.local_rotation = Some(LocalRotation { stop, task });
        self.finish_local_rotation().await
    }

    async fn finish_local_rotation(&mut self) -> Result<(), PortError> {
        let Some(rotation) = &mut self.local_rotation else {
            return Ok(());
        };
        // Await through a reference. Dropping this request neither removes
        // the task nor consumes the worker and descriptor it will return.
        let completed = (&mut rotation.task).await;
        self.local_rotation = None;
        let outcome = completed.map_err(|_| {
            self.engine.close_publication_permanently();
            unknown_switch()
        })?;
        let LocalOutcome {
            mut worker,
            descriptor,
            reply,
        } = outcome;
        self.shutdown = worker.stop.clone();
        self.worker = worker.worker.take();
        self.descriptor = descriptor;
        reply
    }

    async fn confirm_activation(&self) -> Result<(), PortError> {
        if self.control.is_postgres() {
            let active = self.control.active().await.map_err(|_| unknown_switch())?;
            if active.as_ref() != Some(&self.descriptor) {
                return Err(unknown_switch());
            }
            return Ok(());
        }
        let observed = self
            .control
            .local_rotation_witness()
            .await
            .map_err(|_| unknown_switch())?;
        if observed.active.as_ref() != Some(&self.descriptor) || !observed.durable {
            return Err(unknown_switch());
        }
        Ok(())
    }

    pub(super) async fn finish_local_shutdown(&mut self) -> Result<(), PortError> {
        if let Some(rotation) = &self.local_rotation {
            rotation.cancel();
        }
        let result = self.finish_local_rotation().await;
        self.shutdown.cancel();
        match result {
            Err(PortError::Cancelled(_)) => Ok(()),
            result => result,
        }
    }
}

pub(super) struct LocalRotation {
    stop: Cancellation,
    task: tokio::task::JoinHandle<LocalOutcome>,
}

impl LocalRotation {
    pub(super) fn cancel(&self) {
        self.stop.cancel();
    }
}

struct LocalWorker {
    stop: Cancellation,
    worker: Option<tokio::task::JoinHandle<Result<(), PortError>>>,
}

impl LocalWorker {
    async fn stop(mut self) {
        self.stop.cancel();
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

impl Drop for LocalWorker {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.stop.cancel();
        }
    }
}

struct LocalOutcome {
    worker: LocalWorker,
    descriptor: GenerationDescriptor,
    reply: Result<(), PortError>,
}

struct LocalActivation {
    descriptor: GenerationDescriptor,
    reply: Result<(), PortError>,
}

#[derive(Clone)]
struct RuntimeOwners {
    _local_owner: Option<Arc<std::fs::File>>,
    _pg_guard: Option<Arc<crate::derived::PostgresRuntimeGuard>>,
}

async fn rotate_local(
    engine: Arc<ProjectionEngine>,
    previous: LocalWorker,
    old: GenerationDescriptor,
    candidate: ProjectionGeneration,
    mut budget: CallBudget,
    stop: Cancellation,
    owners: RuntimeOwners,
) -> LocalOutcome {
    // Keep ownership locks alive through candidate stop, drop, and
    // coordinator.cancel_candidate so a competing start cannot claim the same
    // cache root before this rotation cleans up its reservation.
    let _owners_hold = owners.clone();
    let started = Instant::now();
    let coordinator =
        match before_activation(&budget, &stop, engine.control.acquire_coordinator()).await {
            Ok(coordinator) => coordinator,
            Err(error) => {
                return LocalOutcome {
                    worker: previous,
                    descriptor: old,
                    reply: Err(error),
                };
            }
        };
    budget.remaining = budget.remaining.saturating_sub(started.elapsed());
    let started = Instant::now();
    let result = prepare_local(
        &engine,
        &coordinator,
        &old,
        candidate,
        &budget,
        stop.clone(),
        owners,
    )
    .await;
    let (candidate, reservation, worker) = match result {
        Ok(prepared) => prepared,
        Err(error) => {
            return LocalOutcome {
                worker: previous,
                descriptor: old,
                reply: Err(error),
            };
        }
    };
    budget.remaining = budget.remaining.saturating_sub(started.elapsed());
    match wait_for_handoff(
        &engine,
        &coordinator,
        &old,
        &candidate,
        &reservation,
        &budget,
        &stop,
    )
    .await
    {
        Ok(active) => {
            previous.stop().await;
            LocalOutcome {
                worker,
                descriptor: active.descriptor,
                reply: active.reply,
            }
        }
        Err(error) => {
            worker.stop().await;
            if !commit_unknown(&error) {
                engine
                    .known_generations
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&reservation.generation);
                drop(candidate);
                if let Err(error) =
                    cancel_candidate_recovering(&engine.control, &coordinator, &reservation).await
                {
                    // A failed cleanup is resumable at retry or at owner restart.
                    tracing::warn!(
                        error = error.code(),
                        "projection reservation cleanup deferred"
                    );
                }
            }
            engine
                .activation
                .send_modify(|revision| *revision = revision.wrapping_add(1));
            LocalOutcome {
                worker: previous,
                descriptor: old,
                reply: Err(error),
            }
        }
    }
}

async fn prepare_local(
    engine: &Arc<ProjectionEngine>,
    coordinator: &GenerationControl,
    old: &GenerationDescriptor,
    generation: ProjectionGeneration,
    budget: &CallBudget,
    stop: Cancellation,
    owners: RuntimeOwners,
) -> Result<(Arc<Generation>, GenerationDescriptor, LocalWorker), PortError> {
    let started = Instant::now();
    let discovery = engine.discovery.subscribe();
    let catalog = engine
        .canonical
        .subscribe_projection_catalog(&engine.projection_context)?;
    let spaces = engine
        .canonical
        .list_spaces(&engine.projection_context)
        .await?;
    let planned = GenerationDescriptor {
        generation,
        publication_epoch: old
            .publication_epoch
            .checked_add(1)
            .ok_or_else(|| DomainError::validation(ValidationReason::SequenceOverflow))?,
        cut_fingerprint: fingerprint(&spaces)?,
    };
    let reservation = match engine.control.candidate().await? {
        Some(current)
            if current.generation == planned.generation
                && current.publication_epoch == planned.publication_epoch =>
        {
            current
        }
        Some(_) => return Err(not_ready()),
        None => {
            if stop.is_cancelled() || budget.cancellation.is_cancelled() {
                return Err(handoff_cancelled());
            }
            let reserve_left = budget.remaining.saturating_sub(started.elapsed());
            if reserve_left.is_zero() {
                return Err(handoff_deadline());
            }
            match coordinator
                .reserve_candidate_bounded(
                    Some(old),
                    &planned,
                    reserve_left,
                    &stop,
                    &budget.cancellation,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => return Err(not_ready()),
                Err(error) => {
                    if engine.control.is_postgres() {
                        // Linearize directly on the coordinator session: if the
                        // session disconnected, its advisory lock was released
                        // and rotation must NOT continue unlocked.
                        let left = budget
                            .remaining
                            .saturating_sub(started.elapsed())
                            .min(Duration::from_secs(5));
                        let observed = match coordinator.coordinator_state_for_update(left).await {
                            Ok(state) => state,
                            Err(_) => {
                                // Coordinator session disconnected after a potentially
                                // committed reservation; recover and cancel so `planned`
                                // is not left stranded until process restart.
                                if let Err(cancel_error) = cancel_candidate_recovering(
                                    &engine.control,
                                    coordinator,
                                    &planned,
                                )
                                .await
                                {
                                    tracing::warn!(
                                        error = ?cancel_error,
                                        generation = planned.generation.get(),
                                        "failed to recover disconnected candidate reservation"
                                    );
                                }
                                return Err(error);
                            }
                        };
                        if observed.active.as_ref() != Some(old)
                            || observed.candidate.as_ref() != Some(&planned)
                        {
                            return Err(error);
                        }
                    } else {
                        let observed = engine.control.local_rotation_witness().await?;
                        if observed.active.as_ref() != Some(old)
                            || observed.candidate.as_ref() != Some(&planned)
                        {
                            return Err(error);
                        }
                    }
                }
            }
            planned
        }
    };
    // Reserve before creating files or a schema so reclamation sees the candidate.
    let active = engine.generation.load_full();
    let mut opening = budget.clone();
    opening.remaining = opening.remaining.saturating_sub(started.elapsed());
    let store = match before_activation(
        &opening,
        &stop,
        active
            .store
            .related_generation(&engine.cache_root, generation),
    )
    .await
    {
        Ok(store) => store,
        Err(error) => {
            if let Err(cancel_err) =
                cancel_candidate_recovering(&engine.control, coordinator, &reservation).await
            {
                tracing::warn!(
                    error = cancel_err.code(),
                    "projection reservation cleanup after open failure deferred"
                );
            }
            return Err(error);
        }
    };
    let candidate = Arc::new(Generation::new(store));
    engine
        .known_generations
        .write()
        .unwrap_or_else(|error| error.into_inner())
        .insert(reservation.generation, Arc::clone(&candidate));
    let worker_engine = Arc::clone(engine);
    let worker_candidate = Arc::clone(&candidate);
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move {
        let _owners = owners;
        worker::supervise(
            worker_engine,
            worker_candidate,
            spaces,
            catalog,
            discovery,
            worker_stop,
        )
        .await
    });
    Ok((
        candidate,
        reservation,
        LocalWorker {
            stop,
            worker: Some(worker),
        },
    ))
}

async fn before_activation<T>(
    budget: &CallBudget,
    stop: &Cancellation,
    operation: impl std::future::Future<Output = Result<T, PortError>>,
) -> Result<T, PortError> {
    if budget.remaining.is_zero() {
        return Err(handoff_deadline());
    }
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(handoff_cancelled()),
        _ = budget.cancellation.cancelled() => Err(handoff_cancelled()),
        result = tokio::time::timeout(budget.remaining, operation) => result.map_err(|_| handoff_deadline())?,
    }
}

async fn wait_for_handoff(
    engine: &ProjectionEngine,
    coordinator: &GenerationControl,
    old: &GenerationDescriptor,
    candidate: &Arc<Generation>,
    reservation: &GenerationDescriptor,
    budget: &CallBudget,
    stop: &Cancellation,
) -> Result<LocalActivation, PortError> {
    let started = Instant::now();
    let active = engine.generation.load_full();
    loop {
        let remaining = budget.remaining.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(handoff_deadline());
        }
        if stop.is_cancelled() || budget.cancellation.is_cancelled() {
            return Err(handoff_cancelled());
        }
        let catalog = engine
            .canonical
            .list_spaces(&engine.projection_context)
            .await?;
        if matching_cuts(&active, candidate, &catalog).is_some() {
            let publication = tokio::select! {
                _ = stop.cancelled() => return Err(handoff_cancelled()),
                _ = budget.cancellation.cancelled() => return Err(handoff_cancelled()),
                _ = tokio::time::sleep(remaining) => return Err(handoff_deadline()),
                lock = engine.publication.write() => lock,
            };
            let current = engine
                .canonical
                .list_spaces(&engine.projection_context)
                .await?;
            let exact = fingerprint(&catalog)?;
            if fingerprint(&current)? == exact
                && let Some(cuts) = matching_cuts(&active, candidate, &current)
                && cuts.iter().all(handoff_permit_matches)
            {
                if stop.is_cancelled() || budget.cancellation.is_cancelled() {
                    return Err(handoff_cancelled());
                }
                if started.elapsed() >= budget.remaining {
                    return Err(handoff_deadline());
                }
                let mut next = reservation.clone();
                next.cut_fingerprint = exact;
                let commit_remaining = budget.remaining.saturating_sub(started.elapsed());
                let reply = commit_rotation(
                    engine,
                    coordinator,
                    old,
                    &next,
                    budget,
                    commit_remaining,
                    stop,
                )
                .await?;
                apply::activate_generation(engine, candidate);
                drop(publication);
                // `activation` wakes every open `EventStream` to rebind and emit
                // its single authoritative `ResyncRequired` once the new Space
                // lookup is bound; emitting another one on the broadcast ring
                // would duplicate the signal.
                engine
                    .activation
                    .send_modify(|revision| *revision = revision.wrapping_add(1));
                return Ok(LocalActivation {
                    descriptor: next,
                    reply,
                });
            }
        }
        tokio::select! {
            _ = stop.cancelled() => return Err(handoff_cancelled()),
            _ = budget.cancellation.cancelled() => return Err(handoff_cancelled()),
            _ = tokio::time::sleep(remaining.min(Duration::from_millis(20))) => {}
        }
    }
}

pub(super) async fn commit_rotation(
    engine: &ProjectionEngine,
    coordinator: &GenerationControl,
    old: &GenerationDescriptor,
    next: &GenerationDescriptor,
    budget: &CallBudget,
    remaining: Duration,
    stop: &Cancellation,
) -> Result<Result<(), PortError>, PortError> {
    let deadline = Instant::now() + remaining;
    let uncertain = match coordinator
        .compare_and_swap_bounded(Some(old), next, remaining, stop, &budget.cancellation)
        .await
    {
        Ok(true) => return Ok(Ok(())),
        Ok(false) => not_ready(),
        Err(error) if commit_unknown(&error) => error,
        Err(error) => return Err(error),
    };
    loop {
        if engine.control.is_postgres() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || stop.is_cancelled() || budget.cancellation.is_cancelled() {
                engine.close_publication_permanently();
                return Err(unknown_switch());
            }
            let witness = tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    engine.close_publication_permanently();
                    return Err(unknown_switch());
                }
                _ = budget.cancellation.cancelled() => {
                    engine.close_publication_permanently();
                    return Err(unknown_switch());
                }
                _ = tokio::time::sleep_until(deadline.into()) => {
                    engine.close_publication_permanently();
                    return Err(unknown_switch());
                }
                result = engine.control.postgres_rotation_witness(left) => result,
            };
            match witness {
                Ok(observed) if observed.active.as_ref() == Some(next) => return Ok(Ok(())),
                Ok(observed) if observed.active.as_ref() == Some(old) => {
                    return Err(resolve_not_committed(uncertain));
                }
                Ok(_) => {
                    engine.close_publication_permanently();
                    return Err(unknown_switch());
                }
                Err(_) => {}
            }
        } else {
            match engine.control.local_rotation_witness().await {
                Ok(observed) if observed.active.as_ref() == Some(next) => {
                    // Match the local pointer to the installed file even if the
                    // directory still cannot confirm durable acknowledgement.
                    return Ok(if observed.durable {
                        Ok(())
                    } else {
                        Err(unknown_switch())
                    });
                }
                Ok(observed) if observed.active.as_ref() == Some(old) => {
                    return Err(resolve_not_committed(uncertain));
                }
                Ok(_) => {
                    engine.close_publication_permanently();
                    return Err(unknown_switch());
                }
                Err(_) => {}
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stop.is_cancelled() || budget.cancellation.is_cancelled() {
            engine.close_publication_permanently();
            return Err(unknown_switch());
        }
        tokio::select! {
            _ = stop.cancelled() => {
                engine.close_publication_permanently();
                return Err(unknown_switch());
            }
            _ = budget.cancellation.cancelled() => {
                engine.close_publication_permanently();
                return Err(unknown_switch());
            }
            _ = tokio::time::sleep(left.min(Duration::from_millis(50))) => {}
        }
    }
}

pub(super) fn commit_unknown(error: &PortError) -> bool {
    matches!(
        error,
        PortError::Unavailable(failure)
            | PortError::Internal(failure)
            | PortError::Cancelled(failure)
            | PortError::DeadlineExceeded(failure)
            if failure.effect() == CommitEffect::Unknown
    )
}

fn unknown_switch() -> PortError {
    unknown_commit_outcome(
        "projection_handoff",
        "local generation activation was not confirmed",
    )
}

/// Downgrades an initially-uncertain (`CommitEffect::Unknown`) CAS error once a
/// linearizing witness proves `active == Some(old)` so callers clean up the
/// aborted candidate generation and reservation instead of leaking it.
fn resolve_not_committed(error: PortError) -> PortError {
    if !commit_unknown(&error) {
        return error;
    }
    match error {
        PortError::Cancelled(_) => handoff_cancelled(),
        PortError::DeadlineExceeded(_) => handoff_deadline(),
        _ => PortError::Internal(
            OperationalFailure::new(
                ContentDigest::from_bytes(*blake3::hash(b"projection_handoff:rollback").as_bytes()),
                CommitEffect::NotCommitted,
                RetryAdvice::Never,
                false,
            )
            .expect("static failure classification"),
        ),
    }
}

fn handoff_cancelled() -> PortError {
    cancelled_not_committed("projection_handoff", "caller or projector cancelled")
}

fn handoff_deadline() -> PortError {
    deadline_not_committed(
        "projection_handoff",
        "candidate did not reach the active cut",
    )
}

fn matching_cuts(
    active: &Generation,
    candidate: &Generation,
    catalog: &Catalog,
) -> Option<Vec<Arc<PublishedCut>>> {
    let mut ready = true;
    let mut cuts = Vec::with_capacity(catalog.len());
    for (_, scope, _, seq) in catalog {
        let active_slot = active.slot(&scope.space_id)?;
        let candidate_slot = candidate.slot(&scope.space_id)?;
        let active = active_slot.admitted_cut()?;
        let candidate = candidate_slot.cut.load_full()?;
        if active.cut.scope != *scope
            || candidate.cut.scope != *scope
            || active.cut.projected_seq != *seq
            || candidate.cut.projected_seq != *seq
        {
            return None;
        }
        if active.watermark.graph_settled_seq != *seq {
            active_slot.align_graph.notify_one();
            ready = false;
            continue;
        }
        if *seq != SpaceSeq::ZERO && candidate.handoff_graph_source.as_ptr() != Arc::as_ptr(&active)
        {
            candidate_slot.align_graph.notify_one();
            ready = false;
            continue;
        }
        cuts.push(active);
    }
    ready.then_some(cuts)
}

fn handoff_permit_matches(cut: &Arc<PublishedCut>) -> bool {
    cut.live.try_read().ok().is_some_and(|permit| {
        permit.head() == cut.cut.projected_seq && permit.scope() == &cut.cut.scope
    })
}

pub(super) fn fingerprint(catalog: &Catalog) -> Result<ContentDigest, PortError> {
    let mut rows = catalog.to_vec();
    rows.sort_by(|left, right| left.1.cmp(&right.1));
    let bytes = encode_msgpack(&rows)?;
    Ok(ContentDigest::from_bytes(*blake3::hash(&bytes).as_bytes()))
}

pub(super) async fn cancel_candidate_recovering(
    control: &GenerationControl,
    coordinator: &GenerationControl,
    reservation: &GenerationDescriptor,
) -> Result<bool, PortError> {
    let cancel_budget = Duration::from_secs(5);
    let no_cancel = Cancellation::default();
    match coordinator
        .cancel_candidate_bounded(reservation, cancel_budget, &no_cancel, &no_cancel)
        .await
    {
        Ok(cancelled) => Ok(cancelled),
        Err(error) if control.is_postgres() => {
            let deadline = Instant::now() + cancel_budget;
            // Explicitly close the previous coordinator session within the
            // remaining recovery budget so its advisory lock is released before
            // attempting to acquire a fresh bounded coordinator session.
            coordinator
                .close_coordinator_bounded(tokio::time::Instant::now() + cancel_budget)
                .await;
            let mut backoff = Duration::from_millis(25);
            let fresh = loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(error);
                }
                match tokio::time::timeout(left, control.acquire_coordinator()).await {
                    Ok(Ok(fresh)) => break fresh,
                    Ok(Err(PortError::Domain(DomainError::ValidationFailed { diagnostic })))
                        if diagnostic.reason == ValidationReason::NotReady =>
                    {
                        let step = backoff.min(deadline.saturating_duration_since(Instant::now()));
                        if step.is_zero() {
                            return Err(error);
                        }
                        tokio::time::sleep(step).await;
                        backoff = (backoff * 2).min(Duration::from_millis(100));
                    }
                    Ok(Err(acquire_err)) => return Err(acquire_err),
                    Err(_) => return Err(error),
                }
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(error);
            }
            fresh
                .cancel_candidate_bounded(reservation, left, &no_cancel, &no_cancel)
                .await
        }
        Err(error) => Err(error),
    }
}

fn not_ready() -> PortError {
    DomainError::validation(ValidationReason::NotReady).into()
}

#[cfg(test)]
mod tests;
