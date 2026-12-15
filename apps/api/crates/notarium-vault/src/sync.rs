//! One worker serializes filesystem admission, durable publication, and
//! acknowledgement for the selected Desktop vault.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use notarium_canonical::{
    CanonicalStore,
    vault::{VaultBinding, VaultHandoff, VaultObservation},
};
use notarium_core::{
    DomainError,
    error::{CommitEffect, PortError, RetryAdvice, ValidationReason},
    ids::{ContentDigest, NoteId, SpaceSeq},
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
    filesystem::{GitBusy, ValidatedRoots, VaultDir, random_digest, validate_relative_path},
    journal::{
        ArchivedCapture, ConflictReason, DiskConflict, Intent, Journal, MAX_ENTRY_BYTES,
        PendingMove, read_record, write_record,
    },
    materials::{MaterialError, ReservedMaterials},
    paths::{PathUse, file_identity, path_use, vault_path},
    watch::{Coverage, Dirty, VaultWatch},
};

mod changes;
mod conversion;
mod disk;
mod publish;

pub(crate) use conversion::PendingMint;

const PAGE: u16 = 64;
const POLL: Duration = Duration::from_millis(250);
const SELECTION: &str = "vault-selection.json";

/// Readable by the host after validating the private root, before reopening
/// the selected vault. Opening it still revalidates both root capabilities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedVault {
    pub scope: HistoryScope,
    pub root: PathBuf,
    pub root_identity: ContentDigest,
}

pub fn saved_vault(roots: &ValidatedRoots) -> Result<Option<SavedVault>, VaultError> {
    roots.verify_current()?;
    match read_record(roots.private_dir(), SELECTION, MAX_ENTRY_BYTES) {
        Ok(selection) => Ok(Some(selection)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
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
    #[error("reserved vault material: {0}")]
    Materials(#[from] MaterialError),
    #[error("vault worker could not be joined")]
    Join,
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VaultWork {
    /// Inventory walks only. Exclusive publication checks current siblings
    /// separately to catch case and Unicode aliases created since staging.
    pub enumerated_directories: u64,
    pub path_checks: u64,
    pub hashed_files: u64,
    pub parsed_carriers: u64,
    pub folder_attempts: u64,
    /// Handoff rows loaded by the regular worker poll.
    pub polled_handoffs: u64,
}

#[derive(Clone, Debug)]
pub struct VaultStatus {
    pub phase: SyncPhase,
    pub cursor: SpaceSeq,
    pub conflicts: Vec<DiskConflict>,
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
}

impl VaultSupervisor {
    /// Start after the canonical store and private data root have opened.
    /// The watcher is installed by the worker before it takes its first cut.
    pub fn start(
        roots: Arc<ValidatedRoots>,
        store: CanonicalStore,
        mut config: VaultConfig,
    ) -> Result<Self, VaultError> {
        roots.verify_current()?;
        config.owned_abilities.sort_unstable();
        config.owned_abilities.dedup();
        if roots.vault().is_none() {
            return Err(VaultError::NoVault);
        }
        let stopping = Cancellation::default();
        let cancellation = stopping.clone();
        let (controls, rx) = mpsc::channel(8);
        let (status_tx, status) = watch::channel(VaultStatus {
            phase: SyncPhase::Starting,
            cursor: SpaceSeq::ZERO,
            conflicts: Vec::new(),
            work: VaultWork::default(),
            failure: None,
        });
        // A slow mounted filesystem must not block the server's async workers.
        let handle = Handle::current();
        let worker = tokio::task::spawn_blocking(move || {
            let result = handle.block_on(async {
                let mut sync =
                    Worker::open(&roots, store, config, cancellation, status_tx.clone()).await?;
                sync.run(rx).await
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
        Ok(Self {
            stopping,
            controls,
            status,
            worker,
        })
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
    publication: Option<NoteId>,
    arrivals: HashSet<PathBuf>,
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
    unresolved_moves: HashMap<NoteId, disk::MoveClaims>,
    pending: Vec<Intent>,
    captures: HashMap<ContentDigest, ArchivedCapture>,
    prior_displacements: HashSet<crate::filesystem::FileIdentity>,
    conflicts: BTreeMap<String, DiskConflict>,
    unpublished_names: HashMap<NoteId, DiskConflict>,
    deferred: HashSet<NoteId>,
    waiting_for_path: HashMap<String, PathWaiters>,
    check_renames: bool,
    purge_paths: HashSet<String>,
    deferred_disk: HashMap<NoteId, PathBuf>,
    pending_moves: HashMap<NoteId, PendingMove>,
    conversion_sources: HashMap<NoteId, PathBuf>,
    attempted_handoffs: BTreeMap<PathBuf, SpaceSeq>,
    handoffs_through: Option<SpaceSeq>,
    handoff_index: disk::HandoffIndex,
    work: VaultWork,
    inventory_incomplete: bool,
}

impl<'a> Worker<'a> {
    async fn open(
        roots: &'a ValidatedRoots,
        store: CanonicalStore,
        config: VaultConfig,
        stopping: Cancellation,
        status: watch::Sender<VaultStatus>,
    ) -> Result<Self, VaultError> {
        let vault = roots.vault().ok_or(VaultError::NoVault)?;
        let watcher = VaultWatch::open(vault.path_for_watcher())?;
        roots.verify_current()?;
        let root_identity = file_identity(&vault.root_identity());
        let existing = store.vault_binding(&config.context).await?;
        let binding = match existing {
            Some(ref binding)
                if binding.root_identity == root_identity
                    && &binding.scope == config.context.scope() =>
            {
                binding.clone()
            }
            Some(_) if !config.replace_binding => return Err(VaultError::BindingChanged),
            previous => {
                store
                    .bind_vault(
                        config.context.clone(),
                        root_identity,
                        random_digest()?,
                        previous.map(|binding| binding.generation),
                    )
                    .await?
            }
        };
        let journal = Journal::open(roots.private_dir(), &binding)?;
        let selection = SavedVault {
            scope: binding.scope.clone(),
            root: vault.path_for_watcher().to_owned(),
            root_identity,
        };
        if saved_vault(roots)?.as_ref() != Some(&selection) {
            write_record(roots.private_dir(), SELECTION, &selection, MAX_ENTRY_BYTES)?;
        }
        let reserved = ReservedMaterials::open(roots.private_dir(), &binding)?;
        let known = HashMap::new();
        let pending = journal.intents()?;
        let pending_moves = journal
            .pending_moves()?
            .into_iter()
            .map(|record| (record.note.clone(), record))
            .collect();
        let mut prior_displacements = HashSet::new();
        for (identity, owner) in journal.prior_displacements(roots.private_dir())? {
            if let Some(note) = owner
                && !store
                    .vault_is_purge_fenced(&config.context, &binding, &note)
                    .await?
            {
                continue;
            }
            prior_displacements.insert(identity);
        }
        let captures = journal
            .captures()?
            .into_iter()
            .map(|capture| (capture.operation, capture))
            .collect();
        let conflicts = journal
            .conflicts()?
            .into_iter()
            .map(|issue| (issue.key().to_owned(), issue))
            .collect();
        Ok(Self {
            roots,
            vault,
            watcher,
            config,
            store,
            binding,
            journal,
            reserved,
            stopping,
            status,
            known,
            retry_paths: HashSet::new(),
            unresolved_moves: HashMap::new(),
            pending,
            captures,
            prior_displacements,
            conflicts,
            unpublished_names: HashMap::new(),
            // Startup always seeds canonical heads and rechecks live room pins.
            deferred: HashSet::new(),
            waiting_for_path: HashMap::new(),
            check_renames: false,
            purge_paths: HashSet::new(),
            deferred_disk: HashMap::new(),
            pending_moves,
            conversion_sources: HashMap::new(),
            attempted_handoffs: BTreeMap::new(),
            handoffs_through: None,
            handoff_index: disk::HandoffIndex::default(),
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

    fn reported(&self, phase: SyncPhase) -> bool {
        let last = self.status.borrow();
        last.phase == phase && last.work == self.work && last.cursor == self.binding.cursor
    }

    fn report(&self, phase: SyncPhase) {
        let mut conflicts = self.conflicts.values().cloned().collect::<Vec<_>>();
        conflicts.extend(
            self.unpublished_names
                .values()
                .filter(|issue| !self.conflicts.contains_key(&issue.path))
                .cloned(),
        );
        conflicts.extend(self.captures.values().map(|capture| DiskConflict {
            path: capture.target.to_string_lossy().into_owned(),
            reason: ConflictReason::CaptureUnverified,
            preserved_path: (!capture.unlocated).then(|| capture.retained_at.clone()),
        }));
        conflicts.extend(self.reserved.conflicts().map(|issue| DiskConflict {
            path: issue.path.to_string_lossy().into_owned(),
            reason: ConflictReason::ReservedMaterial,
            preserved_path: issue.preserved_path.clone(),
        }));
        conflicts.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        self.status.send_replace(VaultStatus {
            phase,
            cursor: self.binding.cursor,
            conflicts,
            work: self.work.clone(),
            failure: None,
        });
    }

    fn conflict(
        &mut self,
        path: &Path,
        reason: ConflictReason,
        preserved_path: Option<PathBuf>,
    ) -> Result<(), VaultError> {
        let path = path.to_string_lossy().into_owned();
        // An inventory can also classify this path as quarantined. Keep
        // the actionable location until publication resolves the dispute.
        if preserved_path.is_none()
            && self.conflicts.get(&path).is_some_and(|prior| {
                prior.reason == ConflictReason::ChangedWhilePublishing
                    && prior.preserved_path.is_some()
            })
        {
            return Ok(());
        }
        let issue = DiskConflict {
            path,
            reason,
            preserved_path,
        };
        if self.conflicts.get(issue.key()) != Some(&issue) {
            self.journal.conflict(&issue)?;
            self.conflicts.insert(issue.key().to_owned(), issue);
        }
        Ok(())
    }

    fn release_waiters(&mut self, key: &str) -> Option<NoteId> {
        let waiting = self.waiting_for_path.remove(key)?;
        self.retry_paths.extend(waiting.arrivals);
        waiting.publication
    }

    fn release_binding(&mut self, key: &str) {
        self.known.remove(key);
        if let Some(note) = self.release_waiters(key) {
            self.deferred.insert(note);
        }
    }

    fn clear_conflict(&mut self, path: &Path) -> Result<(), VaultError> {
        let name = path.to_string_lossy();
        let resolved = self.conflicts.remove(name.as_ref()).is_some();
        if !self.waiting_for_path.is_empty()
            && let Ok(portable) = vault_path(path)
        {
            if let Some(note) = self.release_waiters(&portable.key) {
                self.deferred.insert(note);
            }
            // A blocked arrival can be removed or moved before its parent
            // name becomes available. Do not retain historical paths.
            if resolved {
                for (end, _) in portable.key.match_indices('/') {
                    let key = format!("{}.md", &portable.key[..end]);
                    if let Some(waiting) = self.waiting_for_path.get_mut(&key)
                        && waiting.arrivals.remove(path)
                        && waiting.arrivals.is_empty()
                        && waiting.publication.is_none()
                    {
                        self.waiting_for_path.remove(&key);
                    }
                }
            }
        }
        if resolved {
            self.journal.clear_conflict(name.as_ref())?;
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
                Err(
                    VaultError::Filesystem(error) | VaultError::Materials(MaterialError::Io(error)),
                ) if error.get_ref().is_some_and(|cause| cause.is::<GitBusy>()) => {
                    // A checkout started during this pass. Replay the durable
                    // intent and rebuild the interrupted cut after it ends.
                    reconcile = true;
                    self.report(SyncPhase::WaitingForGit);
                }
                Err(
                    VaultError::Canonical(error)
                    | VaultError::Materials(MaterialError::Canonical(error)),
                ) if retry_reconciliation(&error) => {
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
    fn needs_inventory(&self, dirty: &mut Dirty) -> bool {
        if dirty.rescan || dirty.paths.is_empty() {
            return dirty.rescan;
        }
        // An editor can atomically replace an unrelated file whose name
        // is not portable. Only a confirmed regular file can be skipped.
        // A directory or an unaccounted name might conceal a moved note.
        dirty.paths.retain(|path| {
            if path_use(path) == PathUse::Notes && validate_relative_path(path).is_err() {
                #[cfg(unix)]
                if !self.inventory_incomplete
                    && !crate::paths::is_note(path)
                    && self.vault.is_regular_entry(path)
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
        let touched = |path: &Path| path.ancestors().any(|p| dirty.paths.contains(p));
        self.conflicts.values().any(|issue| {
            (self.inventory_incomplete || issue.reason == ConflictReason::ClaimedPurgedIdentity)
                && touched(Path::new(&issue.path))
        }) || (self.inventory_incomplete
            && self
                .captures
                .values()
                .any(|capture| touched(&capture.target) || touched(&capture.slot)))
    }

    async fn sync_step(&mut self, dirty: &mut Dirty, reconcile: bool) -> Result<bool, VaultError> {
        if self.git_busy() {
            if !self.reported(SyncPhase::WaitingForGit) {
                self.report(SyncPhase::WaitingForGit);
            }
            return Ok(reconcile);
        }
        // An installation of the native watch needs its own inventory cut.
        let needs_seed = reconcile || self.needs_inventory(dirty);
        let coverage = self
            .watcher
            .restore_native(self.inventory_incomplete && needs_seed)?;
        let restored = matches!(coverage, Coverage::Restored);
        if matches!(coverage, Coverage::Poll) && !needs_seed {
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
                .extend(self.pending.iter().map(|plan| plan.target.clone()));
            dirty.paths.extend(
                self.known
                    .values()
                    .map(|old| PathBuf::from(&old.path.relative)),
            );
        }
        // Sample before loading handoffs. A later feed read can acknowledge
        // a purge that was not visible to that query. Its head must still
        // trigger a poll, even if the cursor has already caught up.
        let ctx = &self.config.context;
        let head = self.store.vault_head(ctx).await?;
        // A directory notification covers its descendants. PathBuf ordering
        // groups them together, so a single lower bound finds the first.
        let touched = dirty.paths.iter().any(|path| {
            self.attempted_handoffs
                .range::<PathBuf, _>(path..)
                .next()
                .is_some_and(|(target, _)| target.starts_with(path))
        });
        let refresh = needs_seed
            || restored
            || touched
            || match self.handoffs_through {
                None => true,
                Some(after) if after != head => {
                    self.store
                        .vault_purged_since(ctx, &self.binding, after)
                        .await?
                }
                Some(_) => self.store.vault_binding(ctx).await?.as_ref() != Some(&self.binding),
            };
        let mut handoffs = if refresh {
            let rows = self.store.vault_handoffs(ctx, &self.binding).await?;
            self.work.polled_handoffs += rows.len() as u64;
            rows
        } else {
            Vec::new()
        };
        self.handoffs_through = Some(head);
        let pending_purge = handoffs.iter().any(|handoff| handoff.new_note.is_none());
        let settled = if needs_seed || restored || (pending_purge && !self.inventory_incomplete) {
            self.report(SyncPhase::Reconciling);
            self.reconcile_all(handoffs, dirty).await?
        } else {
            if refresh {
                if self.apply_handoffs(&handoffs, Some(dirty)).await? {
                    handoffs = self
                        .store
                        .vault_handoffs(&self.config.context, &self.binding)
                        .await?;
                }
                self.handoff_index = disk::index_handoffs(&handoffs);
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
            let settled = idle || self.read_changes().await?;
            let resumed = self.resume_deferred().await?;
            // Polling a held pin alone does not change the snapshot. Avoid
            // walking every reserved material and copying all conflicts.
            if idle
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

    async fn reconcile_all(
        &mut self,
        mut handoffs: Vec<VaultHandoff>,
        dirty: &mut Dirty,
    ) -> Result<bool, VaultError> {
        // A lost writer reply may have moved or removed a binding in SQL.
        self.known.clear();
        self.waiting_for_path.clear();
        let loss = self.watcher.loss();
        // A polling backend can miss brief namespace transitions between samples.
        self.inventory_incomplete = self.watcher.is_polling();
        // The worker may already have drained pairs while waiting for Git.
        // Keep them in order across inventory retries until disk admission.
        dirty.merge(self.watcher.take());
        dirty.paths.clear();
        dirty.rescan = false;
        self.recover_captures(None)?;
        self.recover_preparations(&handoffs).await?;
        handoffs = self
            .store
            .vault_handoffs(&self.config.context, &self.binding)
            .await?;
        self.recover_publications(&handoffs).await?;
        self.clear_missing_copies(None)?;
        self.reserved.recover(self.vault)?;
        self.apply_handoffs(&handoffs, None).await?;
        handoffs = self
            .store
            .vault_handoffs(&self.config.context, &self.binding)
            .await?;
        self.handoff_index = disk::index_handoffs(&handoffs);
        let mut paths = self.inventory(Path::new(""))?;
        self.add_previous_paths(&mut paths, None).await?;
        dirty.merge(self.watcher.take());
        if self.needs_inventory(dirty) || self.watcher.loss() != loss || self.git_busy() {
            return Ok(false);
        }
        paths.extend(self.expand(std::mem::take(&mut dirty.paths)).await?);
        let renames = std::mem::take(dirty).renames;
        // A fresh inventory reconstructs the claimants from the disk and
        // the original bindings, which stay intact until a move commits.
        self.unresolved_moves.clear();
        self.reconcile_disk(paths, renames, false).await?;
        if self.watcher.loss() != loss || self.git_busy() {
            return Ok(false);
        }
        // Complete removal classification on a stable cut. Retain rename
        // pairs and process any arrivals from the inventory/import interval
        // before allowing the old paths to be classified as deletions.
        let mut tail = self.watcher.take();
        if self.needs_inventory(&mut tail) {
            *dirty = tail;
            return Ok(false);
        }
        self.include_move_claims(&mut tail.paths);
        self.add_previous_paths(&mut tail.paths, None).await?;
        let tail_paths = self.expand(tail.paths).await?;
        self.reconcile_disk(tail_paths, tail.renames, true).await?;
        if !self.seed().await? {
            return Ok(false);
        }
        self.resume_deferred().await?;
        let mut unsettled = self.watcher.take();
        if self.watcher.loss() != loss || self.git_busy() || self.needs_inventory(&mut unsettled) {
            *dirty = unsettled;
            return Ok(false);
        }
        if !unsettled.is_empty() {
            self.process_dirty(unsettled).await?;
            if self.watcher.loss() != loss || self.git_busy() {
                return Ok(false);
            }
        }
        // Ordinary purge work is only retired after the stable full cut.
        if self.inventory_incomplete {
            return Ok(true);
        }
        let mut released = Vec::new();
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
                    self.handoffs_through = None;
                    self.purge_paths.remove(&key);
                    if let Some(note) = self.release_waiters(&key) {
                        released.push(note);
                    }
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
}

fn retry_reconciliation(error: &PortError) -> bool {
    match error {
        PortError::DeadlineExceeded(failure) if failure.effect() == CommitEffect::NotCommitted => {
            true
        }
        PortError::DeadlineExceeded(failure) | PortError::Unavailable(failure) => {
            failure.retry() != RetryAdvice::Never
        }
        _ => false,
    }
}
