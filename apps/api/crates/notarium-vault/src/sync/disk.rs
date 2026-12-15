use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use notarium_canonical::vault::{VaultHandoff, VaultImport, VaultObservation, VaultPath};
use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{CommandKey, ContentDigest, FolderId, NoteId, RevisionId},
    ports::{
        Committed, CreateNote, DeleteDisposition, DeleteNote, ExternalObservation,
        ExternalObservationResult, MoveNote, Mutation, NoteRevision, NoteWritePort,
        ObservedContent, Preconditions, RenameFolder,
    },
    receipt::CommandIdentity,
};

use super::{PAGE, VaultError, Worker};
use crate::{
    carrier::{self, NoteCarrier},
    filesystem::{EntryKind, FileStamp, ObservedFile, path_error},
    journal::{Action, ConflictReason, PendingMove, PublishPurpose},
    paths::{
        PathUse, digest, file_identity, file_stamp, is_note, note_path, path_use, same_file,
        vault_path, watcher_key, watcher_use,
    },
    publication::MAX_NOTE_BYTES,
    watch::Dirty,
};

const MAX_BATCH_BYTES: u64 = 8 * 1024 * 1024;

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
pub(super) struct HandoffIndex(HashMap<Witness, Claims>);

pub(super) fn index_handoffs(handoffs: &[VaultHandoff]) -> HandoffIndex {
    let mut index = HashMap::new();
    for handoff in handoffs {
        let old = &handoff.observation;
        let claims = Claims {
            first: Some(Arc::new(handoff.clone())),
            ambiguous: false,
            purge: handoff.new_note.is_none(),
        };
        for key in [
            Witness::Path(old.path.key.clone()),
            Witness::Identity(old.file.identity),
            Witness::Digest(old.file.digest),
            Witness::Note(handoff.old_note.clone()),
        ] {
            index
                .entry(key)
                .or_insert_with(Claims::default)
                .include(&claims);
        }
    }
    HandoffIndex(index)
}

pub(super) struct MoveClaims {
    pub(super) previous: PathBuf,
    targets: HashSet<PathBuf>,
    paired: Option<PendingMove>,
}

#[derive(Debug)]
struct Candidate {
    relative: PathBuf,
    path: VaultPath,
    stamp: FileStamp,
    carrier: NoteCarrier,
    displaced_owners: BTreeSet<NoteId>,
    binding: Option<VaultObservation>,
    source: Option<VaultObservation>,
}

struct Edit {
    relative: PathBuf,
    old: VaultObservation,
    stamp: FileStamp,
    request: Mutation<ExternalObservation>,
}

enum Write {
    Observe(Box<Edit>),
    Import(Box<(Candidate, Mutation<VaultImport>)>),
}

impl Write {
    fn byte_size(&self) -> u64 {
        match self {
            Self::Observe(edit) => edit.stamp.size,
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
    fn include_prior_conflicts(&self, paths: &mut HashSet<PathBuf>, directory: &Path) {
        if self.conflicts.is_empty() {
            return;
        }
        let prefix = directory.join("").to_string_lossy().into_owned();
        for (name, issue) in self.conflicts.range(prefix.clone()..) {
            if !name.starts_with(&prefix) {
                break;
            }
            if issue.preserved_path.is_none()
                && matches!(
                    issue.reason,
                    ConflictReason::NameCollision
                        | ConflictReason::InvalidCarrier
                        | ConflictReason::CanonicalDiverged
                        | ConflictReason::ClaimedPurgedIdentity
                        | ConflictReason::ChangedWhilePublishing
                )
                && is_note(Path::new(name))
            {
                paths.insert(PathBuf::from(name));
            }
        }
    }

    pub(super) fn inventory(&mut self, prefix: &Path) -> Result<HashSet<PathBuf>, VaultError> {
        let mut paths = HashSet::new();
        let mut unseen = HashSet::new();
        if prefix.as_os_str().is_empty() {
            self.include_prior_conflicts(&mut paths, prefix);
            for issue in self.conflicts.values() {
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
        let mut dirs = vec![prefix.to_owned()];
        while let Some(directory) = dirs.pop() {
            self.check_stop()?;
            self.work.enumerated_directories += 1;
            let entries = match self.vault.list(&directory) {
                Ok(entries) => {
                    if self
                        .conflicts
                        .get(directory.to_string_lossy().as_ref())
                        .is_some_and(|issue| issue.reason == ConflictReason::UnsafePath)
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
            for entry in entries {
                let path = directory.join(&entry.name);
                if !unseen.is_empty() {
                    unseen.remove(path.to_string_lossy().as_ref());
                }
                // Reserved files are handled by the seed or by expand,
                // where a resolved conflict can also resume publication.
                match (path_use(&path), entry.kind) {
                    (PathUse::Notes, EntryKind::Directory) => dirs.push(path),
                    (PathUse::Notes, _) if is_note(&path) => {
                        paths.insert(path);
                    }
                    _ => {}
                }
            }
        }
        if !self.inventory_incomplete && !unseen.is_empty() {
            for intent in &self.pending {
                unseen.remove(intent.target.to_string_lossy().as_ref());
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
                return Ok(());
            }
            after = page.last().map(|item| item.path.key.clone());
            for observation in page {
                into.insert(PathBuf::from(&observation.path.relative));
                self.known.insert(observation.path.key.clone(), observation);
            }
        }
    }

    pub(super) async fn expand(
        &mut self,
        paths: HashSet<PathBuf>,
    ) -> Result<HashSet<PathBuf>, VaultError> {
        let mut candidates = HashSet::new();
        let mut abilities = std::collections::BTreeSet::new();
        for path in paths {
            self.check_stop()?;
            match watcher_use(&path) {
                PathUse::Reserved => {
                    let (schema, retry) = self.reserved.observe_reserved(self.vault, &path)?;
                    abilities.extend(retry);
                    if schema {
                        self.reserved
                            .refresh_schema(self.vault, &self.store, &self.config.context)
                            .await?;
                    }
                }
                PathUse::Notes => {
                    // A checkout can replace an entire project with a single
                    // file. The old .abilities tree still needs a drift check.
                    if path.components().count() == 1 {
                        let (_, retry) = self.reserved.observe_reserved(self.vault, &path)?;
                        abilities.extend(retry);
                    }
                    // A Markdown name is still allowed to be a directory.
                    match self.note_entry(&path) {
                        Ok(kind @ (Some(EntryKind::Directory | EntryKind::File) | None)) => {
                            // A checkout can recreate the source folder before
                            // the watcher drains. Include its former children
                            // even if the replacement is a regular file.
                            self.include_prior_conflicts(&mut candidates, &path);
                            if let Ok(prefix) = vault_path(&path)
                                && (kind != Some(EntryKind::File)
                                    || !self.known.contains_key(&prefix.key))
                            {
                                self.add_previous_paths(&mut candidates, Some(&prefix.key))
                                    .await?;
                            }
                            if kind == Some(EntryKind::Directory) {
                                candidates.extend(self.inventory(&path)?);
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
                        }
                        Ok(_) => {}
                        Err(error) if path_error(&error) => {
                            self.inventory_incomplete = true;
                            self.conflict(&path, ConflictReason::UnsafePath, None)?;
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    }
                    if is_note(&path) {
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
        if !self.pending.is_empty() {
            let changed: HashSet<_> = paths.iter().map(|path| watcher_key(path)).collect();
            for intent in &self.pending {
                if let Action::Publish(action) = &intent.action
                    && action.purpose == PublishPurpose::ConflictCopy
                    && let Some(claims) = self.unresolved_moves.get(&action.desired.note)
                    && watcher_key(&intent.target)
                        .ancestors()
                        .any(|parent| changed.contains(parent))
                {
                    paths.insert(claims.previous.clone());
                }
            }
        }
        self.unresolved_moves.retain(|note, claims| {
            let touched = std::iter::once(&claims.previous)
                .chain(&claims.targets)
                .any(|path| path.ancestors().any(|parent| paths.contains(parent)));
            if touched {
                // Returning the original inode looks like an echo, but a
                // newer canonical revision may be waiting on this move.
                self.deferred.insert(note.clone());
                paths.insert(claims.previous.clone());
                paths.extend(claims.targets.drain());
            }
            !touched
        });
    }

    fn claim_move(&mut self, old: &VaultObservation, relative: &Path) -> &mut MoveClaims {
        let claims = self
            .unresolved_moves
            .entry(old.note.clone())
            .or_insert_with(|| MoveClaims {
                previous: PathBuf::from(&old.path.relative),
                targets: HashSet::new(),
                paired: None,
            });
        claims.targets.insert(relative.to_owned());
        claims
    }

    // Completed conflict copies are excluded from note import. Retire
    // their diagnostics only when the exact copy has actually gone away.
    pub(super) fn clear_missing_copies(
        &mut self,
        changed: Option<&HashSet<PathBuf>>,
    ) -> Result<(), VaultError> {
        let mut resolved = Vec::new();
        for issue in self.conflicts.values() {
            if issue.reason == ConflictReason::CiphertextConflict
                && let Some(copy) = &issue.preserved_path
                && changed.is_none_or(|paths| copy.ancestors().any(|parent| paths.contains(parent)))
                && matches!(
                    self.note_probe(copy, self.vault.entry_kind_exact(copy)),
                    Ok(None)
                )
            {
                resolved.push(copy.clone());
            }
        }
        for copy in resolved {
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
        let issues = self.conflicts.len();
        let mut retrying = false;
        self.clear_missing_copies(Some(&dirty.paths))?;
        let mut touched = HashSet::new();
        if !self.pending.is_empty() {
            touched.extend(dirty.paths.iter().map(|path| watcher_key(path)));
        }
        let mut publications = HashSet::new();
        let mut conversions = Vec::new();
        let mut withdrawals = Vec::new();
        let mut retirements = HashSet::new();
        for intent in &self.pending {
            if let Action::Publish(action) = &intent.action
                && let Some((source, _)) = &action.retire
            {
                retirements.insert(source);
            }
            if !watcher_key(&intent.target)
                .ancestors()
                .any(|parent| touched.contains(parent))
            {
                continue;
            }
            retrying = true;
            let Action::Publish(action) = &intent.action else {
                withdrawals.push(intent.clone());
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
                && !self.conversion_sources.contains_key(note)
            {
                // SQL can already have retired the handoff while the
                // encrypted target was temporarily missing during restart.
                conversions.push(intent.clone());
            } else if matches!(
                action.purpose,
                PublishPurpose::Note | PublishPurpose::ConflictCopy
            ) && self
                .conflicts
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
        // A pending rename must finish the new name before releasing the old one.
        withdrawals.retain(|intent| !retirements.contains(&intent.target));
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
                        && (path.components().count() > 1 || !self.reserved.tracks_subtree(path))
                }
                PathUse::Reserved => !self.reserved.tracks_subtree(path),
                PathUse::Ignore => false,
            });
        let paths = self.expand(dirty.paths).await?;
        let active = !assets || !paths.is_empty() || issues != self.conflicts.len();
        self.reconcile_disk(paths, dirty.renames, true).await?;
        Ok(active)
    }

    pub(super) async fn reconcile_disk(
        &mut self,
        paths: HashSet<PathBuf>,
        renames: Vec<(PathBuf, PathBuf)>,
        allow_delete: bool,
    ) -> Result<(), VaultError> {
        if paths.is_empty() {
            return Ok(());
        }
        // A move may wait on another claimant, a folder, a room or the
        // result of an earlier writer command. Preserve the same evidence
        // for every such wait, including a retry after a lost commit reply.
        let result = self.admit_paths(paths, renames, allow_delete).await;
        for claims in self.unresolved_moves.values() {
            if let Some(record) = &claims.paired
                && self.pending_moves.get(&record.note) != Some(record)
            {
                self.journal.save_move(record)?;
                self.pending_moves
                    .insert(record.note.clone(), record.clone());
            }
        }
        if result.is_ok() && !self.inventory_incomplete {
            let resolved = self
                .pending_moves
                .keys()
                .filter(|note| {
                    self.unresolved_moves
                        .get(*note)
                        .is_none_or(|claims| claims.paired.is_none())
                })
                .cloned()
                .collect::<Vec<_>>();
            for note in resolved {
                self.journal.clear_move(&note)?;
                self.pending_moves.remove(&note);
            }
        }
        result
    }

    async fn admit_paths(
        &mut self,
        paths: HashSet<PathBuf>,
        renames: Vec<(PathBuf, PathBuf)>,
        allow_delete: bool,
    ) -> Result<(), VaultError> {
        let mut file_paths = paths.into_iter().collect::<Vec<_>>();
        let loss = self.watcher.loss();
        let mut pairs = RenameIndex::new();
        let previous = self.pending_moves.values().filter_map(|record| {
            let path = vault_path(&record.source).ok()?;
            let old = self.known.get(&path.key)?;
            (old.note == record.note
                && old.path.relative == path.relative
                && old.file.identity == record.identity)
                .then(|| (record.source.clone(), record.target.clone()))
        });
        for (index, (from, to)) in previous.chain(renames).enumerate() {
            pairs.entry(to).or_default().push((index, from));
        }
        file_paths.sort_unstable();
        let mut missing = Vec::new();
        let mut candidates = Vec::new();
        let mut spelling = HashMap::new();
        let mut collisions = HashSet::new();
        // Index once for the whole window, including large publication echoes.
        let pending_copies: HashSet<_> = self.pending_copy_notes().cloned().collect();
        for relative in file_paths {
            self.check_stop()?;
            let Ok(path) = vault_path(&relative) else {
                self.inventory_incomplete = true;
                self.conflict(&relative, ConflictReason::UnsafePath, None)?;
                continue;
            };
            let binding = self.observation_at(&path).await?;
            let read = match self.read_disk(&relative) {
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && binding
                            .as_ref()
                            .is_some_and(|old| old.path.relative == path.relative)
                        && matches!(self.vault.entry_kind_exact(&relative), Ok(None)) =>
                {
                    // A case-insensitive lookup can see the new spelling
                    // while this inventory also includes the old SQL path.
                    Ok(None)
                }
                result => result,
            };
            let observed = match read {
                Ok(Some(observed)) => observed,
                Ok(None) => {
                    if let Some(binding) = binding
                        && binding.path.relative == path.relative
                    {
                        missing.push(binding);
                    } else if self.conflicts.get(&path.relative).is_some_and(|issue| {
                        issue.reason == ConflictReason::ClaimedPurgedIdentity
                            || (issue.reason == ConflictReason::ChangedWhilePublishing
                                && issue.preserved_path.is_none()
                                && !self.pending.iter().any(|intent| intent.target == relative))
                    }) {
                        self.clear_conflict(&relative)?;
                    } else {
                        self.clear_disk_conflict(&relative)?;
                    }
                    continue;
                }
                Err(error) if path_error(&error) => {
                    // A directory occupying a bound filename is a local
                    // conflict. Its accessible subtree was already scanned.
                    if !self.directory_in_place_of_note(&relative, &error) {
                        self.inventory_incomplete = true;
                    }
                    self.conflict(&relative, ConflictReason::UnsafePath, None)?;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let duplicate = spelling.insert(path.key.clone(), relative.clone());
            if let Some(previous) = &duplicate {
                self.inventory_incomplete = true;
                self.conflict(previous, ConflictReason::NameCollision, None)?;
                self.conflict(&relative, ConflictReason::NameCollision, None)?;
                collisions.insert(path.key.clone());
            }
            let (binding, renamed_alias) = match binding {
                Some(binding) if binding.path.relative != path.relative => (None, Some(binding)),
                binding => (binding, None),
            };
            if let Some(old) = &renamed_alias {
                // Seeing an ambiguous spelling must not trash the bound note.
                self.claim_move(old, &relative);
            }
            let mut claims = Claims::default();
            let mut by_digest = Claims::default();
            let index = &self.handoff_index.0;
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
            let quarantined = self
                .conflicts
                .get(&path.relative)
                .is_some_and(|issue| issue.reason == ConflictReason::ClaimedPurgedIdentity);
            if let Some(binding) = &binding
                && duplicate.is_none()
                && same_file(&binding.file, &observed.stamp)
                && !may_be_purged
                && !quarantined
            {
                // A user can undo a divergent save in place while its copy
                // is still blocked. The copy has its own diagnostic key.
                if self.clear_disk_conflict(&relative)? || pending_copies.contains(&binding.note) {
                    self.materialize(&binding.note).await?;
                }
                continue;
            }
            let carrier = self.inspect_disk(&observed).ok();
            // A pending publication or handoff can block this destination
            // while the file still claims a missing source after restart.
            // Even an incomplete save can prove a physical rename. Protect
            // that source from inferred Trash until a valid carrier arrives.
            let source = if binding.is_none() {
                // Incomplete armor can still carry a valid move claim.
                // This hint protects the absent source only. Admission
                // below still requires the fully validated carrier.
                let hint = if carrier.is_none() {
                    markdown(&observed)
                        .ok()
                        .and_then(|text| carrier::inspect_header(text).ok())
                } else {
                    None
                };
                self.move_source(
                    &relative,
                    &observed.stamp,
                    carrier.as_ref().or(hint.as_ref()),
                    &pairs,
                )
                .await?
            } else {
                None
            };
            if let Some(source) = &source {
                let claims = self.claim_move(source, &relative);
                // The header can disappear during a later editor save. Retain
                // only the pair that also matches the bound physical file.
                if source.file.identity == file_identity(&observed.stamp.identity)
                    && paired_source(&relative, &pairs).as_ref() == Some(&claims.previous)
                {
                    claims.paired = Some(PendingMove {
                        note: source.note.clone(),
                        source: claims.previous.clone(),
                        target: relative.clone(),
                        identity: source.file.identity,
                    });
                }
            }
            // The second spelling can be the only physical continuation of
            // the original file. Keep its claim even though neither may write.
            if duplicate.is_some() {
                continue;
            }
            let Some(carrier) = carrier else {
                if may_be_purged {
                    self.inventory_incomplete = true;
                }
                self.conflict(&relative, ConflictReason::InvalidCarrier, None)?;
                continue;
            };
            if let Some(note) = &carrier.asserted_id {
                if let Some(found) = self.handoff_index.0.get(&Witness::Note(note.clone())) {
                    claims.include(found);
                }
            } else {
                claims.include(&by_digest);
            }
            let Some(displaced_owners) = self
                .filter_handoffs(&relative, &observed.stamp, &carrier, claims)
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
            // active owner can resume after all prior witnesses were checked.
            if quarantined
                && let Some(old) = binding.as_ref().or(source.as_ref())
                && carrier.asserted_id.as_ref() == Some(&old.note)
                && (binding.is_some() || same_file(&old.file, &observed.stamp))
            {
                self.clear_conflict(&relative)?;
                // Restoring the published bytes is not a competing edit
                // if the canonical head advanced during quarantine.
                if binding.is_some() && same_file(&old.file, &observed.stamp) {
                    self.materialize(&old.note).await?;
                    continue;
                }
            }
            // move_source has proved that the old name is absent.
            if let Some(old) = binding.as_ref().or(source.as_ref())
                && !self.release_changed_source(
                    &old.note,
                    Path::new(&old.path.relative),
                    binding.as_ref().map(|_| &observed.stamp),
                )?
            {
                continue;
            }
            if self.blocks_ordinary_input(&relative) {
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
            });
        }

        // Examine every arrival before authorizing deletions or losing the
        // source-side identity across a writer page boundary.
        let mut moved = HashSet::new();
        let mut batch = Vec::new();
        let mut batch_bytes = 0;
        for candidate in candidates {
            self.check_stop()?;
            if collisions.contains(&candidate.path.key) {
                continue;
            }
            if let Some(source) = &candidate.source {
                moved.insert(source.note.clone());
                if self.unresolved_moves[&source.note].targets.len() != 1 {
                    self.conflict(&candidate.relative, ConflictReason::NameCollision, None)?;
                    continue;
                }
                // Move plus edit for one note is a dependent sequence.
                self.write_batch(std::mem::take(&mut batch)).await?;
                batch_bytes = 0;
            }
            if let Some(write) = self.prepare_candidate(candidate).await? {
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
            .conflicts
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
            && !self.pending.iter().any(|intent| intent.target == relative);
        if resolved {
            self.clear_conflict(relative)?;
        }
        Ok(resolved)
    }

    fn blocks_ordinary_input(&self, relative: &Path) -> bool {
        self.pending.iter().any(|intent| {
            intent.target == relative
                || matches!(&intent.action, Action::Publish(action)
                if action.retire.as_ref().is_some_and(|(path, _)| path == relative))
        }) || self
            .conflicts
            .get(relative.to_string_lossy().as_ref())
            .is_some_and(|issue| {
                matches!(
                    issue.reason,
                    ConflictReason::ClaimedPurgedIdentity
                        | ConflictReason::ChangedWhilePublishing
                        | ConflictReason::UnresolvedPublication
                )
            })
    }

    fn inspect_disk(&mut self, observed: &ObservedFile) -> Result<NoteCarrier, VaultError> {
        self.work.parsed_carriers += 1;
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
        self.work.path_checks += 1;
        let result = self.note_probe(relative, self.vault.read(relative, MAX_NOTE_BYTES))?;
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
        stamp: &FileStamp,
        carrier: Option<&NoteCarrier>,
        renames: &RenameIndex,
    ) -> Result<Option<VaultObservation>, VaultError> {
        let proposed = if let Some(note) = carrier.and_then(|c| c.asserted_id.as_ref()) {
            self.store
                .vault_observation_for(&self.config.context, &self.binding, note)
                .await?
        } else {
            let old_path = paired_source(relative, renames).and_then(|path| vault_path(&path).ok());
            match old_path {
                Some(path) => self
                    .store
                    .vault_observation_at(&self.config.context, &self.binding, &path.key)
                    .await?
                    .filter(|old| old.file.identity == file_identity(&stamp.identity)),
                None => None,
            }
        };
        let Some(old) = proposed else {
            return Ok(None);
        };
        // Any error from a capability-relative probe fails the absence
        // predicate. Only a confirmed missing name authorizes a move.
        if !self.old_name_left(&old, relative)? {
            return Ok(None);
        }
        let current = self
            .store
            .read_vault_note(&self.config.context, &old.note)
            .await?;
        Ok(current
            .filter(|current| carrier.is_none_or(|c| current.class == c.class))
            .map(|_| old))
    }

    async fn prepare_candidate(
        &mut self,
        candidate: Candidate,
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
        let text = markdown(&observed)?;
        if let Some(old) = candidate.binding {
            self.prepare_edit(&candidate.relative, old, observed.stamp.clone(), text)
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
            self.move_observed(
                candidate.path,
                candidate.relative,
                old,
                observed.stamp.clone(),
                text,
            )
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
            if !self.room_pinned(&note).await?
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
            && self.room_pinned(&old.note).await?
        {
            self.deferred_disk
                .insert(old.note, old.path.relative.into());
            return Ok(());
        }
        Err(error.into())
    }

    async fn move_observed(
        &mut self,
        path: VaultPath,
        relative: PathBuf,
        old: VaultObservation,
        stamp: FileStamp,
        source: &str,
    ) -> Result<(), VaultError> {
        if self.git_busy() {
            self.retry_paths.insert(relative);
            return Ok(());
        }
        if !self.old_name_left(&old, &relative)? {
            return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
        }
        // The vault and the writer can receive their room pins independently.
        if self.room_pinned(&old.note).await? {
            self.deferred_disk
                .insert(old.note, old.path.relative.into());
            return Ok(());
        }
        match self.reconcile_folder_spelling(&old.path, &path).await {
            Ok(()) => {}
            Err(VaultError::Canonical(PortError::Domain(_)) | VaultError::Domain(_)) => {
                return self.conflict(&relative, ConflictReason::NameCollision, None);
            }
            Err(VaultError::Filesystem(error)) if path_error(&error) => {
                return self.conflict(&relative, ConflictReason::UnsafePath, None);
            }
            Err(error) => return Err(error),
        }
        let Some((parent, slug)) = self.destination(&relative).await? else {
            return Ok(());
        };
        if self.git_busy() {
            self.retry_paths.insert(relative);
            return Ok(());
        }
        if !self.old_name_left(&old, &relative)? {
            return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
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
        let attached = match self
            .store
            .move_vault_note(
                self.config.context.clone(),
                &self.binding,
                old.clone(),
                path.clone(),
                request,
            )
            .await
        {
            Ok(result) => {
                self.unresolved_moves.remove(&old.note);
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
                // The canonical move itself updates the revision. A
                // concurrent edit cannot borrow that revision as its base.
                if attached.revision != result.value.revision {
                    return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
                }
                attached
            }
            Err(PortError::Domain(DomainError::PathConflict { .. })) => {
                return self.wait_for_name(path.key, &relative);
            }
            Err(PortError::Domain(DomainError::RevisionConflict { .. })) => {
                let Some(current) = self
                    .store
                    .read_vault_note(&self.config.context, &old.note)
                    .await?
                else {
                    return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
                };
                if !note_path(&current.folders, &current.slug)
                    .and_then(|target| vault_path(&target))
                    .is_ok_and(|target| target.key == path.key)
                {
                    // A stale move cannot rename a newer head. Preserve both
                    // versions only if the ciphertext diverged from both.
                    if current.class == DocClass::EncryptedNote
                        && let Ok(normalized) = carrier::for_observation(
                            source,
                            &current.carrier,
                            current.class,
                            &old.note,
                        )
                    {
                        let external = digest(normalized.as_bytes());
                        if external != old.carrier_digest && external != current.carrier_digest {
                            return self
                                .diverged(&relative, &old, &stamp, source, &current)
                                .await;
                        }
                    }
                    return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
                }
                // Both sides chose this destination. Carry the last published
                // witness across and admit any local edit through the normal
                // path. Only a metadata-only update can advance its base.
                let mut attached = old.clone();
                attached.path = path;
                if current.carrier_digest == old.carrier_digest {
                    attached.revision = current.note.revision;
                }
                match self
                    .confirm_observation(Some(old.clone()), attached.clone())
                    .await
                {
                    Ok(()) => {}
                    Err(VaultError::Canonical(PortError::Domain(_))) => {
                        return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
                    }
                    Err(error) => return Err(error),
                }
                self.unresolved_moves.remove(&old.note);
                self.clear_disk_conflict(Path::new(&old.path.relative))?;
                attached
            }
            Err(PortError::Domain(_)) => {
                return self.conflict(&relative, ConflictReason::CanonicalDiverged, None);
            }
            Err(error) => return self.handle_room_rejection(old, error).await,
        };
        if let Some(write) = self
            .prepare_edit(&relative, attached, stamp, source)
            .await?
        {
            self.write_batch(vec![write]).await?;
        }
        Ok(())
    }

    async fn prepare_edit(
        &mut self,
        relative: &Path,
        old: VaultObservation,
        stamp: FileStamp,
        source: &str,
    ) -> Result<Option<Write>, VaultError> {
        let Some(current) = self
            .store
            .read_vault_note(&self.config.context, &old.note)
            .await?
        else {
            self.conflict(relative, ConflictReason::CanonicalDiverged, None)?;
            return Ok(None);
        };
        let normalized =
            match carrier::for_observation(source, &current.carrier, current.class, &old.note) {
                Ok(carrier) => carrier,
                Err(_) => {
                    self.conflict(relative, ConflictReason::InvalidCarrier, None)?;
                    return Ok(None);
                }
            };
        let carrier_digest = digest(normalized.as_bytes());
        if current.note.revision != old.revision && old.file.digest == stamp.digest {
            // Refresh the physical witness even if a rename cycle prevents
            // publication. Identical bytes still attest to the old revision.
            let revision = old.revision.clone();
            let digest = old.carrier_digest;
            self.stamp_edit(relative, old, &stamp, revision, digest)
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
            self.stamp_edit(relative, old, &stamp, current.note.revision, carrier_digest)
                .await?;
            return Ok(None);
        }
        // A valid edit may leave no room for the projected ID. Keep the
        // previous base until the editor saves a publishable document.
        if !carrier::can_materialize(&normalized, current.class, &old.note) {
            self.conflict(relative, ConflictReason::InvalidCarrier, None)?;
            return Ok(None);
        }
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
        Ok(Some(Write::Observe(Box::new(Edit {
            relative: relative.to_owned(),
            old,
            stamp,
            request,
        }))))
    }

    async fn stamp_edit(
        &mut self,
        relative: &Path,
        old: VaultObservation,
        stamp: &FileStamp,
        revision: RevisionId,
        carrier_digest: ContentDigest,
    ) -> Result<(), VaultError> {
        let note = old.note.clone();
        let actual = VaultObservation {
            note: old.note.clone(),
            revision,
            path: old.path.clone(),
            file: file_stamp(stamp),
            carrier_digest,
        };
        match self.confirm_observation(Some(old), actual).await {
            Ok(()) => {
                self.clear_disk_conflict(relative)?;
                self.materialize(&note).await
            }
            Err(VaultError::Canonical(PortError::Domain(_))) => {
                self.conflict(relative, ConflictReason::CanonicalDiverged, None)
            }
            Err(error) => Err(error),
        }
    }

    async fn prepare_import(
        &mut self,
        mut candidate: Candidate,
        source: &str,
    ) -> Result<Option<Write>, VaultError> {
        let identity = self.identity("create", &candidate.path, &candidate.stamp, None);
        let note = NoteId::from_bytes(derived_id(identity.hash, "notarium v1 vault note"));
        // A readable header need not be safely patchable. Check both the
        // canonical bytes and the size of the file with its new identity
        // before creating any folders or granting the file a binding.
        let class = candidate.carrier.class;
        let Some(prepared) = carrier::for_import(source, class)
            .ok()
            .filter(|prepared| carrier::can_materialize(prepared, class, &note))
        else {
            self.conflict(&candidate.relative, ConflictReason::InvalidCarrier, None)?;
            return Ok(None);
        };
        let Some((parent, slug)) = self.destination(&candidate.relative).await? else {
            return Ok(None);
        };
        let request = Mutation {
            identity,
            preconditions: Preconditions::default(),
            input: VaultImport {
                create: CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent,
                    slug,
                    class,
                    carrier: prepared,
                },
                claimed_note: candidate.carrier.asserted_id.clone(),
                displaced_owners: std::mem::take(&mut candidate.displaced_owners),
                path: candidate.path.clone(),
                file: file_stamp(&candidate.stamp),
            },
        };
        Ok(Some(Write::Import(Box::new((candidate, request)))))
    }

    async fn write_batch(&mut self, batch: Vec<Write>) -> Result<(), VaultError> {
        let mut operations = tokio::task::JoinSet::new();
        for write in batch {
            let store = self.store.clone();
            let ctx = self.config.context.clone();
            let binding = self.binding.clone();
            operations.spawn(async move {
                match write {
                    Write::Observe(edit) => {
                        let result = store
                            .accept_vault_observation(
                                ctx,
                                &binding,
                                edit.old.clone(),
                                file_stamp(&edit.stamp),
                                edit.request.clone(),
                            )
                            .await;
                        Outcome::Observe(Box::new((*edit, result)))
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
                // The canonical writer recorded the actual disk stamp with
                // the committed revision, including when a live room merged it.
                self.known.remove(&edit.old.path.key);
                self.clear_disk_conflict(&edit.relative)?;
                return self.materialize(&result.value.note).await;
            }
            Ok(ExternalObservationResult::NoChange { revision }) => revision,
            Ok(ExternalObservationResult::Conflict { .. }) | Err(PortError::Domain(_)) => {
                let current = self
                    .store
                    .read_vault_note(&self.config.context, &edit.old.note)
                    .await?;
                let observed = match self.read_disk(&edit.relative) {
                    Ok(observed) => observed,
                    Err(error) if path_error(&error) => {
                        return self.conflict(&edit.relative, ConflictReason::UnsafePath, None);
                    }
                    Err(error) => return Err(error.into()),
                };
                if let (Some(current), Some(file)) = (current, observed)
                    && file.stamp == edit.stamp
                {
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
            edit.request.input.observed_digest,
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
        (candidate, result): (Candidate, Result<Committed<NoteRevision>, PortError>),
    ) -> Result<(), VaultError> {
        match result {
            Ok(committed) => {
                self.known.remove(&candidate.path.key);
                self.clear_disk_conflict(&candidate.relative)?;
                self.materialize(&committed.value.note).await
            }
            Err(PortError::Domain(DomainError::PathConflict { .. })) => {
                self.wait_for_name(candidate.path.key, &candidate.relative)
            }
            Err(PortError::Domain(error)) => {
                let reason = if matches!(error, DomainError::ResourceNotFound) {
                    ConflictReason::ClaimedPurgedIdentity
                } else {
                    ConflictReason::NameCollision
                };
                self.conflict(&candidate.relative, reason, None)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn delete_missing(&mut self, old: VaultObservation, loss: u64) -> Result<(), VaultError> {
        let path = Path::new(&old.path.relative);
        if self.git_busy() || !self.watcher.quiet_since(loss) {
            self.retry_paths.insert(path.to_owned());
            return Ok(());
        }
        if !matches!(self.note_entry(path), Ok(None))
            || !self.release_changed_source(&old.note, path, None)?
            || self.blocks_ordinary_input(path)
        {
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
            .trash_vault_note_with_fence(
                self.config.context.clone(),
                &self.binding,
                old.clone(),
                request,
                self.watcher.deletion_fence(loss),
            )
            .await
        {
            Ok(_) => {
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

    fn old_name_left(&self, old: &VaultObservation, new: &Path) -> Result<bool, VaultError> {
        let previous = Path::new(&old.path.relative);
        let entry = if previous != new && old.path.key == vault_path(new)?.key {
            self.note_probe(previous, self.vault.entry_kind_exact(previous))
        } else {
            self.note_entry(previous)
        };
        Ok(matches!(entry, Ok(None)))
    }

    async fn reconcile_folder_spelling(
        &self,
        old: &VaultPath,
        new: &VaultPath,
    ) -> Result<(), VaultError> {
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
        let mut previous_prefix = PathBuf::new();
        let mut new_prefix = PathBuf::new();
        let invalid = || DomainError::validation(ValidationReason::InvalidPathComponent);
        for (previous, new) in common {
            let previous = previous.as_os_str().to_str().ok_or_else(invalid)?;
            let new = new.as_os_str().to_str().ok_or_else(invalid)?;
            previous_prefix.push(previous);
            new_prefix.push(new);
            let folder = self
                .store
                .vault_folder_at(&self.config.context, &self.binding, parent.as_ref(), new)
                .await?
                .ok_or_else(invalid)?;
            if folder.name != new {
                if folder.name != previous
                    || self.vault.entry_kind_exact(&previous_prefix)?.is_some()
                    || self.vault.entry_kind(&new_prefix)? != Some(EntryKind::Directory)
                {
                    return Err(invalid().into());
                }
                let identity = self.command(
                    "folder spelling",
                    &[
                        folder.id.as_str().as_bytes(),
                        folder.revision.as_str().as_bytes(),
                        new.as_bytes(),
                    ],
                );
                self.store
                    .rename_folder(
                        self.config.context.clone(),
                        Mutation {
                            identity,
                            preconditions: Preconditions {
                                revision: Some(folder.revision),
                                ..Preconditions::default()
                            },
                            input: RenameFolder {
                                folder: folder.id.clone(),
                                name: new.to_owned(),
                            },
                        },
                    )
                    .await?;
            }
            parent = Some(folder.id);
        }
        Ok(())
    }

    async fn destination(
        &mut self,
        relative: &Path,
    ) -> Result<Option<(Option<FolderId>, String)>, VaultError> {
        let slug = relative
            .file_stem()
            .and_then(|stem| stem.to_str())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Markdown filename")
            })?;
        let mut parent = None;
        let folders = relative.parent().unwrap_or(Path::new(""));
        for (index, component) in folders.components().enumerate() {
            let name = component.as_os_str().to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid vault folder name")
            })?;
            match self.resolve_folder(parent, name).await {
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
    ) -> Result<FolderId, VaultError> {
        let parent_key = parent.as_ref().map_or("", FolderId::as_str);
        let lookup = notarium_syntax::unicode::lookup_key(name);
        let locator = self
            .command(
                "folder locator",
                &[parent_key.as_bytes(), lookup.as_bytes()],
            )
            .hash;
        // Resolving an existing name requires no creation receipt. The
        // subsequent writer still authorizes the actual destination.
        if let Some(folder) = self
            .store
            .vault_folder_at(&self.config.context, &self.binding, parent.as_ref(), name)
            .await?
        {
            self.journal.clear_folder_attempt(locator)?;
            return Ok(folder.id);
        }
        for retry in [false, true] {
            self.work.folder_attempts += 1;
            let attempt = self.journal.folder_attempt(locator)?;
            let identity = self.command("folder", &[locator.as_bytes(), attempt.as_bytes()]);
            let candidate =
                FolderId::from_bytes(derived_id(identity.hash, "notarium v1 vault folder"));
            let result = self
                .store
                .resolve_vault_folder(
                    self.config.context.clone(),
                    &self.binding,
                    parent.clone(),
                    name,
                    candidate,
                    identity,
                )
                .await;
            match result {
                Ok(folder) => {
                    self.journal.clear_folder_attempt(locator)?;
                    return Ok(folder);
                }
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale && !retry =>
                {
                    // A completed older attempt no longer names this
                    // placement. Issue a fresh identity for the new folder.
                    self.journal.clear_folder_attempt(locator)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        unreachable!("second attempt returns its result")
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
}

type RenameIndex = HashMap<PathBuf, Vec<(usize, PathBuf)>>;

// Walk backwards in event order, including moves of a containing directory.
// The strictly decreasing position bounds the walk even when names are reused.
fn paired_source(path: &Path, renames: &RenameIndex) -> Option<PathBuf> {
    let mut before = usize::MAX;
    let mut source = None;
    loop {
        let current = source.as_deref().unwrap_or(path);
        let Some((index, from, suffix)) = current
            .ancestors()
            .filter_map(|to| {
                let history = renames.get(to)?;
                let end = history.partition_point(|(index, _)| *index < before);
                let (index, from) = history[..end].last()?;
                Some((*index, from, current.strip_prefix(to).ok()?))
            })
            .max_by_key(|(index, ..)| *index)
        else {
            return source;
        };
        before = index;
        source = Some(if suffix.as_os_str().is_empty() {
            from.clone()
        } else {
            from.join(suffix)
        });
    }
}

fn derived_id(digest: ContentDigest, domain: &str) -> [u8; 16] {
    let mut id = [0; 16];
    let mut hash = blake3::Hasher::new_derive_key(domain);
    hash.update(digest.as_bytes());
    hash.finalize_xof().fill(&mut id);
    id
}

pub(super) fn markdown(observed: &ObservedFile) -> io::Result<&str> {
    std::str::from_utf8(&observed.bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}
