//! The private write-ahead record for filesystem namespace changes.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use notarium_canonical::vault::{VaultBinding, VaultObservation};
use notarium_core::{
    ids::{CommandKey, ContentDigest, FolderId, NoteId, RevisionId},
    model::HistoryScope,
};
use serde::{Deserialize, Serialize};

use crate::{
    filesystem::{
        FileIdentity, FileStamp, create_private_file, open_existing_private_state_dir,
        open_private_state_dir, random_digest, sync_dir,
    },
    paths::{digest, file_identity, watcher_key},
    sync::PendingMint,
};

pub(crate) const MAX_ENTRY_BYTES: u64 = 128 * 1024;
// Saving a stage adds one stamp to the original serialized intent.
const STAGED_STAMP_HEADROOM: u64 = 512;

/// A paired rename awaiting admission. The current binding, source absence
/// and target file identity must all be checked again before moving the note.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingMove {
    pub note: NoteId,
    pub source: PathBuf,
    pub target: PathBuf,
    pub identity: ContentDigest,
}

impl PendingMove {
    fn name(&self) -> String {
        entry_name(
            &format!(
                "{}\n{}\n{}\n{}",
                self.note,
                self.source.display(),
                self.target.display(),
                self.identity.to_hex()
            ),
            "move",
        )
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum PublishPurpose {
    Note,
    ConflictCopy,
    Conversion,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DesiredFile {
    pub note: NoteId,
    pub revision: RevisionId,
    pub ancestors: Vec<FolderId>,
    pub carrier_digest: ContentDigest,
    pub disk_digest: ContentDigest,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub conversion_path: Option<PathBuf>,
}

impl DesiredFile {
    pub fn same_revision_bytes(&self, other: &Self) -> bool {
        self.note == other.note
            && self.revision == other.revision
            && self.ancestors == other.ancestors
            && self.carrier_digest == other.carrier_digest
            && self.disk_digest == other.disk_digest
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConversionName {
    pub published: PathBuf,
    pub canonical: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum CaptureOwner {
    Note(NoteId),
    Conversion {
        #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
        old: Option<NoteId>,
        successor: NoteId,
    },
}

impl CaptureOwner {
    pub fn conversion(old: Option<NoteId>, successor: NoteId) -> Self {
        Self::Conversion { old, successor }
    }

    pub fn notes(&self) -> impl Iterator<Item = &NoteId> {
        let (first, second) = match self {
            Self::Note(note) => (note, None),
            Self::Conversion { old, successor } => (successor, old.as_ref()),
        };
        std::iter::once(first).chain(second)
    }

    pub fn belongs_to(&self, old: &NoteId, successor: &NoteId) -> bool {
        match self {
            Self::Note(note) => note == old,
            Self::Conversion {
                old: origin,
                successor: current,
            } => {
                origin
                    .as_ref()
                    .is_some_and(|note| note == old || note == successor)
                    || current == old
                    || current == successor
            }
        }
    }

    pub fn owns_purge_note(&self, note: &NoteId) -> bool {
        match self {
            Self::Note(owner) => owner == note,
            Self::Conversion { old, .. } => old.as_ref() == Some(note),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArchivedCapture {
    pub operation: ContentDigest,
    pub target: PathBuf,
    pub slot: PathBuf,
    pub expected: FileStamp,
    pub retained_at: PathBuf,
    pub unlocated: bool,
    pub parked: bool,
    pub disposing: bool,
    pub owner: CaptureOwner,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublishAction {
    pub desired: DesiredFile,
    pub purpose: PublishPurpose,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub expected: Option<FileStamp>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub staged: Option<FileStamp>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub retire: Option<(PathBuf, FileStamp)>,
    pub abandoned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) enum Action {
    Publish(Box<PublishAction>),
    Withdraw {
        expected: FileStamp,
        owner: CaptureOwner,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Intent {
    pub scope: HistoryScope,
    pub generation: ContentDigest,
    pub id: ContentDigest,
    pub target: PathBuf,
    pub action: Action,
    pub disposing: bool,
}

impl Intent {
    /// An exchange or a move can leave either copy in the vault. Keep the
    /// original owner until disposal, even if conversion has not started yet.
    /// A conversion source is already fenced and needs no owner lookup.
    pub(crate) fn witnesses(&self) -> impl Iterator<Item = (&FileStamp, Option<&NoteId>)> {
        let (stamps, owner) = match &self.action {
            Action::Publish(action) if action.purpose == PublishPurpose::Note => (
                [
                    action.staged.as_ref(),
                    action.expected.as_ref(),
                    action.retire.as_ref().map(|(_, stamp)| stamp),
                ],
                Some(&action.desired.note),
            ),
            Action::Publish(action) if action.purpose == PublishPurpose::Conversion => {
                ([action.expected.as_ref(), None, None], None)
            }
            Action::Withdraw { expected, owner } => (
                [Some(expected), None, None],
                match owner {
                    CaptureOwner::Note(note) => Some(note),
                    CaptureOwner::Conversion { .. } => None,
                },
            ),
            _ => ([None; 3], None),
        };
        stamps
            .into_iter()
            .flatten()
            .map(move |stamp| (stamp, owner))
    }
}

// Previous generations provide evidence only. They cannot authorize a
// filesystem operation against either the current or a detached directory.
#[derive(Default)]
pub(crate) struct PriorDisplacements {
    pub by_file: HashMap<FileIdentity, Vec<Option<NoteId>>>,
    notes: BTreeSet<NoteId>,
    conversions: BTreeSet<NoteId>,
}

impl PriorDisplacements {
    fn record_owner(&mut self, owner: &CaptureOwner) {
        match owner {
            CaptureOwner::Note(note) => {
                self.notes.insert(note.clone());
            }
            CaptureOwner::Conversion { .. } => self.conversions.extend(owner.notes().cloned()),
        }
    }

    pub fn pending_cleanup(&self, old: &NoteId, successor: &NoteId) -> bool {
        self.notes.contains(old)
            || self.conversions.contains(old)
            || self.conversions.contains(successor)
    }
}

// Publication records contain only fingerprints. A pending mint keeps its
// ciphertext in a separate private file until the writer settles the command.
pub(crate) struct Journal {
    dir: Dir,
    binding: VaultBinding,
    intents: BTreeMap<ContentDigest, Intent>,
    intents_by_path: BTreeMap<PathBuf, BTreeSet<ContentDigest>>,
    intent_slots: BTreeSet<PathBuf>,
    retiring_paths: HashMap<PathBuf, BTreeSet<ContentDigest>>,
    retiring_keys: HashMap<PathBuf, BTreeSet<ContentDigest>>,
    intents_by_note: HashMap<NoteId, BTreeSet<ContentDigest>>,
    intents_by_identity: HashMap<ContentDigest, BTreeSet<ContentDigest>>,
    captures: HashMap<ContentDigest, ArchivedCapture>,
    captures_by_identity: HashMap<ContentDigest, BTreeSet<ContentDigest>>,
    captures_by_path: BTreeMap<PathBuf, BTreeSet<ContentDigest>>,
    capture_slots: BTreeSet<PathBuf>,
    captures_by_note: HashMap<NoteId, BTreeSet<ContentDigest>>,
    pub(crate) conflicts_dirty: bool,
    conflicts: BTreeMap<String, DiskConflict>,
    conflicts_by_key: BTreeMap<PathBuf, BTreeSet<String>>,
    pending_moves: HashMap<NoteId, BTreeMap<String, PendingMove>>,
    moves_by_path: HashMap<PathBuf, BTreeSet<NoteId>>,
    copies: BTreeMap<PathBuf, (PathBuf, DesiredFile)>,
}

// Only the worker holding the private data root's worker lock may open
// these journals. A temporary file has never become a committed record.
pub(crate) fn clear_unfinished_writes(dir: &Dir) -> io::Result<()> {
    let mut removed = false;
    for entry in dir.entries()? {
        let name = entry?.file_name();
        if let Some(key) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".vault-"))
            .and_then(|name| name.strip_suffix(".tmp"))
            && ContentDigest::parse_hex(key).is_ok()
        {
            dir.remove_file(name)?;
            removed = true;
        }
    }
    if removed {
        sync_dir(dir)?;
    }
    Ok(())
}

fn clear_unfinished_note_records(dir: &Dir) -> io::Result<()> {
    clear_unfinished_writes(dir)?;
    for entry in dir.entries()? {
        let name = entry?.file_name();
        let Some(key) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".mint-carrier"))
            .filter(|key| ContentDigest::parse_hex(key).is_ok())
        else {
            continue;
        };
        match dir.symlink_metadata(format!("{key}.mint")) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Make absence of the replay record durable before unlinking
                // the carrier, including after interrupted clear_mint.
                sync_dir(dir)?;
                dir.remove_file(name)?;
                sync_dir(dir)?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

impl Journal {
    pub fn open(private: &Dir, binding: &VaultBinding) -> io::Result<Self> {
        let space =
            open_private_state_dir(private, &format!("vault-notes-{}", binding.scope.space_id))?;
        let dir = open_private_state_dir(&space, &binding.generation.to_hex())?;
        clear_unfinished_writes(private)?;
        clear_unfinished_note_records(&dir)?;
        let mut journal = Self {
            dir,
            binding: binding.clone(),
            intents: BTreeMap::new(),
            intents_by_path: BTreeMap::new(),
            intent_slots: BTreeSet::new(),
            retiring_paths: HashMap::new(),
            retiring_keys: HashMap::new(),
            intents_by_note: HashMap::new(),
            intents_by_identity: HashMap::new(),
            captures: HashMap::new(),
            captures_by_identity: HashMap::new(),
            captures_by_path: BTreeMap::new(),
            capture_slots: BTreeSet::new(),
            captures_by_note: HashMap::new(),
            conflicts_dirty: true,
            conflicts: BTreeMap::new(),
            conflicts_by_key: BTreeMap::new(),
            pending_moves: HashMap::new(),
            moves_by_path: HashMap::new(),
            copies: BTreeMap::new(),
        };
        for (name, intent) in read_records::<Intent>(&journal.dir, "intent", MAX_ENTRY_BYTES)? {
            journal.check_scope(&intent)?;
            if name != format!("{}.intent", intent.id.to_hex()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "vault intent name mismatch",
                ));
            }
            journal.index_intent(&intent, true);
            journal.intents.insert(intent.id, intent);
        }
        for (name, capture) in
            read_records::<ArchivedCapture>(&journal.dir, "capture", MAX_ENTRY_BYTES)?
        {
            if name != format!("{}.capture", capture.operation.to_hex()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "vault capture name mismatch",
                ));
            }
            journal.index_capture(&capture, true);
            journal.captures.insert(capture.operation, capture);
        }
        for (name, issue) in
            read_records::<DiskConflict>(&journal.dir, "conflict", MAX_ENTRY_BYTES)?
        {
            if name != entry_name(issue.key(), "conflict") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "vault conflict name mismatch",
                ));
            }
            let path = issue.key().to_owned();
            journal
                .conflicts_by_key
                .entry(watcher_key(Path::new(&path)))
                .or_default()
                .insert(path.clone());
            journal.conflicts.insert(path, issue);
        }
        for (name, record) in read_records::<PendingMove>(&journal.dir, "move", MAX_ENTRY_BYTES)? {
            if name != record.name() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "vault move name mismatch",
                ));
            }
            journal.index_move(&record, true);
            journal
                .pending_moves
                .entry(record.note.clone())
                .or_default()
                .insert(name, record);
        }
        for (name, (path, desired)) in
            read_records::<(PathBuf, DesiredFile)>(&journal.dir, "copy", MAX_ENTRY_BYTES)?
        {
            let key = watcher_key(&path);
            if name != entry_name(key.to_string_lossy().as_ref(), "copy") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "vault conflict copy name mismatch",
                ));
            }
            validate_desired_ancestors(&path, &desired)?;
            journal.copies.insert(key, (path, desired));
        }
        Ok(journal)
    }

    /// Validate all prior-generation journal directories before replacing the
    /// active SQL vault binding so a corrupt prior intent never orphans the
    /// previous binding.
    pub fn validate_prior_generations(
        private: &Dir,
        scope: &HistoryScope,
        current_generation: Option<ContentDigest>,
    ) -> io::Result<()> {
        let space_name = format!("vault-notes-{}", scope.space_id);
        let space =
            match open_existing_private_state_dir(private, std::ffi::OsStr::new(&space_name)) {
                Ok(dir) => dir,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
        for entry in space.entries()? {
            let name = entry?.file_name();
            let Some(generation) = name.to_str().and_then(|s| ContentDigest::parse_hex(s).ok())
            else {
                continue;
            };
            if current_generation == Some(generation) {
                continue;
            }
            let dir = open_existing_private_state_dir(&space, &name)?;
            for (record_name, capture) in
                read_records::<ArchivedCapture>(&dir, "capture", MAX_ENTRY_BYTES)?
            {
                validate_prior_capture(&record_name, &capture)?;
            }
            for (record_name, intent) in read_records::<Intent>(&dir, "intent", MAX_ENTRY_BYTES)? {
                validate_prior_intent(scope, generation, &record_name, &intent)?;
            }
        }
        Ok(())
    }

    /// Rebinding invalidates mutation authority, not the evidence that a
    /// previous conversion displaced a plaintext file. Keep its ownership
    /// for receipt replay even when its file identity is already fenced.
    /// An ordinary publication can have installed a second copy before
    /// conversion took over. Its note must be checked against the purge fence.
    pub fn prior_displacements(&self, private: &Dir) -> io::Result<PriorDisplacements> {
        let space_name = format!("vault-notes-{}", self.binding.scope.space_id);
        let space = open_existing_private_state_dir(private, std::ffi::OsStr::new(&space_name))?;
        let mut prior = PriorDisplacements::default();
        for entry in space.entries()? {
            let name = entry?.file_name();
            let Some(generation) = name.to_str().and_then(|s| ContentDigest::parse_hex(s).ok())
            else {
                continue;
            };
            if generation == self.binding.generation {
                continue;
            }
            let dir = open_existing_private_state_dir(&space, &name)?;
            clear_unfinished_note_records(&dir)?;
            for (record_name, capture) in
                read_records::<ArchivedCapture>(&dir, "capture", MAX_ENTRY_BYTES)?
            {
                validate_prior_capture(&record_name, &capture)?;
                prior.record_owner(&capture.owner);
                let owner = match capture.owner {
                    CaptureOwner::Conversion { .. } => None,
                    CaptureOwner::Note(note) => Some(note),
                };
                prior
                    .by_file
                    .entry(capture.expected.identity)
                    .or_default()
                    .push(owner);
            }
            for (record_name, intent) in read_records::<Intent>(&dir, "intent", MAX_ENTRY_BYTES)? {
                validate_prior_intent(&self.binding.scope, generation, &record_name, &intent)?;
                match &intent.action {
                    Action::Withdraw { owner, .. } => prior.record_owner(owner),
                    Action::Publish(action) if action.purpose == PublishPurpose::Conversion => {
                        prior.conversions.insert(action.desired.note.clone());
                    }
                    Action::Publish(action) if action.purpose == PublishPurpose::Note => {
                        prior.notes.insert(action.desired.note.clone());
                    }
                    _ => {}
                }
                for (stamp, owner) in intent.witnesses() {
                    prior
                        .by_file
                        .entry(stamp.identity)
                        .or_default()
                        .push(owner.cloned());
                }
            }
        }
        Ok(prior)
    }

    pub fn plan_intent(&mut self, target: PathBuf, action: Action) -> io::Result<Intent> {
        crate::filesystem::validate_relative_path(&target)?;
        let intent = Intent {
            scope: self.binding.scope.clone(),
            generation: self.binding.generation,
            id: random_digest()?,
            target,
            action,
            disposing: false,
        };
        crate::publication::slot(&intent)?;
        if serde_json::to_vec(&intent)?.len() as u64 + STAGED_STAMP_HEADROOM > MAX_ENTRY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidFilename,
                "vault publication paths exceed the journal limit",
            ));
        }
        self.save_intent(&intent)?;
        Ok(intent)
    }

    pub fn save_intent(&mut self, intent: &Intent) -> io::Result<()> {
        self.check_scope(intent)?;
        self.write(&format!("{}.intent", intent.id.to_hex()), intent)?;
        if let Some(old) = self.intents.remove(&intent.id) {
            self.index_intent(&old, false);
        }
        self.index_intent(intent, true);
        self.intents.insert(intent.id, intent.clone());
        Ok(())
    }

    pub fn finish_intent(&mut self, intent: &Intent) -> io::Result<()> {
        self.check_scope(intent)?;
        self.remove(&format!("{}.intent", intent.id.to_hex()))?;
        if let Some(old) = self.intents.remove(&intent.id) {
            self.index_intent(&old, false);
        }
        Ok(())
    }

    fn index_intent(&mut self, intent: &Intent, insert: bool) {
        let path = watcher_key(&intent.target);
        index_path(&mut self.intents_by_path, path, intent.id, insert);
        if let Ok(slot) = crate::publication::slot(intent) {
            let slot_key = watcher_key(&slot);
            if insert {
                self.intent_slots.insert(slot_key);
            } else {
                self.intent_slots.remove(&slot_key);
            }
        }
        if let Action::Publish(action) = &intent.action
            && let Some((path, _)) = &action.retire
        {
            index(&mut self.retiring_paths, path.clone(), intent.id, insert);
            index(
                &mut self.retiring_keys,
                watcher_key(path),
                intent.id,
                insert,
            );
        }
        match &intent.action {
            Action::Publish(action) => {
                index(
                    &mut self.intents_by_note,
                    action.desired.note.clone(),
                    intent.id,
                    insert,
                );
            }
            Action::Withdraw { owner, .. } => {
                for note in owner.notes() {
                    index(&mut self.intents_by_note, note.clone(), intent.id, insert);
                }
            }
        }
        for (stamp, _) in intent.witnesses() {
            index(
                &mut self.intents_by_identity,
                file_identity(&stamp.identity),
                intent.id,
                insert,
            );
        }
    }

    pub fn intents(&self) -> impl Iterator<Item = &Intent> {
        self.intents.values()
    }

    pub fn intent(&self, id: ContentDigest) -> Option<&Intent> {
        self.intents.get(&id)
    }

    pub fn intents_at<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a Intent> {
        self.intents_by_path
            .get(&watcher_key(path))
            .into_iter()
            .flatten()
            .map(|id| &self.intents[id])
            .filter(move |intent| intent.target == path)
    }

    pub fn intents_for_key(&self, path: &Path) -> impl Iterator<Item = &Intent> {
        self.intents_by_path
            .get(&watcher_key(path))
            .into_iter()
            .flatten()
            .map(|id| &self.intents[id])
    }

    pub fn intents_under(&self, paths: &std::collections::HashSet<PathBuf>) -> (Vec<&Intent>, u64) {
        let minimal = minimal_watcher_prefixes(paths);
        let mut visited = 0u64;
        let mut ids = BTreeSet::new();
        for key in minimal {
            for (_, bucket) in self
                .intents_by_path
                .range(key.clone()..)
                .take_while(|(target, _)| target.starts_with(&key))
            {
                visited += bucket.len() as u64;
                ids.extend(bucket.iter().copied());
            }
        }
        (
            ids.into_iter().map(|id| &self.intents[&id]).collect(),
            visited,
        )
    }

    pub fn has_slot_under(&self, paths: &std::collections::HashSet<PathBuf>) -> (bool, u64) {
        if self.intent_slots.is_empty() || paths.is_empty() {
            return (false, 0);
        }
        for key in minimal_watcher_prefixes(paths) {
            if self
                .intent_slots
                .range(key.clone()..)
                .next()
                .is_some_and(|slot| slot.starts_with(&key))
            {
                return (true, 1);
            }
        }
        (false, 0)
    }

    pub fn retiring_intents_for_key(&self, path: &Path) -> impl Iterator<Item = &Intent> {
        self.retiring_keys
            .get(&watcher_key(path))
            .into_iter()
            .flatten()
            .map(|id| &self.intents[id])
    }

    pub fn blocks_input(&self, path: &Path) -> bool {
        self.intents_for_key(path).next().is_some()
            || self.retiring_keys.contains_key(&watcher_key(path))
    }

    pub fn intents_for_note(&self, note: &NoteId) -> impl Iterator<Item = &Intent> {
        self.intents_by_note
            .get(note)
            .into_iter()
            .flatten()
            .map(|id| &self.intents[id])
    }

    pub fn has_pending_copy(&self, note: &NoteId) -> bool {
        self.intents_for_note(note).any(|intent| {
            matches!(
                &intent.action,
                Action::Publish(action) if action.purpose == PublishPurpose::ConflictCopy
            )
        })
    }

    pub fn intents_with_identity(&self, identity: ContentDigest) -> impl Iterator<Item = &Intent> {
        self.intents_by_identity
            .get(&identity)
            .into_iter()
            .flatten()
            .map(|id| &self.intents[id])
    }

    pub fn intent_owners(&self, identity: FileIdentity) -> impl Iterator<Item = Option<&NoteId>> {
        self.intents_with_identity(file_identity(&identity))
            .flat_map(Intent::witnesses)
            .filter(move |(stamp, _)| stamp.identity == identity)
            .map(|(_, owner)| owner)
    }

    pub fn independent_withdrawals(&self) -> Vec<Intent> {
        self.intents()
            .filter(|intent| self.is_independent_withdrawal(intent))
            .cloned()
            .collect()
    }

    pub fn is_independent_withdrawal(&self, intent: &Intent) -> bool {
        matches!(intent.action, Action::Withdraw { .. })
            && !self.retiring_paths.contains_key(&intent.target)
    }

    pub fn set_conflict(&mut self, issue: DiskConflict) -> io::Result<()> {
        if self.conflicts.get(issue.key()) != Some(&issue) {
            self.write(&entry_name(issue.key(), "conflict"), &issue)?;
            let path = issue.key().to_owned();
            self.conflicts_by_key
                .entry(watcher_key(Path::new(&path)))
                .or_default()
                .insert(path.clone());
            self.conflicts.insert(path, issue);
            self.conflicts_dirty = true;
        }
        Ok(())
    }

    pub fn clear_conflict(&mut self, path: &str) -> io::Result<bool> {
        if !self.conflicts.contains_key(path) {
            return Ok(false);
        }
        self.remove(&entry_name(path, "conflict"))?;
        self.conflicts.remove(path);
        self.conflicts_dirty = true;
        let key = watcher_key(Path::new(path));
        if let Some(paths) = self.conflicts_by_key.get_mut(&key) {
            paths.remove(path);
            if paths.is_empty() {
                self.conflicts_by_key.remove(&key);
            }
        }
        Ok(true)
    }

    pub fn conflicts(&self) -> &BTreeMap<String, DiskConflict> {
        &self.conflicts
    }

    pub fn conflicts_for_key(&self, path: &Path) -> impl Iterator<Item = &DiskConflict> {
        self.conflicts_by_key
            .get(&watcher_key(path))
            .into_iter()
            .flatten()
            .filter_map(|raw| self.conflicts.get(raw))
    }

    pub fn conflicts_in_subtree(&self, path: &Path) -> impl Iterator<Item = &DiskConflict> {
        let prefix = watcher_key(path);
        self.conflicts_by_key
            .range(prefix.clone()..)
            .take_while(move |(key, _)| key.starts_with(&prefix))
            .flat_map(|(_, paths)| paths.iter())
            .filter_map(|raw| self.conflicts.get(raw))
    }

    pub fn conflicts_under(&self, directory: &Path) -> impl Iterator<Item = &DiskConflict> {
        let prefix = watcher_key(directory);
        let match_prefix = prefix.clone();
        self.conflicts_by_key
            .range(prefix.clone()..)
            .take_while(move |(key, _)| key.starts_with(&match_prefix))
            .filter(move |(key, _)| prefix.as_os_str().is_empty() || **key != prefix)
            .flat_map(|(_, paths)| paths.iter())
            .filter_map(|raw| self.conflicts.get(raw))
    }

    pub fn has_conflict_under(&self, directory: &Path) -> bool {
        self.conflicts_under(directory).next().is_some()
    }

    pub fn record_conflict_copy(&mut self, path: &Path, desired: &DesiredFile) -> io::Result<()> {
        validate_desired_ancestors(path, desired)?;
        let key = watcher_key(path);
        self.write(
            &entry_name(key.to_string_lossy().as_ref(), "copy"),
            &(path, desired),
        )?;
        self.copies.insert(key, (path.to_owned(), desired.clone()));
        Ok(())
    }

    pub fn is_conflict_copy(&self, path: &Path) -> bool {
        self.copies.contains_key(&watcher_key(path))
    }

    pub fn has_conflict_copy(&self, path: &Path, desired: &DesiredFile) -> bool {
        self.copies
            .get(&watcher_key(path))
            .is_some_and(|(_, stored)| stored == desired)
    }

    pub fn clear_conflict_copy(&mut self, path: &Path) -> io::Result<()> {
        let key = watcher_key(path);
        if self.copies.contains_key(&key) {
            self.remove(&entry_name(key.to_string_lossy().as_ref(), "copy"))?;
            self.copies.remove(&key);
        }
        Ok(())
    }

    pub fn copy_paths(&self) -> impl Iterator<Item = &Path> {
        self.copies.values().map(|(path, _)| path.as_path())
    }

    pub fn copies_under(&self, prefix: &Path) -> impl Iterator<Item = &Path> {
        let prefix = watcher_key(prefix);
        self.copies
            .range(prefix.clone()..)
            .take_while(move |(key, _)| key.starts_with(&prefix))
            .map(|(_, (path, _))| path.as_path())
    }

    pub fn remember_conversion(&self, note: &NoteId, name: &ConversionName) -> io::Result<()> {
        self.write(&entry_name(note.as_str(), "conversion-name"), name)
    }

    pub fn conversion_name(&self, note: &NoteId) -> io::Result<Option<ConversionName>> {
        let name = entry_name(note.as_str(), "conversion-name");
        match read_record(&self.dir, &name, MAX_ENTRY_BYTES) {
            Ok(record) => Ok(Some(record)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn clear_conversion_name(&self, note: &NoteId) -> io::Result<()> {
        self.remove(&entry_name(note.as_str(), "conversion-name"))
    }

    // A cold Trash or an interrupted chain of conversions can drop an SQL
    // owner without ever exposing that ID to the publication feed. A full
    // seed has all bindings, even when some disk paths are unreadable.
    pub fn prune_detached_paths<'a>(
        &mut self,
        live: impl Iterator<Item = &'a VaultObservation>,
        conversion_sources: impl Iterator<Item = &'a NoteId>,
    ) -> io::Result<()> {
        let mut names = HashSet::new();
        for entry in self.dir.entries()? {
            let name = entry?.file_name();
            if let Some(key) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".conversion-name"))
                && let Ok(id) = ContentDigest::parse_hex(key)
            {
                names.insert(id);
            }
        }
        if self.pending_moves.is_empty() && names.is_empty() {
            return Ok(());
        }
        let mut live_by_note = HashMap::new();
        for entry in live {
            if !names.is_empty() {
                names.remove(&digest(entry.note.as_str().as_bytes()));
            }
            live_by_note.insert(
                entry.note.clone(),
                (PathBuf::from(&entry.path.relative), entry.file.identity),
            );
        }
        for note in self.intents_by_note.keys() {
            if !names.is_empty() {
                names.remove(&digest(note.as_str().as_bytes()));
            }
        }
        for note in conversion_sources {
            if !names.is_empty() {
                names.remove(&digest(note.as_str().as_bytes()));
            }
        }
        let move_notes: Vec<_> = self.pending_moves.keys().cloned().collect();
        for note in move_notes {
            if self.intents_by_note.contains_key(&note) {
                continue;
            }
            match live_by_note.get(&note) {
                Some((source, identity)) => {
                    self.retain_moves(&note, |record| {
                        record.source == *source && record.identity == *identity
                    })?;
                }
                None => self.clear_move(&note)?,
            }
        }
        for id in names {
            self.remove(&format!("{}.conversion-name", id.to_hex()))?;
        }
        Ok(())
    }

    pub fn moves_at(
        &self,
        paths: &std::collections::HashSet<PathBuf>,
    ) -> impl Iterator<Item = &PendingMove> {
        let notes: BTreeSet<_> = paths
            .iter()
            .flat_map(|path| {
                self.moves_by_path
                    .get(&watcher_key(path))
                    .into_iter()
                    .flatten()
            })
            .collect();
        notes
            .into_iter()
            .flat_map(|note| self.pending_moves[note].values())
    }

    pub fn moves_for(&self, note: &NoteId) -> impl Iterator<Item = &PendingMove> {
        self.pending_moves
            .get(note)
            .into_iter()
            .flat_map(|records| records.values())
    }

    fn index_move(&mut self, record: &PendingMove, insert: bool) {
        for path in [&record.source, &record.target] {
            index(
                &mut self.moves_by_path,
                watcher_key(path),
                record.note.clone(),
                insert,
            );
        }
    }

    pub fn save_move(&mut self, record: &PendingMove) -> io::Result<()> {
        let name = record.name();
        if !self
            .pending_moves
            .get(&record.note)
            .is_some_and(|records| records.contains_key(&name))
        {
            self.write(&name, record)?;
            self.index_move(record, true);
            self.pending_moves
                .entry(record.note.clone())
                .or_default()
                .insert(name, record.clone());
        }
        Ok(())
    }

    pub fn clear_move(&mut self, note: &NoteId) -> io::Result<()> {
        self.retain_moves(note, |_| false)
    }

    pub fn retain_moves(
        &mut self,
        note: &NoteId,
        keep: impl Fn(&PendingMove) -> bool,
    ) -> io::Result<()> {
        let Some(records) = self.pending_moves.get(note) else {
            return Ok(());
        };
        let obsolete: Vec<_> = records
            .iter()
            .filter(|(_, record)| !keep(record))
            .map(|(name, _)| name.clone())
            .collect();
        if obsolete.is_empty() {
            return Ok(());
        }
        for name in &obsolete {
            self.remove(name)?;
        }
        // The source key may be shared by multiple targets. Rebuild this
        // note's index entries so removing one cannot hide another.
        let mut records = self
            .pending_moves
            .remove(note)
            .expect("moves for this note");
        for name in obsolete {
            if let Some(record) = records.remove(&name) {
                self.index_move(&record, false);
            }
        }
        if !records.is_empty() {
            for record in records.values() {
                self.index_move(record, true);
            }
            self.pending_moves.insert(note.clone(), records);
        }
        Ok(())
    }

    pub fn save_mint(&self, prepared: &PendingMint, carrier: &str) -> io::Result<()> {
        if carrier.len() > crate::publication::MAX_NOTE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "conversion carrier exceeds byte limit",
            ));
        }
        let key = prepared.key.as_str();
        write_bytes(
            &self.dir,
            &entry_name(key, "mint-carrier"),
            carrier.as_bytes(),
        )?;
        self.write(&entry_name(key, "mint"), prepared)
    }

    pub fn mint_carrier(&self, key: &CommandKey) -> io::Result<String> {
        let mut settings = OpenOptions::new();
        settings.read(true).follow(FollowSymlinks::No);
        let file = self
            .dir
            .open_with(entry_name(key.as_str(), "mint-carrier"), &settings)?;
        let maximum = crate::publication::MAX_NOTE_BYTES as u64;
        let mut carrier = String::new();
        file.take(maximum + 1).read_to_string(&mut carrier)?;
        if carrier.len() as u64 > maximum {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "conversion carrier exceeds byte limit",
            ));
        }
        Ok(carrier)
    }

    pub fn mint(&self, key: &CommandKey) -> io::Result<Option<PendingMint>> {
        let name = entry_name(key.as_str(), "mint");
        match read_record::<PendingMint>(&self.dir, &name, MAX_ENTRY_BYTES) {
            Ok(prepared) if &prepared.key == key => Ok(Some(prepared)),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "vault conversion name mismatch",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn mints(&self) -> io::Result<Vec<PendingMint>> {
        read_records::<PendingMint>(&self.dir, "mint", MAX_ENTRY_BYTES)?
            .into_iter()
            .map(|(name, prepared)| {
                if name == entry_name(prepared.key.as_str(), "mint") {
                    Ok(prepared)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "vault conversion name mismatch",
                    ))
                }
            })
            .collect()
    }

    pub fn clear_mint(&self, key: &CommandKey) -> io::Result<()> {
        // A crash between removals may leave ciphertext without a record.
        // Removal of the replay record must be durable before its carrier goes.
        match self.dir.remove_file(entry_name(key.as_str(), "mint")) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        sync_dir(&self.dir)?;
        self.remove(&entry_name(key.as_str(), "mint-carrier"))
    }

    pub fn set_capture(&mut self, capture: ArchivedCapture) -> io::Result<()> {
        if self.captures.get(&capture.operation) == Some(&capture) {
            return Ok(());
        }
        self.write(&format!("{}.capture", capture.operation.to_hex()), &capture)?;
        if let Some(old) = self.captures.remove(&capture.operation) {
            self.index_capture(&old, false);
        }
        self.index_capture(&capture, true);
        self.captures.insert(capture.operation, capture);
        self.conflicts_dirty = true;
        Ok(())
    }

    fn index_capture(&mut self, capture: &ArchivedCapture, insert: bool) {
        for note in capture.owner.notes() {
            index(
                &mut self.captures_by_note,
                note.clone(),
                capture.operation,
                insert,
            );
        }
        index(
            &mut self.captures_by_identity,
            file_identity(&capture.expected.identity),
            capture.operation,
            insert,
        );
        index_path(
            &mut self.captures_by_path,
            watcher_key(&capture.target),
            capture.operation,
            insert,
        );
        if capture.unlocated || !capture.parked {
            let slot = watcher_key(&capture.slot);
            if insert {
                self.capture_slots.insert(slot);
            } else {
                self.capture_slots.remove(&slot);
            }
        }
    }

    pub fn capture_touched(&self, paths: &HashSet<PathBuf>, include_targets: bool) -> bool {
        if self.capture_slots.is_empty() && (!include_targets || self.captures_by_path.is_empty()) {
            return false;
        }
        minimal_watcher_prefixes(paths).into_iter().any(|key| {
            self.capture_slots
                .range(key.clone()..)
                .next()
                .is_some_and(|p| p.starts_with(&key))
                || (include_targets
                    && self
                        .captures_by_path
                        .range(key.clone()..)
                        .next()
                        .is_some_and(|(p, _)| p.starts_with(&key)))
        })
    }

    pub fn clear_capture(&mut self, operation: ContentDigest) -> io::Result<()> {
        self.remove(&format!("{}.capture", operation.to_hex()))?;
        if let Some(old) = self.captures.remove(&operation) {
            self.conflicts_dirty = true;
            self.index_capture(&old, false);
        }
        Ok(())
    }

    pub fn captures(&self) -> &HashMap<ContentDigest, ArchivedCapture> {
        &self.captures
    }

    pub fn captures_for_note(&self, note: &NoteId) -> impl Iterator<Item = &ArchivedCapture> {
        self.captures_by_note
            .get(note)
            .into_iter()
            .flatten()
            .map(|id| &self.captures[id])
    }

    pub fn has_capture_identity(&self, identity: FileIdentity) -> bool {
        self.captures_by_identity
            .contains_key(&file_identity(&identity))
    }

    pub fn captures_for_key(&self, path: &Path) -> impl Iterator<Item = &ArchivedCapture> {
        self.captures_by_path
            .get(&watcher_key(path))
            .into_iter()
            .flatten()
            .map(|id| &self.captures[id])
    }

    pub fn captures_with_identity(
        &self,
        identity: ContentDigest,
    ) -> impl Iterator<Item = &ArchivedCapture> {
        self.captures_by_identity
            .get(&identity)
            .into_iter()
            .flatten()
            .map(|id| &self.captures[id])
    }

    // A private entry observed on replay disproves a completed unlink.
    // Revoke the old marker before any later SQL or filesystem work can
    // lose that observation. Windows can still have a delete pending.
    #[cfg(unix)]
    pub fn revalidate_disposals(&mut self, vault: &crate::filesystem::VaultDir) -> io::Result<()> {
        let mut pending = Vec::new();
        for intent in self.intents.values().filter(|intent| intent.disposing) {
            if let Ok(slot) = crate::publication::slot(intent) {
                pending.push((intent.id, slot));
            }
        }
        pending.extend(
            self.captures
                .values()
                .filter(|c| c.disposing)
                .map(|c| (c.operation, c.slot.clone())),
        );
        for (operation, slot) in pending {
            if !matches!(vault.recovered_capture(&slot), Ok(None)) {
                self.set_disposing(operation, false)?;
            }
        }
        Ok(())
    }

    pub fn set_disposing(&mut self, operation: ContentDigest, disposing: bool) -> io::Result<()> {
        if let Some(intent) = self
            .intent(operation)
            .filter(|intent| intent.disposing != disposing)
        {
            let mut intent = intent.clone();
            intent.disposing = disposing;
            self.save_intent(&intent)?;
        }
        if let Some(capture) = self
            .captures
            .get(&operation)
            .filter(|capture| capture.disposing != disposing)
        {
            let mut capture = capture.clone();
            capture.disposing = disposing;
            self.set_capture(capture)?;
        }
        Ok(())
    }

    pub fn is_disposing(&self, operation: ContentDigest) -> bool {
        self.intent(operation)
            .is_some_and(|intent| intent.disposing)
            || self
                .captures
                .get(&operation)
                .is_some_and(|capture| capture.disposing)
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        match self.dir.remove_file(name) {
            Ok(()) => sync_dir(&self.dir),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn check_scope(&self, intent: &Intent) -> io::Result<()> {
        if intent.scope != self.binding.scope || intent.generation != self.binding.generation {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stale vault publication",
            ));
        }
        if let Action::Publish(action) = &intent.action {
            validate_desired_ancestors(&intent.target, &action.desired)?;
        }
        Ok(())
    }

    fn write<T: Serialize>(&self, name: &str, record: &T) -> io::Result<()> {
        write_record(&self.dir, name, record, MAX_ENTRY_BYTES)
    }
}

fn validate_prior_capture(name: &str, capture: &ArchivedCapture) -> io::Result<()> {
    if name != format!("{}.capture", capture.operation.to_hex()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vault capture name mismatch",
        ));
    }
    Ok(())
}

fn validate_prior_intent(
    scope: &HistoryScope,
    generation: ContentDigest,
    name: &str,
    intent: &Intent,
) -> io::Result<()> {
    if intent.scope.space_id != scope.space_id || intent.generation != generation {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "stale vault publication",
        ));
    }
    if name != format!("{}.intent", intent.id.to_hex()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vault intent name mismatch",
        ));
    }
    if let Action::Publish(action) = &intent.action {
        validate_desired_ancestors(&intent.target, &action.desired)?;
    }
    Ok(())
}

fn validate_desired_ancestors(target: &Path, desired: &DesiredFile) -> io::Result<()> {
    let depth = target.parent().map_or(0, |p| p.components().count());
    if depth > notarium_core::model::MAX_FOLDER_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vault ancestor depth exceeds limit",
        ));
    }
    if desired.ancestors.len() != depth {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vault ancestor depth mismatch",
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(desired.ancestors.len());
    if !desired.ancestors.iter().all(|folder| seen.insert(folder)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vault duplicate ancestor folder",
        ));
    }
    Ok(())
}

fn minimal_watcher_prefixes(paths: &std::collections::HashSet<PathBuf>) -> Vec<PathBuf> {
    let mut prefixes: Vec<PathBuf> = paths.iter().map(|path| watcher_key(path)).collect();
    prefixes.sort_unstable();
    let mut minimal: Vec<PathBuf> = Vec::with_capacity(prefixes.len());
    for key in prefixes {
        if !minimal.last().is_some_and(|prior| key.starts_with(prior)) {
            minimal.push(key);
        }
    }
    minimal
}

fn index_path(
    paths: &mut BTreeMap<PathBuf, BTreeSet<ContentDigest>>,
    path: PathBuf,
    id: ContentDigest,
    insert: bool,
) {
    if insert {
        paths.entry(path).or_default().insert(id);
    } else if let Some(ids) = paths.get_mut(&path) {
        ids.remove(&id);
        if ids.is_empty() {
            paths.remove(&path);
        }
    }
}

fn index<K: Eq + std::hash::Hash, I: Ord>(
    index: &mut HashMap<K, BTreeSet<I>>,
    key: K,
    id: I,
    insert: bool,
) {
    if insert {
        index.entry(key).or_default().insert(id);
    } else if let Some(ids) = index.get_mut(&key) {
        ids.remove(&id);
        if ids.is_empty() {
            index.remove(&key);
        }
    }
}

pub(crate) fn write_record(
    dir: &Dir,
    name: &str,
    record: &impl Serialize,
    limit: u64,
) -> io::Result<()> {
    // Never replace a recoverable record with one that cannot be reopened.
    let bytes = serde_json::to_vec(record)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "vault journal entry exceeds its read limit",
        ));
    }
    write_bytes(dir, name, &bytes)
}

fn write_bytes(dir: &Dir, name: &str, bytes: &[u8]) -> io::Result<()> {
    let temporary = format!(".vault-{}.tmp", random_digest()?.to_hex());
    let mut file = create_private_file(dir, OsStr::new(&temporary), false)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        dir.rename(&temporary, dir, name)?;
        sync_dir(dir)
    })();
    if result.is_err() {
        let _ = dir.remove_file(&temporary);
    }
    result
}

pub(crate) fn read_records<T: serde::de::DeserializeOwned>(
    dir: &Dir,
    extension: &str,
    max_entry_bytes: u64,
) -> io::Result<Vec<(String, T)>> {
    let mut records = Vec::new();
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        if Path::new(&name).extension().and_then(|s| s.to_str()) != Some(extension) {
            continue;
        }
        let name = name.into_string().map_err(|_| io::ErrorKind::InvalidData)?;
        let record = read_record(dir, &name, max_entry_bytes)?;
        records.push((name, record));
    }
    Ok(records)
}

pub(crate) fn read_record<T: serde::de::DeserializeOwned>(
    dir: &Dir,
    name: &str,
    limit: u64,
) -> io::Result<T> {
    let mut settings = OpenOptions::new();
    settings.read(true).follow(FollowSymlinks::No);
    let file = dir.open_with(name, &settings)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid vault journal entry",
        ));
    }
    Ok(serde_json::from_reader(file.take(limit))?)
}
fn entry_name(key: &str, extension: &str) -> String {
    format!("{}.{}", digest(key.as_bytes()).to_hex(), extension)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DiskConflict {
    pub path: String,
    pub reason: ConflictReason,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub preserved_path: Option<PathBuf>,
}

impl DiskConflict {
    // Both the wait for a copy and the completed copy belong to its own
    // name. The input can move during the wait or change after publication.
    pub(crate) fn key(&self) -> &str {
        if matches!(
            self.reason,
            ConflictReason::CiphertextConflict | ConflictReason::NameCollision
        ) && let Some(copy) = self.preserved_path.as_deref().and_then(Path::to_str)
        {
            return copy;
        }
        &self.path
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ConflictReason {
    UnsafePath,
    InvalidCarrier,
    ChangedWhilePublishing,
    CaptureUnverified,
    CanonicalDiverged,
    CiphertextConflict,
    NameCollision,
    ClaimedPurgedIdentity,
    UnresolvedPublication,
    ReservedMaterial,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_that_cannot_be_read_back_never_replaces_the_last_valid_record() {
        let temp = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        write_record(&dir, "state", &"ab", 4).unwrap();
        assert_eq!(
            write_record(&dir, "state", &"abc", 4).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(read_record::<String>(&dir, "state", 4).unwrap(), "ab");
    }

    #[cfg(unix)]
    fn binding() -> VaultBinding {
        use notarium_core::ids::{HistoryIncarnation, SpaceId, SpaceSeq};

        VaultBinding {
            scope: HistoryScope {
                space_id: SpaceId::from_bytes([1; 16]),
                incarnation: HistoryIncarnation::from_bytes([2; 16]),
            },
            root_identity: ContentDigest::from_bytes([3; 32]),
            generation: ContentDigest::from_bytes([4; 32]),
            cursor: SpaceSeq::ZERO,
        }
    }

    #[cfg(unix)]
    #[test]
    fn planning_rejects_an_oversized_slot_without_saving_an_intent() {
        let temp = tempfile::tempdir().unwrap();
        let private = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let mut journal = Journal::open(&private, &binding()).unwrap();
        let target = crate::filesystem::tests::oversized_slot_target();
        let note = NoteId::from_bytes([6; 16]);
        let expected = FileStamp {
            identity: FileIdentity { volume: 1, file: 2 },
            size: 10,
            mtime_ns: 1,
            digest: ContentDigest::from_bytes([5; 32]),
        };
        let publish = Action::Publish(Box::new(PublishAction {
            desired: DesiredFile {
                note: note.clone(),
                revision: RevisionId::from_bytes([7; 16]),
                ancestors: vec![],
                carrier_digest: expected.digest,
                disk_digest: expected.digest,
                conversion_path: None,
            },
            purpose: PublishPurpose::Note,
            expected: None,
            staged: None,
            retire: None,
            abandoned: false,
        }));
        let withdraw = Action::Withdraw {
            expected,
            owner: CaptureOwner::Note(note),
        };
        for action in [publish, withdraw] {
            let err = journal.plan_intent(target.clone(), action).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidFilename);
        }
        assert!(journal.intents().next().is_none());
        assert!(journal.dir.entries().unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_full_seed_prunes_only_detached_names_and_move_candidates() {
        use crate::paths::vault_path;
        use notarium_canonical::vault::VaultFileStamp;

        let temp = tempfile::tempdir().unwrap();
        let private = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let binding = binding();
        let mut journal = Journal::open(&private, &binding).unwrap();
        let active = NoteId::from_bytes([6; 16]);
        let moved_elsewhere = NoteId::from_bytes([9; 16]);
        let removed = NoteId::from_bytes([7; 16]);
        let identity = ContentDigest::from_bytes([8; 32]);
        for note in [&active, &moved_elsewhere, &removed] {
            let path = PathBuf::from(format!("{note}.md"));
            journal
                .remember_conversion(
                    note,
                    &ConversionName {
                        published: path.clone(),
                        canonical: "encrypted.md".into(),
                    },
                )
                .unwrap();
            journal
                .save_move(&PendingMove {
                    note: note.clone(),
                    source: path,
                    target: "renamed.md".into(),
                    identity,
                })
                .unwrap();
        }
        let make_obs = |note: &NoteId, rel: &str| VaultObservation {
            note: note.clone(),
            revision: RevisionId::from_bytes([1; 16]),
            path: vault_path(Path::new(rel)).unwrap(),
            ancestors: vec![],
            file: VaultFileStamp {
                identity,
                size: 10,
                mtime_seconds: 1,
                mtime_nanos: 0,
                digest: ContentDigest::from_bytes([5; 32]),
            },
            carrier_digest: ContentDigest::from_bytes([5; 32]),
        };
        let live = [
            make_obs(&active, &format!("{active}.md")),
            // Still active, but now published at a new path: old .move is stale.
            make_obs(&moved_elsewhere, "relocated.md"),
        ];
        journal
            .prune_detached_paths(live.iter(), std::iter::empty())
            .unwrap();
        drop(journal);
        let reopened = Journal::open(&private, &binding).unwrap();
        assert!(reopened.pending_moves.contains_key(&active));
        assert!(reopened.conversion_name(&active).unwrap().is_some());
        assert!(!reopened.pending_moves.contains_key(&moved_elsewhere));
        assert!(
            reopened
                .conversion_name(&moved_elsewhere)
                .unwrap()
                .is_some()
        );
        assert!(!reopened.pending_moves.contains_key(&removed));
        assert!(reopened.conversion_name(&removed).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn journal_reopen_reclaims_only_its_unfinished_writes() {
        let temp = tempfile::tempdir().unwrap();
        let private = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let binding = binding();
        let journal = Journal::open(&private, &binding).unwrap();
        let temporary = format!(".vault-{}.tmp", random_digest().unwrap().to_hex());
        journal
            .dir
            .write(&temporary, b"partial ciphertext")
            .unwrap();
        journal.dir.write(".unknown.tmp", b"unrelated").unwrap();
        drop(journal);
        let reopened = Journal::open(&private, &binding).unwrap();
        assert!(!reopened.dir.exists(temporary));
        assert_eq!(reopened.dir.read(".unknown.tmp").unwrap(), b"unrelated");

        let temporary = format!(".vault-{}.tmp", random_digest().unwrap().to_hex());
        reopened.dir.write(&temporary, b"prior ciphertext").unwrap();
        let orphan = format!("{}.mint-carrier", random_digest().unwrap().to_hex());
        let saved = random_digest().unwrap().to_hex();
        let paired = format!("{saved}.mint-carrier");
        reopened.dir.write(&orphan, b"uncommitted").unwrap();
        reopened.dir.write(&paired, b"required").unwrap();
        reopened
            .dir
            .write(format!("{saved}.mint"), b"pending")
            .unwrap();
        reopened
            .dir
            .write("other.mint-carrier", b"unrelated")
            .unwrap();
        let rebound = VaultBinding {
            generation: random_digest().unwrap(),
            ..binding
        };
        Journal::open(&private, &rebound)
            .unwrap()
            .prior_displacements(&private)
            .unwrap();
        assert!(!reopened.dir.exists(temporary));
        assert!(!reopened.dir.exists(orphan));
        assert_eq!(reopened.dir.read(paired).unwrap(), b"required");
        assert_eq!(
            reopened.dir.read("other.mint-carrier").unwrap(),
            b"unrelated"
        );
        assert_eq!(reopened.dir.read(".unknown.tmp").unwrap(), b"unrelated");
    }

    #[cfg(unix)]
    #[test]
    fn intents_under_coalesces_overlapping_and_case_aliased_prefixes() {
        use std::collections::HashSet;

        let temp = tempfile::tempdir().unwrap();
        let private = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let binding = binding();
        let mut journal = Journal::open(&private, &binding).unwrap();
        let stamp = FileStamp {
            identity: FileIdentity { volume: 1, file: 1 },
            size: 10,
            mtime_ns: 1,
            digest: ContentDigest::from_bytes([5; 32]),
        };
        for index in 0..8u8 {
            journal
                .plan_intent(
                    PathBuf::from(format!("Notes/sub/doc-{index}.md")),
                    Action::Withdraw {
                        expected: stamp.clone(),
                        owner: CaptureOwner::Note(NoteId::from_bytes([index + 10; 16])),
                    },
                )
                .unwrap();
        }
        let dirty: HashSet<PathBuf> = [
            "Notes",
            "notes",
            "NOTES/sub",
            "notes/sub/doc-0.md",
            "notes/sub/doc-1.md",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        let (found, visited) = journal.intents_under(&dirty);
        assert_eq!(found.len(), 8);
        assert_eq!(visited, 8);
    }

    #[cfg(unix)]
    #[test]
    fn conflicts_under_and_in_subtree_normalize_case_and_unicode_keys() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let private = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let binding = binding();
        let mut journal = Journal::open(&private, &binding).unwrap();
        journal
            .set_conflict(DiskConflict {
                path: "Notes/doc.md".into(),
                reason: ConflictReason::UnresolvedPublication,
                preserved_path: None,
            })
            .unwrap();
        journal
            .set_conflict(DiskConflict {
                path: "Notes2/other.md".into(),
                reason: ConflictReason::UnresolvedPublication,
                preserved_path: None,
            })
            .unwrap();
        journal
            .set_conflict(DiskConflict {
                path: "Caf\u{00e9}/menu.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: None,
            })
            .unwrap();
        let notes_hits: Vec<_> = journal
            .conflicts_under(Path::new("notes"))
            .map(|c| c.path.as_str())
            .collect();
        assert_eq!(notes_hits, vec!["Notes/doc.md"]);
        let exact_hits: Vec<_> = journal
            .conflicts_in_subtree(Path::new("notes/doc.md"))
            .map(|c| c.path.as_str())
            .collect();
        assert_eq!(exact_hits, vec!["Notes/doc.md"]);
        let unicode_hits: Vec<_> = journal
            .conflicts_under(Path::new("Cafe\u{0301}"))
            .map(|c| c.path.as_str())
            .collect();
        assert_eq!(unicode_hits, vec!["Caf\u{00e9}/menu.md"]);
        // Also verify journal files were written with 0600 permissions.
        let space_dir = temp
            .path()
            .join(format!("vault-notes-{}", binding.scope.space_id))
            .join(binding.generation.to_hex());
        for entry in std::fs::read_dir(&space_dir).unwrap() {
            let entry = entry.unwrap();
            let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode,
                0o600,
                "journal file {:?} must have mode 0600",
                entry.path()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn journal_open_rejects_conflict_name_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        let private = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let binding = binding();
        let journal = Journal::open(&private, &binding).unwrap();
        let issue = DiskConflict {
            path: "real.md".into(),
            reason: ConflictReason::NameCollision,
            preserved_path: None,
        };
        write_record(
            &journal.dir,
            &entry_name("wrong.md", "conflict"),
            &issue,
            MAX_ENTRY_BYTES,
        )
        .unwrap();
        drop(journal);
        let err = match Journal::open(&private, &binding) {
            Ok(_) => panic!("mismatched conflict filename must fail to open"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn conflict_copy_spelling_update_replaces_single_journal_file() {
        let temp = tempfile::tempdir().unwrap();
        let private = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let binding = binding();
        let mut journal = Journal::open(&private, &binding).unwrap();
        let journal_dir = temp
            .path()
            .join(format!("vault-notes-{}", binding.scope.space_id))
            .join(binding.generation.to_hex());
        let desired = |tag: u8| DesiredFile {
            note: NoteId::from_bytes([1; 16]),
            revision: RevisionId::from_bytes([tag; 16]),
            ancestors: vec![FolderId::from_bytes([tag; 16])],
            carrier_digest: ContentDigest::from_bytes([tag; 32]),
            disk_digest: ContentDigest::from_bytes([tag + 1; 32]),
            conversion_path: None,
        };
        let first = desired(2);
        let second = desired(3);
        let copy_files = || -> Vec<String> {
            std::fs::read_dir(&journal_dir)
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".copy"))
                .collect()
        };

        journal
            .record_conflict_copy(Path::new("Notes/Doc.conflict-01.md"), &first)
            .unwrap();
        let before = copy_files();
        assert_eq!(before.len(), 1);

        journal
            .record_conflict_copy(Path::new("notes/doc.conflict-01.md"), &second)
            .unwrap();
        let after = copy_files();
        assert_eq!(after, before);
        drop(journal);

        let mut reopened = Journal::open(&private, &binding).unwrap();
        assert!(reopened.has_conflict_copy(Path::new("NOTES/DOC.conflict-01.md"), &second));
        let stored: Vec<_> = reopened.copy_paths().map(Path::to_owned).collect();
        assert_eq!(stored, vec![PathBuf::from("notes/doc.conflict-01.md")]);

        reopened
            .clear_conflict_copy(Path::new("Notes/Doc.conflict-01.md"))
            .unwrap();
        assert!(copy_files().is_empty());

        // Malformed `.copy` records (ancestor depth mismatch or duplicate) must fail on write & reopen.
        let mut bad_depth = desired(4);
        bad_depth.ancestors.clear();
        assert_eq!(
            reopened
                .record_conflict_copy(Path::new("Notes/Bad.conflict-01.md"), &bad_depth)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let bad_name = entry_name(
            watcher_key(Path::new("Notes/Bad.conflict-01.md"))
                .to_string_lossy()
                .as_ref(),
            "copy",
        );
        reopened
            .dir
            .write(
                &bad_name,
                serde_json::to_vec(&(PathBuf::from("Notes/Bad.conflict-01.md"), bad_depth))
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(
            Journal::open(&private, &binding)
                .err()
                .expect("malformed .copy must fail Journal::open")
                .kind(),
            io::ErrorKind::InvalidData
        );
        reopened.dir.remove_file(&bad_name).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn moves_at_normalizes_case_and_unicode_keys() {
        let temp = tempfile::tempdir().unwrap();
        let private = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let binding = binding();
        let mut journal = Journal::open(&private, &binding).unwrap();
        let record = PendingMove {
            note: NoteId::from_bytes([12; 16]),
            source: PathBuf::from("Notes/Caf\u{00e9}.md"),
            target: PathBuf::from("Archive/Menu.md"),
            identity: ContentDigest::from_bytes([13; 32]),
        };
        journal.save_move(&record).unwrap();

        let by_source: HashSet<PathBuf> = [PathBuf::from("notes/cafe\u{0301}.md")]
            .into_iter()
            .collect();
        assert_eq!(
            journal.moves_at(&by_source).collect::<Vec<_>>(),
            vec![&record]
        );

        let by_target: HashSet<PathBuf> = [PathBuf::from("archive/menu.md")].into_iter().collect();
        assert_eq!(
            journal.moves_at(&by_target).collect::<Vec<_>>(),
            vec![&record]
        );
    }

    #[cfg(unix)]
    #[test]
    fn intents_and_conflicts_for_key_normalize_case_and_unicode() {
        let temp = tempfile::tempdir().unwrap();
        let private = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let binding = binding();
        let mut journal = Journal::open(&private, &binding).unwrap();
        let stamp = FileStamp {
            identity: FileIdentity { volume: 1, file: 2 },
            size: 10,
            mtime_ns: 1,
            digest: ContentDigest::from_bytes([5; 32]),
        };
        let doc_intent = journal
            .plan_intent(
                PathBuf::from("Notes/Doc.md"),
                Action::Withdraw {
                    expected: stamp.clone(),
                    owner: CaptureOwner::Note(NoteId::from_bytes([21; 16])),
                },
            )
            .unwrap();
        let cafe_intent = journal
            .plan_intent(
                PathBuf::from("Caf\u{00e9}/Menu.md"),
                Action::Withdraw {
                    expected: stamp.clone(),
                    owner: CaptureOwner::Note(NoteId::from_bytes([22; 16])),
                },
            )
            .unwrap();
        let retiring_intent = journal
            .plan_intent(
                PathBuf::from("Notes/NewName.md"),
                Action::Publish(Box::new(PublishAction {
                    desired: DesiredFile {
                        note: NoteId::from_bytes([23; 16]),
                        revision: RevisionId::from_bytes([23; 16]),
                        ancestors: vec![FolderId::from_bytes([23; 16])],
                        carrier_digest: ContentDigest::from_bytes([23; 32]),
                        disk_digest: ContentDigest::from_bytes([24; 32]),
                        conversion_path: None,
                    },
                    purpose: PublishPurpose::Note,
                    expected: None,
                    staged: None,
                    retire: Some((PathBuf::from("Notes/OldName.md"), stamp.clone())),
                    abandoned: false,
                })),
            )
            .unwrap();
        let alias_withdraw = journal
            .plan_intent(
                PathBuf::from("notes/oldname.md"),
                Action::Withdraw {
                    expected: stamp.clone(),
                    owner: CaptureOwner::Note(NoteId::from_bytes([24; 16])),
                },
            )
            .unwrap();
        journal
            .set_conflict(DiskConflict {
                path: "Notes/Doc.md".into(),
                reason: ConflictReason::UnresolvedPublication,
                preserved_path: None,
            })
            .unwrap();
        journal
            .set_conflict(DiskConflict {
                path: "Caf\u{00e9}/Menu.md".into(),
                reason: ConflictReason::ClaimedPurgedIdentity,
                preserved_path: None,
            })
            .unwrap();

        assert!(
            journal
                .intents_at(Path::new("notes/doc.md"))
                .next()
                .is_none()
        );
        assert!(journal.blocks_input(Path::new("notes/doc.md")));
        assert!(journal.blocks_input(Path::new("Cafe\u{0301}/menu.md")));
        assert!(journal.blocks_input(Path::new("NOTES/OLDNAME.MD")));
        assert!(!journal.blocks_input(Path::new("notes/unrelated.md")));
        // Independent withdrawal stays tied to the exact retiring path, not an alias.
        assert!(journal.is_independent_withdrawal(&alias_withdraw));
        journal.finish_intent(&alias_withdraw).unwrap();
        assert!(journal.blocks_input(Path::new("notes/oldname.md")));
        journal.finish_intent(&retiring_intent).unwrap();
        assert!(!journal.blocks_input(Path::new("notes/oldname.md")));
        assert_eq!(
            journal
                .intents_for_key(Path::new("notes/doc.md"))
                .map(|intent| intent.id)
                .collect::<Vec<_>>(),
            vec![doc_intent.id]
        );
        assert_eq!(
            journal
                .intents_for_key(Path::new("Cafe\u{0301}/menu.md"))
                .map(|intent| intent.id)
                .collect::<Vec<_>>(),
            vec![cafe_intent.id]
        );
        assert!(
            journal
                .intents_for_key(Path::new("notes/other.md"))
                .next()
                .is_none()
        );

        assert_eq!(
            journal
                .conflicts_for_key(Path::new("NOTES/DOC.MD"))
                .map(|issue| issue.path.as_str())
                .collect::<Vec<_>>(),
            vec!["Notes/Doc.md"]
        );
        assert_eq!(
            journal
                .conflicts_for_key(Path::new("cafe\u{0301}/MENU.md"))
                .map(|issue| issue.path.as_str())
                .collect::<Vec<_>>(),
            vec!["Caf\u{00e9}/Menu.md"]
        );
        assert!(
            journal
                .conflicts_for_key(Path::new("notes/other.md"))
                .next()
                .is_none()
        );
        let base_desired = DesiredFile {
            note: NoteId::from_bytes([25; 16]),
            revision: RevisionId::from_bytes([25; 16]),
            ancestors: vec![FolderId::from_bytes([25; 16])],
            carrier_digest: ContentDigest::from_bytes([25; 32]),
            disk_digest: ContentDigest::from_bytes([26; 32]),
            conversion_path: None,
        };
        let mut moved_ancestors = base_desired.clone();
        moved_ancestors.ancestors = vec![FolderId::from_bytes([26; 16])];
        assert!(base_desired.same_revision_bytes(&base_desired));
        assert!(
            !base_desired.same_revision_bytes(&moved_ancestors),
            "same_revision_bytes must reject intents whose ancestor chains diverge"
        );

        // Strict intent deserialization and ancestor validation on reopen.
        let mut two_level_desired = base_desired.clone();
        two_level_desired.ancestors = vec![
            FolderId::from_bytes([27; 16]),
            FolderId::from_bytes([28; 16]),
        ];
        let strict_intent = journal
            .plan_intent(
                PathBuf::from("alpha/beta/strict.md"),
                Action::Publish(Box::new(PublishAction {
                    purpose: PublishPurpose::Note,
                    desired: two_level_desired,
                    expected: Some(stamp.clone()),
                    staged: None,
                    retire: None,
                    abandoned: false,
                })),
            )
            .unwrap();
        // Valid 2-level intent with two distinct ancestors must reopen cleanly.
        assert!(Journal::open(&private, &binding).is_ok());

        let intent_path = format!("{}.intent", strict_intent.id.to_hex());
        let valid_json: serde_json::Value =
            serde_json::from_str(&journal.dir.read_to_string(&intent_path).unwrap()).unwrap();
        serde_json::from_value::<Intent>(valid_json.clone())
            .expect("valid persisted intent must round-trip");

        // Unknown field on Intent and nested FileStamp/FileIdentity must be rejected.
        let mut with_extra = valid_json.clone();
        with_extra
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), serde_json::json!(true));
        assert!(serde_json::from_value::<Intent>(with_extra).is_err());

        let mut with_nested_extra = valid_json.clone();
        with_nested_extra["action"]["Publish"]["expected"]["identity"]
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), serde_json::json!(1));
        assert!(
            serde_json::from_value::<Intent>(with_nested_extra).is_err(),
            "nested FileIdentity inside FileStamp must reject unknown fields"
        );

        // Missing nullable `conversion_path` in `DesiredFile` must be rejected.
        let mut missing_conv = valid_json.clone();
        missing_conv["action"]["Publish"]["desired"]
            .as_object_mut()
            .unwrap()
            .remove("conversion_path");
        assert!(serde_json::from_value::<Intent>(missing_conv).is_err());

        // Depth mismatch (1 ancestor for a 2-level path) must fail with depth error.
        let dup_folder = FolderId::from_bytes([27; 16]);
        let mut shallow = valid_json.clone();
        shallow["action"]["Publish"]["desired"]["ancestors"] = serde_json::json!([dup_folder]);
        journal
            .dir
            .write(&intent_path, serde_json::to_vec(&shallow).unwrap())
            .unwrap();
        let shallow_err = Journal::open(&private, &binding)
            .err()
            .expect("depth mismatch must fail Journal::open");
        assert!(
            shallow_err.to_string().contains("depth mismatch"),
            "unexpected depth mismatch error: {shallow_err}"
        );

        // Duplicate FolderId cycle at valid depth 2 must fail specifically on duplicate check.
        let mut cyclic = valid_json.clone();
        cyclic["action"]["Publish"]["desired"]["ancestors"] =
            serde_json::json!([dup_folder, dup_folder]);
        journal
            .dir
            .write(&intent_path, serde_json::to_vec(&cyclic).unwrap())
            .unwrap();
        let cyclic_err = Journal::open(&private, &binding).err().expect(
            "Journal::open must reject persisted intents with duplicate ancestor FolderIds",
        );
        assert!(
            cyclic_err.to_string().contains("duplicate ancestor"),
            "unexpected cyclic ancestor error: {cyclic_err}"
        );

        // Over-deep path (> MAX_FOLDER_DEPTH) with matching unique ancestors must also fail.
        let over_depth = notarium_core::model::MAX_FOLDER_DEPTH + 1;
        let deep_target = format!("{}deep.md", "d/".repeat(over_depth));
        let unique_ancestors: Vec<FolderId> = (0..over_depth)
            .map(|i| {
                let mut bytes = [0u8; 16];
                bytes[..2].copy_from_slice(&(i as u16).to_be_bytes());
                bytes[15] = 0x99;
                FolderId::from_bytes(bytes)
            })
            .collect();
        let mut too_deep = valid_json;
        too_deep["target"] = serde_json::json!(deep_target);
        too_deep["action"]["Publish"]["desired"]["ancestors"] = serde_json::json!(unique_ancestors);
        journal
            .dir
            .write(&intent_path, serde_json::to_vec(&too_deep).unwrap())
            .unwrap();
        let deep_err = Journal::open(&private, &binding)
            .err()
            .expect("Journal::open must reject persisted intents exceeding MAX_FOLDER_DEPTH");
        assert!(
            deep_err.to_string().contains("depth exceeds limit"),
            "unexpected max depth error: {deep_err}"
        );
    }
}
