//! A reserved projection owns only paths and objects confirmed in its journal.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use cap_std::fs::Dir;
use notarium_canonical::{CanonicalStore, vault::VaultBinding};
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, NoteId, RevisionId},
    model::HistoryScope,
    ports::SpaceContext,
};
use notarium_syntax::{
    ability::ABILITIES_FOLDER_SLUG,
    unicode::{PortableFilename, lookup_key},
};
use serde::{Deserialize, Serialize};

use super::{FIELDS_SCHEMA_PATH, no_access, schema_yaml};
use crate::{
    filesystem::{
        CaptureCleanup, EntryKind, FileStamp, PublishMode, VaultDir, path_error, same_file_content,
        sync_dir,
    },
    journal::{open_or_create, random_digest, read_records, write_record},
    paths::{digest, file_identity},
};

const RECORD_EXTENSION: &str = "material";
// Journal entries contain file stamps and conflict locations, never Markdown.
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum MaterialError {
    #[error("reserved vault material I/O failed")]
    Io(#[from] io::Error),
    #[error("reserved vault material journal I/O failed")]
    Journal(#[source] io::Error),
    #[error(transparent)]
    Canonical(#[from] PortError),
    #[error(transparent)]
    Invalid(#[from] DomainError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReservedConflictKind {
    InvalidPath,
    ExternalChange,
    IncompleteStage,
    DisplacedChange,
    RetainedCapture,
    PublicationUncertain,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReservedConflict {
    pub path: PathBuf,
    pub kind: ReservedConflictKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
enum Target {
    Schema,
    Ability(NoteId, PathBuf),
}

impl Target {
    fn path(&self) -> &Path {
        match self {
            Self::Schema => Path::new(FIELDS_SCHEMA_PATH),
            Self::Ability(_, path) => path,
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Schema => format!("schema.{RECORD_EXTENSION}"),
            Self::Ability(note, path) => {
                let key = digest(path.as_os_str().as_encoded_bytes()).to_hex();
                format!("ability-{note}-{key}.{RECORD_EXTENSION}")
            }
        }
    }
}

fn ability_path(folders: &[String], slug: &str) -> Result<PathBuf, DomainError> {
    let invalid = || DomainError::validation(ValidationReason::InvalidPathComponent);
    let mut path = PathBuf::new();
    let folder = match folders {
        [folder] => folder,
        [project, folder] if !project.starts_with('.') => {
            path.push(PortableFilename::parse(project)?.as_str());
            folder
        }
        _ => return Err(invalid()),
    };
    if lookup_key(folder) != ABILITIES_FOLDER_SLUG {
        return Err(invalid());
    }
    path.push(ABILITIES_FOLDER_SLUG);
    path.push(PortableFilename::note_slug(slug)?.as_str());
    Ok(path)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
enum Version {
    Schema(ContentDigest),
    Ability(RevisionId),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Published {
    version: Version,
    stamp: FileStamp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Pending {
    Staging {
        slot: PathBuf,
    },
    Ready {
        slot: PathBuf,
        next: Option<Published>,
    },
    Cleanup {
        slot: PathBuf,
        displaced: FileStamp,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    scope: HistoryScope,
    generation: ContentDigest,
    root_identity: ContentDigest,
    target: Target,
    current: Option<Published>,
    pending: Option<Pending>,
    conflicts: Vec<ReservedConflict>,
}

impl Record {
    fn conflict(&mut self, path: PathBuf, kind: ReservedConflictKind) {
        self.clear(&path);
        self.conflicts.push(ReservedConflict {
            path,
            kind,
            preserved_path: None,
        });
    }

    fn retained(&mut self, path: PathBuf, preserved_path: Option<PathBuf>) {
        let recovery = ReservedConflict {
            path,
            kind: ReservedConflictKind::RetainedCapture,
            preserved_path,
        };
        if !self.conflicts.contains(&recovery) {
            self.conflicts.push(recovery);
        }
    }

    fn clear(&mut self, path: &Path) {
        self.conflicts.retain(|entry| entry.path != path);
    }
}

pub struct ReservedMaterials {
    state_dir: Dir,
    binding: VaultBinding,
    records: BTreeMap<Target, Record>,
    // Target order supports note renames. Path order limits watcher probes
    // to the observed file or subtree, including blocked publications.
    paths: BTreeSet<(PathBuf, Target)>,
    // Recomputed from the current canonical bindings on each seed. Never
    // use an unrepresentable path for filesystem I/O or crash recovery.
    invalid_paths: BTreeMap<NoteId, ReservedConflict>,
}

impl ReservedMaterials {
    /// Use a generation-specific journal and reject mismatched history or roots.
    /// The vault actor serializes filesystem operations and holds the sidecar lock.
    pub fn open(private_root: &Dir, binding: &VaultBinding) -> Result<Self, MaterialError> {
        let state_dir = open_or_create(
            private_root,
            &format!("vault-materials-{}", binding.generation.to_hex()),
        )?;
        let mut records = BTreeMap::new();
        for (name, record) in
            read_records::<Record>(&state_dir, RECORD_EXTENSION, MAX_RECORD_BYTES)?
        {
            if record.target.name() != name
                || record.generation != binding.generation
                || record.scope != binding.scope
                || record.root_identity != binding.root_identity
            {
                return Err(invalid_record().into());
            }
            records.insert(record.target.clone(), record);
        }
        Ok(Self {
            state_dir,
            binding: binding.clone(),
            paths: records
                .keys()
                .map(|target| (target.path().to_owned(), target.clone()))
                .collect(),
            records,
            invalid_paths: BTreeMap::new(),
        })
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &ReservedConflict> {
        self.records
            .values()
            .flat_map(|record| record.conflicts.iter())
            .chain(self.invalid_paths.values())
    }

    pub fn recover(&mut self, vault: &VaultDir) -> Result<(), MaterialError> {
        self.check_root(vault)?;
        let targets: Vec<_> = self.records.keys().cloned().collect();
        for target in targets {
            let record = self.record(&target);
            if record.pending.is_some()
                && let Err(error) = self.recover_record(vault, record, false)
            {
                self.flag_path_error(&target, error)?;
            }
        }
        Ok(())
    }

    pub async fn sync_schema(
        &mut self,
        vault: &VaultDir,
        store: &CanonicalStore,
        ctx: &SpaceContext,
    ) -> Result<(), MaterialError> {
        ctx.check_current(&self.binding.scope)?;
        let schema = match store.read_vault_schema(ctx).await {
            Ok(schema) => schema,
            Err(error) if no_access(&error) => None,
            Err(error) => return Err(error.into()),
        };
        self.update(
            vault,
            Target::Schema,
            schema.map(|schema| {
                (
                    Version::Schema(schema.fingerprint),
                    schema_yaml(&schema.fields).into_bytes(),
                )
            }),
        )
    }

    pub async fn sync_ability(
        &mut self,
        vault: &VaultDir,
        store: &CanonicalStore,
        ctx: &SpaceContext,
        note: &NoteId,
    ) -> Result<(), MaterialError> {
        self.check_root(vault)?;
        ctx.check_current(&self.binding.scope)?;
        let current = match store.read_vault_ability(ctx, note).await {
            Ok(value) => value,
            Err(error) if no_access(&error) => None,
            Err(error) => return Err(error.into()),
        };
        let desired = if let Some(value) = current {
            let Ok(path) = ability_path(&value.folders, &value.slug) else {
                let path = value
                    .folders
                    .iter()
                    .collect::<PathBuf>()
                    .join(format!("{}.md", value.slug));
                self.invalid_paths.insert(
                    note.clone(),
                    ReservedConflict {
                        path,
                        kind: ReservedConflictKind::InvalidPath,
                        preserved_path: None,
                    },
                );
                return Ok(());
            };
            Some((path, value.note.revision, value.carrier.into_bytes()))
        } else {
            None
        };
        self.invalid_paths.remove(note);
        self.update_ability(vault, note, desired)
    }

    fn update_ability(
        &mut self,
        vault: &VaultDir,
        note: &NoteId,
        desired: Option<(PathBuf, RevisionId, Vec<u8>)>,
    ) -> Result<(), MaterialError> {
        // A rename changes the reserved path even if the body and revision
        // stay the same. Withdraw only previously witnessed, unchanged files.
        let stale: Vec<_> = self
            .records
            .range(Target::Ability(note.clone(), PathBuf::new())..)
            .map(|(target, _)| target)
            .take_while(|target| matches!(target, Target::Ability(id, _) if id == note))
            .filter(|target| {
                desired
                    .as_ref()
                    .is_none_or(|(path, _, _)| target.path() != path)
            })
            .cloned()
            .collect();
        for target in stale {
            self.update(vault, target, None)?;
        }
        if let Some((path, revision, bytes)) = desired {
            self.update(
                vault,
                Target::Ability(note.clone(), path),
                Some((Version::Ability(revision), bytes)),
            )?;
        }
        Ok(())
    }

    pub fn retain_abilities(
        &mut self,
        vault: &VaultDir,
        bindings: &[NoteId],
    ) -> Result<(), MaterialError> {
        let bound: BTreeSet<_> = bindings.iter().collect();
        self.invalid_paths.retain(|id, _| bound.contains(id));
        let stale: Vec<_> = self
            .records
            .keys()
            .filter_map(|target| match target {
                Target::Ability(id, _) if !bound.contains(id) => Some(target.clone()),
                _ => None,
            })
            .collect();
        for target in stale {
            self.update(vault, target, None)?;
        }
        Ok(())
    }

    /// Watcher observations only diagnose drift. They never import reserved
    /// documents or change the approved schema or ability revision.
    pub(crate) fn observe_reserved(
        &mut self,
        vault: &VaultDir,
        path: &Path,
    ) -> Result<(bool, BTreeSet<NoteId>), MaterialError> {
        self.check_root(vault)?;
        let mut schema = false;
        let mut abilities = BTreeSet::new();
        let mut targets: Vec<_> = self
            .paths
            .range((path.to_owned(), Target::Schema)..)
            .take_while(|(material, _)| material.starts_with(path))
            .map(|(_, target)| target.clone())
            .collect();
        if path == Target::Schema.path() && targets.is_empty() {
            targets.push(Target::Schema);
        }
        for target in targets {
            let target_path = target.path().to_owned();
            let mut record = self.record(&target);
            if record.conflicts.iter().any(|issue| {
                issue.path == target_path && issue.kind == ReservedConflictKind::ExternalChange
            }) {
                match &target {
                    Target::Schema => schema = true,
                    Target::Ability(id, _) => {
                        abilities.insert(id.clone());
                    }
                }
            }
            if record.pending.is_none() {
                let expected = record.current.as_ref().map(|item| &item.stamp);
                let matched = match artifact_matches(vault, &target_path, expected) {
                    Ok(matched) => matched,
                    Err(error) => {
                        self.flag_path_error(&target, error.into())?;
                        continue;
                    }
                };
                if matched {
                    if record
                        .conflicts
                        .iter()
                        .any(|conflict| conflict.path == target_path)
                    {
                        record.clear(&target_path);
                        self.save(record)?;
                    }
                } else if !record
                    .conflicts
                    .iter()
                    .any(|conflict| conflict.path == target_path)
                {
                    record.conflict(target_path, ReservedConflictKind::ExternalChange);
                    self.save(record)?;
                }
            }
        }
        Ok((schema, abilities))
    }

    fn update(
        &mut self,
        vault: &VaultDir,
        target: Target,
        desired: Option<(Version, Vec<u8>)>,
    ) -> Result<(), MaterialError> {
        self.check_root(vault)?;
        match self.update_record(vault, &target, desired) {
            Ok(()) => Ok(()),
            Err(error) => self.flag_path_error(&target, error),
        }
    }

    fn update_record(
        &mut self,
        vault: &VaultDir,
        target: &Target,
        desired: Option<(Version, Vec<u8>)>,
    ) -> Result<(), MaterialError> {
        let record = self.record(target);
        let mut record = self.recover_record(vault, record, false)?;
        let path = target.path().to_owned();
        let expected = record.current.as_ref().map(|published| &published.stamp);
        if desired.is_none() && vault.entry_kind(&path)?.is_none() {
            if record.current.take().is_some()
                || record.conflicts.iter().any(|issue| issue.path == path)
            {
                record.clear(&path);
                self.save(record)?;
            }
            return Ok(());
        }
        if !artifact_matches(vault, &path, expected)? {
            record.conflict(path, ReservedConflictKind::ExternalChange);
            return self.save(record);
        }
        if record.current.as_ref().map(|value| &value.version)
            == desired.as_ref().map(|item| &item.0)
        {
            if record.conflicts.iter().any(|item| item.path == path) {
                record.clear(&path);
                self.save(record)?;
            }
            return Ok(());
        }
        let slot = VaultDir::operation_slot(&path, &random_digest()?.to_hex())?;
        let next = if let Some((version, material)) = desired {
            vault.create_dir_all(path.parent().expect("material path is nested"))?;
            record.pending = Some(Pending::Staging { slot: slot.clone() });
            self.save(record.clone())?;
            let stamp = vault.stage(&path, &slot, &material)?;
            Some(Published { version, stamp })
        } else {
            None
        };
        record.pending = Some(Pending::Ready { slot, next });
        self.save(record.clone())?;
        self.recover_record(vault, record, true)?;
        Ok(())
    }

    fn recover_record(
        &mut self,
        vault: &VaultDir,
        mut record: Record,
        may_publish: bool,
    ) -> Result<Record, MaterialError> {
        match record.pending.clone() {
            None => return Ok(record),
            Some(Pending::Staging { slot }) => {
                // A crash before persisting the created identity leaves no
                // authority to touch a partially staged or replaced entry.
                if vault.entry_kind(&slot)?.is_some() {
                    record.conflict(slot, ReservedConflictKind::IncompleteStage);
                }
                record.pending = None;
            }
            Some(Pending::Ready { slot, next }) => {
                self.publish_ready(vault, &mut record, &slot, next, may_publish)?;
                return self.recover_record(vault, record, false);
            }
            Some(Pending::Cleanup { slot, displaced }) => {
                for (source, preserved) in retire(vault, &slot, &displaced)? {
                    record.retained(source, preserved);
                }
                record.pending = None;
            }
        }
        self.save(record.clone())?;
        Ok(record)
    }

    fn publish_ready(
        &mut self,
        vault: &VaultDir,
        record: &mut Record,
        slot: &Path,
        next: Option<Published>,
        may_publish: bool,
    ) -> Result<(), MaterialError> {
        let path = record.target.path().to_owned();
        let backup = VaultDir::displaced_slot(slot)?;
        let expected = record.current.as_ref().map(|item| &item.stamp);
        let desired = next.as_ref().map(|item| &item.stamp);

        let before = artifact_matches(vault, &path, expected)?
            && artifact_matches(vault, slot, desired)?
            && vault.entry_kind(&backup)?.is_none();
        if before && !may_publish {
            // Startup may settle an applied swap. An unpublished stage has
            // no current authorization; the caller will re-read the tip.
            record.pending = next.map(|value| Pending::Cleanup {
                slot: slot.to_path_buf(),
                displaced: value.stamp,
            });
            return self.save(record.clone());
        }
        let syscall = if before {
            publish(vault, &path, slot, expected, desired)
        } else {
            Ok(())
        };
        let stage_present = vault.entry_kind(slot)?.is_some();
        let backup_present = vault.entry_kind(&backup)?.is_some();
        let displaced = match (stage_present, backup_present) {
            (true, false) => Some(slot),
            (false, true) => Some(backup.as_path()),
            _ => None,
        };
        let capture_accounted_for = if expected.is_some() {
            displaced.is_some()
        } else {
            !stage_present && !backup_present
        };

        if capture_accounted_for && artifact_matches(vault, &path, desired)? {
            // Reestablish durability when replay observes an already applied
            // namespace change, including one whose original flush failed.
            sync_dir(&vault.open_dir(path.parent().expect("material path is nested"))?)?;
            record.pending = expected.zip(displaced).map(|(old, slot)| Pending::Cleanup {
                slot: slot.to_path_buf(),
                displaced: old.clone(),
            });
            record.current = next;
            record.clear(&path);
        } else {
            // I/O failure with unchanged preconditions is retryable. A namespace
            // mismatch may have captured external data and must preserve it.
            if let Err(error) = syscall
                && artifact_matches(vault, &path, expected)?
                && artifact_matches(vault, slot, desired)?
                && vault.entry_kind(&backup)?.is_none()
            {
                return Err(error.into());
            }
            if stage_present {
                record.conflict(slot.to_path_buf(), ReservedConflictKind::DisplacedChange);
            }
            if backup_present {
                record.conflict(backup, ReservedConflictKind::DisplacedChange);
            }
            record.conflict(path, ReservedConflictKind::PublicationUncertain);
            record.pending = None;
        }
        self.save(record.clone())
    }

    fn record(&self, target: &Target) -> Record {
        self.records.get(target).cloned().unwrap_or_else(|| Record {
            scope: self.binding.scope.clone(),
            generation: self.binding.generation,
            root_identity: self.binding.root_identity,
            target: target.clone(),
            current: None,
            pending: None,
            conflicts: Vec::new(),
        })
    }

    fn save(&mut self, record: Record) -> Result<(), MaterialError> {
        if record.current.is_none() && record.pending.is_none() && record.conflicts.is_empty() {
            if self.records.contains_key(&record.target) {
                self.state_dir
                    .remove_file(record.target.name())
                    .map_err(MaterialError::Journal)?;
                sync_dir(&self.state_dir).map_err(MaterialError::Journal)?;
                self.records.remove(&record.target);
                self.paths
                    .remove(&(record.target.path().to_owned(), record.target));
            }
            return Ok(());
        }
        write_record(&self.state_dir, &record.target.name(), &record)
            .map_err(MaterialError::Journal)?;
        self.paths
            .insert((record.target.path().to_owned(), record.target.clone()));
        self.records.insert(record.target.clone(), record);
        Ok(())
    }

    fn flag_path_error(
        &mut self,
        target: &Target,
        error: MaterialError,
    ) -> Result<(), MaterialError> {
        match error {
            MaterialError::Io(error) if path_error(&error) => {
                let mut record = self.record(target);
                record.conflict(
                    target.path().to_owned(),
                    ReservedConflictKind::ExternalChange,
                );
                self.save(record)
            }
            error => Err(error),
        }
    }

    fn check_root(&self, vault: &VaultDir) -> io::Result<()> {
        if file_identity(&vault.root_identity()) != self.binding.root_identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "reserved vault binding root changed",
            ));
        }
        Ok(())
    }
}

fn invalid_record() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid reserved material journal record",
    )
}

fn size_for(stamp: &FileStamp) -> io::Result<usize> {
    usize::try_from(stamp.size).map_err(|_| invalid_record())
}

fn file_matches(vault: &VaultDir, path: &Path, stamp: &FileStamp) -> io::Result<bool> {
    if vault.entry_kind(path)? != Some(EntryKind::File) {
        return Ok(false);
    }
    match vault.read(path, size_for(stamp)?) {
        Ok(value) => Ok(value.is_some_and(|file| same_file_content(&file.stamp, stamp))),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::AlreadyExists
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn artifact_matches(
    vault: &VaultDir,
    path: &Path,
    expected: Option<&FileStamp>,
) -> io::Result<bool> {
    match expected {
        None => Ok(vault.entry_kind(path)?.is_none()),
        Some(stamp) => file_matches(vault, path, stamp),
    }
}

fn publish(
    vault: &VaultDir,
    path: &Path,
    slot: &Path,
    expected: Option<&FileStamp>,
    desired: Option<&FileStamp>,
) -> io::Result<()> {
    match (expected, desired) {
        (_, Some(staged)) => {
            vault.publish(path, slot, expected, staged, PublishMode::Regular)?;
        }
        (Some(old), None) => {
            vault.withdraw(path, slot, old)?;
        }
        _ => return Err(invalid_record()),
    }
    Ok(())
}

type RetainedCaptures = Vec<(PathBuf, Option<PathBuf>)>;

fn shared_slot_present(vault: &VaultDir, slot: &Path) -> io::Result<bool> {
    match vault.entry_kind_exact(slot) {
        Ok(kind) => Ok(kind.is_some()),
        Err(error) if path_error(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

fn retire(vault: &VaultDir, slot: &Path, stamp: &FileStamp) -> io::Result<RetainedCaptures> {
    let mut retained = Vec::new();
    if let Some(path) = vault.recovered_capture(slot)? {
        retained.push((slot.to_owned(), Some(path)));
    } else {
        match vault.clean_capture(slot, stamp)? {
            CaptureCleanup::Removed => {}
            CaptureCleanup::Absent => retained.push((slot.to_owned(), None)),
            CaptureCleanup::Retained { path } => {
                let known = path != vault.path_for_watcher().join(slot)
                    || shared_slot_present(vault, slot)?;
                retained.push((slot.to_owned(), known.then_some(path)));
            }
        }
    }
    let shared = vault.path_for_watcher().join(slot);
    if shared_slot_present(vault, slot)?
        && !retained
            .iter()
            .any(|(_, path)| path.as_ref() == Some(&shared))
    {
        retained.push((slot.to_owned(), Some(shared)));
    }
    Ok(retained)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filesystem::ValidatedRoots;
    use notarium_core::{
        epoch::DataRoot,
        ids::{HistoryIncarnation, SpaceId, SpaceSeq},
    };
    use std::fs;

    fn fixture() -> (tempfile::TempDir, ValidatedRoots, VaultBinding) {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let vault_path = root.join("vault");
        #[cfg(not(windows))]
        fs::create_dir(&vault_path).unwrap();
        #[cfg(windows)]
        crate::filesystem::create_owner_only_test_vault(&root, std::ffi::OsStr::new("vault"))
            .unwrap();
        let roots =
            ValidatedRoots::open(&DataRoot::new(root.join("private")), Some(&vault_path)).unwrap();
        let binding = VaultBinding {
            scope: HistoryScope {
                space_id: SpaceId::from_bytes([1; 16]),
                incarnation: HistoryIncarnation::from_bytes([2; 16]),
            },
            generation: digest(b"fixture generation"),
            root_identity: file_identity(&roots.vault().unwrap().root_identity()),
            cursor: SpaceSeq::ZERO,
        };
        (directory, roots, binding)
    }

    #[test]
    fn schema_updates_and_preserves_manual_edits_and_unrelated_files() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let schema = |bytes: &[u8]| Some((Version::Schema(digest(bytes)), bytes.to_vec()));
        let target = Target::Schema;
        let path = target.path().to_owned();
        let absolute = vault.path_for_watcher().join(&path);
        let other = absolute.with_file_name("untouched.md");
        state
            .update(vault, target.clone(), schema(b"initial"))
            .unwrap();
        fs::write(&other, "unrelated").unwrap();
        state
            .update(vault, target.clone(), schema(b"approved"))
            .unwrap();
        assert_eq!(fs::read(&absolute).unwrap(), b"approved");
        fs::write(&absolute, "external").unwrap();
        state.observe_reserved(vault, &path).unwrap();
        state
            .update(vault, target.clone(), schema(b"newer canonical"))
            .unwrap();
        state.update(vault, target, None).unwrap();
        assert_eq!(fs::read(&absolute).unwrap(), b"external");
        assert_eq!(fs::read(&other).unwrap(), b"unrelated");
        assert!(
            state
                .conflicts()
                .any(|issue| issue.path == path
                    && issue.kind == ReservedConflictKind::ExternalChange)
        );
    }

    #[test]
    fn skill_paths_require_a_portable_filename_and_a_reserved_parent() {
        let root = [".abilities".into()];
        assert!(ability_path(&root, &"a".repeat(252)).is_ok());
        assert!(ability_path(&root, &"a".repeat(253)).is_err());
        assert!(ability_path(&root, "../other").is_err());
        assert!(ability_path(&[".git".into(), ".abilities".into()], "test").is_err());
        assert!(ability_path(&["project".into(), "visible".into()], "test").is_err());
        assert!(
            ability_path(
                &["project".into(), "sub".into(), ".abilities".into()],
                "test"
            )
            .is_err()
        );
    }

    #[test]
    fn skill_rename_retains_manual_edits_but_retires_confirmed_files() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([1; 16]);
        let revision = RevisionId::from_bytes([2; 16]);
        let desired =
            |path: &Path| Some((path.to_owned(), revision.clone(), b"canonical".to_vec()));
        let initial = ability_path(&[".abilities".into()], "test").unwrap();
        let next = ability_path(&["project".into(), ".abilities".into()], "test").unwrap();
        let moved = ability_path(&["renamed".into(), ".abilities".into()], "test").unwrap();
        assert_eq!(initial, Path::new(".abilities/test.md"));
        assert_eq!(next, Path::new("project/.abilities/test.md"));
        for path in [&initial, &next, &moved] {
            assert_eq!(
                crate::paths::path_use(path),
                crate::paths::PathUse::Reserved
            );
        }
        state
            .update_ability(vault, &note, desired(&initial))
            .unwrap();
        state.update_ability(vault, &note, desired(&next)).unwrap();
        assert!(vault.read(&initial, 100).unwrap().is_none());
        fs::write(vault.path_for_watcher().join(&next), b"manual").unwrap();
        state.observe_reserved(vault, Path::new("other")).unwrap();
        assert!(!state.conflicts().any(|issue| issue.path == next));
        state.observe_reserved(vault, Path::new("project")).unwrap();
        assert!(state.conflicts().any(|issue| issue.path == next));
        drop(state);
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.update_ability(vault, &note, desired(&moved)).unwrap();
        assert_eq!(vault.read(&next, 100).unwrap().unwrap().bytes, b"manual");
        assert_eq!(
            vault.read(&moved, 100).unwrap().unwrap().bytes,
            b"canonical"
        );
        assert!(
            state
                .conflicts()
                .any(|issue| issue.path == next
                    && issue.kind == ReservedConflictKind::ExternalChange)
        );
        state.retain_abilities(vault, &[]).unwrap();
        assert!(vault.read(&moved, 100).unwrap().is_none());
        assert_eq!(vault.read(&next, 100).unwrap().unwrap().bytes, b"manual");
    }

    #[test]
    fn startup_never_publishes_a_stage_without_fresh_authority() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Ability(NoteId::from_bytes([1; 16]), ".abilities/test.md".into());
        let path = target.path();
        vault.create_dir_all(path.parent().unwrap()).unwrap();
        let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
        let stamp = vault.stage(path, &slot, b"unpublished").unwrap();
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot,
            next: Some(Published {
                version: Version::Ability(RevisionId::from_bytes([2; 16])),
                stamp,
            }),
        });
        state.save(record).unwrap();
        drop(state);
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.recover(vault).unwrap();
        assert!(vault.read(path, 100).unwrap().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_schema_writer_is_retained_without_blocking_later_publication() {
        use std::io::Write;

        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let schema = |bytes: &[u8]| Some((Version::Schema(digest(bytes)), bytes.to_vec()));
        let target = Target::Schema;
        let path = target.path().to_owned();
        state
            .update(vault, target.clone(), schema(b"first"))
            .unwrap();
        let mut editor = fs::OpenOptions::new()
            .write(true)
            .open(vault.path_for_watcher().join(&path))
            .unwrap();
        state
            .update(vault, target.clone(), schema(b"second"))
            .unwrap();
        let retained = state
            .conflicts()
            .find(|issue| issue.kind == ReservedConflictKind::RetainedCapture)
            .and_then(|issue| issue.preserved_path.clone())
            .expect("open writer must retain its inode");
        editor.write_all(b"saved").unwrap();
        drop(editor);
        assert_eq!(fs::read(&retained).unwrap(), b"saved");
        state.update(vault, target, schema(b"third")).unwrap();
        assert_eq!(vault.read(&path, 8).unwrap().unwrap().bytes, b"third");
        assert_eq!(fs::read(&retained).unwrap(), b"saved");
    }
}
