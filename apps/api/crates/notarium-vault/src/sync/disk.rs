use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use cap_std::fs::Dir;
use notarium_canonical::vault::{VaultHandoff, VaultImport, VaultObservation, VaultPath};
use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{CommandKey, ContentDigest, FolderId, NoteId, RevisionId},
    ports::{
        Committed, CreateNote, DeleteDisposition, DeleteNote, ExternalObservation,
        ExternalObservationResult, MoveNote, Mutation, NoteRevision, ObservedContent,
        Preconditions, RenameFolder,
    },
    receipt::CommandIdentity,
};

use super::{PAGE, VaultError, Worker};
use crate::{
    carrier::{self, NoteCarrier},
    filesystem::{
        EntryFingerprint, EntryKind, FileStamp, ObservedFile, SiblingInventory, path_error,
    },
    journal::{Action, ConflictReason, PendingMove, PublishPurpose},
    paths::{
        PathUse, digest, file_identity, file_stamp, is_note, note_path, path_use, same_file,
        vault_path, watcher_key, watcher_use,
    },
    publication::MAX_NOTE_BYTES,
    watch::Dirty,
};

const MAX_BATCH_BYTES: u64 = 8 * 1024 * 1024;
const MAX_IMPORT_REPLAY_CHAIN: usize = 64;

// A stable disk pass can cover thousands of retired notes. Collapse
// repeated evidence (including identical bodies) to one bounded lookup.
#[derive(Eq, Hash, PartialEq)]
enum Witness {
    Path(String),
    Identity(ContentDigest),
    Digest(ContentDigest),
    Note(NoteId),
}

#[derive(Default)]
pub(super) struct Claims {
    pub first: Option<Arc<VaultHandoff>>,
    pub ambiguous: bool,
    pub purge: bool,
}

impl Claims {
    fn include(&mut self, other: &Self) {
        self.purge |= other.purge;
        self.ambiguous |= other.ambiguous;
        if let Some(item) = &other.first {
            self.ambiguous |=
                self.first.get_or_insert_with(|| item.clone()).old_note != item.old_note;
        }
    }
}

#[derive(Default)]
pub(super) struct HandoffIndex {
    witnesses: HashMap<Witness, Claims>,
    has_purge: bool,
}

impl HandoffIndex {
    pub(super) fn is_empty(&self) -> bool {
        self.witnesses.is_empty()
    }

    pub(super) fn has_note(&self, note: &NoteId) -> bool {
        self.witnesses.contains_key(&Witness::Note(note.clone()))
    }

    pub(super) fn has_purge(&self) -> bool {
        self.has_purge
    }

    fn get(&self, key: &Witness) -> Option<&Claims> {
        self.witnesses.get(key)
    }
}

pub(super) fn index_handoffs(handoffs: &[VaultHandoff]) -> HandoffIndex {
    let mut witnesses = HashMap::new();
    let mut has_purge = false;
    for handoff in handoffs {
        let old = &handoff.observation;
        let purge = handoff.new_note.is_none();
        has_purge |= purge;
        let claims = Claims {
            first: Some(Arc::new(handoff.clone())),
            ambiguous: false,
            purge,
        };
        for key in [
            Witness::Path(old.path.key.clone()),
            Witness::Identity(old.file.identity),
            Witness::Digest(old.file.digest),
            Witness::Note(handoff.old_note.clone()),
        ] {
            witnesses
                .entry(key)
                .or_insert_with(Claims::default)
                .include(&claims);
        }
    }
    HandoffIndex {
        witnesses,
        has_purge,
    }
}

/// An event on either end of a move wakes the complete group. Only the
/// destination end blocks publication by another note.
#[derive(Default)]
pub(super) struct MoveIndex {
    by_note: HashMap<NoteId, MoveClaims>,
    participants: BTreeMap<PathBuf, BTreeSet<NoteId>>,
}

impl MoveIndex {
    pub(super) fn get(&self, note: &NoteId) -> Option<&MoveClaims> {
        self.by_note.get(note)
    }

    pub(super) fn contains_key(&self, note: &NoteId) -> bool {
        self.by_note.contains_key(note)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.by_note.is_empty()
    }

    pub(super) fn foreign_target(&self, path: &Path, note: &NoteId) -> bool {
        let key = watcher_key(path);
        self.participants.get(&key).is_some_and(|notes| {
            notes
                .iter()
                .any(|other| other != note && self.by_note[other].target_keys.contains(&key))
        })
    }

    fn first_under(&self, prefix: &Path) -> Option<NoteId> {
        let (key, notes) = self.participants.range(prefix.to_owned()..).next()?;
        if key.starts_with(prefix) {
            notes.first().cloned()
        } else {
            None
        }
    }

    pub(super) fn remove(&mut self, note: &NoteId) -> Option<MoveClaims> {
        let claims = self.by_note.remove(note)?;
        let previous = watcher_key(&claims.previous);
        for key in std::iter::once(&previous).chain(&claims.target_keys) {
            if let Some(notes) = self.participants.get_mut(key) {
                notes.remove(note);
                if notes.is_empty() {
                    self.participants.remove(key);
                }
            }
        }
        Some(claims)
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&NoteId, &MoveClaims) -> bool) {
        let stale: Vec<_> = self
            .by_note
            .iter()
            .filter(|(id, group)| !keep(id, group))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.remove(&id);
        }
    }

    fn claim(
        &mut self,
        old: &VaultObservation,
        relative: &Path,
        readable: bool,
        confirmed_physical: bool,
    ) {
        let claims = self.by_note.entry(old.note.clone()).or_insert_with(|| {
            let previous = PathBuf::from(&old.path.relative);
            self.participants
                .entry(watcher_key(&previous))
                .or_default()
                .insert(old.note.clone());
            MoveClaims {
                previous,
                identity: old.file.identity,
                targets: HashSet::new(),
                target_keys: HashSet::new(),
                readable_targets: HashSet::new(),
                confirmed_physical: HashSet::new(),
            }
        });
        let key = watcher_key(relative);
        if claims.target_keys.insert(key.clone()) {
            self.participants
                .entry(key)
                .or_default()
                .insert(old.note.clone());
        }
        claims.targets.insert(relative.to_owned());
        if readable {
            claims.readable_targets.insert(relative.to_owned());
        }
        if confirmed_physical {
            claims.confirmed_physical.insert(relative.to_owned());
        }
    }
}

pub(super) struct MoveClaims {
    pub(super) previous: PathBuf,
    pub(super) identity: ContentDigest,
    targets: HashSet<PathBuf>,
    target_keys: HashSet<PathBuf>,
    readable_targets: HashSet<PathBuf>,
    confirmed_physical: HashSet<PathBuf>,
}

impl MoveClaims {
    pub(super) fn targets(&self) -> impl Iterator<Item = &PathBuf> {
        self.targets.iter()
    }

    pub(super) fn into_targets(self) -> HashSet<PathBuf> {
        self.targets
    }

    fn is_unique_for(&self, path: &Path) -> bool {
        self.targets.len() == 1
            || (self.readable_targets.len() == 1
                && self.confirmed_physical.len() == 1
                && self.confirmed_physical.contains(path))
    }
}

#[derive(Debug)]
struct DeferredResume {
    key: String,
    relative: PathBuf,
    note: NoteId,
    clear_quarantine: bool,
}

struct Candidate {
    relative: PathBuf,
    path: VaultPath,
    stamp: FileStamp,
    carrier: NoteCarrier,
    displaced_owners: BTreeSet<NoteId>,
    binding: Option<VaultObservation>,
    source: Option<VaultObservation>,
    clear_quarantine: bool,
}

type SiblingCache = HashMap<PathBuf, (EntryFingerprint, SiblingInventory)>;

enum SourceName {
    Present,
    Missing,
    Unavailable,
}

struct Edit {
    base_bytes: u64,
    relative: PathBuf,
    old: VaultObservation,
    stamp: FileStamp,
    claimed: Option<NoteId>,
    observed_digest: ContentDigest,
    matches_projection: bool,
    clear_quarantine: bool,
}

enum Write {
    Observe(Box<(Edit, Mutation<ExternalObservation>)>),
    Import(Box<(Candidate, Mutation<VaultImport>)>),
}

impl Write {
    fn byte_size(&self) -> u64 {
        match self {
            // The writer reads the previous carrier even for a tiny new
            // body. Charge both before scheduling concurrent observations.
            Self::Observe(edit) => edit.0.base_bytes + edit.0.stamp.size,
            Self::Import(import) => import.0.stamp.size,
        }
    }
}

enum Outcome {
    Observe(Box<(Edit, Result<ExternalObservationResult, PortError>)>),
    Import(Box<(Candidate, Result<Committed<NoteRevision>, PortError>)>),
}

impl Worker<'_> {
    // A folder event need not include its children. The journal is the
    // only source of former paths for blocked, unbound files.
    pub(super) fn include_prior_conflicts(&self, paths: &mut HashSet<PathBuf>, directory: &Path) {
        for issue in self.journal.conflicts_in_subtree(directory) {
            let issue_path = Path::new(&issue.path);
            let portable_unsafe =
                issue.reason == ConflictReason::UnsafePath && vault_path(issue_path).is_ok();
            if issue.preserved_path.is_none()
                && (portable_unsafe
                    || matches!(
                        issue.reason,
                        ConflictReason::NameCollision
                            | ConflictReason::InvalidCarrier
                            | ConflictReason::CanonicalDiverged
                            | ConflictReason::ClaimedPurgedIdentity
                            | ConflictReason::ChangedWhilePublishing
                    ))
                && is_note(issue_path)
            {
                paths.insert(issue_path.to_owned());
            }
        }
    }

    pub(super) fn inventory(&mut self, prefix: &Path) -> Result<HashSet<PathBuf>, VaultError> {
        let mut paths: HashSet<PathBuf> = self.enumerate_disk(prefix, true)?.into_keys().collect();
        if prefix.as_os_str().is_empty() {
            self.include_prior_conflicts(&mut paths, prefix);
        }
        Ok(paths)
    }

    pub(super) fn enumerate_disk(
        &mut self,
        prefix: &Path,
        clear_resolved_unsafe: bool,
    ) -> Result<HashMap<PathBuf, EntryFingerprint>, VaultError> {
        let mut paths = HashMap::new();
        let mut unseen = HashSet::new();
        if clear_resolved_unsafe && prefix.as_os_str().is_empty() {
            for issue in self.journal.conflicts().values() {
                if issue.reason == ConflictReason::UnsafePath
                    && issue.preserved_path.is_none()
                    && path_use(Path::new(&issue.path)) == PathUse::Notes
                {
                    // A nonportable or non-UTF-8 name cannot be reopened
                    // from its diagnostic. Check it against directory entries.
                    unseen.insert(issue.path.clone());
                }
            }
        }
        let mut frames: Vec<(PathBuf, Dir, std::vec::IntoIter<OsString>)> = Vec::new();
        let mut next_dir = None;
        if prefix.components().count() > notarium_core::model::MAX_FOLDER_DEPTH {
            self.inventory_incomplete = true;
            self.conflict(prefix, ConflictReason::UnsafePath, None)?;
        } else {
            match self.vault.open_dir(prefix) {
                Ok(dir) => next_dir = Some((prefix.to_owned(), dir)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) if path_error(&error) && !prefix.as_os_str().is_empty() => {
                    self.inventory_incomplete = true;
                    self.conflict(prefix, ConflictReason::UnsafePath, None)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        loop {
            if let Some((directory, dir)) = next_dir.take() {
                self.check_stop()?;
                #[cfg(feature = "test-support")]
                {
                    self.work.enumerated_directories += 1;
                }
                let entries = match self.vault.list_dir(&dir) {
                    Ok(entries) => {
                        if clear_resolved_unsafe
                            && self
                                .journal
                                .conflicts()
                                .get(directory.to_string_lossy().as_ref())
                                .is_some_and(|issue| issue.reason == ConflictReason::UnsafePath)
                            && !self.journal.blocks_input(&directory)
                            && !self
                                .handoffs
                                .conversion_paths
                                .contains(&watcher_key(&directory))
                        {
                            self.clear_conflict(&directory)?;
                        }
                        entries
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) if path_error(&error) && !directory.as_os_str().is_empty() => {
                        self.inventory_incomplete = true;
                        self.conflict(&directory, ConflictReason::UnsafePath, None)?;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut children = Vec::new();
                for entry in entries {
                    let path = directory.join(&entry.name);
                    if !unseen.is_empty() {
                        unseen.remove(path.to_string_lossy().as_ref());
                    }
                    // Reserved files are handled by the seed or by expand,
                    // where a resolved conflict can also resume publication.
                    match (path_use(&path), entry.kind) {
                        (PathUse::Notes, EntryKind::Directory) => {
                            if path.components().count() > notarium_core::model::MAX_FOLDER_DEPTH {
                                self.inventory_incomplete = true;
                                self.conflict(&path, ConflictReason::UnsafePath, None)?;
                                continue;
                            }
                            children.push(entry.name);
                        }
                        (PathUse::Notes, _) if self.importable_note(&path) => {
                            paths.insert(path, entry.fingerprint);
                        }
                        (PathUse::Notes, EntryKind::File)
                            if clear_resolved_unsafe
                                && self
                                    .journal
                                    .conflicts()
                                    .get(path.to_string_lossy().as_ref())
                                    .is_some_and(|issue| {
                                        issue.reason == ConflictReason::UnsafePath
                                    })
                                && !self.journal.blocks_input(&path) =>
                        {
                            self.clear_conflict(&path)?;
                        }
                        _ => {}
                    }
                }
                if !children.is_empty() {
                    frames.push((directory, dir, children.into_iter()));
                }
                continue;
            }
            let Some((directory, dir, children)) = frames.last_mut() else {
                break;
            };
            let Some(child_name) = children.next() else {
                frames.pop();
                continue;
            };
            self.check_stop()?;
            let child_path = directory.join(&child_name);
            match self.vault.open_subdirectory(dir, &child_path, &child_name) {
                Ok(child) => next_dir = Some((child_path, child)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) if path_error(&error) => {
                    self.inventory_incomplete = true;
                    self.conflict(&child_path, ConflictReason::UnsafePath, None)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        if clear_resolved_unsafe && !self.inventory_incomplete && !unseen.is_empty() {
            for intent in self.journal.intents() {
                unseen.remove(intent.target.to_string_lossy().as_ref());
            }
            if !self.handoffs.conversion_paths.is_empty() {
                unseen.retain(|name| {
                    !self
                        .handoffs
                        .conversion_paths
                        .contains(&watcher_key(Path::new(name)))
                });
            }
            for name in unseen {
                self.clear_conflict(Path::new(&name))?;
            }
        }
        Ok(paths)
    }

    pub(super) async fn add_previous_paths(
        &mut self,
        into: &mut HashSet<PathBuf>,
        prefix: Option<&str>,
    ) -> Result<(), VaultError> {
        let mut snapshot = prefix.is_none().then(HashMap::new);
        let mut after = None;
        loop {
            self.check_stop()?;
            let page = self
                .store
                .vault_observations(
                    &self.config.context,
                    &self.binding,
                    prefix,
                    after.as_deref(),
                    PAGE,
                )
                .await?;
            if page.is_empty() {
                if let Some(snapshot) = snapshot {
                    self.known = snapshot;
                }
                return Ok(());
            }
            after = page.last().map(|item| item.path.key.clone());
            for observation in page {
                into.insert(PathBuf::from(&observation.path.relative));
                let key = observation.path.key.clone();
                if let Some(snapshot) = &mut snapshot {
                    snapshot.insert(key, observation);
                } else {
                    self.known.insert(key, observation);
                }
            }
        }
    }

    pub(super) async fn expand(
        &mut self,
        paths: HashSet<PathBuf>,
    ) -> Result<HashSet<PathBuf>, VaultError> {
        let mut candidates = HashSet::new();
        let mut abilities = std::collections::BTreeSet::new();
        let mut scanned = HashSet::new();
        let mut prior = HashSet::new();
        let mut paths: Vec<_> = paths.into_iter().collect();
        paths.sort_unstable();
        let mut observed_reserved = HashSet::<PathBuf>::new();
        for path in paths {
            self.check_stop()?;
            match watcher_use(&path) {
                PathUse::Reserved => {
                    #[cfg(target_os = "linux")]
                    if matches!(self.vault.entry_kind(&path), Ok(Some(EntryKind::Directory))) {
                        self.watcher.cover_subtree(self.vault, &path);
                    }
                    let key = watcher_key(&path);
                    if !observed_reserved.contains(&key) && !covered_by(&key, &observed_reserved) {
                        observed_reserved.insert(key);
                        let (schema, retry) = self.reserved.observe_reserved(self.vault, &path)?;
                        abilities.extend(retry);
                        if schema {
                            self.reserved
                                .refresh_schema(self.vault, &self.store, &self.config.context)
                                .await?;
                        }
                    }
                }
                PathUse::Notes => {
                    // A checkout can replace a project folder at any depth with a
                    // single file. Any tracked .abilities tree beneath it needs a
                    // drift check. Deduplicate overlapping ancestor paths in one batch.
                    if self.reserved.tracks_subtree(&path) {
                        let key = watcher_key(&path);
                        if !observed_reserved.contains(&key)
                            && !covered_by(&key, &observed_reserved)
                        {
                            observed_reserved.insert(key);
                            let (_, retry) = self.reserved.observe_reserved(self.vault, &path)?;
                            abilities.extend(retry);
                        }
                    }
                    // A Markdown name is still allowed to be a directory.
                    let entry = self.note_entry(&path);
                    let scan_prior = match &entry {
                        Ok(
                            kind @ (Some(
                                EntryKind::Directory | EntryKind::File | EntryKind::Special,
                            )
                            | None),
                        ) => {
                            let known_file = *kind == Some(EntryKind::File)
                                && vault_path(&path).is_ok_and(|prefix| {
                                    self.known
                                        .get(&prefix.key)
                                        .is_some_and(|old| old.path.relative == prefix.relative)
                                });
                            !known_file
                        }
                        Err(error) => path_error(error),
                    };
                    if scan_prior && !covered_by(&path, &prior) {
                        self.include_prior_conflicts(&mut candidates, &path);
                        if let Ok(prefix) = vault_path(&path) {
                            self.add_previous_paths(&mut candidates, Some(&prefix.key))
                                .await?;
                            prior.insert(path.clone());
                        }
                    }
                    match entry {
                        Ok(Some(EntryKind::Directory)) => {
                            if !covered_by(&path, &scanned) {
                                #[cfg(target_os = "linux")]
                                self.watcher.cover_subtree(self.vault, &path);
                                candidates.extend(self.inventory(&path)?);
                                scanned.insert(path.clone());
                            }
                            if is_note(&path)
                                && let Ok(key) = vault_path(&path)
                                && self
                                    .observation_at(&key)
                                    .await?
                                    .is_some_and(|old| old.path.relative == key.relative)
                            {
                                candidates.insert(path);
                            }
                            continue;
                        }
                        Ok(_) => {}
                        Err(error) if path_error(&error) => {
                            self.inventory_incomplete = true;
                            self.conflict(&path, ConflictReason::UnsafePath, None)?;
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    }
                    if self.importable_note(&path) {
                        candidates.insert(path);
                    }
                }
                PathUse::Ignore => {}
            }
        }
        for ability in abilities {
            self.check_stop()?;
            if self.config.owned_abilities.binary_search(&ability).is_ok() {
                self.reserved
                    .sync_ability(self.vault, &self.store, &self.config.context, &ability)
                    .await?;
            } else {
                self.reserved.withdraw_ability(self.vault, &ability)?;
            }
        }
        Ok(candidates)
    }

    // Keep an ambiguous or rejected move out of inferred Trash. A change to
    // any participant rechecks the whole group, including removed subtrees.
    pub(super) fn include_move_claims(&mut self, paths: &mut HashSet<PathBuf>) {
        if paths.is_empty() || self.unresolved_moves.is_empty() {
            return;
        }
        // A moved ciphertext can be waiting solely on its copy's name,
        // which is deliberately excluded from normal Markdown import.
        let (touched_copies, _visited) = self.journal.intents_under(paths);
        #[cfg(feature = "test-support")]
        {
            self.work.pending_intents_examined += _visited;
        }
        let copies: Vec<_> = touched_copies
            .into_iter()
            .filter_map(|intent| match &intent.action {
                Action::Publish(action) if action.purpose == PublishPurpose::ConflictCopy => self
                    .unresolved_moves
                    .get(&action.desired.note)
                    .map(|claims| claims.previous.clone()),
                _ => None,
            })
            .collect();
        paths.extend(copies);
        let mut pending: Vec<_> = paths.iter().map(|p| watcher_key(p)).collect();
        let mut released_targets = Vec::new();
        // Removing the group first makes cycles finite. Only participants
        // under a touched prefix (and their transitive peers) are visited.
        while let Some(prefix) = pending.pop() {
            while let Some(note) = self.unresolved_moves.first_under(&prefix) {
                let claims = self.unresolved_moves.remove(&note).expect("indexed move");
                self.deferred.insert(note);
                pending.push(watcher_key(&claims.previous));
                pending.extend(claims.target_keys);
                paths.insert(claims.previous);
                for target in claims.targets {
                    released_targets.push(target.clone());
                    paths.insert(target);
                }
            }
        }
        // Route released arrivals straight into this pass's `paths` instead of
        // `self.retry_paths` (which `process_dirty` already drained), avoiding a
        // 4 Hz livelock when a move still encounters PathConflict.
        for target in released_targets {
            if let Ok(portable) = vault_path(&target)
                && let Some(waiting) = self.waiting_for_path.remove(&portable.key)
            {
                paths.extend(waiting.arrivals);
                self.deferred.extend(waiting.publication);
            }
        }
    }

    pub(super) fn claim_move(
        &mut self,
        old: &VaultObservation,
        relative: &Path,
        readable: bool,
        confirmed_physical: bool,
    ) {
        self.unresolved_moves
            .claim(old, relative, readable, confirmed_physical);
    }

    fn defer_pair(
        &mut self,
        origins: &[VaultObservation],
        relative: &Path,
    ) -> Result<(), VaultError> {
        for old in origins {
            self.remember_pair(old, relative, false, false)?;
        }
        self.retry_paths.insert(relative.to_owned());
        Ok(())
    }

    fn remember_pair(
        &mut self,
        old: &VaultObservation,
        relative: &Path,
        readable: bool,
        confirmed_physical: bool,
    ) -> Result<(), VaultError> {
        let record = PendingMove {
            note: old.note.clone(),
            source: PathBuf::from(&old.path.relative),
            target: relative.to_owned(),
            identity: old.file.identity,
        };
        self.journal.save_move(&record)?;
        self.claim_move(old, relative, readable, confirmed_physical);
        Ok(())
    }

    // Completed conflict copies are excluded from note import. Retire
    // their diagnostics only when the exact copy has actually gone away.
    pub(super) fn clear_missing_copies(
        &mut self,
        changed: Option<&HashSet<PathBuf>>,
    ) -> Result<(), VaultError> {
        let maybe_changed: BTreeSet<_> = match changed {
            Some(paths) => paths
                .iter()
                .flat_map(|path| {
                    self.journal.copies_under(path).chain(
                        self.journal
                            .conflicts_in_subtree(path)
                            .filter_map(conflict_copy),
                    )
                })
                .collect(),
            None => self
                .journal
                .copy_paths()
                .chain(self.journal.conflicts().values().filter_map(conflict_copy))
                .collect(),
        };
        let mut resolved = Vec::new();
        for copy in maybe_changed {
            if self.journal.intents_at(copy).next().is_none()
                && matches!(
                    self.note_probe(copy, self.vault.entry_kind_exact(copy)),
                    Ok(None)
                )
            {
                resolved.push(copy.to_owned());
            }
        }
        for copy in resolved {
            self.journal.clear_conflict_copy(&copy)?;
            self.clear_conflict(&copy)?;
        }
        Ok(())
    }

    pub(super) async fn process_dirty(&mut self, mut dirty: Dirty) -> Result<bool, VaultError> {
        dirty.paths.extend(self.retry_paths.drain());
        if dirty.paths.is_empty() {
            return Ok(false);
        }
        // Keep namespace events even for assets: a file may replace a
        // tracked subtree. Only treat an empty expansion as idle when no
        // project, material, pending operation or diagnostic was affected.
        let issues = self.journal.conflicts().len();
        let mut retrying = false;
        self.clear_missing_copies(Some(&dirty.paths))?;
        let mut publications = HashSet::new();
        let mut conversions = Vec::new();
        let mut withdrawals = Vec::new();
        // Snapshot IDs by portable prefix before adding any retirement sources.
        let (touched_intents, _examined) = self.journal.intents_under(&dirty.paths);
        let touched = touched_intents.into_iter().cloned().collect::<Vec<_>>();
        #[cfg(feature = "test-support")]
        {
            self.work.pending_intents_examined += _examined;
        }
        for intent in touched {
            retrying = true;
            let Action::Publish(action) = &intent.action else {
                if self.journal.is_independent_withdrawal(&intent) {
                    withdrawals.push(intent);
                }
                continue;
            };
            let note = &action.desired.note;
            if let Some((source, _)) = &action.retire {
                // An inaccessible destination can block admission of a
                // source edit or deletion until its parent is released.
                dirty.paths.insert(source.clone());
            }
            if action.purpose == PublishPurpose::Conversion
                && !action.abandoned
                && !self.handoffs.conversion_sources.contains_key(note)
            {
                // SQL can already have retired the handoff while the
                // encrypted target was temporarily missing during restart.
                conversions.push(intent.clone());
            } else if matches!(
                action.purpose,
                PublishPurpose::Note | PublishPurpose::ConflictCopy
            ) && self
                .journal
                .conflicts()
                .get(intent.target.to_string_lossy().as_ref())
                .is_none_or(|issue| {
                    matches!(
                        issue.reason,
                        ConflictReason::UnsafePath
                            | ConflictReason::NameCollision
                            | ConflictReason::InvalidCarrier
                    )
                })
            {
                publications.insert(note.clone());
            }
        }
        for intent in conversions {
            self.check_stop()?;
            self.recover_confirmed(&intent).await?;
        }
        for intent in withdrawals {
            self.check_stop()?;
            self.recover_withdrawal(&intent).await?;
        }
        for note in publications {
            self.check_stop()?;
            self.materialize(&note).await?;
        }
        // Keep ownership visible while retrying a publication. Only disk
        // admission may replace the old group with the new set of claims.
        self.include_move_claims(&mut dirty.paths);
        let assets = !retrying
            && dirty.paths.iter().all(|path| match watcher_use(path) {
                PathUse::Notes => {
                    !path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                        && !self.reserved.tracks_subtree(path)
                }
                PathUse::Reserved => !self.reserved.tracks_subtree(path),
                PathUse::Ignore => false,
            });
        let paths = self.expand(dirty.paths).await?;
        let active = !assets || !paths.is_empty() || issues != self.journal.conflicts().len();
        self.reconcile_disk(paths, dirty.renames, true).await?;
        Ok(active)
    }

    pub(super) async fn reconcile_disk(
        &mut self,
        mut paths: HashSet<PathBuf>,
        renames: Vec<(PathBuf, PathBuf)>,
        allow_delete: bool,
    ) -> Result<(), VaultError> {
        let mut matched_notes = BTreeSet::new();
        let previous_targets: Vec<_> = self
            .journal
            .moves_at(&paths)
            .map(|record| {
                matched_notes.insert(record.note.clone());
                record.target.clone()
            })
            .collect();
        paths.extend(previous_targets);
        let mut targets = HashSet::new();
        if !renames.is_empty() {
            // Only final destinations can continue in the next watcher window.
            let forward = rename_index(renames.iter().rev().map(|(from, to)| (from, to)));
            targets.extend(
                paths
                    .iter()
                    .filter_map(|path| paired_source(path, &forward))
                    .filter(|target| target.to_str().is_some()),
            );
            paths.extend(targets.iter().cloned());
        }
        if paths.is_empty() {
            return Ok(());
        }
        self.admit_paths(paths, renames, targets, matched_notes, allow_delete)
            .await
    }

    async fn admit_paths(
        &mut self,
        paths: HashSet<PathBuf>,
        renames: Vec<(PathBuf, PathBuf)>,
        targets: HashSet<PathBuf>,
        matched_notes: BTreeSet<NoteId>,
        allow_delete: bool,
    ) -> Result<(), VaultError> {
        let loss = self.watcher.loss();
        let pairs = rename_index(renames.iter().map(|(from, to)| (to, from)));
        // Only the current event stream has an order. Several unresolved
        // moves may name the same destination after a restart.
        let mut previous: HashMap<PathBuf, Vec<VaultObservation>> = HashMap::new();
        let persisted_moves: Vec<_> = self.journal.moves_at(&paths).cloned().collect();
        for record in persisted_moves {
            let path = vault_path(&record.source)?;
            if let Some(old) = self.observation_at(&path).await?
                && old.note == record.note
                && old.path.relative == path.relative
                && old.file.identity == record.identity
            {
                previous.entry(record.target).or_default().push(old);
            }
        }
        let mut file_paths = paths.into_iter().collect::<Vec<_>>();
        file_paths.sort_unstable();
        let mut missing = Vec::new();
        let mut unchanged_bindings = Vec::new();
        let mut invalid_carriers = Vec::new();
        let mut candidates = Vec::new();
        let mut spelling = HashMap::new();
        let mut unsafe_spellings = HashSet::new();
        let mut collisions = HashSet::new();
        for relative in file_paths {
            self.check_stop()?;
            let mut origins = previous.get(&relative).cloned().unwrap_or_default();
            if let Some(from) = paired_source(&relative, &pairs)
                && from != relative
            {
                if let Some(earlier) = previous.get(&from) {
                    origins.extend_from_slice(earlier);
                }
                if let Ok(path) = vault_path(&from)
                    && let Some(old) = self.observation_at(&path).await?
                    && old.path.relative == path.relative
                {
                    origins.push(old);
                }
            }
            // The next window can already have removed or reused a destination.
            // A temporary name participates in the chain but never in admission.
            let continuation = targets.contains(&relative) && !origins.is_empty();
            if !self.importable_note(&relative) {
                if continuation {
                    self.defer_pair(&origins, &relative)?;
                }
                continue;
            }
            let Ok(path) = vault_path(&relative) else {
                if continuation {
                    self.defer_pair(&origins, &relative)?;
                }
                self.inventory_incomplete = true;
                self.conflict(&relative, ConflictReason::UnsafePath, None)?;
                continue;
            };
            let binding = self.observation_at(&path).await?;
            let read = self.read_disk(&relative);
            if continuation {
                let identity = read
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .map(|file| file_identity(&file.stamp.identity));
                for old in &origins {
                    if Some(old.file.identity) != identity {
                        self.defer_pair(std::slice::from_ref(old), &relative)?;
                    }
                }
            }
            let missing_alias = matches!(&read, Err(error) if error.kind() == io::ErrorKind::AlreadyExists)
                && binding
                    .as_ref()
                    .is_some_and(|old| old.path.relative == path.relative)
                && matches!(self.vault.entry_kind_exact(&relative), Ok(None));
            let observed =
                match classify_file(read, missing_alias)? {
                    FileClassification::Observed(observed) => observed,
                    FileClassification::Missing => {
                        if let Some(binding) = binding
                            && binding.path.relative == path.relative
                        {
                            missing.push(binding);
                        } else if self.journal.conflicts().get(&path.relative).is_some_and(
                            |issue| {
                                matches!(
                                    issue.reason,
                                    ConflictReason::ClaimedPurgedIdentity
                                        | ConflictReason::ChangedWhilePublishing
                                ) && issue.preserved_path.is_none()
                                    && !self.journal.blocks_input(&relative)
                                    && !self.has_unresolved_handoff_at(&path.key, &relative, None)
                            },
                        ) {
                            self.clear_conflict(&relative)?;
                        } else {
                            self.clear_disk_conflict(&relative)?;
                        }
                        continue;
                    }
                    FileClassification::Unsafe(error) => {
                        // A directory occupying a bound filename is a local
                        // conflict. Its accessible subtree was already scanned.
                        if !self.directory_in_place_of_note(&relative, &error) {
                            self.inventory_incomplete = true;
                            // Preserve the event, not an inferred identity. When the
                            // target is readable, move_source checks the old binding,
                            // physical identity and source absence again.
                            for old in &origins {
                                self.remember_pair(old, &relative, false, false)?;
                            }
                        }
                        if let Some(previous) = spelling.insert(path.key.clone(), relative.clone())
                        {
                            self.inventory_incomplete = true;
                            if !unsafe_spellings.contains(&previous) {
                                self.conflict(&previous, ConflictReason::NameCollision, None)?;
                            }
                            collisions.insert(path.key.clone());
                        }
                        unsafe_spellings.insert(relative.clone());
                        self.conflict(&relative, ConflictReason::UnsafePath, None)?;
                        continue;
                    }
                };
            let duplicate = spelling.insert(path.key.clone(), relative.clone());
            if let Some(previous) = &duplicate {
                self.inventory_incomplete = true;
                if !unsafe_spellings.contains(previous) {
                    self.conflict(previous, ConflictReason::NameCollision, None)?;
                }
                self.conflict(&relative, ConflictReason::NameCollision, None)?;
                collisions.insert(path.key.clone());
            }
            let (binding, renamed_alias) = match binding {
                Some(binding) if binding.path.relative != path.relative => (None, Some(binding)),
                binding => (binding, None),
            };
            if let Some(old) = &renamed_alias {
                // Seeing an ambiguous spelling must not trash the bound note.
                self.claim_move(old, &relative, true, false);
            }
            let mut claims = Claims::default();
            let mut by_digest = Claims::default();
            let index = &self.handoffs.index;
            if !index.is_empty() {
                let stamp = &observed.stamp;
                for key in [
                    Witness::Path(path.key.clone()),
                    Witness::Identity(file_identity(&stamp.identity)),
                ] {
                    if let Some(found) = index.get(&key) {
                        claims.include(found);
                    }
                }
                if let Some(found) = index.get(&Witness::Digest(stamp.digest)) {
                    by_digest.include(found);
                }
            }
            let may_be_purged = claims.purge || by_digest.purge;
            let prior_reason = self
                .journal
                .conflicts()
                .get(&path.relative)
                .map(|issue| issue.reason);
            let quarantined = prior_reason == Some(ConflictReason::ClaimedPurgedIdentity);
            if let Some(binding) = &binding
                && duplicate.is_none()
                && same_file(&binding.file, &observed.stamp)
                && !may_be_purged
                && !quarantined
            {
                // Reading the original file does not prove its stage fits.
                if prior_reason == Some(ConflictReason::UnsafePath)
                    && !self.publication_path_allowed(&relative)?
                {
                    continue;
                }
                // Wait until every spelling in this batch has been checked for
                // collisions before clearing conflicts or republishing.
                unchanged_bindings.push(DeferredResume {
                    key: path.key,
                    relative,
                    note: binding.note.clone(),
                    clear_quarantine: false,
                });
                continue;
            }
            let carrier = self.inspect_disk(&observed).ok();
            // A pending publication or handoff can block this destination
            // while the file still claims a missing source after restart.
            // Even an incomplete save can prove a physical rename. Protect
            // that source from inferred Trash until a valid carrier arrives.
            let hint = if carrier.is_none() {
                markdown(&observed)
                    .ok()
                    .and_then(|text| carrier::inspect_header(text).ok())
            } else {
                None
            };
            let observed_carrier = carrier.as_ref().or(hint.as_ref());
            let identity = file_identity(&observed.stamp.identity);
            origins.retain(|old| old.file.identity == identity);
            let paired = origins.first();
            if observed_carrier.is_none_or(|c| c.asserted_id.is_none())
                && let Some(first) = paired
                && origins.iter().any(|other| other.note != first.note)
            {
                for old in &origins {
                    self.remember_pair(old, &relative, true, false)?;
                }
                self.conflict(&relative, ConflictReason::NameCollision, None)?;
                continue;
            }
            let check_move_source = match &binding {
                None => true,
                Some(bound) => match observed_carrier.and_then(|c| c.asserted_id.as_ref()) {
                    Some(note) => note != &bound.note,
                    None => paired.is_some(),
                },
            };
            let source = if check_move_source {
                self.move_source(&relative, observed_carrier, paired)
                    .await?
            } else {
                None
            };
            let source = match (&binding, source) {
                (Some(bound), Some(other)) if other.note == bound.note => None,
                (_, source) => source,
            };
            if let Some(source) = &source {
                // The header can disappear during a later editor save.
                if origins.contains(source) {
                    self.remember_pair(source, &relative, true, true)?;
                } else {
                    self.claim_move(source, &relative, true, source.file.identity == identity);
                }
            }
            if binding.is_some() && source.is_some() {
                // A moved file from another bound note must not overwrite the
                // current binding or send its own source to inferred Trash.
                self.conflict(&relative, ConflictReason::NameCollision, None)?;
                continue;
            }
            // The second spelling can be the only physical continuation of
            // the original file. Keep its claim even though neither may write.
            if duplicate.is_some() {
                continue;
            }
            let mut note_handoff_claim = false;
            if let Some(note) = observed_carrier.and_then(|c| c.asserted_id.as_ref()) {
                if let Some(found) = self.handoffs.index.get(&Witness::Note(note.clone())) {
                    claims.include(found);
                    note_handoff_claim = true;
                }
            } else if carrier.is_some() {
                claims.include(&by_digest);
            }
            let Some(carrier) = carrier else {
                let asserted_id = observed_carrier.and_then(|c| c.asserted_id.as_ref());
                let mut purged_claim = note_handoff_claim
                    || claims.first.is_some()
                    || self.journal.has_capture_identity(observed.stamp.identity)
                    || self.displaced_owners(&observed.stamp).await?.is_none();
                if !purged_claim && let Some(note) = asserted_id {
                    purged_claim = self
                        .store
                        .vault_is_purge_fenced(&self.config.context, &self.binding, note)
                        .await?;
                }
                if !purged_claim && self.has_prior_bindings {
                    purged_claim = self
                        .store
                        .vault_candidate_is_quarantined(
                            &self.config.context,
                            &self.binding,
                            &path,
                            &file_stamp(&observed.stamp),
                            asserted_id,
                        )
                        .await?;
                }
                if claims.purge
                    || by_digest.purge
                    || (quarantined && self.handoffs.index.has_purge())
                {
                    self.inventory_incomplete = true;
                }
                if purged_claim {
                    self.conflict(&relative, ConflictReason::ClaimedPurgedIdentity, None)?;
                } else {
                    // A later spelling can supersede this diagnostic. Never
                    // persist both outcomes on every inventory of the same files.
                    invalid_carriers.push((path.key, relative));
                }
                continue;
            };
            let Some(displaced_owners) = self
                .filter_handoffs(
                    &relative,
                    &observed.stamp,
                    &carrier,
                    claims,
                    binding.as_ref().map(|b| &b.note),
                )
                .await?
            else {
                continue;
            };
            if let Some(old) = binding.as_ref().or(source.as_ref())
                && displaced_owners.iter().any(|owner| owner != &old.note)
            {
                // A file still owned by another publication cannot supply
                // an edit to this binding, even after its header was removed.
                self.conflict(&relative, ConflictReason::NameCollision, None)?;
                continue;
            }
            // A transient save can omit the ID at a reused path. Only the
            // active owner can resume after all prior witnesses and colliding
            // spellings in this batch have been checked.
            let resume_quarantined_owner = quarantined
                && binding.as_ref().or(source.as_ref()).is_some_and(|old| {
                    carrier.asserted_id.as_ref() == Some(&old.note)
                        && (binding.is_some() || same_file(&old.file, &observed.stamp))
                });
            if resume_quarantined_owner
                && let Some(old) = binding.as_ref()
                && same_file(&old.file, &observed.stamp)
            {
                if self.blocks_ordinary_input(&relative, true) {
                    self.waiting_for_path
                        .entry(path.key)
                        .or_default()
                        .arrivals
                        .insert(relative);
                } else {
                    // Restoring the published bytes is not a competing edit
                    // if the canonical head advanced during quarantine.
                    unchanged_bindings.push(DeferredResume {
                        key: path.key,
                        relative,
                        note: old.note.clone(),
                        clear_quarantine: true,
                    });
                }
                continue;
            }
            // move_source has proved that the old name is absent.
            if let Some(old) = binding.as_ref().or(source.as_ref())
                && !self
                    .release_changed_source(
                        &old.note,
                        Path::new(&old.path.relative),
                        binding.as_ref().map(|_| &observed.stamp),
                    )
                    .await?
            {
                continue;
            }
            // A replacement on an unbound quarantined path has already passed
            // witness filtering. Let guarded canonical admission verify it and
            // clear the conflict only when a new note actually commits.
            let allow_own_quarantine =
                resume_quarantined_owner || (quarantined && binding.is_none() && source.is_none());
            if self.blocks_ordinary_input(&relative, allow_own_quarantine) {
                self.waiting_for_path
                    .entry(path.key)
                    .or_default()
                    .arrivals
                    .insert(relative);
                continue;
            }
            if let Some(old) = &source
                && self.blocks_ordinary_input(Path::new(&old.path.relative), false)
            {
                self.waiting_for_path
                    .entry(old.path.key.clone())
                    .or_default()
                    .arrivals
                    .insert(relative);
                continue;
            }
            if let Some(old) = renamed_alias
                && source.as_ref().is_none_or(|source| source.note != old.note)
            {
                self.conflict(&relative, ConflictReason::NameCollision, None)?;
                continue;
            }
            candidates.push(Candidate {
                relative,
                path,
                stamp: observed.stamp,
                carrier,
                displaced_owners,
                binding,
                source,
                clear_quarantine: resume_quarantined_owner,
            });
        }

        for (key, relative) in invalid_carriers {
            if !collisions.contains(&key) {
                self.conflict(&relative, ConflictReason::InvalidCarrier, None)?;
            }
        }

        // All previous targets have now been examined and continuations saved
        // durably. Retire superseded .move records before phase-2 publications
        // create local watcher events; retry on the next quiet cycle if busy.
        if !matched_notes.is_empty() {
            if self.watcher.quiet_since(loss) && !self.git_busy() {
                for note in matched_notes {
                    let claims = self.unresolved_moves.get(&note);
                    self.journal.retain_moves(&note, |record| {
                        claims.is_some_and(|group| group.targets.contains(&record.target))
                    })?;
                }
            } else if !self.watcher.is_polling() {
                for note in matched_notes {
                    for record in self.journal.moves_for(&note) {
                        self.retry_paths.insert(record.source.clone());
                        self.retry_paths.insert(record.target.clone());
                    }
                }
            }
        }

        // Unchanged bindings and restored quarantined owners wait until all
        // spellings in this batch have been checked for collisions.
        for resume in unchanged_bindings {
            self.check_stop()?;
            if collisions.contains(&resume.key) {
                continue;
            }
            if resume.clear_quarantine {
                if self.clear_quarantine(&resume.relative)? {
                    self.materialize(&resume.note).await?;
                }
            } else if self.clear_disk_conflict(&resume.relative)?
                || self.journal.has_pending_copy(&resume.note)
            {
                // A user can undo a divergent save in place while its copy
                // is still blocked. The copy has its own diagnostic key.
                self.materialize(&resume.note).await?;
            }
        }

        // Examine every arrival before authorizing deletions or losing the
        // source-side identity across a writer page boundary.
        let mut moved = HashSet::new();
        let mut batch = Vec::new();
        let mut batch_bytes = 0;
        let mut sibling_cache = SiblingCache::new();
        for candidate in candidates {
            self.check_stop()?;
            if collisions.contains(&candidate.path.key) {
                continue;
            }
            if let Some(source) = &candidate.source {
                moved.insert(source.note.clone());
                if !self
                    .unresolved_moves
                    .get(&source.note)
                    .is_some_and(|claims| claims.is_unique_for(&candidate.relative))
                {
                    self.conflict(&candidate.relative, ConflictReason::NameCollision, None)?;
                    continue;
                }
                // Move plus edit for one note is a dependent sequence.
                self.write_batch(std::mem::take(&mut batch)).await?;
                batch_bytes = 0;
            }
            if let Some(write) = self
                .prepare_candidate(candidate, loss, &mut sibling_cache)
                .await?
            {
                let size = write.byte_size();
                if batch.len() >= usize::from(PAGE)
                    || (batch_bytes + size > MAX_BATCH_BYTES && !batch.is_empty())
                {
                    self.write_batch(std::mem::take(&mut batch)).await?;
                    batch_bytes = 0;
                }
                batch_bytes += size;
                batch.push(write);
            }
        }
        self.write_batch(batch).await?;
        for old in missing {
            self.check_stop()?;
            if moved.contains(&old.note) || self.unresolved_moves.contains_key(&old.note) {
                continue;
            }
            if allow_delete
                && !self.inventory_incomplete
                && self.watcher.quiet_since(loss)
                && !self.git_busy()
            {
                self.delete_missing(old, loss).await?;
            } else if !self.inventory_incomplete {
                // Incomplete coverage requires a new inventory, which already
                // includes all SQL paths. Polling them cannot prove absence.
                self.retry_paths.insert(PathBuf::from(old.path.relative));
            }
        }
        Ok(())
    }

    // Reverting a file in place or accepting a valid edit can resolve a
    // diagnostic without ever going through the publication cleanup path.
    pub(super) fn clear_disk_conflict(&mut self, relative: &Path) -> Result<bool, VaultError> {
        let resolved = self
            .journal
            .conflicts()
            .get(relative.to_string_lossy().as_ref())
            .is_some_and(|issue| {
                issue.preserved_path.is_none()
                    && matches!(
                        issue.reason,
                        ConflictReason::UnsafePath
                            | ConflictReason::InvalidCarrier
                            | ConflictReason::NameCollision
                            | ConflictReason::CanonicalDiverged
                    )
            })
            && self.journal.intents_at(relative).next().is_none();
        if resolved {
            self.clear_conflict(relative)?;
        }
        Ok(resolved)
    }

    fn clear_quarantine(&mut self, relative: &Path) -> Result<bool, VaultError> {
        let resolved = self
            .journal
            .conflicts()
            .get(relative.to_string_lossy().as_ref())
            .is_some_and(|issue| {
                issue.reason == ConflictReason::ClaimedPurgedIdentity
                    && issue.preserved_path.is_none()
            })
            && !self.journal.blocks_input(relative)
            && vault_path(relative)
                .is_ok_and(|path| !self.has_unresolved_handoff_at(&path.key, relative, None));
        if resolved {
            self.clear_conflict(relative)?;
        }
        Ok(resolved)
    }

    pub(super) fn has_unresolved_handoff_at(
        &self,
        key: &str,
        relative: &Path,
        exclude_intent: Option<ContentDigest>,
    ) -> bool {
        self.journal
            .captures_for_key(relative)
            .any(|capture| capture.unlocated || !capture.parked)
            || self
                .handoffs
                .index
                .get(&Witness::Path(key.to_owned()))
                .is_some_and(|claims| {
                    if !claims.purge {
                        return claims.first.is_some();
                    }
                    claims.ambiguous
                        || claims.first.as_deref().is_some_and(|handoff| {
                            self.has_unresolved_purge_work_excluding(handoff, exclude_intent)
                        })
                })
    }

    pub(super) fn blocks_ordinary_input(
        &self,
        relative: &Path,
        allow_own_quarantine: bool,
    ) -> bool {
        if self.journal.blocks_input(relative) {
            return true;
        }
        let has_capture = self
            .journal
            .captures_for_key(relative)
            .any(|capture| capture.unlocated || !capture.parked);
        let exact = relative.to_string_lossy();
        self.journal.conflicts_for_key(relative).any(|issue| {
            if allow_own_quarantine
                && issue.reason == ConflictReason::ClaimedPurgedIdentity
                && issue.path == exact.as_ref()
                && issue.preserved_path.is_none()
                && !has_capture
            {
                return false;
            }
            is_blocking_conflict(issue.reason)
        })
    }

    fn importable_note(&self, path: &Path) -> bool {
        is_note(path) && !self.journal.is_conflict_copy(path)
    }

    fn inspect_disk(&mut self, observed: &ObservedFile) -> Result<NoteCarrier, VaultError> {
        #[cfg(feature = "test-support")]
        {
            self.work.parsed_carriers += 1;
        }
        let text = markdown(observed)?;
        Ok(carrier::inspect(text)?)
    }

    // A checkout can replace a directory with a regular file. Only a
    // no-follow observation of that file proves the old child is absent.
    // Recovery slots and reserved materials keep their stricter semantics.
    fn note_probe<T>(&self, path: &Path, result: io::Result<Option<T>>) -> io::Result<Option<T>> {
        match result {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotADirectory | io::ErrorKind::InvalidInput
                ) && path.ancestors().skip(1).any(|parent| {
                    matches!(self.vault.entry_kind(parent), Ok(Some(EntryKind::File)))
                }) =>
            {
                Ok(None)
            }
            other => other,
        }
    }

    fn note_entry(&self, path: &Path) -> io::Result<Option<EntryKind>> {
        self.note_probe(path, self.vault.entry_kind(path))
    }

    fn directory_in_place_of_note(&self, path: &Path, error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::InvalidInput && self.vault.open_dir(path).is_ok()
    }

    // Only a retired owner can release a name held by a directory. The
    // inventory still checks its children for moved files before purge.
    pub(super) fn read_retired_file(&mut self, path: &Path) -> io::Result<Option<ObservedFile>> {
        match self.read_disk(path) {
            Err(error) if self.directory_in_place_of_note(path, &error) => Ok(None),
            result => result,
        }
    }

    pub(super) fn read_disk(&mut self, relative: &Path) -> io::Result<Option<ObservedFile>> {
        #[cfg(feature = "test-support")]
        {
            self.work.path_checks += 1;
        }
        let result = self.note_probe(relative, self.vault.read(relative, MAX_NOTE_BYTES))?;
        #[cfg(feature = "test-support")]
        if result.is_some() {
            self.work.hashed_files += 1;
        }
        Ok(result)
    }

    async fn observation_at(
        &mut self,
        path: &VaultPath,
    ) -> Result<Option<VaultObservation>, VaultError> {
        if let Some(known) = self.known.get(&path.key) {
            return Ok(Some(known.clone()));
        }
        let found = self
            .store
            .vault_observation_at(&self.config.context, &self.binding, &path.key)
            .await?;
        if let Some(found) = &found {
            self.known.insert(path.key.clone(), found.clone());
        }
        Ok(found)
    }

    async fn move_source(
        &mut self,
        relative: &Path,
        carrier: Option<&NoteCarrier>,
        paired: Option<&VaultObservation>,
    ) -> Result<Option<VaultObservation>, VaultError> {
        let proposed = if let Some(note) = carrier.and_then(|c| c.asserted_id.as_ref()) {
            self.store
                .vault_observation_for(&self.config.context, &self.binding, note)
                .await?
        } else {
            paired.cloned()
        };
        let Some(old) = proposed else {
            return Ok(None);
        };
        // Only a confirmed existing source makes this a copy. Preserve the
        // claim (and a paired rename) if we cannot inspect the source yet.
        if matches!(self.source_name(&old, relative)?, SourceName::Present) {
            return Ok(None);
        }
        let head = self
            .store
            .vault_note_head(&self.config.context, &old.note)
            .await?;
        Ok(head
            .filter(|head| carrier.is_none_or(|c| head.class == c.class))
            .map(|_| old))
    }

    async fn prepare_candidate(
        &mut self,
        candidate: Candidate,
        loss: u64,
        sibling_cache: &mut SiblingCache,
    ) -> Result<Option<Write>, VaultError> {
        let observed = match self.read_disk(&candidate.relative) {
            Ok(Some(observed)) => observed,
            Ok(None) => return Ok(None),
            Err(error) if path_error(&error) => {
                self.inventory_incomplete = true;
                self.conflict(&candidate.relative, ConflictReason::UnsafePath, None)?;
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if observed.stamp != candidate.stamp {
            // The watcher will deliver the later write; never submit from
            // bytes unrelated to the path/candidate decision.
            return Ok(None);
        }
        // A later window may already hold the rename that brought these
        // bytes here, even if the destination had its own binding.
        if candidate.source.is_none() && self.watcher.has_pending_change(&candidate.relative) {
            self.retry_paths.insert(candidate.relative);
            return Ok(None);
        }
        let text = markdown(&observed)?;
        if let Some(old) = candidate.binding {
            self.prepare_edit(
                &candidate.relative,
                old,
                observed.stamp.clone(),
                candidate.carrier.asserted_id,
                text,
                candidate.clear_quarantine,
            )
            .await
        } else if let Some(old) = candidate.source {
            // A paired rename can survive removal of the ID. Validate the
            // projection before committing any destination folder or move.
            if candidate.carrier.asserted_id.is_none()
                && !carrier::can_materialize(text, candidate.carrier.class, &old.note)
            {
                self.conflict(&candidate.relative, ConflictReason::InvalidCarrier, None)?;
                return Ok(None);
            }
            Box::pin(self.move_observed(
                candidate.path,
                candidate.relative,
                old,
                observed.stamp.clone(),
                candidate.carrier.asserted_id,
                text,
                loss,
                candidate.clear_quarantine,
                sibling_cache,
            ))
            .await?;
            Ok(None)
        } else {
            self.prepare_import(candidate, text).await
        }
    }

    pub(super) async fn resume_disk_changes(
        &mut self,
        dirty: &mut Dirty,
    ) -> Result<(), VaultError> {
        for note in self.deferred_disk.keys().cloned().collect::<Vec<_>>() {
            self.check_stop()?;
            if !self.room_blocks_disk_write(&note).await?
                && let Some(previous) = self.deferred_disk.remove(&note)
            {
                dirty.paths.insert(previous);
            }
        }
        Ok(())
    }

    pub(super) async fn room_pinned(&self, note: &NoteId) -> Result<bool, VaultError> {
        let ctx = &self.config.context;
        if let Some(interceptor) = &self.config.live_collaboration
            && matches!(
                interceptor.filename_pin(ctx.clone(), note.clone()).await?,
                notarium_core::ports::FilenamePin::Pinned { .. }
            )
        {
            return Ok(true);
        }
        let fences = self.store.room_fences();
        if fences.is_room_fenced(&ctx.scope().space_id, note) {
            return Ok(true);
        }
        // SQLite has one owner. Only a busy local fence or a remote owner
        // needs a storage read to resolve the current lease.
        if self.store.is_local_sqlite()
            && let Ok(active) = fences.is_room_active(ctx.scope(), note).await
        {
            return Ok(active);
        }
        Ok(self
            .store
            .read_active_room_pin_info(Some(&ctx.budget), ctx.scope(), note)
            .await?
            .is_some())
    }

    // Only consult the durable carrier state on rejection or while waiting.
    // A closed room can still have updates that the writer must settle.
    async fn room_blocks_disk_write(&self, note: &NoteId) -> Result<bool, VaultError> {
        Ok(self.room_pinned(note).await?
            || self
                .store
                .vault_room_needs_settlement(&self.config.context, &self.binding, note)
                .await?)
    }

    async fn handle_room_rejection(
        &mut self,
        old: VaultObservation,
        error: PortError,
    ) -> Result<(), VaultError> {
        // Only a confirmed non-write may wait locally. An unknown outcome
        // still needs a fresh inventory of the writer's durable bindings.
        if matches!(&error, PortError::Unavailable(failure)
            if failure.effect() == super::CommitEffect::NotCommitted
                && failure.retry() != super::RetryAdvice::Never)
            && self.room_blocks_disk_write(&old.note).await?
        {
            self.deferred_disk
                .insert(old.note, old.path.relative.into());
            return Ok(());
        }
        Err(error.into())
    }

    fn verify_move_current(
        &mut self,
        old: &VaultObservation,
        relative: &Path,
        stamp: &FileStamp,
        loss: u64,
        watched: &[PathBuf],
    ) -> Result<bool, VaultError> {
        if self.git_busy() || !self.watcher.paths_quiet_since(loss, watched) {
            self.retry_paths.insert(PathBuf::from(&old.path.relative));
            self.retry_paths.insert(relative.to_owned());
            return Ok(false);
        }
        if !matches!(self.source_name(old, relative)?, SourceName::Missing) {
            self.conflict(relative, ConflictReason::CanonicalDiverged, None)?;
            return Ok(false);
        }
        if self.watcher.is_polling() {
            match self.vault.check_stamp(relative, Some(stamp)) {
                Ok(crate::filesystem::StampMatch::Matched) => {}
                Ok(crate::filesystem::StampMatch::Mismatched) => {
                    self.retry_paths.insert(PathBuf::from(&old.path.relative));
                    self.retry_paths.insert(relative.to_owned());
                    return Ok(false);
                }
                Ok(crate::filesystem::StampMatch::Unreadable) => {
                    self.inventory_incomplete = true;
                    self.conflict(relative, ConflictReason::UnsafePath, None)?;
                    return Ok(false);
                }
                Err(error) if path_error(&error) => {
                    self.inventory_incomplete = true;
                    self.conflict(relative, ConflictReason::UnsafePath, None)?;
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            match self.vault.matches_file_metadata(relative, stamp) {
                Ok(true) => {}
                Ok(false) => {
                    // Destination changed, moved further, or was reused while
                    // awaiting room or folder checks. Preserve move claims.
                    self.retry_paths.insert(PathBuf::from(&old.path.relative));
                    self.retry_paths.insert(relative.to_owned());
                    return Ok(false);
                }
                Err(error) if path_error(&error) => {
                    self.inventory_incomplete = true;
                    self.conflict(relative, ConflictReason::UnsafePath, None)?;
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    async fn move_observed(
        &mut self,
        path: VaultPath,
        relative: PathBuf,
        old: VaultObservation,
        stamp: FileStamp,
        claimed: Option<NoteId>,
        source: &str,
        loss: u64,
        clear_quarantine: bool,
        sibling_cache: &mut SiblingCache,
    ) -> Result<(), VaultError> {
        let watched = [PathBuf::from(&old.path.relative), relative.clone()];
        if self.git_busy() || !self.watcher.paths_quiet_since(loss, &watched) {
            self.retry_paths.insert(PathBuf::from(&old.path.relative));
            self.retry_paths.insert(relative);
            return Ok(());
        }
        let new_stem = relative.file_stem().and_then(|stem| stem.to_str());
        if exceeds_folder_depth(&relative)
            || new_stem.is_none_or(|stem| {
                notarium_syntax::unicode::PortableFilename::note_slug(stem).is_err()
            })
        {
            return self.conflict(&relative, ConflictReason::UnsafePath, None);
        }
        if !self.publication_path_allowed(&relative)? {
            return Ok(());
        }
        if !matches!(self.source_name(&old, &relative)?, SourceName::Missing) {
            return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
        }
        // The vault and the writer can receive their room pins independently.
        if self.room_pinned(&old.note).await? {
            self.deferred_disk
                .insert(old.note, old.path.relative.into());
            return Ok(());
        }
        if !self.verify_move_current(&old, &relative, &stamp, loss, &watched)? {
            return Ok(());
        }
        // Reject moves into or out of the reserved folder-cover stem (`index`)
        // using canonical cover metadata before committing any spelling renames
        // or creating destination folders.
        let Some(head) = self
            .store
            .vault_note_head(&self.config.context, &old.note)
            .await?
        else {
            return self.conflict(&relative, ConflictReason::ClaimedPurgedIdentity, None);
        };
        let old_disk_index = Path::new(&old.path.relative)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(notarium_syntax::ability::is_folder_cover_slug);
        let new_is_index = new_stem.is_some_and(notarium_syntax::ability::is_folder_cover_slug);
        if old_disk_index || new_is_index {
            let canonical_is_index = notarium_syntax::ability::is_folder_cover_slug(&head.slug);
            if (head.folder_page && new_stem != Some(notarium_syntax::ability::FOLDER_COVER_SLUG))
                || (!head.folder_page && new_is_index && !canonical_is_index)
            {
                return self.conflict(&relative, ConflictReason::UnsafePath, None);
            }
        }
        if !head.writable {
            return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
        }
        let old_parent_key = old.path.key.rsplit_once('/').map_or("", |(dir, _)| dir);
        let same_folder_path = if head.folder_path.is_empty() {
            old_parent_key.is_empty()
        } else {
            vault_path(Path::new(&head.folder_path)).is_ok_and(|live| live.key == old_parent_key)
        };
        let moved = if head.revision != old.revision
            || !same_folder_path
            || head.ancestors != old.ancestors
        {
            None
        } else {
            if !self
                .reconcile_folder_spelling_or_conflict(
                    &old.note,
                    &head.revision,
                    &old.ancestors,
                    &head.ancestors,
                    &head.folder_path,
                    &old.path,
                    &path,
                    &relative,
                    loss,
                    &watched,
                    sibling_cache,
                )
                .await?
            {
                return Ok(());
            }
            let Some((parent, slug)) = self.destination(&relative, head.class).await? else {
                return Ok(());
            };
            if !self.verify_move_current(&old, &relative, &stamp, loss, &watched)? {
                return Ok(());
            }
            let identity = self.identity("move", &path, &stamp, Some(&old.revision));
            let request = Mutation {
                identity,
                preconditions: Preconditions {
                    revision: Some(old.revision.clone()),
                    ..Default::default()
                },
                input: MoveNote {
                    note: old.note.clone(),
                    parent,
                    slug,
                },
            };
            match self
                .store
                .move_vault_note(
                    self.config.context.clone(),
                    &self.binding,
                    old.clone(),
                    head.ancestors.clone(),
                    path.clone(),
                    request,
                    self.watcher.path_fence(loss, watched.to_vec()),
                )
                .await
            {
                Ok(result) => {
                    self.clear_move_claims(&old.note)?;
                    if path.key != old.path.key {
                        self.release_binding(&old.path.key);
                    } else {
                        self.known.remove(&old.path.key);
                    }
                    self.clear_disk_conflict(Path::new(&old.path.relative))?;
                    let current = self
                        .store
                        .vault_observation_for(&self.config.context, &self.binding, &old.note)
                        .await?;
                    let Some(attached) = current else {
                        return Ok(());
                    };
                    self.known
                        .insert(attached.path.key.clone(), attached.clone());
                    // The canonical move itself updates the revision. A
                    // concurrent edit cannot borrow that revision as its base.
                    if attached.revision != result.value.revision {
                        return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
                    }
                    if clear_quarantine {
                        self.clear_quarantine(&relative)?;
                    }
                    Some(attached)
                }
                Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                    return self.conflict(&relative, ConflictReason::ClaimedPurgedIdentity, None);
                }
                Err(PortError::Domain(DomainError::PathConflict { .. })) => {
                    return self.wait_for_name(path.key, &relative);
                }
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale
                        && !self.watcher.paths_quiet_since(loss, &watched) =>
                {
                    self.retry_paths.insert(PathBuf::from(&old.path.relative));
                    self.retry_paths.insert(relative);
                    return Ok(());
                }
                Err(PortError::Domain(DomainError::RevisionConflict { .. })) => None,
                Err(PortError::Domain(_)) => {
                    return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
                }
                Err(error) => return self.handle_room_rejection(old, error).await,
            }
        };
        let attached = match moved {
            Some(attached) => attached,
            None => {
                let Some(attached) = Box::pin(self.handle_stale_move_conflict(
                    path,
                    &relative,
                    old,
                    &stamp,
                    source,
                    loss,
                    &watched,
                    clear_quarantine,
                    sibling_cache,
                ))
                .await?
                else {
                    return Ok(());
                };
                attached
            }
        };
        if let Some(write) = self
            .prepare_edit(&relative, attached, stamp, claimed, source, false)
            .await?
        {
            self.write_batch(vec![write]).await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_stale_move_conflict(
        &mut self,
        path: VaultPath,
        relative: &Path,
        old: VaultObservation,
        stamp: &FileStamp,
        source: &str,
        loss: u64,
        watched: &[PathBuf; 2],
        clear_quarantine: bool,
        sibling_cache: &mut SiblingCache,
    ) -> Result<Option<VaultObservation>, VaultError> {
        let Some(current) = self
            .store
            .read_vault_note(&self.config.context, &old.note)
            .await?
        else {
            self.conflict(relative, ConflictReason::CanonicalDiverged, None)?;
            return Ok(None);
        };
        if !note_path(&current.folders, &current.slug)
            .and_then(|target| vault_path(&target))
            .is_ok_and(|target| target.key == path.key)
        {
            // A stale move cannot rename a newer head. Preserve both
            // versions only if the ciphertext diverged from both.
            if current.class == DocClass::EncryptedNote
                && let Ok(normalized) =
                    carrier::for_observation(source, &current.carrier, current.class, &old.note)
            {
                let external = digest(normalized.as_bytes());
                if external != old.carrier_digest && external != current.carrier_digest {
                    self.diverged(relative, &old, stamp, source, &current)
                        .await?;
                    return Ok(None);
                }
            }
            self.conflict(relative, ConflictReason::CanonicalDiverged, None)?;
            return Ok(None);
        }
        // Both sides chose this destination. Carry the last published
        // witness across and admit any local edit through the normal
        // path. Only a metadata-only update can advance its base.
        if !self.verify_move_current(&old, relative, stamp, loss, watched)? {
            return Ok(None);
        }
        let current_folder_path = current.folders.join("/");
        if !self
            .reconcile_folder_spelling_or_conflict(
                &old.note,
                &current.note.revision,
                &old.ancestors,
                &current.ancestors,
                &current_folder_path,
                &old.path,
                &path,
                relative,
                loss,
                watched,
                sibling_cache,
            )
            .await?
        {
            return Ok(None);
        }
        if !self.verify_move_current(&old, relative, stamp, loss, watched)? {
            return Ok(None);
        }
        let mut attached = old.clone();
        attached.path = path;
        attached.ancestors = current.ancestors.clone();
        if current.carrier_digest == old.carrier_digest {
            attached.revision = current.note.revision;
        }
        let watch_fence = self.watcher.path_fence(loss, watched.to_vec());
        match Box::pin(self.confirm_observation_fenced(
            Some(old.clone()),
            attached.clone(),
            Some(std::sync::Arc::new(watch_fence)),
        ))
        .await
        {
            Ok(()) => {}
            Err(VaultError::Canonical(PortError::Domain(DomainError::ValidationFailed {
                ref diagnostic,
            }))) if diagnostic.reason == ValidationReason::CursorStale
                && (self.git_busy() || !self.watcher.paths_quiet_since(loss, watched)) =>
            {
                for watched_path in watched {
                    self.retry_paths.insert(watched_path.clone());
                }
                return Ok(None);
            }
            Err(VaultError::Canonical(PortError::Domain(_))) => {
                self.conflict(relative, ConflictReason::CanonicalDiverged, None)?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        if clear_quarantine {
            self.clear_quarantine(relative)?;
        }
        self.clear_disk_conflict(Path::new(&old.path.relative))?;
        Ok(Some(attached))
    }

    async fn prepare_edit(
        &mut self,
        relative: &Path,
        old: VaultObservation,
        stamp: FileStamp,
        claimed: Option<NoteId>,
        source: &str,
        clear_quarantine: bool,
    ) -> Result<Option<Write>, VaultError> {
        if claimed.as_ref().is_some_and(|id| id != &old.note) {
            self.conflict(relative, ConflictReason::NameCollision, None)?;
            return Ok(None);
        }
        let Some(current) = self
            .store
            .read_vault_note(&self.config.context, &old.note)
            .await?
        else {
            self.conflict(relative, ConflictReason::CanonicalDiverged, None)?;
            return Ok(None);
        };
        if current.note.revision != old.revision
            && (old.file.digest == stamp.digest
                || carrier::matches_base(source, current.class, old.carrier_digest))
        {
            // Refresh the physical witness even if a rename cycle prevents
            // publication or the newer head changed frontmatter form.
            let revision = old.revision.clone();
            let digest = old.carrier_digest;
            self.stamp_edit(relative, old, &stamp, revision, digest, clear_quarantine)
                .await?;
            return Ok(None);
        }
        let normalized =
            match carrier::for_observation(source, &current.carrier, current.class, &old.note) {
                Ok(carrier) => carrier,
                Err(_) => {
                    let reason = if current.note.revision != old.revision
                        && !carrier::can_materialize(&current.carrier, current.class, &old.note)
                    {
                        ConflictReason::CanonicalDiverged
                    } else {
                        ConflictReason::InvalidCarrier
                    };
                    self.conflict(relative, reason, None)?;
                    return Ok(None);
                }
            };
        let carrier_digest = digest(normalized.as_bytes());
        if current.note.revision != old.revision && old.carrier_digest == carrier_digest {
            let revision = old.revision.clone();
            let digest = old.carrier_digest;
            self.stamp_edit(relative, old, &stamp, revision, digest, clear_quarantine)
                .await?;
            return Ok(None);
        }
        if current.note.revision != old.revision && current.carrier_digest != carrier_digest {
            self.diverged(relative, &old, &stamp, source, &current)
                .await?;
            return Ok(None);
        }
        // A copy on the same path with new bytes but the old inode metadata
        // still crosses this digest comparison and the canonical interceptor.
        if current.carrier_digest == carrier_digest {
            self.stamp_edit(
                relative,
                old,
                &stamp,
                current.note.revision,
                carrier_digest,
                clear_quarantine,
            )
            .await?;
            return Ok(None);
        }
        // A valid edit may leave no room for the projected ID. Keep the
        // previous base until the editor saves a publishable document.
        let Ok(matches_projection) =
            carrier::matches_projection(&normalized, current.class, &old.note, source)
        else {
            self.conflict(relative, ConflictReason::InvalidCarrier, None)?;
            return Ok(None);
        };
        let matches_projection = matches_projection
            && note_path(&current.folders, &current.slug).is_ok_and(|target| target == relative);
        let identity = self.identity("observe", &old.path, &stamp, Some(&old.revision));
        let request = Mutation {
            identity,
            preconditions: Preconditions {
                revision: Some(old.revision.clone()),
                ..Default::default()
            },
            input: ExternalObservation {
                note: old.note.clone(),
                observed_digest: carrier_digest,
                base_revision: old.revision.clone(),
                disk_identity: file_identity(&stamp.identity),
                content: ObservedContent::Carrier(normalized),
            },
        };
        Ok(Some(Write::Observe(Box::new((
            Edit {
                base_bytes: current.carrier.len() as u64,
                relative: relative.to_owned(),
                old,
                stamp,
                claimed,
                observed_digest: carrier_digest,
                matches_projection,
                clear_quarantine,
            },
            request,
        )))))
    }

    async fn stamp_edit(
        &mut self,
        relative: &Path,
        old: VaultObservation,
        stamp: &FileStamp,
        revision: RevisionId,
        carrier_digest: ContentDigest,
        clear_quarantine: bool,
    ) -> Result<(), VaultError> {
        let note = old.note.clone();
        let actual = VaultObservation {
            note: old.note.clone(),
            revision,
            path: old.path.clone(),
            ancestors: old.ancestors.clone(),
            file: file_stamp(stamp),
            carrier_digest,
        };
        match self.confirm_observation(Some(old), actual).await {
            Ok(()) => {
                if clear_quarantine {
                    self.clear_quarantine(relative)?;
                }
                self.clear_disk_conflict(relative)?;
                self.materialize(&note).await
            }
            Err(VaultError::Canonical(PortError::Domain(_))) => {
                self.conflict(relative, ConflictReason::CanonicalDiverged, None)
            }
            Err(error) => Err(error),
        }
    }

    async fn build_import_request(
        &mut self,
        candidate: &Candidate,
        source: &str,
        prior_revision: Option<&RevisionId>,
    ) -> Result<Option<Mutation<VaultImport>>, VaultError> {
        // A readable header need not be safely patchable. Check both the
        // canonical bytes and the materialized size using a fixed-length
        // probe ID before creating any folders or granting the file a binding.
        let class = candidate.carrier.class;
        let probe = NoteId::from_bytes([0; 16]);
        let Some(prepared) = carrier::for_import(source, class)
            .ok()
            .filter(|prepared| carrier::can_materialize(prepared, class, &probe))
        else {
            self.conflict(&candidate.relative, ConflictReason::InvalidCarrier, None)?;
            return Ok(None);
        };
        // Reject the reserved folder-cover stem (`index`) before creating any
        // canonical parent folders. Covers are created explicitly via folder_page.
        if candidate
            .relative
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(notarium_syntax::ability::is_folder_cover_slug)
        {
            self.conflict(&candidate.relative, ConflictReason::UnsafePath, None)?;
            return Ok(None);
        }
        let Some((parent, slug)) = self.destination(&candidate.relative, class).await? else {
            return Ok(None);
        };
        let identity = self.import_identity(
            &candidate.path,
            &candidate.stamp,
            parent.as_ref(),
            candidate.carrier.asserted_id.as_ref(),
            &candidate.displaced_owners,
            prior_revision,
        );
        let note = NoteId::from_bytes(derived_id(identity.hash, "notarium v1 vault note"));
        if !carrier::can_materialize(&prepared, class, &note) {
            self.conflict(&candidate.relative, ConflictReason::InvalidCarrier, None)?;
            return Ok(None);
        }
        Ok(Some(Mutation {
            identity,
            preconditions: Preconditions::default(),
            input: VaultImport {
                create: CreateNote {
                    folder_page: false,
                    note,
                    parent,
                    slug,
                    class,
                    carrier: prepared,
                },
                claimed_note: candidate.carrier.asserted_id.clone(),
                displaced_owners: candidate.displaced_owners.clone(),
                path: candidate.path.clone(),
                file: file_stamp(&candidate.stamp),
            },
        }))
    }

    async fn prepare_import(
        &mut self,
        candidate: Candidate,
        source: &str,
    ) -> Result<Option<Write>, VaultError> {
        let Some(request) = self.build_import_request(&candidate, source, None).await? else {
            return Ok(None);
        };
        Ok(Some(Write::Import(Box::new((candidate, request)))))
    }

    async fn write_batch(&mut self, batch: Vec<Write>) -> Result<(), VaultError> {
        #[cfg(feature = "test-support")]
        if !batch.is_empty() {
            self.work.write_batches += 1;
        }
        let mut operations = tokio::task::JoinSet::new();
        for write in batch {
            let store = self.store.clone();
            let ctx = self.config.context.clone();
            let binding = self.binding.clone();
            operations.spawn(async move {
                match write {
                    Write::Observe(edit) => {
                        let (edit, request) = *edit;
                        let result = store
                            .accept_vault_observation(
                                ctx,
                                &binding,
                                edit.old.clone(),
                                file_stamp(&edit.stamp),
                                edit.claimed.clone(),
                                request,
                            )
                            .await;
                        Outcome::Observe(Box::new((edit, result)))
                    }
                    Write::Import(import) => {
                        let (candidate, request) = *import;
                        let result = store.import_vault_note(ctx, &binding, request).await;
                        Outcome::Import(Box::new((candidate, result)))
                    }
                }
            });
        }
        let mut error = None;
        // Drain all submitted operations even if one WriteBatchActor item
        // fails. A sibling receipt still owns its corresponding stamp work.
        while let Some(outcome) = operations.join_next().await {
            let result = match outcome {
                Ok(outcome) => self.finish_write(outcome).await,
                Err(_) => Err(VaultError::Join),
            };
            if let Err(issue) = result {
                error.get_or_insert(issue);
            }
        }
        error.map_or(Ok(()), Err)
    }

    async fn finish_write(&mut self, outcome: Outcome) -> Result<(), VaultError> {
        match outcome {
            Outcome::Observe(outcome) => self.finish_edit(*outcome).await,
            Outcome::Import(outcome) => self.finish_import(*outcome).await,
        }
    }

    async fn finish_edit(
        &mut self,
        (edit, result): (Edit, Result<ExternalObservationResult, PortError>),
    ) -> Result<(), VaultError> {
        let revision = match result {
            Ok(ExternalObservationResult::Committed(result)) => {
                let note = result.value.note;
                self.clear_move_claims(&note)?;
                if edit.clear_quarantine {
                    self.clear_quarantine(&edit.relative)?;
                }
                self.clear_disk_conflict(&edit.relative)?;
                if edit.matches_projection
                    && !result.replayed
                    && !self.deferred.contains(&note)
                    && !self.unpublished_names.contains_key(&note)
                    && !self.journal.has_pending_copy(&note)
                    && let Some(actual) = self
                        .store
                        .vault_observation_for(&self.config.context, &self.binding, &note)
                        .await?
                    && actual.revision == result.value.revision
                    && actual.carrier_digest == edit.observed_digest
                    && actual.path == edit.old.path
                    && actual.file == file_stamp(&edit.stamp)
                {
                    self.known.insert(actual.path.key.clone(), actual);
                    self.confirmed_edits
                        .insert(note, (result.value.revision, result.receipt.seq()));
                    return Ok(());
                }
                self.known.remove(&edit.old.path.key);
                return self.materialize(&note).await;
            }
            Ok(ExternalObservationResult::NoChange { revision }) => revision,
            rejected @ (Ok(ExternalObservationResult::Conflict { .. })
            | Err(PortError::Domain(_))) => {
                let current = self
                    .store
                    .read_vault_note(&self.config.context, &edit.old.note)
                    .await?;
                if matches!(
                    rejected,
                    Err(PortError::Domain(DomainError::ResourceNotFound))
                ) && current.is_some()
                {
                    return self.conflict(
                        &edit.relative,
                        ConflictReason::ClaimedPurgedIdentity,
                        None,
                    );
                }
                if current
                    .as_ref()
                    .is_some_and(|note| note.note.revision == edit.old.revision)
                {
                    let reason = if matches!(
                        rejected,
                        Err(PortError::Domain(DomainError::ValidationFailed { .. }))
                    ) {
                        ConflictReason::InvalidCarrier
                    } else {
                        ConflictReason::CanonicalDiverged
                    };
                    return self.conflict(&edit.relative, reason, None);
                }
                let observed = match self.read_disk(&edit.relative) {
                    Ok(observed) => observed,
                    Err(error) if path_error(&error) => {
                        self.inventory_incomplete = true;
                        return self.conflict(&edit.relative, ConflictReason::UnsafePath, None);
                    }
                    Err(error) => return Err(error.into()),
                };
                if let (Some(current), Some(file)) = (current, observed)
                    && file.stamp == edit.stamp
                {
                    if current.carrier_digest == edit.observed_digest {
                        return self
                            .stamp_edit(
                                &edit.relative,
                                edit.old,
                                &edit.stamp,
                                current.note.revision,
                                edit.observed_digest,
                                edit.clear_quarantine,
                            )
                            .await;
                    }
                    let source = markdown(&file)?;
                    return self
                        .diverged(&edit.relative, &edit.old, &edit.stamp, source, &current)
                        .await;
                }
                return self.conflict(&edit.relative, ConflictReason::CanonicalDiverged, None);
            }
            Err(error) => return self.handle_room_rejection(edit.old, error).await,
        };
        self.stamp_edit(
            &edit.relative,
            edit.old,
            &edit.stamp,
            revision,
            edit.observed_digest,
            edit.clear_quarantine,
        )
        .await
    }

    fn wait_for_name(&mut self, key: String, relative: &Path) -> Result<(), VaultError> {
        self.waiting_for_path
            .entry(key)
            .or_default()
            .arrivals
            .insert(relative.to_owned());
        self.conflict(relative, ConflictReason::NameCollision, None)
    }

    async fn finish_import(
        &mut self,
        (mut candidate, mut result): (Candidate, Result<Committed<NoteRevision>, PortError>),
    ) -> Result<(), VaultError> {
        let mut seen = HashSet::new();
        loop {
            match result {
                Ok(committed) => {
                    if committed.replayed {
                        let active_here = self
                            .store
                            .vault_observation_for(
                                &self.config.context,
                                &self.binding,
                                &committed.value.note,
                            )
                            .await?
                            .is_some_and(|obs| obs.path.key == candidate.path.key);
                        if !active_here {
                            if self
                                .store
                                .vault_is_purge_fenced(
                                    &self.config.context,
                                    &self.binding,
                                    &committed.value.note,
                                )
                                .await?
                            {
                                return self.conflict(
                                    &candidate.relative,
                                    ConflictReason::ClaimedPurgedIdentity,
                                    None,
                                );
                            }
                            if !seen.insert(committed.value.note.clone())
                                || seen.len() >= MAX_IMPORT_REPLAY_CHAIN
                            {
                                return self.conflict(
                                    &candidate.relative,
                                    ConflictReason::CanonicalDiverged,
                                    None,
                                );
                            }
                            let observed = match self.read_disk(&candidate.relative) {
                                Ok(Some(observed)) if observed.stamp == candidate.stamp => observed,
                                Ok(Some(_) | None) => return Ok(()),
                                Err(error) if path_error(&error) => {
                                    self.inventory_incomplete = true;
                                    return self.conflict(
                                        &candidate.relative,
                                        ConflictReason::UnsafePath,
                                        None,
                                    );
                                }
                                Err(error) => return Err(error.into()),
                            };
                            let text = markdown(&observed)?;
                            candidate.displaced_owners.insert(committed.value.note);
                            let Some(request) = self
                                .build_import_request(
                                    &candidate,
                                    text,
                                    Some(&committed.value.revision),
                                )
                                .await?
                            else {
                                return Ok(());
                            };
                            result = self
                                .store
                                .import_vault_note(
                                    self.config.context.clone(),
                                    &self.binding,
                                    request,
                                )
                                .await;
                            continue;
                        }
                    }
                    self.known.remove(&candidate.path.key);
                    self.clear_quarantine(&candidate.relative)?;
                    self.clear_disk_conflict(&candidate.relative)?;
                    return self.materialize(&committed.value.note).await;
                }
                Err(PortError::Domain(DomainError::PathConflict { .. })) => {
                    return self.wait_for_name(candidate.path.key, &candidate.relative);
                }
                Err(PortError::Domain(error)) => {
                    let reason = if matches!(error, DomainError::ResourceNotFound) {
                        ConflictReason::ClaimedPurgedIdentity
                    } else {
                        ConflictReason::NameCollision
                    };
                    return self.conflict(&candidate.relative, reason, None);
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn delete_missing(&mut self, old: VaultObservation, loss: u64) -> Result<(), VaultError> {
        let path = Path::new(&old.path.relative);
        if self.git_busy() || !self.watcher.quiet_since(loss) {
            self.retry_paths.insert(path.to_owned());
            return Ok(());
        }
        if !matches!(self.note_entry(path), Ok(None))
            || !self.release_changed_source(&old.note, path, None).await?
        {
            return Ok(());
        }
        if self.blocks_ordinary_input(path, false) {
            self.waiting_for_path
                .entry(old.path.key)
                .or_default()
                .arrivals
                .insert(path.to_owned());
            return Ok(());
        }
        let identity = self.command(
            "trash",
            &[old.path.key.as_bytes(), old.revision.as_str().as_bytes()],
        );
        let request = Mutation {
            identity,
            preconditions: Preconditions {
                revision: Some(old.revision.clone()),
                ..Default::default()
            },
            input: DeleteNote {
                note: old.note.clone(),
                disposition: DeleteDisposition::Trash,
            },
        };
        if !self.watcher.quiet_since(loss) {
            self.retry_paths.insert(path.to_owned());
            return Ok(());
        }
        match self
            .store
            .trash_vault_note(
                self.config.context.clone(),
                &self.binding,
                old.clone(),
                request,
                self.watcher.deletion_fence(loss),
            )
            .await
        {
            Ok(_) => {
                self.clear_move_claims(&old.note)?;
                self.release_binding(&old.path.key);
                self.clear_conflict(path)
            }
            // Trash may have committed while an inaccessible path kept
            // the old binding alive. Recheck its owner now that it is free.
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                self.materialize(&old.note).await
            }
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorStale =>
            {
                self.retry_paths.insert(path.to_owned());
                Ok(())
            }
            Err(PortError::Domain(_)) => {
                self.conflict(path, ConflictReason::CanonicalDiverged, None)
            }
            Err(error) => self.handle_room_rejection(old, error).await,
        }
    }

    fn source_name(
        &mut self,
        old: &VaultObservation,
        new: &Path,
    ) -> Result<SourceName, VaultError> {
        let previous = Path::new(&old.path.relative);
        let entry = if previous != new && old.path.key == vault_path(new)?.key {
            self.note_probe(previous, self.vault.entry_kind_exact(previous))
        } else {
            self.note_entry(previous)
        };
        match entry {
            Ok(Some(_)) => Ok(SourceName::Present),
            Ok(None) => Ok(SourceName::Missing),
            Err(error) if path_error(&error) => {
                self.inventory_incomplete = true;
                self.conflict(previous, ConflictReason::UnsafePath, None)?;
                Ok(SourceName::Unavailable)
            }
            Err(error) => Err(error.into()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_folder_spelling_or_conflict(
        &mut self,
        note: &NoteId,
        expected_note_revision: &RevisionId,
        old_ancestors: &[FolderId],
        note_ancestors: &[FolderId],
        expected_folder_path: &str,
        old: &VaultPath,
        path: &VaultPath,
        relative: &Path,
        loss: u64,
        watched: &[PathBuf],
        sibling_cache: &mut SiblingCache,
    ) -> Result<bool, VaultError> {
        let reason = match self
            .reconcile_folder_spelling(
                note,
                expected_note_revision,
                old_ancestors,
                note_ancestors,
                expected_folder_path,
                old,
                path,
                loss,
                watched,
                sibling_cache,
            )
            .await
        {
            Ok(()) => return Ok(true),
            Err(SpellingError::WatchChanged) => {
                for watched_path in watched {
                    self.retry_paths.insert(watched_path.clone());
                }
                return Ok(false);
            }
            Err(SpellingError::Diverged) => ConflictReason::CanonicalDiverged,
            Err(SpellingError::Collision) => ConflictReason::NameCollision,
            Err(SpellingError::Vault(
                VaultError::Canonical(PortError::Domain(_)) | VaultError::Domain(_),
            )) => ConflictReason::NameCollision,
            Err(SpellingError::Vault(VaultError::Filesystem(error))) if path_error(&error) => {
                self.inventory_incomplete = true;
                ConflictReason::UnsafePath
            }
            Err(SpellingError::Vault(error)) => return Err(error),
        };
        self.conflict(relative, reason, None)?;
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_folder_spelling(
        &mut self,
        note: &NoteId,
        expected_note_revision: &RevisionId,
        old_ancestors: &[FolderId],
        note_ancestors: &[FolderId],
        expected_folder_path: &str,
        old: &VaultPath,
        new: &VaultPath,
        loss: u64,
        watched: &[PathBuf],
        sibling_cache: &mut SiblingCache,
    ) -> Result<(), SpellingError> {
        // A shared ancestor can change spelling during a move to a different
        // subfolder. Only compare directories up to the first divergent key.
        let shared = old
            .key
            .split('/')
            .zip(new.key.split('/'))
            .take_while(|(a, b)| a == b)
            .count();
        let previous_parent = Path::new(&old.relative).parent().unwrap_or(Path::new(""));
        let new_parent = Path::new(&new.relative).parent().unwrap_or(Path::new(""));
        let common = previous_parent
            .components()
            .zip(new_parent.components())
            .take(shared);
        if common.clone().all(|(a, b)| a == b) {
            return Ok(());
        }
        let mut parent = None;
        let mut new_prefix = PathBuf::new();
        let mut planned = Vec::new();
        for (depth, (previous, new)) in common.enumerate() {
            let previous = previous
                .as_os_str()
                .to_str()
                .ok_or(SpellingError::Collision)?;
            let new = new.as_os_str().to_str().ok_or(SpellingError::Collision)?;
            let expected_id = note_ancestors.get(depth).ok_or(SpellingError::Diverged)?;
            if old_ancestors.get(depth) != Some(expected_id) {
                return Err(SpellingError::Diverged);
            }
            new_prefix.push(new);
            let Some(folder) = (match self
                .store
                .vault_folder_at(&self.config.context, &self.binding, parent.as_ref(), new)
                .await
            {
                Ok(folder) => folder,
                Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                    return Err(SpellingError::Diverged);
                }
                Err(error) => return Err(SpellingError::Vault(error.into())),
            }) else {
                return Err(SpellingError::Diverged);
            };
            if &folder.id != expected_id {
                return Err(SpellingError::Diverged);
            }
            if previous != new || folder.name != new {
                // Sibling renames share a listing while their parent is unchanged.
                let directory = new_prefix.parent().unwrap_or(Path::new(""));
                let metadata = self
                    .vault
                    .open_dir(directory)
                    .map_err(VaultError::from)
                    .map_err(SpellingError::Vault)?
                    .dir_metadata()
                    .map_err(VaultError::from)
                    .map_err(SpellingError::Vault)?;
                let fingerprint = EntryFingerprint::from_metadata(&metadata);
                let alias = if let Some((cached, inventory)) = sibling_cache.get(directory)
                    && *cached == fingerprint
                {
                    inventory.has_alias(new.as_ref())
                } else {
                    #[cfg(feature = "test-support")]
                    {
                        self.work.folder_alias_scans += 1;
                    }
                    let (alias, inventory) = self
                        .vault
                        .scan_sibling_aliases(&new_prefix)
                        .map_err(VaultError::from)
                        .map_err(SpellingError::Vault)?;
                    if let Some(inventory) = inventory {
                        sibling_cache.insert(directory.to_owned(), (fingerprint, inventory));
                    }
                    alias
                };
                if alias
                    || self
                        .vault
                        .entry_kind_exact(&new_prefix)
                        .map_err(VaultError::from)
                        .map_err(SpellingError::Vault)?
                        != Some(EntryKind::Directory)
                {
                    return Err(SpellingError::Collision);
                }
                if folder.name != new {
                    if folder.name != previous {
                        return Err(SpellingError::Diverged);
                    }
                    planned.push((folder.id.clone(), folder.revision, new.to_owned(), depth));
                }
            }
            parent = Some(folder.id);
        }
        for (folder_id, revision, new, depth) in planned {
            if self.git_busy() || !self.watcher.paths_quiet_since(loss, watched) {
                return Err(SpellingError::WatchChanged);
            }
            let identity = self.command(
                "folder spelling",
                &[
                    folder_id.as_str().as_bytes(),
                    revision.as_str().as_bytes(),
                    new.as_bytes(),
                ],
            );
            match self
                .store
                .rename_vault_folder_for_note(
                    self.config.context.clone(),
                    &self.binding,
                    note.clone(),
                    expected_note_revision.clone(),
                    note_ancestors[..=depth].to_vec(),
                    expected_folder_path.to_owned(),
                    Mutation {
                        identity,
                        preconditions: Preconditions {
                            revision: Some(revision),
                            ..Preconditions::default()
                        },
                        input: RenameFolder {
                            folder: folder_id,
                            name: new,
                        },
                    },
                    self.watcher.path_fence(loss, watched.to_vec()),
                )
                .await
            {
                Ok(_) => {}
                Err(PortError::Domain(
                    DomainError::RevisionConflict { .. } | DomainError::ResourceNotFound,
                )) => return Err(SpellingError::Diverged),
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale =>
                {
                    if self.git_busy() || !self.watcher.paths_quiet_since(loss, watched) {
                        return Err(SpellingError::WatchChanged);
                    }
                    return Err(SpellingError::Diverged);
                }
                Err(error) => return Err(SpellingError::Vault(error.into())),
            }
        }
        Ok(())
    }

    async fn destination(
        &mut self,
        relative: &Path,
        class: DocClass,
    ) -> Result<Option<(Option<FolderId>, String)>, VaultError> {
        let slug = relative
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Markdown filename")
            })?;
        if exceeds_folder_depth(relative)
            || notarium_syntax::unicode::PortableFilename::note_slug(slug).is_err()
        {
            self.conflict(relative, ConflictReason::UnsafePath, None)?;
            return Ok(None);
        }
        if !self.publication_path_allowed(relative)? {
            return Ok(None);
        }
        let mut parent = None;
        let folders = relative.parent().unwrap_or(Path::new(""));
        for (index, component) in folders.components().enumerate() {
            let name = component.as_os_str().to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid vault folder name")
            })?;
            match self.resolve_folder(parent, name, class).await {
                Ok(folder) => parent = Some(folder),
                Err(VaultError::Canonical(PortError::Domain(DomainError::PathConflict {
                    ..
                }))) => {
                    // A sibling note can be awaiting Trash later in this
                    // same batch. Retry only arrivals below the blocked name.
                    let prefix: PathBuf = folders.components().take(index + 1).collect();
                    let key = format!("{}.md", vault_path(&prefix)?.key);
                    self.wait_for_name(key, relative)?;
                    return Ok(None);
                }
                Err(
                    VaultError::Canonical(PortError::Domain(DomainError::ValidationFailed {
                        diagnostic,
                    }))
                    | VaultError::Domain(DomainError::ValidationFailed { diagnostic }),
                ) if diagnostic.reason == ValidationReason::InvalidPathComponent => {
                    self.conflict(relative, ConflictReason::UnsafePath, None)?;
                    return Ok(None);
                }
                Err(VaultError::Canonical(PortError::Domain(_)) | VaultError::Domain(_)) => {
                    self.conflict(relative, ConflictReason::NameCollision, None)?;
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(Some((parent, slug.to_owned())))
    }

    async fn resolve_folder(
        &mut self,
        parent: Option<FolderId>,
        name: &str,
        class: DocClass,
    ) -> Result<FolderId, VaultError> {
        let key = (
            parent.clone(),
            notarium_syntax::unicode::lookup_key(name),
            class,
        );
        if let Some(folder) = self.resolved_folders.get(&key) {
            return Ok(folder.clone());
        }
        #[cfg(feature = "test-support")]
        {
            self.work.folder_attempts += 1;
        }
        let folder = self
            .store
            .resolve_vault_folder(
                self.config.context.clone(),
                &self.binding,
                parent,
                name,
                class,
            )
            .await?;
        self.resolved_folders.insert(key, folder.clone());
        Ok(folder)
    }

    pub(super) fn command(&self, kind: &str, parts: &[&[u8]]) -> CommandIdentity {
        let mut hash = blake3::Hasher::new_derive_key("notarium v1 vault command");
        hash.update(self.binding.generation.as_bytes());
        hash.update(kind.as_bytes());
        for part in parts {
            hash.update(&(part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        let hash = ContentDigest::from_bytes(*hash.finalize().as_bytes());
        CommandIdentity {
            scope: self.binding.scope.clone(),
            actor: self.config.context.auth().principal().clone(),
            key: CommandKey::from_bytes(derived_id(hash, "notarium v1 vault command key")),
            hash,
        }
    }

    fn import_identity(
        &self,
        path: &VaultPath,
        stamp: &FileStamp,
        parent: Option<&FolderId>,
        claimed: Option<&NoteId>,
        displaced_owners: &BTreeSet<NoteId>,
        base: Option<&RevisionId>,
    ) -> CommandIdentity {
        let identity = file_identity(&stamp.identity);
        let mtime = stamp.mtime_ns.to_be_bytes();
        let size = stamp.size.to_be_bytes();
        let mut parts: Vec<&[u8]> = Vec::with_capacity(9 + displaced_owners.len());
        parts.extend_from_slice(&[
            path.relative.as_bytes(),
            path.key.as_bytes(),
            identity.as_bytes(),
            stamp.digest.as_bytes(),
            &mtime,
            &size,
            parent.map_or("", FolderId::as_str).as_bytes(),
            claimed.map_or("", NoteId::as_str).as_bytes(),
            base.map_or("", RevisionId::as_str).as_bytes(),
        ]);
        parts.extend(displaced_owners.iter().map(|id| id.as_str().as_bytes()));
        self.command("create", &parts)
    }

    fn identity(
        &self,
        kind: &str,
        path: &VaultPath,
        stamp: &FileStamp,
        base: Option<&RevisionId>,
    ) -> CommandIdentity {
        self.command(
            kind,
            &[
                path.relative.as_bytes(),
                path.key.as_bytes(),
                file_identity(&stamp.identity).as_bytes(),
                stamp.digest.as_bytes(),
                &stamp.mtime_ns.to_be_bytes(),
                base.map_or("", RevisionId::as_str).as_bytes(),
            ],
        )
    }

    #[cfg(all(test, unix))]
    pub(super) async fn run_genuine_import_replay(
        &mut self,
        relative: &Path,
    ) -> Result<NoteId, VaultError> {
        let observed = self
            .read_disk(relative)?
            .expect("disk file must exist for genuine import replay test");
        let carrier = self.inspect_disk(&observed)?;
        let text = markdown(&observed)?;
        let candidate = Candidate {
            relative: relative.to_owned(),
            path: vault_path(relative)?,
            stamp: observed.stamp.clone(),
            carrier,
            displaced_owners: BTreeSet::new(),
            binding: None,
            source: None,
            clear_quarantine: false,
        };
        let request = self
            .build_import_request(&candidate, text, None)
            .await?
            .expect("import request must build");
        let first = self
            .store
            .import_vault_note(self.config.context.clone(), &self.binding, request.clone())
            .await?;
        assert!(!first.replayed, "first import commit must not be a replay");
        let replayed = self
            .store
            .import_vault_note(self.config.context.clone(), &self.binding, request)
            .await?;
        assert!(
            replayed.replayed,
            "second identical import commit must hit genuine replay"
        );
        let note = first.value.note.clone();
        self.finish_import((candidate, Ok(replayed))).await?;
        Ok(note)
    }

    #[cfg(all(test, unix))]
    pub(super) async fn run_finish_edit_unsafe_path(
        &mut self,
        relative: &Path,
        old: VaultObservation,
        stamp: FileStamp,
    ) -> Result<(), VaultError> {
        let edit = Edit {
            base_bytes: 0,
            relative: relative.to_owned(),
            old,
            stamp,
            claimed: None,
            observed_digest: ContentDigest::from_bytes([0xee; 32]),
            matches_projection: false,
            clear_quarantine: false,
        };
        self.finish_edit((
            edit,
            Err(PortError::Domain(DomainError::RevisionConflict {
                current: RevisionId::from_bytes([0xef; 16]),
                lineage: None,
            })),
        ))
        .await
    }

    #[cfg(all(test, unix))]
    pub(super) async fn run_finish_import_unsafe_path(
        &mut self,
        relative: &Path,
        stamp: FileStamp,
        carrier: NoteCarrier,
        replayed: Committed<NoteRevision>,
    ) -> Result<(), VaultError> {
        let candidate = Candidate {
            relative: relative.to_owned(),
            path: vault_path(relative)?,
            stamp,
            carrier,
            displaced_owners: BTreeSet::new(),
            binding: None,
            source: None,
            clear_quarantine: false,
        };
        self.finish_import((candidate, Ok(replayed))).await
    }
}

type RenameIndex = HashMap<PathBuf, Vec<RenameStep>>;

struct RenameStep {
    index: usize,
    before: usize,
    from: PathBuf,
}

fn exceeds_folder_depth(relative: &Path) -> bool {
    relative
        .parent()
        .is_some_and(|parent| parent.components().count() > notarium_core::model::MAX_FOLDER_DEPTH)
}

fn covered_by(path: &Path, prefixes: &HashSet<PathBuf>) -> bool {
    path.ancestors()
        .skip(1)
        .any(|parent| prefixes.contains(parent))
}

enum FileClassification {
    Observed(ObservedFile),
    Missing,
    Unsafe(io::Error),
}

fn classify_file(
    read: io::Result<Option<ObservedFile>>,
    missing_alias: bool,
) -> io::Result<FileClassification> {
    match read {
        Ok(Some(file)) => Ok(FileClassification::Observed(file)),
        Ok(None) => Ok(FileClassification::Missing),
        Err(_) if missing_alias => Ok(FileClassification::Missing),
        Err(error) if path_error(&error) => Ok(FileClassification::Unsafe(error)),
        Err(error) => Err(error),
    }
}

pub(super) fn is_blocking_conflict(reason: ConflictReason) -> bool {
    matches!(
        reason,
        ConflictReason::ClaimedPurgedIdentity
            | ConflictReason::ChangedWhilePublishing
            | ConflictReason::UnresolvedPublication
    )
}

fn conflict_copy(issue: &crate::journal::DiskConflict) -> Option<&Path> {
    (issue.reason == ConflictReason::CiphertextConflict)
        .then_some(issue.preserved_path.as_deref())
        .flatten()
}

fn preceding<'a, 'p>(
    path: &'p Path,
    renames: &'a RenameIndex,
    before: usize,
) -> Option<(&'a RenameStep, &'p Path)> {
    path.ancestors()
        .filter_map(|to| {
            let history = renames.get(to)?;
            let end = history.partition_point(|step| step.index < before);
            Some((history[..end].last()?, path.strip_prefix(to).ok()?))
        })
        .max_by_key(|(step, _)| step.index)
}

// Collapse consecutive moves once for the whole window. A rename of a
// child can override its parent's history, so keep that boundary intact.
fn rename_index<'a>(moves: impl Iterator<Item = (&'a PathBuf, &'a PathBuf)>) -> RenameIndex {
    let mut renames = RenameIndex::new();
    let mut last_child = HashMap::new();
    for (index, (to, from)) in moves.enumerate() {
        let (before, source) = if let Some((prior, suffix)) = preceding(from, &renames, index)
            && suffix.as_os_str().is_empty()
            && last_child
                .get(from.as_path())
                .is_none_or(|&child| child < prior.index)
        {
            (prior.before, prior.from.clone())
        } else {
            (index, from.clone())
        };
        last_child.extend(to.ancestors().skip(1).map(|parent| (parent, index)));
        renames.entry(to.clone()).or_default().push(RenameStep {
            index,
            before,
            from: source,
        });
    }
    renames
}

fn paired_source(path: &Path, renames: &RenameIndex) -> Option<PathBuf> {
    let mut before = usize::MAX;
    let mut source = None;
    while let Some((step, suffix)) = preceding(source.as_deref().unwrap_or(path), renames, before) {
        before = step.before;
        source = Some(if suffix.as_os_str().is_empty() {
            step.from.clone()
        } else {
            step.from.join(suffix)
        });
    }
    source
}

#[test]
fn rename_history_collapses_chains_and_respects_child_overrides() {
    let paths: Vec<_> = (0..4096).map(|i| PathBuf::from(i.to_string())).collect();
    let index = rename_index(paths.iter().skip(1).zip(&paths));
    assert!(index.values().all(|steps| steps[0].before == 0));
    assert_eq!(
        paired_source(Path::new("4095/x"), &index).unwrap(),
        Path::new("0/x")
    );
    let mut repeated = vec![("a/x", "p"), ("b/y", "q")];
    repeated.extend([("b", "a"), ("a", "b")].into_iter().cycle().take(4094));
    let repeated: Vec<_> = repeated
        .into_iter()
        .map(|(to, from)| (PathBuf::from(to), PathBuf::from(from)))
        .collect();
    let repeated = rename_index(repeated.iter().map(|(to, from)| (to, from)));
    assert_eq!(repeated[Path::new("a")].last().unwrap().before, 2);
    assert_eq!(
        paired_source(Path::new("a/x"), &repeated).unwrap(),
        Path::new("p")
    );
    let moves = [("b", "a"), ("b/x", "z"), ("c", "b"), ("d", "c"), ("c", "e")]
        .map(|(to, from)| (PathBuf::from(to), PathBuf::from(from)));
    let index = rename_index(moves.iter().map(|(to, from)| (to, from)));
    for (target, source) in [("d/x", "z"), ("d/y", "a/y"), ("c/x", "e/x")] {
        assert_eq!(
            paired_source(Path::new(target), &index).unwrap(),
            Path::new(source)
        );
    }
}

fn derived_id(digest: ContentDigest, domain: &str) -> [u8; 16] {
    let mut id = [0; 16];
    let mut hash = blake3::Hasher::new_derive_key(domain);
    hash.update(digest.as_bytes());
    hash.finalize_xof().fill(&mut id);
    id
}

enum SpellingError {
    WatchChanged,
    Diverged,
    Collision,
    Vault(VaultError),
}

pub(super) fn markdown(observed: &ObservedFile) -> io::Result<&str> {
    std::str::from_utf8(&observed.bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}
