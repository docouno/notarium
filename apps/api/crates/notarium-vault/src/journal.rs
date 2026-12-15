//! The private write-ahead record for filesystem namespace changes.

use std::{
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use notarium_canonical::vault::VaultBinding;
use notarium_core::{
    ids::{CommandKey, ContentDigest, NoteId, RevisionId},
    model::HistoryScope,
};
use serde::{Deserialize, Serialize};

use crate::{
    filesystem::{FileIdentity, FileStamp, random_digest, sync_dir},
    paths::digest,
    sync::PendingMint,
};

pub(crate) const MAX_ENTRY_BYTES: u64 = 32 * 1024;

/// A paired rename awaiting admission. The current binding, source absence
/// and target file identity must all be checked again before moving the note.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct PendingMove {
    pub note: NoteId,
    pub source: PathBuf,
    pub target: PathBuf,
    pub identity: ContentDigest,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum PublishPurpose {
    Note,
    ConflictCopy,
    Conversion,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DesiredFile {
    pub note: NoteId,
    pub revision: RevisionId,
    pub carrier_digest: ContentDigest,
    pub disk_digest: ContentDigest,
    pub conversion_path: Option<PathBuf>,
}

impl DesiredFile {
    pub fn same_revision_bytes(&self, other: &Self) -> bool {
        self.note == other.note
            && self.revision == other.revision
            && self.carrier_digest == other.carrier_digest
            && self.disk_digest == other.disk_digest
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ConversionName {
    pub published: PathBuf,
    pub canonical: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum CaptureOwner {
    Note(NoteId),
    Conversion(NoteId),
    Temporary,
}

impl CaptureOwner {
    pub fn belongs_to(&self, old: &NoteId, successor: &NoteId) -> bool {
        match self {
            Self::Note(note) => note == old,
            Self::Conversion(note) => note == successor,
            Self::Temporary => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ArchivedCapture {
    pub operation: ContentDigest,
    pub target: PathBuf,
    pub slot: PathBuf,
    pub expected: FileStamp,
    pub retained_at: PathBuf,
    pub unlocated: bool,
    pub owner: CaptureOwner,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PublishAction {
    pub desired: DesiredFile,
    pub purpose: PublishPurpose,
    pub expected: Option<FileStamp>,
    pub staged: Option<FileStamp>,
    pub retire: Option<(PathBuf, FileStamp)>,
    pub abandoned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum Action {
    Publish(Box<PublishAction>),
    Withdraw { expected: FileStamp, note: NoteId },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Intent {
    pub scope: HistoryScope,
    pub generation: ContentDigest,
    pub id: ContentDigest,
    pub target: PathBuf,
    pub action: Action,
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
            Action::Withdraw { expected, note } => ([Some(expected), None, None], Some(note)),
            _ => ([None; 3], None),
        };
        stamps
            .into_iter()
            .flatten()
            .map(move |stamp| (stamp, owner))
    }
}

// Persist only the fingerprints needed to repeat or diagnose publication.
// Never serialize a Markdown body or any ciphertext into this journal.
pub(crate) struct Journal {
    dir: Dir,
    binding: VaultBinding,
}

pub(crate) fn open_or_create(parent: &Dir, name: &str) -> io::Result<Dir> {
    match parent.open_dir_nofollow(name) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match parent.create_dir(name) {
                Ok(()) => sync(parent)?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            parent.open_dir_nofollow(name)
        }
        result => result,
    }
}

fn sync(dir: &Dir) -> io::Result<()> {
    sync_dir(dir)
}

impl Journal {
    pub fn open(private: &Dir, binding: &VaultBinding) -> io::Result<Self> {
        let space = open_or_create(private, &format!("vault-notes-{}", binding.scope.space_id))?;
        let dir = open_or_create(&space, &binding.generation.to_hex())?;
        Ok(Self {
            dir,
            binding: binding.clone(),
        })
    }

    /// Rebinding invalidates mutation authority, not the evidence that a
    /// previous conversion displaced a plaintext file. Read only identities:
    /// stale intents must never act on the newly selected directory.
    /// An ordinary publication can have installed a second copy before
    /// conversion took over. Its note must be checked against the purge fence.
    pub fn prior_displacements(
        &self,
        private: &Dir,
    ) -> io::Result<Vec<(FileIdentity, Option<NoteId>)>> {
        let space =
            private.open_dir_nofollow(format!("vault-notes-{}", self.binding.scope.space_id))?;
        let mut identities = Vec::new();
        for entry in space.entries()? {
            let name = entry?.file_name();
            let Some(generation) = name.to_str().and_then(|s| ContentDigest::parse_hex(s).ok())
            else {
                continue;
            };
            if generation == self.binding.generation {
                continue;
            }
            let dir = space.open_dir_nofollow(name)?;
            for (_, capture) in read_records::<ArchivedCapture>(&dir, "capture", MAX_ENTRY_BYTES)? {
                let owner = match capture.owner {
                    CaptureOwner::Conversion(_) => None,
                    CaptureOwner::Note(note) => Some(note),
                    CaptureOwner::Temporary => continue,
                };
                identities.push((capture.expected.identity, owner));
            }
            for (_, intent) in read_records::<Intent>(&dir, "intent", MAX_ENTRY_BYTES)? {
                identities.extend(
                    intent
                        .witnesses()
                        .map(|(stamp, owner)| (stamp.identity, owner.cloned())),
                );
            }
        }
        Ok(identities)
    }

    pub fn intent(&self, target: PathBuf, action: Action) -> io::Result<Intent> {
        let intent = Intent {
            scope: self.binding.scope.clone(),
            generation: self.binding.generation,
            id: random_digest()?,
            target,
            action,
        };
        self.save(&intent)?;
        Ok(intent)
    }

    pub fn save(&self, intent: &Intent) -> io::Result<()> {
        self.check_scope(intent)?;
        self.write(&format!("{}.intent", intent.id.to_hex()), intent)
    }

    pub fn finish(&self, intent: &Intent) -> io::Result<()> {
        self.check_scope(intent)?;
        self.dir
            .remove_file(format!("{}.intent", intent.id.to_hex()))?;
        sync(&self.dir)
    }

    pub fn intents(&self) -> io::Result<Vec<Intent>> {
        let mut intents = Vec::new();
        for (name, intent) in read_records(&self.dir, "intent", MAX_ENTRY_BYTES)? {
            self.check_scope(&intent)?;
            if name != format!("{}.intent", intent.id.to_hex()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "vault intent name mismatch",
                ));
            }
            intents.push(intent);
        }
        Ok(intents)
    }

    pub fn conflict(&self, issue: &DiskConflict) -> io::Result<()> {
        self.write(&entry_name(issue.key(), "conflict"), issue)
    }

    pub fn clear_conflict(&self, path: &str) -> io::Result<()> {
        self.remove(&entry_name(path, "conflict"))
    }

    pub fn conflicts(&self) -> io::Result<Vec<DiskConflict>> {
        read_records(&self.dir, "conflict", MAX_ENTRY_BYTES)
            .map(|entries| entries.into_iter().map(|(_, conflict)| conflict).collect())
    }

    pub fn record_conflict_copy(&self, path: &Path, desired: &DesiredFile) -> io::Result<()> {
        self.write(
            &entry_name(path.to_string_lossy().as_ref(), "copy"),
            desired,
        )
    }

    pub fn has_conflict_copy(&self, path: &Path, desired: &DesiredFile) -> io::Result<bool> {
        let name = entry_name(path.to_string_lossy().as_ref(), "copy");
        match read_record(&self.dir, &name, MAX_ENTRY_BYTES) {
            Ok(record) => Ok(desired == &record),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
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

    pub fn pending_moves(&self) -> io::Result<Vec<PendingMove>> {
        read_records::<PendingMove>(&self.dir, "move", MAX_ENTRY_BYTES)?
            .into_iter()
            .map(|(name, record)| {
                if name != entry_name(record.note.as_str(), "move") {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "vault move name mismatch",
                    ));
                }
                Ok(record)
            })
            .collect()
    }

    pub fn save_move(&self, record: &PendingMove) -> io::Result<()> {
        self.write(&entry_name(record.note.as_str(), "move"), record)
    }

    pub fn clear_move(&self, note: &NoteId) -> io::Result<()> {
        self.remove(&entry_name(note.as_str(), "move"))
    }

    pub fn save_mint(&self, prepared: &PendingMint) -> io::Result<()> {
        self.write(&entry_name(prepared.key.as_str(), "mint"), prepared)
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
        self.remove(&entry_name(key.as_str(), "mint"))
    }

    pub fn folder_attempt(&self, locator: ContentDigest) -> io::Result<ContentDigest> {
        let name = format!("{}.folder", locator.to_hex());
        match read_record(&self.dir, &name, MAX_ENTRY_BYTES) {
            Ok(attempt) => Ok(attempt),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let attempt = random_digest()?;
                self.write(&name, &attempt)?;
                Ok(attempt)
            }
            Err(error) => Err(error),
        }
    }

    pub fn clear_folder_attempt(&self, locator: ContentDigest) -> io::Result<()> {
        self.remove(&format!("{}.folder", locator.to_hex()))
    }

    pub fn archive_capture(&self, capture: &ArchivedCapture) -> io::Result<()> {
        self.write(&format!("{}.capture", capture.operation.to_hex()), capture)
    }

    pub fn clear_capture(&self, operation: ContentDigest) -> io::Result<()> {
        self.remove(&format!("{}.capture", operation.to_hex()))
    }

    pub fn captures(&self) -> io::Result<Vec<ArchivedCapture>> {
        read_records::<ArchivedCapture>(&self.dir, "capture", MAX_ENTRY_BYTES)?
            .into_iter()
            .map(|(name, capture)| {
                if name == format!("{}.capture", capture.operation.to_hex()) {
                    Ok(capture)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "vault capture name mismatch",
                    ))
                }
            })
            .collect()
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        match self.dir.remove_file(name) {
            Ok(()) => sync(&self.dir),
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
        Ok(())
    }

    fn write<T: Serialize>(&self, name: &str, record: &T) -> io::Result<()> {
        write_record(&self.dir, name, record, MAX_ENTRY_BYTES)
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
    let temporary = format!(".{}.tmp", random_digest()?.to_hex());
    let mut settings = OpenOptions::new();
    settings
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    let mut file = dir.open_with(&temporary, &settings)?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        dir.rename(&temporary, dir, name)?;
        sync(dir)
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
pub struct DiskConflict {
    pub path: String,
    pub reason: ConflictReason,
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
}
