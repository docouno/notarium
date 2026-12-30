use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use arc_swap::{ArcSwap, ArcSwapOption};
use notarium_canonical::{
    CanonicalStore, LiveSpaceHandle,
    codec::{cancelled_not_committed, deadline_not_committed, internal_not_committed},
};
use notarium_core::{
    DomainError,
    epoch::DataRoot,
    error::{PortError, ValidationReason},
    ids::*,
    model::{HistoryScope, SnapshotCut},
    ports::{CallBudget, Cancellation, MaintenanceContext, ServicePurpose, SpaceContext},
    query::FieldSchema,
};
use tokio::{
    sync::{Notify, broadcast, watch},
    task::JoinHandle,
};

use crate::{
    derived::{
        DerivedStore, GenerationControl, GenerationDescriptor, GenerationFiles, PostgresCacheOwner,
        PostgresRuntimeGuard, ProjectionWatermark,
    },
    index::{IndexView, L0Delta},
    mmap::{BaseIndexHandle, MmapPool},
};

mod apply;
mod backlinks;
#[cfg(any(test, feature = "test-support"))]
mod benchmark;
mod board_events;
#[cfg(test)]
mod checkpoint_tests;
mod erasure;
mod events;
mod folder_move;
mod graph_read;
mod graph_settle;
mod link_apply;
mod maintenance;
mod read;
pub(crate) mod records;
mod replay;
mod rotation;
mod worker;

pub use backlinks::{BacklinkOwnerEndpoint, BacklinkOwnerResolver};
#[cfg(feature = "test-support")]
pub use benchmark::{BenchmarkCheckpoint, BenchmarkMappedCheckpoint, ProjectionPause};
pub use events::SpaceEventBus;
pub use read::ProjectedNoteReadPort;

/// A node's configured PostgreSQL projection cache. Persist `expected_id`
/// outside the cache volume and supply it on every start, including after restart.
#[derive(Clone, Debug)]
pub struct PostgresProjectionCache {
    pub root: DataRoot,
    pub expected_id: String,
}

impl PostgresProjectionCache {
    /// Creates the identity of a new node cache. Provision once before starting
    /// a projector. An existing marker or generation requires its original ID.
    pub async fn provision(root: DataRoot) -> Result<Self, PortError> {
        let owner = PostgresCacheOwner::acquire(root.clone()).await?;
        let guard = owner.claim_runtime()?;
        if owner.cache_identity.get().is_some()
            || !GenerationFiles::inventory(owner.root()).await?.is_empty()
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let expected_id = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            initialize_cache_identity(owner.root(), true)
        })
        .await
        .map_err(checkpoint_error)??;
        Ok(Self { root, expected_id })
    }
}

#[derive(Clone)]
pub struct ProjectionConfig {
    pub max_open_spaces: NonZeroUsize,
    pub max_retained_reads: NonZeroUsize,
    pub retained_read_lifetime: Duration,
    pub backlink_owner_resolver: Option<Arc<dyn BacklinkOwnerResolver>>,
}

impl std::fmt::Debug for ProjectionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectionConfig")
            .field("max_open_spaces", &self.max_open_spaces)
            .field("max_retained_reads", &self.max_retained_reads)
            .field("retained_read_lifetime", &self.retained_read_lifetime)
            .field(
                "backlink_owner_resolver",
                &self.backlink_owner_resolver.is_some(),
            )
            .finish()
    }
}

impl ProjectionConfig {
    pub fn desktop() -> Self {
        Self {
            max_open_spaces: NonZeroUsize::new(64).unwrap(),
            ..Self::default()
        }
    }
}

impl Default for ProjectionConfig {
    fn default() -> Self {
        Self {
            max_open_spaces: NonZeroUsize::new(256).unwrap(),
            max_retained_reads: NonZeroUsize::new(128).unwrap(),
            retained_read_lifetime: Duration::from_secs(60),
            backlink_owner_resolver: None,
        }
    }
}

/// Owns the workers for a single installation. Readers use the engine facade.
pub struct ProjectorRuntime {
    engine: Arc<ProjectionEngine>,
    shutdown: Cancellation,
    worker: Option<JoinHandle<Result<(), PortError>>>,
    descriptor: GenerationDescriptor,
    control: GenerationControl,
    maintenance: Option<(Cancellation, JoinHandle<()>)>,
    local_owner: Option<Arc<std::fs::File>>,
    postgres_runtime_guard: Option<Arc<PostgresRuntimeGuard>>,
    local_rotation: Option<rotation::LocalRotation>,
    _board_provider: crate::board::BoardProviderRegistration,
}

impl ProjectorRuntime {
    /// Opens the reactor against an already opened derived generation. Reads stay
    /// closed while the initial canonical scope has no admitted published cut.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn start_for_test(
        canonical: CanonicalStore,
        projection_context: MaintenanceContext,
        derived: DerivedStore,
        cache_root: DataRoot,
        config: ProjectionConfig,
    ) -> Result<Self, PortError> {
        let initial = derived.generation();
        Self::start_with(
            canonical,
            projection_context,
            cache_root,
            maintenance::Source::Open(derived),
            initial,
            config,
        )
        .await
    }

    /// Opens the durable SQLite generation, or rebuilds an obsolete supported
    /// metadata format from canonical state before admitting readers.
    pub async fn start_sqlite(
        canonical: CanonicalStore,
        projection_context: MaintenanceContext,
        cache_root: DataRoot,
        initial: ProjectionGeneration,
        config: ProjectionConfig,
    ) -> Result<Self, PortError> {
        Self::start_with(
            canonical,
            projection_context,
            cache_root,
            maintenance::Source::Sqlite,
            initial,
            config,
        )
        .await
    }

    /// Opens the durable PostgreSQL generation with an explicitly provisioned
    /// persistent local mmap cache volume.
    pub async fn start_postgres(
        canonical: CanonicalStore,
        projection_context: MaintenanceContext,
        pool: sqlx::PgPool,
        schema_prefix: &str,
        cache: PostgresProjectionCache,
        initial: ProjectionGeneration,
        config: ProjectionConfig,
    ) -> Result<Self, PortError> {
        let source = maintenance::Source::Postgres {
            pool,
            schema_prefix: schema_prefix.to_owned(),
            expected_cache_id: Some(cache.expected_id),
        };
        Self::start_with(
            canonical,
            projection_context,
            cache.root,
            source,
            initial,
            config,
        )
        .await
    }

    /// Opens the durable PostgreSQL generation using an ephemeral local mmap
    /// cache directory (such as a stateless pod's `emptyDir`). Clears any
    /// leftover local cache files under the exclusive directory lock on boot
    /// and binds cleanup to the shared PostgreSQL control schema identity.
    pub async fn start_postgres_ephemeral(
        canonical: CanonicalStore,
        projection_context: MaintenanceContext,
        pool: sqlx::PgPool,
        schema_prefix: &str,
        cache_root: DataRoot,
        initial: ProjectionGeneration,
        config: ProjectionConfig,
    ) -> Result<Self, PortError> {
        let source = maintenance::Source::Postgres {
            pool,
            schema_prefix: schema_prefix.to_owned(),
            expected_cache_id: None,
        };
        Self::start_with(
            canonical,
            projection_context,
            cache_root,
            source,
            initial,
            config,
        )
        .await
    }

    async fn start_with(
        canonical: CanonicalStore,
        projection_context: MaintenanceContext,
        cache_root: DataRoot,
        source: maintenance::Source,
        initial: ProjectionGeneration,
        config: ProjectionConfig,
    ) -> Result<Self, PortError> {
        let started = Instant::now();
        projection_context
            .authority
            .require(ServicePurpose::Projection)?;
        let (expected_cache_id, ephemeral_pg_cache) = match &source {
            maintenance::Source::Postgres {
                expected_cache_id, ..
            } => (expected_cache_id.clone(), expected_cache_id.is_none()),
            _ => (None, false),
        };
        if let Some(expected) = &expected_cache_id {
            // Reject a missing or foreign mount before opening locks or creating directories.
            let root = cache_root.clone();
            let observed = tokio::task::spawn_blocking(move || read_cache_identity(&root))
                .await
                .map_err(checkpoint_error)??;
            if &observed != expected {
                return Err(DomainError::validation(ValidationReason::NotReady).into());
            }
        }
        let shutdown = Cancellation::default();
        let catalog = canonical.subscribe_projection_catalog(&projection_context)?;
        let spaces = canonical.list_spaces(&projection_context).await?;
        let control = source.control(&cache_root).await?;
        let local_owner = if control.is_postgres() {
            None
        } else {
            Some(GenerationFiles::owner(&cache_root).await?)
        };
        let (cache_root, postgres_cache_owner, postgres_runtime_guard) = if control.is_postgres() {
            let owner = PostgresCacheOwner::acquire(cache_root).await?;
            let guard = Arc::new(owner.claim_runtime()?);
            (owner.root().clone(), Some(owner), Some(guard))
        } else {
            let path = tokio::fs::canonicalize(cache_root.root())
                .await
                .map_err(checkpoint_error)?;
            (DataRoot::new(path), None, None)
        };
        if ephemeral_pg_cache
            && postgres_cache_owner
                .as_ref()
                .is_some_and(|o| o.cache_identity.get().is_none())
        {
            let clean_root = cache_root.clone();
            let clean_owner = postgres_cache_owner.clone();
            let clean_guard = postgres_runtime_guard.clone();
            tokio::task::spawn_blocking(move || {
                let _owner = clean_owner;
                let _guard = clean_guard;
                reset_ephemeral_cache_dir(&clean_root)
            })
            .await
            .map_err(checkpoint_error)??;
        }
        {
            let scratch_root = cache_root.clone();
            let scratch_local = local_owner.clone();
            let scratch_pg_owner = postgres_cache_owner.clone();
            let scratch_pg_guard = postgres_runtime_guard.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let _local = scratch_local;
                let _pg_owner = scratch_pg_owner;
                let _pg_guard = scratch_pg_guard;
                link_apply::sweep_scratch_dir(&scratch_root)
            })
            .await;
        }
        let identity_root = cache_root.clone();
        let identity_local = local_owner.clone();
        let identity_owner = postgres_cache_owner.clone();
        let identity_pg_guard = postgres_runtime_guard.clone();
        let cache_identity = tokio::task::spawn_blocking(move || {
            let _local = identity_local;
            let _pg_guard = identity_pg_guard;
            cache_identity(
                &identity_root,
                identity_owner.as_deref(),
                expected_cache_id.as_deref(),
            )
        })
        .await
        .map_err(checkpoint_error)??;
        let generation_cleanup = cache_cleanup(&cache_root);
        let coordinator = control.acquire_coordinator().await?;
        coordinator.clear_interrupted_rotation().await?;
        let maintenance::Selection {
            old: descriptor,
            store: derived,
            recovery,
        } = maintenance::select(
            &source,
            &cache_root,
            &control,
            &coordinator,
            local_owner.clone(),
            postgres_runtime_guard.clone(),
            initial,
            &spaces,
        )
        .await?;
        drop(source);
        let setup = async {
            let startup_scopes: Vec<HistoryScope> = spaces
                .iter()
                .map(|(_, scope, _, _)| scope.clone())
                .collect();
            derived.register_startup_scopes(&startup_scopes).await?;
            let generation = Arc::new(Generation::new(derived));
            let backlink_owners = OnceLock::new();
            if let Some(resolver) = config.backlink_owner_resolver {
                let _ = backlink_owners.set(resolver);
            }
            let engine = Arc::new(ProjectionEngine {
                canonical,
                projection_context,
                cache_root,
                cache_identity,
                postgres_cache_owner,
                control: control.clone(),
                pool: MmapPool::new(config.max_open_spaces),
                generation: ArcSwap::new(Arc::clone(&generation)),
                known_generations: RwLock::new(BTreeMap::from([(
                    generation.store.generation(),
                    Arc::clone(&generation),
                )])),
                generation_cleanup,
                publication: Arc::new(tokio::sync::RwLock::new(())),
                publication_state: AtomicU8::new(if recovery.is_some() {
                    PublicationState::Recovering as u8
                } else {
                    PublicationState::Serving as u8
                }),
                stopped: Cancellation::default(),
                activation: watch::channel(0).0,
                discovery: watch::channel(0).0,
                backlink_owners,
                space_events: RwLock::new(BTreeMap::new()),
                #[cfg(feature = "test-support")]
                path_refresh_work: Mutex::default(),
                reads: read::RetainedReads::new(
                    config.max_retained_reads,
                    config.retained_read_lifetime,
                ),
            });
            let board_provider = crate::board::register_board_provider(&engine)?;
            Ok::<_, PortError>((engine, generation, board_provider))
        }
        .await;
        let (engine, generation, board_provider) = match setup {
            Ok(ready) => ready,
            Err(error) => {
                if let Some(lease) = recovery {
                    lease.cancel().await;
                }
                return Err(error);
            }
        };
        let worker_engine = Arc::clone(&engine);
        let worker_stop = shutdown.clone();
        let worker_owner = local_owner.clone();
        let worker_pg_guard = postgres_runtime_guard.clone();
        let worker_discovery = engine.discovery.subscribe();
        let worker = tokio::spawn(async move {
            let _owner = worker_owner;
            let _pg_guard = worker_pg_guard;
            worker::supervise(
                worker_engine,
                generation,
                spaces,
                catalog,
                worker_discovery,
                worker_stop,
            )
            .await
        });
        let mut runtime = Self {
            engine,
            shutdown,
            worker: Some(worker),
            descriptor,
            control,
            maintenance: None,
            local_owner,
            postgres_runtime_guard,
            local_rotation: None,
            _board_provider: board_provider,
        };
        if let Some(mut lease) = recovery {
            let candidate = lease
                .candidate()
                .expect("recovery lease always carries a reserved candidate")
                .clone();
            let mut budget = runtime.engine.projection_context.budget.clone();
            budget.remaining = budget.remaining.saturating_sub(started.elapsed());
            let recovered = match maintenance::recover_generation(
                &runtime.engine,
                &coordinator,
                &runtime.descriptor,
                &candidate,
                &budget,
                &runtime.shutdown,
            )
            .await
            {
                Ok(recovered) => recovered,
                Err(error) => {
                    // Retain ownership locks across shutdown until the reserved
                    // candidate has been cancelled so a competing startup cannot
                    // reuse the cache root and have its reservation cancelled.
                    let _local_owner_hold = runtime.local_owner.clone();
                    let _pg_guard_hold = runtime.postgres_runtime_guard.clone();
                    let _ = runtime.shutdown().await;
                    if rotation::commit_unknown(&error) {
                        lease.disarm();
                    } else {
                        lease.cancel().await;
                    }
                    return Err(error);
                }
            };
            lease.disarm();
            runtime.descriptor = recovered;
            runtime.engine.finish_startup_recovery();
        }
        let stop = Cancellation::default();
        let engine = Arc::clone(&runtime.engine);
        let maintenance_stop = stop.clone();
        let maintenance_owner = runtime.local_owner.clone();
        let maintenance_pg_guard = runtime.postgres_runtime_guard.clone();
        let task = tokio::spawn(async move {
            let _owner = maintenance_owner;
            let _pg_guard = maintenance_pg_guard;
            maintenance::supervise(engine, maintenance_stop).await;
        });
        runtime.maintenance = Some((stop, task));
        Ok(runtime)
    }

    pub fn engine(&self) -> Arc<ProjectionEngine> {
        Arc::clone(&self.engine)
    }

    pub async fn shutdown(mut self) -> Result<(), PortError> {
        self.engine.close_admissions();
        self.shutdown.cancel();
        if let Some((stop, _)) = &self.maintenance {
            stop.cancel();
        }
        let rotation = self.finish_local_shutdown().await;
        let worker_result = if let Some(worker) = self.worker.take() {
            match worker.await {
                Ok(result) => result,
                Err(e) => Err(internal_not_committed(
                    "projection_supervisor",
                    e.to_string(),
                )),
            }
        } else {
            Ok(())
        };
        let maintenance_result = if let Some((_, maintenance)) = self.maintenance.take() {
            maintenance
                .await
                .map_err(|e| internal_not_committed("projection_maintenance", e.to_string()))
        } else {
            Ok(())
        };
        worker_result?;
        maintenance_result?;
        rotation
    }
}

impl Drop for ProjectorRuntime {
    fn drop(&mut self) {
        self.engine.close_admissions();
        self.shutdown.cancel();
        if let Some(rotation) = &self.local_rotation {
            rotation.cancel();
        }
        if let Some((stop, _)) = &self.maintenance {
            stop.cancel();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeliveryAdmission {
    /// Serving generation must remain open and equal to this exact generation.
    Generation(ProjectionGeneration),
    /// Serving generation must remain open (any active serving generation).
    Current,
    /// Continuation of an already-opened read/cursor: generation rotation may
    /// proceed, while permanent publication close / shutdown fails closed.
    Continuation,
}

pub(crate) struct DeliveryGuard<'a> {
    _publication: Option<tokio::sync::RwLockReadGuard<'a, ()>>,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PublicationState {
    Recovering = 0,
    Serving = 1,
    Closed = 2,
}

/// Structural, note listing, graph and board reads over the published cut.
pub struct ProjectionEngine {
    canonical: CanonicalStore,
    projection_context: MaintenanceContext,
    cache_root: DataRoot,
    cache_identity: String,
    postgres_cache_owner: Option<Arc<PostgresCacheOwner>>,
    control: GenerationControl,
    pool: MmapPool,
    generation: ArcSwap<Generation>,
    known_generations: RwLock<BTreeMap<ProjectionGeneration, Arc<Generation>>>,
    generation_cleanup: Arc<GenerationCleanup>,
    publication: Arc<tokio::sync::RwLock<()>>,
    publication_state: AtomicU8,
    stopped: Cancellation,
    activation: watch::Sender<u64>,
    discovery: watch::Sender<u64>,
    backlink_owners: OnceLock<Arc<dyn BacklinkOwnerResolver>>,
    space_events: RwLock<BTreeMap<SpaceId, SpaceEventChannel>>,
    #[cfg(feature = "test-support")]
    path_refresh_work: Mutex<(usize, Duration)>,
    reads: read::RetainedReads,
}

struct Generation {
    store: DerivedStore,
    spaces: RwLock<BTreeMap<SpaceId, Arc<SpaceSlot>>>,
    slot_added: Notify,
}

impl Generation {
    fn new(store: DerivedStore) -> Self {
        Self {
            store,
            spaces: RwLock::new(BTreeMap::new()),
            slot_added: Notify::new(),
        }
    }

    fn slot(&self, space: &SpaceId) -> Option<Arc<SpaceSlot>> {
        self.spaces
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(space)
            .cloned()
    }

    fn detach_slot(&self, space: &SpaceId) -> Option<Arc<SpaceSlot>> {
        let slot = self
            .spaces
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(space)?;
        slot.history_ended.cancel();
        Some(slot)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn ensure_slot(&self, space: &SpaceId) -> Arc<SpaceSlot> {
        if let Some(slot) = self.slot(space) {
            return slot;
        }
        let slot = self
            .spaces
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .entry(space.clone())
            .or_default()
            .clone();
        self.slot_added.notify_waiters();
        slot
    }

    /// Atomically returns an attached slot bound to `scope`, replacing and
    /// cancelling any stale/detached/mismatched-incarnation slot (for example
    /// after a worker panic + Space restore) before publishing the new slot.
    fn ensure_slot_for_scope(
        &self,
        scope: &HistoryScope,
    ) -> (Arc<SpaceSlot>, Option<Arc<SpaceSlot>>) {
        let mut spaces = self.spaces.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = spaces.get(&scope.space_id)
            && !existing.is_detached()
        {
            match existing.scope.get() {
                Some(bound) if bound == scope => {
                    return (Arc::clone(existing), None);
                }
                None if existing.cut.load_full().is_none() => {
                    // Reuse a pre-armed (unbound, cut-free) slot created before
                    // the Space materialized, binding `scope` atomically under
                    // `self.spaces.write()` before any cut can be published.
                    existing.bind_scope(scope);
                    let slot = Arc::clone(existing);
                    drop(spaces);
                    self.slot_added.notify_waiters();
                    return (slot, None);
                }
                _ => {}
            }
        }
        let previous = spaces.remove(&scope.space_id);
        if let Some(old) = &previous {
            old.history_ended.cancel();
        }
        let fresh = Arc::new(SpaceSlot::default());
        fresh.bind_scope(scope);
        spaces.insert(scope.space_id.clone(), Arc::clone(&fresh));
        drop(spaces);
        self.slot_added.notify_waiters();
        (fresh, previous)
    }

    /// Detaches any slots in `self.spaces` whose Space is no longer present in
    /// `active` (including slots orphaned by a prior worker panic or exit),
    /// while preserving pre-armed unbound cut-free test slots awaiting initial
    /// Space materialization.
    fn detach_orphaned_slots(
        &self,
        active: &BTreeMap<SpaceId, HistoryScope>,
    ) -> Vec<(Option<HistoryScope>, Arc<SpaceSlot>)> {
        let mut spaces = self.spaces.write().unwrap_or_else(|e| e.into_inner());
        let orphaned_ids: Vec<SpaceId> = spaces
            .iter()
            .filter(|(id, slot)| {
                slot.is_detached()
                    || match slot.scope.get() {
                        Some(bound) => active.get(*id) != Some(bound),
                        None => slot.cut.load_full().is_some(),
                    }
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut detached = Vec::with_capacity(orphaned_ids.len());
        for id in orphaned_ids {
            if let Some(slot) = spaces.remove(&id) {
                slot.history_ended.cancel();
                let scope = slot.scope.get().cloned();
                detached.push((scope, slot));
            }
        }
        detached
    }
}

#[derive(Default)]
struct SpaceSlot {
    scope: std::sync::OnceLock<HistoryScope>,
    cut: ArcSwapOption<PublishedCut>,
    history_ended: Cancellation,
    lookup_bound: AtomicBool,
    progress: watch::Sender<u64>,
    checkpoint: Notify,
    align_graph: Notify,
    repair: Notify,
    #[cfg(any(test, feature = "test-support"))]
    benchmark_pause: benchmark::PauseSlot,
    #[cfg(any(test, feature = "test-support"))]
    bucketed_list_for_test: Mutex<Option<String>>,
}

impl SpaceSlot {
    fn is_detached(&self) -> bool {
        self.history_ended.is_cancelled()
    }

    fn check_attached(&self) -> Result<(), PortError> {
        if self.is_detached() {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        Ok(())
    }

    fn admitted_cut(&self) -> Option<Arc<PublishedCut>> {
        if self.lookup_bound.load(Ordering::Acquire) && !self.is_detached() {
            self.cut.load_full()
        } else {
            None
        }
    }

    fn bind_scope(&self, scope: &HistoryScope) {
        let _ = self.scope.set(scope.clone());
    }

    fn replace(&self, cut: Option<Arc<PublishedCut>>) {
        if let Some(published) = &cut {
            self.bind_scope(&published.cut.scope);
        }
        self.cut.store(cut);
        self.progress
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    fn request_repair(&self, base: &BaseIndexHandle) -> bool {
        let current = self.cut.load();
        if !current
            .as_ref()
            .is_some_and(|cut| cut.base.shares_lease(base))
            || !base.request_repair()
        {
            return false;
        }
        self.repair.notify_one();
        true
    }

    fn clear_if_current(&self, cut: &Arc<PublishedCut>) -> bool {
        let expected = Some(Arc::clone(cut));
        let previous = self.cut.compare_and_swap(&expected, None);
        if !previous
            .as_ref()
            .is_some_and(|previous| Arc::ptr_eq(previous, cut))
        {
            return false;
        }
        self.progress
            .send_modify(|revision| *revision = revision.wrapping_add(1));
        true
    }
}

/// Schema declarations shared by publications until a schema edit or recovery.
pub(crate) struct PublishedFields {
    declarations: BTreeMap<String, FieldSchema>,
    retained_bytes: usize,
}

impl PublishedFields {
    fn new(declarations: BTreeMap<String, FieldSchema>) -> Self {
        // Include a conservative allowance for the map's partially occupied
        // nodes and their child pointers, as well as each owned field name.
        let retained_bytes = 512
            + declarations
                .keys()
                .map(|key| 128 + key.capacity())
                .sum::<usize>();
        Self {
            declarations,
            retained_bytes,
        }
    }
}

impl std::ops::Deref for PublishedFields {
    type Target = BTreeMap<String, FieldSchema>;

    fn deref(&self) -> &Self::Target {
        &self.declarations
    }
}

#[derive(Clone)]
pub(crate) struct PublishedCut {
    /// Serving cut whose complete graph partition this private cut has adopted.
    handoff_graph_source: Weak<PublishedCut>,
    slot: Weak<SpaceSlot>,
    pub(crate) cut: SnapshotCut,
    pub(crate) watermark: ProjectionWatermark,
    pub(crate) root_folder_id: FolderId,
    pub(crate) store: DerivedStore,
    pub(crate) fields: Arc<PublishedFields>,
    pub(crate) live: LiveSpaceHandle,
    pub(crate) base: BaseIndexHandle,
    pub(crate) delta: Arc<L0Delta>,
}

type BoardNoticeSlot = Mutex<Option<board_events::BoardNoticeData>>;
type SpaceEventSlot = Mutex<Option<notarium_core::ports::SpaceEvent>>;

#[derive(Default)]
struct EventScrubState {
    board_notices: Vec<(HistoryIncarnation, SpaceSeq, Weak<BoardNoticeSlot>)>,
    space_events: Vec<(HistoryIncarnation, SpaceSeq, Weak<SpaceEventSlot>)>,
    scrub_floors: BTreeMap<HistoryIncarnation, SpaceSeq>,
}

type EventScrubRegistry = Arc<Mutex<EventScrubState>>;

struct SpaceEventChannel {
    sender: broadcast::Sender<events::QueuedEvent>,
    scrub: EventScrubRegistry,
}

impl SpaceEventChannel {
    fn new() -> Self {
        Self {
            sender: broadcast::channel(256).0,
            scrub: Arc::new(Mutex::new(EventScrubState::default())),
        }
    }

    fn track_board_notice(
        scrub: &EventScrubRegistry,
        scope: &HistoryScope,
        seq: SpaceSeq,
        notice: &board_events::ScrubbableBoardNotice,
    ) {
        let mut state = scrub
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .scrub_floors
            .get(&scope.incarnation)
            .is_some_and(|&floor| seq <= floor)
        {
            notice.clear();
        } else {
            state
                .board_notices
                .retain(|(_, _, weak)| weak.strong_count() > 0);
            state
                .board_notices
                .push((scope.incarnation, seq, notice.downgrade()));
        }
    }

    fn track_space_event(
        scrub: &EventScrubRegistry,
        scope: &HistoryScope,
        seq: SpaceSeq,
        event: &events::ScrubbableSpaceEvent,
    ) {
        let mut state = scrub
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .scrub_floors
            .get(&scope.incarnation)
            .is_some_and(|&floor| seq <= floor)
        {
            event.clear();
        } else {
            state
                .space_events
                .retain(|(_, _, weak)| weak.strong_count() > 0);
            state
                .space_events
                .push((scope.incarnation, seq, event.downgrade()));
        }
    }

    fn scrub_through(scrub: &EventScrubRegistry, scope: &HistoryScope, through: SpaceSeq) {
        let mut state = scrub
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .scrub_floors
            .entry(scope.incarnation)
            .and_modify(|floor| *floor = (*floor).max(through))
            .or_insert(through);
        state.board_notices.retain(|(inc, seq, weak)| {
            let Some(slot) = weak.upgrade() else {
                return false;
            };
            if *inc == scope.incarnation && *seq <= through {
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                false
            } else {
                true
            }
        });
        state.space_events.retain(|(inc, seq, weak)| {
            let Some(slot) = weak.upgrade() else {
                return false;
            };
            if *inc == scope.incarnation && *seq <= through {
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                false
            } else {
                true
            }
        });
    }
}

impl ProjectionEngine {
    pub(super) fn notify_discovery(&self) {
        self.discovery
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    pub(super) fn publication_state(&self) -> PublicationState {
        match self.publication_state.load(Ordering::Acquire) {
            0 => PublicationState::Recovering,
            1 => PublicationState::Serving,
            _ => PublicationState::Closed,
        }
    }

    pub(super) fn is_publication_serving(&self) -> bool {
        !self.stopped.is_cancelled() && self.publication_state() == PublicationState::Serving
    }

    pub(super) fn is_publication_open_for_workers(&self) -> bool {
        !self.stopped.is_cancelled() && self.publication_state() != PublicationState::Closed
    }

    pub(super) fn finish_startup_recovery(&self) {
        let _ = self.publication_state.compare_exchange(
            PublicationState::Recovering as u8,
            PublicationState::Serving as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.activation
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    pub(super) fn close_publication_permanently(&self) {
        self.publication_state
            .store(PublicationState::Closed as u8, Ordering::Release);
        self.reads.close_and_clear();
        self.activation
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn close_publication_permanently_for_test(&self) {
        self.close_publication_permanently();
    }

    pub(super) fn admissions_permanently_closed(&self) -> bool {
        self.stopped.is_cancelled() || self.publication_state() == PublicationState::Closed
    }

    // A gate may belong to another canonical owner. Only the requesting
    // projector knows when its publication closes. Keep the same wait (and
    // deadline) through ordinary activation changes and interrupt it on close.
    async fn await_admission<T>(
        &self,
        wait: impl Future<Output = Result<T, PortError>>,
    ) -> Result<T, PortError> {
        let mut activation = self.activation.subscribe();
        tokio::select! {
            biased;
            _ = activation.wait_for(|_| self.admissions_permanently_closed()) => Err(read::not_ready()),
            result = wait => result,
        }
    }

    fn close_admissions(&self) {
        self.close_publication_permanently();
        self.stopped.cancel();
    }

    pub(super) fn checkpoint_path(
        &self,
        generation: ProjectionGeneration,
        space: &SpaceId,
        seq: SpaceSeq,
        file_nonce: &str,
    ) -> Option<PathBuf> {
        if file_nonce.len() != 32
            || !file_nonce
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        Some(
            self.cache_root
                .space_fast_index_with_nonce(generation, space, seq, file_nonce),
        )
    }

    fn subscribe_space_events(&self, space: &SpaceId) -> broadcast::Receiver<events::QueuedEvent> {
        if let Some(channel) = self
            .space_events
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(space)
        {
            return channel.sender.subscribe();
        }
        let mut channels = self
            .space_events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        channels
            .entry(space.clone())
            .or_insert_with(SpaceEventChannel::new)
            .sender
            .subscribe()
    }

    fn has_event_subscribers(&self, space: &SpaceId) -> bool {
        self.space_events
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(space)
            .is_some_and(|channel| channel.sender.receiver_count() > 0)
    }

    pub(super) fn erasure_floor(&self, scope: &HistoryScope) -> SpaceSeq {
        let fence_floor = self
            .canonical
            .live_visibility_fence()
            .required_erasure_seq(scope);
        let scrub = {
            let channels = self
                .space_events
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            channels
                .get(&scope.space_id)
                .map(|channel| Arc::clone(&channel.scrub))
        };
        let Some(scrub) = scrub else {
            return fence_floor;
        };
        let state = scrub
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let local_floor = state
            .scrub_floors
            .get(&scope.incarnation)
            .copied()
            .unwrap_or(SpaceSeq::ZERO);
        local_floor.max(fence_floor)
    }

    fn send_space_event(&self, space: &SpaceId, event: events::QueuedEvent) {
        let channel = {
            let channels = self
                .space_events
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            channels
                .get(space)
                .filter(|channel| channel.sender.receiver_count() > 0)
                .map(|channel| (channel.sender.clone(), Arc::clone(&channel.scrub)))
        };
        if let Some((sender, scrub)) = channel {
            match &event {
                events::QueuedEvent::Board(notice) => {
                    SpaceEventChannel::track_board_notice(
                        &scrub,
                        &notice.scope,
                        notice.seq,
                        &notice.data,
                    );
                }
                events::QueuedEvent::Space {
                    scope,
                    seq,
                    scrubbable,
                    event: slot,
                    ..
                } if *scrubbable => {
                    SpaceEventChannel::track_space_event(&scrub, scope, *seq, slot);
                }
                _ => {}
            }
            let _ = sender.send(event);
        }
    }

    pub(super) fn scrub_space_events(&self, scope: &HistoryScope, through: SpaceSeq) {
        let scrub = {
            let channels = self
                .space_events
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            channels
                .get(&scope.space_id)
                .map(|channel| Arc::clone(&channel.scrub))
        }
        .unwrap_or_else(|| {
            let mut channels = self
                .space_events
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Arc::clone(
                &channels
                    .entry(scope.space_id.clone())
                    .or_insert_with(SpaceEventChannel::new)
                    .scrub,
            )
        });
        SpaceEventChannel::scrub_through(&scrub, scope, through);
    }

    fn prune_event_channels(&self) {
        let active = self.generation.load();
        let mut channels = self
            .space_events
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        channels.retain(|space, channel| {
            channel.sender.receiver_count() > 0 || active.slot(space).is_some()
        });
    }

    pub(crate) fn canonical(&self) -> &CanonicalStore {
        &self.canonical
    }

    pub(crate) fn projection_context(&self) -> MaintenanceContext {
        self.projection_context.clone()
    }

    pub(crate) fn projection_context_for(&self, ctx: &SpaceContext) -> MaintenanceContext {
        MaintenanceContext {
            authority: self.projection_context.authority.clone(),
            budget: ctx.budget.clone(),
        }
    }

    pub(crate) fn live_handle(&self, scope: &HistoryScope) -> Result<LiveSpaceHandle, PortError> {
        if !self
            .generation
            .load()
            .slot(&scope.space_id)
            .is_some_and(|slot| slot.lookup_bound.load(Ordering::Acquire))
        {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        self.canonical.live_visibility_fence().space(scope)
    }

    pub(crate) async fn live_handle_async(
        &self,
        scope: &HistoryScope,
        budget: &CallBudget,
    ) -> Result<LiveSpaceHandle, PortError> {
        if !self
            .generation
            .load()
            .slot(&scope.space_id)
            .is_some_and(|slot| slot.lookup_bound.load(Ordering::Acquire))
        {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        let fence = self.canonical.live_visibility_fence();
        self.await_admission(fence.read_space(scope, budget)).await
    }

    pub(crate) fn published_cut(
        &self,
        scope: &HistoryScope,
    ) -> Result<Arc<PublishedCut>, PortError> {
        let _admission = self
            .publication
            .try_read()
            .map_err(|_| DomainError::validation(ValidationReason::NotReady))?;
        if !self.is_publication_serving() {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        let generation = self.generation.load();
        let cut = generation
            .slot(&scope.space_id)
            .and_then(|slot| slot.admitted_cut())
            .ok_or_else(|| {
                self.notify_discovery();
                DomainError::validation(ValidationReason::NotReady)
            })?;
        if cut.cut.scope != *scope {
            match self.canonical.live_visibility_fence().space(scope) {
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch =>
                {
                    return Err(DomainError::validation(
                        ValidationReason::HistoryIncarnationMismatch,
                    )
                    .into());
                }
                Ok(_) | Err(_) => {
                    self.notify_discovery();
                    return Err(DomainError::validation(ValidationReason::NotReady).into());
                }
            }
        }
        let required_erasure = self
            .canonical
            .live_visibility_fence()
            .required_erasure_seq(scope);
        if cut.cut.projected_seq < required_erasure {
            return Err(DomainError::validation(ValidationReason::NotReady).into());
        }
        Ok(cut)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn open_index(&self, cut: &PublishedCut) -> Result<IndexView, PortError> {
        let base = cut
            .base
            .open(&self.pool)
            .map_err(|error| self.handle_open_index_error(cut, error))?;
        Ok(IndexView::new(base, Arc::clone(&cut.delta)))
    }

    pub(crate) async fn open_index_async(
        &self,
        cut: &PublishedCut,
    ) -> Result<IndexView, PortError> {
        let base = cut
            .base
            .open_async(&self.pool)
            .await
            .map_err(|error| self.handle_open_index_error(cut, error))?;
        Ok(IndexView::new(base, Arc::clone(&cut.delta)))
    }

    fn handle_open_index_error(
        &self,
        cut: &PublishedCut,
        error: crate::index::IndexError,
    ) -> PortError {
        if cut
            .slot
            .upgrade()
            .is_some_and(|slot| !slot.is_detached() && slot.request_repair(&cut.base))
        {
            tracing::debug!(error = %error, "projection checkpoint repair requested");
            DomainError::validation(ValidationReason::NotReady).into()
        } else {
            DomainError::validation(ValidationReason::CursorStale).into()
        }
    }

    pub(crate) fn active_generation(&self) -> ProjectionGeneration {
        self.generation.load().store.generation()
    }

    pub(crate) fn admit_delivery(
        &self,
        mode: DeliveryAdmission,
    ) -> Result<DeliveryGuard<'_>, PortError> {
        match mode {
            DeliveryAdmission::Generation(generation) => {
                let admission = self
                    .publication
                    .try_read()
                    .map_err(|_| DomainError::validation(ValidationReason::NotReady))?;
                if !self.is_publication_serving()
                    || self.generation.load().store.generation() != generation
                {
                    return Err(DomainError::validation(ValidationReason::NotReady).into());
                }
                Ok(DeliveryGuard {
                    _publication: Some(admission),
                })
            }
            DeliveryAdmission::Current => {
                let admission = self
                    .publication
                    .try_read()
                    .map_err(|_| DomainError::validation(ValidationReason::NotReady))?;
                if !self.is_publication_serving() {
                    return Err(DomainError::validation(ValidationReason::NotReady).into());
                }
                Ok(DeliveryGuard {
                    _publication: Some(admission),
                })
            }
            DeliveryAdmission::Continuation => {
                if self.admissions_permanently_closed() {
                    return Err(DomainError::validation(ValidationReason::NotReady).into());
                }
                Ok(DeliveryGuard { _publication: None })
            }
        }
    }

    /// Acquires the canonical live permit BEFORE validating publication
    /// admission and (optionally) the active Space head, enforcing the
    /// `LiveSpaceHandle -> publication` lock order across all async read paths.
    pub(crate) async fn finalize_delivery(
        &self,
        live: &LiveSpaceHandle,
        budget: &CallBudget,
        mode: DeliveryAdmission,
        expected_head: Option<SpaceSeq>,
    ) -> Result<(notarium_canonical::LiveReadPermit, DeliveryGuard<'_>), PortError> {
        let permit = self.await_admission(live.read(budget)).await?;
        let guard = self.admit_delivery(mode)?;
        if let Some(head) = expected_head {
            if permit.space().lifecycle != notarium_core::auth::SpaceLifecycle::Active {
                return Err(DomainError::ResourceNotFound.into());
            }
            if permit.head() != head {
                return Err(DomainError::validation(ValidationReason::CursorStale).into());
            }
        }
        Ok((permit, guard))
    }

    pub fn event_bus(self: &Arc<Self>) -> SpaceEventBus {
        SpaceEventBus::new(self)
    }

    pub fn note_reads(self: &Arc<Self>) -> ProjectedNoteReadPort {
        ProjectedNoteReadPort::new(Arc::clone(self))
    }

    pub async fn wait_for_projected(
        &self,
        scope: &HistoryScope,
        seq: SpaceSeq,
        budget: &CallBudget,
    ) -> Result<SnapshotCut, PortError> {
        Ok(self
            .wait_for_cut(scope, seq, budget, budget.remaining)
            .await?
            .cut
            .clone())
    }

    async fn wait_for_cut(
        &self,
        scope: &HistoryScope,
        seq: SpaceSeq,
        budget: &CallBudget,
        maximum: Duration,
    ) -> Result<Arc<PublishedCut>, PortError> {
        let started = Instant::now();
        let mut activation = self.activation.subscribe();
        loop {
            if budget.cancellation.is_cancelled() {
                return Err(cancelled_not_committed(
                    "projection_wait",
                    "caller cancelled",
                ));
            }
            if self.admissions_permanently_closed() {
                return Err(DomainError::validation(ValidationReason::NotReady).into());
            }
            let required = seq.max(
                self.canonical
                    .live_visibility_fence()
                    .required_erasure_seq(scope),
            );
            let generation = self.generation.load_full();
            let Some(slot) = generation.slot(&scope.space_id) else {
                // Do not materialize phantom `SpaceSlot` entries for arbitrary or
                // unauthorized Space IDs; wait for catalog discovery instead.
                let slot_added = generation.slot_added.notified();
                tokio::pin!(slot_added);
                slot_added.as_mut().enable();
                self.notify_discovery();
                if generation.slot(&scope.space_id).is_some() {
                    continue;
                }
                let remaining = maximum
                    .min(budget.remaining)
                    .saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(deadline_not_committed(
                        "projection_wait",
                        "projected cut unavailable",
                    ));
                }
                tokio::select! {
                    _ = budget.cancellation.cancelled() => {
                        return Err(cancelled_not_committed("projection_wait", "caller cancelled"));
                    }
                    _ = self.stopped.cancelled() => {
                        return Err(DomainError::validation(ValidationReason::NotReady).into());
                    }
                    _ = tokio::time::sleep(remaining) => {
                        return Err(deadline_not_committed("projection_wait", "projected cut unavailable"));
                    }
                    _ = &mut slot_added => {}
                    _ = activation.changed() => {}
                }
                continue;
            };
            let mut progress = slot.progress.subscribe();
            if slot.is_detached() {
                continue;
            }
            let mut scope_mismatch = false;
            let mut pending_live = None;
            let publication_contended = match self.publication.try_read() {
                Ok(_admission) => {
                    if self.admissions_permanently_closed() {
                        return Err(DomainError::validation(ValidationReason::NotReady).into());
                    }
                    if self.is_publication_serving() {
                        if generation.store.generation()
                            != self.generation.load().store.generation()
                        {
                            continue;
                        }
                        if let Some(cut) = slot.admitted_cut() {
                            if cut.cut.scope != *scope {
                                scope_mismatch = true;
                            } else if cut.cut.projected_seq >= required
                                && !cut.base.repair_pending()
                            {
                                // Drain revokes this exact gate and may already have
                                // removed the history's process-local erasure floor.
                                if let Ok(permit) = cut.live.try_read() {
                                    if cut.cut.projected_seq >= permit.required_erasure_seq() {
                                        return Ok(cut);
                                    }
                                } else {
                                    pending_live = Some(cut);
                                }
                            }
                        }
                    }
                    false
                }
                Err(_) => true,
            };
            let mut remaining = maximum
                .min(budget.remaining)
                .saturating_sub(started.elapsed());
            if remaining.is_zero() {
                if scope_mismatch
                    && matches!(
                        self.canonical.live_visibility_fence().space(scope),
                        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                            if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
                    )
                {
                    return Err(DomainError::validation(
                        ValidationReason::HistoryIncarnationMismatch,
                    )
                    .into());
                }
                return Err(deadline_not_committed(
                    "projection_wait",
                    "projected cut unavailable",
                ));
            }
            if scope_mismatch || pending_live.is_some() {
                let verify_budget = CallBudget {
                    remaining,
                    ..budget.clone()
                };
                let fence = self.canonical.live_visibility_fence();
                let verified = tokio::select! {
                    _ = self.stopped.cancelled() => {
                        return Err(DomainError::validation(ValidationReason::NotReady).into());
                    }
                    _ = activation.changed() => continue,
                    _ = slot.history_ended.cancelled() => continue,
                    result = async {
                        match &pending_live {
                            Some(cut) => cut.live.read(&verify_budget).await,
                            None => fence.read_verified_for_projection(scope, &verify_budget).await,
                        }
                    } => result,
                };
                if pending_live.is_some() {
                    // A concurrent publication, invalidation or purge may have
                    // changed the candidate while we waited without admission.
                    if slot.lookup_bound.load(Ordering::Acquire)
                        && required >= fence.required_erasure_seq(scope)
                    {
                        verified?;
                    }
                    continue;
                }
                match verified {
                    Err(error)
                        if matches!(
                            &error,
                            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                                if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
                        ) =>
                    {
                        return Err(error);
                    }
                    Err(error @ (PortError::Cancelled(_) | PortError::DeadlineExceeded(_))) => {
                        return Err(error);
                    }
                    Ok(_) | Err(_) => {
                        self.notify_discovery();
                        if slot.is_detached() {
                            continue;
                        }
                        remaining = maximum
                            .min(budget.remaining)
                            .saturating_sub(started.elapsed());
                        if remaining.is_zero() {
                            return Err(deadline_not_committed(
                                "projection_wait",
                                "projected cut unavailable",
                            ));
                        }
                    }
                }
            }
            tokio::select! {
                _ = budget.cancellation.cancelled() => {
                    return Err(cancelled_not_committed("projection_wait", "caller cancelled"));
                }
                _ = self.stopped.cancelled() => {
                    return Err(DomainError::validation(ValidationReason::NotReady).into());
                }
                _ = tokio::time::sleep(remaining) => {
                    return Err(deadline_not_committed("projection_wait", "projected cut unavailable"));
                }
                _ = slot.history_ended.cancelled() => {}
                _ = self.publication.read(), if publication_contended => {}
                result = progress.changed() => {
                    result.map_err(|_| DomainError::validation(ValidationReason::NotReady))?;
                }
                _ = activation.changed() => {}
            }
        }
    }

    pub(crate) async fn wait_for_board_cut(
        &self,
        ctx: &SpaceContext,
        seq: Option<SpaceSeq>,
    ) -> Result<Option<Arc<PublishedCut>>, PortError> {
        let Some(target) = seq else {
            return self.published_cut(ctx.scope()).map(Some);
        };
        match self
            .wait_for_cut(ctx.scope(), target, &ctx.budget, Duration::from_millis(25))
            .await
        {
            Ok(cut) if cut.cut.projected_seq == target => Ok(Some(cut)),
            Ok(_) | Err(PortError::DeadlineExceeded(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Clears leftover local cache state under an exclusively locked ephemeral
/// PostgreSQL cache root while preserving the live owner lock file.
fn reset_ephemeral_cache_dir(root: &DataRoot) -> Result<(), PortError> {
    use std::fs;
    let v1 = root.root().join("v1");
    let entries = match fs::read_dir(&v1) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(checkpoint_error(err)),
    };
    for entry in entries {
        let entry = entry.map_err(checkpoint_error)?;
        let name = entry.file_name();
        if name.to_str() == Some("projection_checkpoint.lock") {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(checkpoint_error)?;
        if meta.is_dir() {
            fs::remove_dir_all(&path).map_err(checkpoint_error)?;
        } else {
            fs::remove_file(&path).map_err(checkpoint_error)?;
        }
    }
    Ok(())
}

fn checkpoint_error(error: impl std::fmt::Display) -> PortError {
    internal_not_committed("projection_checkpoint", error.to_string())
}

type GenerationCleanup = tokio::sync::Mutex<()>;

fn cache_cleanup(cache_root: &DataRoot) -> Arc<GenerationCleanup> {
    // An abandoned blocking publication can outlive its runtime. A restart
    // of the same cache must still serialize cleanup with that operation.
    static CLEANUP: Mutex<BTreeMap<PathBuf, Weak<GenerationCleanup>>> = Mutex::new(BTreeMap::new());
    let mut caches = CLEANUP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(guard) = caches.get(cache_root.root()).and_then(Weak::upgrade) {
        return guard;
    }
    caches.retain(|_, value| value.strong_count() != 0);
    let guard = Arc::new(GenerationCleanup::new(()));
    caches.insert(cache_root.root().to_owned(), Arc::downgrade(&guard));
    guard
}

// The shared PostgreSQL checkpoint registry distinguishes each cache directory.
// Publish the identity once so a restart can attest its own immutable files.
fn cache_identity(
    root: &DataRoot,
    owner: Option<&PostgresCacheOwner>,
    expected: Option<&str>,
) -> Result<String, PortError> {
    let id =
        if expected.is_some() || owner.is_some_and(|owner| owner.cache_identity.get().is_some()) {
            read_cache_identity(root)?
        } else {
            initialize_cache_identity(root, false)?
        };
    if expected.is_some_and(|expected| expected != id) {
        return Err(DomainError::validation(ValidationReason::NotReady).into());
    }
    if let Some(owner) = owner
        && owner.cache_identity.get_or_init(|| id.clone()) != &id
    {
        return Err(DomainError::validation(ValidationReason::NotReady).into());
    }
    Ok(id)
}

fn initialize_cache_identity(root: &DataRoot, create_new: bool) -> Result<String, PortError> {
    use std::{fs, io::Write};
    let directory = root.root().join("v1");
    fs::create_dir_all(&directory).map_err(checkpoint_error)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&directory, fs::Permissions::from_mode(0o700));
    }
    let path = directory.join("projection_cache_id");
    if path.try_exists().map_err(checkpoint_error)? {
        if create_new {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        return read_cache_identity(root);
    }
    let value = hex::encode(notarium_canonical::codec::csprng_16()?);
    let staging = directory.join(format!(".projection-cache-{value}"));
    #[cfg(unix)]
    let mut file = {
        use rustix::fs::{Mode, OFlags, open};
        fs::File::from(
            open(
                &staging,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(std::io::Error::from)
            .map_err(checkpoint_error)?,
        )
    };
    #[cfg(not(unix))]
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)
        .map_err(checkpoint_error)?;
    let result = (|| -> Result<(), std::io::Error> {
        file.write_all(value.as_bytes())?;
        file.sync_all()?;
        match fs::hard_link(&staging, &path) {
            Ok(()) => {}
            Err(error) if !create_new && error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        #[cfg(unix)]
        {
            fs::File::open(&directory)?.sync_all()?;
            if create_new {
                // Provisioning may have just created v1 on the selected volume.
                fs::File::open(root.root())?.sync_all()?;
            }
        }
        Ok(())
    })();
    drop(file);
    let _ = fs::remove_file(staging);
    result.map_err(checkpoint_error)?;
    if create_new {
        Ok(value)
    } else {
        read_cache_identity(root)
    }
}

// Erasure must inspect the mounted cache without creating a new identity.
fn read_cache_identity(root: &DataRoot) -> Result<String, PortError> {
    use std::{fs, io::Read};

    let path = root.root().join("v1/projection_cache_id");
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        fs::File::from(
            open(
                &path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)
            .map_err(checkpoint_error)?,
        )
    };
    #[cfg(not(unix))]
    let file = {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(OPEN_REPARSE_POINT);
        }
        options.open(&path).map_err(checkpoint_error)?
    };
    let meta = file.metadata().map_err(checkpoint_error)?;
    let invalid = || DomainError::validation(ValidationReason::InvalidState);
    if !meta.is_file() || meta.len() != 32 {
        return Err(invalid().into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(invalid().into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return Err(invalid().into());
        }
    }
    let mut value = String::new();
    file.take(33)
        .read_to_string(&mut value)
        .map_err(checkpoint_error)?;
    if value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid().into());
    }
    Ok(value)
}

#[cfg(test)]
mod event_scrub_tests {
    use super::*;
    use crate::nota::{NotaDescriptor, SourceScope, ViewKind, ViewSource};
    use notarium_core::ports::{BoardDelta, GroupCount, GroupKey, ViewRef};
    use notarium_core::query::{FieldFilterAstV1, Predicate, SortSpec};
    use notarium_core::value::ScalarValue;

    fn sample_descriptor(tag: &str) -> Arc<NotaDescriptor> {
        Arc::new(NotaDescriptor {
            kind: ViewKind::Board,
            source: ViewSource {
                scope: SourceScope::Space,
                folder: None,
                recursive: true,
                classes: std::collections::BTreeSet::from([
                    notarium_core::classes::DocClass::UserDoc,
                ]),
                tags: std::collections::BTreeSet::from([tag.to_owned()]),
            },
            filter: FieldFilterAstV1 {
                version: 1,
                predicate: Predicate::All(Vec::new()),
            },
            sort: SortSpec::default(),
            group_by: Some("status".into()),
            date_field: None,
            columns: Vec::new(),
            presentation: std::collections::BTreeMap::new(),
        })
    }

    #[test]
    fn scrub_space_events_clears_queued_and_late_board_notices_in_ram() {
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([7; 16]),
            incarnation: HistoryIncarnation::from_bytes([8; 16]),
        };
        let channel = SpaceEventChannel::new();
        let make_published = |seq: u64| {
            let view = ViewRef {
                note: NoteId::from_bytes([1; 16]),
                key: ViewKey::from_bytes([2; 16]),
            };
            board_events::ScrubbableBoardNotice::new(board_events::test_board_notice_data(
                view.clone(),
                board_events::BoardNoticePayload::Published(BoardDelta {
                    scope: scope.clone(),
                    seq: SpaceSeq::new(seq).unwrap(),
                    view,
                    groups: vec![GroupCount {
                        group: GroupKey::Value(ScalarValue::String("todo".into())),
                        count: 1,
                    }],
                    ranks: vec![(NoteId::from_bytes([3; 16]), "000001".into())],
                }),
            ))
        };
        let make_lazy = || {
            let view = ViewRef {
                note: NoteId::from_bytes([4; 16]),
                key: ViewKey::from_bytes([5; 16]),
            };
            board_events::ScrubbableBoardNotice::new(board_events::test_board_notice_data(
                view,
                board_events::BoardNoticePayload::Lazy {
                    descriptor: sample_descriptor("secret-board-tag"),
                    budget: 64,
                },
            ))
        };

        let queued_published = make_published(5);
        SpaceEventChannel::track_board_notice(
            &channel.scrub,
            &scope,
            SpaceSeq::new(5).unwrap(),
            &queued_published,
        );
        let queued_lazy = make_lazy();
        SpaceEventChannel::track_board_notice(
            &channel.scrub,
            &scope,
            SpaceSeq::new(6).unwrap(),
            &queued_lazy,
        );
        assert!(queued_published.clone_data().is_some());
        assert!(queued_lazy.clone_data().is_some());

        let queued_space = events::ScrubbableSpaceEvent::new(notarium_core::ports::SpaceEvent {
            scope: scope.clone(),
            seq: SpaceSeq::new(5).unwrap(),
            kind: notarium_core::ports::SpaceEventKind::Job(notarium_core::ports::ContentJob {
                id: notarium_core::ids::JobId::from_bytes([7; 16]),
                kind: notarium_core::ports::ContentJobKind::Backup,
                state: notarium_core::ports::JobState::Running,
                completed_units: 0,
                total_units: None,
                lease: notarium_core::ids::LeaseEpoch::new(1).unwrap(),
                import_diagnostic: None,
                artifacts: Vec::new(),
            }),
        });
        SpaceEventChannel::track_space_event(
            &channel.scrub,
            &scope,
            SpaceSeq::new(5).unwrap(),
            &queued_space,
        );
        assert!(queued_space.clone_event().is_some());

        // Purge/redaction at seq 10 must immediately clear queued published, lazy,
        // and space payloads in RAM before any subscriber polls.
        SpaceEventChannel::scrub_through(&channel.scrub, &scope, SpaceSeq::new(10).unwrap());
        assert!(
            queued_published.clone_data().is_none(),
            "queued Published BoardNotice must be scrubbed in RAM immediately on erasure"
        );
        assert!(
            queued_lazy.clone_data().is_none(),
            "queued Lazy BoardNotice descriptor and metadata must be scrubbed in RAM immediately"
        );
        assert!(
            queued_space.clone_event().is_none(),
            "queued SpaceEvent payload must be scrubbed in RAM immediately on erasure"
        );

        // Late notice at seq 9 <= floor 10 must be cleared on enqueue; newer seq 11 must survive.
        let late_notice = make_published(9);
        SpaceEventChannel::track_board_notice(
            &channel.scrub,
            &scope,
            SpaceSeq::new(9).unwrap(),
            &late_notice,
        );
        let late_lazy = make_lazy();
        SpaceEventChannel::track_board_notice(
            &channel.scrub,
            &scope,
            SpaceSeq::new(10).unwrap(),
            &late_lazy,
        );
        let newer_notice = make_published(11);
        SpaceEventChannel::track_board_notice(
            &channel.scrub,
            &scope,
            SpaceSeq::new(11).unwrap(),
            &newer_notice,
        );
        assert!(late_notice.clone_data().is_none());
        assert!(late_lazy.clone_data().is_none());
        assert!(newer_notice.clone_data().is_some());
    }

    #[tokio::test]
    async fn hydrate_erasure_scrubs_events_unlinks_checkpoints_and_preserves_post_purge_reads() {
        use crate::index::FastIndexBuilder;
        use crate::mmap::IndexIdentity;
        use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
        use notarium_core::{
            auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
            classes::DocClass,
            epoch::DataRoot,
            model::LifecycleMask,
            ports::{
                CallBudget, Cancellation, CreateNote, MaintenanceContext, Mutation, NoteQuery,
                NoteWritePort, PageLimit, Preconditions, ServiceAuthority, ServicePurpose,
                SpaceContext,
            },
            query::{FieldFilterAstV1, Predicate, ReadRequest, SortSpec},
            receipt::{AwaitWatermarks, CausalBasis, CommandIdentity},
        };
        use std::collections::{BTreeMap, BTreeSet};

        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).unwrap();
        let path =
            std::env::temp_dir().join(format!("notarium-hydrate-erasure-{}", hex::encode(raw)));
        std::fs::create_dir_all(&path).unwrap();
        let root = DataRoot::new(&path);

        let (canonical, canonical_rt) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes(raw),
            root.clone(),
        ))
        .await
        .unwrap();
        let make_budget = || CallBudget {
            request: RequestId::from_bytes([0xD5; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(10),
        };
        let runtime = ProjectorRuntime::start_sqlite(
            canonical.clone(),
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Projection),
                budget: make_budget(),
            },
            root.clone(),
            ProjectionGeneration::new(1).unwrap(),
            ProjectionConfig::default(),
        )
        .await
        .unwrap();
        let engine = runtime.engine();

        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([0xD1; 16]),
            incarnation: HistoryIncarnation::from_bytes([0xD2; 16]),
        };
        let actor = PrincipalId::from_bytes([0xD3; 16]);
        canonical
            .create_space(CreateSpaceSpec {
                space_id: scope.space_id.clone(),
                incarnation: scope.incarnation,
                root_folder_id: FolderId::from_bytes([0xD4; 16]),
                slug: "hydrate-erasure".into(),
                kind: SpaceKind::Personal,
                owner: actor.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let owner = SpaceContext::new(
            EngineAuthContext::for_human(VerifiedHuman::attest(
                actor.clone(),
                GrantId::from_bytes([0xD6; 16]),
                BTreeMap::from([(
                    scope.space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                )]),
                false,
            )),
            scope.clone(),
            make_budget(),
        )
        .unwrap();

        let mut receipts = Vec::new();
        let mut note_ids = Vec::new();
        for idx in 0u8..2 {
            let note_id = NoteId::from_bytes([0xE0 + idx; 16]);
            note_ids.push(note_id.clone());
            let committed = canonical
                .create_note(
                    owner.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: scope.clone(),
                            actor: actor.clone(),
                            key: CommandKey::from_bytes([0xE0 + idx; 16]),
                            hash: ContentDigest::from_bytes([0xE0 + idx; 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: CreateNote {
                            note: note_id,
                            parent: None,
                            slug: format!("note-{idx}"),
                            class: DocClass::UserDoc,
                            carrier: format!("# Note {idx}\nBody.\n"),
                            folder_page: false,
                        },
                    },
                )
                .await
                .unwrap();
            receipts.push(committed.receipt);
        }

        let make_query = || NoteQuery {
            folder: None,
            recursive: true,
            classes: BTreeSet::from([DocClass::UserDoc]),
            lifecycle: LifecycleMask::Active,
            filter: FieldFilterAstV1 {
                version: 1,
                predicate: Predicate::All(Vec::new()),
            },
            tag: None,
            sort: SortSpec::default(),
            limit: PageLimit::new(1).unwrap(),
        };

        // Wait deterministically for the projection cut at seq 2 before opening the
        // pre-purge paginated read (`CausalBasis::Await` intentionally falls back to
        // an incomplete page after 50ms under heavy parallel test load).
        let seq_before = receipts.last().unwrap().seq();
        engine
            .wait_for_cut(&scope, seq_before, &make_budget(), Duration::from_secs(5))
            .await
            .unwrap();

        // Open a paginated read at seq 2 so `engine.reads` retains a pre-purge cursor
        // and the Space slot has already published a live cut.
        let page_before = engine
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: make_query(),
                    causal: CausalBasis::Await(AwaitWatermarks::from_receipts(receipts.clone())),
                },
            )
            .await
            .unwrap();
        let pre_purge_cursor = page_before
            .children
            .next
            .expect("pre-purge paginated read retains cursor");

        // Create a third note at seq 3 and open a post-purge cursor at seq 3.
        let note_3 = NoteId::from_bytes([0xE2; 16]);
        let committed_3 = canonical
            .create_note(
                owner.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([0xE2; 16]),
                        hash: ContentDigest::from_bytes([0xE2; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: note_3,
                        parent: None,
                        slug: "note-2".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Note 2\nBody.\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        let through_seq = committed_3.receipt.seq();
        let cut_at_through = engine
            .wait_for_cut(&scope, through_seq, &make_budget(), Duration::from_secs(5))
            .await
            .unwrap();
        // Open a cursor at `projected_seq >= through` whose base checkpoint is still `< through`
        // (pinning a pre-purge checkpoint `.mmap`); `hydrate_erasure` must evict it from RAM.
        let page_stale_base = engine
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: make_query(),
                    causal: CausalBasis::Await(AwaitWatermarks::from_receipts(vec![
                        committed_3.receipt.clone(),
                    ])),
                },
            )
            .await
            .unwrap();
        let stale_base_cursor = page_stale_base
            .children
            .next
            .expect("pre-checkpoint at-cutoff read retains cursor");
        let checkpointed_at_through =
            apply::checkpoint(&engine, &cut_at_through, false, &Cancellation::default())
                .await
                .unwrap();
        engine
            .generation
            .load()
            .slot(&scope.space_id)
            .unwrap()
            .replace(Some(checkpointed_at_through));
        let page_at_through = engine
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: make_query(),
                    causal: CausalBasis::Await(AwaitWatermarks::from_receipts(vec![
                        committed_3.receipt,
                    ])),
                },
            )
            .await
            .unwrap();
        let post_purge_cursor = page_at_through
            .children
            .next
            .expect("at-cutoff paginated read retains cursor");

        // Plant a pre-purge checkpoint `.mmap` at seq 2 (< through_seq) for the active
        // generation while the Space slot already has a published cut.
        let active_store = engine.generation.load().store.clone();
        let stale_checkpoint_path = root.space_fast_index_with_nonce(
            active_store.generation(),
            &scope.space_id,
            SpaceSeq::new(2).unwrap(),
            "00000000000000000000000000000002",
        );
        std::fs::create_dir_all(stale_checkpoint_path.parent().unwrap()).unwrap();
        let (stale_handle, _) = FastIndexBuilder::default()
            .publish(
                &stale_checkpoint_path,
                IndexIdentity {
                    generation: active_store.generation(),
                    scope: scope.clone(),
                    seq: SpaceSeq::new(2).unwrap(),
                },
            )
            .unwrap();
        drop(stale_handle);
        assert!(
            stale_checkpoint_path.exists(),
            "pre-purge checkpoint file must exist before hydrate_erasure"
        );

        // Track both Published and Lazy BoardNotices at seq 2 on the Space's SpaceEventChannel.
        let view = ViewRef {
            note: note_ids[0].clone(),
            key: ViewKey::from_bytes([2; 16]),
        };
        let queued_published =
            board_events::ScrubbableBoardNotice::new(board_events::test_board_notice_data(
                view.clone(),
                board_events::BoardNoticePayload::Published(BoardDelta {
                    scope: scope.clone(),
                    seq: SpaceSeq::new(2).unwrap(),
                    view: view.clone(),
                    groups: vec![GroupCount {
                        group: GroupKey::Value(ScalarValue::String("todo".into())),
                        count: 1,
                    }],
                    ranks: vec![(note_ids[0].clone(), "000001".into())],
                }),
            ));
        let queued_lazy =
            board_events::ScrubbableBoardNotice::new(board_events::test_board_notice_data(
                view.clone(),
                board_events::BoardNoticePayload::Lazy {
                    descriptor: sample_descriptor("purged-board-tag"),
                    budget: 64,
                },
            ));
        let queued_resync =
            board_events::ScrubbableBoardNotice::new(board_events::test_board_notice_data(
                view,
                board_events::BoardNoticePayload::ResyncOnly,
            ));
        let queued_space = events::ScrubbableSpaceEvent::new(notarium_core::ports::SpaceEvent {
            scope: scope.clone(),
            seq: SpaceSeq::new(2).unwrap(),
            kind: notarium_core::ports::SpaceEventKind::ResyncRequired,
        });
        {
            let mut channels = engine.space_events.write().unwrap();
            let channel = channels
                .entry(scope.space_id.clone())
                .or_insert_with(SpaceEventChannel::new);
            SpaceEventChannel::track_board_notice(
                &channel.scrub,
                &scope,
                SpaceSeq::new(2).unwrap(),
                &queued_published,
            );
            SpaceEventChannel::track_board_notice(
                &channel.scrub,
                &scope,
                SpaceSeq::new(2).unwrap(),
                &queued_lazy,
            );
            SpaceEventChannel::track_board_notice(
                &channel.scrub,
                &scope,
                SpaceSeq::new(2).unwrap(),
                &queued_resync,
            );
            SpaceEventChannel::track_space_event(
                &channel.scrub,
                &scope,
                SpaceSeq::new(2).unwrap(),
                &queued_space,
            );
        }
        assert!(queued_published.clone_data().is_some());
        assert!(queued_lazy.clone_data().is_some());
        assert!(queued_resync.clone_data().is_some());
        assert!(queued_space.clone_event().is_some());

        assert!(engine.reads.contains(&pre_purge_cursor.effective_read));
        assert!(engine.reads.contains(&stale_base_cursor.effective_read));
        assert!(engine.reads.contains(&post_purge_cursor.effective_read));

        // Invoke `hydrate_erasure` directly without triggering the background canonical
        // apply worker so all assertions strictly verify `hydrate_erasure` itself.
        let erasures = notarium_canonical::ProjectionErasures {
            scope: scope.clone(),
            through: through_seq,
            purged: vec![NoteId::from_bytes([0xEF; 16])],
            redacted: Vec::new(),
        };
        engine
            .hydrate_erasure(&active_store, &erasures)
            .await
            .unwrap();

        assert!(
            queued_published.clone_data().is_none(),
            "hydrate_erasure must scrub queued Published BoardNotices in RAM"
        );
        assert!(
            queued_lazy.clone_data().is_none(),
            "hydrate_erasure must scrub queued Lazy BoardNotices in RAM"
        );
        assert!(
            queued_resync.clone_data().is_none(),
            "hydrate_erasure must scrub queued ResyncOnly BoardNotices in RAM"
        );
        assert!(
            queued_space.clone_event().is_none(),
            "hydrate_erasure must scrub tracked SpaceEvents in RAM"
        );
        assert!(
            !stale_checkpoint_path.exists(),
            "hydrate_erasure must physically unlink pre-purge checkpoint .mmap files even after a cut was published"
        );
        assert!(
            !engine.reads.contains(&pre_purge_cursor.effective_read),
            "hydrate_erasure must evict pre-purge RetainedReads entries from RAM"
        );
        assert!(
            !engine.reads.contains(&stale_base_cursor.effective_read),
            "hydrate_erasure must evict cursors pinning a pre-purge checkpoint base even when projected_seq >= through"
        );
        assert!(
            engine.reads.contains(&post_purge_cursor.effective_read),
            "hydrate_erasure must retain RetainedReads entries captured at or after the purge cutoff"
        );
        let pre_cont = engine
            .list_notes(
                owner.clone(),
                ReadRequest::Continue {
                    cursor: pre_purge_cursor,
                },
            )
            .await;
        assert!(
            matches!(
                pre_cont,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale
            ),
            "hydrate_erasure must evict pre-purge RetainedReads cursors from RAM, got {pre_cont:?}"
        );
        let stale_base_cont = engine
            .list_notes(
                owner.clone(),
                ReadRequest::Continue {
                    cursor: stale_base_cursor,
                },
            )
            .await;
        assert!(
            matches!(
                stale_base_cont,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale
            ),
            "hydrate_erasure must reject Continuation on cursors pinning pre-purge checkpoint bases, got {stale_base_cont:?}"
        );
        let post_cont = engine
            .list_notes(
                owner,
                ReadRequest::Continue {
                    cursor: post_purge_cursor,
                },
            )
            .await;
        assert!(
            post_cont.is_ok(),
            "hydrate_erasure must preserve RetainedReads cursors captured at or after the purge cutoff, got {post_cont:?}"
        );

        runtime.shutdown().await.unwrap();
        canonical_rt.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&path);
    }

    #[tokio::test]
    async fn wait_for_cut_wakes_on_slot_added_and_non_activating_publication_release() {
        use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
        use notarium_core::{
            auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
            classes::DocClass,
            epoch::DataRoot,
            ports::{
                CallBudget, Cancellation, CreateNote, MaintenanceContext, Mutation, NoteWritePort,
                Preconditions, ServiceAuthority, ServicePurpose, SpaceContext,
            },
            receipt::CommandIdentity,
        };
        use std::collections::BTreeMap;

        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).unwrap();
        let path =
            std::env::temp_dir().join(format!("notarium-wait-for-cut-wakeup-{}", hex::encode(raw)));
        std::fs::create_dir_all(&path).unwrap();
        let root = DataRoot::new(&path);
        let (canonical, canonical_rt) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes(raw),
            root.clone(),
        ))
        .await
        .unwrap();
        let make_budget = || CallBudget {
            request: RequestId::from_bytes([0xD7; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(10),
        };
        let runtime = ProjectorRuntime::start_sqlite(
            canonical.clone(),
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Projection),
                budget: make_budget(),
            },
            root,
            ProjectionGeneration::new(1).unwrap(),
            ProjectionConfig::default(),
        )
        .await
        .unwrap();
        let engine = runtime.engine();

        // 1. Slot-added wakeup: register an enabled `slot_added` waiter before `ensure_slot`
        //    fires `notify_waiters()` and verify it resolves immediately without polling first.
        let unmaterialized = SpaceId::from_bytes([0xD8; 16]);
        let generation = engine.generation.load_full();
        assert!(generation.slot(&unmaterialized).is_none());
        let slot_added = generation.slot_added.notified();
        tokio::pin!(slot_added);
        slot_added.as_mut().enable();
        let _ = generation.ensure_slot(&unmaterialized);
        tokio::time::timeout(Duration::from_millis(200), slot_added)
            .await
            .expect("enabled slot_added waiter must not lose notify_waiters()");

        // 2. Non-activating `publication.write()` hold: `wait_for_cut` must wake promptly when
        //    the write guard drops without bumping `activation` or `slot.progress`.
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([0xD9; 16]),
            incarnation: HistoryIncarnation::from_bytes([0xDA; 16]),
        };
        let actor = PrincipalId::from_bytes([0xDB; 16]);
        canonical
            .create_space(CreateSpaceSpec {
                space_id: scope.space_id.clone(),
                incarnation: scope.incarnation,
                root_folder_id: FolderId::from_bytes([0xDC; 16]),
                slug: "pub-contend".into(),
                kind: SpaceKind::Personal,
                owner: actor.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let owner = SpaceContext::new(
            EngineAuthContext::for_human(VerifiedHuman::attest(
                actor.clone(),
                GrantId::from_bytes([0xDD; 16]),
                BTreeMap::from([(
                    scope.space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                )]),
                false,
            )),
            scope.clone(),
            make_budget(),
        )
        .unwrap();
        let committed = canonical
            .create_note(
                owner,
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor,
                        key: CommandKey::from_bytes([0xDE; 16]),
                        hash: ContentDigest::from_bytes([0xDE; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: NoteId::from_bytes([0xDF; 16]),
                        parent: None,
                        slug: "wake-note".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Wake\nBody.\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        let seq = committed.receipt.seq();
        engine
            .wait_for_cut(&scope, seq, &make_budget(), Duration::from_secs(5))
            .await
            .expect("initial cut must catch up");

        let write_guard = engine.publication.write().await;
        let wait_budget = make_budget();
        let started = Instant::now();
        let (cut, ()) = tokio::join!(
            engine.wait_for_cut(&scope, seq, &wait_budget, Duration::from_secs(3)),
            async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                drop(write_guard);
            }
        );
        let elapsed = started.elapsed();
        let cut = cut
            .expect("wait_for_cut must wake immediately after non-activating publication release");
        assert!(cut.cut.projected_seq >= seq);
        assert!(
            elapsed < Duration::from_secs(1),
            "wait_for_cut must not stall until timeout on publication contention, elapsed={elapsed:?}"
        );

        runtime.shutdown().await.unwrap();
        canonical_rt.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&path);
    }

    #[tokio::test]
    async fn wait_for_cut_fails_fast_on_shutdown_and_permanent_close_and_discovery_broadcasts() {
        use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
        use notarium_core::{
            auth::SpaceKind,
            epoch::DataRoot,
            ports::{
                CallBudget, Cancellation, MaintenanceContext, ServiceAuthority, ServicePurpose,
            },
        };

        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw).unwrap();
        let path =
            std::env::temp_dir().join(format!("notarium-wait-for-cut-close-{}", hex::encode(raw)));
        std::fs::create_dir_all(&path).unwrap();
        let root = DataRoot::new(&path);
        let (canonical, canonical_rt) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes(raw),
            root.clone(),
        ))
        .await
        .unwrap();
        let make_budget = || CallBudget {
            request: RequestId::from_bytes([0xE1; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(10),
        };
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([0xE2; 16]),
            incarnation: HistoryIncarnation::from_bytes([0xE3; 16]),
        };
        let actor = PrincipalId::from_bytes([0xE4; 16]);
        canonical
            .create_space(CreateSpaceSpec {
                space_id: scope.space_id.clone(),
                incarnation: scope.incarnation,
                root_folder_id: FolderId::from_bytes([0xE5; 16]),
                slug: "close-fast".into(),
                kind: SpaceKind::Personal,
                owner: actor,
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();

        let runtime = ProjectorRuntime::start_sqlite(
            canonical.clone(),
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Projection),
                budget: make_budget(),
            },
            root.clone(),
            ProjectionGeneration::new(1).unwrap(),
            ProjectionConfig::default(),
        )
        .await
        .unwrap();
        let engine = runtime.engine();

        // 1. Multi-subscriber discovery watch broadcasts to every active supervisor.
        let mut rx_active = engine.discovery.subscribe();
        let mut rx_candidate = engine.discovery.subscribe();
        engine.notify_discovery();
        tokio::time::timeout(Duration::from_millis(200), rx_active.changed())
            .await
            .expect("active supervisor must wake on discovery broadcast")
            .unwrap();
        tokio::time::timeout(Duration::from_millis(200), rx_candidate.changed())
            .await
            .expect("candidate supervisor must also wake on discovery broadcast")
            .unwrap();
        assert_eq!(*rx_active.borrow(), *rx_candidate.borrow());

        // 2. Permanent publication closure fails `wait_for_cut` fast with `NotReady`
        //    instead of stalling for the full 5s wait budget.
        let unreachable_seq = SpaceSeq::new(999).unwrap();
        let wait_budget = make_budget();
        let started = Instant::now();
        let (closed_res, ()) = tokio::join!(
            engine.wait_for_cut(
                &scope,
                unreachable_seq,
                &wait_budget,
                Duration::from_secs(5)
            ),
            async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                engine.close_publication_permanently();
            }
        );
        let close_elapsed = started.elapsed();
        assert!(
            matches!(
                closed_res,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::NotReady
            ),
            "permanent publication closure must fail wait_for_cut with NotReady, got {:?}",
            closed_res.err()
        );
        assert!(
            close_elapsed < Duration::from_secs(1),
            "wait_for_cut must fail fast after close_publication_permanently, elapsed={close_elapsed:?}"
        );
        runtime.shutdown().await.unwrap();

        // 3. `runtime.shutdown()` fails in-flight `wait_for_cut` fast with `NotReady`.
        let runtime2 = ProjectorRuntime::start_sqlite(
            canonical.clone(),
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Projection),
                budget: make_budget(),
            },
            root,
            ProjectionGeneration::new(2).unwrap(),
            ProjectionConfig::default(),
        )
        .await
        .unwrap();
        let engine2 = runtime2.engine();
        let wait_budget2 = make_budget();
        let started2 = Instant::now();
        let (stop_res, shutdown_res) = tokio::join!(
            engine2.wait_for_cut(
                &scope,
                unreachable_seq,
                &wait_budget2,
                Duration::from_secs(5)
            ),
            async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                runtime2.shutdown().await
            }
        );
        let stop_elapsed = started2.elapsed();
        shutdown_res.unwrap();
        assert!(
            matches!(
                stop_res,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::NotReady
            ),
            "runtime.shutdown() must fail wait_for_cut fast with NotReady, got {:?}",
            stop_res.err()
        );
        assert!(
            stop_elapsed < Duration::from_secs(1),
            "wait_for_cut must fail fast on runtime shutdown, elapsed={stop_elapsed:?}"
        );

        canonical_rt.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&path);
    }

    #[tokio::test]
    async fn space_slot_binds_scope_before_publish_and_replaces_orphaned_slot_on_restore() {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).unwrap();
        let path = std::env::temp_dir().join(format!(
            "notarium-slot-scope-test-{}",
            u128::from_le_bytes(nonce)
        ));
        std::fs::create_dir_all(&path).unwrap();
        let root = DataRoot::new(&path);
        let derived = DerivedStore::open_sqlite(&root, ProjectionGeneration::new(1).unwrap())
            .await
            .unwrap();
        let generation = Generation::new(derived);
        let space_id = SpaceId::from_bytes([0x61; 16]);
        let scope_v1 = HistoryScope {
            space_id: space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([0x62; 16]),
        };
        let scope_v2 = HistoryScope {
            space_id: space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([0x63; 16]),
        };

        // Pre-armed unbound cut-free slot survives `detach_orphaned_slots`
        // while awaiting Space materialization and is bound in-place atomically
        // by `ensure_slot_for_scope`.
        let prearmed = generation.ensure_slot(&space_id);
        assert!(prearmed.scope.get().is_none());
        assert!(
            generation
                .detach_orphaned_slots(&BTreeMap::new())
                .is_empty()
        );
        assert!(!prearmed.is_detached());

        // Pre-cut binding: `ensure_slot_for_scope` binds `SpaceSlot::scope` BEFORE
        // publishing any cut so subscribers never observe `scope.get() == None`.
        let (slot1, old1) = generation.ensure_slot_for_scope(&scope_v1);
        assert!(old1.is_none());
        assert!(Arc::ptr_eq(&prearmed, &slot1));
        assert_eq!(slot1.scope.get(), Some(&scope_v1));
        let (slot1_again, old1_again) = generation.ensure_slot_for_scope(&scope_v1);
        assert!(old1_again.is_none());
        assert!(Arc::ptr_eq(&slot1_again, &slot1));

        // Simulating a Space restore after an ungraceful worker exit (leaving
        // `slot1` in the map with old `scope_v1`): `ensure_slot_for_scope(&scope_v2)`
        // must detach `slot1` and install a fresh slot bound to `scope_v2`.
        let (slot2, replaced) = generation.ensure_slot_for_scope(&scope_v2);
        assert!(replaced.is_some());
        assert!(!Arc::ptr_eq(&slot1, &slot2));
        assert!(slot1.is_detached());
        assert_eq!(slot2.scope.get(), Some(&scope_v2));

        // Simulating a post-panic orphaned slot: `detach_orphaned_slots` removes
        // slots whose workers are no longer live so a subsequent restore/restart
        // binds a clean slot.
        generation.detach_orphaned_slots(&BTreeMap::new());
        assert!(slot2.is_detached());
        assert!(generation.slot(&space_id).is_none());
        let (slot3, old3) = generation.ensure_slot_for_scope(&scope_v2);
        assert!(old3.is_none());
        assert!(!Arc::ptr_eq(&slot2, &slot3));
        assert_eq!(slot3.scope.get(), Some(&scope_v2));

        drop(generation);
        let _ = std::fs::remove_dir_all(&path);
    }
}
