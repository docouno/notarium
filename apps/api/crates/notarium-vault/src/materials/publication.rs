//! A reserved projection owns only paths and objects confirmed in its journal.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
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
    ability::{ABILITIES_FOLDER_SLUG, FolderName, PROJECT_ABILITIES_FOLDER_SLUG},
    unicode::{PortableFilename, lookup_key},
};
use serde::{Deserialize, Serialize};

use super::{FIELDS_SCHEMA_PATH, no_access, schema_yaml};
use crate::{
    filesystem::{
        CaptureCleanup, EntryFingerprint, FileStamp, GitBusy, Publication, PublishMode, StampMatch,
        VaultDir, Withdrawal, is_internal_name, open_existing_private_state_dir,
        open_private_state_dir, path_error, random_digest, sync_dir,
    },
    journal::{read_records, write_record},
    paths::{digest, file_identity, watcher_key},
};

const RECORD_EXTENSION: &str = "material";
const SLOT_EXTENSION: &str = "material-slot";
// Both record shapes hold a fixed number of stamps and bounded relative
// paths (up to MAX_RELATIVE_PATH_BYTES across nested project trees),
// independent of edit count.
const MAX_RECORD_BYTES: u64 = 128 * 1024;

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
#[serde(deny_unknown_fields)]
pub struct ReservedConflict {
    pub path: PathBuf,
    pub kind: ReservedConflictKind,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub preserved_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    let (last, parents) = folders.split_last().ok_or_else(invalid)?;
    if folders.len() > notarium_core::model::MAX_FOLDER_DEPTH {
        return Err(invalid());
    }
    let canonical_dir = match (parents.is_empty(), FolderName::classify(&lookup_key(last))) {
        (_, FolderName::Abilities) => ABILITIES_FOLDER_SLUG,
        (true, FolderName::ProjectAbilities) => PROJECT_ABILITIES_FOLDER_SLUG,
        _ => return Err(invalid()),
    };
    let mut path = PathBuf::new();
    for folder in parents {
        if folder.starts_with('.') {
            return Err(invalid());
        }
        path.push(PortableFilename::parse(folder)?.as_str());
    }
    let file = PortableFilename::note_slug(slug)?;
    if slug.starts_with('.') || is_internal_name(OsStr::new(file.as_str())) {
        return Err(invalid());
    }
    path.push(canonical_dir);
    path.push(file.as_str());
    if path.as_os_str().len() > notarium_canonical::vault::MAX_RELATIVE_PATH_BYTES {
        return Err(invalid());
    }
    Ok(path)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Version {
    Schema(ContentDigest),
    Ability(RevisionId),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Published {
    version: Version,
    stamp: FileStamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Pending {
    Staging {
        slot: PathBuf,
    },
    Ready {
        slot: PathBuf,
        #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
        next: Option<Published>,
    },
    Cleanup {
        slot: PathBuf,
        displaced: FileStamp,
        disposing: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    scope: HistoryScope,
    generation: ContentDigest,
    root_identity: ContentDigest,
    target: Target,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    current: Option<Published>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pending: Option<Pending>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    conflict: Option<ReservedConflict>,
}

impl Record {
    fn watch_keys(&self) -> impl Iterator<Item = (PathBuf, Target)> + '_ {
        let slot = self.pending.as_ref().map(|pending| match pending {
            Pending::Staging { slot }
            | Pending::Ready { slot, .. }
            | Pending::Cleanup { slot, .. } => slot.as_path(),
        });
        std::iter::once(self.target.path())
            .chain(slot)
            .map(|path| (watcher_key(path), self.target.clone()))
    }

    fn external_change(&self) -> bool {
        self.conflict
            .as_ref()
            .is_some_and(|issue| issue.kind == ReservedConflictKind::ExternalChange)
    }

    fn is_uncertain(&self) -> bool {
        self.conflict
            .as_ref()
            .is_some_and(|issue| issue.kind == ReservedConflictKind::PublicationUncertain)
    }

    fn flag_external_change(&mut self) -> bool {
        if self.is_uncertain() {
            return false;
        }
        self.set_conflict(ReservedConflictKind::ExternalChange);
        true
    }

    fn flag_publication_uncertain(&mut self) {
        self.set_conflict(ReservedConflictKind::PublicationUncertain);
    }

    fn can_replace_missing(&self) -> bool {
        self.conflict.as_ref().is_none_or(|issue| {
            matches!(
                issue.kind,
                ReservedConflictKind::ExternalChange | ReservedConflictKind::PublicationUncertain
            )
        })
    }

    fn set_conflict(&mut self, kind: ReservedConflictKind) {
        self.conflict = Some(ReservedConflict {
            path: self.target.path().to_owned(),
            kind,
            preserved_path: None,
        });
    }
}

// An editor can recreate a shared slot after the original inode was
// parked. Each location has its own durable entry. Resolve absolute
// locations again under the verified roots before reporting them.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SlotRecord {
    scope: HistoryScope,
    generation: ContentDigest,
    root_identity: ContentDigest,
    path: PathBuf,
    private: bool,
    kind: ReservedConflictKind,
}

impl SlotRecord {
    fn name(&self) -> String {
        let key = digest(self.path.as_os_str().as_encoded_bytes()).to_hex();
        let location = if self.private { "private" } else { "shared" };
        format!("{location}-{key}.{SLOT_EXTENSION}")
    }

    fn conflict(&self, preserved_path: Option<PathBuf>) -> ReservedConflict {
        ReservedConflict {
            path: self.path.clone(),
            kind: self.kind,
            preserved_path,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BlockedReadySlot {
    slot: PathBuf,
    slot_state: EntryFingerprint,
}

pub struct ReservedMaterials {
    state_dir: Dir,
    binding: VaultBinding,
    records: BTreeMap<Target, Record>,
    conflicting: BTreeSet<Target>,
    // Retry an unchanged blocked publication on a disk event or inventory,
    // never on an unrelated change to a note in the Space.
    // Some(None) is a blocked withdrawal after the descriptor was removed.
    blocked_schema: Option<Option<ContentDigest>>,
    // Targets whose current ExternalChange came from a path error rather than
    // a manual file edit. Prevents observe_record from clearing and re-saving
    // the conflict on every poll when the previously published file is intact.
    path_error_targets: BTreeSet<Target>,
    // Intact live Pending::Ready slots whose publication failed with a path
    // error. Used to suppress self-created watcher echoes and cleanly retire
    // or reuse the staged slot on later target changes.
    ready_path_errors: BTreeMap<Target, BlockedReadySlot>,
    // Keyed by (watcher_key(path), exact path, private) so case- and
    // Unicode-varied directory events find all matching slots while keeping
    // distinct raw spellings separate.
    slots: BTreeMap<(PathBuf, PathBuf, bool), ReservedConflict>,
    // Target order supports note renames. Path order limits watcher probes
    // to the observed file or subtree, including blocked publications.
    paths: BTreeSet<(PathBuf, Target)>,
    // Recomputed from the current canonical bindings on each seed. Never
    // use an unrepresentable path for filesystem I/O or crash recovery.
    invalid_paths: BTreeMap<NoteId, ReservedConflict>,
    pub(crate) conflicts_dirty: bool,
}

impl ReservedMaterials {
    /// Precheck the private `vault-materials-<space>` state directory before
    /// replacing an active vault binding so bad permissions or symlink tampering
    /// fail before `bind_vault`.
    pub fn check_state_dir(
        private_root: &Dir,
        space_id: &notarium_core::ids::SpaceId,
    ) -> Result<(), MaterialError> {
        let name = format!("vault-materials-{space_id}");
        match open_existing_private_state_dir(private_root, std::ffi::OsStr::new(&name)) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(MaterialError::Journal(error)),
        }
    }

    /// Use a generation-specific journal and reject mismatched history or roots.
    /// The vault worker holds the private worker lock for the journal lifetime.
    pub fn open(private_root: &Dir, binding: &VaultBinding) -> Result<Self, MaterialError> {
        let space_dir = open_private_state_dir(
            private_root,
            &format!("vault-materials-{}", binding.scope.space_id),
        )?;
        let state_dir = open_private_state_dir(&space_dir, &binding.generation.to_hex())?;
        crate::journal::clear_unfinished_writes(&state_dir).map_err(MaterialError::Journal)?;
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
        let mut slots = BTreeMap::new();
        for (name, entry) in
            read_records::<SlotRecord>(&state_dir, SLOT_EXTENSION, MAX_RECORD_BYTES)?
        {
            if entry.name() != name
                || entry.generation != binding.generation
                || entry.scope != binding.scope
                || entry.root_identity != binding.root_identity
            {
                return Err(invalid_record().into());
            }
            slots.insert(
                (watcher_key(&entry.path), entry.path.clone(), entry.private),
                entry.conflict(None),
            );
        }
        Ok(Self {
            state_dir,
            slots,
            binding: binding.clone(),
            paths: records
                .values()
                .flat_map(Record::watch_keys)
                .chain(std::iter::once((
                    watcher_key(Target::Schema.path()),
                    Target::Schema,
                )))
                .collect(),
            conflicting: records
                .values()
                .filter(|record| record.conflict.is_some())
                .map(|record| record.target.clone())
                .collect(),
            records,
            blocked_schema: None,
            path_error_targets: BTreeSet::new(),
            ready_path_errors: BTreeMap::new(),
            invalid_paths: BTreeMap::new(),
            conflicts_dirty: true,
        })
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &ReservedConflict> {
        self.conflicting
            .iter()
            .filter_map(|target| self.records[target].conflict.as_ref())
            .chain(self.slots.values())
            .chain(self.invalid_paths.values())
    }

    // A private entry observed on replay disproves a completed unlink.
    // Revoke every stale marker up front before any later Git wait or
    // per-target recovery work can lose that observation.
    #[cfg(unix)]
    pub(crate) fn revalidate_disposals(&mut self, vault: &VaultDir) -> Result<(), MaterialError> {
        self.check_root(vault)?;
        let targets: Vec<_> = self.records.keys().cloned().collect();
        for target in targets {
            let mut record = self.record(&target);
            if let Some(Pending::Cleanup {
                slot,
                displaced,
                disposing: true,
            }) = record.pending.clone()
                && !matches!(vault.recovered_capture(&slot), Ok(None))
            {
                record.pending = Some(Pending::Cleanup {
                    slot,
                    displaced,
                    disposing: false,
                });
                self.save(record)?;
            }
        }
        Ok(())
    }

    pub fn recover(&mut self, vault: &VaultDir) -> Result<(), MaterialError> {
        self.check_root(vault)?;
        #[cfg(unix)]
        self.revalidate_disposals(vault)?;
        self.locate_slots(vault, Path::new(""))?;
        let targets: Vec<_> = self.records.keys().cloned().collect();
        for target in targets {
            let record = self.record(&target);
            if record.pending.is_some()
                && let Err(error) = self.recover_record(vault, record, None)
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
        self.observe_reserved(vault, Target::Schema.path())?;
        self.refresh_schema(vault, store, ctx).await
    }

    /// The watcher and inventory separately check for drift on disk.
    /// A canonical range with the same descriptor needs no YAML or file I/O.
    pub(crate) async fn refresh_schema(
        &mut self,
        vault: &VaultDir,
        store: &CanonicalStore,
        ctx: &SpaceContext,
    ) -> Result<(), MaterialError> {
        self.check_root(vault)?;
        ctx.check_current(&self.binding.scope)?;
        let schema = match store.read_vault_schema(ctx).await {
            Ok(schema) => schema,
            Err(error) if no_access(&error) => None,
            Err(error) => return Err(error.into()),
        };
        let record = self.records.get(&Target::Schema);
        let current = record.and_then(|record| record.current.as_ref());
        let fingerprint = schema.as_ref().map(|schema| schema.fingerprint);
        if self.blocked_schema == Some(fingerprint) {
            return Ok(());
        }
        self.blocked_schema = None;
        let next = fingerprint.map(Version::Schema);
        if record.is_none_or(|record| record.pending.is_none() && record.conflict.is_none())
            && current.map(|file| &file.version) == next.as_ref()
        {
            return Ok(());
        }
        self.update(
            vault,
            Target::Schema,
            schema.map(|schema| {
                (
                    Version::Schema(schema.fingerprint),
                    schema_yaml(&schema.fields).into_bytes(),
                )
            }),
        )?;
        if self
            .records
            .get(&Target::Schema)
            .is_some_and(Record::external_change)
        {
            self.blocked_schema = Some(fingerprint);
        }
        Ok(())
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
            let validated = match ability_path(&value.folders, &value.slug) {
                Ok(path) => match vault.validate_publication_path(&path) {
                    Ok(()) => Ok(path),
                    Err(error) if path_error(&error) => Err(path),
                    Err(error) => return Err(error.into()),
                },
                Err(_) => Err(value
                    .folders
                    .iter()
                    .collect::<PathBuf>()
                    .join(format!("{}.md", value.slug))),
            };
            let path = match validated {
                Ok(path) => path,
                Err(path) => {
                    self.conflicts_dirty = true;
                    self.invalid_paths.insert(
                        note.clone(),
                        ReservedConflict {
                            path,
                            kind: ReservedConflictKind::InvalidPath,
                            preserved_path: None,
                        },
                    );
                    return self.update_ability(vault, note, None);
                }
            };
            // Project renames can exchange two occupied Skill paths while
            // offline. Retire a former owner only after confirming that it
            // moved. Normal withdrawal preserves unrecognized disk edits.
            let former: Vec<_> = self
                .targets_under(&path)
                .filter_map(|target| match target {
                    Target::Ability(id, prior)
                        if id != note && self.records[target].current.is_some() =>
                    {
                        Some((id.clone(), prior.clone()))
                    }
                    _ => None,
                })
                .collect();
            for (owner, prior_path) in former {
                let previous = match store.read_vault_ability(ctx, &owner).await {
                    Ok(value) => value,
                    Err(error) if no_access(&error) => None,
                    Err(error) => return Err(error.into()),
                };
                if previous.is_some_and(|prior| {
                    ability_path(&prior.folders, &prior.slug)
                        .is_ok_and(|prior| watcher_key(&prior) == watcher_key(&path))
                }) {
                    continue;
                }
                self.update(vault, Target::Ability(owner, prior_path), None)?;
            }
            Some((path, value.note.revision, value.carrier.into_bytes()))
        } else {
            None
        };
        self.conflicts_dirty |= self.invalid_paths.remove(note).is_some();
        self.update_ability(vault, note, desired)
    }

    fn update_ability(
        &mut self,
        vault: &VaultDir,
        note: &NoteId,
        desired: Option<(PathBuf, RevisionId, Vec<u8>)>,
    ) -> Result<(), MaterialError> {
        self.update_ability_after_withdrawal(vault, note, desired, || Ok(()))
    }

    fn update_ability_after_withdrawal(
        &mut self,
        vault: &VaultDir,
        note: &NoteId,
        desired: Option<(PathBuf, RevisionId, Vec<u8>)>,
        after_withdrawal: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), MaterialError> {
        // A rename changes the reserved path even if the body and revision
        // stay the same. Withdraw only previously witnessed, unchanged files.
        let mut stale: Vec<_> = self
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
        if let Some((path, revision, bytes)) = desired {
            // An interrupted withdrawal can still leave a usable spelling witness.
            for target in &stale {
                let prior = self.record(target);
                if prior.pending.is_some()
                    && let Err(error) = self.recover_record(vault, prior, None)
                {
                    self.flag_path_error(target, error)?;
                }
            }
            // If an ancestor folder was case-renamed on disk (e.g. `team -> Team`),
            // the published file already lives at `path` with the exact same file
            // stamp while the old spelling is gone. Adopt that record before
            // `observe_record` or `update_record` flags either spelling as a conflict,
            // and complete an interrupted adoption idempotently if a crash occurred
            // between saving the new record and clearing the old spelling.
            let desired_target = Target::Ability(note.clone(), path.clone());
            let desired_key = watcher_key(&path);
            let desired_free = self.records.get(&desired_target).is_none_or(|record| {
                record.current.is_none()
                    && record.pending.is_none()
                    && (record.conflict.is_none() || record.external_change())
            });
            if desired_free {
                let mut adopted_from = None;
                for target in &stale {
                    let Some(prior) = self.records.get(target) else {
                        continue;
                    };
                    if prior.pending.is_some()
                        || (prior.conflict.is_some() && !prior.external_change())
                    {
                        continue;
                    }
                    let Some(published) = prior.current.clone() else {
                        continue;
                    };
                    if watcher_key(target.path()) != desired_key {
                        continue;
                    }
                    let old_absent = match vault.entry_kind_exact(target.path()) {
                        Ok(None) => true,
                        Ok(Some(_)) => false,
                        Err(error) if path_error(&error) => false,
                        Err(error) => return Err(error.into()),
                    };
                    if !old_absent {
                        continue;
                    }
                    let new_matches = match vault.matches_stamp(&path, Some(&published.stamp)) {
                        Ok(matched) => matched,
                        Err(error) if path_error(&error) => false,
                        Err(error) => return Err(error.into()),
                    };
                    if new_matches {
                        let mut adopted = self.record(&desired_target);
                        adopted.current = Some(published);
                        adopted.conflict = None;
                        self.save(adopted)?;
                        let mut cleared = self.record(target);
                        cleared.current = None;
                        cleared.conflict = None;
                        self.save(cleared)?;
                        adopted_from = Some(target.clone());
                        break;
                    }
                }
                if let Some(old_target) = adopted_from {
                    stale.retain(|target| target != &old_target);
                }
            }
            let desired_adopted = self.records.get(&desired_target).and_then(|record| {
                (record.pending.is_none()
                    && (record.conflict.is_none() || record.external_change()))
                .then(|| record.current.clone())
                .flatten()
            });
            if let Some(existing_published) = desired_adopted {
                let mut cleared_targets = Vec::new();
                for target in &stale {
                    let Some(prior) = self.records.get(target) else {
                        continue;
                    };
                    if prior.pending.is_some()
                        || (prior.conflict.is_some() && !prior.external_change())
                        || prior.current.as_ref() != Some(&existing_published)
                        || watcher_key(target.path()) != desired_key
                    {
                        continue;
                    }
                    let old_absent = match vault.entry_kind_exact(target.path()) {
                        Ok(None) => true,
                        Ok(Some(_)) => false,
                        Err(error) if path_error(&error) => false,
                        Err(error) => return Err(error.into()),
                    };
                    if old_absent {
                        let mut cleared = self.record(target);
                        cleared.current = None;
                        cleared.conflict = None;
                        self.save(cleared)?;
                        cleared_targets.push(target.clone());
                    }
                }
                if !cleared_targets.is_empty() {
                    stale.retain(|target| !cleared_targets.contains(target));
                }
            }
            for target in &stale {
                if self
                    .records
                    .get(target)
                    .is_some_and(|record| record.current.is_some())
                {
                    self.observe_record(vault, target)?;
                }
            }
            // Cancel unpublished targets even if the next name is also
            // blocked. A pending operation or a real file still owns its path.
            for target in &stale {
                if self
                    .records
                    .get(target)
                    .is_some_and(|record| record.current.is_none() && record.pending.is_none())
                {
                    self.update(vault, target.clone(), None)?;
                }
            }
            // Keep the old spelling as a witness until the new name is
            // confirmed. Never move an entire project or a manual edit.
            let source = stale.iter().find_map(|target| {
                let prior = self.records.get(target)?;
                let stamp = &prior.current.as_ref()?.stamp;
                if prior.pending.is_some() || (prior.conflict.is_some() && !prior.external_change())
                {
                    return None;
                }
                // Multiple former names can survive manual edits. Only the
                // verified alias of this destination can authorize a respelling.
                vault
                    .spelling_source(&path, PublishMode::Retiring(target.path(), stamp))
                    .ok()
                    .flatten()?;
                Some((target.path(), stamp.clone()))
            });
            let mut mode = source
                .as_ref()
                .map_or(PublishMode::Regular, |(path, stamp)| {
                    PublishMode::Retiring(path, stamp)
                });
            let retiring_alias = match vault.matches_retiring_alias(&path, mode) {
                Ok(alias) => alias,
                Err(error) => {
                    self.refresh_stale_path_errors(vault, &stale, None)?;
                    return self
                        .flag_path_error(&Target::Ability(note.clone(), path), error.into());
                }
            };
            let mut retired_alias = None;
            if retiring_alias {
                // Both spellings refer to the same bound object on this
                // volume. Its old record owns the withdrawal and recovery.
                let PublishMode::Retiring(old_path, _) = mode else {
                    unreachable!()
                };
                retired_alias = Some(old_path.to_owned());
                self.update(
                    vault,
                    Target::Ability(note.clone(), old_path.to_owned()),
                    None,
                )?;
                after_withdrawal()?;
                mode = PublishMode::Regular;
            }
            let target = Target::Ability(note.clone(), path);
            if let Err(error) = self.update_record(
                vault,
                &target,
                Some((Version::Ability(revision), bytes)),
                mode,
            ) {
                self.flag_path_error(&target, error)?;
            }
            if self
                .records
                .get(&target)
                .is_none_or(|record| record.conflict.is_some() || record.pending.is_some())
            {
                self.refresh_stale_path_errors(vault, &stale, retired_alias.as_deref())?;
                return Ok(());
            }
        }
        for target in stale {
            self.update(vault, target, None)?;
        }
        Ok(())
    }

    fn refresh_stale_path_errors(
        &mut self,
        vault: &VaultDir,
        stale: &[Target],
        skip: Option<&Path>,
    ) -> Result<(), MaterialError> {
        for target in stale {
            if skip.is_some_and(|path| target.path() == path) {
                continue;
            }
            if self
                .records
                .get(target)
                .is_some_and(|record| record.current.is_some() && record.pending.is_none())
                && self.path_error_targets.remove(target)
            {
                self.observe_record(vault, target)?;
            }
        }
        Ok(())
    }

    pub(crate) fn withdraw_ability(
        &mut self,
        vault: &VaultDir,
        note: &NoteId,
    ) -> Result<(), MaterialError> {
        self.update_ability(vault, note, None)?;
        self.conflicts_dirty |= self.invalid_paths.remove(note).is_some();
        Ok(())
    }

    pub fn retain_abilities(
        &mut self,
        vault: &VaultDir,
        bindings: &[NoteId],
    ) -> Result<(), MaterialError> {
        let bound: BTreeSet<_> = bindings.iter().collect();
        let previous = self.invalid_paths.len();
        self.invalid_paths.retain(|id, _| bound.contains(id));
        self.conflicts_dirty |= self.invalid_paths.len() != previous;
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

    pub(crate) fn poll_paths(&self) -> impl Iterator<Item = &Path> {
        // The schema path is reserved even before its first publication.
        self.records
            .keys()
            .chain([&Target::Schema])
            .map(Target::path)
            .chain(self.slots.keys().map(|(_, slot, _)| slot.as_path()))
    }

    pub(crate) fn tracks_subtree(&self, path: &Path) -> bool {
        if self.targets_under(path).next().is_some() {
            return true;
        }
        let key = watcher_key(path);
        self.slots
            .range((key.clone(), PathBuf::new(), false)..)
            .next()
            .is_some_and(|((slot_key, _, _), _)| slot_key.starts_with(&key))
    }

    fn targets_under(&self, path: &Path) -> impl Iterator<Item = &Target> {
        let key = watcher_key(path);
        self.paths
            .range((key.clone(), Target::Schema)..)
            .take_while(move |(material, _)| material.starts_with(&key))
            .map(|(_, target)| target)
    }

    /// Watcher observations only diagnose drift. They never import reserved
    /// documents or change the approved schema or ability revision.
    pub(crate) fn observe_reserved(
        &mut self,
        vault: &VaultDir,
        path: &Path,
    ) -> Result<(bool, BTreeSet<NoteId>), MaterialError> {
        self.check_root(vault)?;
        self.locate_slots(vault, path)?;
        let mut schema = false;
        let mut abilities = BTreeSet::new();
        // A directory event may include both a target and its staged sibling.
        let targets: BTreeSet<_> = self.targets_under(path).cloned().collect();
        for target in targets {
            if self.is_self_ready_slot_event(vault, &target, path) {
                continue;
            }
            // A manual save may have won the name either before staging
            // or during publication. Both cases need a fresh authority check.
            if self.record(&target).conflict.is_some() {
                match &target {
                    Target::Schema => {
                        self.blocked_schema = None;
                        schema = true;
                    }
                    Target::Ability(id, _) => {
                        abilities.insert(id.clone());
                    }
                }
            }
            self.observe_record(vault, &target)?;
        }
        Ok((schema, abilities))
    }

    fn is_self_ready_slot_event(
        &self,
        vault: &VaultDir,
        target: &Target,
        event_path: &Path,
    ) -> bool {
        let Some(blocked) = self.ready_path_errors.get(target) else {
            return false;
        };
        if watcher_key(event_path) != watcher_key(&blocked.slot) {
            return false;
        }
        let Some(record) = self.records.get(target) else {
            return false;
        };
        let Some(Pending::Ready { slot, next }) = &record.pending else {
            return false;
        };
        if slot != &blocked.slot || !record.external_change() {
            return false;
        }
        if capture_entry_state(vault, slot).as_ref() != Some(&blocked.slot_state) {
            return false;
        }
        let expected = record.current.as_ref().map(|item| &item.stamp);
        let desired = next.as_ref().map(|item| &item.stamp);
        matches!(vault.matches_stamp(target.path(), expected), Ok(true))
            && matches!(vault.matches_stamp(slot, desired), Ok(true))
    }

    fn observe_record(&mut self, vault: &VaultDir, target: &Target) -> Result<(), MaterialError> {
        let mut record = self.record(target);
        let expected = record.current.as_ref().map(|item| &item.stamp);
        if record.pending.is_some()
            || (record.conflict.is_some()
                && (expected.is_none() || self.path_error_targets.contains(target)))
        {
            return Ok(());
        }
        match vault.matches_stamp(target.path(), expected) {
            Ok(true) if record.conflict.is_some() => record.conflict = None,
            Ok(false) if record.conflict.is_none() => {
                let _ = record.flag_external_change();
            }
            Ok(_) => return Ok(()),
            Err(error) if path_error(&error) => {
                if !record.flag_external_change() {
                    return Ok(());
                }
            }
            Err(error) => return Err(error.into()),
        }
        self.save(record)
    }

    fn update(
        &mut self,
        vault: &VaultDir,
        target: Target,
        desired: Option<(Version, Vec<u8>)>,
    ) -> Result<(), MaterialError> {
        self.check_root(vault)?;
        match self.update_record(vault, &target, desired, PublishMode::Regular) {
            Ok(()) => Ok(()),
            Err(error) => self.flag_path_error(&target, error),
        }
    }

    fn try_reuse_ready(
        &mut self,
        vault: &VaultDir,
        record: &mut Record,
        desired: Option<&(Version, Vec<u8>)>,
        mode: PublishMode<'_>,
    ) -> Result<bool, MaterialError> {
        let Some(Pending::Ready { slot, next }) = record.pending.clone() else {
            return Ok(false);
        };
        let matches_desired = match (&next, desired) {
            (Some(existing), Some((version, bytes))) => {
                existing.version == *version
                    && existing.stamp.size == bytes.len() as u64
                    && existing.stamp.digest == digest(bytes)
                    && record.current.as_ref().map(|item| &item.version) != Some(version)
            }
            (None, None) => record.current.is_some(),
            _ => false,
        };
        if !matches_desired {
            return Ok(false);
        }
        let path = record.target.path().to_owned();
        vault.validate_publication_path(&path)?;
        let staged = next.as_ref().map(|item| &item.stamp);
        if !vault.matches_stamp(&slot, staged)? {
            return Ok(false);
        }
        let expected = record.current.as_ref().map(|item| &item.stamp);
        if !vault.matches_stamp(&path, expected)? {
            // If a previously live-blocked replacement now finds its target
            // gone, reuse the intact stage directly for a fresh rename.
            let can_promote_missing = next.is_some()
                && record.current.is_some()
                && record.can_replace_missing()
                && self
                    .ready_path_errors
                    .get(&record.target)
                    .is_some_and(|blocked| blocked.slot == slot)
                && vault.entry_kind(&path)?.is_none();
            if !can_promote_missing {
                return Ok(false);
            }
            record.current = None;
            self.save(record.clone())?;
        }
        if record.current.is_none()
            && desired.is_some()
            && let Target::Ability(owner, _) = &record.target
        {
            self.retire_former_owners(vault, &path, owner)?;
        }
        self.recover_record(vault, record.clone(), Some(mode))?;
        Ok(true)
    }

    fn retire_former_owners(
        &mut self,
        vault: &VaultDir,
        path: &Path,
        owner: &NoteId,
    ) -> Result<(), MaterialError> {
        // The path is confirmed empty. Retire the former owner's stale
        // witness before installing the new file, regardless of ID order.
        let former: Vec<_> = self
            .targets_under(path)
            .filter(|other| matches!(other, Target::Ability(id, _) if id != owner))
            .cloned()
            .collect();
        for other in former {
            let mut prior = self.record(&other);
            if prior.pending.is_none()
                && (other.path() == path
                    || matches!(vault.entry_kind_exact(other.path()), Ok(None)))
            {
                prior.current = None;
                prior.conflict = None;
                self.save(prior)?;
            }
        }
        Ok(())
    }

    fn update_record(
        &mut self,
        vault: &VaultDir,
        target: &Target,
        desired: Option<(Version, Vec<u8>)>,
        mode: PublishMode<'_>,
    ) -> Result<(), MaterialError> {
        let mut record = self.record(target);
        if self.try_reuse_ready(vault, &mut record, desired.as_ref(), mode)? {
            return Ok(());
        }
        let mut record = self.recover_record(vault, record, None)?;
        // A cancelled projection that never published has no file to
        // withdraw. Clear any stale conflict before probing the path.
        if desired.is_none() && matches!(target, Target::Ability(..)) && record.current.is_none() {
            record.conflict = None;
            return self.save(record);
        }
        let path = target.path().to_owned();
        let missing = if desired.is_none() {
            vault.entry_kind_exact(&path)?.is_none()
        } else {
            vault.entry_kind(&path)?.is_none()
        };
        if missing
            && record.can_replace_missing()
            && let (Some(current), Some((desired, _))) = (&record.current, &desired)
            && &current.version != desired
        {
            record.current = None;
        }
        let expected = record.current.as_ref().map(|published| &published.stamp);
        if desired.is_none() && missing {
            if record.current.take().is_some() || record.conflict.is_some() {
                record.conflict = None;
                self.save(record)?;
            }
            return Ok(());
        }
        if !vault.matches_stamp(&path, expected)? {
            record.flag_external_change();
            self.path_error_targets.remove(target);
            return self.save(record);
        }
        if record.current.as_ref().map(|value| &value.version)
            == desired.as_ref().map(|item| &item.0)
        {
            if record.conflict.take().is_some() {
                self.save(record)?;
            }
            return Ok(());
        }
        vault.validate_publication_path(&path)?;
        if expected.is_none()
            && desired.is_some()
            && let Target::Ability(owner, _) = target
        {
            self.retire_former_owners(vault, &path, owner)?;
        }
        let (slot, next) = if let Some((version, material)) = desired {
            let parent = vault.prepare_parent(&path, mode)?;
            if expected.is_none() {
                // A persistent alias must not produce a new stage on each
                // poll. Publication still repeats this check before rename.
                vault.check_new_name(&parent, &path, mode)?;
            }
            check_parent_writable(&parent)?;
            let slot = VaultDir::operation_slot(&path, &random_digest()?.to_hex())?;
            record.pending = Some(Pending::Staging { slot: slot.clone() });
            self.save(record.clone())?;
            let stamp = match vault.stage(&path, &slot, &material) {
                Ok(stamp) => stamp,
                Err(error) => {
                    if path_error(&error) && matches!(vault.entry_kind(&slot), Ok(None)) {
                        record.pending = None;
                        let _ = record.flag_external_change();
                        self.save(record)?;
                    }
                    return Err(error.into());
                }
            };
            (slot, Some(Published { version, stamp }))
        } else {
            let parent = vault.open_dir(path.parent().unwrap_or_else(|| Path::new("")))?;
            check_parent_writable(&parent)?;
            let slot = VaultDir::operation_slot(&path, &random_digest()?.to_hex())?;
            (slot, None)
        };
        record.pending = Some(Pending::Ready { slot, next });
        self.save(record.clone())?;
        self.recover_record(vault, record, Some(mode))?;
        Ok(())
    }

    fn recover_record(
        &mut self,
        vault: &VaultDir,
        mut record: Record,
        mode: Option<PublishMode<'_>>,
    ) -> Result<Record, MaterialError> {
        match record.pending.clone() {
            None => return Ok(record),
            Some(Pending::Staging { slot }) => {
                // A crash before persisting the created identity leaves no
                // authority to touch a partially staged or replaced entry.
                if vault.entry_kind(&slot)?.is_some() {
                    let location = shared_slot_present(vault, &slot)?
                        .then(|| vault.path_for_watcher().join(&slot));
                    self.archive_slot(
                        slot,
                        ReservedConflictKind::IncompleteStage,
                        SlotLocation::Shared(location),
                    )?;
                }
                self.path_error_targets.remove(&record.target);
                record.pending = None;
            }
            Some(Pending::Ready { slot, next }) => {
                if mode.is_none()
                    && self
                        .ready_path_errors
                        .get(&record.target)
                        .is_some_and(|blocked| blocked.slot == slot)
                    && let Some(existing) = &next
                    && vault.matches_stamp(&slot, Some(&existing.stamp))?
                    && !vault.matches_stamp(record.target.path(), Some(&existing.stamp))?
                {
                    // Our live staged file was never swapped. Retire it cleanly
                    // instead of treating a later target change as a displaced capture.
                    self.path_error_targets.remove(&record.target);
                    record.pending = Some(Pending::Cleanup {
                        slot,
                        displaced: existing.stamp.clone(),
                        disposing: false,
                    });
                    self.save(record.clone())?;
                    return self.recover_record(vault, record, None);
                }
                self.publish_ready(vault, &mut record, &slot, next, mode)?;
                return self.recover_record(vault, record, None);
            }
            Some(Pending::Cleanup {
                slot,
                displaced,
                disposing,
            }) => {
                let mut journal_error: Option<MaterialError> = None;
                let outcome = retire(vault, &slot, &displaced, disposing, || {
                    if !disposing {
                        record.pending = Some(Pending::Cleanup {
                            slot: slot.clone(),
                            displaced: displaced.clone(),
                            disposing: true,
                        });
                        if let Err(err) = self.save(record.clone()) {
                            journal_error = Some(err);
                            return Err(io::Error::other("material journal save failed"));
                        }
                    }
                    Ok(())
                });
                if let Some(err) = journal_error {
                    return Err(err);
                }
                let outcome = outcome?;
                #[cfg(unix)]
                if outcome.reset_disposing {
                    record.pending = Some(Pending::Cleanup {
                        slot: slot.clone(),
                        displaced: displaced.clone(),
                        disposing: false,
                    });
                    self.save(record.clone())?;
                }
                for location in outcome.retained {
                    self.archive_slot(
                        slot.clone(),
                        ReservedConflictKind::RetainedCapture,
                        location,
                    )?;
                }
                self.path_error_targets.remove(&record.target);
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
        mode: Option<PublishMode<'_>>,
    ) -> Result<(), MaterialError> {
        self.publish_ready_with(vault, record, slot, next, mode, publish)
    }

    fn publish_ready_with(
        &mut self,
        vault: &VaultDir,
        record: &mut Record,
        slot: &Path,
        next: Option<Published>,
        mode: Option<PublishMode<'_>>,
        publish_op: impl FnOnce(
            &VaultDir,
            &Path,
            &Path,
            Option<&FileStamp>,
            Option<&FileStamp>,
            PublishMode<'_>,
        ) -> io::Result<PublishOutcome>,
    ) -> Result<(), MaterialError> {
        let path = record.target.path().to_owned();
        let expected = record.current.as_ref().map(|item| &item.stamp);
        let desired = next.as_ref().map(|item| &item.stamp);

        let target_before = vault.check_stamp(&path, expected)?;
        let slot_before = vault.check_stamp(slot, desired)?;
        if target_before == StampMatch::Matched && slot_before == StampMatch::Unreadable {
            // The target still matches its pre-publication stamp, so the swap
            // has not happened; keep Pending::Ready retryable while access to
            // the staged file is denied.
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "staged material slot is unreadable",
            )
            .into());
        }
        let before = target_before == StampMatch::Matched && slot_before == StampMatch::Matched;
        if before && mode.is_none() {
            // Startup may settle an applied swap. An unpublished stage has
            // no current authorization; the caller will re-read the tip.
            self.path_error_targets.remove(&record.target);
            record.pending = next.map(|value| Pending::Cleanup {
                slot: slot.to_path_buf(),
                displaced: value.stamp,
                disposing: false,
            });
            return self.save(record.clone());
        }
        let syscall = mode
            .filter(|_| before)
            .map(|mode| publish_op(vault, &path, slot, expected, desired, mode));
        let slot_present = vault.entry_kind(slot)?.is_some();
        let applied = if let Some(desired) = desired {
            vault.matches_stamp(&path, Some(desired))?
        } else {
            // A new spelling can occupy the lookup key after withdrawal.
            slot_present && vault.entry_kind_exact(&path)?.is_none()
        };
        if applied {
            // Reestablish durability when replay observes an already applied
            // namespace change, including one whose original flush failed.
            vault.sync_parent(&path)?;
            if expected.is_none() && slot_present {
                let location =
                    shared_slot_present(vault, slot)?.then(|| vault.path_for_watcher().join(slot));
                self.archive_slot(
                    slot.to_path_buf(),
                    ReservedConflictKind::DisplacedChange,
                    SlotLocation::Shared(location),
                )?;
            }
            record.pending = expected.map(|old| Pending::Cleanup {
                slot: slot.to_path_buf(),
                displaced: old.clone(),
                disposing: false,
            });
            record.current = next;
            record.conflict = None;
        } else if matches!(&syscall, Some(Err(error)) if is_git_busy(error)) {
            let Some(Err(error)) = syscall else {
                unreachable!();
            };
            // `check_git()` runs before any namespace mutation. Never archive a
            // phantom capture or untouched stage when Git modifies the target,
            // and never dispose a stage while Git holds the index lock.
            if !slot_present {
                record.pending = None;
            } else if let Some(desired) = desired
                && vault.matches_stamp(slot, Some(desired))?
            {
                record.pending = Some(Pending::Cleanup {
                    slot: slot.to_path_buf(),
                    displaced: desired.clone(),
                    disposing: false,
                });
            } else {
                self.archive_uncertain(vault, record, &path, slot, slot_present)?;
            }
            self.save(record.clone())?;
            return Err(error.into());
        } else {
            // I/O failure with unchanged preconditions is retryable. A namespace
            // mismatch may have captured external data and must preserve it.
            if matches!(&syscall, Some(Err(_)))
                && vault.matches_stamp(&path, expected)?
                && vault.matches_stamp(slot, desired)?
            {
                let Some(Err(error)) = syscall else {
                    unreachable!();
                };
                if mode.is_some() && path_error(&error) {
                    if desired.is_none() {
                        // Live withdrawal failed before creating `slot` and left
                        // `path` intact; clear the unused intent before flagging.
                        record.pending = None;
                        let _ = record.flag_external_change();
                        self.save(record.clone())?;
                    } else if let Some(slot_state) = capture_entry_state(vault, slot) {
                        self.ready_path_errors.insert(
                            record.target.clone(),
                            BlockedReadySlot {
                                slot: slot.to_path_buf(),
                                slot_state,
                            },
                        );
                    }
                }
                return Err(error.into());
            }
            let live_not_applied = mode.is_some()
                && match &syscall {
                    None
                    | Some(Ok(
                        PublishOutcome::NotAppliedMissing | PublishOutcome::NotAppliedConflict,
                    )) => true,
                    Some(Err(error)) => {
                        error.kind() == io::ErrorKind::NotFound
                            || (expected.is_none() && error.kind() == io::ErrorKind::AlreadyExists)
                    }
                    Some(Ok(PublishOutcome::Applied | PublishOutcome::PostMutationConflict)) => {
                        false
                    }
                };
            if live_not_applied && desired.is_none() && !slot_present {
                // Live withdrawal confirmed `rename_no_replace` never populated
                // `slot`. Never archive a phantom capture for an absent slot.
                record.pending = None;
                let missing = matches!(&syscall, Some(Ok(PublishOutcome::NotAppliedMissing)))
                    || vault.entry_kind_exact(&path)?.is_none();
                if missing {
                    record.current = None;
                    record.conflict = None;
                } else {
                    let _ = record.flag_external_change();
                    self.path_error_targets.remove(&record.target);
                }
            } else if live_not_applied
                && let Some(desired) = desired
                && vault.matches_stamp(slot, Some(desired))?
            {
                // Live publication did not move our untouched stage file.
                // Retire it cleanly instead of abandoning it as a displaced slot.
                record.pending = Some(Pending::Cleanup {
                    slot: slot.to_path_buf(),
                    displaced: desired.clone(),
                    disposing: false,
                });
                let _ = record.flag_external_change();
                self.path_error_targets.remove(&record.target);
            } else {
                self.archive_uncertain(vault, record, &path, slot, slot_present)?;
            }
        }
        self.save(record.clone())
    }

    fn archive_uncertain(
        &mut self,
        vault: &VaultDir,
        record: &mut Record,
        path: &Path,
        slot: &Path,
        slot_present: bool,
    ) -> Result<(), MaterialError> {
        if slot_present {
            let location =
                shared_slot_present(vault, slot)?.then(|| vault.path_for_watcher().join(slot));
            self.archive_slot(
                slot.to_path_buf(),
                ReservedConflictKind::DisplacedChange,
                SlotLocation::Shared(location),
            )?;
        }
        let expected = record.current.as_ref().map(|item| &item.stamp);
        if !slot_present && !vault.matches_stamp(path, expected)? {
            // A missing shared slot does not prove that the displaced
            // object was retired. Keep this evidence after unbinding.
            self.archive_slot(
                slot.to_path_buf(),
                ReservedConflictKind::RetainedCapture,
                SlotLocation::Shared(None),
            )?;
        }
        record.flag_publication_uncertain();
        record.pending = None;
        Ok(())
    }

    fn record(&self, target: &Target) -> Record {
        self.records.get(target).cloned().unwrap_or_else(|| Record {
            scope: self.binding.scope.clone(),
            generation: self.binding.generation,
            root_identity: self.binding.root_identity,
            target: target.clone(),
            current: None,
            pending: None,
            conflict: None,
        })
    }

    fn save(&mut self, record: Record) -> Result<(), MaterialError> {
        // Rechecking a blocked publication must not sync an identical journal.
        if self.records.get(&record.target) == Some(&record) {
            self.sync_path_error_state(&record);
            return Ok(());
        }
        if record.current.is_none() && record.pending.is_none() && record.conflict.is_none() {
            if self.records.contains_key(&record.target) {
                match self.state_dir.remove_file(record.target.name()) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    result => result.map_err(MaterialError::Journal)?,
                }
                sync_dir(&self.state_dir).map_err(MaterialError::Journal)?;
                self.remove_record(&record.target);
            }
            self.sync_path_error_state(&record);
            return Ok(());
        }
        write_record(
            &self.state_dir,
            &record.target.name(),
            &record,
            MAX_RECORD_BYTES,
        )
        .map_err(MaterialError::Journal)?;
        self.remove_record(&record.target);
        self.paths.extend(record.watch_keys());
        if record.conflict.is_some() {
            self.conflicts_dirty = true;
            self.conflicting.insert(record.target.clone());
        }
        self.sync_path_error_state(&record);
        self.records.insert(record.target.clone(), record);
        Ok(())
    }

    fn sync_path_error_state(&mut self, record: &Record) {
        let keep_ready_error = matches!(
            &record.pending,
            Some(Pending::Ready { slot, .. })
                if self
                    .ready_path_errors
                    .get(&record.target)
                    .is_some_and(|blocked| &blocked.slot == slot)
        );
        if !keep_ready_error {
            self.ready_path_errors.remove(&record.target);
        }
        if !record.external_change() {
            self.path_error_targets.remove(&record.target);
        }
    }

    fn remove_record(&mut self, target: &Target) {
        if let Some(previous) = self.records.remove(target) {
            self.conflicts_dirty |= self.conflicting.remove(target);
            for key in previous.watch_keys() {
                if key.0 != Path::new(FIELDS_SCHEMA_PATH) {
                    self.paths.remove(&key);
                }
            }
        }
    }

    // Write the independent recovery record before clearing the pending
    // publication. Replay of the same slot and location is idempotent.
    fn archive_slot(
        &mut self,
        path: PathBuf,
        kind: ReservedConflictKind,
        location: SlotLocation,
    ) -> Result<(), MaterialError> {
        let (private, preserved_path) = match location {
            SlotLocation::Private(path) => (true, path),
            SlotLocation::Shared(path) => (false, path),
        };
        let entry = SlotRecord {
            scope: self.binding.scope.clone(),
            generation: self.binding.generation,
            root_identity: self.binding.root_identity,
            path,
            private,
            kind,
        };
        write_record(&self.state_dir, &entry.name(), &entry, MAX_RECORD_BYTES)
            .map_err(MaterialError::Journal)?;
        self.conflicts_dirty = true;
        self.slots.insert(
            (watcher_key(&entry.path), entry.path.clone(), private),
            entry.conflict(preserved_path),
        );
        Ok(())
    }

    fn locate_slots(&mut self, vault: &VaultDir, prefix: &Path) -> Result<(), MaterialError> {
        let key = watcher_key(prefix);
        for ((slot_key, slot, private), issue) in
            self.slots.range_mut((key.clone(), PathBuf::new(), false)..)
        {
            if !slot_key.starts_with(&key) {
                break;
            }
            let location = if *private {
                vault.recovered_capture(slot)?
            } else {
                shared_slot_present(vault, slot)?.then(|| vault.path_for_watcher().join(slot))
            };
            self.conflicts_dirty |= issue.preserved_path != location;
            issue.preserved_path = location;
        }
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
                if record.flag_external_change() {
                    self.save(record)?;
                    self.path_error_targets.insert(target.clone());
                }
                Ok(())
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

fn capture_entry_state(vault: &VaultDir, path: &Path) -> Option<EntryFingerprint> {
    let parent = path.parent()?;
    let name = path.file_name()?;
    let dir = vault.open_dir(parent).ok()?;
    let metadata = dir.symlink_metadata(name).ok()?;
    Some(EntryFingerprint::from_metadata(&metadata))
}

fn check_parent_writable(parent: &Dir) -> io::Result<()> {
    #[cfg(unix)]
    {
        use rustix::fs::{Access, AtFlags, accessat};
        accessat(
            parent,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        )?;
    }
    #[cfg(not(unix))]
    let _ = parent;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PublishOutcome {
    Applied,
    PostMutationConflict,
    NotAppliedMissing,
    NotAppliedConflict,
}

fn is_git_busy(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|cause| cause.is::<GitBusy>())
}

fn map_withdrawal(outcome: Withdrawal) -> PublishOutcome {
    match outcome {
        Withdrawal::Captured(_) => PublishOutcome::Applied,
        Withdrawal::Missing => PublishOutcome::NotAppliedMissing,
        Withdrawal::Conflict => PublishOutcome::NotAppliedConflict,
        Withdrawal::CapturedConflict => PublishOutcome::PostMutationConflict,
    }
}

fn publish(
    vault: &VaultDir,
    path: &Path,
    slot: &Path,
    expected: Option<&FileStamp>,
    desired: Option<&FileStamp>,
    mode: PublishMode<'_>,
) -> io::Result<PublishOutcome> {
    match (expected, desired) {
        (_, Some(staged)) => match vault.publish(path, slot, expected, staged, mode)? {
            Publication::Applied { .. } => Ok(PublishOutcome::Applied),
            Publication::Conflict => Ok(PublishOutcome::NotAppliedConflict),
        },
        (Some(old), None) => Ok(map_withdrawal(vault.withdraw(path, slot, old)?)),
        _ => Err(invalid_record()),
    }
}

// Keep the namespace even when the file cannot be located right now.
enum SlotLocation {
    Shared(Option<PathBuf>),
    Private(Option<PathBuf>),
}

fn shared_slot_present(vault: &VaultDir, slot: &Path) -> io::Result<bool> {
    match vault.entry_kind_exact(slot) {
        Ok(kind) => Ok(kind.is_some()),
        Err(error) if path_error(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

struct RetireOutcome {
    retained: Vec<SlotLocation>,
    #[cfg(unix)]
    reset_disposing: bool,
}

fn retire(
    vault: &VaultDir,
    slot: &Path,
    stamp: &FileStamp,
    disposing: bool,
    before_unlink: impl FnOnce() -> io::Result<()>,
) -> io::Result<RetireOutcome> {
    let mut retained = Vec::new();
    #[cfg(unix)]
    let mut reset_disposing = false;
    let shared = vault.path_for_watcher().join(slot);
    if !disposing && let Some(path) = vault.recovered_capture(slot)? {
        retained.push(SlotLocation::Private(Some(path)));
    } else {
        let cleanup = vault.clean_capture_durable(slot, stamp, disposing, before_unlink)?;
        #[cfg(unix)]
        if matches!(
            cleanup,
            CaptureCleanup::Retained { .. } | CaptureCleanup::Unlocated
        ) {
            reset_disposing = true;
        }
        match cleanup {
            CaptureCleanup::Removed => {}
            CaptureCleanup::Absent if disposing => {}
            CaptureCleanup::Absent => retained.push(SlotLocation::Shared(None)),
            CaptureCleanup::Unlocated => retained.push(SlotLocation::Private(None)),
            CaptureCleanup::Retained { path, .. } if path == shared => {
                let present = shared_slot_present(vault, slot)?;
                return Ok(RetireOutcome {
                    retained: vec![SlotLocation::Shared(present.then_some(path))],
                    #[cfg(unix)]
                    reset_disposing,
                });
            }
            CaptureCleanup::Retained { path, .. } => {
                retained.push(SlotLocation::Private(Some(path)))
            }
        }
    }
    if shared_slot_present(vault, slot)? {
        retained.push(SlotLocation::Shared(Some(shared)));
    }
    Ok(RetireOutcome {
        retained,
        #[cfg(unix)]
        reset_disposing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::filesystem::ValidatedRoots;
    #[cfg(unix)]
    use notarium_core::{
        epoch::DataRoot,
        ids::{HistoryIncarnation, SpaceId, SpaceSeq},
    };
    #[cfg(unix)]
    use std::fs;

    #[cfg(unix)]
    fn fixture() -> (tempfile::TempDir, ValidatedRoots, VaultBinding) {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let vault_path = root.join("vault");
        fs::create_dir(&vault_path).unwrap();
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

    #[cfg(unix)]
    #[test]
    fn withdrawing_an_ability_clears_its_invalid_path_conflict() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([1; 16]);
        let conflict = ReservedConflict {
            path: ".abilities/nonportable?.md".into(),
            kind: ReservedConflictKind::InvalidPath,
            preserved_path: None,
        };
        state.invalid_paths.insert(note.clone(), conflict.clone());
        assert_eq!(state.conflicts().next(), Some(&conflict));

        state.withdraw_ability(vault, &note).unwrap();

        assert!(state.conflicts().next().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sync_ability_withdraws_a_skill_after_its_project_path_becomes_invalid() {
        use notarium_canonical::{
            CanonicalConfig, CanonicalRuntime, CreateFolderSpec, CreateSpaceSpec,
        };
        use notarium_core::{
            auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
            classes::DocClass,
            ids::{
                CommandKey, FolderId, GrantId, InstallationId, LeaseEpoch, PrincipalId, RequestId,
            },
            ports::{
                CallBudget, CreateNoteAt, Mutation, NoteDestination, NoteWritePort, Preconditions,
                RenameProject,
            },
            receipt::CommandIdentity,
        };
        use std::time::Duration;

        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let config = CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            roots.data_root().clone(),
        );
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let scope = &binding.scope;
        let actor = PrincipalId::from_bytes([1; 16]);
        let epoch = LeaseEpoch::new(1).unwrap();
        store
            .create_space(CreateSpaceSpec {
                space_id: scope.space_id.clone(),
                incarnation: scope.incarnation,
                root_folder_id: FolderId::from_bytes([1; 16]),
                kind: SpaceKind::Personal,
                slug: "fixture".into(),
                owner: actor.clone(),
                active_epoch: epoch,
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let project = FolderId::from_bytes([2; 16]);
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: epoch,
                folder_id: project.clone(),
                parent: None,
                slug: "project".into(),
                display_name: "Project".into(),
                is_project: true,
                project_slug: Some("project".into()),
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let auth = VerifiedHuman::attest(
            actor.clone(),
            GrantId::from_bytes([1; 16]),
            BTreeMap::from([(
                scope.space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            )]),
            true,
        )
        .with_human_management(true);
        let ctx = SpaceContext::new(
            EngineAuthContext::for_human(auth),
            scope.clone(),
            CallBudget {
                request: RequestId::from_bytes([1; 16]),
                cancellation: Default::default(),
                remaining: Duration::from_secs(15),
            },
        )
        .unwrap();
        let identity = |tag| CommandIdentity {
            scope: scope.clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes([tag; 16]),
            hash: ContentDigest::from_bytes([tag; 32]),
        };
        let note = NoteId::from_bytes([1; 16]);
        let carrier = "---\nclass: skill\nkind: skill\nname: audit\n---\n# Audit\n";
        store
            .create_note_at(
                ctx.clone(),
                Mutation {
                    identity: identity(1),
                    preconditions: Preconditions::default(),
                    input: CreateNoteAt {
                        note: note.clone(),
                        destination: NoteDestination::EnsureSuffix {
                            base: Some(project.clone()),
                            suffix: ".abilities".into(),
                        },
                        slug: "audit".into(),
                        class: DocClass::Skill,
                        carrier: carrier.into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        state
            .sync_ability(vault, &store, &ctx, &note)
            .await
            .unwrap();
        let old_path = vault.path_for_watcher().join("project/.abilities/audit.md");
        assert_eq!(fs::read_to_string(&old_path).unwrap(), carrier);

        store
            .rename_project(
                ctx.clone(),
                Mutation {
                    identity: identity(2),
                    preconditions: Preconditions::default(),
                    input: RenameProject {
                        folder: project,
                        project_slug: Some(".hidden".into()),
                        display_name: None,
                    },
                },
            )
            .await
            .unwrap();
        state
            .sync_ability(vault, &store, &ctx, &note)
            .await
            .unwrap();

        assert_eq!(
            state
                .conflicts()
                .find(|conflict| conflict.kind == ReservedConflictKind::InvalidPath),
            Some(&ReservedConflict {
                path: ".hidden/.abilities/audit.md".into(),
                kind: ReservedConflictKind::InvalidPath,
                preserved_path: None,
            })
        );
        assert!(!old_path.exists());
        runtime.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn polling_an_unchanged_schema_conflict_does_not_replace_the_journal_record() {
        check_blocked_publication(Target::Schema, FIELDS_SCHEMA_PATH);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn polling_a_schema_directory_alias_keeps_the_conflict_until_release() {
        check_blocked_publication(Target::Schema, ".NOTARIUM");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn polling_a_schema_filename_alias_does_not_stage_a_replacement() {
        check_blocked_publication(Target::Schema, ".notarium/fields/Schema.yaml");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn polling_a_skill_filename_alias_does_not_stage_a_replacement() {
        let target = Target::Ability(NoteId::from_bytes([1; 16]), ".abilities/audit.md".into());
        check_blocked_publication(target, ".abilities/Audit.md");
    }

    #[cfg(unix)]
    fn check_blocked_publication(target: Target, blocker: &str) {
        use std::os::unix::fs::MetadataExt;
        use std::time::UNIX_EPOCH;

        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let root = vault.path_for_watcher();
        let occupied = root.join(blocker);
        let manual = if blocker == ".NOTARIUM" {
            occupied.join("manual")
        } else {
            occupied.clone()
        };
        fs::create_dir_all(manual.parent().unwrap()).unwrap();
        fs::write(&manual, b"manual").unwrap();
        // Even a stage created and removed in the same pass changes the directory mtime.
        let parent = fs::File::open(occupied.parent().unwrap()).unwrap();
        parent.set_modified(UNIX_EPOCH).unwrap();
        let (version, retry) = match &target {
            Target::Schema => (
                Version::Schema(digest(b"approved")),
                (true, BTreeSet::new()),
            ),
            Target::Ability(id, _) => (
                Version::Ability(RevisionId::from_bytes([2; 16])),
                (false, BTreeSet::from([id.clone()])),
            ),
        };
        let desired = Some((version, b"approved".to_vec()));
        let name = target.name();
        let open = |state: &ReservedMaterials| state.state_dir.open(&name).unwrap().into_std();
        state
            .update(vault, target.clone(), desired.clone())
            .unwrap();
        let original = open(&state);
        state.observe_reserved(vault, target.path()).unwrap();
        state
            .update(vault, target.clone(), desired.clone())
            .unwrap();
        assert_eq!(parent.metadata().unwrap().modified().unwrap(), UNIX_EPOCH);
        assert_eq!(
            original.metadata().unwrap().ino(),
            open(&state).metadata().unwrap().ino()
        );
        assert!(state.record(&target).external_change());
        assert_eq!(fs::read(manual).unwrap(), b"manual");

        fs::rename(occupied, root.join("aside")).unwrap();
        assert_eq!(state.observe_reserved(vault, target.path()).unwrap(), retry);
        let published = root.join(target.path());
        state.update(vault, target, desired).unwrap();
        assert_eq!(fs::read(published).unwrap(), b"approved");
        assert!(state.conflicts().next().is_none());
    }

    #[cfg(unix)]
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
        assert!(ability_path(&root, ".hidden").is_err());
        assert!(ability_path(&root, ".notarium-stage-audit").is_err());
        assert!(ability_path(&root, ".NOTARIUM-STAGE-audit").is_err());
        assert!(ability_path(&root, ".notarium-\u{017f}tage-audit").is_err());
        assert!(ability_path(&[".git".into(), ".abilities".into()], "test").is_err());
        assert!(ability_path(&["project".into(), "visible".into()], "test").is_err());
        assert_eq!(
            ability_path(&[".project-abilities".into()], "test").unwrap(),
            Path::new(".project-abilities/test.md")
        );
        assert_eq!(
            ability_path(
                &["project".into(), "sub".into(), ".abilities".into()],
                "test"
            )
            .unwrap(),
            Path::new("project/sub/.abilities/test.md")
        );
        assert!(ability_path(&["project".into(), ".project-abilities".into()], "test").is_err());
        assert!(
            ability_path(
                &["project".into(), ".hidden".into(), ".abilities".into()],
                "test"
            )
            .is_err()
        );
    }

    #[cfg(unix)]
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

    #[cfg(target_os = "linux")]
    #[test]
    fn skill_rename_can_change_both_project_and_file_spelling() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([1; 16]);
        let mut old = None;
        for path in [
            "project/.abilities/audit.md",
            "Project/.abilities/audit.md",
            "Project/.abilities/Audit.md",
        ] {
            let path = PathBuf::from(path);
            state
                .update_ability(
                    vault,
                    &note,
                    Some((
                        path.clone(),
                        RevisionId::from_bytes([2; 16]),
                        b"canonical".to_vec(),
                    )),
                )
                .unwrap();
            assert!(state.conflicts().next().is_none());
            assert_eq!(vault.read(&path, 100).unwrap().unwrap().bytes, b"canonical");
            if let Some(previous) = old.replace(path) {
                assert!(vault.read(&previous, 100).unwrap().is_none());
            }
            state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
            state.recover(vault).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn skill_rename_tracks_an_editor_file_arriving_after_alias_withdrawal() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([1; 16]);
        let desired = |path: &str| {
            Some((
                PathBuf::from(path),
                RevisionId::from_bytes([2; 16]),
                b"canonical".to_vec(),
            ))
        };
        let old = ".abilities/audit.md";
        let new = ".abilities/Audit.md";
        let absolute = vault.path_for_watcher().join(new);
        state.update_ability(vault, &note, desired(old)).unwrap();
        assert_eq!(
            fs::read(vault.path_for_watcher().join(old)).unwrap(),
            b"canonical"
        );
        if !absolute.is_file() {
            return; // A case-sensitive volume can publish before withdrawing the old spelling.
        }

        state
            .update_ability_after_withdrawal(vault, &note, desired(new), || {
                assert!(!absolute.exists());
                fs::write(&absolute, b"editor")
            })
            .unwrap();
        assert_eq!(fs::read(&absolute).unwrap(), b"editor");
        assert!(
            state
                .record(&Target::Ability(note.clone(), new.into()))
                .external_change()
        );
        fs::remove_file(&absolute).unwrap();
        let (_, retry) = state.observe_reserved(vault, Path::new(new)).unwrap();
        assert_eq!(retry, BTreeSet::from([note.clone()]));
        state.update_ability(vault, &note, desired(new)).unwrap();
        assert_eq!(fs::read(absolute).unwrap(), b"canonical");
    }

    #[cfg(unix)]
    #[test]
    fn record_removal_retries_after_the_journal_file_was_unlinked() {
        let (_directory, roots, binding) = fixture();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Ability(NoteId::from_bytes([1; 16]), ".abilities/audit.md".into());
        let mut record = state.record(&target);
        let _ = record.flag_external_change();
        state.save(record.clone()).unwrap();

        state.state_dir.remove_file(target.name()).unwrap();
        record.conflict = None;
        state.save(record).unwrap();
        assert!(!state.records.contains_key(&target));
        assert!(state.targets_under(target.path()).next().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unbinding_preserves_an_unlocated_skill_withdrawal() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Ability(NoteId::from_bytes([1; 16]), ".abilities/test.md".into());
        state
            .update(
                vault,
                target.clone(),
                Some((
                    Version::Ability(RevisionId::from_bytes([2; 16])),
                    b"approved".to_vec(),
                )),
            )
            .unwrap();
        let path = target.path();
        let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
        let mut record = state.record(&target);
        let stamp = record.current.as_ref().unwrap().stamp.clone();
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: None,
        });
        state.save(record).unwrap();
        vault.withdraw(path, &slot, &stamp).unwrap();
        let root = vault.path_for_watcher();
        fs::rename(root.join(".abilities"), root.join("moved")).unwrap();
        for _ in 0..2 {
            state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
            state.recover(vault).unwrap();
            state.retain_abilities(vault, &[]).unwrap();
            assert!(state.conflicts().any(|issue| issue.path == slot
                && issue.kind == ReservedConflictKind::RetainedCapture
                && issue.preserved_path.is_none()));
        }
        fs::rename(root.join("moved"), root.join(".abilities")).unwrap();
        state.recover(vault).unwrap();
        assert!(
            state
                .conflicts()
                .any(|issue| issue.preserved_path == Some(root.join(&slot)))
        );
        assert_eq!(fs::read(root.join(&slot)).unwrap(), b"approved");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recovery_tracks_an_applied_skill_replacement_with_an_unlocated_capture() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([1; 16]);
        let target = Target::Ability(note.clone(), ".abilities/test.md".into());
        let path = target.path();
        state
            .update_ability(
                vault,
                &note,
                Some((
                    path.to_owned(),
                    RevisionId::from_bytes([2; 16]),
                    b"old".to_vec(),
                )),
            )
            .unwrap();

        let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
        let mut record = state.record(&target);
        let old = record.current.as_ref().unwrap().stamp.clone();
        let next = Published {
            version: Version::Ability(RevisionId::from_bytes([3; 16])),
            stamp: vault.stage(path, &slot, b"next").unwrap(),
        };
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(next.clone()),
        });
        state.save(record).unwrap();
        assert!(matches!(
            vault
                .publish(path, &slot, Some(&old), &next.stamp, PublishMode::Regular)
                .unwrap(),
            Publication::Applied { .. }
        ));
        let root = vault.path_for_watcher();
        let moved = root.join("moved");
        fs::rename(root.join(&slot), &moved).unwrap();
        drop(state);

        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.recover(vault).unwrap();
        assert_eq!(state.record(&target).current, Some(next));
        let witness = ReservedConflict {
            path: slot,
            kind: ReservedConflictKind::RetainedCapture,
            preserved_path: None,
        };
        assert!(state.conflicts().any(|issue| issue == &witness));

        state.withdraw_ability(vault, &note).unwrap();
        assert!(vault.entry_kind_exact(path).unwrap().is_none());
        let state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        assert!(state.conflicts().any(|issue| issue == &witness));
        assert!(
            !state
                .conflicts()
                .any(|issue| issue.kind == ReservedConflictKind::ExternalChange)
        );
        assert_eq!(fs::read(moved).unwrap(), b"old");
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn first_update_after_interrupted_replacement_publishes_the_new_revision() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([1; 16]);
        let path = PathBuf::from(".abilities/repair.md");
        let target = Target::Ability(note.clone(), path.clone());
        let first = Version::Ability(RevisionId::from_bytes([2; 16]));
        let next = Version::Ability(RevisionId::from_bytes([3; 16]));
        state
            .update(vault, target.clone(), Some((first, b"first".to_vec())))
            .unwrap();
        let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
        let stamp = vault.stage(&path, &slot, b"next").unwrap();
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(Published {
                version: next.clone(),
                stamp,
            }),
        });
        state.save(record).unwrap();
        drop(state);
        let root = vault.path_for_watcher();
        fs::rename(root.join(&path), root.join("moved-skill.md")).unwrap();

        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.recover(vault).unwrap();
        state
            .update(vault, target, Some((next, b"next".to_vec())))
            .unwrap();
        assert_eq!(fs::read(root.join(path)).unwrap(), b"next");
        assert_eq!(fs::read(root.join(slot)).unwrap(), b"next");
        assert_eq!(fs::read(root.join("moved-skill.md")).unwrap(), b"first");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restored_access_to_a_pending_slot_retries_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Schema;
        let path = target.path();
        let version = Version::Schema(digest(b"next"));
        state
            .update(
                vault,
                target.clone(),
                Some((Version::Schema(digest(b"first")), b"first".to_vec())),
            )
            .unwrap();
        let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
        let stamp = vault.stage(path, &slot, b"next").unwrap();
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(Published {
                version: version.clone(),
                stamp,
            }),
        });
        state.save(record).unwrap();
        assert!(state.tracks_subtree(&slot));
        drop(state);
        let root = vault.path_for_watcher();
        fs::set_permissions(root.join(&slot), fs::Permissions::from_mode(0o000)).unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.recover(vault).unwrap();
        assert!(state.record(&target).external_change());
        fs::set_permissions(root.join(&slot), fs::Permissions::from_mode(0o600)).unwrap();
        let (schema, abilities) = state.observe_reserved(vault, &slot).unwrap();
        assert!(schema && abilities.is_empty());
        state
            .update(vault, target, Some((version, b"next".to_vec())))
            .unwrap();
        assert_eq!(fs::read(root.join(FIELDS_SCHEMA_PATH)).unwrap(), b"next");
        assert!(!state.tracks_subtree(&slot));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn restored_skill_witness_allows_respelling_after_interrupted_replacement() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([1; 16]);
        let old = PathBuf::from(".abilities/repair.md");
        let new = PathBuf::from(".abilities/Repair.md");
        let target = Target::Ability(note.clone(), old.clone());
        let next = RevisionId::from_bytes([3; 16]);
        state
            .update(
                vault,
                target.clone(),
                Some((
                    Version::Ability(RevisionId::from_bytes([2; 16])),
                    b"first".to_vec(),
                )),
            )
            .unwrap();
        let slot = VaultDir::operation_slot(&old, &random_digest().unwrap().to_hex()).unwrap();
        let stamp = vault.stage(&old, &slot, b"next").unwrap();
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(Published {
                version: Version::Ability(next.clone()),
                stamp,
            }),
        });
        state.save(record).unwrap();
        drop(state);
        let root = vault.path_for_watcher();
        fs::write(root.join(&slot), b"editor").unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.recover(vault).unwrap();
        assert_eq!(
            state.record(&target).conflict.unwrap().kind,
            ReservedConflictKind::PublicationUncertain
        );
        state
            .update_ability(vault, &note, Some((new.clone(), next, b"next".to_vec())))
            .unwrap();
        assert!(!root.join(old).exists());
        assert_eq!(fs::read(root.join(new)).unwrap(), b"next");
        assert_eq!(fs::read(root.join(slot)).unwrap(), b"editor");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_skill_captures_outgrow_one_record_and_reopen_independently() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let path = ability_path(
            &[
                "p".repeat(252),
                "q".repeat(252),
                "r".repeat(252),
                "s".repeat(252),
                ".abilities".into(),
            ],
            "audit",
        )
        .unwrap();
        let absolute = vault.path_for_watcher().join(&path);
        let note = NoteId::from_bytes([1; 16]);
        let desired = |version| {
            Some((
                path.clone(),
                RevisionId::from_bytes([version; 16]),
                vec![version],
            ))
        };
        state.update_ability(vault, &note, desired(1)).unwrap();
        for version in 2..=131 {
            let editor = fs::OpenOptions::new().write(true).open(&absolute).unwrap();
            state
                .update_ability(vault, &note, desired(version))
                .unwrap();
            drop(editor);
        }
        let locations = state.conflicts().cloned().collect::<Vec<_>>();
        assert_eq!(locations.len(), 130);
        assert!(serde_json::to_vec(&locations).unwrap().len() as u64 > MAX_RECORD_BYTES);
        drop(state);
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.recover(vault).unwrap();
        assert_eq!(state.conflicts().cloned().collect::<Vec<_>>(), locations);
        state.update_ability(vault, &note, desired(132)).unwrap();
        assert_eq!(fs::read(absolute).unwrap(), [132]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recovery_locates_private_material_after_directory_access_returns() {
        use std::os::unix::fs::PermissionsExt;
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let path = Path::new(FIELDS_SCHEMA_PATH);
        vault.create_dir_all(path.parent().unwrap()).unwrap();
        let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
        let displaced = vault.stage(path, &slot, b"private").unwrap();
        let recovery = roots.data_root().root().join("vault-recovery");
        let private = recovery.join(slot.file_name().unwrap());
        let retained = retire(vault, &slot, &displaced, false, || {
            fs::set_permissions(&recovery, fs::Permissions::from_mode(0o400))
        });
        fs::set_permissions(&recovery, fs::Permissions::from_mode(0o700)).unwrap();
        if !private.exists() {
            // A privileged process can still unlink under mode 0400.
            assert!(retained.unwrap().retained.is_empty());
            return;
        }
        for location in retained.unwrap().retained {
            state
                .archive_slot(
                    slot.clone(),
                    ReservedConflictKind::RetainedCapture,
                    location,
                )
                .unwrap();
        }
        drop(state);
        fs::write(vault.path_for_watcher().join(&slot), b"unrelated").unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.recover(vault).unwrap();
        assert_eq!(
            state.conflicts().next().unwrap().preserved_path.as_ref(),
            Some(&private)
        );
        assert_eq!(fs::read(private).unwrap(), b"private");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recovery_checks_shared_and_private_locations_of_the_same_slot() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let path = Path::new(FIELDS_SCHEMA_PATH);
        vault.create_dir_all(path.parent().unwrap()).unwrap();
        let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
        let shared = vault.path_for_watcher().join(&slot);
        let displaced = vault.stage(path, &slot, b"private").unwrap();
        let mut record = state.record(&Target::Schema);
        record.pending = Some(Pending::Cleanup {
            slot: slot.clone(),
            displaced: displaced.clone(),
            disposing: false,
        });
        state.save(record).unwrap();

        // Simulate a crash after relocation, with a second file at the
        // shared name when replay starts.
        let editor = fs::OpenOptions::new().write(true).open(&shared).unwrap();
        let CaptureCleanup::Retained { path: private, .. } =
            vault.clean_capture(&slot, &displaced, || Ok(())).unwrap()
        else {
            panic!("expected a retained capture");
        };
        drop(editor);
        fs::write(&shared, b"shared").unwrap();
        state.recover(vault).unwrap();
        assert_eq!(state.conflicts().count(), 2);
        assert!(
            state
                .conflicts()
                .any(|issue| issue.preserved_path.as_ref() == Some(&shared))
        );
        drop(state);

        let moved = shared.with_file_name("moved");
        fs::rename(&shared, &moved).unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.recover(vault).unwrap();
        assert_eq!(state.conflicts().count(), 2);
        assert!(
            state
                .conflicts()
                .any(|issue| issue.path == slot && issue.preserved_path.is_none())
        );
        assert!(
            state
                .conflicts()
                .any(|issue| issue.preserved_path.as_ref() == Some(&private))
        );
        assert_eq!(fs::read(&private).unwrap(), b"private");
        assert_eq!(fs::read(&moved).unwrap(), b"shared");
        fs::rename(moved, &shared).unwrap();
        state.observe_reserved(vault, &slot).unwrap();
        assert!(
            state
                .conflicts()
                .any(|issue| issue.preserved_path.as_ref() == Some(&shared))
        );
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

    #[cfg(unix)]
    #[test]
    fn releasing_a_name_claimed_after_staging_retries_the_schema_or_skill() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([1; 16]);
        let retries = [
            (Target::Schema, Version::Schema(digest(b"approved"))),
            (
                Target::Ability(note.clone(), ".abilities/audit.md".into()),
                Version::Ability(RevisionId::from_bytes([2; 16])),
            ),
        ]
        .map(|(target, version)| {
            let path = target.path();
            let absolute = vault.path_for_watcher().join(path);
            vault.create_dir_all(path.parent().unwrap()).unwrap();
            let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
            let stamp = vault.stage(path, &slot, b"approved").unwrap();
            let mut record = state.record(&target);
            record.pending = Some(Pending::Ready {
                slot: slot.clone(),
                next: Some(Published { version, stamp }),
            });
            state.save(record.clone()).unwrap();

            fs::write(&absolute, b"manual").unwrap();
            state
                .recover_record(vault, record, Some(PublishMode::Regular))
                .unwrap();
            assert_eq!(fs::read(&absolute).unwrap(), b"manual");
            assert!(state.record(&target).external_change());
            assert!(state.record(&target).pending.is_none());
            assert_eq!(vault.entry_kind(&slot).unwrap(), None);
            assert!(state.slots.is_empty());
            fs::remove_file(absolute).unwrap();
            state.observe_reserved(vault, path).unwrap()
        });
        let expected = [(true, BTreeSet::new()), (false, BTreeSet::from([note]))];
        assert_eq!(retries, expected);
    }

    #[cfg(unix)]
    #[test]
    fn first_publication_with_foreign_slot_still_confirms_ownership_and_archives_slot() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([19; 16]);
        let target = Target::Ability(note.clone(), ".abilities/first-slot.md".into());
        let path = target.path().to_owned();
        vault.create_dir_all(path.parent().unwrap()).unwrap();
        let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
        let stamp = vault.stage(&path, &slot, b"published skill").unwrap();
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(Published {
                version: Version::Ability(RevisionId::from_bytes([20; 16])),
                stamp,
            }),
        });
        state.save(record).unwrap();

        // Simulate crash right after rename_no_replace succeeded, followed by a
        // foreign file appearing at the old stage slot name before recovery.
        let abs_target = vault.path_for_watcher().join(&path);
        let abs_slot = vault.path_for_watcher().join(&slot);
        fs::rename(&abs_slot, &abs_target).unwrap();
        fs::write(&abs_slot, b"foreign slot data").unwrap();

        let mut reopened = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        reopened.recover(vault).unwrap();
        assert!(
            reopened
                .conflicts()
                .any(|issue| issue.path == slot
                    && issue.kind == ReservedConflictKind::DisplacedChange),
            "foreign file in stage slot must be archived as DisplacedChange"
        );
        assert!(
            !reopened.conflicts().any(|issue| issue.path == path),
            "confirmed first publication must not flag conflict on target path"
        );
        // Subsequent withdrawal must recognize ownership and delete the skill
        // cleanly without reporting ExternalChange.
        reopened.withdraw_ability(vault, &note).unwrap();
        assert!(!abs_target.exists(), "withdrawn skill must be removed");
        assert!(
            !reopened.conflicts().any(|issue| issue.path == path),
            "clean withdrawal must not report ExternalChange"
        );
        assert_eq!(fs::read(&abs_slot).unwrap(), b"foreign slot data");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn withdrawing_unpublished_ability_clears_external_change_even_when_parent_is_inaccessible() {
        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([21; 16]);
        let target = Target::Ability(note.clone(), ".abilities/blocked-skill.md".into());
        let path = target.path().to_owned();
        let abilities_dir = vault.path_for_watcher().join(".abilities");
        fs::create_dir_all(&abilities_dir).unwrap();
        fs::write(vault.path_for_watcher().join(&path), b"manual skill").unwrap();

        state
            .update(
                vault,
                target,
                Some((
                    Version::Ability(RevisionId::from_bytes([22; 16])),
                    b"canonical skill".to_vec(),
                )),
            )
            .unwrap();
        assert!(
            state
                .conflicts()
                .any(|issue| issue.path == path
                    && issue.kind == ReservedConflictKind::ExternalChange)
        );

        let guard = ModeGuard::new(&abilities_dir, 0o000);
        let withdrawn = state.withdraw_ability(vault, &note);
        drop(guard);
        withdrawn.unwrap();
        assert!(
            !state.conflicts().any(|issue| issue.path == path),
            "withdrawing an unpublished Ability must clear stale ExternalChange without probing parent"
        );
    }

    #[cfg(unix)]
    #[test]
    fn withdrawing_unpublished_ability_clears_publication_uncertain_and_keeps_slot() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([23; 16]);
        let target = Target::Ability(note.clone(), ".abilities/raced-skill.md".into());
        let path = target.path().to_owned();
        let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
        let desired = b"canonical skill".to_vec();
        vault.prepare_parent(&path, PublishMode::Regular).unwrap();
        let staged = vault.stage(&path, &slot, &desired).unwrap();
        fs::write(vault.path_for_watcher().join(&path), b"manual skill").unwrap();

        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(Published {
                version: Version::Ability(RevisionId::from_bytes([24; 16])),
                stamp: staged,
            }),
        });
        state.save(record).unwrap();
        state.recover(vault).unwrap();
        assert!(
            state.conflicts().any(|issue| issue.path == path
                && issue.kind == ReservedConflictKind::PublicationUncertain),
            "raced first publish must record PublicationUncertain"
        );
        assert!(
            state
                .conflicts()
                .any(|issue| issue.path == slot
                    && issue.kind == ReservedConflictKind::DisplacedChange),
            "raced first publish must archive the displaced stage slot"
        );

        state.withdraw_ability(vault, &note).unwrap();
        assert!(
            !state.conflicts().any(|issue| issue.path == path),
            "withdrawing unpublished Ability must clear PublicationUncertain"
        );
        assert!(
            state
                .conflicts()
                .any(|issue| issue.path == slot
                    && issue.kind == ReservedConflictKind::DisplacedChange),
            "independent slot archive must remain after unbinding"
        );
    }

    #[cfg(unix)]
    #[test]
    fn archive_uncertain_on_unpublished_ability_missing_slot_retains_capture() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([25; 16]);
        let target = Target::Ability(note.clone(), ".abilities/first-publish-raced.md".into());
        let path = target.path().to_owned();
        let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
        let desired = b"canonical skill".to_vec();
        vault.prepare_parent(&path, PublishMode::Regular).unwrap();
        let staged = vault.stage(&path, &slot, &desired).unwrap();
        // Simulate a displaced manual file at the live path while the staged
        // shared slot is already absent during crash recovery (`current == None`).
        fs::remove_file(vault.path_for_watcher().join(&slot)).unwrap();
        fs::write(vault.path_for_watcher().join(&path), b"manual skill").unwrap();

        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(Published {
                version: Version::Ability(RevisionId::from_bytes([26; 16])),
                stamp: staged,
            }),
        });
        state.save(record).unwrap();
        state.recover(vault).unwrap();
        assert!(
            state.conflicts().any(|issue| issue.path == path
                && issue.kind == ReservedConflictKind::PublicationUncertain),
            "raced unpublished Ability must record PublicationUncertain"
        );
        assert!(
            state
                .conflicts()
                .any(|issue| issue.path == slot
                    && issue.kind == ReservedConflictKind::RetainedCapture),
            "missing slot on raced unpublished Ability must archive RetainedCapture"
        );

        state.withdraw_ability(vault, &note).unwrap();
        assert!(
            !state.conflicts().any(|issue| issue.path == path),
            "withdrawing unpublished Ability clears PublicationUncertain"
        );
        assert!(
            state
                .conflicts()
                .any(|issue| issue.path == slot
                    && issue.kind == ReservedConflictKind::RetainedCapture),
            "RetainedCapture slot evidence must survive unbinding"
        );
    }

    #[cfg(unix)]
    #[test]
    fn new_skill_revision_can_publish_after_a_manual_edit_moves_away() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let path = Path::new(".abilities/audit.md");
        let absolute = vault.path_for_watcher().join(path);
        let note = NoteId::from_bytes([32; 16]);
        let desired = |version| {
            Some((
                path.to_owned(),
                RevisionId::from_bytes([version; 16]),
                vec![version],
            ))
        };
        state.update_ability(vault, &note, desired(1)).unwrap();
        fs::write(&absolute, b"manual").unwrap();
        state.observe_reserved(vault, path).unwrap();
        state.update_ability(vault, &note, desired(2)).unwrap();
        let saved = absolute.with_extension("saved");
        fs::rename(&absolute, &saved).unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        assert!(
            state
                .observe_reserved(vault, path)
                .unwrap()
                .1
                .contains(&note)
        );
        state.update_ability(vault, &note, desired(1)).unwrap();
        assert!(!absolute.exists());
        state.update_ability(vault, &note, desired(2)).unwrap();
        assert_eq!(fs::read(&absolute).unwrap(), [2]);
        assert_eq!(fs::read(saved).unwrap(), b"manual");
        assert!(state.conflicts().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn offline_skill_revision_uses_the_vacated_path_on_first_sync() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let path = Path::new(".abilities/audit.md");
        let absolute = vault.path_for_watcher().join(path);
        let note = NoteId::from_bytes([32; 16]);
        let desired = |version| {
            Some((
                path.to_owned(),
                RevisionId::from_bytes([version; 16]),
                vec![version],
            ))
        };
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.update_ability(vault, &note, desired(1)).unwrap();
        drop(state);
        fs::write(&absolute, b"manual").unwrap();
        let saved = absolute.with_extension("saved");
        fs::rename(&absolute, &saved).unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.update_ability(vault, &note, desired(2)).unwrap();
        assert!(state.conflicts().next().is_none());
        assert_eq!(fs::read(&absolute).unwrap(), [2]);
        assert_eq!(fs::read(saved).unwrap(), b"manual");
    }

    #[cfg(unix)]
    #[test]
    fn blocked_skill_rename_still_checks_the_old_publication_for_drift() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let note = NoteId::from_bytes([35; 16]);
        let old = Path::new("alpha/.abilities/audit.md");
        let new = Path::new("beta/.abilities/audit.md");
        let desired =
            |path: &Path| Some((path.to_owned(), RevisionId::from_bytes([36; 16]), vec![1]));
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.update_ability(vault, &note, desired(old)).unwrap();
        drop(state);
        let file = vault.path_for_watcher().join(old);
        fs::write(&file, b"manual").unwrap();
        fs::write(vault.path_for_watcher().join("beta"), b"blocked").unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state.update_ability(vault, &note, desired(new)).unwrap();
        for path in [old, new] {
            assert!(
                state.conflicts().any(|issue| issue.path == path
                    && issue.kind == ReservedConflictKind::ExternalChange),
                "{path:?}"
            );
        }
        assert_eq!(fs::read(file).unwrap(), b"manual");
    }

    #[cfg(unix)]
    #[test]
    fn blocked_skill_rename_releases_its_unpublished_old_path() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([33; 16]);
        for parent in ["alpha", "beta"] {
            fs::write(vault.path_for_watcher().join(parent), "manual").unwrap();
            let path = Path::new(parent).join(".abilities/audit.md");
            state
                .update_ability(
                    vault,
                    &note,
                    Some((path.clone(), RevisionId::from_bytes([34; 16]), vec![1])),
                )
                .unwrap();
            let reopened = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
            assert_eq!(
                reopened
                    .conflicts()
                    .map(|issue| issue.path.clone())
                    .collect::<Vec<_>>(),
                [path]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn schema_path_stays_indexed_with_existing_skills_and_case_varied_dir() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let skill = Target::Ability(NoteId::from_bytes([25; 16]), ".abilities/one.md".into());
        state
            .update(
                vault,
                skill,
                Some((
                    Version::Ability(RevisionId::from_bytes([26; 16])),
                    b"skill".to_vec(),
                )),
            )
            .unwrap();

        assert!(state.tracks_subtree(Path::new(".NOTARIUM")));
        let schema_abs = vault.path_for_watcher().join(Target::Schema.path());
        fs::create_dir_all(schema_abs.parent().unwrap()).unwrap();
        fs::write(&schema_abs, b"manual: true\n").unwrap();

        // Root notification must still inspect unpublished schema even when
        // another Ability already lives in the path index.
        state.observe_reserved(vault, Path::new("")).unwrap();
        assert!(state.conflicts().any(|issue| {
            issue.path == Target::Schema.path()
                && issue.kind == ReservedConflictKind::ExternalChange
        }));

        // Fresh state with no schema journal record must also react to a
        // case-varied `.NOTARIUM` directory notification.
        let mut fresh = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let mut record = fresh.record(&Target::Schema);
        record.conflict = None;
        fresh.save(record).unwrap();
        fresh
            .observe_reserved(vault, Path::new(".NOTARIUM"))
            .unwrap();
        assert!(fresh.conflicts().any(|issue| {
            issue.path == Target::Schema.path()
                && issue.kind == ReservedConflictKind::ExternalChange
        }));
    }

    #[cfg(target_os = "linux")]
    fn deep_fixture(target_vault_len: usize) -> (tempfile::TempDir, ValidatedRoots, VaultBinding) {
        let directory = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(directory.path()).unwrap();
        let mut vault_path = root.join("vault");
        while vault_path.as_os_str().as_encoded_bytes().len() < target_vault_len {
            let remaining = target_vault_len - vault_path.as_os_str().as_encoded_bytes().len();
            let seg_len = remaining.saturating_sub(1).clamp(1, 200);
            vault_path.push("d".repeat(seg_len));
        }
        fs::create_dir_all(&vault_path).unwrap();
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

    #[cfg(unix)]
    #[tokio::test]
    async fn sync_ability_withdraws_a_skill_renamed_to_an_internal_stage_slug() {
        use notarium_canonical::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
        use notarium_core::{
            auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
            classes::DocClass,
            ids::{
                CommandKey, FolderId, GrantId, InstallationId, LeaseEpoch, PrincipalId, RequestId,
            },
            ports::{
                CallBudget, CreateNoteAt, Mutation, NoteDestination, NoteWritePort, Preconditions,
                RenameNote,
            },
            receipt::CommandIdentity,
        };
        use std::time::Duration;

        for bad_slug in [
            ".notarium-stage-audit",
            ".NOTARIUM-STAGE-audit",
            ".notarium-\u{017f}tage-audit",
        ] {
            let (_directory, roots, binding) = fixture();
            let vault = roots.vault().unwrap();
            let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
            let config = CanonicalConfig::local_default(
                InstallationId::from_bytes([1; 16]),
                roots.data_root().clone(),
            );
            let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
            let scope = &binding.scope;
            let actor = PrincipalId::from_bytes([1; 16]);
            let epoch = LeaseEpoch::new(1).unwrap();
            store
                .create_space(CreateSpaceSpec {
                    space_id: scope.space_id.clone(),
                    incarnation: scope.incarnation,
                    root_folder_id: FolderId::from_bytes([1; 16]),
                    kind: SpaceKind::Personal,
                    slug: "fixture".into(),
                    owner: actor.clone(),
                    active_epoch: epoch,
                    initial_last_seq: SpaceSeq::ZERO,
                    created_at: None,
                })
                .await
                .unwrap();
            let auth = VerifiedHuman::attest(
                actor.clone(),
                GrantId::from_bytes([1; 16]),
                BTreeMap::from([(
                    scope.space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                )]),
                true,
            )
            .with_human_management(true);
            let ctx = SpaceContext::new(
                EngineAuthContext::for_human(auth),
                scope.clone(),
                CallBudget {
                    request: RequestId::from_bytes([1; 16]),
                    cancellation: Default::default(),
                    remaining: Duration::from_secs(15),
                },
            )
            .unwrap();
            let identity = |tag| CommandIdentity {
                scope: scope.clone(),
                actor: actor.clone(),
                key: CommandKey::from_bytes([tag; 16]),
                hash: ContentDigest::from_bytes([tag; 32]),
            };
            let note = NoteId::from_bytes([1; 16]);
            let carrier = "---\nclass: skill\nkind: skill\nname: audit\n---\n# Audit\n";
            store
                .create_note_at(
                    ctx.clone(),
                    Mutation {
                        identity: identity(1),
                        preconditions: Preconditions::default(),
                        input: CreateNoteAt {
                            note: note.clone(),
                            destination: NoteDestination::EnsureSuffix {
                                base: None,
                                suffix: ".abilities".into(),
                            },
                            slug: "audit".into(),
                            class: DocClass::Skill,
                            carrier: carrier.into(),
                            folder_page: false,
                        },
                    },
                )
                .await
                .unwrap();
            state
                .sync_ability(vault, &store, &ctx, &note)
                .await
                .unwrap();
            let old_path = vault.path_for_watcher().join(".abilities/audit.md");
            assert_eq!(fs::read_to_string(&old_path).unwrap(), carrier);

            store
                .rename_note(
                    ctx.clone(),
                    Mutation {
                        identity: identity(2),
                        preconditions: Preconditions::default(),
                        input: RenameNote {
                            plan: None,
                            note: note.clone(),
                            slug: bad_slug.into(),
                            title: None,
                        },
                    },
                )
                .await
                .unwrap();
            state
                .sync_ability(vault, &store, &ctx, &note)
                .await
                .unwrap();

            let expected_conflict = ReservedConflict {
                path: format!(".abilities/{bad_slug}.md").into(),
                kind: ReservedConflictKind::InvalidPath,
                preserved_path: None,
            };
            let bad_path = vault.path_for_watcher().join(&expected_conflict.path);
            assert!(!old_path.exists(), "{bad_slug}");
            assert!(!bad_path.exists(), "{bad_slug}");
            assert_eq!(state.conflicts().collect::<Vec<_>>(), [&expected_conflict]);
            assert!(state.records.is_empty());
            assert_eq!(state.state_dir.entries().unwrap().count(), 0);

            // Re-syncing must not create staging records or journal churn.
            state
                .sync_ability(vault, &store, &ctx, &note)
                .await
                .unwrap();
            assert!(state.records.is_empty());
            assert_eq!(state.state_dir.entries().unwrap().count(), 0);
            runtime.shutdown().await.unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn update_record_validates_publication_path_before_preparing_parent_or_staging() {
        let (_directory, roots, binding) = deep_fixture(4010);
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();

        let schema_check = vault.validate_publication_path(Path::new(FIELDS_SCHEMA_PATH));
        assert!(schema_check.is_err());
        state
            .update(
                vault,
                Target::Schema,
                Some((
                    Version::Schema(digest(b"version: 1\n")),
                    b"version: 1\n".to_vec(),
                )),
            )
            .unwrap();
        let schema_record = state.record(&Target::Schema);
        assert!(schema_record.external_change());
        assert!(schema_record.pending.is_none());
        assert!(schema_record.current.is_none());
        assert!(vault.entry_kind(Path::new(".notarium")).unwrap().is_none());

        let ability = Target::Ability(NoteId::from_bytes([7; 16]), ".abilities/audit.md".into());
        assert!(vault.validate_publication_path(ability.path()).is_err());
        state
            .update(
                vault,
                ability.clone(),
                Some((
                    Version::Ability(RevisionId::from_bytes([8; 16])),
                    b"skill".to_vec(),
                )),
            )
            .unwrap();
        let ability_record = state.record(&ability);
        assert!(ability_record.external_change());
        assert!(ability_record.pending.is_none());
        assert!(ability_record.current.is_none());
        assert!(vault.entry_kind(Path::new(".abilities")).unwrap().is_none());
        assert!(vault.list(Path::new("")).unwrap().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sync_ability_withdraws_skill_when_renamed_path_exceeds_publication_limit() {
        use notarium_canonical::{
            CanonicalConfig, CanonicalRuntime, CreateFolderSpec, CreateSpaceSpec,
        };
        use notarium_core::{
            auth::{EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
            classes::DocClass,
            ids::{
                CommandKey, FolderId, GrantId, InstallationId, LeaseEpoch, PrincipalId, RequestId,
            },
            ports::{
                CallBudget, CreateNoteAt, Mutation, NoteDestination, NoteWritePort, Preconditions,
                RenameProject,
            },
            receipt::CommandIdentity,
        };
        use std::time::Duration;

        let (_directory, roots, binding) = deep_fixture(3960);
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let config = CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            roots.data_root().clone(),
        );
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let scope = &binding.scope;
        let actor = PrincipalId::from_bytes([1; 16]);
        let epoch = LeaseEpoch::new(1).unwrap();
        store
            .create_space(CreateSpaceSpec {
                space_id: scope.space_id.clone(),
                incarnation: scope.incarnation,
                root_folder_id: FolderId::from_bytes([1; 16]),
                kind: SpaceKind::Personal,
                slug: "fixture".into(),
                owner: actor.clone(),
                active_epoch: epoch,
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let project = FolderId::from_bytes([2; 16]);
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: epoch,
                folder_id: project.clone(),
                parent: None,
                slug: "a".into(),
                display_name: "A".into(),
                is_project: true,
                project_slug: Some("a".into()),
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let auth = VerifiedHuman::attest(
            actor.clone(),
            GrantId::from_bytes([1; 16]),
            BTreeMap::from([(
                scope.space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            )]),
            true,
        )
        .with_human_management(true);
        let ctx = SpaceContext::new(
            EngineAuthContext::for_human(auth),
            scope.clone(),
            CallBudget {
                request: RequestId::from_bytes([1; 16]),
                cancellation: Default::default(),
                remaining: Duration::from_secs(15),
            },
        )
        .unwrap();
        let identity = |tag| CommandIdentity {
            scope: scope.clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes([tag; 16]),
            hash: ContentDigest::from_bytes([tag; 32]),
        };
        let note = NoteId::from_bytes([1; 16]);
        let carrier = "---\nclass: skill\nkind: skill\nname: audit\n---\n# Audit\n";
        store
            .create_note_at(
                ctx.clone(),
                Mutation {
                    identity: identity(1),
                    preconditions: Preconditions::default(),
                    input: CreateNoteAt {
                        note: note.clone(),
                        destination: NoteDestination::EnsureSuffix {
                            base: Some(project.clone()),
                            suffix: ".abilities".into(),
                        },
                        slug: "audit".into(),
                        class: DocClass::Skill,
                        carrier: carrier.into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        state
            .sync_ability(vault, &store, &ctx, &note)
            .await
            .unwrap();
        let old_path = Path::new("a/.abilities/audit.md");
        assert_eq!(
            vault.read(old_path, 1024).unwrap().unwrap().bytes,
            carrier.as_bytes()
        );

        let long_project = "p".repeat(150);
        let long_path = PathBuf::from(&long_project).join(".abilities/audit.md");
        assert!(ability_path(&[long_project.clone(), ".abilities".into()], "audit").is_ok());
        assert!(vault.validate_publication_path(&long_path).is_err());

        store
            .rename_project(
                ctx.clone(),
                Mutation {
                    identity: identity(2),
                    preconditions: Preconditions::default(),
                    input: RenameProject {
                        folder: project,
                        project_slug: Some(long_project.clone()),
                        display_name: None,
                    },
                },
            )
            .await
            .unwrap();
        state
            .sync_ability(vault, &store, &ctx, &note)
            .await
            .unwrap();

        assert_eq!(vault.entry_kind(old_path).unwrap(), None);
        assert_eq!(vault.entry_kind(Path::new(&long_project)).unwrap(), None);
        assert_eq!(
            state.conflicts().collect::<Vec<_>>(),
            [&ReservedConflict {
                path: long_path,
                kind: ReservedConflictKind::InvalidPath,
                preserved_path: None,
            }]
        );
        assert!(state.records.is_empty());
        assert_eq!(state.state_dir.entries().unwrap().count(), 0);
        runtime.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn slot_tracking_and_location_normalize_case_and_unicode_without_prefix_bleed() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();

        let slot = |path: &str, id: &str| VaultDir::operation_slot(Path::new(path), id).unwrap();
        let project_slot = slot("project/.abilities/audit.md", "1111111111111111");
        let cafe_slot = slot("Caf\u{00e9}/.abilities/audit.md", "2222222222222222");
        let sibling_slot = slot("project2/.abilities/audit.md", "3333333333333333");
        let nfd_slot = slot(
            "Re\u{0301}sume\u{0301}/.abilities/audit.md",
            "4444444444444444",
        );

        // Only `project2` is tracked initially: `project` / `Project` must not match it.
        state
            .archive_slot(
                sibling_slot.clone(),
                ReservedConflictKind::RetainedCapture,
                SlotLocation::Shared(None),
            )
            .unwrap();
        assert!(state.tracks_subtree(Path::new("project2")));
        assert!(state.tracks_subtree(Path::new("Project2")));
        assert!(!state.tracks_subtree(Path::new("project")));
        assert!(!state.tracks_subtree(Path::new("Project")));

        for slot in [&project_slot, &cafe_slot, &nfd_slot] {
            state
                .archive_slot(
                    slot.clone(),
                    ReservedConflictKind::RetainedCapture,
                    SlotLocation::Shared(None),
                )
                .unwrap();
        }
        for slot in [&project_slot, &cafe_slot, &sibling_slot] {
            let abs = root.join(slot);
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            fs::write(&abs, b"captured").unwrap();
        }

        // Verify in-memory tracking before reopen and durable loading after reopen.
        let mut reopened = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        for current in [&state, &reopened] {
            assert!(current.tracks_subtree(Path::new("Project")));
            assert!(current.tracks_subtree(Path::new("PROJECT/.Abilities")));
            assert!(current.tracks_subtree(Path::new("Cafe\u{0301}")));
            assert!(current.tracks_subtree(Path::new("CAFE\u{0301}/.Abilities")));
            assert!(current.tracks_subtree(Path::new("R\u{00e9}sum\u{00e9}")));
            assert!(current.tracks_subtree(Path::new("r\u{00e9}sum\u{00e9}")));
            assert!(!current.tracks_subtree(Path::new("proj")));
            assert!(!current.tracks_subtree(Path::new("project3")));
        }

        let preserved = |materials: &ReservedMaterials, slot: &Path| {
            materials
                .conflicts()
                .find(|issue| issue.path == slot)
                .unwrap()
                .preserved_path
                .clone()
        };
        assert_eq!(preserved(&reopened, &project_slot), None);
        assert_eq!(preserved(&reopened, &cafe_slot), None);
        assert_eq!(preserved(&reopened, &sibling_slot), None);

        reopened.locate_slots(vault, Path::new("Project")).unwrap();
        assert_eq!(
            preserved(&reopened, &project_slot),
            Some(root.join(&project_slot))
        );
        assert_eq!(preserved(&reopened, &sibling_slot), None);
        assert_eq!(preserved(&reopened, &cafe_slot), None);

        reopened
            .locate_slots(vault, Path::new("Cafe\u{0301}"))
            .unwrap();
        assert_eq!(
            preserved(&reopened, &cafe_slot),
            Some(root.join(&cafe_slot))
        );
        assert_eq!(preserved(&reopened, &sibling_slot), None);

        reopened.locate_slots(vault, Path::new("PROJECT2")).unwrap();
        assert_eq!(
            preserved(&reopened, &sibling_slot),
            Some(root.join(&sibling_slot))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn update_record_validates_publication_path_before_withdrawing() {
        let (_directory, roots, binding) = deep_fixture(4010);
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();

        let cases = [
            (Target::Schema, Version::Schema(digest(b"approved"))),
            (
                Target::Ability(NoteId::from_bytes([9; 16]), ".abilities/audit.md".into()),
                Version::Ability(RevisionId::from_bytes([10; 16])),
            ),
        ];
        for (target, version) in cases {
            let path = target.path().to_owned();
            vault.create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(vault.path_for_watcher().join(&path), b"approved").unwrap();
            let stamp = vault.read(&path, 64).unwrap().unwrap().stamp;
            let mut record = state.record(&target);
            record.current = Some(Published { version, stamp });
            state.save(record).unwrap();
            assert!(vault.validate_publication_path(&path).is_err());

            state.update(vault, target.clone(), None).unwrap();

            let record = state.record(&target);
            assert!(record.external_change());
            assert!(record.pending.is_none());
            assert!(record.current.is_some());
            assert_eq!(vault.read(&path, 64).unwrap().unwrap().bytes, b"approved");
            let names: Vec<_> = vault
                .list(path.parent().unwrap())
                .unwrap()
                .into_iter()
                .map(|entry| entry.name)
                .collect();
            assert_eq!(names, [path.file_name().unwrap().to_os_string()]);
            assert!(state.slots.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn live_withdrawal_raced_by_external_edit_or_delete_does_not_archive_a_phantom_slot() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();

        // Concurrent edit before the live withdrawal precondition check.
        let edit_target = Target::Ability(
            NoteId::from_bytes([41; 16]),
            ".abilities/withdraw-edit.md".into(),
        );
        let edit_path = edit_target.path().to_owned();
        let edit_abs = root.join(&edit_path);
        state
            .update(
                vault,
                edit_target.clone(),
                Some((
                    Version::Ability(RevisionId::from_bytes([41; 16])),
                    b"approved".to_vec(),
                )),
            )
            .unwrap();
        let slot =
            VaultDir::operation_slot(&edit_path, &random_digest().unwrap().to_hex()).unwrap();
        let mut record = state.record(&edit_target);
        record.pending = Some(Pending::Ready { slot, next: None });
        state.save(record.clone()).unwrap();
        fs::write(&edit_abs, b"manual edit").unwrap();
        state
            .recover_record(vault, record, Some(PublishMode::Regular))
            .unwrap();
        assert!(state.slots.is_empty());
        assert!(state.record(&edit_target).external_change());
        assert!(state.record(&edit_target).pending.is_none());
        assert!(state.record(&edit_target).current.is_some());
        assert_eq!(fs::read(&edit_abs).unwrap(), b"manual edit");
        fs::write(&edit_abs, b"approved").unwrap();
        state.update(vault, edit_target.clone(), None).unwrap();
        assert!(!edit_abs.exists());
        assert!(state.conflicts().next().is_none());
        assert!(state.slots.is_empty());
        assert!(!state.records.contains_key(&edit_target));

        // Concurrent delete before the live withdrawal precondition check.
        let delete_target = Target::Ability(
            NoteId::from_bytes([42; 16]),
            ".abilities/withdraw-delete.md".into(),
        );
        let delete_path = delete_target.path().to_owned();
        let delete_abs = root.join(&delete_path);
        state
            .update(
                vault,
                delete_target.clone(),
                Some((
                    Version::Ability(RevisionId::from_bytes([42; 16])),
                    b"approved".to_vec(),
                )),
            )
            .unwrap();
        let slot =
            VaultDir::operation_slot(&delete_path, &random_digest().unwrap().to_hex()).unwrap();
        let mut record = state.record(&delete_target);
        record.pending = Some(Pending::Ready { slot, next: None });
        state.save(record.clone()).unwrap();
        fs::remove_file(&delete_abs).unwrap();
        state
            .recover_record(vault, record, Some(PublishMode::Regular))
            .unwrap();
        assert!(state.slots.is_empty());
        assert!(state.conflicts().next().is_none());
        assert!(state.record(&delete_target).current.is_none());
        assert!(state.record(&delete_target).pending.is_none());
        assert!(!state.records.contains_key(&delete_target));

        // Concurrent edit after the precondition check (hits Withdrawal::Conflict).
        let raced_edit = Target::Ability(
            NoteId::from_bytes([43; 16]),
            ".abilities/withdraw-raced-edit.md".into(),
        );
        let raced_edit_path = raced_edit.path().to_owned();
        let raced_edit_abs = root.join(&raced_edit_path);
        state
            .update(
                vault,
                raced_edit.clone(),
                Some((
                    Version::Ability(RevisionId::from_bytes([43; 16])),
                    b"approved".to_vec(),
                )),
            )
            .unwrap();
        let slot =
            VaultDir::operation_slot(&raced_edit_path, &random_digest().unwrap().to_hex()).unwrap();
        let mut record = state.record(&raced_edit);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: None,
        });
        state.save(record.clone()).unwrap();
        state
            .publish_ready_with(
                vault,
                &mut record,
                &slot,
                None,
                Some(PublishMode::Regular),
                |v, p, s, exp, des, m| {
                    fs::write(&raced_edit_abs, b"raced")?;
                    publish(v, p, s, exp, des, m)
                },
            )
            .unwrap();
        assert!(state.slots.is_empty());
        assert!(record.external_change());
        assert!(record.pending.is_none());
        assert!(record.current.is_some());
        assert_eq!(fs::read(&raced_edit_abs).unwrap(), b"raced");
        fs::write(&raced_edit_abs, b"approved").unwrap();
        state.update(vault, raced_edit, None).unwrap();
        assert!(!raced_edit_abs.exists());
        assert!(state.conflicts().next().is_none());
        assert!(state.slots.is_empty());

        // Concurrent delete after the precondition check (hits Withdrawal::Missing).
        let raced_delete = Target::Ability(
            NoteId::from_bytes([44; 16]),
            ".abilities/withdraw-raced-delete.md".into(),
        );
        let raced_delete_path = raced_delete.path().to_owned();
        let raced_delete_abs = root.join(&raced_delete_path);
        state
            .update(
                vault,
                raced_delete.clone(),
                Some((
                    Version::Ability(RevisionId::from_bytes([44; 16])),
                    b"approved".to_vec(),
                )),
            )
            .unwrap();
        let slot = VaultDir::operation_slot(&raced_delete_path, &random_digest().unwrap().to_hex())
            .unwrap();
        let mut record = state.record(&raced_delete);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: None,
        });
        state.save(record.clone()).unwrap();
        state
            .publish_ready_with(
                vault,
                &mut record,
                &slot,
                None,
                Some(PublishMode::Regular),
                |v, p, s, exp, des, m| {
                    fs::remove_file(&raced_delete_abs)?;
                    publish(v, p, s, exp, des, m)
                },
            )
            .unwrap();
        assert!(state.slots.is_empty());
        assert!(record.conflict.is_none());
        assert!(record.current.is_none());
        assert!(record.pending.is_none());
        assert!(!state.records.contains_key(&raced_delete));
    }

    #[cfg(unix)]
    #[test]
    fn live_publication_raced_after_before_check_retires_untouched_stage_without_slot_archive() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Schema;
        let path = target.path();
        let abs = vault.path_for_watcher().join(path);
        vault.create_dir_all(path.parent().unwrap()).unwrap();
        let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
        let stamp = vault.stage(path, &slot, b"approved").unwrap();
        let published = Published {
            version: Version::Schema(digest(b"approved")),
            stamp,
        };
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(published.clone()),
        });
        state.save(record.clone()).unwrap();

        state
            .publish_ready_with(
                vault,
                &mut record,
                &slot,
                Some(published),
                Some(PublishMode::Regular),
                |v, p, s, exp, des, m| {
                    fs::write(&abs, b"raced")?;
                    publish(v, p, s, exp, des, m)
                },
            )
            .unwrap();
        assert!(matches!(record.pending, Some(Pending::Cleanup { .. })));
        assert!(record.external_change());

        state.recover_record(vault, record, None).unwrap();
        assert!(state.record(&target).external_change());
        assert!(state.record(&target).pending.is_none());
        assert_eq!(vault.entry_kind(&slot).unwrap(), None);
        assert!(state.slots.is_empty());
        assert_eq!(fs::read(&abs).unwrap(), b"raced");
    }

    #[cfg(unix)]
    #[test]
    fn publish_unsupported_error_suppresses_self_slot_event_and_reuses_stage_when_target_vacates() {
        use std::os::unix::fs::MetadataExt;

        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Schema;
        let path = target.path();
        let abs = vault.path_for_watcher().join(path);
        state
            .update(
                vault,
                target.clone(),
                Some((Version::Schema(digest(b"first")), b"first".to_vec())),
            )
            .unwrap();

        let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
        let stamp = vault.stage(path, &slot, b"second").unwrap();
        let second_digest = digest(b"second");
        let next = Published {
            version: Version::Schema(second_digest),
            stamp,
        };
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(next.clone()),
        });
        state.save(record.clone()).unwrap();

        let err = state
            .publish_ready_with(
                vault,
                &mut record,
                &slot,
                Some(next),
                Some(PublishMode::Regular),
                |_, _, _, _, _, _| {
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "simulated unsupported exchange",
                    ))
                },
            )
            .unwrap_err();
        state.flag_path_error(&target, err).unwrap();
        state.blocked_schema = Some(Some(second_digest));

        let name = target.name();
        let journal_ino = |state: &ReservedMaterials| {
            state
                .state_dir
                .open(&name)
                .unwrap()
                .into_std()
                .metadata()
                .unwrap()
                .ino()
        };
        let ino_before = journal_ino(&state);

        // Our own staged slot watcher event must not trigger a retry loop.
        for _ in 0..3 {
            assert_eq!(
                state.observe_reserved(vault, &slot).unwrap(),
                (false, BTreeSet::new())
            );
            assert_eq!(state.blocked_schema, Some(Some(second_digest)));
            assert_eq!(journal_ino(&state), ino_before);
            assert!(state.slots.is_empty());
            assert!(matches!(
                &state.record(&target).pending,
                Some(Pending::Ready { slot: existing, .. }) if existing == &slot
            ));
        }

        // Removing the live target wakes observation and reuses the intact stage.
        fs::remove_file(&abs).unwrap();
        assert_eq!(
            state.observe_reserved(vault, path).unwrap(),
            (true, BTreeSet::new())
        );
        state
            .update(
                vault,
                target,
                Some((Version::Schema(second_digest), b"second".to_vec())),
            )
            .unwrap();
        assert_eq!(fs::read(&abs).unwrap(), b"second");
        assert_eq!(vault.entry_kind(&slot).unwrap(), None);
        assert!(state.conflicts().next().is_none());
        assert!(state.slots.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn publish_alias_error_after_staging_reuses_existing_slot_without_journal_or_stage_churn() {
        use std::os::unix::fs::MetadataExt;

        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([48; 16]);
        let target = Target::Ability(note.clone(), ".abilities/audit.md".into());
        let path = target.path().to_owned();
        let version = Version::Ability(RevisionId::from_bytes([49; 16]));
        let desired = Some((version.clone(), b"approved".to_vec()));

        vault.create_dir_all(path.parent().unwrap()).unwrap();
        let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
        let stamp = vault.stage(&path, &slot, b"approved").unwrap();
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(Published { version, stamp }),
        });
        state.save(record).unwrap();

        let alias = root.join(".abilities/Audit.md");
        fs::write(&alias, b"manual").unwrap();
        state
            .update(vault, target.clone(), desired.clone())
            .unwrap();
        assert!(state.record(&target).external_change());
        assert!(matches!(
            &state.record(&target).pending,
            Some(Pending::Ready { slot: existing, .. }) if existing == &slot
        ));

        // Self-event for the staged slot does not trigger a retry storm.
        assert_eq!(
            state.observe_reserved(vault, &slot).unwrap(),
            (false, BTreeSet::new())
        );

        let name = target.name();
        let journal_ino = |state: &ReservedMaterials| {
            state
                .state_dir
                .open(&name)
                .unwrap()
                .into_std()
                .metadata()
                .unwrap()
                .ino()
        };
        let ino_before = journal_ino(&state);
        let dir_names = || {
            let mut entries: Vec<_> = vault
                .list(Path::new(".abilities"))
                .unwrap()
                .into_iter()
                .map(|entry| entry.name)
                .collect();
            entries.sort();
            entries
        };
        let entries_before = dir_names();

        // Repeated retries reuse the exact staged slot with zero journal or disk churn.
        for _ in 0..3 {
            state
                .update(vault, target.clone(), desired.clone())
                .unwrap();
            assert_eq!(journal_ino(&state), ino_before);
            assert_eq!(dir_names(), entries_before);
            assert!(state.slots.is_empty());
            assert!(matches!(
                &state.record(&target).pending,
                Some(Pending::Ready { slot: existing, .. }) if existing == &slot
            ));
        }

        // Removing the alias lets the reused slot publish cleanly.
        fs::remove_file(&alias).unwrap();
        assert_eq!(
            state.observe_reserved(vault, &path).unwrap(),
            (false, BTreeSet::from([note]))
        );
        state.update(vault, target, desired).unwrap();
        assert_eq!(fs::read(root.join(&path)).unwrap(), b"approved");
        assert_eq!(vault.entry_kind(&slot).unwrap(), None);
        assert!(state.conflicts().next().is_none());
        assert!(state.slots.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn polling_a_read_only_parent_directory_causes_no_journal_churn_and_recovers_on_chmod() {
        use std::os::unix::fs::MetadataExt;

        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([51; 16]);
        let cases = [
            (
                Target::Schema,
                (true, BTreeSet::new()),
                Version::Schema(digest(b"first")),
                Version::Schema(digest(b"second")),
            ),
            (
                Target::Ability(note.clone(), ".abilities/audit.md".into()),
                (false, BTreeSet::from([note])),
                Version::Ability(RevisionId::from_bytes([52; 16])),
                Version::Ability(RevisionId::from_bytes([53; 16])),
            ),
        ];

        for (target, expected_retry, first_version, second_version) in cases {
            let path = target.path().to_owned();
            let parent_rel = path.parent().unwrap();
            let parent_abs = root.join(parent_rel);
            let target_abs = root.join(&path);
            let name = target.name();
            vault.create_dir_all(parent_rel).unwrap();

            let journal_ino = |state: &ReservedMaterials| {
                state
                    .state_dir
                    .open(&name)
                    .unwrap()
                    .into_std()
                    .metadata()
                    .unwrap()
                    .ino()
            };
            let has_stage = || {
                vault
                    .list(parent_rel)
                    .unwrap()
                    .into_iter()
                    .any(|entry| is_internal_name(&entry.name))
            };

            let phases = [
                (
                    Some((first_version, b"first".to_vec())),
                    Some(b"first".as_slice()),
                ),
                (
                    Some((second_version, b"second".to_vec())),
                    Some(b"second".as_slice()),
                ),
                (None, None),
            ];
            for (desired, expected_bytes) in phases {
                let guard = ModeGuard::new(&parent_abs, 0o555);
                state
                    .update(vault, target.clone(), desired.clone())
                    .unwrap();
                assert!(state.record(&target).external_change());
                assert!(state.record(&target).pending.is_none());
                assert!(state.slots.is_empty());
                assert!(!has_stage());
                let ino_before = journal_ino(&state);

                for _ in 0..3 {
                    assert_eq!(
                        state.observe_reserved(vault, &path).unwrap(),
                        expected_retry
                    );
                    state
                        .update(vault, target.clone(), desired.clone())
                        .unwrap();
                    assert_eq!(journal_ino(&state), ino_before);
                    assert!(state.record(&target).external_change());
                    assert!(state.record(&target).pending.is_none());
                    assert!(state.slots.is_empty());
                    assert!(!has_stage());
                }

                drop(guard);
                assert_eq!(
                    state.observe_reserved(vault, &path).unwrap(),
                    expected_retry
                );
                state.update(vault, target.clone(), desired).unwrap();
                assert!(state.conflicts().next().is_none());
                assert!(state.slots.is_empty());
                assert!(!has_stage());
                match expected_bytes {
                    Some(bytes) => assert_eq!(fs::read(&target_abs).unwrap(), bytes),
                    None => assert!(!target_abs.exists()),
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn live_withdrawal_captured_conflict_with_vanished_slot_archives_retained_capture() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Ability(
            NoteId::from_bytes([60; 16]),
            ".abilities/withdraw-captured.md".into(),
        );
        let path = target.path().to_owned();
        let abs_target = root.join(&path);
        state
            .update(
                vault,
                target.clone(),
                Some((
                    Version::Ability(RevisionId::from_bytes([60; 16])),
                    b"approved".to_vec(),
                )),
            )
            .unwrap();
        let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
        let abs_slot = root.join(&slot);
        let moved_slot = root.join("moved-capture.md");
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: None,
        });
        state.save(record.clone()).unwrap();

        state
            .publish_ready_with(
                vault,
                &mut record,
                &slot,
                None,
                Some(PublishMode::Regular),
                |v, p, s, exp, des, _| {
                    assert!(des.is_none());
                    let outcome = v.withdraw_with_hook(p, s, exp.unwrap(), || {
                        fs::write(&abs_target, b"raced").unwrap();
                    })?;
                    assert!(matches!(outcome, Withdrawal::CapturedConflict));
                    fs::rename(&abs_slot, &moved_slot)?;
                    Ok(map_withdrawal(outcome))
                },
            )
            .unwrap();

        assert_eq!(
            state.record(&target).conflict,
            Some(ReservedConflict {
                path,
                kind: ReservedConflictKind::PublicationUncertain,
                preserved_path: None,
            })
        );
        assert!(state.record(&target).pending.is_none());
        assert!(state.conflicts().any(|issue| {
            issue.path == slot
                && issue.kind == ReservedConflictKind::RetainedCapture
                && issue.preserved_path.is_none()
        }));
        assert_eq!(fs::read(moved_slot).unwrap(), b"raced");
    }

    #[cfg(unix)]
    #[test]
    fn git_busy_with_concurrent_target_change_propagates_error_and_recovers_cleanly() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let git_lock = root.join(crate::paths::GIT_LOCK);
        fs::create_dir_all(git_lock.parent().unwrap()).unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();

        // Live withdrawal raced by Git lock plus concurrent edit or delete.
        for (tag, remove_target) in [(61u8, false), (62u8, true)] {
            let target = Target::Ability(
                NoteId::from_bytes([tag; 16]),
                format!(".abilities/git-withdraw-{tag}.md").into(),
            );
            let path = target.path().to_owned();
            let abs_target = root.join(&path);
            state
                .update(
                    vault,
                    target.clone(),
                    Some((
                        Version::Ability(RevisionId::from_bytes([tag; 16])),
                        b"approved".to_vec(),
                    )),
                )
                .unwrap();
            let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
            let mut record = state.record(&target);
            record.pending = Some(Pending::Ready {
                slot: slot.clone(),
                next: None,
            });
            state.save(record.clone()).unwrap();

            let err = state
                .publish_ready_with(
                    vault,
                    &mut record,
                    &slot,
                    None,
                    Some(PublishMode::Regular),
                    |v, p, s, exp, des, m| {
                        fs::write(&git_lock, b"")?;
                        let err = publish(v, p, s, exp, des, m).unwrap_err();
                        if remove_target {
                            fs::remove_file(&abs_target)?;
                        } else {
                            fs::write(&abs_target, b"git-checkout")?;
                        }
                        Err(err)
                    },
                )
                .unwrap_err();
            assert!(matches!(err, MaterialError::Io(ref io_err) if is_git_busy(io_err)));
            assert!(state.slots.is_empty());
            assert!(state.record(&target).pending.is_none());
            assert!(state.record(&target).conflict.is_none());

            fs::remove_file(&git_lock).unwrap();
            state.recover(vault).unwrap();
            assert!(state.slots.is_empty());
            if remove_target {
                state.update(vault, target.clone(), None).unwrap();
                assert!(!state.records.contains_key(&target));
            } else {
                assert_eq!(fs::read(&abs_target).unwrap(), b"git-checkout");
                state.update(vault, target.clone(), None).unwrap();
                assert!(state.record(&target).external_change());
                assert!(state.slots.is_empty());
            }
        }

        // Live publication raced by Git lock plus concurrent edit or delete.
        for (tag, remove_target) in [(63u8, false), (64u8, true)] {
            let target = Target::Ability(
                NoteId::from_bytes([tag; 16]),
                format!(".abilities/git-publish-{tag}.md").into(),
            );
            let path = target.path().to_owned();
            let abs_target = root.join(&path);
            state
                .update(
                    vault,
                    target.clone(),
                    Some((
                        Version::Ability(RevisionId::from_bytes([tag; 16])),
                        b"first".to_vec(),
                    )),
                )
                .unwrap();
            let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
            let stamp = vault.stage(&path, &slot, b"second").unwrap();
            let next = Published {
                version: Version::Ability(RevisionId::from_bytes([tag + 10; 16])),
                stamp,
            };
            let mut record = state.record(&target);
            record.pending = Some(Pending::Ready {
                slot: slot.clone(),
                next: Some(next.clone()),
            });
            state.save(record.clone()).unwrap();

            let err = state
                .publish_ready_with(
                    vault,
                    &mut record,
                    &slot,
                    Some(next),
                    Some(PublishMode::Regular),
                    |v, p, s, exp, des, m| {
                        fs::write(&git_lock, b"")?;
                        let err = publish(v, p, s, exp, des, m).unwrap_err();
                        if remove_target {
                            fs::remove_file(&abs_target)?;
                        } else {
                            fs::write(&abs_target, b"git-checkout")?;
                        }
                        Err(err)
                    },
                )
                .unwrap_err();
            assert!(matches!(err, MaterialError::Io(ref io_err) if is_git_busy(io_err)));
            assert!(state.slots.is_empty());
            assert!(matches!(
                state.record(&target).pending,
                Some(Pending::Cleanup {
                    slot: ref pending_slot,
                    disposing: false,
                    ..
                }) if pending_slot == &slot
            ));
            assert!(vault.entry_kind(&slot).unwrap().is_some());
            assert!(state.record(&target).conflict.is_none());

            fs::remove_file(&git_lock).unwrap();
            state.recover(vault).unwrap();
            assert!(state.slots.is_empty());
            assert!(state.record(&target).pending.is_none());
            assert!(vault.entry_kind(&slot).unwrap().is_none());
            assert!(state.record(&target).conflict.is_none());
            if remove_target {
                assert!(!abs_target.exists());
            } else {
                assert_eq!(fs::read(&abs_target).unwrap(), b"git-checkout");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_first_publication_already_exists_with_raced_target_retires_stage() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Ability(
            NoteId::from_bytes([65; 16]),
            ".abilities/alias-race.md".into(),
        );
        let path = target.path().to_owned();
        let abs_target = root.join(&path);
        let abs_alias = root.join(".abilities/Alias-Race.md");
        vault.create_dir_all(path.parent().unwrap()).unwrap();
        let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
        let stamp = vault.stage(&path, &slot, b"approved").unwrap();
        let next = Published {
            version: Version::Ability(RevisionId::from_bytes([65; 16])),
            stamp,
        };
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(next.clone()),
        });
        state.save(record.clone()).unwrap();

        state
            .publish_ready_with(
                vault,
                &mut record,
                &slot,
                Some(next),
                Some(PublishMode::Regular),
                |v, p, s, exp, des, m| {
                    fs::write(&abs_alias, b"alias")?;
                    let err = publish(v, p, s, exp, des, m).unwrap_err();
                    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
                    fs::write(&abs_target, b"raced")?;
                    Err(err)
                },
            )
            .unwrap();

        assert!(matches!(record.pending, Some(Pending::Cleanup { .. })));
        assert!(record.external_change());
        state.recover_record(vault, record, None).unwrap();
        assert!(state.slots.is_empty());
        assert!(state.record(&target).pending.is_none());
        assert!(state.record(&target).external_change());
        assert!(vault.entry_kind(&slot).unwrap().is_none());
        assert_eq!(fs::read(&abs_target).unwrap(), b"raced");
        assert_eq!(fs::read(&abs_alias).unwrap(), b"alias");
    }

    #[cfg(unix)]
    #[test]
    fn recover_and_ability_rename_retire_live_blocked_ready_stage_after_target_change() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();

        // recover() cleanly retires an untouched blocked live stage after target edits.
        let schema = Target::Schema;
        let schema_path = schema.path().to_owned();
        let schema_abs = root.join(&schema_path);
        state
            .update(
                vault,
                schema.clone(),
                Some((Version::Schema(digest(b"first")), b"first".to_vec())),
            )
            .unwrap();
        let schema_slot =
            VaultDir::operation_slot(&schema_path, &random_digest().unwrap().to_hex()).unwrap();
        let schema_stamp = vault.stage(&schema_path, &schema_slot, b"second").unwrap();
        let schema_next = Published {
            version: Version::Schema(digest(b"second")),
            stamp: schema_stamp,
        };
        let mut record = state.record(&schema);
        record.pending = Some(Pending::Ready {
            slot: schema_slot.clone(),
            next: Some(schema_next.clone()),
        });
        state.save(record.clone()).unwrap();
        let err = state
            .publish_ready_with(
                vault,
                &mut record,
                &schema_slot,
                Some(schema_next),
                Some(PublishMode::Regular),
                |_, _, _, _, _, _| {
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "simulated unsupported exchange",
                    ))
                },
            )
            .unwrap_err();
        state.flag_path_error(&schema, err).unwrap();
        assert!(state.ready_path_errors.contains_key(&schema));

        fs::write(&schema_abs, b"manual").unwrap();
        state.recover(vault).unwrap();
        assert!(state.slots.is_empty());
        assert!(vault.entry_kind(&schema_slot).unwrap().is_none());
        assert!(state.record(&schema).pending.is_none());
        assert!(state.record(&schema).external_change());
        assert!(!state.ready_path_errors.contains_key(&schema));
        assert!(!state.path_error_targets.contains(&schema));
        assert_eq!(fs::read(&schema_abs).unwrap(), b"manual");
        // Reverting the manual edit must now clear ExternalChange without restart.
        fs::write(&schema_abs, b"first").unwrap();
        state.observe_reserved(vault, &schema_path).unwrap();
        assert!(state.record(&schema).conflict.is_none());

        // update_ability_after_withdrawal() cleanly retires an untouched blocked live
        // stage on the stale path when the skill is renamed after target edits.
        let note = NoteId::from_bytes([66; 16]);
        let old_path = PathBuf::from("alpha/.abilities/audit.md");
        let new_path = PathBuf::from("beta/.abilities/audit.md");
        let old_target = Target::Ability(note.clone(), old_path.clone());
        let old_abs = root.join(&old_path);
        state
            .update_ability(
                vault,
                &note,
                Some((
                    old_path.clone(),
                    RevisionId::from_bytes([66; 16]),
                    b"first".to_vec(),
                )),
            )
            .unwrap();
        let skill_slot =
            VaultDir::operation_slot(&old_path, &random_digest().unwrap().to_hex()).unwrap();
        let skill_stamp = vault.stage(&old_path, &skill_slot, b"second").unwrap();
        let next_rev = RevisionId::from_bytes([67; 16]);
        let skill_next = Published {
            version: Version::Ability(next_rev.clone()),
            stamp: skill_stamp,
        };
        let mut record = state.record(&old_target);
        record.pending = Some(Pending::Ready {
            slot: skill_slot.clone(),
            next: Some(skill_next.clone()),
        });
        state.save(record.clone()).unwrap();
        let err = state
            .publish_ready_with(
                vault,
                &mut record,
                &skill_slot,
                Some(skill_next),
                Some(PublishMode::Regular),
                |_, _, _, _, _, _| {
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "simulated unsupported exchange",
                    ))
                },
            )
            .unwrap_err();
        state.flag_path_error(&old_target, err).unwrap();
        assert!(state.ready_path_errors.contains_key(&old_target));

        fs::write(&old_abs, b"manual").unwrap();
        state
            .update_ability(
                vault,
                &note,
                Some((new_path.clone(), next_rev, b"second".to_vec())),
            )
            .unwrap();
        assert!(state.slots.is_empty());
        assert!(vault.entry_kind(&skill_slot).unwrap().is_none());
        assert!(state.record(&old_target).pending.is_none());
        assert!(state.record(&old_target).external_change());
        assert!(!state.ready_path_errors.contains_key(&old_target));
        assert_eq!(fs::read(&old_abs).unwrap(), b"manual");
        assert_eq!(fs::read(root.join(&new_path)).unwrap(), b"second");
    }

    #[cfg(unix)]
    #[test]
    fn recover_clearing_conflict_clears_path_error_target_for_later_manual_edit_revert() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Schema;
        let path = target.path().to_owned();
        let abs = root.join(&path);

        state
            .update(
                vault,
                target.clone(),
                Some((Version::Schema(digest(b"first")), b"first".to_vec())),
            )
            .unwrap();
        let first_stamp = state.record(&target).current.unwrap().stamp;
        let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
        let second_stamp = vault.stage(&path, &slot, b"second").unwrap();
        let next = Published {
            version: Version::Schema(digest(b"second")),
            stamp: second_stamp.clone(),
        };
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(next.clone()),
        });
        state.save(record.clone()).unwrap();

        let err = state
            .publish_ready_with(
                vault,
                &mut record,
                &slot,
                Some(next.clone()),
                Some(PublishMode::Regular),
                |_, _, _, _, _, _| {
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "simulated unsupported exchange",
                    ))
                },
            )
            .unwrap_err();
        state.flag_path_error(&target, err).unwrap();
        assert!(state.path_error_targets.contains(&target));

        // Simulate the replacement completing on disk before recovery runs.
        assert!(matches!(
            vault
                .publish(
                    &path,
                    &slot,
                    Some(&first_stamp),
                    &second_stamp,
                    PublishMode::Regular,
                )
                .unwrap(),
            Publication::Applied { .. }
        ));
        state.recover(vault).unwrap();
        assert_eq!(state.record(&target).current, Some(next));
        assert!(state.record(&target).conflict.is_none());
        assert!(state.record(&target).pending.is_none());
        assert!(!state.path_error_targets.contains(&target));
        assert!(!state.ready_path_errors.contains_key(&target));

        // A later manual edit followed by reverting to the canonical content
        // must clear ExternalChange during observe_record.
        fs::write(&abs, b"manual").unwrap();
        state.observe_reserved(vault, &path).unwrap();
        assert!(state.record(&target).external_change());

        fs::write(&abs, b"second").unwrap();
        state.observe_reserved(vault, &path).unwrap();
        assert!(state.record(&target).conflict.is_none());
    }

    #[cfg(target_os = "linux")]
    struct ModeGuard(PathBuf);

    #[cfg(target_os = "linux")]
    impl ModeGuard {
        fn new(path: &Path, mode: u32) -> Self {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            Self(path.to_path_buf())
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for ModeGuard {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chmod_0000_on_old_skill_clears_after_chmod_0700_while_new_path_is_blocked() {
        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([68; 16]);
        let old_path = PathBuf::from("alpha/.abilities/audit.md");
        let new_path = PathBuf::from("beta/.abilities/audit.md");
        let old_target = Target::Ability(note.clone(), old_path.clone());
        let new_target = Target::Ability(note.clone(), new_path.clone());
        let rev = RevisionId::from_bytes([68; 16]);

        state
            .update_ability(
                vault,
                &note,
                Some((old_path.clone(), rev.clone(), b"canonical".to_vec())),
            )
            .unwrap();
        fs::write(root.join("beta"), b"blocked").unwrap();

        let old_dir = root.join("alpha/.abilities");
        let guard = ModeGuard::new(&old_dir, 0o000);
        state
            .update_ability(vault, &note, Some((new_path, rev, b"canonical".to_vec())))
            .unwrap();

        assert!(state.record(&old_target).external_change());
        assert!(!state.path_error_targets.contains(&old_target));
        assert!(state.record(&new_target).external_change());

        drop(guard);
        state.observe_reserved(vault, &old_path).unwrap();
        assert!(state.record(&old_target).conflict.is_none());
        assert!(state.record(&new_target).external_change());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_ability_flagged_path_error_clears_when_new_path_is_blocked() {
        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([69; 16]);
        let old_path = PathBuf::from("alpha/.abilities/audit.md");
        let new_path = PathBuf::from("beta/.abilities/audit.md");
        let old_target = Target::Ability(note.clone(), old_path.clone());
        let new_target = Target::Ability(note.clone(), new_path.clone());
        let rev1 = RevisionId::from_bytes([69; 16]);
        let rev2 = RevisionId::from_bytes([70; 16]);

        state
            .update_ability(vault, &note, Some((old_path.clone(), rev1, b"v1".to_vec())))
            .unwrap();
        let old_dir = root.join("alpha/.abilities");
        // Flag a path error on old_target BEFORE the rename so it enters path_error_targets.
        let guard = ModeGuard::new(&old_dir, 0o555);
        state
            .update_ability(
                vault,
                &note,
                Some((old_path.clone(), rev2.clone(), b"v2".to_vec())),
            )
            .unwrap();
        assert!(state.record(&old_target).external_change());
        assert!(state.path_error_targets.contains(&old_target));

        // Block beta, restore alpha/.abilities to 0700, and rename to beta/.abilities/audit.md.
        fs::write(root.join("beta"), b"blocked").unwrap();
        drop(guard);
        state
            .update_ability(vault, &note, Some((new_path, rev2, b"v2".to_vec())))
            .unwrap();

        assert!(!state.path_error_targets.contains(&old_target));
        assert!(state.record(&old_target).conflict.is_none());
        assert!(state.record(&new_target).external_change());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn polling_read_only_stale_skill_after_successful_rename_does_not_churn_journal() {
        use cap_std::fs::MetadataExt;

        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let note = NoteId::from_bytes([73; 16]);
        let old_path = PathBuf::from("alpha/.abilities/audit.md");
        let new_path = PathBuf::from("beta/.abilities/audit.md");
        let old_target = Target::Ability(note.clone(), old_path.clone());
        let new_target = Target::Ability(note.clone(), new_path.clone());
        let rev1 = RevisionId::from_bytes([73; 16]);
        let rev2 = RevisionId::from_bytes([74; 16]);

        state
            .update_ability(vault, &note, Some((old_path.clone(), rev1, b"v1".to_vec())))
            .unwrap();
        let old_dir = root.join("alpha/.abilities");
        let guard = ModeGuard::new(&old_dir, 0o555);
        state
            .update_ability(
                vault,
                &note,
                Some((new_path.clone(), rev2.clone(), b"v2".to_vec())),
            )
            .unwrap();
        assert!(state.record(&new_target).conflict.is_none());
        assert!(state.record(&old_target).external_change());
        assert!(state.path_error_targets.contains(&old_target));
        let ino_before = state.state_dir.metadata(old_target.name()).unwrap().ino();

        for _ in 0..3 {
            let (_, abilities) = state.observe_reserved(vault, &old_path).unwrap();
            assert!(abilities.contains(&note));
            state
                .update_ability(
                    vault,
                    &note,
                    Some((new_path.clone(), rev2.clone(), b"v2".to_vec())),
                )
                .unwrap();
            assert_eq!(
                state.state_dir.metadata(old_target.name()).unwrap().ino(),
                ino_before,
                "polling a read-only stale ability directory must not rewrite the journal"
            );
        }

        drop(guard);
        state
            .update_ability(vault, &note, Some((new_path, rev2, b"v2".to_vec())))
            .unwrap();
        assert!(!state.records.contains_key(&old_target));
        assert!(!state.path_error_targets.contains(&old_target));
    }

    #[cfg(unix)]
    #[test]
    fn recover_completing_staging_or_cleanup_clears_stale_path_error_targets() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let schema = Target::Schema;
        let schema_path = schema.path().to_owned();
        state
            .update(
                vault,
                schema.clone(),
                Some((Version::Schema(digest(b"first")), b"first".to_vec())),
            )
            .unwrap();
        let slot =
            VaultDir::operation_slot(&schema_path, &random_digest().unwrap().to_hex()).unwrap();
        let mut record = state.record(&schema);
        record.pending = Some(Pending::Staging { slot });
        let _ = record.flag_external_change();
        state.save(record).unwrap();
        state.path_error_targets.insert(schema.clone());

        state.recover(vault).unwrap();
        assert!(state.record(&schema).pending.is_none());
        assert!(!state.path_error_targets.contains(&schema));
        state.observe_reserved(vault, &schema_path).unwrap();
        assert!(state.record(&schema).conflict.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn git_busy_replacement_with_vanished_stage_does_not_archive_phantom_capture() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        fs::create_dir(root.join(".git")).unwrap();
        let git_lock = root.join(".git/index.lock");
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Target::Ability(
            NoteId::from_bytes([71; 16]),
            ".abilities/git-vanished-stage.md".into(),
        );
        let path = target.path().to_owned();
        let abs_target = root.join(&path);
        state
            .update(
                vault,
                target.clone(),
                Some((
                    Version::Ability(RevisionId::from_bytes([71; 16])),
                    b"first".to_vec(),
                )),
            )
            .unwrap();
        let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
        let abs_slot = root.join(&slot);
        let stamp = vault.stage(&path, &slot, b"second").unwrap();
        let next = Published {
            version: Version::Ability(RevisionId::from_bytes([72; 16])),
            stamp,
        };
        let mut record = state.record(&target);
        record.pending = Some(Pending::Ready {
            slot: slot.clone(),
            next: Some(next.clone()),
        });
        state.save(record.clone()).unwrap();

        let err = state
            .publish_ready_with(
                vault,
                &mut record,
                &slot,
                Some(next),
                Some(PublishMode::Regular),
                |v, p, s, exp, des, m| {
                    fs::write(&git_lock, b"")?;
                    let err = publish(v, p, s, exp, des, m).unwrap_err();
                    fs::remove_file(&abs_slot)?;
                    fs::write(&abs_target, b"git-checkout")?;
                    Err(err)
                },
            )
            .unwrap_err();
        assert!(matches!(err, MaterialError::Io(ref io_err) if is_git_busy(io_err)));
        assert!(state.slots.is_empty());
        assert!(state.record(&target).pending.is_none());
        assert!(state.record(&target).conflict.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_archives_displaced_slot_when_target_or_displaced_slot_is_chmod_0000() {
        use std::os::unix::fs::PermissionsExt;

        if rustix::process::geteuid().as_raw() == 0 {
            return;
        }
        // Case 1: target became chmod 0000 while slot holds a displaced user file.
        {
            let (_directory, roots, binding) = fixture();
            let vault = roots.vault().unwrap();
            let root = vault.path_for_watcher();
            let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
            let target = Target::Schema;
            let path = target.path().to_owned();
            state
                .update(
                    vault,
                    target.clone(),
                    Some((Version::Schema(digest(b"first")), b"first".to_vec())),
                )
                .unwrap();
            let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
            let stamp = vault.stage(&path, &slot, b"second").unwrap();
            let mut record = state.record(&target);
            record.pending = Some(Pending::Ready {
                slot: slot.clone(),
                next: Some(Published {
                    version: Version::Schema(digest(b"second")),
                    stamp,
                }),
            });
            state.save(record).unwrap();

            fs::write(root.join(&slot), b"displaced-user-edit").unwrap();
            let abs_target = root.join(&path);
            fs::set_permissions(&abs_target, fs::Permissions::from_mode(0o000)).unwrap();
            let recovered = state.recover(vault);
            let _ = fs::set_permissions(&abs_target, fs::Permissions::from_mode(0o600));
            recovered.unwrap();

            assert!(state.record(&target).pending.is_none());
            assert_eq!(
                state.record(&target).conflict.as_ref().map(|c| c.kind),
                Some(ReservedConflictKind::PublicationUncertain)
            );
            assert!(
                state
                    .slots
                    .values()
                    .any(|s| s.path == slot && s.kind == ReservedConflictKind::DisplacedChange),
                "expected displaced slot to be archived: {:?}",
                state.slots
            );
        }

        // Case 2: target changed and displaced slot itself is chmod 0000.
        {
            let (_directory, roots, binding) = fixture();
            let vault = roots.vault().unwrap();
            let root = vault.path_for_watcher();
            let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
            let target = Target::Schema;
            let path = target.path().to_owned();
            state
                .update(
                    vault,
                    target.clone(),
                    Some((Version::Schema(digest(b"first")), b"first".to_vec())),
                )
                .unwrap();
            let slot = VaultDir::operation_slot(&path, &random_digest().unwrap().to_hex()).unwrap();
            let stamp = vault.stage(&path, &slot, b"second").unwrap();
            let mut record = state.record(&target);
            record.pending = Some(Pending::Ready {
                slot: slot.clone(),
                next: Some(Published {
                    version: Version::Schema(digest(b"second")),
                    stamp,
                }),
            });
            state.save(record).unwrap();

            fs::write(root.join(&path), b"edited-target").unwrap();
            let abs_slot = root.join(&slot);
            fs::write(&abs_slot, b"displaced-0000-edit").unwrap();
            fs::set_permissions(&abs_slot, fs::Permissions::from_mode(0o000)).unwrap();
            let recovered = state.recover(vault);
            let _ = fs::set_permissions(&abs_slot, fs::Permissions::from_mode(0o600));
            recovered.unwrap();

            assert!(state.record(&target).pending.is_none());
            assert_eq!(
                state.record(&target).conflict.as_ref().map(|c| c.kind),
                Some(ReservedConflictKind::PublicationUncertain)
            );
            assert!(
                state
                    .slots
                    .values()
                    .any(|s| s.path == slot && s.kind == ReservedConflictKind::DisplacedChange),
                "expected unreadable displaced slot to be archived: {:?}",
                state.slots
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_disposing_revalidates_on_startup_and_resets_when_unlink_retained() {
        use std::os::unix::fs::DirBuilderExt;

        // 1. Retained unlink on Unix must report reset_disposing so a crash before
        //    archive_slot cannot leave disposing: true on disk.
        {
            let (_directory, roots, _binding) = fixture();
            let vault = roots.vault().unwrap();
            let path = Path::new(FIELDS_SCHEMA_PATH);
            vault.create_dir_all(path.parent().unwrap()).unwrap();
            let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
            let shared = vault.path_for_watcher().join(&slot);
            let displaced = vault.stage(path, &slot, b"held-open").unwrap();
            let _writer = fs::OpenOptions::new().write(true).open(&shared).unwrap();
            let outcome = retire(vault, &slot, &displaced, false, || Ok(())).unwrap();
            assert!(
                outcome.reset_disposing,
                "retained unlink must reset disposing flag on Unix"
            );
            assert!(
                !outcome.retained.is_empty(),
                "held-open slot must be retained"
            );
        }

        // 2. Startup recover() must revalidate disposing: true -> false when a
        //    parked capture still exists in private recovery, archiving it as
        //    RetainedCapture instead of treating it as disposed.
        {
            let (_directory, roots, binding) = fixture();
            let vault = roots.vault().unwrap();
            let path = Path::new(FIELDS_SCHEMA_PATH);
            vault.create_dir_all(path.parent().unwrap()).unwrap();
            let slot = VaultDir::operation_slot(path, &random_digest().unwrap().to_hex()).unwrap();
            let displaced = vault.stage(path, &slot, b"parked-bytes").unwrap();
            let recovery = roots.data_root().root().join("vault-recovery");
            fs::DirBuilder::new().mode(0o700).create(&recovery).unwrap();
            let private = recovery.join(slot.file_name().unwrap());
            fs::rename(vault.path_for_watcher().join(&slot), &private).unwrap();

            let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
            let mut record = state.record(&Target::Schema);
            record.pending = Some(Pending::Cleanup {
                slot: slot.clone(),
                displaced,
                disposing: true,
            });
            state.save(record).unwrap();
            drop(state);

            let mut reopened = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
            reopened.recover(vault).unwrap();
            assert!(
                private.exists(),
                "revalidated parked capture must stay preserved rather than being unlinked under stale disposing=true"
            );
            let archived = reopened
                .conflicts()
                .find(|issue| {
                    issue.path == slot && issue.kind == ReservedConflictKind::RetainedCapture
                })
                .expect("revalidated parked capture must be archived as RetainedCapture");
            assert_eq!(archived.preserved_path.as_deref(), Some(private.as_path()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn locate_slots_tracks_and_clears_displaced_and_incomplete_stage_paths() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let target = Path::new(".abilities/audit.md");
        vault.create_dir_all(target.parent().unwrap()).unwrap();

        let displaced_slot = VaultDir::operation_slot(target, "aaaaaaaaaaaaaaaa").unwrap();
        let incomplete_slot = VaultDir::operation_slot(target, "bbbbbbbbbbbbbbbb").unwrap();
        let displaced_abs = root.join(&displaced_slot);
        let incomplete_abs = root.join(&incomplete_slot);
        fs::write(&displaced_abs, b"displaced").unwrap();
        fs::write(&incomplete_abs, b"incomplete").unwrap();

        state
            .archive_slot(
                displaced_slot.clone(),
                ReservedConflictKind::DisplacedChange,
                SlotLocation::Shared(Some(displaced_abs.clone())),
            )
            .unwrap();
        state
            .archive_slot(
                incomplete_slot.clone(),
                ReservedConflictKind::IncompleteStage,
                SlotLocation::Shared(Some(incomplete_abs.clone())),
            )
            .unwrap();
        drop(state);

        // Reopen + recover locates both live non-RetainedCapture slots.
        let mut reopened = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        reopened.recover(vault).unwrap();
        for (slot, abs, kind) in [
            (
                &displaced_slot,
                &displaced_abs,
                ReservedConflictKind::DisplacedChange,
            ),
            (
                &incomplete_slot,
                &incomplete_abs,
                ReservedConflictKind::IncompleteStage,
            ),
        ] {
            let issue = reopened
                .conflicts()
                .find(|issue| issue.path == *slot && issue.kind == kind)
                .unwrap();
            assert_eq!(issue.preserved_path.as_deref(), Some(abs.as_path()));
        }

        // Removing both files and calling locate_slots clears preserved_path to None.
        fs::remove_file(&displaced_abs).unwrap();
        fs::remove_file(&incomplete_abs).unwrap();
        reopened.conflicts_dirty = false;
        reopened
            .locate_slots(vault, Path::new(".abilities"))
            .unwrap();
        assert!(reopened.conflicts_dirty);
        for (slot, kind) in [
            (&displaced_slot, ReservedConflictKind::DisplacedChange),
            (&incomplete_slot, ReservedConflictKind::IncompleteStage),
        ] {
            let issue = reopened
                .conflicts()
                .find(|issue| issue.path == *slot && issue.kind == kind)
                .unwrap();
            assert_eq!(
                issue.preserved_path, None,
                "{kind:?} preserved_path must clear once removed from disk"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_revalidates_all_disposals_before_git_busy_aborts_earlier_target() {
        use std::os::unix::fs::DirBuilderExt;

        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();

        // Target #1 (Schema, sorts before Ability): Pending::Cleanup so recover_record hits GitBusy.
        let schema_path = Path::new(FIELDS_SCHEMA_PATH);
        vault.create_dir_all(schema_path.parent().unwrap()).unwrap();
        let slot_1 =
            VaultDir::operation_slot(schema_path, &random_digest().unwrap().to_hex()).unwrap();
        let displaced_1 = vault.stage(schema_path, &slot_1, b"schema-old").unwrap();

        // Target #2 (Ability): Pending::Cleanup with disposing=true and a parked private capture.
        let ability_path = Path::new(".abilities/late.md");
        vault
            .create_dir_all(ability_path.parent().unwrap())
            .unwrap();
        let slot_2 =
            VaultDir::operation_slot(ability_path, &random_digest().unwrap().to_hex()).unwrap();
        let displaced_2 = vault.stage(ability_path, &slot_2, b"ability-old").unwrap();
        let recovery = roots.data_root().root().join("vault-recovery");
        fs::DirBuilder::new().mode(0o700).create(&recovery).unwrap();
        let private_2 = recovery.join(slot_2.file_name().unwrap());
        fs::rename(root.join(&slot_2), &private_2).unwrap();

        let ability_target = Target::Ability(NoteId::from_bytes([77; 16]), ability_path.to_owned());
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let mut rec_1 = state.record(&Target::Schema);
        rec_1.pending = Some(Pending::Cleanup {
            slot: slot_1,
            displaced: displaced_1,
            disposing: false,
        });
        state.save(rec_1).unwrap();
        let mut rec_2 = state.record(&ability_target);
        rec_2.pending = Some(Pending::Cleanup {
            slot: slot_2.clone(),
            displaced: displaced_2,
            disposing: true,
        });
        state.save(rec_2).unwrap();
        drop(state);

        // Hold .git/index.lock so target #1 aborts recover() with GitBusy before
        // the recover_record loop can reach target #2.
        let git_dir = root.join(".git");
        fs::create_dir(&git_dir).unwrap();
        let git_lock = git_dir.join("index.lock");
        fs::write(&git_lock, b"").unwrap();

        let mut reopened = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        let err = reopened.recover(vault).unwrap_err();
        assert!(
            matches!(&err, MaterialError::Io(io) if is_git_busy(io)),
            "target #1 must abort recover with GitBusy: {err:?}"
        );
        drop(reopened);

        // Even after target #1 aborted, target #2's disposing=true must ALREADY
        // have been revoked durably up front. Removing private_2 before Git clears
        // must therefore archive RetainedCapture instead of treating it as disposed.
        fs::remove_file(&private_2).unwrap();
        fs::remove_file(&git_lock).unwrap();

        let mut final_state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        final_state.recover(vault).unwrap();
        assert!(
            final_state.conflicts().any(|issue| {
                issue.path == slot_2 && issue.kind == ReservedConflictKind::RetainedCapture
            }),
            "upfront disposal revalidation must prevent silent drop after GitBusy abort: {:?}",
            final_state.conflicts().collect::<Vec<_>>()
        );
    }

    #[test]
    fn interrupted_case_rename_adoption_completes_idempotently_and_preserves_uncertain() {
        let (_directory, roots, binding) = fixture();
        let vault = roots.vault().unwrap();
        let root = vault.path_for_watcher();
        let note = NoteId::from_bytes([88; 16]);
        let revision = RevisionId::from_bytes([89; 16]);
        let bytes = b"---\nname: helper\n---\nBody\n".to_vec();
        let old_path = PathBuf::from("team/.abilities/helper.md");
        let new_path = PathBuf::from("Team/.abilities/helper.md");

        // Publish at new spelling first, then simulate crash between
        // `save(adopted)` and `save(cleared)` by restoring the duplicate stale
        // spelling in the journal with the identical `Published` stamp.
        let mut state = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        state
            .update_ability(
                vault,
                &note,
                Some((new_path.clone(), revision.clone(), bytes.clone())),
            )
            .unwrap();
        let published = state
            .records
            .get(&Target::Ability(note.clone(), new_path.clone()))
            .and_then(|rec| rec.current.clone())
            .expect("published record");

        let mut stale_rec = state.record(&Target::Ability(note.clone(), old_path.clone()));
        stale_rec.current = Some(published);
        state.save(stale_rec).unwrap();
        drop(state);

        let mut reopened = ReservedMaterials::open(roots.private_dir(), &binding).unwrap();
        reopened
            .update_ability(
                vault,
                &note,
                Some((new_path.clone(), revision.clone(), bytes.clone())),
            )
            .unwrap();
        assert!(
            reopened.conflicts().next().is_none(),
            "interrupted adoption must complete idempotently without conflicts: {:?}",
            reopened.conflicts().collect::<Vec<_>>()
        );
        assert!(
            reopened
                .records
                .get(&Target::Ability(note.clone(), old_path.clone()))
                .is_none_or(|rec| rec.current.is_none()),
            "duplicate stale spelling must be cleared on restart"
        );
        assert!(root.join(&new_path).is_file());

        // Second check: `PublicationUncertain` on `desired_target` must NOT be
        // silently overwritten by adoption from a stale case spelling.
        let note2 = NoteId::from_bytes([90; 16]);
        let old2 = PathBuf::from("proj/.abilities/guard.md");
        let new2 = PathBuf::from("Proj/.abilities/guard.md");
        reopened
            .update_ability(
                vault,
                &note2,
                Some((old2.clone(), revision.clone(), bytes.clone())),
            )
            .unwrap();
        fs::rename(root.join("proj"), root.join("Proj")).unwrap();
        let mut desired_uncertain = reopened.record(&Target::Ability(note2.clone(), new2.clone()));
        desired_uncertain.current = None;
        desired_uncertain.pending = None;
        desired_uncertain.flag_publication_uncertain();
        reopened.save(desired_uncertain).unwrap();

        reopened
            .update_ability(vault, &note2, Some((new2.clone(), revision, bytes)))
            .unwrap();
        let rec2 = reopened
            .records
            .get(&Target::Ability(note2.clone(), new2.clone()))
            .expect("desired record with PublicationUncertain");
        assert!(
            rec2.current.is_none(),
            "adoption must not adopt onto a target holding PublicationUncertain"
        );
        assert_eq!(
            rec2.conflict.as_ref().map(|c| c.kind),
            Some(ReservedConflictKind::PublicationUncertain),
            "adoption must never overwrite PublicationUncertain"
        );

        // Third check: live path errors (`update_ability`, `observe_record` with
        // `current = Some(...)`, and `withdraw`) must NEVER downgrade
        // `PublicationUncertain` to `ExternalChange`.
        #[cfg(unix)]
        if rustix::process::geteuid().as_raw() != 0 {
            use std::os::unix::fs::PermissionsExt;
            let guard_target = Target::Ability(note2.clone(), new2.clone());
            // Exercise `observe_record` when `current = Some(...)` and `PublicationUncertain`.
            let stamp = FileStamp {
                identity: crate::filesystem::FileIdentity { volume: 1, file: 1 },
                size: 1,
                mtime_ns: 1,
                digest: digest(b"old"),
            };
            let mut rec_with_current = reopened.record(&guard_target);
            rec_with_current.current = Some(Published {
                version: Version::Ability(RevisionId::from_bytes([88; 16])),
                stamp,
            });
            rec_with_current.pending = None;
            rec_with_current.flag_publication_uncertain();
            reopened.save(rec_with_current).unwrap();

            let proj_dir = root.join("Proj");
            let saved_mode = fs::metadata(&proj_dir).unwrap().permissions().mode();
            fs::set_permissions(&proj_dir, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(
                vault.entry_kind(&new2).is_err(),
                "0o000 directory must deny path traversal for non-root UID"
            );
            let observe_res = reopened.observe_record(vault, &guard_target);
            let update_res = reopened.update_ability(
                vault,
                &note2,
                Some((
                    new2.clone(),
                    RevisionId::from_bytes([89; 16]),
                    b"---\nname: helper\n---\nBody\n".to_vec(),
                )),
            );
            let withdraw_res = reopened.update_ability(vault, &note2, None);
            fs::set_permissions(&proj_dir, fs::Permissions::from_mode(saved_mode)).unwrap();
            observe_res.unwrap();
            update_res.unwrap();
            withdraw_res.unwrap();
            let rec2_after = reopened
                .records
                .get(&guard_target)
                .expect("desired record still present");
            assert_eq!(
                rec2_after.conflict.as_ref().map(|c| c.kind),
                Some(ReservedConflictKind::PublicationUncertain),
                "path_error in observe/update/withdraw must never downgrade PublicationUncertain"
            );
        }
    }
}
