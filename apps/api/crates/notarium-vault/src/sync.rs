//! One worker serializes filesystem admission, durable publication, and
//! acknowledgement for the selected Desktop vault.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use notarium_canonical::{
    CanonicalStore,
    vault::{VaultBinding, VaultHandoff, VaultObservation},
};
use notarium_core::{
    DomainError,
    error::{CommitEffect, PortError, RetryAdvice, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId, SpaceSeq},
    model::HistoryScope,
    ports::{
        Cancellation, Committed, LiveCollabInterceptor, MintAndPurge, MintAndPurgeResult, Mutation,
        SpaceContext,
    },
};
use serde::{Deserialize, Serialize};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::{
    filesystem::{
        EntryFingerprint, GitBusy, ValidatedRoots, VaultDir, random_digest, sync_dir,
        validate_relative_path,
    },
    journal::{
        Action, ConflictReason, DiskConflict, Intent, Journal, MAX_ENTRY_BYTES, PublishPurpose,
        read_record, write_record,
    },
    materials::{MaterialError, ReservedMaterials},
    paths::{PathUse, file_identity, path_use, vault_path, watcher_key},
    watch::{Coverage, Dirty, VaultWatch},
};

mod changes;
mod conversion;
mod disk;
mod publish;

pub(crate) use conversion::PendingMint;

const PAGE: u16 = 64;
const POLL: Duration = Duration::from_millis(250);
const MAX_FEED_DEFER: Duration = Duration::from_secs(1);
const SELECTION: &str = "vault-selection.json";

const PENDING_SELECTION_PREFIX: &str = "vault-selection-pending-";
const PENDING_SELECTION_SUFFIX: &str = ".json";

fn pending_selection_name(space_id: &notarium_core::ids::SpaceId) -> String {
    format!(
        "{PENDING_SELECTION_PREFIX}{}{PENDING_SELECTION_SUFFIX}",
        crate::paths::digest(space_id.as_str().as_bytes()).to_hex()
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingSelection {
    generation: ContentDigest,
    selection: SavedVault,
}

fn remove_pending_selection(roots: &ValidatedRoots, space_id: &notarium_core::ids::SpaceId) {
    let name = pending_selection_name(space_id);
    if roots.private_dir().remove_file(&name).is_ok() {
        let _ = sync_dir(roots.private_dir());
    }
}

/// Readable by the host after validating the private root, before reopening
/// the selected vault. Opening it still revalidates both root capabilities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedVault {
    pub scope: HistoryScope,
    pub root: PathBuf,
    pub root_identity: ContentDigest,
    pub selection_generation: u64,
}

impl SavedVault {
    fn same_target(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.root == other.root
            && self.root_identity == other.root_identity
    }
}

fn max_selection_generation_locked(
    roots: &ValidatedRoots,
    existing_saved: Option<&SavedVault>,
) -> Result<u64, VaultError> {
    let mut max_gen = existing_saved.map_or(0, |saved| saved.selection_generation);
    for entry in roots.private_dir().entries().map_err(VaultError::Journal)? {
        let entry = entry.map_err(VaultError::Journal)?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.starts_with(PENDING_SELECTION_PREFIX) || !name.ends_with(PENDING_SELECTION_SUFFIX)
        {
            continue;
        }
        match read_record::<PendingSelection>(roots.private_dir(), name, MAX_ENTRY_BYTES) {
            Ok(pending) => {
                max_gen = max_gen.max(pending.selection.selection_generation);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(VaultError::Journal(error)),
        }
    }
    Ok(max_gen)
}

pub fn saved_vault(roots: &ValidatedRoots) -> Result<Option<SavedVault>, VaultError> {
    roots.verify_current()?;
    match read_record(roots.private_dir(), SELECTION, MAX_ENTRY_BYTES) {
        Ok(selection) => Ok(Some(selection)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Reconciles any interrupted bind or rebind intent recorded in the private
/// data root against the authoritative SQL binding before the host needs to
/// open a vault directory. Works even when `roots` was opened without a vault
/// (e.g. after a first-bind crash or when the previously selected directory
/// has been deleted).
pub async fn reconcile_saved_vault(
    roots: &ValidatedRoots,
    store: &CanonicalStore,
    ctx: &SpaceContext,
) -> Result<Option<SavedVault>, VaultError> {
    let _worker_lock = roots.acquire_worker_lock()?;
    let (_, saved) = reconcile_pending_selection_locked(roots, store, ctx).await?;
    Ok(saved)
}

async fn reconcile_pending_selection_locked(
    roots: &ValidatedRoots,
    store: &CanonicalStore,
    ctx: &SpaceContext,
) -> Result<(Option<VaultBinding>, Option<SavedVault>), VaultError> {
    let started = std::time::Instant::now();
    let mut existing_saved = saved_vault(roots)?;
    let existing = store.vault_binding_consistent(ctx).await?;
    let space_id = &ctx.scope().space_id;
    let pending_name = pending_selection_name(space_id);
    // Reconcile any interrupted bind/rebind intent for this Space against the
    // active SQL binding behind the writer barrier so a crash, dropped response,
    // or cancelled bind after commit heals saved selection automatically without
    // interfering with pending intents of other Spaces.
    match read_record::<PendingSelection>(roots.private_dir(), &pending_name, MAX_ENTRY_BYTES) {
        Ok(pending) => {
            if pending.selection.scope.space_id != *space_id {
                return Err(VaultError::Journal(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "pending vault selection space mismatch",
                )));
            }
            if ctx.budget.cancellation.is_cancelled() || started.elapsed() >= ctx.budget.remaining {
                return Err(VaultError::Stopped);
            }
            let committed = existing.as_ref().is_some_and(|binding| {
                binding.generation == pending.generation
                    && binding.scope == pending.selection.scope
                    && binding.root_identity == pending.selection.root_identity
            });
            if committed
                && existing_saved.as_ref().is_none_or(|saved| {
                    pending.selection.selection_generation > saved.selection_generation
                })
            {
                roots.verify_current()?;
                if ctx.budget.cancellation.is_cancelled()
                    || started.elapsed() >= ctx.budget.remaining
                {
                    return Err(VaultError::Stopped);
                }
                write_record(
                    roots.private_dir(),
                    SELECTION,
                    &pending.selection,
                    MAX_ENTRY_BYTES,
                )
                .map_err(VaultError::Journal)?;
                existing_saved = Some(pending.selection);
            }
            remove_pending_selection(roots, space_id);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(VaultError::Journal(error)),
    }
    Ok((existing, existing_saved))
}

pub struct VaultConfig {
    pub context: SpaceContext,
    /// Explicit one-way bindings to active Skill notes in the selected Space.
    pub owned_abilities: Vec<NoteId>,
    pub live_collaboration: Option<Arc<dyn LiveCollabInterceptor>>,
    /// Rebinding is an explicit host action. A root identity mismatch on
    /// normal startup requires the host to resolve the pairing.
    pub replace_binding: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("a Markdown vault root was not selected")]
    NoVault,
    #[error("selected vault no longer matches the private binding")]
    BindingChanged,
    #[error("vault file could not be verified for conversion")]
    ConversionConflict,
    #[error("vault shutdown was requested")]
    Stopped,
    #[error("local filesystem: {0}")]
    Filesystem(#[from] io::Error),
    #[error("filesystem observation: {0}")]
    Watch(#[from] notify::Error),
    #[error(transparent)]
    Canonical(#[from] PortError),
    #[error(transparent)]
    Domain(#[from] DomainError),
    #[error("vault journal: {0}")]
    Journal(#[source] io::Error),
    #[error("vault worker could not be joined")]
    Join,
}

impl From<MaterialError> for VaultError {
    fn from(error: MaterialError) -> Self {
        match error {
            MaterialError::Io(error) => Self::Filesystem(error),
            MaterialError::Journal(error) => Self::Journal(error),
            MaterialError::Canonical(error) => Self::Canonical(error),
            MaterialError::Invalid(error) => Self::Domain(error),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyncPhase {
    Starting,
    Reconciling,
    WaitingForGit,
    Watching,
    Stopped,
    Failed,
}

#[cfg(feature = "test-support")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VaultWork {
    /// Inventory walks only. Exclusive publication checks current siblings
    /// separately to catch case and Unicode aliases created since staging.
    pub enumerated_directories: u64,
    pub path_checks: u64,
    pub hashed_files: u64,
    pub parsed_carriers: u64,
    pub pending_intents_examined: u64,
    pub folder_attempts: u64,
    pub folder_alias_scans: u64,
    pub write_batches: u64,
    /// Handoff rows loaded by the regular worker poll.
    pub polled_handoffs: u64,
}

#[derive(Clone, Debug)]
pub struct VaultStatus {
    pub phase: SyncPhase,
    pub cursor: SpaceSeq,
    pub conflicts: Vec<DiskConflict>,
    #[cfg(feature = "test-support")]
    pub work: VaultWork,
    pub failure: Option<String>,
}

pub struct Conversion {
    pub committed: Committed<MintAndPurgeResult>,
    pub publication: ConversionPublication,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConversionPublication {
    /// The encrypted replacement has not been confirmed at the selected path.
    Pending,
    /// The replacement is in place. Safe disposal of the displaced inode remains unconfirmed.
    CleanupPending,
    /// The replacement is in place and the displaced inode was safely retired.
    Complete,
}

enum Control {
    Reconcile,
    Convert(
        Box<Mutation<MintAndPurge>>,
        oneshot::Sender<Result<Conversion, VaultError>>,
    ),
}

pub struct VaultSupervisor {
    stopping: Cancellation,
    controls: mpsc::Sender<Control>,
    status: watch::Receiver<VaultStatus>,
    worker: JoinHandle<Result<(), VaultError>>,
    #[cfg(feature = "test-support")]
    watcher_probe: crate::watch::WatchProbe,
}

impl VaultSupervisor {
    /// Start after the canonical store and private data root have opened.
    /// The watcher is installed by the worker before it takes its first cut.
    pub async fn start(
        roots: Arc<ValidatedRoots>,
        store: CanonicalStore,
        mut config: VaultConfig,
    ) -> Result<Self, VaultError> {
        config.owned_abilities.sort_unstable();
        config.owned_abilities.dedup();
        if !roots.has_vault() {
            return Err(VaultError::NoVault);
        }
        let stopping = Cancellation::default();
        let cancellation = stopping.clone();
        let (controls, rx) = mpsc::channel(8);
        let (status_tx, status) = watch::channel(VaultStatus {
            phase: SyncPhase::Starting,
            cursor: SpaceSeq::ZERO,
            conflicts: Vec::new(),
            #[cfg(feature = "test-support")]
            work: VaultWork::default(),
            failure: None,
        });
        // A slow mounted filesystem must not block the server's async workers.
        let handle = Handle::current();
        let (ready, opened) = oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            let result = handle.block_on(async {
                match Worker::open(&roots, store, config, cancellation, status_tx.clone()).await {
                    Ok(mut sync) => {
                        #[cfg(feature = "test-support")]
                        let probe = sync.watcher.probe();
                        #[cfg(not(feature = "test-support"))]
                        let probe = ();
                        if ready.send(Ok(probe)).is_err() {
                            return Ok(());
                        }
                        sync.run(rx).await
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        Ok(())
                    }
                }
            });
            status_tx.send_modify(|state| {
                state.phase = if matches!(result, Ok(()) | Err(VaultError::Stopped)) {
                    SyncPhase::Stopped
                } else {
                    SyncPhase::Failed
                };
                if state.phase == SyncPhase::Failed {
                    state.failure = result.as_ref().err().map(ToString::to_string);
                }
            });
            if matches!(result, Err(VaultError::Stopped)) {
                Ok(())
            } else {
                result
            }
        });
        #[cfg(feature = "test-support")]
        let watcher_probe = opened.await.map_err(|_| VaultError::Join)??;
        #[cfg(not(feature = "test-support"))]
        opened.await.map_err(|_| VaultError::Join)??;
        Ok(Self {
            stopping,
            controls,
            status,
            worker,
            #[cfg(feature = "test-support")]
            watcher_probe,
        })
    }

    #[cfg(feature = "test-support")]
    pub fn has_queued_event(&self, path: &Path, removal: bool) -> bool {
        self.watcher_probe.saw(path, removal)
    }

    pub fn status(&self) -> watch::Receiver<VaultStatus> {
        self.status.clone()
    }

    pub async fn reconcile(&self) -> Result<(), VaultError> {
        self.controls
            .send(Control::Reconcile)
            .await
            .map_err(|_| VaultError::Stopped)
    }

    /// Local transport can probe the exact destination volume before requesting
    /// the destructive canonical conversion. The canonical receipt and the
    /// state of the replacement and its capture are observable separately.
    pub async fn mint_and_purge(
        &self,
        request: Mutation<MintAndPurge>,
    ) -> Result<Conversion, VaultError> {
        let (send, receive) = oneshot::channel();
        self.controls
            .send(Control::Convert(Box::new(request), send))
            .await
            .map_err(|_| VaultError::Stopped)?;
        receive.await.map_err(|_| VaultError::Stopped)?
    }

    pub async fn shutdown(self) -> Result<(), VaultError> {
        self.stopping.cancel();
        self.worker.await.map_err(|_| VaultError::Join)?
    }
}

// A canonical slug can name either a note or a folder. One publication
// and several disk arrivals below that folder can await the same release.
#[derive(Default)]
struct PathWaiters {
    publication: BTreeSet<NoteId>,
    arrivals: HashSet<PathBuf>,
}

#[derive(Default)]
struct HandoffTracker {
    purge_paths: HashSet<String>,
    conversion_sources: HashMap<NoteId, PathBuf>,
    conversion_paths: HashSet<PathBuf>,
    attempted: BTreeMap<PathBuf, SpaceSeq>,
    through: Option<SpaceSeq>,
    index: disk::HandoffIndex,
}

impl HandoffTracker {
    async fn load(
        store: &CanonicalStore,
        ctx: &SpaceContext,
        binding: &VaultBinding,
    ) -> Result<Vec<VaultHandoff>, PortError> {
        let mut rows = Vec::new();
        loop {
            let page = store
                .vault_handoffs_page(
                    ctx,
                    binding,
                    rows.last().map(|row: &VaultHandoff| &row.old_note),
                    PAGE,
                )
                .await?;
            let complete = page.len() < usize::from(PAGE);
            rows.extend(page);
            if complete {
                return Ok(rows);
            }
        }
    }
}

struct Worker<'a> {
    roots: &'a ValidatedRoots,
    vault: &'a VaultDir,
    watcher: VaultWatch,
    config: VaultConfig,
    store: CanonicalStore,
    binding: VaultBinding,
    journal: Journal,
    reserved: ReservedMaterials,
    stopping: Cancellation,
    status: watch::Sender<VaultStatus>,
    known: HashMap<String, VaultObservation>,
    retry_paths: HashSet<PathBuf>,
    unresolved_moves: disk::MoveIndex,
    prior_displacements: crate::journal::PriorDisplacements,
    unpublished_names: HashMap<NoteId, DiskConflict>,
    names_dirty: bool,
    deferred: HashSet<NoteId>,
    waiting_for_path: HashMap<String, PathWaiters>,
    check_renames: bool,
    deferred_disk: HashMap<NoteId, PathBuf>,
    handoffs: HandoffTracker,
    has_prior_bindings: bool,
    resolved_folders:
        HashMap<(Option<FolderId>, String, notarium_core::classes::DocClass), FolderId>,
    confirmed_edits: HashMap<NoteId, (RevisionId, SpaceSeq)>,
    deferred_feed_since: Option<Instant>,
    #[cfg(feature = "test-support")]
    work: VaultWork,
    inventory_incomplete: bool,
    _worker_lock: std::fs::File,
}

impl<'a> Worker<'a> {
    async fn open(
        roots: &'a Arc<ValidatedRoots>,
        store: CanonicalStore,
        config: VaultConfig,
        stopping: Cancellation,
        status: watch::Sender<VaultStatus>,
    ) -> Result<Self, VaultError> {
        let vault = roots.vault_dir().ok_or(VaultError::NoVault)?;
        let worker_lock = roots.acquire_worker_lock()?;
        let watcher = VaultWatch::open(vault.path_for_watcher())?;
        roots.verify_current()?;
        let root_identity = file_identity(&vault.root_identity());
        let target_selection = SavedVault {
            scope: config.context.scope().clone(),
            root: vault.path_for_watcher().to_owned(),
            root_identity,
            selection_generation: u64::MAX,
        };
        let selection_bytes = serde_json::to_vec(&target_selection).map_err(|error| {
            VaultError::Journal(io::Error::new(io::ErrorKind::InvalidData, error))
        })?;
        if selection_bytes.len() as u64 > MAX_ENTRY_BYTES {
            return Err(VaultError::Journal(io::Error::new(
                io::ErrorKind::InvalidInput,
                "vault selection entry exceeds its read limit",
            )));
        }
        let (existing, existing_saved) =
            reconcile_pending_selection_locked(roots, &store, &config.context).await?;
        let max_seen = max_selection_generation_locked(roots, existing_saved.as_ref())?;
        let selection = match &existing_saved {
            Some(saved)
                if saved.same_target(&target_selection)
                    && saved.selection_generation >= max_seen =>
            {
                saved.clone()
            }
            _ => {
                let next_gen = max_seen.checked_add(1).ok_or_else(|| {
                    VaultError::Journal(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "vault selection generation overflow",
                    ))
                })?;
                SavedVault {
                    selection_generation: next_gen,
                    ..target_selection
                }
            }
        };
        let reuse_generation = match &existing {
            Some(binding)
                if binding.root_identity == root_identity
                    && &binding.scope == config.context.scope() =>
            {
                Some(binding.generation)
            }
            Some(_) if !config.replace_binding => return Err(VaultError::BindingChanged),
            _ => None,
        };
        let replaced_binding = existing.as_ref().filter(|_| reuse_generation.is_none());
        // Clean unfinished private-root temporary files under the worker lock
        // before mutating SQL bindings so a stray directory or permission error
        // cannot split SQL state from `vault-selection.json`.
        crate::journal::clear_unfinished_writes(roots.private_dir())
            .map_err(VaultError::Journal)?;
        let prior_displacements = Journal::load_and_clean_prior_displacements(
            roots.private_dir(),
            config.context.scope(),
            reuse_generation,
            replaced_binding,
        )
        .map_err(VaultError::Journal)?;
        let target_generation = match reuse_generation {
            Some(generation) => generation,
            None => random_digest()?,
        };
        let notes_gen = Journal::prepare_generation_dir(
            roots.private_dir(),
            &config.context.scope().space_id,
            &target_generation,
        )
        .map_err(VaultError::Journal)?;
        let materials_gen = match ReservedMaterials::prepare_generation_dir(
            roots.private_dir(),
            &config.context.scope().space_id,
            &target_generation,
        ) {
            Ok(dir) => dir,
            Err(error) => {
                notes_gen.cleanup_empty(roots.private_dir());
                return Err(VaultError::Journal(error));
            }
        };
        let binding = match existing {
            Some(ref binding)
                if binding.root_identity == root_identity
                    && &binding.scope == config.context.scope() =>
            {
                binding.clone()
            }
            previous => {
                let pending_name = pending_selection_name(&config.context.scope().space_id);
                let wrote_pending = if existing_saved.as_ref() != Some(&selection) {
                    let pending = PendingSelection {
                        generation: target_generation,
                        selection: selection.clone(),
                    };
                    if let Err(error) = write_record(
                        roots.private_dir(),
                        &pending_name,
                        &pending,
                        MAX_ENTRY_BYTES,
                    ) {
                        notes_gen.cleanup_empty(roots.private_dir());
                        materials_gen.cleanup_empty(roots.private_dir());
                        return Err(VaultError::Journal(error));
                    }
                    true
                } else {
                    false
                };
                if let Err(error) = roots.verify_current() {
                    if wrote_pending {
                        remove_pending_selection(roots, &config.context.scope().space_id);
                    }
                    notes_gen.cleanup_empty(roots.private_dir());
                    materials_gen.cleanup_empty(roots.private_dir());
                    return Err(error.into());
                }
                let roots_check = Arc::clone(roots);
                let notes_check = notes_gen.clone();
                let materials_check = materials_gen.clone();
                let before_commit: Box<dyn Fn() -> Result<(), PortError> + Send + Sync> =
                    Box::new(move || {
                        let check = || -> io::Result<()> {
                            roots_check.verify_current()?;
                            notes_check.verify(roots_check.private_dir())?;
                            materials_check.verify(roots_check.private_dir())?;
                            Ok(())
                        };
                        check().map_err(|err| {
                            PortError::Unavailable(
                                notarium_core::error::OperationalFailure::new(
                                    notarium_core::ids::ContentDigest::from_bytes(
                                        *blake3::hash(err.to_string().as_bytes()).as_bytes(),
                                    ),
                                    notarium_core::error::CommitEffect::NotCommitted,
                                    notarium_core::error::RetryAdvice::Never,
                                    false,
                                )
                                .expect("non-idempotent Never failure is always valid"),
                            )
                        })
                    });
                match store
                    .bind_vault(
                        config.context.clone(),
                        root_identity,
                        target_generation,
                        previous.map(|binding| binding.generation),
                        Some(before_commit),
                    )
                    .await
                {
                    Ok(binding) => binding,
                    Err(err)
                        if matches!(
                            err,
                            PortError::Unavailable(ref f)
                                | PortError::Internal(ref f)
                                | PortError::DeadlineExceeded(ref f)
                                | PortError::Cancelled(ref f)
                                if f.effect() == notarium_core::error::CommitEffect::Unknown
                        ) =>
                    {
                        if let Ok(Some(committed)) =
                            store.vault_binding_consistent(&config.context).await
                            && committed.generation == target_generation
                            && committed.root_identity == root_identity
                            && &committed.scope == config.context.scope()
                        {
                            committed
                        } else {
                            return Err(err.into());
                        }
                    }
                    Err(err) => {
                        if wrote_pending {
                            remove_pending_selection(roots, &config.context.scope().space_id);
                        }
                        notes_gen.cleanup_empty(roots.private_dir());
                        materials_gen.cleanup_empty(roots.private_dir());
                        return Err(err.into());
                    }
                }
            }
        };
        let journal = Journal::open(roots.private_dir(), &binding).map_err(VaultError::Journal)?;
        #[cfg(unix)]
        let journal = {
            let mut journal = journal;
            journal
                .revalidate_disposals(vault)
                .map_err(VaultError::Journal)?;
            journal
        };
        let has_prior_bindings = store
            .has_prior_vault_bindings(&config.context, &binding)
            .await?;
        if existing_saved.as_ref() != Some(&selection) {
            roots.verify_current()?;
            write_record(roots.private_dir(), SELECTION, &selection, MAX_ENTRY_BYTES)
                .map_err(VaultError::Journal)?;
            remove_pending_selection(roots, &config.context.scope().space_id);
        }
        let reserved =
            ReservedMaterials::open(roots.private_dir(), &binding).map_err(
                |error| match error {
                    MaterialError::Io(error) | MaterialError::Journal(error) => {
                        VaultError::Journal(error)
                    }
                    error => error.into(),
                },
            )?;
        #[cfg(unix)]
        let reserved = {
            let mut reserved = reserved;
            reserved
                .revalidate_disposals(vault)
                .map_err(|error| match error {
                    MaterialError::Io(error) | MaterialError::Journal(error) => {
                        VaultError::Journal(error)
                    }
                    error => error.into(),
                })?;
            reserved
        };
        let known = HashMap::new();
        Ok(Self {
            roots,
            vault,
            watcher,
            _worker_lock: worker_lock,
            config,
            store,
            binding,
            journal,
            reserved,
            stopping,
            status,
            known,
            retry_paths: HashSet::new(),
            unresolved_moves: disk::MoveIndex::default(),
            prior_displacements,
            unpublished_names: HashMap::new(),
            names_dirty: false,
            // Startup always seeds canonical heads and rechecks live room pins.
            deferred: HashSet::new(),
            waiting_for_path: HashMap::new(),
            check_renames: false,
            deferred_disk: HashMap::new(),
            handoffs: HandoffTracker::default(),
            has_prior_bindings,
            resolved_folders: HashMap::new(),
            confirmed_edits: HashMap::new(),
            deferred_feed_since: None,
            #[cfg(feature = "test-support")]
            work: VaultWork::default(),
            inventory_incomplete: false,
        })
    }

    fn check_stop(&self) -> Result<(), VaultError> {
        if self.stopping.is_cancelled() {
            return Err(VaultError::Stopped);
        }
        Ok(())
    }

    fn conflicts_dirty(&self) -> bool {
        self.journal.conflicts_dirty || self.reserved.conflicts_dirty || self.names_dirty
    }

    fn reported(&self, phase: SyncPhase) -> bool {
        let last = self.status.borrow();
        #[cfg(feature = "test-support")]
        let work_same = last.work == self.work;
        #[cfg(not(feature = "test-support"))]
        let work_same = true;
        !self.conflicts_dirty()
            && last.phase == phase
            && work_same
            && last.cursor == self.binding.cursor
    }

    fn report(&mut self, phase: SyncPhase) {
        // Keep the published vector in place on ordinary watcher windows.
        let conflicts = self.conflicts_dirty().then(|| self.collect_conflicts());
        self.journal.conflicts_dirty = false;
        self.reserved.conflicts_dirty = false;
        self.names_dirty = false;
        self.status.send_modify(|current| {
            current.phase = phase;
            current.cursor = self.binding.cursor;
            #[cfg(feature = "test-support")]
            {
                current.work = self.work.clone();
            }
            if let Some(conflicts) = conflicts {
                current.conflicts = conflicts;
            }
        });
    }

    fn collect_conflicts(&self) -> Vec<DiskConflict> {
        let mut conflicts = self
            .journal
            .conflicts()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        conflicts.extend(
            self.unpublished_names
                .values()
                .filter(|issue| !self.journal.conflicts().contains_key(&issue.path))
                .cloned(),
        );
        conflicts.extend(
            self.journal
                .captures()
                .values()
                .map(|capture| DiskConflict {
                    path: capture.target.to_string_lossy().into_owned(),
                    reason: ConflictReason::CaptureUnverified,
                    preserved_path: (!capture.unlocated).then(|| capture.retained_at.clone()),
                }),
        );
        conflicts.extend(self.reserved.conflicts().map(|issue| DiskConflict {
            path: issue.path.to_string_lossy().into_owned(),
            reason: ConflictReason::ReservedMaterial,
            preserved_path: issue.preserved_path.clone(),
        }));
        conflicts.sort_unstable_by(|left, right| {
            (&left.path, left.reason as u8, &left.preserved_path).cmp(&(
                &right.path,
                right.reason as u8,
                &right.preserved_path,
            ))
        });
        conflicts.dedup();
        conflicts
    }

    fn conflict(
        &mut self,
        path: &Path,
        reason: ConflictReason,
        preserved_path: Option<PathBuf>,
    ) -> Result<(), VaultError> {
        let mut issue = DiskConflict {
            path: path.to_string_lossy().into_owned(),
            reason,
            preserved_path,
        };
        // Never downgrade a blocking conflict to a non-blocking diagnostic,
        // downgrade ClaimedPurgedIdentity to any other conflict, or drop an
        // actionable preserved capture path without explicit resolution.
        if let Some(prior) = self.journal.conflicts().get(issue.key())
            && disk::is_blocking_conflict(prior.reason)
        {
            if !disk::is_blocking_conflict(issue.reason) {
                return Ok(());
            }
            if prior.reason == ConflictReason::ClaimedPurgedIdentity
                && issue.reason != ConflictReason::ClaimedPurgedIdentity
            {
                let Some(next) = issue.preserved_path else {
                    return Ok(());
                };
                if prior
                    .preserved_path
                    .as_ref()
                    .is_some_and(|saved| saved.file_name() != next.file_name())
                {
                    return Ok(());
                }
                issue.reason = ConflictReason::ClaimedPurgedIdentity;
                issue.preserved_path = Some(next);
            } else if issue.reason == ConflictReason::ClaimedPurgedIdentity {
                if let Some(saved) = &prior.preserved_path
                    && issue
                        .preserved_path
                        .as_ref()
                        .is_none_or(|next| saved.file_name() != next.file_name())
                {
                    issue.preserved_path = Some(saved.clone());
                }
            } else if let Some(saved) = &prior.preserved_path
                && issue
                    .preserved_path
                    .as_ref()
                    .is_none_or(|next| saved.file_name() != next.file_name())
            {
                return Ok(());
            }
        }
        self.journal.set_conflict(issue)?;
        Ok(())
    }

    fn release_waiters(&mut self, key: &str) -> BTreeSet<NoteId> {
        let Some(waiting) = self.waiting_for_path.remove(key) else {
            return BTreeSet::new();
        };
        self.retry_paths.extend(waiting.arrivals);
        waiting.publication
    }

    fn release_binding(&mut self, key: &str) {
        self.known.remove(key);
        let notes = self.release_waiters(key);
        self.deferred.extend(notes);
    }

    pub(super) fn release_move_waiters(&mut self, targets: impl IntoIterator<Item = PathBuf>) {
        for target in targets {
            if let Ok(portable) = vault_path(&target) {
                let notes = self.release_waiters(&portable.key);
                self.deferred.extend(notes);
            }
        }
    }

    pub(super) fn clear_move_claims(&mut self, note: &NoteId) -> Result<(), VaultError> {
        self.journal.clear_move(note)?;
        if let Some(claims) = self.unresolved_moves.remove(note) {
            self.release_move_waiters(claims.into_targets());
        }
        Ok(())
    }

    fn prune_detached_paths(&mut self) -> Result<(), VaultError> {
        self.journal
            .prune_detached_paths(self.known.values(), self.handoffs.conversion_sources.keys())?;
        if !self.unresolved_moves.is_empty() {
            let live_by_note: HashMap<&NoteId, (&str, ContentDigest)> = self
                .known
                .values()
                .map(|entry| {
                    (
                        &entry.note,
                        (entry.path.relative.as_str(), entry.file.identity),
                    )
                })
                .collect();
            let mut pruned_targets = Vec::new();
            self.unresolved_moves.retain(|note, claims| {
                let keep = self.journal.intents_for_note(note).next().is_some()
                    || live_by_note.get(note).is_some_and(|&(source, identity)| {
                        claims.previous == Path::new(source) && claims.identity == identity
                    });
                if !keep {
                    pruned_targets.extend(claims.targets().cloned());
                }
                keep
            });
            self.release_move_waiters(pruned_targets);
        }
        Ok(())
    }

    fn clear_conflict(&mut self, path: &Path) -> Result<(), VaultError> {
        let name = path.to_string_lossy();
        let resolved = self.journal.clear_conflict(name.as_ref())?;
        if resolved
            && !self.waiting_for_path.is_empty()
            && let Ok(portable) = vault_path(path)
        {
            if !self.journal.blocks_input(path)
                && !self
                    .journal
                    .conflicts_for_key(path)
                    .any(|issue| disk::is_blocking_conflict(issue.reason))
            {
                let notes = self.release_waiters(&portable.key);
                self.deferred.extend(notes);
            }
            // A blocked arrival can be removed or moved before its parent
            // name becomes available. Do not retain historical paths.
            for (end, _) in portable.key.match_indices('/') {
                let key = &portable.key[..end];
                if let Some(waiting) = self.waiting_for_path.get_mut(key)
                    && waiting.arrivals.remove(path)
                    && waiting.arrivals.is_empty()
                    && waiting.publication.is_empty()
                {
                    self.waiting_for_path.remove(key);
                }
            }
        }
        Ok(())
    }

    fn git_busy(&self) -> bool {
        self.vault.check_git().is_err()
    }

    async fn run(&mut self, mut controls: mpsc::Receiver<Control>) -> Result<(), VaultError> {
        let mut dirty = Dirty::default();
        let mut reconcile = true;
        let mut ticker = tokio::time::interval(POLL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            self.check_stop()?;
            self.roots.verify_current()?;
            match self.sync_step(&mut dirty, reconcile).await {
                Ok(again) => reconcile = again,
                Err(VaultError::Filesystem(error))
                    if error.get_ref().is_some_and(|cause| cause.is::<GitBusy>()) =>
                {
                    // A checkout started during this pass. Replay the durable
                    // intent and rebuild the interrupted cut after it ends.
                    reconcile = true;
                    self.report(SyncPhase::WaitingForGit);
                }
                Err(VaultError::Canonical(error)) if retry_reconciliation(&error) => {
                    // Reconcile an incomplete cut before withdrawing a file
                    // or advancing the feed after a transient store failure.
                    reconcile = true;
                    self.report(SyncPhase::Reconciling);
                }
                Err(error) => return Err(error),
            }

            tokio::select! {
                biased;
                () = self.stopping.cancelled() => return Ok(()),
                command = controls.recv() => match command {
                    Some(Control::Reconcile) => reconcile = true,
                    Some(Control::Convert(request, reply)) => {
                        let result = self.convert(*request).await;
                        if self.status.borrow().phase == SyncPhase::Watching {
                            self.report(SyncPhase::Watching);
                        }
                        let _ = reply.send(result);
                    }
                    None => return Ok(()),
                },
                event = self.watcher.next() => dirty.merge(event),
                _ = ticker.tick() => {}
            }
        }
    }

    // Apply the same coverage rule to ordinary windows and events drained
    // during the inventory itself, including the tail of the canonical seed.
    fn needs_publication_recovery(&self, intent: &Intent) -> bool {
        let Action::Publish(action) = &intent.action else {
            return false;
        };
        action.abandoned
            || action.staged.is_some()
            || (action.purpose == PublishPurpose::Conversion
                && !self
                    .handoffs
                    .conversion_sources
                    .contains_key(&action.desired.note))
    }

    fn needs_inventory(&mut self, dirty: &mut Dirty) -> bool {
        if dirty.rescan || dirty.paths.is_empty() {
            return dirty.rescan;
        }
        // An editor can atomically replace an unrelated file whose name
        // is not portable. Only a confirmed regular file can be skipped.
        // A directory or an unaccounted name might conceal a moved note.
        dirty.paths.retain(|path| {
            if path_use(path) == PathUse::Notes && validate_relative_path(path).is_err() {
                #[cfg(unix)]
                if !crate::paths::is_note(path)
                    && (self.vault.is_regular_entry(path) || dirty.removed_files.contains(path))
                    && !self
                        .journal
                        .conflicts()
                        .contains_key(path.to_string_lossy().as_ref())
                    && !self.journal.has_conflict_under(path)
                    && !self.journal.blocks_input(path)
                {
                    return false;
                }
                dirty.rescan = true;
            }
            true
        });
        if dirty.rescan || dirty.paths.is_empty() {
            return dirty.rescan;
        }
        // A directory move may be the only event for a blocked child.
        // Its diagnostic can change while the purge or inventory is held.
        if dirty.paths.iter().any(|path| {
            let mut subtree = self.journal.conflicts_in_subtree(path);
            if self.inventory_incomplete {
                subtree.next().is_some()
            } else {
                subtree.any(|issue| {
                    matches!(
                        issue.reason,
                        ConflictReason::ClaimedPurgedIdentity
                            | ConflictReason::UnresolvedPublication
                    ) || (issue.reason == ConflictReason::ChangedWhilePublishing
                        && (issue.preserved_path.is_some()
                            || self
                                .journal
                                .intents_at(Path::new(&issue.path))
                                .next()
                                .is_some()))
                        || (issue.reason == ConflictReason::UnsafePath
                            && self
                                .journal
                                .intents_at(Path::new(&issue.path))
                                .any(|intent| self.needs_publication_recovery(intent)))
                })
            }
        }) || self
            .journal
            .capture_touched(&dirty.paths, self.inventory_incomplete)
        {
            return true;
        }
        let (slot_touched, _examined) = self.journal.has_slot_under(&dirty.paths);
        #[cfg(feature = "test-support")]
        {
            self.work.pending_intents_examined += _examined;
        }
        slot_touched
    }

    async fn sync_step(&mut self, dirty: &mut Dirty, reconcile: bool) -> Result<bool, VaultError> {
        self.resolved_folders.clear();
        if self.git_busy() {
            self.deferred_feed_since = None;
            if !self.reported(SyncPhase::WaitingForGit) {
                self.report(SyncPhase::WaitingForGit);
            }
            return Ok(reconcile);
        }
        // An installation of the native watch needs its own inventory cut.
        let mut needs_seed = reconcile || self.needs_inventory(dirty);
        let coverage = self
            .watcher
            .restore_native(self.inventory_incomplete && needs_seed)?;
        let restored = matches!(coverage, Coverage::Restored);
        if matches!(coverage, Coverage::Poll) && !needs_seed {
            let poll_recovery = self.journal.intents().any(|intent| {
                self.needs_publication_recovery(intent)
                    || (matches!(intent.action, Action::Publish(_))
                        && self
                            .journal
                            .conflicts()
                            .get(intent.target.to_string_lossy().as_ref())
                            .is_some_and(|issue| {
                                matches!(
                                    issue.reason,
                                    ConflictReason::ChangedWhilePublishing
                                        | ConflictReason::UnresolvedPublication
                                )
                            }))
            });
            if poll_recovery {
                needs_seed = true;
            } else {
                // Retry retained captures without triggering a full canonical
                // seed on every poll interval while a capture remains held.
                self.recover_captures(None)?;
                // A save or permission change can keep the old mtime. Poll
                // through the same root and filters as startup, including new
                // files and tracked destinations that may have disappeared.
                // Conflict copies are deliberately outside the import inventory.
                self.clear_missing_copies(None)?;
                dirty.paths.extend(self.inventory(Path::new(""))?);
                dirty
                    .paths
                    .extend(self.reserved.poll_paths().map(Path::to_owned));
                dirty
                    .paths
                    .extend(self.journal.intents().map(|plan| plan.target.clone()));
                dirty.paths.extend(
                    self.known
                        .values()
                        .map(|old| PathBuf::from(&old.path.relative)),
                );
            }
        }
        // Sample before loading handoffs. A later feed read can acknowledge
        // a purge that was not visible to that query. Its head must still
        // trigger a poll, even if the cursor has already caught up.
        let ctx = &self.config.context;
        let head = self.store.vault_head(ctx).await?;
        // A directory notification covers its descendants. PathBuf ordering
        // groups them together, so a single lower bound finds the first.
        let mut touched = dirty.paths.iter().any(|path| {
            let key = watcher_key(path);
            self.handoffs
                .attempted
                .range(key.clone()..)
                .next()
                .is_some_and(|(target, _)| target.starts_with(&key))
        });
        if !touched && !self.handoffs.index.is_empty() && !dirty.paths.is_empty() {
            let (intents, _examined) = self.journal.intents_under(&dirty.paths);
            #[cfg(feature = "test-support")]
            {
                self.work.pending_intents_examined += _examined;
            }
            touched = intents.into_iter().any(|intent| {
                matches!(
                    &intent.action,
                    Action::Publish(action)
                        if action.purpose == PublishPurpose::Note
                            && self.handoffs.index.has_note(&action.desired.note)
                )
            });
        }
        let refresh = needs_seed
            || restored
            || touched
            || match self.handoffs.through {
                None => true,
                Some(after) if after != head => {
                    self.store
                        .vault_purged_since(ctx, &self.binding, after)
                        .await?
                }
                Some(_) => self.store.vault_binding(ctx).await?.as_ref() != Some(&self.binding),
            };
        let mut handoffs = if refresh {
            let rows = HandoffTracker::load(&self.store, ctx, &self.binding).await?;
            #[cfg(feature = "test-support")]
            {
                self.work.polled_handoffs += rows.len() as u64;
            }
            rows
        } else {
            Vec::new()
        };
        self.handoffs.through = Some(head);
        let pending_purge = handoffs.iter().any(|handoff| handoff.new_note.is_none());
        let settled = if needs_seed || restored || (pending_purge && !self.inventory_incomplete) {
            self.report(SyncPhase::Reconciling);
            self.reconcile_all(dirty).await?
        } else {
            if refresh {
                self.handoffs.index = disk::index_handoffs(&handoffs);
                if self.apply_handoffs(&handoffs, Some(dirty)).await? {
                    handoffs =
                        HandoffTracker::load(&self.store, &self.config.context, &self.binding)
                            .await?;
                    self.handoffs.index = disk::index_handoffs(&handoffs);
                }
            }
            let complete = !self.inventory_incomplete;
            self.resume_disk_changes(dirty).await?;
            let active = self.process_dirty(std::mem::take(dirty)).await?;
            let idle = !active && head == self.binding.cursor;
            // Rebuild coverage once on the transition, without
            // polling persistently inaccessible paths on subsequent ticks.
            if complete && self.inventory_incomplete {
                return Ok(true);
            }
            let (defer_feed, feed_expired) = if self.watcher.has_pending_events() {
                let since = *self.deferred_feed_since.get_or_insert_with(Instant::now);
                if since.elapsed() < MAX_FEED_DEFER {
                    (true, false)
                } else {
                    (false, true)
                }
            } else {
                self.deferred_feed_since = None;
                (false, false)
            };
            let settled = if defer_feed {
                true
            } else {
                self.deferred_feed_since = None;
                let settled = idle || self.read_changes().await?;
                self.confirmed_edits.clear();
                settled
            };
            let resumed = if defer_feed || (!feed_expired && self.watcher.has_pending_events()) {
                false
            } else {
                self.resume_deferred().await?
            };
            // Polling a held pin alone does not change the snapshot. Avoid
            // walking every reserved material and copying all conflicts.
            if !active
                && (idle || defer_feed)
                && !refresh
                && !resumed
                && matches!(coverage, Coverage::Unchanged)
                && self.reported(SyncPhase::Watching)
            {
                return Ok(false);
            }
            settled
        };
        if matches!(coverage, Coverage::Poll) {
            self.watcher.finish_poll();
        }
        if settled {
            self.report(SyncPhase::Watching);
        }
        Ok(!settled)
    }

    async fn reconcile_all(&mut self, dirty: &mut Dirty) -> Result<bool, VaultError> {
        // A lost writer reply may have moved or removed a binding in SQL.
        self.has_prior_bindings = self
            .store
            .has_prior_vault_bindings(&self.config.context, &self.binding)
            .await?;
        self.known.clear();
        self.retry_paths.clear();
        self.confirmed_edits.clear();
        self.waiting_for_path.clear();
        self.resolved_folders.clear();
        self.deferred_feed_since = None;
        let loss = self.watcher.loss();
        // The worker may already have drained pairs while waiting for Git.
        // Keep them in order across inventory retries until disk admission.
        dirty.merge(self.watcher.take());
        if self.watcher.backend_lost() {
            return Ok(false);
        }
        // A full scan supersedes directory events without expanding them.
        // Cover those subtrees before discarding their names.
        #[cfg(target_os = "linux")]
        if dirty.rescan || !dirty.paths.is_empty() {
            self.watcher.restore_native(true)?;
        }
        // A polling backend can miss brief namespace transitions between samples.
        self.inventory_incomplete = self.watcher.is_polling();
        dirty.paths.clear();
        dirty.rescan = false;
        self.recover_captures(None)?;
        self.recover_preparations().await?;
        let handoffs =
            HandoffTracker::load(&self.store, &self.config.context, &self.binding).await?;
        self.handoffs.index = disk::index_handoffs(&handoffs);
        self.recover_publications(&handoffs).await?;
        self.clear_missing_copies(None)?;
        self.reserved.recover(self.vault)?;
        self.apply_handoffs(&handoffs, None).await?;
        let refreshed =
            HandoffTracker::load(&self.store, &self.config.context, &self.binding).await?;
        // A concurrent purge or conversion can mutate or add a handoff row in
        // place while recovery runs. Restart the cut on the fresh snapshot.
        let prior: HashMap<&NoteId, &VaultHandoff> = handoffs
            .iter()
            .map(|handoff| (&handoff.old_note, handoff))
            .collect();
        if refreshed
            .iter()
            .any(|next| prior.get(&next.old_note) != Some(&next))
        {
            return Ok(false);
        }
        let handoffs = refreshed;
        self.handoffs.index = disk::index_handoffs(&handoffs);
        let pass1_disk = self.enumerate_disk(Path::new(""), true)?;
        let mut paths: HashSet<PathBuf> = pass1_disk.keys().cloned().collect();
        self.include_prior_conflicts(&mut paths, Path::new(""));
        self.add_previous_paths(&mut paths, None).await?;
        dirty.merge(self.watcher.take());
        if self.needs_inventory(dirty) || self.watcher.loss() != loss || self.git_busy() {
            return Ok(false);
        }
        paths.extend(
            self.expand_reconcile_paths(std::mem::take(&mut dirty.paths))
                .await?,
        );
        let renames = std::mem::take(dirty).renames;
        // A fresh inventory reconstructs the claimants from the disk and
        // the original bindings, which stay intact until a move commits.
        self.unresolved_moves = disk::MoveIndex::default();
        self.reconcile_disk(paths, renames, false).await?;
        if self.watcher.loss() != loss || self.git_busy() {
            return Ok(false);
        }
        if !self
            .finish_reconcile_pass2(&pass1_disk, &handoffs, dirty)
            .await?
        {
            return Ok(false);
        }
        if !self.seed().await? {
            return Ok(false);
        }
        self.prune_detached_paths()?;
        self.resume_deferred().await?;
        let mut unsettled = self.watcher.take();
        if self.watcher.loss() != loss || self.git_busy() || self.needs_inventory(&mut unsettled) {
            *dirty = unsettled;
            return Ok(false);
        }
        if !unsettled.is_empty() || !self.retry_paths.is_empty() {
            self.resolved_folders.clear();
            self.process_dirty(unsettled).await?;
            if self.watcher.loss() != loss || self.git_busy() {
                return Ok(false);
            }
        }
        // Ordinary purge work is only retired after the stable full cut.
        if self.inventory_incomplete {
            return Ok(true);
        }
        let mut released = BTreeSet::new();
        for handoff in handoffs
            .into_iter()
            .filter(|handoff| handoff.new_note.is_none())
        {
            if self.has_unresolved_purge_work(&handoff) {
                self.inventory_incomplete = true;
                continue;
            }
            if !self.watcher.quiet_since(loss) || self.git_busy() {
                return Ok(false);
            }
            let key = handoff.observation.path.key.clone();
            self.journal.clear_conversion_name(&handoff.old_note)?;
            self.clear_move_claims(&handoff.old_note)?;
            match self
                .store
                .complete_vault_purge(
                    self.config.context.clone(),
                    &self.binding,
                    handoff,
                    self.watcher.deletion_fence(loss),
                )
                .await
            {
                Ok(()) => {
                    self.handoffs.through = None;
                    self.handoffs.purge_paths.remove(&key);
                    released.extend(self.release_waiters(&key));
                }
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale =>
                {
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
            }
        }
        // Publishing any successor creates watcher events. Finish the
        // stable inventory cut for all purges before producing those events.
        for note in released {
            self.check_stop()?;
            self.materialize(&note).await?;
        }
        Ok(true)
    }

    async fn expand_reconcile_paths(
        &mut self,
        paths: HashSet<PathBuf>,
    ) -> Result<HashSet<PathBuf>, VaultError> {
        self.clear_missing_copies(Some(&paths))?;
        self.expand(paths).await
    }

    async fn finish_reconcile_pass2(
        &mut self,
        pass1_disk: &HashMap<PathBuf, EntryFingerprint>,
        handoffs: &[VaultHandoff],
        dirty: &mut Dirty,
    ) -> Result<bool, VaultError> {
        // Complete removal classification on a stable cut. Retain rename
        // pairs and process any arrivals from the inventory/import interval
        // before allowing the old paths to be classified as deletions.
        let mut tail = self.watcher.take();
        if self.needs_inventory(&mut tail) {
            *dirty = tail;
            return Ok(false);
        }
        if !self.retry_paths.is_empty() || handoffs.iter().any(|handoff| handoff.new_note.is_none())
        {
            for (path, fingerprint) in self.enumerate_disk(Path::new(""), false)? {
                if pass1_disk.get(&path) != Some(&fingerprint) {
                    tail.paths.insert(path);
                }
            }
        }
        tail.paths.extend(self.retry_paths.drain());
        self.include_move_claims(&mut tail.paths);
        let tail_paths = self.expand_reconcile_paths(tail.paths).await?;
        self.resolved_folders.clear();
        self.reconcile_disk(tail_paths, tail.renames, true).await?;
        Ok(true)
    }
}

fn retry_reconciliation(error: &PortError) -> bool {
    match error {
        PortError::DeadlineExceeded(failure) | PortError::Unavailable(failure)
            if failure.effect() == CommitEffect::NotCommitted =>
        {
            true
        }
        PortError::DeadlineExceeded(failure) | PortError::Unavailable(failure) => {
            failure.retry() != RetryAdvice::Never
        }
        _ => false,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        filesystem::{FileStamp, tests::target_near_path_max},
        publication,
    };
    use std::fs;

    use notarium_canonical::{
        CanonicalConfig, CanonicalRuntime, CreateSpaceSpec, SqlBackendConfig,
    };
    use notarium_core::{
        auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
        classes::{DocClass, VAULT_IDENTITY_FIELD},
        epoch::DataRoot,
        ids::{
            CommandKey, GrantId, HistoryIncarnation, InstallationId, LeaseEpoch, PrincipalId,
            RequestId, SpaceId,
        },
        ports::{
            CallBudget, CreateNote, DeleteDisposition, DeleteNote, ExternalObservation,
            ExternalObservationResult, NoteWritePort, ObservedContent, Preconditions, RenameNote,
        },
        receipt::CommandIdentity,
    };

    struct TestEnv {
        _temp: tempfile::TempDir,
        root: PathBuf,
        roots: Arc<ValidatedRoots>,
        scope: HistoryScope,
        store: CanonicalStore,
        runtime: CanonicalRuntime,
    }

    fn test_principal() -> PrincipalId {
        PrincipalId::from_bytes([41; 16])
    }

    fn test_context(scope: &HistoryScope) -> SpaceContext {
        SpaceContext::new(
            EngineAuthContext::for_human(VerifiedHuman::attest(
                test_principal(),
                GrantId::from_bytes([42; 16]),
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
            CallBudget {
                request: RequestId::from_bytes([43; 16]),
                cancellation: Default::default(),
                remaining: Duration::from_secs(15),
            },
        )
        .unwrap()
    }

    fn test_identity(scope: &HistoryScope, tag: u8) -> CommandIdentity {
        CommandIdentity {
            scope: scope.clone(),
            actor: test_principal(),
            key: CommandKey::from_bytes([tag; 16]),
            hash: ContentDigest::from_bytes([tag; 32]),
        }
    }

    impl TestEnv {
        async fn open() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let base = fs::canonicalize(temp.path()).unwrap();
            let root = base.join("markdown");
            fs::create_dir(&root).unwrap();
            let data = DataRoot::new(base.join("private"));
            let roots = Arc::new(ValidatedRoots::open(&data, Some(&root)).unwrap());
            let mut config =
                CanonicalConfig::local_default(InstallationId::from_bytes([40; 16]), data);
            if let SqlBackendConfig::Sqlite {
                read_pool_size,
                read_deadline,
                ..
            } = &mut config.sql
            {
                *read_pool_size = 2;
                *read_deadline = Duration::from_secs(2);
            }
            let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
            let record = store
                .create_space(CreateSpaceSpec {
                    space_id: SpaceId::from_bytes([44; 16]),
                    incarnation: HistoryIncarnation::from_bytes([45; 16]),
                    root_folder_id: FolderId::from_bytes([46; 16]),
                    kind: SpaceKind::Personal,
                    slug: "unit".into(),
                    owner: test_principal(),
                    active_epoch: LeaseEpoch::new(1).unwrap(),
                    initial_last_seq: SpaceSeq::ZERO,
                    created_at: None,
                })
                .await
                .unwrap();
            Self {
                _temp: temp,
                root,
                roots,
                scope: record.scope,
                store,
                runtime,
            }
        }

        async fn open_worker(&self) -> Worker<'_> {
            let (status_tx, _status_rx) = watch::channel(VaultStatus {
                phase: SyncPhase::Starting,
                cursor: SpaceSeq::ZERO,
                conflicts: Vec::new(),
                work: VaultWork::default(),
                failure: None,
            });
            Worker::open(
                &self.roots,
                self.store.clone(),
                VaultConfig {
                    context: test_context(&self.scope),
                    owned_abilities: Vec::new(),
                    live_collaboration: None,
                    replace_binding: false,
                },
                Cancellation::default(),
                status_tx,
            )
            .await
            .unwrap()
        }

        async fn create(&self, slug: &str, tag: u8, carrier: &str) -> NoteId {
            let note = NoteId::from_bytes([tag; 16]);
            self.store
                .create_note(
                    test_context(&self.scope),
                    Mutation {
                        identity: test_identity(&self.scope, tag),
                        preconditions: Preconditions::default(),
                        input: CreateNote {
                            folder_page: false,
                            note: note.clone(),
                            parent: None,
                            slug: slug.into(),
                            class: DocClass::UserDoc,
                            carrier: carrier.into(),
                        },
                    },
                )
                .await
                .unwrap();
            note
        }

        async fn edit(&self, note: &NoteId, tag: u8, carrier: &str) {
            let ctx = test_context(&self.scope);
            let current = self
                .store
                .read_vault_note(&ctx, note)
                .await
                .unwrap()
                .unwrap();
            let result = self
                .store
                .accept_external_observation(
                    ctx,
                    Mutation {
                        identity: test_identity(&self.scope, tag),
                        preconditions: Preconditions::default(),
                        input: ExternalObservation {
                            note: note.clone(),
                            base_revision: current.note.revision,
                            observed_digest: notarium_syntax::content_digest(carrier),
                            disk_identity: ContentDigest::from_bytes([tag; 32]),
                            content: ObservedContent::Carrier(carrier.into()),
                        },
                    },
                )
                .await
                .unwrap();
            assert!(matches!(result, ExternalObservationResult::Committed(_)));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn in_place_name_collision_with_own_intent_recovers_without_deadlock() {
        let env = TestEnv::open().await;
        let note = env.create("alpha", 50, "# Rev 1\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let alpha = env.root.join("alpha.md");
        let stamp1 = worker
            .read_disk(Path::new("alpha.md"))
            .unwrap()
            .unwrap()
            .stamp;

        // Advance canonical head to rev 2 and leave an own in-place PublishPurpose::Note
        // intent + NameCollision conflict (as produced by a transient publish conflict).
        env.edit(&note, 51, "# Rev 2\n").await;
        let current = env
            .store
            .read_vault_note(&test_context(&env.scope), &note)
            .await
            .unwrap()
            .unwrap();
        let bytes2 = crate::carrier::materialize(&current.carrier, current.class, &note).unwrap();
        let desired = crate::journal::DesiredFile {
            note: note.clone(),
            revision: current.note.revision.clone(),
            ancestors: current.ancestors.clone(),
            carrier_digest: current.carrier_digest,
            disk_digest: crate::paths::digest(bytes2.as_bytes()),
            conversion_path: None,
        };
        let mut intent = crate::publication::plan(
            &mut worker.journal,
            PathBuf::from("alpha.md"),
            Some(stamp1),
            desired,
            PublishPurpose::Note,
            None,
        )
        .unwrap();
        let slot = crate::publication::slot(&intent).unwrap();
        let staged = worker
            .vault
            .stage(Path::new("alpha.md"), &slot, bytes2.as_bytes())
            .unwrap();
        if let Action::Publish(action) = &mut intent.action {
            action.staged = Some(staged);
        }
        worker.journal.save_intent(&intent).unwrap();
        worker
            .conflict(Path::new("alpha.md"), ConflictReason::NameCollision, None)
            .unwrap();

        // Retrying materialize must complete publication and clear NameCollision.
        worker.materialize(&note).await.unwrap();
        assert!(worker.journal.conflicts().is_empty());
        assert!(worker.journal.intents().next().is_none());
        assert_eq!(fs::read_to_string(&alpha).unwrap(), bytes2);

        // Conversely, NameCollision WITHOUT an own in-place intent must still block materialize.
        env.edit(&note, 52, "# Rev 3\n").await;
        worker
            .conflict(Path::new("alpha.md"), ConflictReason::NameCollision, None)
            .unwrap();
        worker.materialize(&note).await.unwrap();
        assert_eq!(fs::read_to_string(&alpha).unwrap(), bytes2);
        assert!(
            worker
                .journal
                .conflicts()
                .get("alpha.md")
                .is_some_and(|issue| issue.reason == ConflictReason::NameCollision)
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_watcher_events_defer_canonical_overwrite_until_window_drains() {
        use notify::{
            Event, EventKind,
            event::{ModifyKind, RenameMode},
        };

        let env = TestEnv::open().await;
        let alpha_id = env.create("alpha", 60, "# Alpha\n").await;
        let beta_id = env.create("beta", 61, "# Beta v1\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let _ = worker.watcher.take();

        let alpha = env.root.join("alpha.md");
        let beta = env.root.join("beta.md");
        let cursor_before = worker.binding.cursor;

        // Canonical edit to beta races with an in-flight disk rename alpha.md -> beta.md
        // still sitting inside the watcher's quiet coalescing window.
        env.edit(&beta_id, 62, "# Beta v2 canonical\n").await;
        fs::write(&alpha, "# Alpha edited headerless\n").unwrap();
        fs::rename(&alpha, &beta).unwrap();
        worker.watcher.push_for_test(
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(env.root.join("alpha.md"))
                .add_path(env.root.join("beta.md")),
        );
        assert!(worker.watcher.has_pending_events());

        // Ticker-driven sync_step must defer read_changes while events are pending.
        let mut empty = Dirty::default();
        assert!(!worker.sync_step(&mut empty, false).await.unwrap());
        assert_eq!(worker.binding.cursor, cursor_before);
        assert_eq!(
            fs::read_to_string(&beta).unwrap(),
            "# Alpha edited headerless\n"
        );

        // Direct materialize during an already-running feed must also defer when the
        // inode changed and watcher events are pending.
        worker.materialize(&beta_id).await.unwrap();
        assert!(worker.deferred.contains(&beta_id));
        assert_eq!(
            fs::read_to_string(&beta).unwrap(),
            "# Alpha edited headerless\n"
        );

        // Once the quiet window drains, disk admission classifies the rename as a collision
        // instead of overwriting alpha's moved content with beta's canonical edit.
        let mut drained = worker.watcher.take();
        worker.sync_step(&mut drained, false).await.unwrap();
        assert_eq!(
            fs::read_to_string(&beta).unwrap(),
            "# Alpha edited headerless\n"
        );
        assert!(
            worker
                .journal
                .conflicts()
                .get("beta.md")
                .is_some_and(|issue| issue.reason == ConflictReason::NameCollision)
        );
        assert!(
            env.store
                .read_vault_note(&test_context(&env.scope), &alpha_id)
                .await
                .unwrap()
                .is_some()
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finish_committed_mint_evicts_old_note_from_known_when_git_is_busy() {
        const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");

        let env = TestEnv::open().await;
        let old_note = env.create("secret", 70, "# Plaintext\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        assert!(worker.known.values().any(|obs| obs.note == old_note));

        let ctx = test_context(&env.scope);
        let current = env
            .store
            .read_vault_note(&ctx, &old_note)
            .await
            .unwrap()
            .unwrap();
        let new_note = NoteId::from_bytes([71; 16]);
        let request = Mutation {
            identity: test_identity(&env.scope, 71),
            preconditions: Preconditions {
                revision: Some(current.note.revision.clone()),
                ..Default::default()
            },
            input: MintAndPurge {
                old_note: old_note.clone(),
                expected_revision: current.note.revision,
                new_note: new_note.clone(),
                new_slug: None,
                encrypted_carrier: format!(
                    "---\nclass: encrypted-note\n---\n# Private\n```age\n{ARMOR}```\n"
                ),
            },
        };
        env.store
            .mint_and_purge(ctx, request.clone())
            .await
            .unwrap();

        fs::create_dir(env.root.join(".git")).unwrap();
        fs::write(env.root.join(".git/index.lock"), "").unwrap();
        let conversion = worker.convert(request).await.unwrap();
        assert_eq!(conversion.publication, ConversionPublication::Pending);
        assert!(
            !worker.known.values().any(|obs| obs.note == old_note),
            "old_note must be evicted from known even when git_busy returns Pending"
        );

        // Full add_previous_paths snapshot replacement must also drop any ghost entries.
        let ghost = VaultObservation {
            note: old_note.clone(),
            revision: RevisionId::from_bytes([72; 16]),
            path: vault_path(Path::new("ghost.md")).unwrap(),
            ancestors: vec![],
            file: worker
                .known
                .values()
                .next()
                .map(|o| o.file.clone())
                .unwrap_or_else(|| notarium_canonical::vault::VaultFileStamp {
                    identity: ContentDigest::from_bytes([1; 32]),
                    size: 1,
                    mtime_seconds: 0,
                    mtime_nanos: 0,
                    digest: ContentDigest::from_bytes([2; 32]),
                }),
            carrier_digest: ContentDigest::from_bytes([3; 32]),
        };
        worker.known.insert("ghost.md".into(), ghost);
        let mut paths = HashSet::new();
        worker.add_previous_paths(&mut paths, None).await.unwrap();
        assert!(!worker.known.contains_key("ghost.md"));

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canonical_trash_and_rename_clear_move_claims_unblocking_target_edits() {
        let env = TestEnv::open().await;
        let a_trash = env.create("a-trash", 80, "# A trash\n").await;
        let a_rename = env.create("a-rename", 81, "# A rename\n").await;
        let b = env.create("b", 82, "# B v1\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());

        let obs_trash = worker.known["a-trash.md"].clone();
        let obs_rename = worker.known["a-rename.md"].clone();
        worker.claim_move(&obs_trash, Path::new("b.md"), true, false);
        worker.claim_move(&obs_rename, Path::new("b.md"), true, false);

        // Canonically trash a_trash and canonically rename a_rename -> gamma.
        let ctx = test_context(&env.scope);
        env.store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 83),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: a_trash.clone(),
                        disposition: DeleteDisposition::Trash,
                    },
                },
            )
            .await
            .unwrap();
        worker.materialize(&a_trash).await.unwrap();
        assert!(!worker.unresolved_moves.contains_key(&a_trash));

        env.store
            .rename_note(
                ctx,
                Mutation {
                    identity: test_identity(&env.scope, 84),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: a_rename.clone(),
                        slug: "gamma".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        worker.materialize(&a_rename).await.unwrap();
        assert!(!worker.unresolved_moves.contains_key(&a_rename));
        assert!(env.root.join("gamma.md").exists());

        // Subsequent canonical edit to B on b.md must publish cleanly (not blocked).
        env.edit(&b, 85, "# B v2\n").await;
        worker.materialize(&b).await.unwrap();
        assert!(
            fs::read_to_string(env.root.join("b.md"))
                .unwrap()
                .contains("# B v2\n")
        );

        // prune_detached_paths must drop both detached and relocated claims while
        // keeping claims that still match the live observation's path and identity.
        let obs_b = worker.known["b.md"].clone();
        worker.claim_move(&obs_trash, Path::new("b.md"), true, false);
        worker.claim_move(&obs_rename, Path::new("b.md"), true, false);
        worker.claim_move(&obs_b, Path::new("other.md"), true, false);
        worker.prune_detached_paths().unwrap();
        assert!(!worker.unresolved_moves.contains_key(&a_trash));
        assert!(!worker.unresolved_moves.contains_key(&a_rename));
        assert!(worker.unresolved_moves.contains_key(&b));

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[test]
    fn retry_reconciliation_retries_not_committed_unavailable_and_respects_retry_advice() {
        use notarium_core::error::OperationalFailure;

        let diag = ContentDigest::from_bytes([9; 32]);
        let not_committed_never =
            OperationalFailure::new(diag, CommitEffect::NotCommitted, RetryAdvice::Never, false)
                .unwrap();
        let unknown_never =
            OperationalFailure::new(diag, CommitEffect::Unknown, RetryAdvice::Never, false)
                .unwrap();
        let unknown_after = OperationalFailure::new(
            diag,
            CommitEffect::Unknown,
            RetryAdvice::After(Duration::from_millis(50)),
            true,
        )
        .unwrap();

        assert!(retry_reconciliation(&PortError::Unavailable(
            not_committed_never
        )));
        assert!(retry_reconciliation(&PortError::DeadlineExceeded(
            not_committed_never
        )));
        assert!(!retry_reconciliation(&PortError::Unavailable(
            unknown_never
        )));
        assert!(retry_reconciliation(&PortError::Unavailable(unknown_after)));
        assert!(!retry_reconciliation(&PortError::Internal(
            not_committed_never
        )));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconcile_pass2_discovers_unnotified_moves_without_rehashing_unchanged_notes() {
        let env = TestEnv::open().await;
        fs::create_dir(env.root.join("dir1")).unwrap();
        fs::create_dir(env.root.join("dir2")).unwrap();
        fs::write(env.root.join("dir2/a.md"), "# Moved note\n").unwrap();
        fs::write(env.root.join("dir2/purged.md"), "# Purged note\n").unwrap();
        for index in 0..10 {
            fs::write(
                env.root.join(format!("unchanged-{index:02}.md")),
                format!("# Unchanged {index}\n"),
            )
            .unwrap();
        }
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let a_id = worker.known["dir2/a.md"].note.clone();
        let purged_id = worker.known["dir2/purged.md"].note.clone();
        let mut pass1_disk = worker.enumerate_disk(Path::new(""), false).unwrap();
        drop(worker);

        // Perform the cross-directory move with no watcher running so Pass 2 cannot rely on
        // an in-flight OS notification: Pass 1 saw only the unchanged notes and queued dir2/a.md.
        fs::rename(env.root.join("dir2/a.md"), env.root.join("dir1/a.md")).unwrap();
        let mut worker = env.open_worker().await;
        worker
            .add_previous_paths(&mut HashSet::new(), None)
            .await
            .unwrap();
        pass1_disk.remove(Path::new("dir2/a.md"));
        worker.retry_paths.insert(PathBuf::from("dir2/a.md"));

        let hashed_before = worker.work.hashed_files;
        let mut tail_dirty = Dirty::default();
        assert!(
            worker
                .finish_reconcile_pass2(&pass1_disk, &[], &mut tail_dirty)
                .await
                .unwrap()
        );
        let hashed_delta = worker.work.hashed_files - hashed_before;
        assert!(
            hashed_delta > 0 && hashed_delta < 10,
            "pass 2 must inspect newly discovered paths without rehashing unchanged notes: delta={hashed_delta}"
        );
        let ctx = test_context(&env.scope);
        assert!(
            env.store
                .read_vault_note(&ctx, &a_id)
                .await
                .unwrap()
                .is_some(),
            "unnotified move discovered in pass 2 must preserve NoteId instead of trashing"
        );
        let moved_obs = env
            .store
            .vault_observation_for(&ctx, &worker.binding, &a_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(moved_obs.path.relative, "dir1/a.md");
        let mut pass1_disk = worker.enumerate_disk(Path::new(""), false).unwrap();
        drop(worker);

        // Purge dir2/purged.md and move + edit it to dir1/purged.md offline before Pass 2 with
        // an active ordinary purge handoff and empty retry_paths.
        env.store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 95),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: purged_id,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let moved_purged = env.root.join("dir1/purged.md");
        fs::rename(env.root.join("dir2/purged.md"), &moved_purged).unwrap();
        let body = fs::read_to_string(&moved_purged).unwrap();
        fs::write(&moved_purged, format!("{body}\nEdited after move\n")).unwrap();

        let mut worker = env.open_worker().await;
        let handoffs = HandoffTracker::load(&worker.store, &ctx, &worker.binding)
            .await
            .unwrap();
        assert_eq!(handoffs.len(), 1);
        assert!(handoffs[0].new_note.is_none());
        worker.handoffs.index = disk::index_handoffs(&handoffs);
        pass1_disk.remove(Path::new("dir2/purged.md"));
        worker.retry_paths.clear();
        worker.inventory_incomplete = false;

        let hashed_before = worker.work.hashed_files;
        assert!(
            worker
                .finish_reconcile_pass2(&pass1_disk, &handoffs, &mut tail_dirty)
                .await
                .unwrap()
        );
        let hashed_delta = worker.work.hashed_files - hashed_before;
        assert!(
            hashed_delta > 0 && hashed_delta < 10,
            "purge pass 2 must not rehash unchanged notes: delta={hashed_delta}"
        );
        assert!(
            worker.inventory_incomplete,
            "unnotified moved purged file must mark inventory incomplete to block premature purge completion"
        );
        assert!(
            worker
                .journal
                .conflicts()
                .get("dir1/purged.md")
                .is_some_and(|issue| issue.reason == ConflictReason::ClaimedPurgedIdentity)
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_watcher_events_allow_bounded_feed_progress_after_max_defer() {
        use notify::{Event, EventKind};

        let env = TestEnv::open().await;
        let alpha_id = env.create("alpha", 90, "# Alpha v1\n").await;
        let beta_id = env.create("beta", 91, "# Beta v1\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let _ = worker.watcher.take();

        let cursor_before = worker.binding.cursor;
        env.edit(&alpha_id, 92, "# Alpha v2 canonical\n").await;
        worker.confirmed_edits.insert(
            beta_id.clone(),
            (
                RevisionId::from_bytes([93; 16]),
                SpaceSeq::new(999).unwrap(),
            ),
        );
        worker.deferred.insert(beta_id.clone());
        worker
            .watcher
            .push_for_test(Event::new(EventKind::Any).add_path(env.root.join("unrelated.md")));
        assert!(worker.watcher.has_pending_events());

        // Inside MAX_FEED_DEFER, pending watcher events still defer the canonical feed.
        let mut empty = Dirty::default();
        assert!(!worker.sync_step(&mut empty, false).await.unwrap());
        assert_eq!(worker.binding.cursor, cursor_before);
        assert!(!worker.confirmed_edits.is_empty());
        assert!(worker.deferred.contains(&beta_id));
        assert!(worker.deferred_feed_since.is_some());

        // Once deferral ages past MAX_FEED_DEFER, sync_step must make bounded progress
        // even while watcher events remain pending.
        worker.deferred_feed_since = Some(
            Instant::now()
                .checked_sub(MAX_FEED_DEFER + Duration::from_millis(10))
                .expect("monotonic clock supports subtracting MAX_FEED_DEFER"),
        );
        assert!(worker.watcher.has_pending_events());
        assert!(!worker.sync_step(&mut empty, false).await.unwrap());
        assert!(worker.binding.cursor > cursor_before);
        assert!(worker.confirmed_edits.is_empty());
        assert!(!worker.deferred.contains(&beta_id));
        assert!(worker.deferred_feed_since.is_none());
        assert!(
            fs::read_to_string(env.root.join("alpha.md"))
                .unwrap()
                .contains("# Alpha v2 canonical\n")
        );

        // WaitingForGit must clear a stale deferred_feed_since so post-git watcher events
        // receive a fresh grace window.
        fs::create_dir(env.root.join(".git")).unwrap();
        let git_lock = env.root.join(".git/index.lock");
        fs::write(&git_lock, b"").unwrap();
        worker.deferred_feed_since = Some(
            Instant::now()
                .checked_sub(MAX_FEED_DEFER + Duration::from_millis(10))
                .expect("monotonic clock supports subtracting MAX_FEED_DEFER"),
        );
        assert!(!worker.sync_step(&mut empty, false).await.unwrap());
        assert!(worker.deferred_feed_since.is_none());
        fs::remove_file(&git_lock).unwrap();

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconcile_dirty_and_tail_clear_removed_conflict_copies() {
        use notify::{Event, EventKind, event::RemoveKind};

        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let _ = worker.watcher.take();

        let make_desired = |tag: u8| crate::journal::DesiredFile {
            note: NoteId::from_bytes([tag; 16]),
            revision: RevisionId::from_bytes([tag + 1; 16]),
            ancestors: vec![],
            carrier_digest: ContentDigest::from_bytes([tag; 32]),
            disk_digest: ContentDigest::from_bytes([tag + 1; 32]),
            conversion_path: None,
        };

        // Pass 1 dirty arrival clears both journal.copies and CiphertextConflict.
        let desired1 = make_desired(100);
        let copy1 = PathBuf::from(format!("cipher1.conflict-{}.md", desired1.revision));
        worker
            .journal
            .record_conflict_copy(&copy1, &desired1)
            .unwrap();
        worker
            .conflict(
                Path::new("cipher1.md"),
                ConflictReason::CiphertextConflict,
                Some(copy1.clone()),
            )
            .unwrap();
        assert!(worker.journal.is_conflict_copy(&copy1));
        assert!(
            worker
                .journal
                .conflicts()
                .contains_key(copy1.to_str().unwrap())
        );

        let expanded = worker
            .expand_reconcile_paths(HashSet::from([copy1.clone()]))
            .await
            .unwrap();
        assert!(expanded.is_empty());
        assert!(!worker.journal.is_conflict_copy(&copy1));
        assert!(
            !worker
                .journal
                .conflicts()
                .contains_key(copy1.to_str().unwrap())
        );

        // Pass 2 tail arrival also clears both journal.copies and CiphertextConflict.
        let desired2 = make_desired(102);
        let copy2 = PathBuf::from(format!("cipher2.conflict-{}.md", desired2.revision));
        worker
            .journal
            .record_conflict_copy(&copy2, &desired2)
            .unwrap();
        worker
            .conflict(
                Path::new("cipher2.md"),
                ConflictReason::CiphertextConflict,
                Some(copy2.clone()),
            )
            .unwrap();
        worker.watcher.push_for_test(
            Event::new(EventKind::Remove(RemoveKind::File)).add_path(env.root.join(&copy2)),
        );
        let mut tail_dirty = Dirty::default();
        assert!(
            worker
                .finish_reconcile_pass2(&HashMap::new(), &[], &mut tail_dirty)
                .await
                .unwrap()
        );
        assert!(!worker.journal.is_conflict_copy(&copy2));
        assert!(
            !worker
                .journal
                .conflicts()
                .contains_key(copy2.to_str().unwrap())
        );

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn case_and_unicode_aliases_block_publication_and_move_claims() {
        let env = TestEnv::open().await;
        let alpha_id = env.create("alpha", 110, "# Alpha\n").await;
        let beta_id = env.create("beta", 111, "# Beta v1\n").await;
        let cafe_id = env.create("Caf\u{00e9}", 112, "# Cafe v1\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());

        // MoveIndex::foreign_target and blocks_publication must fold case and Unicode.
        let alpha_obs = worker.known["alpha.md"].clone();
        worker.claim_move(&alpha_obs, Path::new("Beta.md"), true, false);
        worker.claim_move(&alpha_obs, Path::new("Cafe\u{0301}.md"), true, false);
        for target in ["beta.md", "BETA.MD", "Caf\u{00e9}.md"] {
            assert!(
                worker
                    .unresolved_moves
                    .foreign_target(Path::new(target), &beta_id)
            );
        }
        for unrelated in ["alpha.md", "other.md"] {
            assert!(
                !worker
                    .unresolved_moves
                    .foreign_target(Path::new(unrelated), &beta_id)
            );
        }
        assert!(worker.blocks_publication(Path::new("beta.md"), &beta_id));
        assert!(worker.blocks_publication(Path::new("Caf\u{00e9}.md"), &cafe_id));
        assert!(!worker.blocks_publication(Path::new("beta.md"), &alpha_id));

        // While the foreign move claim targets "Beta.md", canonical edits to beta.md are blocked.
        let beta_path = env.root.join("beta.md");
        let beta_before = fs::read_to_string(&beta_path).unwrap();
        env.edit(&beta_id, 113, "# Beta v2\n").await;
        worker.materialize(&beta_id).await.unwrap();
        assert_eq!(fs::read_to_string(&beta_path).unwrap(), beta_before);
        worker.clear_move_claims(&alpha_id).unwrap();

        // Conflicts recorded under a different case or NFD spelling must block publication.
        worker
            .conflict(
                Path::new("Beta.md"),
                ConflictReason::ClaimedPurgedIdentity,
                None,
            )
            .unwrap();
        worker
            .conflict(
                Path::new("Cafe\u{0301}.md"),
                ConflictReason::UnresolvedPublication,
                None,
            )
            .unwrap();
        assert!(worker.blocks_publication(Path::new("beta.md"), &beta_id));
        assert!(worker.blocks_publication(Path::new("Caf\u{00e9}.md"), &cafe_id));
        worker.clear_conflict(Path::new("Beta.md")).unwrap();
        worker.clear_conflict(Path::new("Cafe\u{0301}.md")).unwrap();

        // A NameCollision conflict under a case alias must block in-place materialize on beta.md.
        worker
            .conflict(Path::new("Beta.md"), ConflictReason::NameCollision, None)
            .unwrap();
        worker.materialize(&beta_id).await.unwrap();
        assert_eq!(fs::read_to_string(&beta_path).unwrap(), beta_before);
        worker.clear_conflict(Path::new("Beta.md")).unwrap();

        // Foreign Publish and Withdraw intents under an NFD alias must block publication,
        // a note's own Publish intent at a different alias spelling must block until retired,
        // and the note's own Publish intent at the exact same spelling must not block itself.
        let publish_intent = worker
            .journal
            .plan_intent(
                PathBuf::from("Cafe\u{0301}.md"),
                Action::Publish(Box::new(crate::journal::PublishAction {
                    desired: crate::journal::DesiredFile {
                        note: alpha_id.clone(),
                        revision: RevisionId::from_bytes([114; 16]),
                        ancestors: vec![],
                        carrier_digest: ContentDigest::from_bytes([114; 32]),
                        disk_digest: ContentDigest::from_bytes([115; 32]),
                        conversion_path: None,
                    },
                    purpose: PublishPurpose::Note,
                    expected: None,
                    staged: None,
                    retire: None,
                    abandoned: false,
                })),
            )
            .unwrap();
        assert!(worker.blocks_publication(Path::new("Caf\u{00e9}.md"), &cafe_id));
        assert!(worker.blocks_publication(Path::new("Caf\u{00e9}.md"), &alpha_id));
        assert!(!worker.blocks_publication(Path::new("Cafe\u{0301}.md"), &alpha_id));
        worker.journal.finish_intent(&publish_intent).unwrap();

        let cafe_stamp = worker
            .read_disk(Path::new("Caf\u{00e9}.md"))
            .unwrap()
            .unwrap()
            .stamp;
        let intent = worker
            .journal
            .plan_intent(
                PathBuf::from("Cafe\u{0301}.md"),
                Action::Withdraw {
                    expected: cafe_stamp,
                    owner: crate::journal::CaptureOwner::Note(alpha_id.clone()),
                },
            )
            .unwrap();
        assert!(worker.blocks_publication(Path::new("Caf\u{00e9}.md"), &cafe_id));
        worker.journal.finish_intent(&intent).unwrap();
        assert!(!worker.blocks_publication(Path::new("Caf\u{00e9}.md"), &cafe_id));

        // Once aliases are cleared, beta.md publishes the canonical edit cleanly.
        worker.materialize(&beta_id).await.unwrap();
        assert!(
            fs::read_to_string(&beta_path)
                .unwrap()
                .contains("# Beta v2\n")
        );

        // Input-admission and direct place() barriers must also fold case and Unicode aliases.
        fs::write(env.root.join("AliasBlock.md"), "# Conflicting alias\n").unwrap();
        worker
            .conflict(
                Path::new("AliasBlock.md"),
                ConflictReason::ChangedWhilePublishing,
                None,
            )
            .unwrap();
        assert!(worker.blocks_ordinary_input(Path::new("aliasblock.md"), false));
        assert!(worker.blocks_ordinary_input(Path::new("aliasblock.md"), true));
        // include_prior_conflicts on a file event must pull in its case alias conflict.
        let mut prior = HashSet::new();
        worker.include_prior_conflicts(&mut prior, Path::new("aliasblock.md"));
        assert!(prior.contains(Path::new("AliasBlock.md")));
        // Attempting to admit aliasblock.md via process_dirty must NOT import a new note.
        fs::write(env.root.join("aliasblock.md"), "# Blocked alias\n").unwrap();
        let before_cursor = worker
            .store
            .vault_head(&test_context(&env.scope))
            .await
            .unwrap();
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([PathBuf::from("aliasblock.md")]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .store
                .vault_head(&test_context(&env.scope))
                .await
                .unwrap(),
            before_cursor
        );
        // Even with its own ClaimedPurgedIdentity, aliasblock.md must still stay blocked by
        // AliasBlock.md's ChangedWhilePublishing conflict.
        worker
            .conflict(
                Path::new("aliasblock.md"),
                ConflictReason::ClaimedPurgedIdentity,
                None,
            )
            .unwrap();
        assert!(worker.blocks_ordinary_input(Path::new("aliasblock.md"), true));
        worker.clear_conflict(Path::new("aliasblock.md")).unwrap();
        worker.clear_conflict(Path::new("AliasBlock.md")).unwrap();
        fs::remove_file(env.root.join("aliasblock.md")).unwrap();
        fs::remove_file(env.root.join("AliasBlock.md")).unwrap();

        // Direct Worker::place() on a case alias of an active intent must reject with
        // UnresolvedPublication instead of racing with it.
        let beta_stamp = worker
            .read_disk(Path::new("beta.md"))
            .unwrap()
            .unwrap()
            .stamp;
        let alias_intent = worker
            .journal
            .plan_intent(
                PathBuf::from("DirectPlace.md"),
                Action::Withdraw {
                    expected: beta_stamp,
                    owner: crate::journal::CaptureOwner::Note(beta_id.clone()),
                },
            )
            .unwrap();
        let body = b"# Direct place\n";
        let placed = worker
            .place(
                PathBuf::from("directplace.md"),
                None,
                crate::journal::DesiredFile {
                    note: alpha_id.clone(),
                    revision: RevisionId::from_bytes([116; 16]),
                    ancestors: vec![],
                    carrier_digest: crate::paths::digest(body),
                    disk_digest: crate::paths::digest(body),
                    conversion_path: None,
                },
                PublishPurpose::ConflictCopy,
                None,
                body,
            )
            .unwrap();
        assert!(placed.is_none());
        assert!(
            worker
                .journal
                .conflicts()
                .get("directplace.md")
                .is_some_and(|issue| issue.reason == ConflictReason::UnresolvedPublication)
        );
        worker.journal.finish_intent(&alias_intent).unwrap();
        worker.clear_conflict(Path::new("directplace.md")).unwrap();

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconcile_pass2_discovers_unnotified_overwrite_of_existing_pass1_path() {
        let env = TestEnv::open().await;
        fs::create_dir(env.root.join("dir2")).unwrap();
        fs::write(env.root.join("dir2/a.md"), "# Live note A\n").unwrap();
        fs::write(env.root.join("dir2/purged.md"), "# Purged note P\n").unwrap();
        for index in 0..10 {
            fs::write(
                env.root.join(format!("unchanged-{index:02}.md")),
                format!("# Unchanged {index}\n"),
            )
            .unwrap();
        }
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let a_id = worker.known["dir2/a.md"].note.clone();
        let purged_id = worker.known["dir2/purged.md"].note.clone();
        let pass1_disk = worker.enumerate_disk(Path::new(""), false).unwrap();
        assert!(pass1_disk.contains_key(Path::new("unchanged-00.md")));
        drop(worker);

        // Scenario A: rename dir2/a.md directly onto existing pass1_disk path unchanged-00.md
        // while no OS watcher event has arrived yet.
        fs::rename(env.root.join("dir2/a.md"), env.root.join("unchanged-00.md")).unwrap();
        let mut worker = env.open_worker().await;
        worker
            .add_previous_paths(&mut HashSet::new(), None)
            .await
            .unwrap();
        worker.retry_paths.insert(PathBuf::from("dir2/a.md"));

        let hashed_before = worker.work.hashed_files;
        let mut tail_dirty = Dirty::default();
        assert!(
            worker
                .finish_reconcile_pass2(&pass1_disk, &[], &mut tail_dirty)
                .await
                .unwrap()
        );
        let hashed_delta = worker.work.hashed_files - hashed_before;
        assert!(
            hashed_delta > 0 && hashed_delta < 10,
            "pass 2 must inspect only changed fingerprints without rehashing unchanged notes: delta={hashed_delta}"
        );
        let ctx = test_context(&env.scope);
        assert!(
            env.store
                .read_vault_note(&ctx, &a_id)
                .await
                .unwrap()
                .is_some(),
            "overwriting an existing pass1 path must not trash the moved live note"
        );
        assert!(
            worker
                .journal
                .conflicts()
                .get("unchanged-00.md")
                .is_some_and(|issue| issue.reason == ConflictReason::NameCollision)
        );
        drop(worker);

        // Scenario B: purge dir2/purged.md and rename it onto existing pass1_disk path
        // unchanged-01.md offline with empty retry_paths.
        env.store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 117),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: purged_id,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let mut worker = env.open_worker().await;
        let pass1_disk = worker.enumerate_disk(Path::new(""), false).unwrap();
        assert!(pass1_disk.contains_key(Path::new("unchanged-01.md")));
        drop(worker);

        let overwritten_purged = env.root.join("unchanged-01.md");
        fs::rename(env.root.join("dir2/purged.md"), &overwritten_purged).unwrap();
        let body = fs::read_to_string(&overwritten_purged).unwrap();
        fs::write(&overwritten_purged, format!("{body}\nEdited after move\n")).unwrap();
        let mut worker = env.open_worker().await;
        let handoffs = HandoffTracker::load(&worker.store, &ctx, &worker.binding)
            .await
            .unwrap();
        assert_eq!(handoffs.len(), 1);
        assert!(handoffs[0].new_note.is_none());
        worker.handoffs.index = disk::index_handoffs(&handoffs);
        worker.retry_paths.clear();
        worker.inventory_incomplete = false;

        let hashed_before = worker.work.hashed_files;
        assert!(
            worker
                .finish_reconcile_pass2(&pass1_disk, &handoffs, &mut tail_dirty)
                .await
                .unwrap()
        );
        let hashed_delta = worker.work.hashed_files - hashed_before;
        assert!(
            hashed_delta > 0 && hashed_delta < 10,
            "purge pass 2 must not rehash unchanged notes: delta={hashed_delta}"
        );
        assert!(
            worker.inventory_incomplete,
            "moved purged file overwriting an existing pass1 path must block purge completion"
        );
        assert!(
            worker
                .journal
                .conflicts()
                .get("unchanged-01.md")
                .is_some_and(|issue| issue.reason == ConflictReason::ClaimedPurgedIdentity)
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waiting_for_path_releases_when_foreign_move_claims_clear() {
        let env = TestEnv::open().await;
        let a_id = env.create("a", 120, "# Note A\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let a_obs = worker.known["a.md"].clone();

        // Park note B behind A's unresolved move claim on b.md (with no conflict on b.md).
        worker.claim_move(&a_obs, Path::new("b.md"), true, false);
        let b_id = env.create("b", 121, "# Note B\n").await;
        worker.materialize(&b_id).await.unwrap();
        assert!(!env.root.join("b.md").exists());
        assert!(
            worker
                .waiting_for_path
                .get("b.md")
                .is_some_and(|waiting| waiting.publication.contains(&b_id))
        );

        // Clearing A's move claim via include_move_claims must release B into deferred.
        let mut paths = HashSet::from([PathBuf::from("b.md")]);
        worker.include_move_claims(&mut paths);
        assert!(!worker.unresolved_moves.contains_key(&a_id));
        assert!(!worker.waiting_for_path.contains_key("b.md"));
        assert!(worker.deferred.contains(&b_id));
        assert!(worker.resume_deferred().await.unwrap());
        assert!(
            fs::read_to_string(env.root.join("b.md"))
                .unwrap()
                .contains("# Note B\n")
        );

        // Clearing A's move claim via clear_move_claims must likewise release waiting note C.
        worker.claim_move(&a_obs, Path::new("c.md"), true, false);
        let c_id = env.create("c", 122, "# Note C\n").await;
        worker.materialize(&c_id).await.unwrap();
        assert!(!env.root.join("c.md").exists());
        assert!(
            worker
                .waiting_for_path
                .get("c.md")
                .is_some_and(|waiting| waiting.publication.contains(&c_id))
        );
        worker.clear_move_claims(&a_id).unwrap();
        assert!(!worker.waiting_for_path.contains_key("c.md"));
        assert!(worker.deferred.contains(&c_id));
        assert!(worker.resume_deferred().await.unwrap());
        assert!(
            fs::read_to_string(env.root.join("c.md"))
                .unwrap()
                .contains("# Note C\n")
        );

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corrupted_purged_encrypted_note_claims_purged_identity_and_blocks_purge() {
        let env = TestEnv::open().await;
        let armor = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
        let encrypted = format!("---\nclass: encrypted-note\n---\n\n```age\n{armor}```\n");
        let secret_id = NoteId::from_bytes([125; 16]);
        let ctx = test_context(&env.scope);
        env.store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 125),
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: secret_id.clone(),
                        parent: None,
                        slug: "secret".into(),
                        class: DocClass::EncryptedNote,
                        carrier: encrypted,
                    },
                },
            )
            .await
            .unwrap();

        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        assert!(env.root.join("secret.md").exists());
        drop(worker);

        // Purge the encrypted note, delete the original file, and leave a copied file at a
        // new path/inode whose header still claims the original ID but whose body
        // fails encrypted carrier validation.
        env.store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 126),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: secret_id.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        fs::remove_file(env.root.join("secret.md")).unwrap();
        fs::write(
            env.root.join("copied-corrupt.md"),
            format!(
                "---\nclass: encrypted-note\n{VAULT_IDENTITY_FIELD}: {secret_id}\n---\n\nplaintext outside age block\n"
            ),
        )
        .unwrap();

        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        assert!(worker.inventory_incomplete);
        assert!(
            worker
                .journal
                .conflicts()
                .get("copied-corrupt.md")
                .is_some_and(|issue| issue.reason == ConflictReason::ClaimedPurgedIdentity),
            "expected ClaimedPurgedIdentity, got {:?}",
            worker.journal.conflicts().get("copied-corrupt.md")
        );
        assert!(
            env.store
                .vault_handoff_for(&ctx, &worker.binding, &secret_id)
                .await
                .unwrap()
                .is_some(),
            "ordinary purge handoff must not complete while a corrupted file claims its notarium-id"
        );

        // Once the copied file is removed and the ordinary purge handoff completes, a later
        // corrupted encrypted note claiming the permanently purge-fenced ID must STILL be
        // classified as ClaimedPurgedIdentity (not InvalidCarrier).
        fs::remove_file(env.root.join("copied-corrupt.md")).unwrap();
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        assert!(
            env.store
                .vault_handoff_for(&ctx, &worker.binding, &secret_id)
                .await
                .unwrap()
                .is_none()
        );
        fs::write(
            env.root.join("permanent-corrupt.md"),
            format!(
                "---\nclass: encrypted-note\n{VAULT_IDENTITY_FIELD}: {secret_id}\n---\n\nplaintext outside age block\n"
            ),
        )
        .unwrap();
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([PathBuf::from("permanent-corrupt.md")]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert!(
            worker
                .journal
                .conflicts()
                .get("permanent-corrupt.md")
                .is_some_and(|issue| issue.reason == ConflictReason::ClaimedPurgedIdentity),
            "permanently purge-fenced corrupted encrypted note must report ClaimedPurgedIdentity"
        );

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn include_move_claims_with_path_conflict_does_not_livelock_retry_paths() {
        let env = TestEnv::open().await;
        let a_id = env.create("a", 130, "# Note A\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());

        // Create an unpublished canonical note occupying slug "b" so moving a.md -> b.md hits
        // PathConflict and registers b.md in waiting_for_path["b.md"].arrivals.
        let _b_id = env.create("b", 131, "# Canonical B\n").await;
        worker.watcher.take();
        fs::rename(env.root.join("a.md"), env.root.join("b.md")).unwrap();
        let renamed = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        worker.process_dirty(renamed).await.unwrap();
        assert!(worker.unresolved_moves.contains_key(&a_id));
        assert!(
            worker
                .waiting_for_path
                .get("b.md")
                .is_some_and(|waiting| waiting.arrivals.contains(Path::new("b.md")))
        );
        assert!(worker.retry_paths.is_empty());

        // Re-processing an event on b.md exercises include_move_claims -> waiting_for_path;
        // retry_paths must remain empty so the idle worker does not enter a 4 Hz livelock.
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([PathBuf::from("b.md")]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert!(
            worker.retry_paths.is_empty(),
            "include_move_claims must not push PathConflict arrivals back into retry_paths: {:?}",
            worker.retry_paths
        );

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_conflicts_resist_downgrade_and_unsafe_alias_blocks_sibling_import() {
        use std::os::unix::fs::PermissionsExt;

        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());

        // Worker::conflict must never downgrade blocking conflicts with preserved_path: None
        // to non-blocking diagnostics.
        for (name, blocking) in [
            ("draft.md", ConflictReason::ChangedWhilePublishing),
            ("pending.md", ConflictReason::UnresolvedPublication),
            ("purged.md", ConflictReason::ClaimedPurgedIdentity),
        ] {
            let p = Path::new(name);
            worker.conflict(p, blocking, None).unwrap();
            for non_blocking in [
                ConflictReason::InvalidCarrier,
                ConflictReason::UnsafePath,
                ConflictReason::NameCollision,
                ConflictReason::CanonicalDiverged,
            ] {
                worker.conflict(p, non_blocking, None).unwrap();
                assert_eq!(worker.journal.conflicts()[name].reason, blocking);
            }
            worker.clear_conflict(p).unwrap();
        }

        // An unreadable chmod 0000 alias "Note.md" must block importing sibling "note.md"
        // without downgrading its conflict.
        if rustix::process::geteuid().as_raw() != 0 {
            let upper = env.root.join("Note.md");
            let lower = env.root.join("note.md");
            fs::write(&upper, "# Upper\n").unwrap();
            fs::set_permissions(&upper, fs::Permissions::from_mode(0o000)).unwrap();
            let res = worker
                .process_dirty(Dirty {
                    paths: HashSet::from([PathBuf::from("Note.md")]),
                    ..Dirty::default()
                })
                .await;
            if res.is_err() {
                let _ = fs::set_permissions(&upper, fs::Permissions::from_mode(0o600));
            }
            res.unwrap();
            assert_eq!(
                worker.journal.conflicts()["Note.md"].reason,
                ConflictReason::UnsafePath
            );

            fs::write(&lower, "# Lower sibling\n").unwrap();
            let cursor_before = worker
                .store
                .vault_head(&test_context(&env.scope))
                .await
                .unwrap();
            let res = worker
                .process_dirty(Dirty {
                    paths: HashSet::from([PathBuf::from("note.md")]),
                    ..Dirty::default()
                })
                .await;
            let _ = fs::set_permissions(&upper, fs::Permissions::from_mode(0o600));
            res.unwrap();
            assert_eq!(
                worker
                    .store
                    .vault_head(&test_context(&env.scope))
                    .await
                    .unwrap(),
                cursor_before,
                "sibling note.md must not be imported while unsafe alias Note.md exists"
            );
            assert_eq!(
                worker.journal.conflicts()["Note.md"].reason,
                ConflictReason::UnsafePath
            );
            assert_eq!(
                worker.journal.conflicts()["note.md"].reason,
                ConflictReason::NameCollision
            );
        }

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retiring_keys_block_publication_and_waken_waiters_across_aliases() {
        let env = TestEnv::open().await;
        let a_id = env.create("old", 140, "# Note A\n").await;
        let b_id = env.create("other", 141, "# Note B\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let old_stamp = worker
            .read_disk(Path::new("old.md"))
            .unwrap()
            .unwrap()
            .stamp;

        // Active Publish intent on New.md with retire = Some("Old.md") must block publication
        // and direct Worker::place on "old.md" / "Old.md", and wake waiters on finish_intent.
        let retire_intent = worker
            .journal
            .plan_intent(
                PathBuf::from("New.md"),
                Action::Publish(Box::new(crate::journal::PublishAction {
                    desired: crate::journal::DesiredFile {
                        note: a_id.clone(),
                        revision: RevisionId::from_bytes([142; 16]),
                        ancestors: vec![],
                        carrier_digest: ContentDigest::from_bytes([142; 32]),
                        disk_digest: ContentDigest::from_bytes([143; 32]),
                        conversion_path: None,
                    },
                    purpose: PublishPurpose::Note,
                    expected: None,
                    staged: None,
                    retire: Some((PathBuf::from("Old.md"), old_stamp)),
                    abandoned: false,
                })),
            )
            .unwrap();
        assert!(worker.blocks_publication(Path::new("old.md"), &b_id));
        assert!(worker.blocks_publication(Path::new("Old.md"), &a_id));
        let body = b"# Direct place on retiring key\n";
        let placed = worker
            .place(
                PathBuf::from("old.md"),
                None,
                crate::journal::DesiredFile {
                    note: b_id.clone(),
                    revision: RevisionId::from_bytes([144; 16]),
                    ancestors: vec![],
                    carrier_digest: crate::paths::digest(body),
                    disk_digest: crate::paths::digest(body),
                    conversion_path: None,
                },
                PublishPurpose::ConflictCopy,
                None,
                body,
            )
            .unwrap();
        assert!(placed.is_none());
        assert_eq!(
            worker.journal.conflicts()["old.md"].reason,
            ConflictReason::UnresolvedPublication
        );
        worker.clear_conflict(Path::new("old.md")).unwrap();

        worker
            .waiting_for_path
            .entry("old.md".into())
            .or_default()
            .publication
            .insert(b_id.clone());
        worker.finish_intent(&retire_intent, true).unwrap();
        assert!(!worker.waiting_for_path.contains_key("old.md"));
        assert!(worker.deferred.contains(&b_id));

        // When "Alpha.md" is sorted before "alpha.md" ('A' < 'a') while "alpha.md" holds
        // ChangedWhilePublishing and is removed in the same batch, "Alpha.md" must be queued
        // via waiting_for_path -> retry_paths and imported on the next pass without stalling.
        worker
            .conflict(
                Path::new("alpha.md"),
                ConflictReason::ChangedWhilePublishing,
                None,
            )
            .unwrap();
        worker.watcher.take();
        fs::write(env.root.join("Alpha.md"), "# Replacement Alpha\n").unwrap();
        let cursor_before = worker
            .store
            .vault_head(&test_context(&env.scope))
            .await
            .unwrap();
        let mut window = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let window = worker.watcher.next().await;
                if window.paths.contains(Path::new("Alpha.md")) {
                    break window;
                }
            }
        })
        .await
        .unwrap();
        window.paths.insert(PathBuf::from("alpha.md"));
        worker.process_dirty(window).await.unwrap();
        assert!(!worker.journal.conflicts().contains_key("alpha.md"));
        assert!(worker.retry_paths.contains(Path::new("Alpha.md")));
        worker.process_dirty(Dirty::default()).await.unwrap();
        assert!(
            worker
                .store
                .vault_head(&test_context(&env.scope))
                .await
                .unwrap()
                > cursor_before,
            "Alpha.md must be imported once alpha.md's blocking conflict clears"
        );
        assert!(worker.journal.conflicts().is_empty());

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn case_alias_rename_with_partial_stage_blocks_without_orphaned_conflict() {
        let env = TestEnv::open().await;
        let note = env.create("Old", 150, "# Note A\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let old_stamp = worker
            .read_disk(Path::new("Old.md"))
            .unwrap()
            .unwrap()
            .stamp;

        // Leave an unstamped Publish intent on Old.md with a partial stage file in its slot.
        let intent = worker
            .journal
            .plan_intent(
                PathBuf::from("Old.md"),
                Action::Publish(Box::new(crate::journal::PublishAction {
                    desired: crate::journal::DesiredFile {
                        note: note.clone(),
                        revision: RevisionId::from_bytes([151; 16]),
                        ancestors: vec![],
                        carrier_digest: ContentDigest::from_bytes([151; 32]),
                        disk_digest: ContentDigest::from_bytes([152; 32]),
                        conversion_path: None,
                    },
                    purpose: PublishPurpose::Note,
                    expected: Some(old_stamp),
                    staged: None,
                    retire: None,
                    abandoned: false,
                })),
            )
            .unwrap();
        let slot = crate::publication::slot(&intent).unwrap();
        let abs_slot = env.root.join(&slot);
        fs::write(&abs_slot, b"partial-stage").unwrap();

        // Rename note to case alias "old" and run materialize: abandon_intent records
        // UnresolvedPublication on `slot` (not "Old.md"), so blocks_publication MUST still
        // block "old.md" via intent.target != target rather than writing an orphaned
        // UnresolvedPublication on "old.md".
        env.store
            .rename_note(
                test_context(&env.scope),
                Mutation {
                    identity: test_identity(&env.scope, 153),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: note.clone(),
                        slug: "old".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        worker.materialize(&note).await.unwrap();
        assert!(
            !worker.journal.conflicts().contains_key("old.md"),
            "must not record orphaned UnresolvedPublication on new spelling: {:?}",
            worker.journal.conflicts()
        );
        assert!(
            worker
                .waiting_for_path
                .get("old.md")
                .is_some_and(|w| w.publication.contains(&note))
        );

        // Removing the partial stage and retrying must retire Old.md's intent and publish old.md.
        fs::remove_file(&abs_slot).unwrap();
        worker.materialize(&note).await.unwrap();
        assert!(worker.journal.conflicts().is_empty());
        assert!(env.root.join("old.md").exists());
        assert!(!env.root.join("Old.md").exists());

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unpublished_materialize_at_same_key_preserves_waiting_arrivals_without_livelock() {
        let env = TestEnv::open().await;
        let a_id = env.create("b", 154, "# Note A\n").await;
        let b_id = env.create("temp", 155, "# Note B\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());

        // Canonically rename A from "b" -> "a" (without publishing A yet so
        // `worker.known["b.md"]` is still occupied by A), then rename B -> "b".
        env.store
            .rename_note(
                test_context(&env.scope),
                Mutation {
                    identity: test_identity(&env.scope, 162),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: a_id.clone(),
                        slug: "a".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        env.store
            .rename_note(
                test_context(&env.scope),
                Mutation {
                    identity: test_identity(&env.scope, 156),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: b_id.clone(),
                        slug: "b".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        worker.materialize(&b_id).await.unwrap();
        assert!(worker.unpublished_names.contains_key(&b_id));
        assert!(
            worker
                .waiting_for_path
                .get("b.md")
                .is_some_and(|w| w.publication.contains(&b_id))
        );

        // Queue a waiting arrival under the same key "b.md". Retrying materialize(&b_id)
        // while B remains unpublished on "b.md" must NOT drain arrivals into retry_paths.
        worker
            .waiting_for_path
            .entry("b.md".into())
            .or_default()
            .arrivals
            .insert(PathBuf::from("B.md"));
        worker.retry_paths.clear();
        worker.materialize(&b_id).await.unwrap();
        assert!(
            worker.retry_paths.is_empty(),
            "same-key blocked materialize must not livelock retry_paths: {:?}",
            worker.retry_paths
        );
        assert!(worker.waiting_for_path.get("b.md").is_some_and(|w| {
            w.arrivals.contains(Path::new("B.md")) && w.publication.contains(&b_id)
        }));

        // Once B renames away to "d", materialize(&b_id) must wake the waiting arrival.
        env.store
            .rename_note(
                test_context(&env.scope),
                Mutation {
                    identity: test_identity(&env.scope, 157),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: b_id.clone(),
                        slug: "d".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        let _ = a_id;
        worker.materialize(&b_id).await.unwrap();
        assert!(worker.retry_paths.contains(Path::new("B.md")));
        assert!(!worker.waiting_for_path.contains_key("b.md"));

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admit_paths_defers_resume_on_alias_collision_and_expand_checks_exact_spelling() {
        use std::os::unix::fs::PermissionsExt;

        let env = TestEnv::open().await;
        let note = env.create("Note", 158, "# Rev 1\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let note_path = env.root.join("Note.md");
        let before = fs::read_to_string(&note_path).unwrap();

        // Advance canonical head to rev 2 while a colliding unreadable/symlink alias "note.md"
        // sorts AFTER "Note.md" ('N' < 'n').
        env.edit(&note, 159, "# Rev 2\n").await;
        let alias = env.root.join("note.md");
        if rustix::process::geteuid().as_raw() != 0 {
            fs::write(&alias, b"# Alias\n").unwrap();
            fs::set_permissions(&alias, fs::Permissions::from_mode(0o000)).unwrap();
        } else {
            std::os::unix::fs::symlink(env.root.join("missing.md"), &alias).unwrap();
        }
        worker
            .conflict(Path::new("Note.md"), ConflictReason::NameCollision, None)
            .unwrap();
        worker
            .conflict(Path::new("note.md"), ConflictReason::UnsafePath, None)
            .unwrap();

        let result = worker
            .process_dirty(Dirty {
                paths: HashSet::from([PathBuf::from("Note.md"), PathBuf::from("note.md")]),
                ..Dirty::default()
            })
            .await;
        if rustix::process::geteuid().as_raw() != 0 {
            let _ = fs::set_permissions(&alias, fs::Permissions::from_mode(0o600));
        }
        result.unwrap();
        assert_eq!(
            fs::read_to_string(&note_path).unwrap(),
            before,
            "unchanged Note.md must not republish while colliding alias note.md is present"
        );
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("Note.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::NameCollision)
        );
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("note.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::UnsafePath)
        );
        fs::remove_file(&alias).unwrap();

        // Replacing a folder "folder.md/" with a regular file "folder.md" while
        // a different case spelling "Folder.md" is cached in `known` under the
        // same lookup key must still scan previous paths under "folder.md/".
        fs::create_dir(env.root.join("folder.md")).unwrap();
        fs::write(env.root.join("folder.md/child.md"), "# Child\n").unwrap();
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        assert!(worker.known.contains_key("folder.md/child.md"));

        let mut alt_case = worker.known["note.md"].clone();
        alt_case.path = vault_path(Path::new("Folder.md")).unwrap();
        worker.known.insert("folder.md".into(), alt_case);

        fs::remove_dir_all(env.root.join("folder.md")).unwrap();
        fs::write(env.root.join("folder.md"), "# Now A File\n").unwrap();
        let expanded = worker
            .expand(HashSet::from([PathBuf::from("folder.md")]))
            .await
            .unwrap();
        assert!(
            expanded.contains(Path::new("folder.md/child.md")),
            "expand must not treat a different case spelling as a known_file fast-path: {expanded:?}"
        );

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recover_publications_preserves_displaced_stage_path_when_target_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        let env = TestEnv::open().await;
        let note = env.create("displaced", 160, "# Rev 1\n").await;
        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        let old_stamp = worker
            .read_disk(Path::new("displaced.md"))
            .unwrap()
            .unwrap()
            .stamp;

        env.edit(&note, 161, "# Rev 2\n").await;
        let current = env
            .store
            .read_vault_note(&test_context(&env.scope), &note)
            .await
            .unwrap()
            .unwrap();
        let bytes2 = crate::carrier::materialize(&current.carrier, current.class, &note).unwrap();
        let desired = crate::journal::DesiredFile {
            note: note.clone(),
            revision: current.note.revision.clone(),
            ancestors: current.ancestors.clone(),
            carrier_digest: current.carrier_digest,
            disk_digest: crate::paths::digest(bytes2.as_bytes()),
            conversion_path: None,
        };
        let mut intent = crate::publication::plan(
            &mut worker.journal,
            PathBuf::from("displaced.md"),
            Some(old_stamp),
            desired,
            PublishPurpose::Note,
            None,
        )
        .unwrap();
        let slot = crate::publication::slot(&intent).unwrap();
        let staged = worker
            .vault
            .stage(Path::new("displaced.md"), &slot, bytes2.as_bytes())
            .unwrap();
        if let Action::Publish(action) = &mut intent.action {
            action.staged = Some(staged);
        }
        worker.journal.save_intent(&intent).unwrap();

        // Simulate post-EXCHANGE displaced user data in `slot` and an unreadable target.
        let abs_target = env.root.join("displaced.md");
        let abs_slot = env.root.join(&slot);
        fs::write(&abs_slot, b"displaced-user-bytes").unwrap();
        if rustix::process::geteuid().as_raw() != 0 {
            fs::set_permissions(&abs_target, fs::Permissions::from_mode(0o000)).unwrap();
        } else {
            fs::remove_file(&abs_target).unwrap();
            fs::create_dir(&abs_target).unwrap();
        }

        let res = worker.recover_publications(&[]).await;
        if rustix::process::geteuid().as_raw() != 0 {
            let _ = fs::set_permissions(&abs_target, fs::Permissions::from_mode(0o600));
        }
        res.unwrap();

        let conflict = worker
            .journal
            .conflicts()
            .get("displaced.md")
            .expect("expected UnresolvedPublication conflict with preserved stage path");
        assert_eq!(conflict.reason, ConflictReason::UnresolvedPublication);
        assert_eq!(conflict.preserved_path.as_deref(), Some(slot.as_path()));

        if abs_target.is_dir() {
            fs::remove_dir(&abs_target).unwrap();
        } else {
            fs::remove_file(&abs_target).unwrap();
        }
        let moved = env.root.join("lost.bak");
        fs::rename(&abs_slot, &moved).unwrap();
        worker.recover_publications(&[]).await.unwrap();
        let conflict = &worker.journal.conflicts()["displaced.md"];
        assert_eq!(conflict.reason, ConflictReason::UnresolvedPublication);
        assert_eq!(conflict.preserved_path, None);
        assert_eq!(fs::read(&moved).unwrap(), b"displaced-user-bytes");

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn move_index_expands_only_connected_groups_across_aliases() {
        let env = TestEnv::open().await;
        env.create("source", 171, "# Source\n").await;
        let mut worker = env.open_worker().await;
        worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        let mut old = worker.known["source.md"].clone();
        for index in 1..=200 {
            old.note = NoteId::from_bytes([index; 16]);
            old.path = vault_path(Path::new(&format!("source-{index}.md"))).unwrap();
            let target = match index {
                1 => "Folder/target.md".into(),
                2 => "SOURCE-1.md".into(),
                _ => format!("other/target-{index}.md"),
            };
            worker.claim_move(&old, Path::new(&target), true, false);
        }
        let mut paths = HashSet::from([PathBuf::from("folder")]);
        worker.include_move_claims(&mut paths);
        assert!(paths.contains(Path::new("source-2.md")));
        assert!(!paths.contains(Path::new("source-3.md")));
        assert!(
            !worker
                .unresolved_moves
                .foreign_target(Path::new("folder/target.md"), &old.note)
        );
        assert!(
            worker
                .unresolved_moves
                .foreign_target(Path::new("OTHER/target-3.md"), &old.note)
        );
        worker.include_move_claims(&mut HashSet::from([PathBuf::from("other")]));
        assert!(worker.unresolved_moves.is_empty());
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn report_reuses_unchanged_conflicts_but_refreshes_replacements() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let path = Path::new("one.md");
        worker
            .conflict(path, ConflictReason::InvalidCarrier, None)
            .unwrap();
        worker.report(SyncPhase::Watching);
        let original = worker.status.borrow().conflicts.as_ptr() as usize;
        worker.work.path_checks += 1;
        worker.report(SyncPhase::Watching);
        {
            let status = worker.status.borrow();
            assert_eq!(status.conflicts.as_ptr() as usize, original);
            assert_eq!(status.work, worker.work);
        }
        worker
            .conflict(path, ConflictReason::NameCollision, None)
            .unwrap();
        assert!(!worker.reported(SyncPhase::Watching));
        worker.report(SyncPhase::Watching);
        assert_eq!(
            worker.status.borrow().conflicts[0].reason,
            ConflictReason::NameCollision
        );
        worker.clear_conflict(path).unwrap();
        worker.report(SyncPhase::Watching);
        assert!(worker.status.borrow().conflicts.is_empty());
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pending_rename_over_a_binding_preserves_both_revisions() {
        let env = TestEnv::open().await;
        let start = env.create("start", 174, "# Source\n").await;
        let end = env.create("end", 175, "# Existing\n").await;
        let mut worker = env.open_worker().await;
        worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        worker.watcher.take();
        let ctx = test_context(&env.scope);
        let before = env.store.vault_head(&ctx).await.unwrap();
        let target = env.root.join("end.md");
        fs::write(&target, fs::read(&target).unwrap()).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        assert!(first.paths.contains(Path::new("end.md")));
        fs::rename(env.root.join("start.md"), &target).unwrap();
        fs::write(&target, "# Final\n").unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !worker.watcher.has_pending_change(Path::new("end.md")) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        worker.process_dirty(first).await.unwrap();
        assert_eq!(env.store.vault_head(&ctx).await.unwrap(), before);
        let second = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        worker.process_dirty(second).await.unwrap();
        assert_eq!(
            worker.journal.conflicts()["end.md"].reason,
            ConflictReason::NameCollision
        );
        assert_eq!(env.store.vault_head(&ctx).await.unwrap(), before);
        assert_eq!(worker.known["start.md"].note, start);
        assert_eq!(worker.known["end.md"].note, end);
        assert_eq!(fs::read_to_string(target).unwrap(), "# Final\n");
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn consecutive_windows_preserve_a_headerless_rename_through_a_reused_name() {
        for (middle, reused) in [
            ("middle.md", false),
            ("middle.md", true),
            ("middle.tmp", true),
        ] {
            check_rename_windows(middle, reused).await;
        }
    }

    #[cfg(target_os = "linux")]
    async fn check_rename_windows(name: &str, reused: bool) {
        let env = TestEnv::open().await;
        let note = env.create("start", 174, "# Source\n").await;
        let mut worker = env.open_worker().await;
        worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        worker.watcher.take();
        let middle = env.root.join(name);
        let end = env.root.join("end.md");
        if name.ends_with(".tmp") {
            // The first window includes this name but the next window
            // owns the inode already visible there during the first scan.
            fs::write(&end, "# Placeholder\n").unwrap();
        }
        fs::rename(env.root.join("start.md"), &middle).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        assert_eq!(first.renames.len(), 1);
        fs::rename(&middle, &end).unwrap();
        if reused {
            fs::write(&middle, "# Other\n").unwrap();
        }
        fs::write(&end, "# Final\n").unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !worker.watcher.has_pending_events() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        worker.process_dirty(first).await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        assert_eq!(second.renames.len(), 1);
        worker.process_dirty(second).await.unwrap();
        assert_eq!(worker.known["end.md"].note, note);
        assert!(worker.journal.moves_for(&note).next().is_none());
        assert_eq!(middle.exists(), reused);
        if reused && name.ends_with(".md") {
            assert_ne!(worker.known[name].note, note);
        } else {
            assert!(!worker.known.contains_key(name));
        }
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_revokes_disposal_before_a_reobserved_capture_can_disappear() {
        use crate::journal::{ArchivedCapture, CaptureOwner};
        use std::os::unix::fs::DirBuilderExt;

        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let operation = random_digest().unwrap();
        let target = PathBuf::from("folder/note.md");
        worker.vault.create_dir_all(Path::new("folder")).unwrap();
        let slot = VaultDir::operation_slot(&target, &operation.to_hex()).unwrap();
        let expected = worker.vault.stage(&target, &slot, b"saved").unwrap();
        let recovery = env.roots.data_root().root().join("vault-recovery");
        fs::DirBuilder::new().mode(0o700).create(&recovery).unwrap();
        let private = recovery.join(slot.file_name().unwrap());
        fs::rename(env.root.join(&slot), &private).unwrap();
        worker
            .journal
            .set_capture(ArchivedCapture {
                operation,
                target,
                slot,
                expected,
                retained_at: private.clone(),
                unlocated: false,
                parked: true,
                disposing: true,
                owner: CaptureOwner::Note(NoteId::from_bytes([175; 16])),
            })
            .unwrap();
        drop(worker);

        let mut worker = env.open_worker().await;
        assert!(!worker.journal.is_disposing(operation));
        let folder = HashSet::from([PathBuf::from("FOLDER")]);
        assert!(!worker.journal.capture_touched(&folder, false));
        assert!(worker.journal.capture_touched(&folder, true));
        fs::rename(private, recovery.join("saved")).unwrap();
        worker.recover_captures(None).unwrap();
        assert!(worker.journal.captures()[&operation].unlocated);
        assert!(worker.journal.capture_touched(&folder, false));
        worker.journal.clear_capture(operation).unwrap();
        assert!(!worker.journal.capture_touched(&folder, true));
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    fn journal_dir(env: &TestEnv, worker: &Worker<'_>) -> PathBuf {
        env.roots
            .data_root()
            .root()
            .join(format!("vault-notes-{}", worker.binding.scope.space_id))
            .join(worker.binding.generation.to_hex())
    }

    async fn sync_until_watching(worker: &mut Worker<'_>) {
        let mut dirty = Dirty::default();
        for _ in 0..4 {
            if !worker.sync_step(&mut dirty, true).await.unwrap() {
                assert_eq!(worker.status.borrow().phase, SyncPhase::Watching);
                return;
            }
        }
        panic!("vault reconciliation did not settle");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversized_withdrawal_slot_is_local_to_its_active_owner() {
        use crate::journal::CaptureOwner;

        let env = TestEnv::open().await;
        let note = env.create("owned", 167, "# Owned\n").await;
        let mut worker = env.open_worker().await;
        sync_until_watching(&mut worker).await;
        let source = Path::new("owned.md");
        let file = worker.read_disk(source).unwrap().unwrap();
        let target = crate::filesystem::tests::oversized_slot_target();
        let old = worker.known["owned.md"].clone();
        let active_path = vault_path(&target).unwrap();
        let active_ancestors = (0..active_path.relative.matches('/').count())
            .map(|i| {
                let mut bytes = [0u8; 16];
                bytes[0] = 0xC0;
                bytes[12..16].copy_from_slice(&(i as u32).to_be_bytes());
                FolderId::from_bytes(bytes)
            })
            .collect();
        let active = VaultObservation {
            path: active_path,
            ancestors: active_ancestors,
            ..old.clone()
        };
        worker
            .confirm_observation(Some(old), active.clone(), None)
            .await
            .unwrap();
        let intent = Intent {
            scope: env.scope.clone(),
            generation: worker.binding.generation,
            id: random_digest().unwrap(),
            target: target.clone(),
            action: Action::Withdraw {
                expected: file.stamp,
                owner: CaptureOwner::Note(note),
            },
            disposing: false,
        };
        let record = journal_dir(&env, &worker).join(format!("{}.intent", intent.id.to_hex()));
        fs::write(&record, serde_json::to_vec(&intent).unwrap()).unwrap();
        let root = worker.vault.open_dir(Path::new("")).unwrap();
        drop(worker);

        // Create enough nested directories of `target` to exceed `PATH_MAX` so
        // `/proc/self/fd` returns `ENAMETOOLONG` during exact probes without
        // renaming into a 32 KiB path that AppArmor-confined kernels reject.
        let mut parent = root.try_clone().unwrap();
        let mut prefix_len = env.root.as_os_str().as_encoded_bytes().len();
        for name in target.parent().unwrap() {
            parent.create_dir(name).unwrap();
            parent = parent.open_dir(name).unwrap();
            prefix_len += 1 + name.as_encoded_bytes().len();
            if prefix_len >= libc::PATH_MAX as usize {
                break;
            }
        }
        assert!(prefix_len >= libc::PATH_MAX as usize);
        root.remove_file(source).unwrap();
        let healthy = env.create("healthy", 168, "# Healthy\n").await;
        let mut worker = env.open_worker().await;
        assert_eq!(worker.journal.intent(intent.id), Some(&intent));
        sync_until_watching(&mut worker).await;
        assert_eq!(worker.known["healthy.md"].note, healthy);
        assert!(env.root.join("healthy.md").is_file());
        assert_eq!(worker.known[&active.path.key], active);
        assert_eq!(
            worker.journal.conflicts()[&active.path.relative].reason,
            ConflictReason::UnsafePath
        );
        let error = worker.vault.entry_kind_exact(&target).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENAMETOOLONG));
        // An inconclusive probe must retain the witness. Exercise the
        // confirmed-present branch separately.
        assert!(record.is_file());
        assert!(worker.cancel_withdrawal_at_present_target(&intent).unwrap());
        assert!(!record.exists());
        assert!(worker.journal.intent(intent.id).is_none());
        assert_eq!(
            worker.journal.conflicts()[&active.path.relative].reason,
            ConflictReason::UnsafePath
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn first_publish_recovers_after_a_partial_stage_is_resolved() {
        for complete in [false, true] {
            recover_first_stage(complete).await;
        }
    }

    async fn recover_first_stage(complete: bool) {
        let env = TestEnv::open().await;
        let note = env.create("first", 170, "# First\n").await;
        let mut worker = env.open_worker().await;
        let current = env
            .store
            .read_vault_note(&test_context(&env.scope), &note)
            .await
            .unwrap()
            .unwrap();
        let bytes = crate::carrier::materialize(&current.carrier, current.class, &note).unwrap();
        let target = Path::new("first.md");
        let intent = crate::publication::plan(
            &mut worker.journal,
            target.to_owned(),
            None,
            crate::journal::DesiredFile {
                note,
                revision: current.note.revision,
                ancestors: current.ancestors,
                carrier_digest: current.carrier_digest,
                disk_digest: crate::paths::digest(bytes.as_bytes()),
                conversion_path: None,
            },
            PublishPurpose::Note,
            None,
        )
        .unwrap();
        let slot = crate::publication::slot(&intent).unwrap();
        fs::write(env.root.join(&slot), b"partial").unwrap();
        worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        assert_eq!(
            worker.journal.conflicts()["first.md"]
                .preserved_path
                .as_ref(),
            Some(&slot)
        );
        assert_eq!(fs::read(env.root.join(&slot)).unwrap(), b"partial");

        // A failed conflict unlink must leave the operation available for replay.
        let record = fs::read_dir(journal_dir(&env, &worker))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|ext| ext == "conflict"))
            .unwrap();
        let saved = fs::read(&record).unwrap();
        fs::remove_file(&record).unwrap();
        fs::create_dir(&record).unwrap();
        assert!(worker.finish_intent(&intent, true).is_err());
        assert!(worker.journal.intent(intent.id).is_some());
        fs::remove_dir(&record).unwrap();
        fs::write(record, saved).unwrap();
        drop(worker);

        if complete {
            fs::write(env.root.join(&slot), &bytes).unwrap();
        } else {
            fs::remove_file(env.root.join(&slot)).unwrap();
        }
        let mut worker = env.open_worker().await;
        worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        assert_eq!(fs::read_to_string(env.root.join(target)).unwrap(), bytes);
        assert!(worker.journal.intents().next().is_none());
        assert!(worker.journal.conflicts().is_empty());
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_carrier_collision_does_not_rewrite_the_journal_on_poll() {
        use std::os::unix::fs::MetadataExt;
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        fs::write(env.root.join("Note.md"), [0xff]).unwrap();
        fs::write(env.root.join("note.md"), "# Alias\n").unwrap();
        worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        let records: Vec<_> = fs::read_dir(journal_dir(&env, &worker))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "conflict"))
            .map(|p| (fs::File::open(&p).unwrap(), p))
            .collect();
        assert_eq!(records.len(), 2);
        worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        for (file, path) in records {
            assert_eq!(
                file.metadata().unwrap().ino(),
                fs::metadata(path).unwrap().ino()
            );
        }
        fs::remove_file(env.root.join("note.md")).unwrap();
        worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        assert_eq!(
            worker.journal.conflicts()["Note.md"].reason,
            ConflictReason::InvalidCarrier
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finish_import_genuine_replay_reuses_active_note_without_duplicate() {
        let env = TestEnv::open().await;
        let sub = env.root.join("sub");
        fs::create_dir(&sub).unwrap();
        let file = sub.join("genuine.md");
        fs::write(&file, "# Genuine replay\n").unwrap();

        let mut worker = env.open_worker().await;
        let note = worker
            .run_genuine_import_replay(Path::new("sub/genuine.md"))
            .await
            .unwrap();
        assert!(
            worker.journal.conflicts().is_empty(),
            "{:?}",
            worker.journal.conflicts()
        );
        let on_disk = fs::read_to_string(&file).unwrap();
        let inspected = crate::carrier::inspect(&on_disk).unwrap();
        assert_eq!(
            inspected.asserted_id,
            Some(note.clone()),
            "genuine replay in finish_import must materialize original active note ID"
        );
        let obs = env
            .store
            .vault_observation_at(&test_context(&env.scope), &worker.binding, "sub/genuine.md")
            .await
            .unwrap()
            .expect("observation must remain bound at sub/genuine.md");
        assert_eq!(obs.note, note);
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_open_revalidates_reserved_disposals_before_git_wait() {
        use std::os::unix::fs::DirBuilderExt;

        let env = TestEnv::open().await;
        // Initialize binding cleanly first.
        let worker = env.open_worker().await;
        let binding = worker.binding.clone();
        drop(worker);

        let vault = env.roots.vault().unwrap();
        let schema_path = Path::new(crate::materials::FIELDS_SCHEMA_PATH);
        vault.create_dir_all(schema_path.parent().unwrap()).unwrap();
        let slot =
            VaultDir::operation_slot(schema_path, &random_digest().unwrap().to_hex()).unwrap();
        let displaced = vault.stage(schema_path, &slot, b"schema-old").unwrap();
        let recovery = env.roots.data_root().root().join("vault-recovery");
        fs::DirBuilder::new().mode(0o700).create(&recovery).unwrap();
        let private = recovery.join(slot.file_name().unwrap());
        fs::rename(env.root.join(&slot), &private).unwrap();

        let state_dir = env
            .roots
            .data_root()
            .root()
            .join(format!("vault-materials-{}", binding.scope.space_id))
            .join(binding.generation.to_hex());
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state_dir)
            .unwrap();
        let record_file = state_dir.join("schema.material");
        let record = serde_json::json!({
            "scope": binding.scope,
            "generation": binding.generation,
            "root_identity": binding.root_identity,
            "target": "Schema",
            "current": null,
            "pending": {
                "Cleanup": {
                    "slot": slot,
                    "displaced": displaced,
                    "disposing": true
                }
            },
            "conflict": null
        });
        fs::write(&record_file, serde_json::to_vec(&record).unwrap()).unwrap();

        // Hold .git/index.lock so sync_step would stay in WaitingForGit without calling recover().
        let git_dir = env.root.join(".git");
        fs::create_dir(&git_dir).unwrap();
        let git_lock = git_dir.join("index.lock");
        fs::write(&git_lock, b"").unwrap();

        // Worker::open itself must durably revoke disposing=true before any reconcile runs.
        let worker = env.open_worker().await;
        drop(worker);
        let persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(&record_file).unwrap()).unwrap();
        assert_eq!(
            persisted["pending"]["Cleanup"]["disposing"],
            serde_json::json!(false),
            "Worker::open must revoke stale reserved material disposing=true before WaitingForGit: {persisted:?}"
        );

        // Removing the parked capture before Git clears must now archive RetainedCapture.
        fs::remove_file(&private).unwrap();
        fs::remove_file(&git_lock).unwrap();
        let mut worker = env.open_worker().await;
        worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        assert!(
            worker.reserved.conflicts().any(|issue| issue.path == slot),
            "revoked reserved material disposal must surface RetainedCapture when parked file disappears"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claimed_purged_identity_survives_conflict_writes_abandon_resume_and_missing_purge_work()
     {
        use crate::journal::{ArchivedCapture, CaptureOwner, DesiredFile};

        let env = TestEnv::open().await;
        let note = env.create("fenced", 230, "# Fenced\n").await;
        let waiter = env.create("waiter", 231, "# Waiter\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        let target = Path::new("fenced.md");
        let slot_a = PathBuf::from(".notarium-slot-a.tmp");
        let slot_b = PathBuf::from(".notarium-slot-b.tmp");
        let copy = PathBuf::from("fenced (conflict).md");

        // 1. Worker::conflict centrally preserves ClaimedPurgedIdentity and upgrades into it
        //    without dropping an existing blocking preserved_path.
        worker
            .conflict(target, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        worker
            .conflict(target, ConflictReason::UnresolvedPublication, None)
            .unwrap();
        assert_eq!(
            worker.journal.conflicts()["fenced.md"],
            DiskConflict {
                path: "fenced.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: None,
            }
        );
        worker
            .conflict(
                target,
                ConflictReason::UnresolvedPublication,
                Some(slot_a.clone()),
            )
            .unwrap();
        assert_eq!(
            worker.journal.conflicts()["fenced.md"],
            DiskConflict {
                path: "fenced.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: Some(slot_a.clone()),
            }
        );
        worker
            .conflict(
                target,
                ConflictReason::ChangedWhilePublishing,
                Some(slot_b.clone()),
            )
            .unwrap();
        assert_eq!(
            worker.journal.conflicts()["fenced.md"].preserved_path,
            Some(slot_a.clone()),
            "another slot must not overwrite an existing preserved_path on ClaimedPurgedIdentity"
        );
        worker
            .conflict(target, ConflictReason::NameCollision, Some(copy.clone()))
            .unwrap();
        assert_eq!(
            worker.journal.conflicts()["fenced.md"].reason,
            ConflictReason::ClaimedPurgedIdentity
        );
        worker.clear_conflict(&copy).unwrap();
        worker.clear_conflict(target).unwrap();

        worker
            .conflict(
                target,
                ConflictReason::ChangedWhilePublishing,
                Some(slot_a.clone()),
            )
            .unwrap();
        worker
            .conflict(target, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        assert_eq!(
            worker.journal.conflicts()["fenced.md"],
            DiskConflict {
                path: "fenced.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: Some(slot_a.clone()),
            },
            "upgrading to ClaimedPurgedIdentity must preserve an existing blocking slot"
        );

        // 2. blocks_ordinary_input and admit_paths resume_quarantined_owner must not clear
        //    ClaimedPurgedIdentity while preserved_path is present.
        assert!(
            worker.blocks_ordinary_input(target, true),
            "allow_own_quarantine must not bypass ClaimedPurgedIdentity with preserved_path"
        );
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([target.to_owned()]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker.journal.conflicts()["fenced.md"],
            DiskConflict {
                path: "fenced.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: Some(slot_a.clone()),
            },
            "resume_quarantined_owner must not wipe ClaimedPurgedIdentity with preserved_path"
        );

        // 3. Abandoning/cancelling unapplied intents must keep ClaimedPurgedIdentity and not wake waiters.
        let obs = env
            .store
            .vault_observation_for(&test_context(&env.scope), &worker.binding, &note)
            .await
            .unwrap()
            .unwrap();
        let disk_stamp = worker.read_disk(target).unwrap().unwrap().stamp;
        let withdraw_intent = worker
            .journal
            .plan_intent(
                target.to_owned(),
                Action::Withdraw {
                    expected: disk_stamp.clone(),
                    owner: CaptureOwner::Note(note.clone()),
                },
            )
            .unwrap();
        worker
            .waiting_for_path
            .entry("fenced.md".into())
            .or_default()
            .publication
            .insert(waiter.clone());
        worker.deferred.clear();
        worker.recover_withdrawal(&withdraw_intent).await.unwrap();
        assert!(
            worker.journal.intent(withdraw_intent.id).is_none(),
            "unapplied withdrawal for active owner should cancel"
        );
        assert_eq!(
            worker.journal.conflicts()["fenced.md"],
            DiskConflict {
                path: "fenced.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: Some(slot_a.clone()),
            },
            "cancelling unapplied withdrawal must keep ClaimedPurgedIdentity and foreign preserved_path"
        );
        assert!(
            !worker.deferred.contains(&waiter),
            "cancelling unapplied withdrawal on quarantined path must not wake waiting notes"
        );

        let current = env
            .store
            .read_vault_note(&test_context(&env.scope), &note)
            .await
            .unwrap()
            .unwrap();
        let pub_intent = crate::publication::plan(
            &mut worker.journal,
            target.to_owned(),
            None,
            DesiredFile {
                note: note.clone(),
                revision: RevisionId::from_bytes([0x99; 16]),
                ancestors: current.ancestors.clone(),
                carrier_digest: current.carrier_digest,
                disk_digest: disk_stamp.digest,
                conversion_path: None,
            },
            PublishPurpose::Note,
            None,
        )
        .unwrap();
        let pub_slot = crate::publication::slot(&pub_intent).unwrap();
        worker.clear_conflict(target).unwrap();
        worker
            .conflict(
                target,
                ConflictReason::ClaimedPurgedIdentity,
                Some(pub_slot.clone()),
            )
            .unwrap();
        worker.deferred.clear();
        worker.recover_publications(&[]).await.unwrap();
        assert!(
            worker.journal.intent(pub_intent.id).is_none(),
            "superseded unapplied publish intent should abandon"
        );
        assert_eq!(
            worker.journal.conflicts()["fenced.md"],
            DiskConflict {
                path: "fenced.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: None,
            },
            "abandoning unapplied publish must revoke its own slot while keeping ClaimedPurgedIdentity"
        );
        assert!(
            !worker.deferred.contains(&waiter),
            "abandoning unapplied publish on quarantined path must not wake waiting notes"
        );

        // 4. Missing-target admit_paths must not clear ClaimedPurgedIdentity while a retiring
        //    intent or unlocated capture blocks/tracks purge work on that path.
        env.store
            .remove_vault_observation(test_context(&env.scope), &worker.binding, obs)
            .await
            .unwrap();
        worker.release_binding("fenced.md");
        fs::remove_file(env.root.join(target)).unwrap();

        let retiring_intent = crate::publication::plan(
            &mut worker.journal,
            PathBuf::from("renamed.md"),
            None,
            DesiredFile {
                note: note.clone(),
                revision: current.note.revision.clone(),
                ancestors: current.ancestors.clone(),
                carrier_digest: current.carrier_digest,
                disk_digest: disk_stamp.digest,
                conversion_path: None,
            },
            PublishPurpose::Note,
            Some((target.to_owned(), disk_stamp.clone())),
        )
        .unwrap();
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([target.to_owned()]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("fenced.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "Missing admit_paths must respect blocks_input (retiring_keys)"
        );
        worker.journal.finish_intent(&retiring_intent).unwrap();

        let capture_op = ContentDigest::from_bytes([0xab; 32]);
        worker
            .journal
            .set_capture(ArchivedCapture {
                operation: capture_op,
                target: target.to_owned(),
                slot: PathBuf::from(".notarium-cap.tmp"),
                expected: disk_stamp,
                retained_at: env
                    .roots
                    .data_root()
                    .root()
                    .join("vault-recovery")
                    .join("missing"),
                owner: CaptureOwner::Note(note),
                parked: false,
                unlocated: true,
                disposing: false,
            })
            .unwrap();
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([target.to_owned()]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("fenced.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "Missing admit_paths must preserve ClaimedPurgedIdentity while an unlocated capture remains"
        );

        worker.journal.clear_capture(capture_op).unwrap();
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([target.to_owned()]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert!(
            !worker.journal.conflicts().contains_key("fenced.md"),
            "once missing target has no blocking intents or unresolved purge work, quarantine clears"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unsafe_path_in_finish_edit_and_import_marks_inventory_incomplete() {
        use std::os::unix::fs::symlink;

        let env = TestEnv::open().await;
        let note = env.create("edit-unsafe", 235, "# Before\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        let ctx = test_context(&env.scope);
        let obs = env
            .store
            .vault_observation_for(&ctx, &worker.binding, &note)
            .await
            .unwrap()
            .unwrap();
        let edit_path = Path::new("edit-unsafe.md");
        let stamp = worker.read_disk(edit_path).unwrap().unwrap().stamp;
        // Advance canonical head so finish_edit sees a diverged revision and re-reads disk.
        env.store
            .accept_external_observation(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 236),
                    preconditions: Preconditions {
                        revision: Some(obs.revision.clone()),
                        ..Default::default()
                    },
                    input: ExternalObservation {
                        note: note.clone(),
                        base_revision: obs.revision.clone(),
                        observed_digest: notarium_syntax::content_digest("# Advanced\n"),
                        disk_identity: ContentDigest::from_bytes([236; 32]),
                        content: ObservedContent::Carrier("# Advanced\n".into()),
                    },
                },
            )
            .await
            .unwrap();

        let outside = env._temp.path().join("outside.md");
        fs::write(&outside, "# Outside\n").unwrap();
        fs::remove_file(env.root.join(edit_path)).unwrap();
        symlink(&outside, env.root.join(edit_path)).unwrap();

        worker.inventory_incomplete = false;
        worker
            .run_finish_edit_unsafe_path(edit_path, obs, stamp)
            .await
            .unwrap();
        assert!(
            worker.inventory_incomplete,
            "UnsafePath in finish_edit must mark inventory_incomplete"
        );
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("edit-unsafe.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::UnsafePath)
        );

        // Now exercise finish_import replay when the candidate path turns into a symlink.
        let import_path = Path::new("import-unsafe.md");
        fs::write(env.root.join(import_path), "# Replay target\n").unwrap();
        let observed = worker.read_disk(import_path).unwrap().unwrap();
        let carrier = crate::carrier::inspect("# Replay target\n").unwrap();
        let other = env.create("other-replayed", 237, "# Other\n").await;
        let other_head = env
            .store
            .vault_note_head(&ctx, &other)
            .await
            .unwrap()
            .unwrap();
        let replayed = notarium_core::ports::Committed {
            value: notarium_core::ports::NoteRevision {
                note: other,
                revision: other_head.revision,
            },
            receipt: notarium_core::receipt::MutationReceiptToken::new(
                env.scope.clone(),
                SpaceSeq::new(1).unwrap(),
            )
            .unwrap(),
            replayed: true,
        };
        fs::remove_file(env.root.join(import_path)).unwrap();
        symlink(&outside, env.root.join(import_path)).unwrap();

        worker.inventory_incomplete = false;
        worker
            .run_finish_import_unsafe_path(import_path, observed.stamp, carrier, replayed)
            .await
            .unwrap();
        assert!(
            worker.inventory_incomplete,
            "UnsafePath in finish_import must mark inventory_incomplete"
        );
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("import-unsafe.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::UnsafePath)
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_conflicts_clear_conflict_rename_and_withdrawal_preserve_quarantine() {
        use crate::journal::{CaptureOwner, DesiredFile};

        let env = TestEnv::open().await;
        let note_a = env.create("old", 245, "# Old\n").await;
        let waiter = env.create("waiter", 246, "# Waiter\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        let copy = PathBuf::from("note.conflict-rev.md");
        let slot_a = PathBuf::from(".notarium-slot-a.tmp");
        let slot_b = PathBuf::from(".notarium-slot-b.tmp");

        // 1. Copy-keyed non-blocking conflicts and foreign blocking slots must never
        //    downgrade or overwrite an existing blocking conflict / preserved_path.
        worker
            .conflict(
                &copy,
                ConflictReason::ChangedWhilePublishing,
                Some(slot_a.clone()),
            )
            .unwrap();
        for non_blocking in [
            ConflictReason::NameCollision,
            ConflictReason::CiphertextConflict,
        ] {
            worker
                .conflict(Path::new("note.md"), non_blocking, Some(copy.clone()))
                .unwrap();
            assert_eq!(
                worker.journal.conflicts()["note.conflict-rev.md"],
                DiskConflict {
                    path: "note.conflict-rev.md".into(),
                    reason: ConflictReason::ChangedWhilePublishing,
                    preserved_path: Some(slot_a.clone()),
                },
                "copy-keyed {non_blocking:?} must not downgrade ChangedWhilePublishing"
            );
        }
        worker
            .conflict(&copy, ConflictReason::UnresolvedPublication, Some(slot_b))
            .unwrap();
        assert_eq!(
            worker.journal.conflicts()["note.conflict-rev.md"],
            DiskConflict {
                path: "note.conflict-rev.md".into(),
                reason: ConflictReason::ChangedWhilePublishing,
                preserved_path: Some(slot_a.clone()),
            },
            "a foreign slot must not overwrite an existing blocking preserved_path"
        );
        worker
            .conflict(
                &copy,
                ConflictReason::UnresolvedPublication,
                Some(slot_a.clone()),
            )
            .unwrap();
        assert_eq!(
            worker.journal.conflicts()["note.conflict-rev.md"].reason,
            ConflictReason::UnresolvedPublication,
            "same-slot blocking update should still be allowed"
        );
        worker.clear_conflict(&copy).unwrap();

        // 2. clear_conflict + finish_abandoned_intent must not wake waiting_for_path
        //    while a case-alias holds a blocking quarantine conflict.
        let alias_upper = Path::new("Shared.md");
        let alias_lower = Path::new("shared.md");
        worker
            .conflict(alias_upper, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        worker
            .conflict(alias_lower, ConflictReason::NameCollision, None)
            .unwrap();
        let current_a = env
            .store
            .read_vault_note(&test_context(&env.scope), &note_a)
            .await
            .unwrap()
            .unwrap();
        let alias_intent = crate::publication::plan(
            &mut worker.journal,
            alias_lower.to_owned(),
            None,
            DesiredFile {
                note: note_a.clone(),
                revision: RevisionId::from_bytes([0x88; 16]),
                ancestors: current_a.ancestors.clone(),
                carrier_digest: current_a.carrier_digest,
                disk_digest: ContentDigest::from_bytes([0x89; 32]),
                conversion_path: None,
            },
            PublishPurpose::Note,
            None,
        )
        .unwrap();
        worker
            .waiting_for_path
            .entry("shared.md".into())
            .or_default()
            .publication
            .insert(waiter.clone());
        worker.deferred.clear();
        worker.recover_publications(&[]).await.unwrap();
        assert!(worker.journal.intent(alias_intent.id).is_none());
        assert_eq!(
            worker.journal.conflicts()["Shared.md"].reason,
            ConflictReason::ClaimedPurgedIdentity
        );
        assert!(
            !worker.deferred.contains(&waiter),
            "abandoning intent on case-alias of quarantined path must not wake waiters"
        );
        assert!(
            worker
                .waiting_for_path
                .get("shared.md")
                .is_some_and(|w| w.publication.contains(&waiter)),
            "waiter must remain parked while case-alias quarantine stands"
        );
        worker.clear_conflict(alias_upper).unwrap();

        // 3. materialize_inner on SQL rename (old_path != target) must not touch old_path
        //    or clear its ClaimedPurgedIdentity + preserved_path.
        let old_path = Path::new("old.md");
        let old_stamp = worker.read_disk(old_path).unwrap().unwrap().stamp;
        worker
            .conflict(
                old_path,
                ConflictReason::ClaimedPurgedIdentity,
                Some(slot_a.clone()),
            )
            .unwrap();
        env.store
            .rename_note(
                test_context(&env.scope),
                Mutation {
                    identity: test_identity(&env.scope, 247),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: note_a.clone(),
                        slug: "renamed".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        worker.materialize(&note_a).await.unwrap();
        assert!(env.root.join(old_path).exists());
        assert!(!env.root.join("renamed.md").exists());
        assert_eq!(
            worker.journal.conflicts()["old.md"],
            DiskConflict {
                path: "old.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: Some(slot_a),
            },
            "SQL rename materialize must respect blocking quarantine on old_path"
        );
        assert!(
            worker
                .waiting_for_path
                .get("old.md")
                .is_some_and(|w| w.publication.contains(&note_a)),
            "renamed note must wait on blocked old_path"
        );
        worker.clear_conflict(old_path).unwrap();

        // 4a. complete_withdrawal leaving an unlocated capture must preserve ClaimedPurgedIdentity.
        let gone_path = Path::new("gone.md");
        worker
            .conflict(gone_path, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        let gone_withdraw = worker
            .journal
            .plan_intent(
                gone_path.to_owned(),
                Action::Withdraw {
                    expected: old_stamp.clone(),
                    owner: CaptureOwner::Note(note_a.clone()),
                },
            )
            .unwrap();
        worker.recover_withdrawal(&gone_withdraw).await.unwrap();
        assert!(worker.journal.intent(gone_withdraw.id).is_none());
        assert!(
            worker.journal.captures().contains_key(&gone_withdraw.id),
            "missing withdrawal slot must archive an unlocated capture"
        );
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("gone.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "complete_withdrawal with unlocated capture must preserve ClaimedPurgedIdentity"
        );

        // 4b. complete_withdrawal disposing an old slot while a quarantined file occupies target
        //     must preserve ClaimedPurgedIdentity and not wake waiting notes.
        let occupied = Path::new("occupied.md");
        fs::write(env.root.join(occupied), "# Quarantined file at target\n").unwrap();
        let w2 = worker
            .journal
            .plan_intent(
                occupied.to_owned(),
                Action::Withdraw {
                    expected: old_stamp.clone(),
                    owner: CaptureOwner::Note(note_a),
                },
            )
            .unwrap();
        let w2_slot = crate::publication::slot(&w2).unwrap();
        let slot_stamp = worker
            .vault
            .stage(occupied, &w2_slot, b"# Stale slot content\n")
            .unwrap();
        let mut w2_updated = w2;
        if let Action::Withdraw { expected, .. } = &mut w2_updated.action {
            *expected = slot_stamp;
        }
        worker.journal.save_intent(&w2_updated).unwrap();
        worker
            .conflict(occupied, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        worker
            .waiting_for_path
            .entry("occupied.md".into())
            .or_default()
            .publication
            .insert(waiter.clone());
        worker.deferred.clear();
        worker.recover_withdrawal(&w2_updated).await.unwrap();
        assert!(worker.journal.intent(w2_updated.id).is_none());
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("occupied.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "complete_withdrawal must preserve ClaimedPurgedIdentity while a file occupies target"
        );
        assert!(
            !worker.deferred.contains(&waiter),
            "complete_withdrawal with quarantined target file must not wake waiters"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn filter_handoffs_quarantines_unmatched_encrypted_file_on_conversion_path() {
        use crate::journal::DesiredFile;
        use notarium_core::ports::MintAndPurge;

        const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");

        let env = TestEnv::open().await;
        let plain = env.create("plain", 250, "# Plain\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        let ctx = test_context(&env.scope);
        let plain_head = env
            .store
            .vault_note_head(&ctx, &plain)
            .await
            .unwrap()
            .unwrap();
        let successor = NoteId::from_bytes([251; 16]);
        let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
        let minted = env
            .store
            .mint_and_purge(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 251),
                    preconditions: Preconditions::default(),
                    input: MintAndPurge {
                        old_note: plain,
                        expected_revision: plain_head.revision,
                        new_note: successor.clone(),
                        new_slug: None,
                        encrypted_carrier: cipher.clone(),
                    },
                },
            )
            .await
            .unwrap();

        let target = Path::new("plain.md");
        let slot = PathBuf::from(".notarium-conv-slot.tmp");
        let fake_enc =
            crate::carrier::materialize(&cipher, DocClass::EncryptedNote, &successor).unwrap();
        // Replace plain.md with a fresh inode carrying successor's ID, while the
        // conversion intent has staged: None (not the installed stage).
        fs::remove_file(env.root.join(target)).unwrap();
        fs::write(env.root.join(target), &fake_enc).unwrap();

        let _conv_intent = crate::publication::plan(
            &mut worker.journal,
            target.to_owned(),
            None,
            DesiredFile {
                note: successor,
                revision: minted.value.new_note.revision,
                ancestors: vec![],
                carrier_digest: notarium_syntax::content_digest(&cipher),
                disk_digest: crate::paths::digest(fake_enc.as_bytes()),
                conversion_path: Some(target.to_owned()),
            },
            PublishPurpose::Conversion,
            None,
        )
        .unwrap();
        worker
            .conflict(
                target,
                ConflictReason::ChangedWhilePublishing,
                Some(slot.clone()),
            )
            .unwrap();
        let handoffs = HandoffTracker::load(&env.store, &ctx, &worker.binding)
            .await
            .unwrap();
        worker.handoffs.index = disk::index_handoffs(&handoffs);

        worker
            .process_dirty(Dirty {
                paths: HashSet::from([target.to_owned()]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker.journal.conflicts()["plain.md"],
            DiskConflict {
                path: "plain.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: Some(slot),
            },
            "unmatched encrypted file on an unstaged conversion intent must upgrade to ClaimedPurgedIdentity while preserving slot"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconcile_all_indexes_handoffs_before_withdrawal_preserves_quarantine() {
        use crate::journal::{ArchivedCapture, CaptureOwner};

        let env = TestEnv::open().await;
        let note = env.create("secret", 252, "# Secret\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());
        let stamp = worker
            .read_disk(Path::new("secret.md"))
            .unwrap()
            .unwrap()
            .stamp;

        // Purge the note so SQL holds a purge handoff at secret.md, and attach
        // an unrelated unlocated capture for the same purged note on moved.md.
        let ctx = test_context(&env.scope);
        env.store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 253),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: note.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        worker
            .conflict(
                Path::new("secret.md"),
                ConflictReason::ClaimedPurgedIdentity,
                None,
            )
            .unwrap();
        let capture_op = ContentDigest::from_bytes([0xbc; 32]);
        worker
            .journal
            .set_capture(ArchivedCapture {
                operation: capture_op,
                target: PathBuf::from("moved.md"),
                slot: PathBuf::from(".notarium-moved.tmp"),
                expected: stamp,
                retained_at: env
                    .roots
                    .data_root()
                    .root()
                    .join("vault-recovery")
                    .join("missing"),
                owner: CaptureOwner::Note(note),
                parked: false,
                unlocated: true,
                disposing: false,
            })
            .unwrap();
        drop(worker);

        // Cold restart: self.handoffs.index starts empty before reconcile_all runs.
        // apply_handoffs -> withdraw_handoff -> complete_withdrawal deletes secret.md
        // cleanly, but must still see the indexed purge handoff's unresolved capture on moved.md.
        let mut worker = env.open_worker().await;
        assert!(worker.handoffs.index.is_empty());
        let _ = worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        assert!(
            !env.root.join("secret.md").exists(),
            "withdraw_handoff should dispose the matching purged plaintext file"
        );
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("secret.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "complete_withdrawal during reconcile_all must see indexed purge handoff and preserve ClaimedPurgedIdentity"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recover_confirmed_preserves_quarantine_for_modified_conversion_and_note_targets() {
        use crate::journal::DesiredFile;
        use std::io::{Seek, SeekFrom, Write};

        const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");

        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);

        // (a) Conversion intent whose SQL observation is already confirmed, while disk holds
        //     a headerless encrypted file under ClaimedPurgedIdentity.
        let plain = env.create("conv", 254, "# Conv\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());
        let plain_head = env
            .store
            .vault_note_head(&ctx, &plain)
            .await
            .unwrap()
            .unwrap();
        let successor = NoteId::from_bytes([255; 16]);
        let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
        let minted = env
            .store
            .mint_and_purge(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 255),
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::MintAndPurge {
                        old_note: plain,
                        expected_revision: plain_head.revision,
                        new_note: successor.clone(),
                        new_slug: None,
                        encrypted_carrier: cipher.clone(),
                    },
                },
            )
            .await
            .unwrap();
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        let conv_target = Path::new("conv.md");
        let confirmed_stamp = worker.read_disk(conv_target).unwrap().unwrap().stamp;
        let conv_intent = crate::publication::plan(
            &mut worker.journal,
            conv_target.to_owned(),
            None,
            DesiredFile {
                note: successor.clone(),
                revision: minted.value.new_note.revision,
                ancestors: vec![],
                carrier_digest: notarium_syntax::content_digest(&cipher),
                disk_digest: confirmed_stamp.digest,
                conversion_path: Some(conv_target.to_owned()),
            },
            PublishPurpose::Conversion,
            None,
        )
        .unwrap();
        let mut conv_intent = conv_intent;
        if let Action::Publish(action) = &mut conv_intent.action {
            action.staged = Some(confirmed_stamp);
        }
        worker.journal.save_intent(&conv_intent).unwrap();
        // Replace conv.md with a headerless encrypted carrier (passes encrypted_destination,
        // but does NOT match the confirmed stage stamp).
        fs::remove_file(env.root.join(conv_target)).unwrap();
        fs::write(env.root.join(conv_target), &cipher).unwrap();
        worker
            .conflict(conv_target, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        assert!(worker.recover_confirmed(&conv_intent).await.unwrap());
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("conv.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "recover_confirmed must not clear ClaimedPurgedIdentity for modified conversion target"
        );

        // (b) Note intent whose target was overwritten in-place with the exact same inode,
        //     length, and mtime, but different bytes (different digest).
        let note = env.create("note-mod", 248, "# Alpha\n").await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());
        let note_target = Path::new("note-mod.md");
        let note_head = env
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .unwrap();
        let note_obs = worker.read_disk(note_target).unwrap().unwrap();
        let note_path = env.root.join(note_target);
        let orig_mtime = fs::metadata(&note_path).unwrap().modified().unwrap();
        let mut alt_bytes = note_obs.bytes.clone();
        let last = alt_bytes.len() - 2;
        alt_bytes[last] = if alt_bytes[last] == b'a' { b'b' } else { b'a' };
        let mut handle = fs::OpenOptions::new().write(true).open(&note_path).unwrap();
        handle.seek(SeekFrom::Start(0)).unwrap();
        handle.write_all(&alt_bytes).unwrap();
        handle.set_modified(orig_mtime).unwrap();
        drop(handle);

        assert!(
            worker
                .vault
                .matches_file_metadata(note_target, &note_obs.stamp)
                .unwrap(),
            "test setup must preserve inode, size, and mtime while changing digest"
        );
        let mut note_intent = crate::publication::plan(
            &mut worker.journal,
            note_target.to_owned(),
            None,
            DesiredFile {
                note,
                revision: note_head.note.revision,
                ancestors: note_head.ancestors,
                carrier_digest: note_head.carrier_digest,
                disk_digest: note_obs.stamp.digest,
                conversion_path: None,
            },
            PublishPurpose::Note,
            None,
        )
        .unwrap();
        if let Action::Publish(action) = &mut note_intent.action {
            action.staged = Some(note_obs.stamp);
        }
        worker.journal.save_intent(&note_intent).unwrap();
        worker
            .conflict(note_target, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        assert!(worker.recover_confirmed(&note_intent).await.unwrap());
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("note-mod.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "recover_confirmed must check digest (not metadata only) before clearing ClaimedPurgedIdentity"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn materialize_rename_blocks_on_conversion_intent_at_old_path() {
        use crate::journal::DesiredFile;

        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let note = env.create("old-conv", 249, "# Before\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        let old_path = Path::new("old-conv.md");
        let head = env
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .unwrap();
        let stamp = worker.read_disk(old_path).unwrap().unwrap().stamp;
        let _conv_intent = crate::publication::plan(
            &mut worker.journal,
            old_path.to_owned(),
            None,
            DesiredFile {
                note: note.clone(),
                revision: head.note.revision,
                ancestors: head.ancestors,
                carrier_digest: head.carrier_digest,
                disk_digest: stamp.digest,
                conversion_path: Some(old_path.to_owned()),
            },
            PublishPurpose::Conversion,
            None,
        )
        .unwrap();
        env.store
            .rename_note(
                ctx,
                Mutation {
                    identity: test_identity(&env.scope, 244),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: note.clone(),
                        slug: "moved-conv".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();

        worker.materialize(&note).await.unwrap();
        assert!(
            env.root.join(old_path).exists(),
            "old_path with pending conversion intent must not be retired by SQL rename"
        );
        assert!(
            !env.root.join("moved-conv.md").exists(),
            "SQL rename must wait while a conversion intent remains at old_path"
        );
        assert!(
            worker
                .waiting_for_path
                .get("old-conv.md")
                .is_some_and(|w| w.publication.contains(&note)),
            "note must be parked in waiting_for_path for old_path"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_file_on_conversion_handoff_preserves_quarantine_conflict() {
        use notarium_core::ports::MintAndPurge;

        const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");

        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let old = env.create("a", 232, "# Old plaintext\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        let old_head = env
            .store
            .vault_note_head(&ctx, &old)
            .await
            .unwrap()
            .unwrap();
        let successor = NoteId::from_bytes([233; 16]);
        let cipher = format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n");
        env.store
            .mint_and_purge(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 233),
                    preconditions: Preconditions::default(),
                    input: MintAndPurge {
                        old_note: old,
                        expected_revision: old_head.revision,
                        new_note: successor,
                        new_slug: Some("enc-a".into()),
                        encrypted_carrier: cipher,
                    },
                },
            )
            .await
            .unwrap();

        // Replace a.md with divergent plaintext so filter_handoffs records ClaimedPurgedIdentity,
        // then create a competing active note for slug "a" and delete a.md.
        fs::write(env.root.join("a.md"), "# Modified plaintext\n").unwrap();
        let _ = worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("a.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity)
        );
        let competing = env.create("a", 234, "# Competing note\n").await;
        fs::remove_file(env.root.join("a.md")).unwrap();

        let _ = worker.reconcile_all(&mut Dirty::default()).await.unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("a.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "admit_paths Missing must not clear ClaimedPurgedIdentity while a conversion handoff is active"
        );
        assert!(
            !env.root.join("a.md").exists(),
            "competing note must not publish onto an active conversion handoff path"
        );

        // ChangedWhilePublishing on a missing file with an active conversion handoff must
        // likewise stay intact, and materialize_inner must reserve conversion_paths even
        // if no conflict is present on the target path.
        worker.clear_conflict(Path::new("a.md")).unwrap();
        worker
            .conflict(
                Path::new("a.md"),
                ConflictReason::ChangedWhilePublishing,
                None,
            )
            .unwrap();
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([PathBuf::from("a.md")]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("a.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ChangedWhilePublishing),
            "admit_paths Missing must not clear ChangedWhilePublishing while a conversion handoff is active"
        );
        worker.clear_conflict(Path::new("a.md")).unwrap();
        worker.materialize(&competing).await.unwrap();
        assert!(
            !env.root.join("a.md").exists(),
            "materialize_inner must reserve active conversion_paths against competing notes"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unlocated_capture_blocks_resume_quarantine_and_unbound_import() {
        use crate::journal::{ArchivedCapture, CaptureOwner};

        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let note = env.create("doc", 224, "# Doc\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        let doc = Path::new("doc.md");
        // Use a distinct inode for the unlocated capture so filter_handoffs does NOT reject
        // live doc.md via has_capture_identity, and target a case-alias ("Doc.md") to prove
        // captures_for_key guards resume_quarantined_owner across case aliases.
        fs::write(env.root.join("other-inode.md"), "# Distinct inode\n").unwrap();
        let distinct_stamp = worker
            .read_disk(Path::new("other-inode.md"))
            .unwrap()
            .unwrap()
            .stamp;
        fs::remove_file(env.root.join("other-inode.md")).unwrap();
        worker
            .conflict(doc, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        let cap_doc = ContentDigest::from_bytes([0xc1; 32]);
        worker
            .journal
            .set_capture(ArchivedCapture {
                operation: cap_doc,
                target: PathBuf::from("Doc.md"),
                slot: PathBuf::from(".notarium-doc.tmp"),
                expected: distinct_stamp.clone(),
                retained_at: env
                    .roots
                    .data_root()
                    .root()
                    .join("vault-recovery")
                    .join("missing-doc"),
                owner: CaptureOwner::Note(note.clone()),
                parked: false,
                unlocated: true,
                disposing: false,
            })
            .unwrap();
        let doc_identity = worker.read_disk(doc).unwrap().unwrap().stamp.identity;
        assert!(
            !worker.journal.has_capture_identity(doc_identity),
            "test setup must let doc.md pass filter_handoffs to exercise resume_quarantined_owner"
        );
        assert!(
            worker.blocks_ordinary_input(doc, true),
            "unlocated capture on case-alias Doc.md must block allow_own_quarantine for doc.md"
        );
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([doc.to_owned()]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("doc.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "resume_quarantined_owner must not clear ClaimedPurgedIdentity while a case-alias unlocated capture remains"
        );

        // Unbound path with case-alias unlocated capture + ClaimedPurgedIdentity: creating
        // a new file must neither import nor clear ClaimedPurgedIdentity.
        let gone = Path::new("gone.md");
        worker
            .conflict(gone, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        let cap_gone = ContentDigest::from_bytes([0xc2; 32]);
        worker
            .journal
            .set_capture(ArchivedCapture {
                operation: cap_gone,
                target: PathBuf::from("Gone.md"),
                slot: PathBuf::from(".notarium-gone.tmp"),
                expected: distinct_stamp,
                retained_at: env
                    .roots
                    .data_root()
                    .root()
                    .join("vault-recovery")
                    .join("missing-gone"),
                owner: CaptureOwner::Note(note),
                parked: false,
                unlocated: true,
                disposing: false,
            })
            .unwrap();
        fs::write(env.root.join(gone), "# Fresh file on captured path\n").unwrap();
        let head_before = env.store.vault_head(&ctx).await.unwrap();
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([gone.to_owned()]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            env.store.vault_head(&ctx).await.unwrap(),
            head_before,
            "fresh file on path with unlocated capture must not import"
        );
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("gone.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "unbound arrival on path with unlocated capture must preserve ClaimedPurgedIdentity"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn candidate_clear_quarantine_waits_for_commit_and_withdraw_handoff_respects_blocks_input()
     {
        use crate::journal::DesiredFile;

        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let note = env.create("edit-q", 225, "# Initial\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        // (a) Advance canonical head so a modified owner edit diverges instead of committing.
        let edit_path = Path::new("edit-q.md");
        let obs = env
            .store
            .vault_observation_for(&ctx, &worker.binding, &note)
            .await
            .unwrap()
            .unwrap();
        env.store
            .accept_external_observation(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 226),
                    preconditions: Preconditions {
                        revision: Some(obs.revision.clone()),
                        ..Default::default()
                    },
                    input: ExternalObservation {
                        note: note.clone(),
                        base_revision: obs.revision,
                        observed_digest: notarium_syntax::content_digest("# Canonical head\n"),
                        disk_identity: ContentDigest::from_bytes([226; 32]),
                        content: ObservedContent::Carrier("# Canonical head\n".into()),
                    },
                },
            )
            .await
            .unwrap();
        let disk_diverged =
            crate::carrier::materialize("# Diverged disk edit\n", DocClass::UserDoc, &note)
                .unwrap();
        fs::write(env.root.join(edit_path), disk_diverged).unwrap();
        worker
            .conflict(edit_path, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([edit_path.to_owned()]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("edit-q.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "rejected/diverged edit must not clear ClaimedPurgedIdentity before a canonical commit"
        );

        // (b) withdraw_handoff must not clear UnresolvedPublication while a case-alias intent
        //     holds blocks_input on that key.
        let purged = env.create("case-u", 227, "# Purge target\n").await;
        let other = env.create("other-u", 228, "# Other\n").await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());
        let other_head = env
            .store
            .read_vault_note(&ctx, &other)
            .await
            .unwrap()
            .unwrap();
        env.store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 229),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: purged,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        fs::remove_file(env.root.join("case-u.md")).unwrap();
        worker
            .conflict(
                Path::new("case-u.md"),
                ConflictReason::UnresolvedPublication,
                None,
            )
            .unwrap();
        let _alias_intent = crate::publication::plan(
            &mut worker.journal,
            PathBuf::from("Case-U.md"),
            None,
            DesiredFile {
                note: other,
                revision: other_head.note.revision,
                ancestors: other_head.ancestors,
                carrier_digest: other_head.carrier_digest,
                disk_digest: ContentDigest::from_bytes([0xd1; 32]),
                conversion_path: None,
            },
            PublishPurpose::Note,
            None,
        )
        .unwrap();
        let handoffs = HandoffTracker::load(&env.store, &ctx, &worker.binding)
            .await
            .unwrap();
        worker.handoffs.index = disk::index_handoffs(&handoffs);
        worker.apply_handoffs(&handoffs, None).await.unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("case-u.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::UnresolvedPublication),
            "withdraw_handoff must respect blocks_input before clearing UnresolvedPublication"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn confirm_installation_reloads_handoff_index_and_preserves_quarantine_on_concurrent_purge()
     {
        use crate::journal::{ArchivedCapture, CaptureOwner, DesiredFile};

        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let note = env.create("race-p", 218, "# Race purge\n").await;
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());

        let target = Path::new("race-p.md");
        let head = env
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .unwrap();
        let stamp = worker.read_disk(target).unwrap().unwrap().stamp;

        // Purge note concurrently in SQL while worker.handoffs.index is still empty,
        // attach an unrelated unlocated capture for the same purged note on moved-race.md,
        // and seed an already-installed Publish intent + ClaimedPurgedIdentity on target.
        env.store
            .delete_note(
                ctx,
                Mutation {
                    identity: test_identity(&env.scope, 219),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: note.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        let capture_op = ContentDigest::from_bytes([0xd4; 32]);
        worker
            .journal
            .set_capture(ArchivedCapture {
                operation: capture_op,
                target: PathBuf::from("moved-race.md"),
                slot: PathBuf::from(".notarium-moved-race.tmp"),
                expected: stamp.clone(),
                retained_at: env
                    .roots
                    .data_root()
                    .root()
                    .join("vault-recovery")
                    .join("missing-race"),
                owner: CaptureOwner::Note(note.clone()),
                parked: false,
                unlocated: true,
                disposing: false,
            })
            .unwrap();
        let mut intent = crate::publication::plan(
            &mut worker.journal,
            target.to_owned(),
            None,
            DesiredFile {
                note,
                revision: head.note.revision,
                ancestors: head.ancestors,
                carrier_digest: head.carrier_digest,
                disk_digest: stamp.digest,
                conversion_path: None,
            },
            PublishPurpose::Note,
            None,
        )
        .unwrap();
        if let Action::Publish(action) = &mut intent.action {
            action.staged = Some(stamp);
        }
        worker.journal.save_intent(&intent).unwrap();
        worker
            .conflict(target, ConflictReason::ClaimedPurgedIdentity, None)
            .unwrap();
        worker.handoffs.index = disk::HandoffIndex::default();

        // recover_publications sees Placement::Applied -> confirm_installation (defer_withdrawal = true)
        // followed by recover_withdrawal -> complete_withdrawal. Without reloading handoffs.index in
        // confirm_installation, complete_withdrawal would not see the purge handoff's unresolved
        // capture on moved-race.md and would clear ClaimedPurgedIdentity.
        worker.recover_publications(&[]).await.unwrap();
        assert!(
            !env.root.join(target).exists(),
            "post-loop recover_withdrawal should dispose the installed purged file"
        );
        assert!(
            worker.handoffs.index.has_purge(),
            "confirm_installation must reload handoffs.index on a concurrent purge handoff"
        );
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("race-p.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity),
            "confirm_installation + complete_withdrawal must preserve ClaimedPurgedIdentity while unresolved purge work exists on another path"
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    fn unsafe_withdrawal_path(worker: &Worker<'_>) -> PathBuf {
        let root = worker.vault.path_for_watcher();
        let path = target_near_path_max(root, "archive");
        fs::create_dir_all(root.join(path.parent().unwrap())).unwrap();
        let error = worker.vault.validate_publication_path(&path).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENAMETOOLONG));
        path
    }

    fn assert_retained_publication(worker: &Worker<'_>, intent: &Intent, path: &Path) {
        assert!(worker.journal.blocks_input(path));
        let journal = Journal::open(worker.roots.private_dir(), &worker.binding).unwrap();
        assert_eq!(
            journal.conflicts()[path.to_str().unwrap()].reason,
            ConflictReason::UnsafePath
        );
        assert_eq!(journal.intents().count(), 1);
        assert_eq!(journal.intent(intent.id).unwrap().action, intent.action);
    }

    // Reconstruct a publication installed before the vault path grew too long.
    fn record_installation(
        worker: &mut Worker<'_>,
        observation: &VaultObservation,
        purpose: PublishPurpose,
        expected: Option<FileStamp>,
        retire: Option<(PathBuf, FileStamp)>,
    ) -> Intent {
        let target = PathBuf::from(&observation.path.relative);
        let installed = worker.read_disk(&target).unwrap().unwrap().stamp;
        let desired = crate::journal::DesiredFile {
            note: observation.note.clone(),
            revision: observation.revision.clone(),
            ancestors: observation.ancestors.clone(),
            carrier_digest: observation.carrier_digest,
            disk_digest: installed.digest,
            conversion_path: (purpose == PublishPurpose::Conversion).then(|| target.clone()),
        };
        worker
            .journal
            .plan_intent(
                target,
                Action::Publish(Box::new(crate::journal::PublishAction {
                    desired,
                    purpose,
                    expected,
                    staged: Some(installed),
                    retire,
                    abandoned: false,
                })),
            )
            .unwrap()
    }

    fn conversion_request(scope: &HistoryScope, old: &VaultObservation) -> Mutation<MintAndPurge> {
        const ARMOR: &str = include_str!("../../notarium-syntax/tests/fixtures/age-v1.asc");
        Mutation {
            identity: test_identity(scope, 62),
            preconditions: Preconditions::default(),
            input: MintAndPurge {
                old_note: old.note.clone(),
                expected_revision: old.revision.clone(),
                new_note: NoteId::from_bytes([62; 16]),
                new_slug: None,
                encrypted_carrier: format!("---\nclass: encrypted-note\n---\n```age\n{ARMOR}```\n"),
            },
        }
    }

    async fn delete_for_recovery(env: &TestEnv, note: NoteId, disposition: DeleteDisposition) {
        env.store
            .delete_note(
                test_context(&env.scope),
                Mutation {
                    identity: test_identity(&env.scope, 63),
                    preconditions: Preconditions::default(),
                    input: DeleteNote { note, disposition },
                },
            )
            .await
            .unwrap();
    }

    async fn record_confirmed_move(
        env: &TestEnv,
        worker: &mut Worker<'_>,
        old: &Path,
    ) -> (VaultObservation, FileStamp, Intent) {
        let note = env.create("short", 61, "# Original\n").await;
        worker.materialize(&note).await.unwrap();
        fs::copy(env.root.join("short.md"), env.root.join(old)).unwrap();
        let stamp = worker.read_disk(old).unwrap().unwrap().stamp;
        let observation = worker.known["short.md"].clone();
        let intent = record_installation(
            worker,
            &observation,
            PublishPurpose::Note,
            None,
            Some((old.to_owned(), stamp.clone())),
        );
        (observation, stamp, intent)
    }

    fn assert_retained_move(
        worker: &Worker<'_>,
        intent: &Intent,
        old: &Path,
        stamp: &FileStamp,
        target: Option<&VaultObservation>,
    ) {
        assert_retained_publication(worker, intent, old);
        assert_eq!(worker.journal.intent(intent.id), Some(intent));
        assert!(worker.vault.matches_stamp(old, Some(stamp)).unwrap());
        let installed = worker
            .vault
            .read(&intent.target, publication::MAX_NOTE_BYTES)
            .unwrap()
            .map(|file| crate::paths::file_stamp(&file.stamp));
        assert_eq!(
            installed.as_ref(),
            target.map(|observation| &observation.file)
        );
        assert!(worker.journal.captures().is_empty());
        assert!(
            worker
                .collect_conflicts()
                .iter()
                .all(|issue| issue.reason != ConflictReason::CaptureUnverified)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn confirmed_move_keeps_its_retirement_witness_when_the_old_slot_is_too_long() {
        for deleted in [false, true] {
            let env = TestEnv::open().await;
            let mut worker = env.open_worker().await;
            let old = unsafe_withdrawal_path(&worker);
            let (observation, stamp, intent) = record_confirmed_move(&env, &mut worker, &old).await;
            assert!(worker.recover_confirmed(&intent).await.unwrap());
            assert_retained_move(&worker, &intent, &old, &stamp, Some(&observation));
            assert_eq!(
                worker.displaced_owners(&stamp).await.unwrap(),
                Some(BTreeSet::from([observation.note.clone()]))
            );

            if deleted {
                fs::remove_file(env.root.join(&intent.target)).unwrap();
                assert!(
                    !publication::is_empty_preparation(worker.vault, &worker.journal, &intent)
                        .unwrap()
                );
            }
            delete_for_recovery(&env, observation.note.clone(), DeleteDisposition::Purge).await;
            let handoffs =
                HandoffTracker::load(&env.store, &worker.config.context, &worker.binding)
                    .await
                    .unwrap();
            assert_eq!(handoffs.len(), 1);
            assert!(handoffs[0].new_note.is_none());
            assert_eq!(handoffs[0].observation, observation);
            worker.handoffs.index = disk::index_handoffs(&handoffs);
            let target = (!deleted).then_some(&observation);
            for _ in 0..2 {
                worker.recover_publications(&handoffs).await.unwrap();
                assert_retained_move(&worker, &intent, &old, &stamp, target);
                worker.apply_handoffs(&handoffs, None).await.unwrap();
                assert_retained_move(&worker, &intent, &old, &stamp, target);
                assert!(worker.has_unresolved_purge_work(&handoffs[0]));
                assert_eq!(worker.displaced_owners(&stamp).await.unwrap(), None);
            }
            if !deleted {
                worker.inventory_incomplete = false;
                worker
                    .reconcile_disk(HashSet::from([intent.target.clone()]), Vec::new(), false)
                    .await
                    .unwrap();
                assert!(worker.inventory_incomplete);
                assert_ne!(
                    worker.journal.conflicts().get("short.md").map(|c| c.reason),
                    Some(ConflictReason::ClaimedPurgedIdentity)
                );
                assert_retained_move(&worker, &intent, &old, &stamp, target);
            }
            drop(worker);
            env.runtime.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn moving_a_confirmed_destination_waits_for_the_original_retirement() {
        for blocked in [false, true] {
            let env = TestEnv::open().await;
            let mut worker = env.open_worker().await;
            let old = if blocked {
                unsafe_withdrawal_path(&worker)
            } else {
                PathBuf::from("old.md")
            };
            let (observation, stamp, intent) = record_confirmed_move(&env, &mut worker, &old).await;
            if blocked {
                assert!(worker.recover_confirmed(&intent).await.unwrap());
            }
            drop(worker);

            let moved = PathBuf::from("moved.md");
            fs::rename(env.root.join(&intent.target), env.root.join(&moved)).unwrap();
            let mut worker = env.open_worker().await;
            worker
                .reconcile_disk(
                    HashSet::from([intent.target.clone(), moved.clone()]),
                    Vec::new(),
                    false,
                )
                .await
                .unwrap();
            let key = &observation.path.key;
            assert!(worker.waiting_for_path[key].arrivals.contains(&moved));
            assert!(!worker.retry_paths.contains(&moved));
            let ctx = test_context(&env.scope);
            assert_eq!(
                env.store
                    .vault_observation_for(&ctx, &worker.binding, &observation.note)
                    .await
                    .unwrap()
                    .as_ref(),
                Some(&observation)
            );
            assert_eq!(worker.journal.intent(intent.id), Some(&intent));
            assert!(worker.vault.matches_stamp(&old, Some(&stamp)).unwrap());
            let live = worker.read_disk(&moved).unwrap().unwrap().stamp;
            assert!(crate::paths::same_file(&observation.file, &live));
            assert!(!worker.journal.has_capture_identity(live.identity));

            assert!(worker.recover_confirmed(&intent).await.unwrap());
            if blocked {
                assert_retained_move(&worker, &intent, &old, &stamp, None);
                assert!(!worker.retry_paths.contains(&moved));
            } else {
                assert!(worker.journal.intent(intent.id).is_none());
                assert!(!env.root.join(&old).exists());
                assert!(!worker.waiting_for_path.contains_key(key));
                assert!(worker.retry_paths.contains(&moved));
            }
            assert!(worker.journal.captures().is_empty());
            drop(worker);
            env.runtime.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_revision_preserves_a_confirmed_move_back_in_its_slot() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let old = unsafe_withdrawal_path(&worker);
        let (observation, stamp, intent) = record_confirmed_move(&env, &mut worker, &old).await;
        assert!(worker.recover_confirmed(&intent).await.unwrap());
        drop(worker);

        // Keep the installed inode in its slot and put identical bytes at
        // the destination while the watcher is offline.
        let slot = publication::slot(&intent).unwrap();
        let target = env.root.join(&intent.target);
        fs::rename(&target, env.root.join(&slot)).unwrap();
        fs::copy(env.root.join(&old), &target).unwrap();
        env.edit(&observation.note, 62, "# Updated\n").await;
        let mut worker = env.open_worker().await;
        assert_eq!(
            publication::stage_status(worker.vault, &intent).unwrap(),
            publication::StageStatus::Unapplied
        );
        worker.materialize(&observation.note).await.unwrap();
        assert_retained_publication(&worker, &intent, &old);
        assert!(worker.vault.matches_stamp(&old, Some(&stamp)).unwrap());
        assert_eq!(
            worker.journal.conflicts()["short.md"]
                .preserved_path
                .as_ref(),
            Some(&slot)
        );
        let saved = worker.read_disk(&slot).unwrap().unwrap().stamp;
        assert!(crate::paths::same_file(&observation.file, &saved));
        assert_eq!(
            fs::read(target).unwrap(),
            fs::read(env.root.join(slot)).unwrap()
        );
        assert!(worker.journal.captures().is_empty());
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_rename_keeps_a_confirmed_move_when_its_destination_disappears() {
        for back_in_slot in [false, true] {
            let env = TestEnv::open().await;
            let mut worker = env.open_worker().await;
            let old = unsafe_withdrawal_path(&worker);
            let (observation, stamp, intent) = record_confirmed_move(&env, &mut worker, &old).await;
            assert!(worker.recover_confirmed(&intent).await.unwrap());
            let target = env.root.join(&intent.target);
            let slot = env.root.join(publication::slot(&intent).unwrap());
            if back_in_slot {
                fs::rename(target, &slot).unwrap();
            } else {
                fs::remove_file(target).unwrap();
            }
            env.store
                .rename_note(
                    test_context(&env.scope),
                    Mutation {
                        identity: test_identity(&env.scope, 62),
                        preconditions: Preconditions::default(),
                        input: RenameNote {
                            plan: None,
                            note: observation.note.clone(),
                            slug: "renamed".into(),
                            title: None,
                        },
                    },
                )
                .await
                .unwrap();
            worker.materialize(&observation.note).await.unwrap();
            assert_retained_move(&worker, &intent, &old, &stamp, None);
            assert_eq!(slot.exists(), back_in_slot);
            assert_eq!(
                worker.displaced_owners(&stamp).await.unwrap(),
                Some(BTreeSet::from([observation.note]))
            );
            drop(worker);
            env.runtime.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn identical_atomic_save_keeps_the_move_confirmation_through_trash_and_purge() {
        for disposition in [DeleteDisposition::Trash, DeleteDisposition::Purge] {
            let env = TestEnv::open().await;
            let mut worker = env.open_worker().await;
            let old = unsafe_withdrawal_path(&worker);
            let (observation, stamp, intent) = record_confirmed_move(&env, &mut worker, &old).await;
            assert!(worker.recover_confirmed(&intent).await.unwrap());
            drop(worker);

            // Save offline so no pending watcher event can defer materialization.
            let target = env.root.join(&intent.target);
            let temp = env.root.join("save.tmp");
            fs::copy(&target, &temp).unwrap();
            fs::rename(temp, target).unwrap();
            let mut worker = env.open_worker().await;
            let saved = worker.read_disk(&intent.target).unwrap().unwrap().stamp;
            assert_ne!(file_identity(&saved.identity), observation.file.identity);
            assert_eq!(saved.digest, observation.file.digest);
            worker.materialize(&observation.note).await.unwrap();
            assert!(!worker.deferred.contains(&observation.note));
            let ctx = test_context(&env.scope);
            assert_eq!(
                env.store
                    .vault_observation_for(&ctx, &worker.binding, &observation.note)
                    .await
                    .unwrap()
                    .as_ref(),
                Some(&observation)
            );

            let purge = matches!(disposition, DeleteDisposition::Purge);
            delete_for_recovery(&env, observation.note.clone(), disposition).await;
            let handoffs = HandoffTracker::load(&env.store, &ctx, &worker.binding)
                .await
                .unwrap();
            if purge {
                assert_eq!(handoffs[0].observation, observation);
            } else {
                assert!(handoffs.is_empty());
                worker.materialize(&observation.note).await.unwrap();
                assert_eq!(worker.known["short.md"], observation);
            }
            worker.recover_publications(&handoffs).await.unwrap();
            worker.apply_handoffs(&handoffs, None).await.unwrap();
            assert_retained_publication(&worker, &intent, &old);
            assert!(worker.vault.matches_stamp(&old, Some(&stamp)).unwrap());
            assert!(
                worker
                    .vault
                    .matches_stamp(&intent.target, Some(&saved))
                    .unwrap()
            );
            assert_eq!(
                worker.displaced_owners(&stamp).await.unwrap(),
                (!purge).then(|| BTreeSet::from([observation.note]))
            );
            drop(worker);
            env.runtime.shutdown().await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trash_keeps_the_installed_move_and_binding_when_the_old_slot_is_too_long() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let old = unsafe_withdrawal_path(&worker);
        let (observation, stamp, intent) = record_confirmed_move(&env, &mut worker, &old).await;
        assert!(worker.recover_confirmed(&intent).await.unwrap());
        delete_for_recovery(&env, observation.note.clone(), DeleteDisposition::Trash).await;
        let ctx = test_context(&env.scope);
        for target in [Some(&observation), None] {
            if target.is_none() {
                fs::remove_file(env.root.join(&intent.target)).unwrap();
            }
            worker.materialize(&observation.note).await.unwrap();
            assert_retained_move(&worker, &intent, &old, &stamp, target);
            for _ in 0..2 {
                worker.recover_publications(&[]).await.unwrap();
                assert_retained_move(&worker, &intent, &old, &stamp, target);
            }
            assert_eq!(
                env.store
                    .vault_observation_for(&ctx, &worker.binding, &observation.note)
                    .await
                    .unwrap()
                    .as_ref(),
                Some(&observation)
            );
        }
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trash_before_replay_retires_a_confirmed_move_only_after_its_slot_clears() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let old = Path::new("old.md");
        let (observation, stamp, intent) = record_confirmed_move(&env, &mut worker, old).await;
        let slot = env.root.join(publication::slot(&intent).unwrap());
        fs::rename(env.root.join(&intent.target), &slot).unwrap();
        delete_for_recovery(&env, observation.note.clone(), DeleteDisposition::Trash).await;

        worker.materialize(&observation.note).await.unwrap();
        assert!(slot.exists());
        assert!(worker.vault.matches_stamp(old, Some(&stamp)).unwrap());
        assert_eq!(worker.journal.intent(intent.id), Some(&intent));
        assert_eq!(worker.known["short.md"], observation);

        fs::remove_file(slot).unwrap();
        worker.materialize(&observation.note).await.unwrap();
        assert!(!env.root.join(old).exists());
        assert!(!worker.known.contains_key("short.md"));
        assert!(worker.journal.intents().next().is_none());
        assert!(worker.journal.captures().is_empty());
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    async fn record_confirmed_replacement(
        env: &TestEnv,
        worker: &mut Worker<'_>,
    ) -> (VaultObservation, Intent, PathBuf) {
        let note = env.create("short", 61, "# Original\n").await;
        worker.materialize(&note).await.unwrap();
        let target = Path::new("short.md");
        let previous = worker.known["short.md"].clone();
        let original = worker.read_disk(target).unwrap().unwrap().stamp;
        env.edit(&note, 62, "# Updated\n").await;
        let head = env
            .store
            .read_vault_note(&worker.config.context, &note)
            .await
            .unwrap()
            .unwrap();
        let bytes = crate::carrier::materialize(&head.carrier, head.class, &note).unwrap();
        let (intent, placement) = worker
            .place(
                target.to_owned(),
                Some(original),
                crate::journal::DesiredFile {
                    note,
                    revision: head.note.revision.clone(),
                    ancestors: head.ancestors.clone(),
                    carrier_digest: head.carrier_digest,
                    disk_digest: crate::paths::digest(bytes.as_bytes()),
                    conversion_path: None,
                },
                PublishPurpose::Note,
                None,
                bytes.as_bytes(),
            )
            .unwrap()
            .unwrap();
        let publication::Placement::Applied {
            stamp,
            captured: Some(captured),
        } = placement
        else {
            panic!("expected an in-place replacement");
        };
        let observation = VaultObservation {
            revision: head.note.revision,
            carrier_digest: head.carrier_digest,
            file: crate::paths::file_stamp(&stamp),
            ..previous.clone()
        };
        worker
            .confirm_observation(Some(previous), observation.clone(), None)
            .await
            .unwrap();

        (observation, intent, env.root.join(captured.path))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_source_keeps_a_confirmed_replacement_back_in_its_slot() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let (observation, intent, slot) = record_confirmed_replacement(&env, &mut worker).await;
        fs::rename(&slot, env.root.join("displaced")).unwrap();
        fs::rename(env.root.join(&intent.target), &slot).unwrap();
        assert_eq!(
            publication::stage_status(worker.vault, &intent).unwrap(),
            publication::StageStatus::Unapplied
        );
        for purge in [false, true] {
            if purge {
                delete_for_recovery(&env, observation.note.clone(), DeleteDisposition::Purge).await;
            }
            assert!(
                !worker
                    .release_changed_source(&observation.note, &intent.target, None)
                    .await
                    .unwrap()
            );
            assert_eq!(worker.journal.intent(intent.id), Some(&intent));
            let stage = publication::slot(&intent).unwrap();
            let saved = worker.read_disk(&stage).unwrap().unwrap().stamp;
            assert!(crate::paths::same_file(&observation.file, &saved));
            assert!(worker.journal.captures().is_empty());
        }
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn purge_cleans_the_displaced_slot_of_a_deleted_confirmed_replacement() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let (observation, intent, slot) = record_confirmed_replacement(&env, &mut worker).await;
        fs::remove_file(env.root.join(&intent.target)).unwrap();
        delete_for_recovery(&env, observation.note.clone(), DeleteDisposition::Purge).await;
        let handoffs = HandoffTracker::load(&env.store, &worker.config.context, &worker.binding)
            .await
            .unwrap();
        assert_eq!(handoffs[0].observation, observation);
        assert!(worker.has_unresolved_purge_work(&handoffs[0]));
        worker.recover_publications(&handoffs).await.unwrap();
        assert!(!slot.exists());
        assert!(worker.journal.intent(intent.id).is_none());
        assert!(worker.journal.captures().is_empty());
        assert!(!worker.has_unresolved_purge_work(&handoffs[0]));
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trash_keeps_the_replacement_confirmation_until_the_displaced_file_returns() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let (observation, intent, slot) = record_confirmed_replacement(&env, &mut worker).await;
        fs::remove_file(env.root.join(&intent.target)).unwrap();
        let displaced = env.root.join("displaced");
        fs::rename(&slot, &displaced).unwrap();
        fs::write(&slot, "# Other file\n").unwrap();
        delete_for_recovery(&env, observation.note.clone(), DeleteDisposition::Trash).await;
        worker.materialize(&observation.note).await.unwrap();
        assert_eq!(worker.known["short.md"], observation);
        assert_eq!(worker.journal.intent(intent.id), Some(&intent));
        assert_eq!(fs::read_to_string(&slot).unwrap(), "# Other file\n");

        fs::rename(displaced, &slot).unwrap();
        worker.materialize(&observation.note).await.unwrap();
        assert!(!slot.exists());
        assert!(worker.journal.intent(intent.id).is_none());
        assert!(worker.journal.captures().is_empty());
        assert!(!worker.known.contains_key("short.md"));
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn purge_handoff_confirms_a_deleted_move_and_retires_its_accessible_source() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let old = Path::new("old.md");
        let (observation, stamp, intent) = record_confirmed_move(&env, &mut worker, old).await;
        let slot = publication::slot(&intent).unwrap();
        fs::rename(env.root.join(&intent.target), env.root.join(&slot)).unwrap();
        delete_for_recovery(&env, observation.note, DeleteDisposition::Purge).await;
        let handoffs = HandoffTracker::load(&env.store, &worker.config.context, &worker.binding)
            .await
            .unwrap();

        // A confirmed destination can reappear in its own slot. It must not
        // be discarded as an unapplied stage together with the source proof.
        assert_eq!(
            publication::stage_status(worker.vault, &intent).unwrap(),
            publication::StageStatus::Unapplied
        );
        worker.recover_publications(&handoffs).await.unwrap();
        assert!(env.root.join(&slot).exists());
        assert!(worker.vault.matches_stamp(old, Some(&stamp)).unwrap());
        assert_eq!(worker.journal.intent(intent.id), Some(&intent));
        assert!(worker.journal.captures().is_empty());
        fs::remove_file(env.root.join(slot)).unwrap();
        worker.recover_publications(&handoffs).await.unwrap();
        assert!(!env.root.join(old).exists());
        assert!(!worker.journal.blocks_input(old));
        assert!(worker.journal.intents().next().is_none());
        assert!(worker.journal.captures().is_empty());
        assert!(!worker.has_unresolved_purge_work(&handoffs[0]));
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conversion_replay_stays_pending_when_the_retirement_slot_is_too_long() {
        let env = TestEnv::open().await;
        let note = env.create("short", 61, "# Original\n").await;
        let mut worker = env.open_worker().await;
        worker.materialize(&note).await.unwrap();
        let old = unsafe_withdrawal_path(&worker);
        let target = Path::new("short.md");
        fs::copy(env.root.join(target), env.root.join(&old)).unwrap();
        let stamp = worker.read_disk(&old).unwrap().unwrap().stamp;
        let request = conversion_request(&env.scope, &worker.known["short.md"]);
        worker.convert(request.clone()).await.unwrap();

        let observation = worker.known["short.md"].clone();
        assert_eq!(observation.note, request.input.new_note);
        // Model a conversion journal entry with both a capture and a retirement.
        fs::write(env.root.join("displaced"), "# Displaced\n").unwrap();
        let displaced = worker.read_disk(Path::new("displaced")).unwrap().unwrap();
        let intent = record_installation(
            &mut worker,
            &observation,
            PublishPurpose::Conversion,
            Some(displaced.stamp),
            Some((old.clone(), stamp)),
        );
        let slot = env.root.join(publication::slot(&intent).unwrap());
        fs::rename(env.root.join("displaced"), &slot).unwrap();

        assert!(worker.recover_confirmed(&intent).await.unwrap());
        assert!(!slot.exists());
        assert_retained_publication(&worker, &intent, &old);
        assert!(worker.has_pending_cleanup(&note, &request.input.new_note));
        assert_eq!(
            worker.convert(request).await.unwrap().publication,
            ConversionPublication::Pending
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    async fn replace_bound_file_near_path_max(
        env: &TestEnv,
        worker: &mut Worker<'_>,
    ) -> (VaultObservation, FileStamp) {
        let note = env.create("short", 61, "# Original\n").await;
        worker.materialize(&note).await.unwrap();
        let target = unsafe_withdrawal_path(worker);
        let source = env.root.join("short.md");
        fs::rename(&source, env.root.join(&target)).unwrap();
        let previous = worker.known["short.md"].clone();
        let old_path = vault_path(&target).unwrap();
        let old_ancestors = (0..old_path.relative.matches('/').count())
            .map(|i| {
                let mut bytes = [0u8; 16];
                bytes[0] = 0xD0;
                bytes[12..16].copy_from_slice(&(i as u32).to_be_bytes());
                FolderId::from_bytes(bytes)
            })
            .collect();
        let old = VaultObservation {
            path: old_path,
            ancestors: old_ancestors,
            ..previous.clone()
        };
        worker
            .confirm_observation(Some(previous), old.clone(), None)
            .await
            .unwrap();
        let original = worker.read_disk(&target).unwrap().unwrap().stamp;
        fs::copy(env.root.join(&target), &source).unwrap();
        fs::rename(source, env.root.join(&target)).unwrap();
        (old, original)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trashed_installation_keeps_the_sql_observation_when_withdrawal_is_unsafe() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let (old, original) = replace_bound_file_near_path_max(&env, &mut worker).await;
        let target = Path::new(&old.path.relative);
        let intent = record_installation(
            &mut worker,
            &old,
            PublishPurpose::Note,
            Some(original),
            None,
        );
        delete_for_recovery(&env, old.note.clone(), DeleteDisposition::Trash).await;
        let ctx = test_context(&env.scope);

        let Some(publication::Placement::Applied { stamp, .. }) =
            publication::recover_published(worker.vault, &intent).unwrap()
        else {
            panic!("expected an installed replacement");
        };
        assert!(!crate::paths::same_file(&old.file, &stamp));
        worker.recover_publications(&[]).await.unwrap();
        assert_retained_publication(&worker, &intent, target);
        // A spelling collision can replace the diagnostic before disk admission.
        worker
            .conflict(target, ConflictReason::NameCollision, None)
            .unwrap();
        assert!(
            !worker
                .release_changed_source(&old.note, target, Some(&stamp))
                .await
                .unwrap()
        );
        worker.materialize(&old.note).await.unwrap();
        assert_retained_publication(&worker, &intent, target);
        assert_eq!(
            env.store
                .vault_observation_for(&ctx, &worker.binding, &old.note)
                .await
                .unwrap(),
            Some(old)
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn purged_conversion_keeps_the_replacement_witness_when_withdrawal_is_unsafe() {
        let env = TestEnv::open().await;
        let mut worker = env.open_worker().await;
        let (old, _) = replace_bound_file_near_path_max(&env, &mut worker).await;
        let target = Path::new(&old.path.relative);
        let replacement = worker.read_disk(target).unwrap().unwrap().stamp;
        let ctx = test_context(&env.scope);
        let request = conversion_request(&env.scope, &old);
        let minted = env
            .store
            .mint_and_purge(ctx.clone(), request.clone())
            .await
            .unwrap();
        let successor = minted.value.new_note;
        let cipher = &request.input.encrypted_carrier;
        let bytes =
            crate::carrier::materialize(cipher, DocClass::EncryptedNote, &successor.note).unwrap();
        let intent = publication::plan(
            &mut worker.journal,
            target.to_owned(),
            Some(replacement.clone()),
            crate::journal::DesiredFile {
                note: successor.note.clone(),
                revision: successor.revision,
                ancestors: old.ancestors.clone(),
                carrier_digest: notarium_syntax::content_digest(cipher),
                disk_digest: crate::paths::digest(bytes.as_bytes()),
                conversion_path: Some(PathBuf::from("short.md")),
            },
            PublishPurpose::Conversion,
            None,
        )
        .unwrap();
        delete_for_recovery(&env, successor.note, DeleteDisposition::Purge).await;
        let handoffs = HandoffTracker::load(&env.store, &ctx, &worker.binding)
            .await
            .unwrap();
        let handoff = &handoffs[0];
        assert!(handoff.new_note.is_none());
        assert_eq!(handoff.observation, old);
        assert!(!crate::paths::same_file(
            &handoff.observation.file,
            &replacement
        ));

        worker.recover_publications(&handoffs).await.unwrap();
        assert_retained_publication(&worker, &intent, target);
        assert!(worker.has_unresolved_purge_work(handoff));
        assert_eq!(worker.displaced_owners(&replacement).await.unwrap(), None);
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn offline_folder_case_rename_scans_siblings_once_and_rechecks_later_arrivals() {
        let env = TestEnv::open().await;
        fs::create_dir_all(env.root.join("team/alpha")).unwrap();
        for name in ["a", "b", "c"] {
            fs::write(env.root.join(format!("team/alpha/{name}.md")), "# Note\n").unwrap();
        }
        let mut worker = env.open_worker().await;
        sync_until_watching(&mut worker).await;
        let before = worker.known.clone();
        drop(worker);

        fs::rename(env.root.join("team/alpha"), env.root.join("team/Alpha")).unwrap();
        let mut worker = env.open_worker().await;
        let arrivals = HashSet::from([
            PathBuf::from("team/Alpha/a.md"),
            PathBuf::from("team/Alpha/b.md"),
        ]);
        worker
            .reconcile_disk(arrivals, Vec::new(), false)
            .await
            .unwrap();
        assert!(worker.journal.conflicts().is_empty());
        assert_eq!(worker.work.folder_alias_scans, 1);
        for name in ["a", "b"] {
            let key = format!("team/alpha/{name}.md");
            let after = &worker.known[&key];
            assert_eq!(after.note, before[&key].note);
            assert_eq!(after.path.relative, format!("team/Alpha/{name}.md"));
        }
        drop(worker);

        // The last binding still uses the old spelling, but the canonical
        // folder already has the new name. A new sibling must still block it.
        let alias = env.root.join("team/ALPHA");
        if !alias.exists() {
            fs::create_dir(alias).unwrap();
            let mut worker = env.open_worker().await;
            let last = "team/Alpha/c.md";
            worker
                .reconcile_disk(HashSet::from([PathBuf::from(last)]), Vec::new(), false)
                .await
                .unwrap();
            assert_eq!(
                worker.journal.conflicts()[last].reason,
                ConflictReason::NameCollision
            );
            assert_eq!(worker.known["team/alpha/c.md"], before["team/alpha/c.md"]);
        }
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn offline_sibling_folder_case_renames_share_one_scan_and_detect_aliases() {
        let env = TestEnv::open().await;
        let team = env.root.join("team");
        let folders = [
            ("alpha", "Alpha", "a.md"),
            ("beta", "Beta", "b.md"),
            ("gamma", "Gamma", "c.md"),
            ("delta", "Delta", "d.md"),
        ];
        for (old, _, file) in folders {
            fs::create_dir_all(team.join(old)).unwrap();
            fs::write(team.join(old).join(file), "# Note\n").unwrap();
        }
        let mut worker = env.open_worker().await;
        sync_until_watching(&mut worker).await;
        let before = worker.known.clone();
        drop(worker);

        let mut arrivals = HashSet::new();
        for (old, new, file) in folders {
            fs::rename(team.join(old), team.join(new)).unwrap();
            arrivals.insert(PathBuf::from("team").join(new).join(file));
        }
        // Only case-sensitive volumes can hold both spellings at once.
        let collision = !team.join("delta").exists();
        if collision {
            fs::create_dir(team.join("delta")).unwrap();
        }

        let mut worker = env.open_worker().await;
        worker
            .reconcile_disk(arrivals, Vec::new(), false)
            .await
            .unwrap();
        assert_eq!(worker.work.folder_alias_scans, 1);
        assert_eq!(worker.journal.conflicts().len(), usize::from(collision));
        for (old, new, file) in folders {
            let key = format!("team/{old}/{file}");
            let target = format!("team/{new}/{file}");
            let after = &worker.known[&key];
            if old == "delta" && collision {
                assert_eq!(
                    worker.journal.conflicts()[&target].reason,
                    ConflictReason::NameCollision
                );
                assert_eq!(after, &before[&key]);
            } else {
                assert_eq!(after.note, before[&key].note);
                assert_eq!(after.path.relative, target);
            }
        }
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unpublishable_import_and_move_leave_canonical_folders_unchanged() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let source = PathBuf::from("team/doc.md");
        fs::create_dir(env.root.join("team")).unwrap();
        fs::write(env.root.join(&source), "# Original\n").unwrap();
        let mut worker = env.open_worker().await;
        sync_until_watching(&mut worker).await;
        let old = worker.known["team/doc.md"].clone();
        let team = env
            .store
            .resolve_folder_path(ctx.clone(), None, "team".into())
            .await
            .unwrap()
            .unwrap();
        drop(worker);

        let import = target_near_path_max(&env.root, "incoming");
        let moved = target_near_path_max(&env.root, "Team/new");
        fs::rename(env.root.join("team"), env.root.join("Team")).unwrap();
        for path in [&import, &moved] {
            fs::create_dir_all(env.root.join(path.parent().unwrap())).unwrap();
        }
        fs::write(env.root.join(&import), "# Import\n").unwrap();
        fs::rename(env.root.join("Team/doc.md"), env.root.join(&moved)).unwrap();

        let mut worker = env.open_worker().await;
        for path in [&import, &moved] {
            assert!(worker.read_disk(path).unwrap().is_some());
            let err = worker.vault.validate_publication_path(path).unwrap_err();
            assert_eq!(err.raw_os_error(), Some(libc::ENAMETOOLONG));
        }
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([import.clone(), source.clone(), moved.clone()]),
                renames: vec![(source, moved.clone())],
                ..Dirty::default()
            })
            .await
            .unwrap();
        for path in [&import, &moved] {
            assert_eq!(
                worker.journal.conflicts()[path.to_str().unwrap()].reason,
                ConflictReason::UnsafePath
            );
        }
        assert_eq!(worker.work.folder_attempts, 0);
        for path in ["incoming", "team/new"] {
            assert!(
                env.store
                    .resolve_folder_path(ctx.clone(), None, path.into())
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let unchanged = env
            .store
            .resolve_folder_path(ctx.clone(), None, "team".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.path, "team");
        assert_eq!(unchanged.revision, team.revision);
        assert_eq!(
            env.store
                .vault_observation_for(&ctx, &worker.binding, &old.note)
                .await
                .unwrap(),
            Some(old)
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn move_observed_and_filter_handoffs_avoid_orphan_folders() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);

        // (a) Moving a write-locked note into a brand-new directory must record
        //     CanonicalDiverged without creating an orphan canonical folder.
        let locked_dir = FolderId::from_bytes([0xF1; 16]);
        let space_rec = env.store.read_space(&env.scope.space_id).await.unwrap();
        env.store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: env.scope.clone(),
                active_epoch: space_rec.active_epoch,
                folder_id: locked_dir.clone(),
                parent: Some(space_rec.root_folder_id.clone()),
                slug: "locked-src".into(),
                display_name: "locked-src".into(),
                is_project: false,
                project_slug: None,
                actor: test_principal(),
                timestamp: None,
            })
            .await
            .unwrap();
        let locked_note = NoteId::from_bytes([0xF2; 16]);
        env.store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 240),
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: locked_note.clone(),
                        parent: Some(locked_dir.clone()),
                        class: DocClass::UserDoc,
                        slug: "locked-doc".into(),
                        carrier: "# Locked\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());
        drop(worker);
        env.store
            .set_folder_write_lock(ctx.clone(), locked_dir.clone(), true)
            .await
            .unwrap();

        fs::create_dir_all(env.root.join("locked-orphan-dest")).unwrap();
        fs::rename(
            env.root.join("locked-src/locked-doc.md"),
            env.root.join("locked-orphan-dest/locked-doc.md"),
        )
        .unwrap();
        let mut worker = env.open_worker().await;
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([
                    PathBuf::from("locked-src/locked-doc.md"),
                    PathBuf::from("locked-orphan-dest/locked-doc.md"),
                ]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("locked-orphan-dest/locked-doc.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::CanonicalDiverged)
        );
        assert!(
            env.store
                .resolve_folder_path(ctx.clone(), None, "locked-orphan-dest".into())
                .await
                .unwrap()
                .is_none(),
            "locked source move must not create an orphan destination folder in canonical"
        );

        // (b) Moving a note whose canonical revision already advanced into a new directory
        //     must record CanonicalDiverged without creating an orphan canonical folder.
        let stale_note = env.create("stale-src", 241, "# Stale v1\n").await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());
        let obs = env
            .store
            .vault_observation_for(&ctx, &worker.binding, &stale_note)
            .await
            .unwrap()
            .unwrap();
        drop(worker);
        env.store
            .accept_external_observation(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 242),
                    preconditions: Preconditions {
                        revision: Some(obs.revision.clone()),
                        ..Default::default()
                    },
                    input: ExternalObservation {
                        note: stale_note.clone(),
                        base_revision: obs.revision,
                        observed_digest: notarium_syntax::content_digest("# Stale v2\n"),
                        disk_identity: ContentDigest::from_bytes([242; 32]),
                        content: ObservedContent::Carrier("# Stale v2\n".into()),
                    },
                },
            )
            .await
            .unwrap();
        fs::create_dir_all(env.root.join("stale-orphan-dest")).unwrap();
        fs::rename(
            env.root.join("stale-src.md"),
            env.root.join("stale-orphan-dest/stale-src.md"),
        )
        .unwrap();
        let mut worker = env.open_worker().await;
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([
                    PathBuf::from("stale-src.md"),
                    PathBuf::from("stale-orphan-dest/stale-src.md"),
                ]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("stale-orphan-dest/stale-src.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::CanonicalDiverged)
        );
        assert!(
            env.store
                .resolve_folder_path(ctx.clone(), None, "stale-orphan-dest".into())
                .await
                .unwrap()
                .is_none(),
            "stale-revision move must not create an orphan destination folder in canonical"
        );

        // (c) An unbound valid carrier carrying a permanently purge-fenced `notarium-id`
        //     in a new directory must be quarantined in filter_handoffs BEFORE `destination()`
        //     creates an orphan canonical folder.
        drop(worker);
        let purged_note = env.create("to-purge", 243, "# Purged\n").await;
        env.store
            .delete_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 244),
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: purged_note.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
        fs::create_dir_all(env.root.join("purged-orphan-dest")).unwrap();
        let forged =
            crate::carrier::materialize("# Forged carrier\n", DocClass::UserDoc, &purged_note)
                .unwrap();
        fs::write(env.root.join("purged-orphan-dest/forged.md"), forged).unwrap();
        let mut worker = env.open_worker().await;
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([PathBuf::from("purged-orphan-dest/forged.md")]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("purged-orphan-dest/forged.md")
                .map(|issue| issue.reason),
            Some(ConflictReason::ClaimedPurgedIdentity)
        );
        assert!(
            env.store
                .resolve_folder_path(ctx.clone(), None, "purged-orphan-dest".into())
                .await
                .unwrap()
                .is_none(),
            "permanently purge-fenced valid carrier must not create an orphan folder"
        );

        // (d) Markdown filenames whose stem fails `PortableFilename::note_slug`
        //     (`draft .md`, `draft..md`, ` .md`) must record `ConflictReason::UnsafePath`
        //     without creating orphan canonical folders on import or committing premature
        //     folder spelling renames on move.
        drop(worker);
        for (dir, file) in [
            ("unsafe-stem-space", "draft .md"),
            ("unsafe-stem-dot", "draft..md"),
            ("unsafe-stem-blank", " .md"),
        ] {
            let rel = PathBuf::from(dir).join(file);
            fs::create_dir_all(env.root.join(dir)).unwrap();
            fs::write(env.root.join(&rel), "# Bad stem\n").unwrap();
        }
        let mut worker = env.open_worker().await;
        for (dir, file) in [
            ("unsafe-stem-space", "draft .md"),
            ("unsafe-stem-dot", "draft..md"),
            ("unsafe-stem-blank", " .md"),
        ] {
            let rel = PathBuf::from(dir).join(file);
            worker
                .process_dirty(Dirty {
                    paths: HashSet::from([rel.clone()]),
                    ..Dirty::default()
                })
                .await
                .unwrap();
            let rel_str = rel.to_string_lossy().to_string();
            assert_eq!(
                worker
                    .journal
                    .conflicts()
                    .get(&rel_str)
                    .map(|issue| issue.reason),
                Some(ConflictReason::UnsafePath),
                "import of {rel_str} must record UnsafePath"
            );
            assert!(
                env.store
                    .resolve_folder_path(ctx.clone(), None, dir.into())
                    .await
                    .unwrap()
                    .is_none(),
                "invalid note stem import {rel_str} must not create orphan folder {dir}"
            );
        }

        // Move with ancestor case change (`team -> Team`) to an invalid note stem must
        // reject with `UnsafePath` without renaming `team` or creating an orphan folder.
        drop(worker);
        let team_folder_id = FolderId::from_bytes([0xAB; 16]);
        env.store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: env.scope.clone(),
                active_epoch: space_rec.active_epoch,
                folder_id: team_folder_id.clone(),
                parent: Some(space_rec.root_folder_id.clone()),
                slug: "team".into(),
                display_name: "team".into(),
                is_project: false,
                project_slug: None,
                actor: test_principal(),
                timestamp: None,
            })
            .await
            .unwrap();
        let moved_note = NoteId::from_bytes([245; 16]);
        env.store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 245),
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: moved_note.clone(),
                        parent: Some(team_folder_id.clone()),
                        class: DocClass::UserDoc,
                        slug: "doc".into(),
                        carrier: "# Team doc\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        let mut worker = env.open_worker().await;
        assert!(worker.reconcile_all(&mut Dirty::default()).await.unwrap());
        assert!(env.root.join("team/doc.md").is_file());
        drop(worker);
        fs::rename(env.root.join("team"), env.root.join("Team")).unwrap();
        fs::rename(
            env.root.join("Team/doc.md"),
            env.root.join("Team/draft .md"),
        )
        .unwrap();
        let mut worker = env.open_worker().await;
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([
                    PathBuf::from("team/doc.md"),
                    PathBuf::from("Team/draft .md"),
                ]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("Team/draft .md")
                .map(|issue| issue.reason),
            Some(ConflictReason::UnsafePath)
        );
        let team_after = env
            .store
            .resolve_folder_path(ctx.clone(), None, "team".into())
            .await
            .unwrap()
            .expect("team folder must still exist");
        assert_eq!(
            team_after.path, "team",
            "rejected invalid-stem move must not commit premature folder spelling rename"
        );
        let moved_head = env
            .store
            .vault_note_head(&ctx, &moved_note)
            .await
            .unwrap()
            .expect("note must remain active");
        assert_eq!(moved_head.slug, "doc");

        // A direct watcher event can reach a file below the inventory depth cap.
        drop(worker);
        let mut deep = PathBuf::from("Team");
        for _ in 0..notarium_core::model::MAX_FOLDER_DEPTH {
            deep.push("d");
        }
        fs::create_dir_all(env.root.join(&deep)).unwrap();
        deep.push("doc.md");
        fs::rename(env.root.join("Team/draft .md"), env.root.join(&deep)).unwrap();
        let mut worker = env.open_worker().await;
        worker
            .process_dirty(Dirty {
                paths: HashSet::from([PathBuf::from("team/doc.md"), deep.clone()]),
                ..Dirty::default()
            })
            .await
            .unwrap();
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get(deep.to_str().unwrap())
                .map(|issue| issue.reason),
            Some(ConflictReason::UnsafePath)
        );
        let team = env
            .store
            .resolve_folder_path(ctx.clone(), None, "team".into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(team.path, "team");
        assert_eq!(team.revision, team_after.revision);

        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unconfirmed_move_recovers_after_destination_deleted_while_source_intact() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let note = env.create("alpha", 171, "# Alpha\n").await;
        let mut worker = env.open_worker().await;
        worker.materialize(&note).await.unwrap();
        let old = worker.known["alpha.md"].clone();
        let old_stamp = worker
            .read_disk(Path::new("alpha.md"))
            .unwrap()
            .unwrap()
            .stamp;

        env.store
            .rename_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 172),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: note.clone(),
                        slug: "beta".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        let head = env
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .expect("renamed note head");
        let bytes = crate::carrier::materialize(&head.carrier, head.class, &note).unwrap();
        fs::write(env.root.join("beta.md"), &bytes).unwrap();
        let installed = worker
            .read_disk(Path::new("beta.md"))
            .unwrap()
            .unwrap()
            .stamp;
        let unconfirmed = VaultObservation {
            note: note.clone(),
            revision: head.note.revision.clone(),
            path: vault_path(Path::new("beta.md")).unwrap(),
            ancestors: vec![],
            file: crate::paths::file_stamp(&installed),
            carrier_digest: notarium_syntax::content_digest(&head.carrier),
        };
        record_installation(
            &mut worker,
            &unconfirmed,
            PublishPurpose::Note,
            None,
            Some((PathBuf::from("alpha.md"), old_stamp)),
        );
        // Simulate user removing the unconfirmed duplicate while keeping alpha.md intact.
        fs::remove_file(env.root.join("beta.md")).unwrap();

        worker.recover_publications(&[]).await.unwrap();
        worker.materialize(&note).await.unwrap();
        assert!(
            worker.journal.conflicts().is_empty(),
            "unexpected conflicts: {:?}",
            worker.journal.conflicts()
        );
        assert!(env.root.join("beta.md").is_file());
        assert!(!env.root.join("alpha.md").exists());
        let observed = env
            .store
            .vault_observation_for(&ctx, &worker.binding, &note)
            .await
            .unwrap()
            .expect("confirmed moved observation");
        assert_eq!(observed.path.relative, "beta.md");
        assert_eq!(observed.note, old.note);
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn confirmed_move_retires_source_without_republishing_deleted_destination() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let note = env.create("alpha", 173, "# Alpha\n").await;
        let mut worker = env.open_worker().await;
        worker.materialize(&note).await.unwrap();
        let old = worker.known["alpha.md"].clone();
        let old_stamp = worker
            .read_disk(Path::new("alpha.md"))
            .unwrap()
            .unwrap()
            .stamp;

        env.store
            .rename_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 174),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: note.clone(),
                        slug: "beta".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        let head = env
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .expect("renamed note head");
        let bytes = crate::carrier::materialize(&head.carrier, head.class, &note).unwrap();
        fs::write(env.root.join("beta.md"), &bytes).unwrap();
        let installed = worker
            .read_disk(Path::new("beta.md"))
            .unwrap()
            .unwrap()
            .stamp;
        let confirmed = VaultObservation {
            note: note.clone(),
            revision: head.note.revision.clone(),
            path: vault_path(Path::new("beta.md")).unwrap(),
            ancestors: vec![],
            file: crate::paths::file_stamp(&installed),
            carrier_digest: notarium_syntax::content_digest(&head.carrier),
        };
        record_installation(
            &mut worker,
            &confirmed,
            PublishPurpose::Note,
            None,
            Some((PathBuf::from("alpha.md"), old_stamp.clone())),
        );
        // Confirm SQL at beta.md before the user deletes beta.md while alpha.md still sits on disk.
        worker
            .confirm_observation(Some(old.clone()), confirmed, None)
            .await
            .unwrap();
        fs::remove_file(env.root.join("beta.md")).unwrap();

        let placed = worker
            .place_note(
                PathBuf::from("beta.md"),
                &head,
                Vec::new(),
                bytes,
                Some(old),
                None,
                Some((PathBuf::from("alpha.md"), old_stamp)),
            )
            .await
            .unwrap();
        assert!(
            !placed,
            "recovering a confirmed move must not republish a user-deleted destination"
        );
        assert!(!env.root.join("beta.md").exists());
        assert!(!env.root.join("alpha.md").exists());
        assert!(
            worker
                .journal
                .intents_at(Path::new("beta.md"))
                .next()
                .is_none()
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn superseded_confirmed_move_defers_new_revision_instead_of_dropping_it() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let note = env.create("alpha", 175, "# Alpha\n").await;
        let mut worker = env.open_worker().await;
        worker.materialize(&note).await.unwrap();
        let old = worker.known["alpha.md"].clone();
        let old_stamp = worker
            .read_disk(Path::new("alpha.md"))
            .unwrap()
            .unwrap()
            .stamp;

        env.store
            .rename_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 176),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: note.clone(),
                        slug: "beta".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        let r2 = env
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .expect("renamed r2 head");
        let r2_bytes = crate::carrier::materialize(&r2.carrier, r2.class, &note).unwrap();
        fs::write(env.root.join("beta.md"), &r2_bytes).unwrap();
        let installed = worker
            .read_disk(Path::new("beta.md"))
            .unwrap()
            .unwrap()
            .stamp;
        let confirmed = VaultObservation {
            note: note.clone(),
            revision: r2.note.revision.clone(),
            path: vault_path(Path::new("beta.md")).unwrap(),
            ancestors: vec![],
            file: crate::paths::file_stamp(&installed),
            carrier_digest: notarium_syntax::content_digest(&r2.carrier),
        };
        record_installation(
            &mut worker,
            &confirmed,
            PublishPurpose::Note,
            None,
            Some((PathBuf::from("alpha.md"), old_stamp.clone())),
        );
        worker
            .confirm_observation(Some(old.clone()), confirmed, None)
            .await
            .unwrap();
        // Produce a newer canonical revision R3 while the R2 intent is still in the journal.
        env.edit(&note, 177, "# Beta R3\n").await;
        let r3 = env
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .expect("edited r3 head");
        let r3_bytes = crate::carrier::materialize(&r3.carrier, r3.class, &note).unwrap();

        let placed = worker
            .place_note(
                PathBuf::from("beta.md"),
                &r3,
                Vec::new(),
                r3_bytes,
                Some(old),
                None,
                Some((PathBuf::from("alpha.md"), old_stamp)),
            )
            .await
            .unwrap();
        assert!(!placed);
        assert!(
            worker.deferred.contains(&note),
            "superseded confirmed move recovery must defer R3 for follow-up materialization"
        );
        assert!(!env.root.join("alpha.md").exists());
        worker.resume_deferred().await.unwrap();
        assert_eq!(
            fs::read_to_string(env.root.join("beta.md")).unwrap(),
            crate::carrier::materialize(&r3.carrier, r3.class, &note).unwrap()
        );
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recover_publications_clears_empty_staged_move_on_diverged_source() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let note = env.create("alpha", 178, "# Alpha\n").await;
        let mut worker = env.open_worker().await;
        worker.materialize(&note).await.unwrap();
        let old_stamp = worker
            .read_disk(Path::new("alpha.md"))
            .unwrap()
            .unwrap()
            .stamp;

        env.store
            .rename_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 179),
                    preconditions: Preconditions::default(),
                    input: RenameNote {
                        plan: None,
                        note: note.clone(),
                        slug: "beta".into(),
                        title: None,
                    },
                },
            )
            .await
            .unwrap();
        let head = env
            .store
            .read_vault_note(&ctx, &note)
            .await
            .unwrap()
            .expect("renamed head");
        let bytes = crate::carrier::materialize(&head.carrier, head.class, &note).unwrap();
        fs::write(env.root.join("beta.md"), &bytes).unwrap();
        let installed = worker
            .read_disk(Path::new("beta.md"))
            .unwrap()
            .unwrap()
            .stamp;
        let unconfirmed = VaultObservation {
            note: note.clone(),
            revision: head.note.revision.clone(),
            path: vault_path(Path::new("beta.md")).unwrap(),
            ancestors: vec![],
            file: crate::paths::file_stamp(&installed),
            carrier_digest: notarium_syntax::content_digest(&head.carrier),
        };
        record_installation(
            &mut worker,
            &unconfirmed,
            PublishPurpose::Note,
            None,
            Some((PathBuf::from("alpha.md"), old_stamp)),
        );
        // Local edit on alpha.md causes materialize_inner to diverge, while unconfirmed beta.md is deleted.
        fs::write(env.root.join("alpha.md"), "# Local Diverged Edit\n").unwrap();
        fs::remove_file(env.root.join("beta.md")).unwrap();

        worker.recover_publications(&[]).await.unwrap();
        assert!(
            worker
                .journal
                .intents_at(Path::new("beta.md"))
                .next()
                .is_none(),
            "recover_publications must clear an empty unconfirmed staged move even when source diverged"
        );
        assert!(worker.journal.conflicts().is_empty());
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_canonical_folder_rename_releases_waiting_for_path() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let space_rec = env.store.read_space(&env.scope.space_id).await.unwrap();
        let blocking_dir = FolderId::from_bytes([0xF5; 16]);
        env.store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: env.scope.clone(),
                active_epoch: space_rec.active_epoch,
                folder_id: blocking_dir.clone(),
                parent: Some(space_rec.root_folder_id.clone()),
                slug: "manual.md".into(),
                display_name: "manual.md".into(),
                is_project: false,
                project_slug: None,
                actor: test_principal(),
                timestamp: None,
            })
            .await
            .unwrap();

        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());

        // Local file `manual.md` hits PathConflict against empty canonical folder
        // `manual.md` and parks in `waiting_for_path["manual.md"]`.
        worker.watcher.take();
        fs::write(env.root.join("manual.md"), "# Manual\n").unwrap();
        let created = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        worker.process_dirty(created).await.unwrap();
        assert!(
            worker
                .waiting_for_path
                .get("manual.md")
                .is_some_and(|w| w.arrivals.contains(Path::new("manual.md"))),
            "blocked manual.md import must park in waiting_for_path"
        );
        assert_eq!(
            worker
                .journal
                .conflicts()
                .get("manual.md")
                .map(|c| c.reason),
            Some(ConflictReason::NameCollision)
        );

        // Renaming the empty canonical folder `manual.md` -> `guide` emits a
        // folder change with `physical_path_changed` and zero child notes.
        env.store
            .rename_folder(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 250),
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::RenameFolder {
                        folder: blocking_dir,
                        name: "guide".into(),
                    },
                },
            )
            .await
            .unwrap();
        assert!(worker.read_changes().await.unwrap());
        assert!(
            worker.retry_paths.contains(Path::new("manual.md")),
            "physical_path_changed on empty folder must wake parked waiting_for_path arrivals"
        );

        // Processing with NO new disk watcher events imports `manual.md` and
        // clears the stale NameCollision diagnostic.
        worker.process_dirty(Dirty::default()).await.unwrap();
        assert!(worker.journal.conflicts().is_empty());
        assert!(worker.known.contains_key("manual.md"));
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seed_wakes_waiting_for_path_after_concurrent_empty_folder_rename() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let space_rec = env.store.read_space(&env.scope.space_id).await.unwrap();
        let blocking_dir = FolderId::from_bytes([0xF6; 16]);
        env.store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: env.scope.clone(),
                active_epoch: space_rec.active_epoch,
                folder_id: blocking_dir.clone(),
                parent: Some(space_rec.root_folder_id.clone()),
                slug: "manual.md".into(),
                display_name: "manual.md".into(),
                is_project: false,
                project_slug: None,
                actor: test_principal(),
                timestamp: None,
            })
            .await
            .unwrap();

        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());

        // Simulate `reconcile_disk` parking `manual.md` in `waiting_for_path`
        // against empty canonical folder `manual.md`.
        worker.watcher.take();
        fs::write(env.root.join("manual.md"), "# Seed Race Manual\n").unwrap();
        let created = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        worker.process_dirty(created).await.unwrap();
        assert!(
            worker
                .waiting_for_path
                .get("manual.md")
                .is_some_and(|w| w.arrivals.contains(Path::new("manual.md"))),
            "blocked manual.md import must park in waiting_for_path before seed()"
        );

        // Concurrent empty-folder rename happens BEFORE `seed()` snapshots
        // `vault_head()`, so `seed()` advances the cursor directly to `cutoff`
        // and `read_changes()` sees `cursor == head` with zero pages.
        env.store
            .rename_folder(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 251),
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::RenameFolder {
                        folder: blocking_dir,
                        name: "guide".into(),
                    },
                },
            )
            .await
            .unwrap();
        assert!(worker.seed().await.unwrap());
        assert!(
            worker.retry_paths.contains(Path::new("manual.md")),
            "seed() advancing cursor past an empty-folder rename must wake waiting_for_path"
        );

        // Next dirty pass with NO new FS events imports `manual.md` cleanly.
        worker.process_dirty(Dirty::default()).await.unwrap();
        assert!(worker.journal.conflicts().is_empty());
        assert!(worker.known.contains_key("manual.md"));
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seed_clears_resolved_folders_after_parent_folder_rename() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let space_rec = env.store.read_space(&env.scope.space_id).await.unwrap();
        let parent_dir = FolderId::from_bytes([0xF7; 16]);
        let blocking_child = FolderId::from_bytes([0xF8; 16]);
        env.store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: env.scope.clone(),
                active_epoch: space_rec.active_epoch,
                folder_id: parent_dir.clone(),
                parent: Some(space_rec.root_folder_id.clone()),
                slug: "a".into(),
                display_name: "a".into(),
                is_project: false,
                project_slug: None,
                actor: test_principal(),
                timestamp: None,
            })
            .await
            .unwrap();
        env.store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: env.scope.clone(),
                active_epoch: space_rec.active_epoch,
                folder_id: blocking_child,
                parent: Some(parent_dir.clone()),
                slug: "manual.md".into(),
                display_name: "manual.md".into(),
                is_project: false,
                project_slug: None,
                actor: test_principal(),
                timestamp: None,
            })
            .await
            .unwrap();

        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());

        // Local file `a/manual.md` caches folder `a` in `resolved_folders`, hits
        // `PathConflict` against empty canonical folder `a/manual.md`, and parks
        // in `waiting_for_path`.
        worker.watcher.take();
        fs::create_dir_all(env.root.join("a")).unwrap();
        fs::write(env.root.join("a/manual.md"), "# Nested Manual\n").unwrap();
        let created = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        worker.process_dirty(created).await.unwrap();
        assert!(
            worker.resolved_folders.values().any(|id| id == &parent_dir),
            "reconcile/process_dirty must have cached parent folder `a` in resolved_folders"
        );
        assert!(
            worker
                .waiting_for_path
                .get("a/manual.md")
                .is_some_and(|w| w.arrivals.contains(Path::new("a/manual.md"))),
            "blocked a/manual.md import must park in waiting_for_path"
        );

        // Concurrent writer renames parent canonical folder `a` -> `b` before
        // `seed()` snapshots `vault_head()`, freeing path `a/manual.md` while
        // invalidating the cached folder ID for `a`.
        env.store
            .rename_folder(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 252),
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::RenameFolder {
                        folder: parent_dir,
                        name: "b".into(),
                    },
                },
            )
            .await
            .unwrap();

        assert!(worker.seed().await.unwrap());
        assert!(
            worker.resolved_folders.is_empty(),
            "seed() waking waiting_for_path must clear stale resolved_folders cache"
        );
        assert!(
            worker.retry_paths.contains(Path::new("a/manual.md")),
            "seed() must wake parked nested a/manual.md arrival"
        );

        // Immediate retry (matching `reconcile_all` tail with NO sync_step cache
        // reset and NO new FS events) must import `a/manual.md` without stale
        // parent-folder CursorStale -> NameCollision.
        worker.process_dirty(Dirty::default()).await.unwrap();
        assert!(
            worker.journal.conflicts().is_empty(),
            "unexpected conflicts after parent rename wakeup: {:?}",
            worker.journal.conflicts()
        );
        assert!(worker.known.contains_key("a/manual.md"));
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finish_reconcile_pass2_clears_resolved_folders_after_parent_folder_rename() {
        let env = TestEnv::open().await;
        let ctx = test_context(&env.scope);
        let space_rec = env.store.read_space(&env.scope.space_id).await.unwrap();
        let parent_dir = FolderId::from_bytes([0xF9; 16]);
        let blocking_child = FolderId::from_bytes([0xFA; 16]);
        let note_id = NoteId::from_bytes([0xFB; 16]);
        env.store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: env.scope.clone(),
                active_epoch: space_rec.active_epoch,
                folder_id: parent_dir.clone(),
                parent: Some(space_rec.root_folder_id.clone()),
                slug: "a".into(),
                display_name: "a".into(),
                is_project: false,
                project_slug: None,
                actor: test_principal(),
                timestamp: None,
            })
            .await
            .unwrap();
        env.store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: env.scope.clone(),
                active_epoch: space_rec.active_epoch,
                folder_id: blocking_child,
                parent: Some(parent_dir.clone()),
                slug: "manual.md".into(),
                display_name: "manual.md".into(),
                is_project: false,
                project_slug: None,
                actor: test_principal(),
                timestamp: None,
            })
            .await
            .unwrap();
        env.store
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 253),
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::CreateNote {
                        note: note_id.clone(),
                        parent: None,
                        slug: "old".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Published Note\n\nBody.\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();

        let mut worker = env.open_worker().await;
        let mut dirty = Dirty::default();
        assert!(worker.reconcile_all(&mut dirty).await.unwrap());
        assert!(env.root.join("old.md").exists());

        // Move published `old.md` locally to `a/manual.md` while empty canonical
        // folder `a/manual.md` blocks the move during reconcile pass 1.
        worker.watcher.take();
        fs::create_dir_all(env.root.join("a")).unwrap();
        fs::rename(env.root.join("old.md"), env.root.join("a/manual.md")).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        worker.watcher.take();
        let pass1_disk = worker.enumerate_disk(Path::new(""), true).unwrap();
        let mut pass1_paths: HashSet<PathBuf> = pass1_disk.keys().cloned().collect();
        pass1_paths.insert(PathBuf::from("old.md"));
        worker.unresolved_moves = disk::MoveIndex::default();
        worker
            .reconcile_disk(
                pass1_paths,
                vec![(PathBuf::from("old.md"), PathBuf::from("a/manual.md"))],
                false,
            )
            .await
            .unwrap();
        assert!(
            worker.unresolved_moves.get(&note_id).is_some(),
            "pass 1 must retain unresolved move claim for old.md -> a/manual.md"
        );
        assert!(
            worker.resolved_folders.values().any(|id| id == &parent_dir),
            "pass 1 must cache parent folder `a` in resolved_folders"
        );
        assert!(
            worker
                .waiting_for_path
                .get("a/manual.md")
                .is_some_and(|w| w.arrivals.contains(Path::new("a/manual.md"))),
            "pass 1 must park blocked move target a/manual.md in waiting_for_path"
        );

        // Concurrent writer renames canonical `a` -> `b` before pass 2, and a
        // local save event arrives on `a/manual.md` before `finish_reconcile_pass2`.
        env.store
            .rename_folder(
                ctx.clone(),
                Mutation {
                    identity: test_identity(&env.scope, 254),
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::RenameFolder {
                        folder: parent_dir,
                        name: "b".into(),
                    },
                },
            )
            .await
            .unwrap();
        worker.watcher.take();
        fs::write(env.root.join("a/manual.md"), "# Published Note\n\nBody.\n").unwrap();
        // Wait until the watcher observes the local save event on `a/manual.md`,
        // then feed it through `finish_reconcile_pass2` so `include_move_claims`
        // releases the parked move waiter and retries the move with cleared
        // `resolved_folders`.
        let save_dirty = tokio::time::timeout(Duration::from_secs(3), worker.watcher.next())
            .await
            .unwrap();
        assert!(
            save_dirty
                .paths
                .iter()
                .any(|p| p == Path::new("a/manual.md")),
            "watcher must observe save event on a/manual.md"
        );
        worker.retry_paths.extend(save_dirty.paths);
        let mut pass2_dirty = Dirty::default();
        assert!(
            worker
                .finish_reconcile_pass2(&pass1_disk, &[], &mut pass2_dirty)
                .await
                .unwrap()
        );
        assert!(
            worker.journal.conflicts().is_empty(),
            "finish_reconcile_pass2 must not fail with CanonicalDiverged on stale resolved_folders: {:?}",
            worker.journal.conflicts()
        );
        let moved = worker
            .known
            .get("a/manual.md")
            .expect("a/manual.md must be committed as known after pass 2");
        assert_eq!(moved.note, note_id);
        drop(worker);
        env.runtime.shutdown().await.unwrap();
    }
}
