use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

use notarium_canonical::vault::{VaultHandoff, VaultNote, VaultObservation};
use notarium_core::{
    classes::DocClass,
    error::PortError,
    ids::{ContentDigest, FolderId, NoteId, RevisionId},
    ports::{FilenamePin, RoomFenceState},
};

use super::{ConversionPublication, VaultError, Worker};
use crate::{
    carrier::{self, NoteCarrier},
    filesystem::{CaptureCleanup, CapturedFile, FileStamp, path_error, same_file_content},
    journal::{
        Action, ArchivedCapture, CaptureOwner, ConflictReason, ConversionName, DesiredFile,
        DiskConflict, Intent, PublishPurpose,
    },
    paths::{digest, file_identity, file_stamp, note_path, same_file, vault_path, watcher_key},
    publication::{self, Placement, Removal},
};

#[derive(Clone, PartialEq, Eq)]
enum Abandon {
    Done,
    Recovered,
    ConflictRecorded,
    Active(Option<PathBuf>),
}

// Degrade an unvalidatable staging slot during recovery to a local conflict.
fn replay_slot(intent: &Intent) -> Result<Option<PathBuf>, VaultError> {
    match publication::slot(intent) {
        Ok(slot) => Ok(Some(slot)),
        Err(error) if path_error(&error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl Worker<'_> {
    pub(super) async fn confirm_observation(
        &mut self,
        expected: Option<VaultObservation>,
        actual: VaultObservation,
    ) -> Result<(), VaultError> {
        Box::pin(self.confirm_observation_fenced(expected, actual, None)).await
    }

    pub(super) async fn confirm_observation_fenced(
        &mut self,
        expected: Option<VaultObservation>,
        actual: VaultObservation,
        watch_fence: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), VaultError> {
        Box::pin(self.store.put_vault_observation_fenced(
            self.config.context.clone(),
            &self.binding,
            expected.clone(),
            actual.clone(),
            watch_fence,
        ))
        .await?;
        self.clear_move_claims(&actual.note)?;
        if let Some(expected) = expected
            && expected.path.key != actual.path.key
        {
            self.release_binding(&expected.path.key);
        }
        self.known.insert(actual.path.key.clone(), actual);
        Ok(())
    }

    fn unpublished(&mut self, id: &NoteId, path: &Path, reason: ConflictReason) {
        self.names_dirty = true;
        self.unpublished_names.insert(
            id.clone(),
            DiskConflict {
                path: path.to_string_lossy().into_owned(),
                reason,
                preserved_path: None,
            },
        );
    }

    fn staged_note_intent(&self, old: &VaultObservation) -> Option<Intent> {
        self.journal
            .intents_at(Path::new(&old.path.relative))
            .find(|intent| {
                matches!(&intent.action, Action::Publish(action)
                    if action.purpose == PublishPurpose::Note && !action.abandoned
                        && action.desired.note == old.note && action.staged.is_some())
            })
            .cloned()
    }

    // Keep an installed stage until both names of a move can be withdrawn.
    fn note_stage_blocked(
        &mut self,
        note: &NoteId,
        path: &Path,
        installed: impl Fn(&FileStamp) -> bool,
    ) -> Result<bool, VaultError> {
        let Some(retire) = self.journal.intents_at(path).find_map(|intent| {
            if let Action::Publish(action) = &intent.action
                && action.purpose == PublishPurpose::Note
                && !action.abandoned
                && &action.desired.note == note
                && action.staged.as_ref().is_some_and(&installed)
            {
                return Some(&action.retire);
            }
            None
        }) else {
            return Ok(false);
        };
        let retire = retire.as_ref().map(|(path, _)| path.clone());
        if !self.publication_path_allowed(path)? {
            return Ok(true);
        }
        if let Some(source) = retire {
            return Ok(!self.publication_path_allowed(&source)?);
        }
        Ok(false)
    }

    // A save, move or deletion can invalidate the source of a replacement
    // or rename. None denotes a confirmed absence of the old name.
    pub(super) async fn release_changed_source(
        &mut self,
        id: &NoteId,
        source: &Path,
        stamp: Option<&FileStamp>,
    ) -> Result<bool, VaultError> {
        let pending: Vec<_> = self
            .journal
            .intents_for_note(id)
            .filter(|intent| {
                let Action::Publish(action) = &intent.action else {
                    return false;
                };
                action.purpose == PublishPurpose::Note
                    && &action.desired.note == id
                    && ((intent.target == source
                        && action
                            .expected
                            .as_ref()
                            .is_some_and(|old| Some(old) != stamp))
                        || action
                            .retire
                            .as_ref()
                            .is_some_and(|(path, old)| path == source && Some(old) != stamp))
            })
            .cloned()
            .collect();
        if !pending.is_empty()
            && let Some(stamp) = stamp
            && self.note_stage_blocked(id, source, |stage| same_file_content(stage, stamp))?
        {
            return Ok(false);
        }
        for mut intent in pending {
            if !self.release_note_intent(&mut intent).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn release_note_intent(&mut self, intent: &mut Intent) -> Result<bool, VaultError> {
        match self.abandon_intent(intent).await? {
            Abandon::Done | Abandon::Recovered => Ok(true),
            Abandon::ConflictRecorded => Ok(false),
            Abandon::Active(preserved) => {
                self.conflict(
                    &intent.target,
                    ConflictReason::UnresolvedPublication,
                    preserved,
                )?;
                Ok(false)
            }
        }
    }

    pub(super) async fn materialize(&mut self, id: &NoteId) -> Result<(), VaultError> {
        let prior_unpublished = self.unpublished_names.remove(id);
        self.names_dirty |= prior_unpublished.is_some();
        let prior_key = prior_unpublished
            .as_ref()
            .and_then(|issue| vault_path(Path::new(&issue.path)).ok())
            .map(|path| path.key);
        let was_waiting_pub = prior_key.as_ref().is_some_and(|key| {
            self.waiting_for_path
                .get_mut(key)
                .is_some_and(|waiting| waiting.publication.remove(id))
        });
        let result = self.materialize_inner(id).await;
        match (&result, prior_unpublished, prior_key) {
            (Ok(()), Some(_), Some(old_key)) => {
                // Only wake arrivals that were blocked on the former name once
                // this note actually leaves `old_key` (publishes, moves, or deletes).
                let still_at_old_key = self
                    .waiting_for_path
                    .get(&old_key)
                    .is_some_and(|waiting| waiting.publication.contains(id))
                    || self
                        .unpublished_names
                        .get(id)
                        .and_then(|current| vault_path(Path::new(&current.path)).ok())
                        .is_some_and(|current| current.key == old_key);
                if !still_at_old_key && let Some(waiting) = self.waiting_for_path.get_mut(&old_key)
                {
                    self.retry_paths.extend(waiting.arrivals.drain());
                    if waiting.publication.is_empty() && waiting.arrivals.is_empty() {
                        self.waiting_for_path.remove(&old_key);
                    }
                }
            }
            (Err(_), prior_unpublished, prior_key) => {
                if let Some(issue) = prior_unpublished {
                    self.unpublished_names.entry(id.clone()).or_insert(issue);
                }
                if was_waiting_pub && let Some(old_key) = prior_key {
                    self.waiting_for_path
                        .entry(old_key)
                        .or_default()
                        .publication
                        .insert(id.clone());
                }
            }
            _ => {}
        }
        result
    }

    async fn materialize_inner(&mut self, id: &NoteId) -> Result<(), VaultError> {
        self.deferred.remove(id);
        if self.handoffs.conversion_sources.contains_key(id) {
            return Ok(());
        }
        let previous = self
            .store
            .vault_observation_for(&self.config.context, &self.binding, id)
            .await?;
        // An accepted disk edit writes the SQL stamp before we publish.
        // Restore the owner even when no new filesystem write is needed.
        if let Some(old) = &previous
            && self.known.get(&old.path.key) != Some(old)
        {
            self.known.insert(old.path.key.clone(), old.clone());
        }
        let Some(current) = self.store.read_vault_note(&self.config.context, id).await? else {
            self.journal.clear_conversion_name(id)?;
            self.clear_move_claims(id)?;
            if let Some(old) = &previous {
                let path = Path::new(&old.path.relative);
                let vault = self.vault;
                if self.note_stage_blocked(id, path, |stage| {
                    matches!(vault.matches_stamp(path, Some(stage)), Ok(true))
                })? {
                    return Ok(());
                }
                // Trash can precede replay. Use the last confirmation before
                // dropping the binding, even if the destination has vanished.
                if let Some(intent) = self.staged_note_intent(old)
                    && self.recover_observed_installation(&intent, old, None)?
                    && self.journal.intent(intent.id).is_some()
                {
                    return Ok(());
                }
            }
            self.release_former_targets(id, None, None).await?;
            if let Some(previous) = previous {
                self.retire_observation(previous).await?;
            }
            return Ok(());
        };
        let preferred = match note_path(&current.folders, &current.slug) {
            Ok(path) => path,
            Err(_) => {
                let path = current
                    .folders
                    .iter()
                    .collect::<PathBuf>()
                    .join(format!("{}.md", current.slug));
                // This name exists only in canonical state. The seed or
                // the next change of this note recomputes the diagnostic.
                self.release_former_targets(id, None, Some(&current.note.revision))
                    .await?;
                self.unpublished(id, &path, ConflictReason::UnsafePath);
                return Ok(());
            }
        };
        let mut target = match self.journal.conversion_name(id)? {
            // A disk move to the canonical slug changes only the binding.
            // Trust its committed path even when the writer reply was lost.
            Some(name)
                if name.canonical == preferred
                    && previous
                        .as_ref()
                        .is_some_and(|old| Path::new(&old.path.relative) == name.published) =>
            {
                name.published
            }
            Some(_) => {
                self.journal.clear_conversion_name(id)?;
                preferred.clone()
            }
            None => preferred.clone(),
        };
        if let Some(old) = &previous {
            // A room rejected a disk mutation without committing. Retry
            // that observation before deciding whether the file diverged.
            if self.deferred_disk.contains_key(id) {
                self.deferred.insert(id.clone());
                return Ok(());
            }
            let published = Path::new(&old.path.relative);
            // Restore can arrive before an inaccessible folder becomes writable.
            // Only cancel an unapplied withdrawal that belongs to this exact
            // live note and recorded file stamp; never cancel a foreign or
            // conversion withdrawal sharing the path.
            let withdrawal = self
                .journal
                .intents_at(published)
                .find(|intent| {
                    intent.target == published
                        && matches!(
                            &intent.action,
                            Action::Withdraw {
                                expected,
                                owner: CaptureOwner::Note(owner),
                            } if owner == id && same_file(&old.file, expected)
                        )
                })
                .cloned();
            if let Some(intent) = withdrawal {
                self.cancel_unapplied_withdrawal(&intent)?;
            }
            if target != published && self.room_pinned(id).await? {
                target = published.to_owned();
                self.deferred.insert(id.clone());
            }
        } else if let Some(interceptor) = &self.config.live_collaboration {
            match interceptor
                .filename_pin(self.config.context.clone(), id.clone())
                .await?
            {
                FilenamePin::Pinned { note, filename, .. } if note == *id => {
                    let Ok(pinned) = note_path(&current.folders, &filename) else {
                        return self.conflict(&preferred, ConflictReason::UnsafePath, None);
                    };
                    if pinned != target {
                        self.deferred.insert(id.clone());
                        target = pinned;
                    }
                }
                FilenamePin::Unpinned => {}
                _ => return Ok(()),
            }
        }
        // A missing file does not free its SQL name. A rename, Trash or
        // Purge can be visible in the feed before the old binding retires.
        let key = vault_path(&target)?.key;
        let occupied = self.known.get(&key).is_some_and(|old| &old.note != id);
        let reserved = occupied
            || self.handoffs.purge_paths.contains(&key)
            || self
                .handoffs
                .conversion_paths
                .contains(&watcher_key(&target));
        // An unapplied plan for a successor must not hold up the purge
        // that will allow it to publish. Keep uncertain stages for recovery.
        self.release_former_targets(
            id,
            (!reserved).then_some(&target),
            Some(&current.note.revision),
        )
        .await?;
        if reserved || self.blocks_publication(&target, id) {
            self.check_renames |= occupied && previous.is_some();
            self.waiting_for_path
                .entry(key)
                .or_default()
                .publication
                .insert(id.clone());
            if occupied {
                self.unpublished(id, &target, ConflictReason::NameCollision);
            }
            return Ok(());
        }
        let Ok(bytes) = carrier::materialize(&current.carrier, current.class, id) else {
            self.release_former_targets(id, None, Some(&current.note.revision))
                .await?;
            self.unpublished(id, &target, ConflictReason::InvalidCarrier);
            return Ok(());
        };
        let mut expected = None;
        let mut retire = None;
        if let Some(old) = &previous {
            let old_path = PathBuf::from(&old.path.relative);
            let observed = match self.read_disk(&old_path) {
                Ok(observed) => observed,
                Err(error) if path_error(&error) => {
                    return self.conflict(&old_path, ConflictReason::UnsafePath, None);
                }
                Err(error) => return Err(error.into()),
            };
            if let Some(observed) = observed {
                if !self
                    .release_changed_source(id, &old_path, Some(&observed.stamp))
                    .await?
                {
                    return Ok(());
                }
                if old.file.identity != file_identity(&observed.stamp.identity)
                    && self.watcher.has_pending_events()
                {
                    self.deferred.insert(id.clone());
                    return Ok(());
                }
                let own_in_place_intent = self.journal.intents_at(&old_path).any(|intent| {
                    intent.target == old_path
                        && matches!(
                            &intent.action,
                            Action::Publish(action)
                                if action.purpose == PublishPurpose::Note
                                    && !action.abandoned
                                    && action.desired.note == *id
                                    && action.expected.as_ref() == Some(&observed.stamp)
                        )
                });
                let old_blocked = old_path != target
                    && (self
                        .journal
                        .conflicts_for_key(&old_path)
                        .any(|issue| super::disk::is_blocking_conflict(issue.reason))
                        || self
                            .journal
                            .intents_for_key(&old_path)
                            .chain(self.journal.retiring_intents_for_key(&old_path))
                            .any(|intent| {
                                !matches!(
                                    &intent.action,
                                    Action::Publish(action)
                                        if action.purpose == PublishPurpose::Note
                                            && !action.abandoned
                                            && action.desired.note == *id
                                            && intent.target == target
                                )
                            }));
                if old_blocked {
                    self.waiting_for_path
                        .entry(old.path.key.clone())
                        .or_default()
                        .publication
                        .insert(id.clone());
                    return Ok(());
                }
                if self.unresolved_moves.foreign_target(&old_path, id)
                    || self.journal.conflicts_for_key(&old_path).any(|issue| {
                        issue.reason == ConflictReason::NameCollision
                            && !(own_in_place_intent && Path::new(&issue.path) == old_path)
                    })
                {
                    return Ok(());
                }
                // An editor can atomically replace a file with identical bytes.
                if old.file.digest != observed.stamp.digest && observed.bytes != bytes.as_bytes() {
                    // A change against the same base belongs to disk
                    // admission, including a save after a failed ID patch.
                    if old.revision == current.note.revision {
                        return Ok(());
                    }
                    let Ok(source) = super::disk::markdown(&observed) else {
                        return self.conflict(&old_path, ConflictReason::InvalidCarrier, None);
                    };
                    if let Ok(header) = carrier::inspect_header(source)
                        && header
                            .asserted_id
                            .as_ref()
                            .is_some_and(|claimed| claimed != id)
                    {
                        return self.conflict(&old_path, ConflictReason::NameCollision, None);
                    }
                    let matches_known_revision =
                        carrier::matches_base(source, current.class, old.carrier_digest)
                            || carrier::for_observation(
                                source,
                                &current.carrier,
                                current.class,
                                id,
                            )
                            .is_ok_and(|normalized| {
                                let observed = digest(normalized.as_bytes());
                                observed == old.carrier_digest || observed == current.carrier_digest
                            });
                    if !matches_known_revision {
                        return self
                            .diverged(&old_path, old, &observed.stamp, source, &current)
                            .await;
                    }
                }
                // Returning to either the published base or the current
                // head cancels the need for a copy, even on a rename.
                if self.journal.has_pending_copy(id) {
                    self.release_former_targets(id, Some(&target), None).await?;
                }
                if old_path == target {
                    if observed.bytes == bytes.as_bytes() {
                        let ancestors = published_ancestors(
                            &target,
                            Some(&preferred),
                            previous.as_ref(),
                            &current,
                        );
                        let actual = observation(&current, &target, ancestors, &observed.stamp)?;
                        if &actual == old {
                            return Ok(());
                        }
                        // An identical save or a metadata edit can replace the
                        // only proof that an earlier publication was installed.
                        if let Some(intent) = self.staged_note_intent(old) {
                            self.recover_observed_installation(&intent, old, None)?;
                            if self.journal.intent(intent.id).is_some() {
                                return Ok(());
                            }
                        }
                        return match self.confirm_observation(previous, actual).await {
                            Err(VaultError::Canonical(PortError::Domain(_))) => {
                                self.conflict(&target, ConflictReason::CanonicalDiverged, None)
                            }
                            result => result,
                        };
                    }
                    expected = Some(observed.stamp);
                } else {
                    retire = Some((old_path, observed.stamp));
                }
            } else {
                // A known path went missing between feed and watcher. Leave
                // its absence to move/delete classification.
                return Ok(());
            }
        }
        let ancestors =
            published_ancestors(&target, Some(&preferred), previous.as_ref(), &current).to_vec();
        Box::pin(self.place_note(
            target, &current, ancestors, bytes, previous, expected, retire,
        ))
        .await
        .map(|_| ())
    }

    // A series of canonical renames can exchange names while the vault
    // is offline. Follow owner -> waiter edges once per changed batch.
    // Open chains progress through the normal binding release path.
    pub(super) async fn resolve_rename_cycles(&mut self) -> Result<(), VaultError> {
        let mut edges: HashMap<_, _> = self
            .waiting_for_path
            .iter()
            .filter_map(|(key, waiting)| {
                let owner = self.known.get(key)?;
                Some((
                    owner.note.clone(),
                    (
                        key.clone(),
                        waiting
                            .publication
                            .first()
                            .filter(|_| waiting.publication.len() == 1)?
                            .clone(),
                    ),
                ))
            })
            .collect();
        for mut note in edges.keys().cloned().collect::<Vec<_>>() {
            let mut chain = Vec::new();
            while let Some((key, next)) = edges.remove(&note) {
                chain.push((note, key));
                note = next;
            }
            if let Some(start) = chain.iter().position(|(owner, _)| *owner == note)
                && chain.len() - start > 1
            {
                self.rotate_names(&chain[start..]).await?;
            }
        }
        Ok(())
    }

    async fn rotate_names(&mut self, cycle: &[(NoteId, String)]) -> Result<(), VaultError> {
        // Validate every member before withdrawing even one file. A stale
        // waiter, room pin or independent edit leaves all bindings intact.
        let mut first = None;
        // Each waiter takes the preceding owner's name.
        let mut destination = &cycle[cycle.len() - 1].1;
        for (id, key) in cycle {
            self.check_stop()?;
            let Some(old) = self.known.get(key).filter(|old| &old.note == id).cloned() else {
                return Ok(());
            };
            let path = Path::new(&old.path.relative);
            if self.unresolved_moves.contains_key(id)
                || self.deferred_disk.contains_key(id)
                || self.handoffs.conversion_sources.contains_key(id)
                || self.handoffs.purge_paths.contains(key)
                || self
                    .handoffs
                    .conversion_paths
                    .contains(&watcher_key(Path::new(key)))
                || self.journal.blocks_input(path)
                || self.journal.conflicts_for_key(path).next().is_some()
            {
                return Ok(());
            }
            if self.room_pinned(id).await? {
                self.deferred.insert(id.clone());
                return Ok(());
            }
            let ctx = &self.config.context;
            let Some(current) = self.store.read_vault_note(ctx, id).await? else {
                return Ok(());
            };
            let Ok(target) = note_path(&current.folders, &current.slug) else {
                return Ok(());
            };
            if vault_path(&target)?.key != *destination
                || self.journal.conversion_name(id)?.is_some()
                || !carrier::can_materialize(&current.carrier, current.class, id)
                || self
                    .store
                    .vault_observation_for(ctx, &self.binding, id)
                    .await?
                    .as_ref()
                    != Some(&old)
            {
                return Ok(());
            }
            match self.read_disk(path) {
                Ok(Some(file)) if same_file(&old.file, &file.stamp) => {
                    if first.is_none() {
                        first = Some((old, file.stamp));
                    }
                }
                Ok(_) => return Ok(()),
                Err(error) if path_error(&error) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
            destination = key;
        }
        // The withdrawal journal retains the captured file through SQL
        // confirmation. After a crash the seed republishes any unbound head.
        let (old, stamp) = first.expect("nonempty rename cycle");
        // A room may have opened while we checked the other owners.
        // Hold the local room fences only across the first namespace
        // change. Never wait for a busy room or perform SQL under them.
        if self.room_pinned(&old.note).await? {
            self.deferred.insert(old.note);
            return Ok(());
        }
        let mut guards = Vec::with_capacity(cycle.len());
        for (id, _) in cycle {
            let Some(guard) = self.try_rename_guard(id) else {
                return Ok(());
            };
            guards.push(guard);
        }
        let Some(intent) =
            self.plan_withdrawal(Path::new(&old.path.relative), &stamp, &old.note)?
        else {
            return Ok(());
        };
        let Some(captured) = self.take_withdrawal(&intent)? else {
            return Ok(());
        };
        drop(guards);
        self.forget_observation(old).await?;
        self.complete_withdrawal(&intent, captured)?;
        for (owner, _) in cycle[1..].iter().chain(&cycle[..1]) {
            self.check_stop()?;
            if !self.deferred.contains(owner) {
                break;
            }
            self.materialize(owner).await?;
        }
        Ok(())
    }

    // A folder rename changes the destination without changing the note's
    // revision. Compare the effective path after applying any filename pin.
    async fn release_former_targets(
        &mut self,
        note: &NoteId,
        target: Option<&Path>,
        revision: Option<&RevisionId>,
    ) -> Result<(), VaultError> {
        let former = self
            .journal
            .intents_for_note(note)
            .filter(|intent| {
                let Action::Publish(action) = &intent.action else {
                    return false;
                };
                &action.desired.note == note
                    && match action.purpose {
                        PublishPurpose::Note => Some(intent.target.as_path()) != target,
                        // Copy names contain the canonical revision. A newer
                        // head cannot use a blocked preparation for the old name.
                        PublishPurpose::ConflictCopy => Some(&action.desired.revision) != revision,
                        PublishPurpose::Conversion => false,
                    }
            })
            .cloned()
            .collect::<Vec<_>>();
        for mut intent in former {
            if let Abandon::Active(preserved) = self.abandon_intent(&mut intent).await? {
                self.conflict(
                    &intent.target,
                    ConflictReason::UnresolvedPublication,
                    preserved,
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn blocks_publication(&self, target: &Path, note: &NoteId) -> bool {
        self.unresolved_moves.foreign_target(target, note)
            || self
                .journal
                .conflicts_for_key(target)
                .any(|issue| super::disk::is_blocking_conflict(issue.reason))
            || self
                .journal
                .intents_for_key(target)
                .chain(self.journal.retiring_intents_for_key(target))
                .any(|intent| {
                    intent.target != target
                        || !matches!(
                            &intent.action,
                            Action::Publish(action) if action.desired.note == *note
                        )
                })
    }

    // A room may be opening locally while its SQL lease is still absent.
    // Never wait or cross an await point with the namespace guard held.
    fn try_rename_guard(
        &mut self,
        id: &NoteId,
    ) -> Option<tokio::sync::OwnedMutexGuard<RoomFenceState>> {
        let fences = self.store.room_fences();
        let lock = fences.get_or_init(&self.binding.scope, id);
        if let Ok(guard) = lock.try_lock_owned()
            && !guard.is_active()
            && !fences.is_room_fenced(&self.binding.scope.space_id, id)
        {
            return Some(guard);
        }
        self.deferred.insert(id.clone());
        None
    }

    fn is_empty_staged_move(&self, intent: &Intent) -> std::io::Result<bool> {
        let Action::Publish(action) = &intent.action else {
            return Ok(false);
        };
        if action.purpose != PublishPurpose::Note
            || action.expected.is_some()
            || action.staged.is_none()
            || action.retire.is_none()
            || action.abandoned
            || intent.disposing
        {
            return Ok(false);
        }
        let slot = publication::slot(intent)?;
        Ok(self.vault.entry_kind(&intent.target)?.is_none()
            && self.vault.entry_kind(&slot)?.is_none()
            && self.vault.recovered_capture(&slot)?.is_none())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn place_note(
        &mut self,
        target: PathBuf,
        current: &VaultNote,
        ancestors: Vec<FolderId>,
        bytes: String,
        previous: Option<VaultObservation>,
        expected: Option<FileStamp>,
        retire: Option<(PathBuf, FileStamp)>,
    ) -> Result<bool, VaultError> {
        let desired = desired(current, ancestors, bytes.as_bytes());
        // Even a no-replace stage with both names missing can have a SQL
        // confirmation. Resolve it before taking the local rename guard.
        if let Ok(Some(mut intent)) = self.placement_intent(&target)
            && let Action::Publish(prior) = &intent.action
            && prior.purpose == PublishPurpose::Note
        {
            let superseded = prior.desired.note == desired.note
                && (prior.abandoned || !prior.desired.same_revision_bytes(&desired));
            let empty = match publication::is_empty_preparation(self.vault, &self.journal, &intent)
            {
                Ok(empty) => empty,
                Err(error) if path_error(&error) => {
                    self.conflict(&target, ConflictReason::UnsafePath, None)?;
                    return Ok(false);
                }
                Err(error) => return Err(error.into()),
            };
            let empty_staged_move = !empty
                && prior.desired.note == desired.note
                && match self.is_empty_staged_move(&intent) {
                    Ok(empty) => empty,
                    Err(error) if path_error(&error) => {
                        self.conflict(&target, ConflictReason::UnsafePath, None)?;
                        return Ok(false);
                    }
                    Err(error) => return Err(error.into()),
                };
            if superseded || empty || empty_staged_move {
                match self.abandon_intent(&mut intent).await? {
                    Abandon::Done => {}
                    Abandon::Recovered => {
                        if superseded {
                            self.deferred.insert(desired.note);
                            if let Some((old_path, _)) = retire {
                                self.retry_paths.insert(old_path);
                            }
                        }
                        return Ok(false);
                    }
                    Abandon::ConflictRecorded => return Ok(false),
                    Abandon::Active(preserved) => {
                        self.conflict(
                            &intent.target,
                            ConflictReason::UnresolvedPublication,
                            preserved,
                        )?;
                        return Ok(false);
                    }
                }
            }
        }
        let rename_guard = if retire.is_some() {
            let Some(guard) = self.try_rename_guard(&desired.note) else {
                return Ok(false);
            };
            Some(guard)
        } else {
            None
        };
        let Some((intent, Placement::Applied { stamp, captured })) = self.place(
            target,
            expected,
            desired,
            PublishPurpose::Note,
            retire,
            bytes.as_bytes(),
        )?
        else {
            return Ok(false);
        };
        drop(rename_guard);
        self.confirm_installation(intent, stamp, captured, previous, false)
            .await
    }

    // Only a confirmed installation can replace a more specific conflict
    // with the normal ciphertext-copy diagnostic. Replay uses the same path.
    async fn confirm_installation(
        &mut self,
        mut intent: Intent,
        stamp: FileStamp,
        captured: Option<CapturedFile>,
        previous: Option<VaultObservation>,
        defer_withdrawal: bool,
    ) -> Result<bool, VaultError> {
        let Action::Publish(action) = &intent.action else {
            unreachable!("installation requires a publication intent");
        };
        let desired = &action.desired;
        let actual = VaultObservation {
            note: desired.note.clone(),
            revision: desired.revision.clone(),
            path: vault_path(&intent.target)?,
            ancestors: desired.ancestors.clone(),
            file: file_stamp(&stamp),
            carrier_digest: desired.carrier_digest,
        };
        match self.confirm_observation(previous, actual).await {
            Ok(()) => {
                self.finish_publication(intent, captured)?;
                return Ok(true);
            }
            Err(VaultError::Canonical(PortError::Domain(_))) => {}
            Err(error) => return Err(error),
        }
        let note = desired.note.clone();
        let ctx = &self.config.context;
        if self
            .store
            .vault_note_head(ctx, &desired.note)
            .await?
            .is_some()
        {
            self.conflict(&intent.target, ConflictReason::UnresolvedPublication, None)?;
            return Ok(false);
        }
        // A conversion owns the last SQL path, including the source of
        // a move whose destination has not been acknowledged. Query the
        // current handoff by primary key so concurrent conversions or
        // successor purges are always observed accurately with one indexed
        // primary-key lookup.
        let mut owner_override = None;
        let mut clear_quarantine = true;
        if let Some(handoff) = self
            .store
            .vault_handoff_for(ctx, &self.binding, &desired.note)
            .await?
        {
            // A concurrent purge or conversion handoff can appear after the
            // last index refresh; reload the index before finishing intents.
            let handoffs = super::HandoffTracker::load(&self.store, ctx, &self.binding).await?;
            self.handoffs.index = super::disk::index_handoffs(&handoffs);
            if let Some(next) = &handoff.new_note {
                let conversion_owner =
                    CaptureOwner::conversion(Some(handoff.old_note), next.note.clone());
                // A move can leave two plaintext names until the observation
                // commits. Both belong to the same conversion during recovery.
                let source = Path::new(&handoff.observation.path.relative);
                if source == intent.target {
                    // A replacement may have reached disk before SQL. Keep its
                    // proof until apply_conversion durably takes over the stamp.
                    if same_file(&handoff.observation.file, &stamp) {
                        self.finish_publication_inner(
                            intent,
                            captured,
                            Some(conversion_owner),
                            false,
                        )?;
                    }
                    return Ok(false);
                }
                if watcher_key(source) == watcher_key(&intent.target) {
                    clear_quarantine = false;
                }
                owner_override = Some(conversion_owner);
                if let Action::Publish(action) = &mut intent.action
                    && action
                        .retire
                        .as_ref()
                        .is_some_and(|(path, _)| path == source)
                {
                    action.retire = None;
                }
            } else {
                clear_quarantine = false;
            }
        }
        let withdrawal_owner = owner_override
            .clone()
            .unwrap_or_else(|| CaptureOwner::Note(note.clone()));

        // Trash can land between the rename and its SQL confirmation.
        // Persist the installed stamp before retiring any displaced binding.
        let old = self
            .store
            .vault_observation_for(ctx, &self.binding, &note)
            .await?;
        // An independent withdrawal of the installed name would strand the
        // move. Keep its parent responsible for the original name and owner.
        if let Action::Publish(action) = &intent.action
            && let Some((path, _)) = &action.retire
            && !self.publication_path_allowed(path)?
        {
            self.finish_publication_inner(intent, captured, owner_override, clear_quarantine)?;
            return Ok(false);
        }
        let Some(withdrawal) = self.plan_withdrawal_as(&intent.target, &stamp, withdrawal_owner)?
        else {
            return Ok(false);
        };
        if let Some(old) = old
            && intent.target == Path::new(&old.path.relative)
            && !same_file(&old.file, &stamp)
        {
            self.forget_observation(old).await?;
        }
        self.finish_publication_inner(intent, captured, owner_override, clear_quarantine)?;
        // During recovery, defer withdrawal execution to the post-loop pass so
        // a sibling conversion intent reuses the same planned withdrawal.
        if !defer_withdrawal {
            self.recover_withdrawal(&withdrawal).await?;
        }
        Ok(false)
    }

    fn placement_intent(&self, target: &Path) -> Result<Option<Intent>, ConflictReason> {
        let mut existing = self.journal.intents_for_key(target);
        let first = existing.next();
        if existing.next().is_some()
            || first.is_some_and(|intent| {
                intent.target != target || matches!(intent.action, Action::Withdraw { .. })
            })
            || self
                .journal
                .retiring_intents_for_key(target)
                .any(|intent| intent.target != target)
        {
            return Err(ConflictReason::UnresolvedPublication);
        }
        Ok(first.cloned())
    }

    pub(super) fn place(
        &mut self,
        target: PathBuf,
        expected: Option<FileStamp>,
        desired: DesiredFile,
        purpose: PublishPurpose,
        retire: Option<(PathBuf, FileStamp)>,
        bytes: &[u8],
    ) -> Result<Option<(Intent, Placement)>, VaultError> {
        if let Err(error) = self
            .vault
            .validate_publication_path(&target)
            .and_then(|()| {
                retire.as_ref().map_or(Ok(()), |(path, _)| {
                    self.vault.validate_publication_path(path)
                })
            })
        {
            if path_error(&error) {
                self.conflict(&target, ConflictReason::UnsafePath, None)?;
                return Ok(None);
            }
            return Err(error.into());
        }
        let mut previous = match self.placement_intent(&target) {
            Ok(previous) => previous,
            Err(reason) => {
                self.conflict(&target, reason, None)?;
                return Ok(None);
            }
        };
        if let Some(intent) = &mut previous
            && !matches!(&intent.action, Action::Publish(prior)
                if prior.purpose == PublishPurpose::Note && prior.staged.is_some())
        {
            match publication::is_empty_preparation(self.vault, &self.journal, intent) {
                Ok(true) => match self.abandon_preparation(intent)? {
                    Abandon::Done | Abandon::Recovered => previous = None,
                    Abandon::ConflictRecorded => return Ok(None),
                    Abandon::Active(_) => {}
                },
                Ok(false) => {}
                Err(error) if path_error(&error) => {
                    self.conflict(&target, ConflictReason::UnsafePath, None)?;
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(intent) = &mut previous
            && !matches!(&intent.action, Action::Publish(prior)
                if prior.desired.same_revision_bytes(&desired)
                    && prior.purpose == purpose && !prior.abandoned)
        {
            // Conflict copies follow the external bytes, which may change
            // repeatedly without advancing the canonical revision.
            let superseded = matches!(&intent.action, Action::Publish(prior)
                if purpose != PublishPurpose::Note
                    && prior.desired.note == desired.note && prior.purpose == purpose
                    && (prior.abandoned || prior.desired.revision != desired.revision
                        || purpose == PublishPurpose::ConflictCopy));
            if !superseded {
                self.conflict(&target, ConflictReason::UnresolvedPublication, None)?;
                return Ok(None);
            }
            match self.abandon_preparation(intent)? {
                Abandon::Done | Abandon::Recovered => previous = None,
                Abandon::ConflictRecorded => return Ok(None),
                Abandon::Active(preserved) => {
                    self.conflict(&target, ConflictReason::UnresolvedPublication, preserved)?;
                    return Ok(None);
                }
            }
        }
        let mut intent = match previous {
            Some(intent) => intent,
            None => {
                match publication::plan(
                    &mut self.journal,
                    target.clone(),
                    expected,
                    desired,
                    purpose,
                    retire,
                ) {
                    Ok(intent) => intent,
                    Err(error) if error.kind() == std::io::ErrorKind::InvalidFilename => {
                        self.conflict(&target, ConflictReason::UnsafePath, None)?;
                        return Ok(None);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        };
        let result = publication::place(self.vault, &mut self.journal, &mut intent, bytes);
        // A copy's caller also knows which input is waiting on this
        // name. Record one diagnostic there for exact and case aliases.
        if purpose == PublishPurpose::ConflictCopy
            && (matches!(result, Ok(Placement::Conflict(None)))
                || matches!(&result, Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists))
        {
            return Ok(Some((intent, Placement::Conflict(None))));
        }
        match result {
            Ok(Placement::Conflict(preserved)) => {
                let reason = if preserved.is_some() {
                    ConflictReason::ChangedWhilePublishing
                } else {
                    ConflictReason::NameCollision
                };
                self.publication_conflict(&intent, reason, preserved)?;
                Ok(None)
            }
            Ok(placement) => Ok(Some((intent, placement))),
            Err(error) if path_error(&error) => {
                self.conflict(&target, ConflictReason::UnsafePath, None)?;
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn replay_slot_or_conflict(&mut self, intent: &Intent) -> Result<Option<PathBuf>, VaultError> {
        let slot = replay_slot(intent)?;
        if slot.is_none() {
            self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
        }
        Ok(slot)
    }

    // Before and after SQL confirmation, a successful probe can revoke
    // the location of this operation's displaced file. A different slot
    // or an inconclusive probe must not erase a retained location.
    fn publication_conflict(
        &mut self,
        intent: &Intent,
        reason: ConflictReason,
        preserved: Option<PathBuf>,
    ) -> Result<(), VaultError> {
        if preserved.is_none() && self.revoke_missing_slot(intent)? {
            return Ok(());
        }
        self.conflict(&intent.target, reason, preserved)
    }

    fn revoke_missing_slot(&mut self, intent: &Intent) -> Result<bool, VaultError> {
        let path = intent.target.to_string_lossy();
        let owns_slot = match &intent.action {
            Action::Publish(action) => action.staged.is_some(),
            Action::Withdraw { .. } => true,
        };
        if owns_slot
            && let Some(previous) = self.journal.conflicts().get(path.as_ref())
            && let Some(saved) = &previous.preserved_path
            && let Some(slot) = replay_slot(intent)?
            && saved.file_name() == slot.file_name()
        {
            self.journal.set_conflict(DiskConflict {
                path: path.into_owned(),
                reason: if previous.reason == ConflictReason::ClaimedPurgedIdentity {
                    ConflictReason::ClaimedPurgedIdentity
                } else if matches!(&intent.action, Action::Withdraw { .. }) {
                    ConflictReason::ChangedWhilePublishing
                } else {
                    ConflictReason::UnresolvedPublication
                },
                preserved_path: None,
            })?;
            return Ok(true);
        }
        Ok(false)
    }

    fn recover_stage_if_missing(&mut self, intent: &mut Intent) -> Result<bool, VaultError> {
        let Action::Publish(action) = &intent.action else {
            return Ok(true);
        };
        if action.abandoned || action.staged.is_some() {
            return Ok(true);
        }
        match publication::recover_stage_stamp(self.vault, intent) {
            Ok(Some(stamp)) => {
                let Action::Publish(action) = &mut intent.action else {
                    unreachable!("checked above");
                };
                action.staged = Some(stamp);
                self.journal.save_intent(intent)?;
                Ok(true)
            }
            Ok(None) => Ok(true),
            Err(error) if path_error(&error) => {
                self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn abandon_intent(&mut self, intent: &mut Intent) -> Result<Abandon, VaultError> {
        if !matches!(&intent.action, Action::Publish(_)) {
            return Ok(Abandon::Active(None));
        }
        if !self.recover_stage_if_missing(intent)? {
            return Ok(Abandon::ConflictRecorded);
        }
        let mut owner = None;
        if let Action::Publish(action) = &intent.action
            && action.purpose == PublishPurpose::Note
            && action.staged.is_some()
        {
            let ctx = &self.config.context;
            let note = &action.desired.note;
            let mut handoff = self
                .store
                .vault_handoff_for(ctx, &self.binding, note)
                .await?;
            let mut installed = None;
            if handoff.is_none() && !action.abandoned {
                installed = self
                    .store
                    .vault_observation_for(ctx, &self.binding, note)
                    .await?;
                if installed.is_none() {
                    // A purge or conversion can transfer the observation
                    // between the two reads.
                    handoff = self
                        .store
                        .vault_handoff_for(ctx, &self.binding, note)
                        .await?;
                }
            }
            if let Some(handoff) = handoff {
                owner = handoff
                    .new_note
                    .map(|next| CaptureOwner::conversion(Some(handoff.old_note), next.note));
                installed = Some(handoff.observation);
            }
            // A missing destination cannot turn a confirmed installation
            // back into a preparation, even after its proof changed hands.
            if !action.abandoned
                && let Some(installed) = installed
                && self.recover_observed_installation(intent, &installed, owner.clone())?
            {
                return Ok(if self.journal.intent(intent.id).is_some() {
                    Abandon::ConflictRecorded
                } else {
                    Abandon::Recovered
                });
            }
        }
        self.abandon_preparation_checked(intent, owner)
    }

    fn abandon_preparation(&mut self, intent: &mut Intent) -> Result<Abandon, VaultError> {
        self.abandon_preparation_as(intent, None)
    }

    fn abandon_preparation_as(
        &mut self,
        intent: &mut Intent,
        owner_override: Option<CaptureOwner>,
    ) -> Result<Abandon, VaultError> {
        if !matches!(&intent.action, Action::Publish(_)) {
            return Ok(Abandon::Active(None));
        }
        if !self.recover_stage_if_missing(intent)? {
            return Ok(Abandon::ConflictRecorded);
        }
        self.abandon_preparation_checked(intent, owner_override)
    }

    fn abandon_preparation_checked(
        &mut self,
        intent: &mut Intent,
        owner_override: Option<CaptureOwner>,
    ) -> Result<Abandon, VaultError> {
        let Action::Publish(action) = &intent.action else {
            unreachable!("checked above");
        };
        if !action.abandoned {
            match publication::stage_status(self.vault, intent) {
                Ok(publication::StageStatus::Unapplied) => {}
                Ok(publication::StageStatus::Active(preserved)) => {
                    // A superseded conversion still owns its displaced slot.
                    // Refresh that evidence before handing off to another head.
                    if action.purpose == PublishPurpose::Conversion {
                        self.publication_conflict(
                            intent,
                            ConflictReason::UnresolvedPublication,
                            preserved,
                        )?;
                        return Ok(Abandon::ConflictRecorded);
                    }
                    if preserved.is_none() && self.revoke_missing_slot(intent)? {
                        return Ok(Abandon::ConflictRecorded);
                    }
                    return Ok(Abandon::Active(preserved));
                }
                Err(error) if path_error(&error) => {
                    self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
                    return Ok(Abandon::ConflictRecorded);
                }
                Err(error) => return Err(error.into()),
            }
            if let Action::Publish(action) = &mut intent.action {
                action.abandoned = true;
            }
            // Persist the decision before moving the staged object. Replay
            // can clean its exact witness even if it is already parked.
            self.journal.save_intent(intent)?;
        }
        let Action::Publish(action) = &intent.action else {
            unreachable!("checked above")
        };
        let Some(slot) = self.replay_slot_or_conflict(intent)? else {
            return Ok(Abandon::ConflictRecorded);
        };
        let staged = if action.purpose == PublishPurpose::ConflictCopy
            && action.staged.is_some()
            && !intent.disposing
        {
            match self.vault.entry_kind(&slot).and_then(|kind| {
                if kind.is_some() {
                    Ok(true)
                } else {
                    Ok(self.vault.recovered_capture(&slot)?.is_some())
                }
            }) {
                Ok(true) => action.staged.as_ref(),
                Ok(false) => None,
                Err(error) if path_error(&error) => {
                    self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
                    return Ok(Abandon::ConflictRecorded);
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            action.staged.as_ref()
        };
        if let Some(expected) = staged {
            let owner = owner_override.unwrap_or_else(|| {
                if action.purpose == PublishPurpose::Conversion {
                    CaptureOwner::conversion(None, action.desired.note.clone())
                } else {
                    CaptureOwner::Note(action.desired.note.clone())
                }
            });
            self.clean_captured(
                intent.id,
                &intent.target,
                CapturedFile {
                    path: slot,
                    stamp: expected.clone(),
                },
                owner,
            )?;
        } else if action.staged.is_none() {
            match self.vault.entry_kind(&slot) {
                Ok(Some(_)) => {
                    // Without a recorded stamp, keep the abandoned intent
                    // durable until the partial stage disappears so purge and
                    // cleanup cannot complete early and removal clears the conflict.
                    self.conflict(
                        &slot,
                        ConflictReason::UnresolvedPublication,
                        Some(slot.clone()),
                    )?;
                    return Ok(Abandon::ConflictRecorded);
                }
                Ok(None) => {
                    self.clear_conflict(&slot)?;
                }
                Err(error) if path_error(&error) => {
                    self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
                    return Ok(Abandon::ConflictRecorded);
                }
                Err(error) => return Err(error.into()),
            }
        }
        // A newer head may free the move without a filesystem event.
        // Retry the whole group before forgetting its old copy name.
        if action.purpose == PublishPurpose::ConflictCopy
            && let Some(claims) = self.unresolved_moves.get(&action.desired.note)
        {
            self.retry_paths.insert(claims.previous.clone());
        }
        self.finish_intent(intent, false)?;
        // The destination may have received its only notification while
        // the name was reserved, even when the source disappeared later.
        self.retry_paths.insert(intent.target.clone());
        Ok(Abandon::Done)
    }

    fn finish_publication(
        &mut self,
        intent: Intent,
        captured: Option<CapturedFile>,
    ) -> Result<(), VaultError> {
        self.finish_publication_as(intent, captured, None)
    }

    fn finish_publication_as(
        &mut self,
        intent: Intent,
        captured: Option<CapturedFile>,
        owner_override: Option<CaptureOwner>,
    ) -> Result<(), VaultError> {
        self.finish_publication_inner(intent, captured, owner_override, true)
    }

    fn finish_publication_inner(
        &mut self,
        intent: Intent,
        captured: Option<CapturedFile>,
        owner_override: Option<CaptureOwner>,
        mut clear_quarantine: bool,
    ) -> Result<(), VaultError> {
        let Action::Publish(action) = &intent.action else {
            unreachable!("publication requires a publication intent");
        };
        let note = &action.desired.note;
        let owner = owner_override.unwrap_or_else(|| {
            if action.purpose == PublishPurpose::Conversion {
                CaptureOwner::conversion(None, note.clone())
            } else {
                CaptureOwner::Note(note.clone())
            }
        });
        // Make the withdrawal durable before retiring its parent. Only the
        // child may remain when the old name is actually removed.
        let retirement = match &action.retire {
            Some((path, stamp)) => self.plan_withdrawal_as(path, stamp, owner.clone())?,
            None => None,
        };
        if let Some(captured) = captured {
            let cleaned = self.clean_captured(intent.id, &intent.target, captured, owner)?;
            clear_quarantine &= cleaned;
        }
        if action.retire.is_some() && retirement.is_none() {
            return Ok(());
        }
        clear_quarantine &= !self
            .journal
            .captures_for_key(&intent.target)
            .any(|capture| capture.unlocated || !capture.parked);
        self.finish_intent(&intent, clear_quarantine)?;
        if let Some(retirement) = retirement {
            self.finish_withdrawal(&retirement)?;
        }
        Ok(())
    }

    fn withdraw(
        &mut self,
        path: &Path,
        expected: &FileStamp,
        note: &NoteId,
    ) -> Result<bool, VaultError> {
        let Some(intent) = self.plan_withdrawal(path, expected, note)? else {
            return Ok(false);
        };
        self.finish_withdrawal(&intent)
    }

    pub(super) fn publication_path_allowed(&mut self, path: &Path) -> Result<bool, VaultError> {
        match self.vault.validate_publication_path(path) {
            Ok(()) => Ok(true),
            Err(error) if path_error(&error) => {
                self.conflict(path, ConflictReason::UnsafePath, None)?;
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn plan_withdrawal(
        &mut self,
        path: &Path,
        expected: &FileStamp,
        note: &NoteId,
    ) -> Result<Option<Intent>, VaultError> {
        self.plan_withdrawal_as(path, expected, CaptureOwner::Note(note.clone()))
    }

    fn plan_withdrawal_as(
        &mut self,
        path: &Path,
        expected: &FileStamp,
        owner: CaptureOwner,
    ) -> Result<Option<Intent>, VaultError> {
        if !self.publication_path_allowed(path)? {
            return Ok(None);
        }
        let existing = self
            .journal
            .intents_at(path)
            .find(|intent| {
                intent.target == path
                    && matches!(
                        &intent.action,
                        Action::Withdraw { expected: prior, .. } if same_file_content(prior, expected)
                    )
            })
            .cloned();
        if let Some(mut intent) = existing {
            if let Action::Withdraw { owner: current, .. } = &mut intent.action
                && let CaptureOwner::Conversion { old, successor } = owner
            {
                let preserved_old = match (&*current, old) {
                    (_, Some(note)) => Some(note),
                    (CaptureOwner::Note(note), None) => Some(note.clone()),
                    (CaptureOwner::Conversion { old, .. }, None) => old.clone(),
                };
                let upgraded = CaptureOwner::conversion(preserved_old, successor);
                if *current != upgraded {
                    *current = upgraded;
                    self.journal.save_intent(&intent)?;
                }
            }
            return Ok(Some(intent));
        }
        match self.journal.plan_intent(
            path.to_owned(),
            Action::Withdraw {
                expected: expected.clone(),
                owner,
            },
        ) {
            Ok(intent) => Ok(Some(intent)),
            Err(error) if path_error(&error) => {
                self.conflict(path, ConflictReason::UnsafePath, None)?;
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn take_withdrawal(&mut self, intent: &Intent) -> Result<Option<CapturedFile>, VaultError> {
        let result = match publication::remove(self.vault, intent) {
            Ok(result) => result,
            Err(error) if path_error(&error) => {
                self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let captured = match result {
            Removal::Withdrawn(captured) => captured,
            Removal::Conflict(preserved) => {
                self.publication_conflict(
                    intent,
                    ConflictReason::ChangedWhilePublishing,
                    preserved,
                )?;
                return Ok(None);
            }
        };
        Ok(Some(captured))
    }

    fn finish_withdrawal(&mut self, intent: &Intent) -> Result<bool, VaultError> {
        let Some(captured) = self.take_withdrawal(intent)? else {
            return Ok(false);
        };
        self.complete_withdrawal(intent, captured)?;
        Ok(true)
    }

    fn complete_withdrawal(
        &mut self,
        intent: &Intent,
        captured: CapturedFile,
    ) -> Result<(), VaultError> {
        let Action::Withdraw { owner, .. } = &intent.action else {
            unreachable!("withdrawal requires a withdrawal intent");
        };
        let cleaned = self.clean_captured(intent.id, &intent.target, captured, owner.clone())?;
        let clear_quarantine = cleaned
            && matches!(self.vault.entry_kind_exact(&intent.target), Ok(None))
            && vault_path(&intent.target).is_ok_and(|path| {
                !self.has_unresolved_handoff_at(&path.key, &intent.target, Some(intent.id))
            });
        self.finish_intent(intent, clear_quarantine)
    }

    fn revoke_retired_slot(&mut self, intent: &Intent) -> Result<(), VaultError> {
        let path = intent.target.to_string_lossy();
        if let Some(previous) = self.journal.conflicts().get(path.as_ref())
            && let Some(saved) = &previous.preserved_path
            && let Some(slot) = replay_slot(intent)?
            && saved.file_name() == slot.file_name()
        {
            let reason = previous.reason;
            self.journal.set_conflict(DiskConflict {
                path: path.into_owned(),
                reason,
                preserved_path: None,
            })?;
        }
        Ok(())
    }

    fn restore_blocking_slot_path(
        &mut self,
        target: &Path,
        preserved: PathBuf,
    ) -> Result<(), VaultError> {
        if let Some(existing) = self
            .journal
            .conflicts()
            .get(target.to_string_lossy().as_ref())
            && super::disk::is_blocking_conflict(existing.reason)
            && existing.preserved_path.as_ref() != Some(&preserved)
            && existing
                .preserved_path
                .as_ref()
                .is_none_or(|saved| saved.file_name() == preserved.file_name())
        {
            let reason = existing.reason;
            self.conflict(target, reason, Some(preserved))?;
        }
        Ok(())
    }

    pub(super) fn finish_intent(
        &mut self,
        intent: &Intent,
        clear_quarantine: bool,
    ) -> Result<(), VaultError> {
        let sole_intent = self
            .journal
            .intents_at(&intent.target)
            .all(|other| other.id == intent.id);
        let own_slot = replay_slot(intent)?;
        let preserve_conflict = !clear_quarantine
            && self
                .journal
                .conflicts()
                .get(intent.target.to_string_lossy().as_ref())
                .is_some_and(|issue| {
                    issue.reason == ConflictReason::ClaimedPurgedIdentity
                        || (super::disk::is_blocking_conflict(issue.reason)
                            && issue.preserved_path.as_ref().is_some_and(|saved| {
                                own_slot
                                    .as_ref()
                                    .is_none_or(|slot| saved.file_name() != slot.file_name())
                            }))
                });
        // Preserve the last replay owner until the conflict unlink is durable.
        // A crash in the opposite order leaves a permanent publication barrier.
        if sole_intent && !preserve_conflict {
            self.clear_conflict(&intent.target)?;
        } else {
            self.revoke_retired_slot(intent)?;
        }
        self.journal.finish_intent(intent)?;
        if !self.journal.blocks_input(&intent.target)
            && !self
                .journal
                .conflicts_for_key(&intent.target)
                .any(|issue| super::disk::is_blocking_conflict(issue.reason))
            && let Ok(portable) = vault_path(&intent.target)
        {
            let notes = self.release_waiters(&portable.key);
            self.deferred.extend(notes);
        }
        if let Action::Publish(action) = &intent.action
            && let Some((retire_path, _)) = &action.retire
            && !self.journal.blocks_input(retire_path)
            && !self
                .journal
                .conflicts_for_key(retire_path)
                .any(|issue| super::disk::is_blocking_conflict(issue.reason))
            && let Ok(portable) = vault_path(retire_path)
        {
            let notes = self.release_waiters(&portable.key);
            self.deferred.extend(notes);
        }
        Ok(())
    }

    // Only an active owner at this exact path can cancel an unexecuted
    // withdrawal. A captured file still requires normal recovery.
    fn cancel_unapplied_withdrawal(&mut self, intent: &Intent) -> Result<bool, VaultError> {
        if intent.disposing || !matches!(self.vault.entry_kind_exact(&intent.target), Ok(Some(_))) {
            return Ok(false);
        }
        self.cancel_withdrawal_at_present_target(intent)
    }

    pub(super) fn cancel_withdrawal_at_present_target(
        &mut self,
        intent: &Intent,
    ) -> Result<bool, VaultError> {
        let Some(slot) = replay_slot(intent)? else {
            self.finish_intent(intent, false)?;
            self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
            return Ok(true);
        };
        if matches!(self.vault.entry_kind(&slot), Ok(None))
            && matches!(self.vault.recovered_capture(&slot), Ok(None))
        {
            self.finish_intent(intent, false)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) async fn recover_withdrawal(&mut self, intent: &Intent) -> Result<(), VaultError> {
        let Action::Withdraw { expected, owner } = &intent.action else {
            return Ok(());
        };
        let path = vault_path(&intent.target)?;
        let owner_obs = self
            .store
            .vault_observation_at(&self.config.context, &self.binding, &path.key)
            .await?;
        let Some(old) = owner_obs.filter(|old| old.path.relative == path.relative) else {
            // Previous names of moves and purged notes have no active binding.
            self.finish_withdrawal(intent)?;
            return Ok(());
        };
        if !same_file(&old.file, expected) {
            return self.conflict(&intent.target, ConflictReason::ChangedWhilePublishing, None);
        }
        if matches!(owner, CaptureOwner::Note(owner_note) if owner_note == &old.note)
            && self
                .store
                .vault_note_head(&self.config.context, &old.note)
                .await?
                .is_some()
            && self.cancel_unapplied_withdrawal(intent)?
        {
            return Ok(());
        }
        self.withdraw_bound(intent, old).await
    }

    async fn withdraw_bound(
        &mut self,
        intent: &Intent,
        old: VaultObservation,
    ) -> Result<(), VaultError> {
        if let Some(captured) = self.take_withdrawal(intent)? {
            // Keep the durable intent and the captured file until SQL no
            // longer attributes our own removal to a missing user file.
            self.forget_observation(old).await?;
            self.complete_withdrawal(intent, captured)?;
        }
        Ok(())
    }

    async fn forget_observation(&mut self, old: VaultObservation) -> Result<(), VaultError> {
        self.store
            .remove_vault_observation(self.config.context.clone(), &self.binding, old.clone())
            .await?;
        self.clear_move_claims(&old.note)?;
        self.release_binding(&old.path.key);
        Ok(())
    }

    fn promote_conversion_cleanup(
        &mut self,
        old: &NoteId,
        successor: &NoteId,
    ) -> Result<(), VaultError> {
        // By SQL invariant `old` is the unique active handoff key for this
        // lineage, so keeping `old` indexed preserves cleanup tracking across
        // CursorStale retries and follow-up conversions.
        let target_owner = CaptureOwner::conversion(Some(old.clone()), successor.clone());
        let captures: Vec<_> = self
            .journal
            .captures_for_note(old)
            .filter(|capture| capture.owner != target_owner)
            .cloned()
            .collect();
        for mut capture in captures {
            capture.owner = target_owner.clone();
            self.journal.set_capture(capture)?;
        }
        let withdrawals: Vec<_> = self
            .journal
            .intents_for_note(old)
            .filter(|intent| {
                matches!(
                    &intent.action,
                    Action::Withdraw { owner, .. } if owner != &target_owner
                )
            })
            .cloned()
            .collect();
        for mut intent in withdrawals {
            if let Action::Withdraw { owner, .. } = &mut intent.action {
                *owner = target_owner.clone();
            }
            self.journal.save_intent(&intent)?;
        }
        Ok(())
    }

    pub(super) fn has_pending_cleanup(&self, old: &NoteId, successor: &NoteId) -> bool {
        self.prior_displacements.pending_cleanup(old, successor)
            || self.journal.intents_for_note(old).next().is_some()
            || self
                .journal
                .intents_for_note(successor)
                .any(|intent| match &intent.action {
                    Action::Publish(action) => action.purpose == PublishPurpose::Conversion,
                    Action::Withdraw { owner, .. } => owner.belongs_to(old, successor),
                })
            || self
                .journal
                .captures_for_note(old)
                .chain(self.journal.captures_for_note(successor))
                .any(|capture| capture.owner.belongs_to(old, successor))
    }

    pub(super) fn clean_captured(
        &mut self,
        operation: ContentDigest,
        target: &Path,
        captured: CapturedFile,
        owner: CaptureOwner,
    ) -> Result<bool, VaultError> {
        let shared = self.vault.path_for_watcher().join(&captured.path);
        let disposing = self.journal.is_disposing(operation);
        let parked = disposing
            || self
                .journal
                .captures()
                .get(&operation)
                .is_some_and(|capture| capture.parked);
        let journal = &mut self.journal;
        let cleanup =
            self.vault
                .clean_capture_durable(&captured.path, &captured.stamp, parked, || {
                    // Journal errors are fatal even when their underlying I/O kind
                    // also occurs during access to shared vault paths.
                    journal
                        .set_disposing(operation, true)
                        .map_err(std::io::Error::other)
                });
        // A crash after unlink can leave only the durable disposal marker.
        // A known refusal to unlink must not grant the same authority if
        // the retained file subsequently disappears. Windows can still
        // have a verified delete pending on the final handle.
        #[cfg(unix)]
        if matches!(
            cleanup,
            Ok(CaptureCleanup::Retained { .. } | CaptureCleanup::Unlocated)
        ) {
            journal
                .set_disposing(operation, false)
                .map_err(VaultError::Journal)?;
        }
        let retained = match cleanup {
            Ok(CaptureCleanup::Removed) => None,
            // A previous location, even in private recovery, cannot prove
            // that a missing inode was safely retired.
            Ok(CaptureCleanup::Absent) if disposing => None,
            Ok(CaptureCleanup::Absent | CaptureCleanup::Unlocated) => Some((shared, true, false)),
            Ok(CaptureCleanup::Retained { path, parked }) => {
                let unlocated = !parked
                    && path == shared
                    && !matches!(self.vault.entry_kind_exact(&captured.path), Ok(Some(_)));
                Some((path, unlocated, parked))
            }
            // A local access failure can also interrupt the namespace flush.
            // Keep the capture record until the location and disposal are proved.
            Err(error) if path_error(&error) => Some((shared, true, false)),
            Err(error) => return Err(error.into()),
        };
        match retained {
            None => {
                self.journal.clear_capture(operation)?;
                Ok(true)
            }
            Some((path, unlocated, parked)) => {
                let record = ArchivedCapture {
                    operation,
                    target: target.to_owned(),
                    slot: captured.path,
                    expected: captured.stamp,
                    retained_at: path,
                    unlocated,
                    parked,
                    disposing: self.journal.is_disposing(operation),
                    owner,
                };
                self.journal.set_capture(record)?;
                // A retained, independently recorded capture must not
                // block later revisions at the original publication path.
                Ok(false)
            }
        }
    }

    pub(super) fn recover_captures(
        &mut self,
        conversion: Option<(&NoteId, &NoteId)>,
    ) -> Result<(), VaultError> {
        if self.journal.captures().is_empty() {
            return Ok(());
        }
        // A crash can leave both records. Let the publishing intent
        // clean its witness once, after confirming the installed file.
        let mut seen = std::collections::HashSet::new();
        let captures = match conversion {
            Some((old, new)) => self
                .journal
                .captures_for_note(old)
                .chain(self.journal.captures_for_note(new))
                .filter(|capture| {
                    seen.insert(capture.operation)
                        && self.journal.intent(capture.operation).is_none()
                        && capture.owner.belongs_to(old, new)
                })
                .cloned()
                .collect::<Vec<_>>(),
            None => self
                .journal
                .captures()
                .values()
                .filter(|capture| self.journal.intent(capture.operation).is_none())
                .cloned()
                .collect::<Vec<_>>(),
        };
        for capture in captures {
            self.check_stop()?;
            self.clean_captured(
                capture.operation,
                &capture.target,
                CapturedFile {
                    path: capture.slot,
                    stamp: capture.expected,
                },
                capture.owner,
            )?;
        }
        Ok(())
    }

    async fn retire_observation(&mut self, old: VaultObservation) -> Result<(), VaultError> {
        let relative = PathBuf::from(&old.path.relative);
        match self.read_retired_file(&relative) {
            Ok(Some(file)) if same_file(&old.file, &file.stamp) => {
                let Some(intent) = self.plan_withdrawal(&relative, &file.stamp, &old.note)? else {
                    return Ok(());
                };
                self.withdraw_bound(&intent, old).await
            }
            Ok(Some(_)) => {
                self.conflict(&relative, ConflictReason::ChangedWhilePublishing, None)?;
                self.forget_observation(old).await
            }
            Ok(None) => {
                self.forget_observation(old).await?;
                self.clear_disk_conflict(&relative)?;
                Ok(())
            }
            Err(error) if path_error(&error) => {
                self.conflict(&relative, ConflictReason::UnsafePath, None)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) async fn diverged(
        &mut self,
        relative: &Path,
        old: &VaultObservation,
        stamp: &FileStamp,
        source: &str,
        current: &VaultNote,
    ) -> Result<(), VaultError> {
        if let Ok(header) = carrier::inspect_header(source)
            && header
                .asserted_id
                .as_ref()
                .is_some_and(|claimed| claimed != &old.note)
        {
            return self.conflict(relative, ConflictReason::NameCollision, None);
        }
        if current.note.revision == old.revision
            || current.class != DocClass::EncryptedNote
            || !carrier::inspect(source).is_ok_and(|observed| {
                observed.class == DocClass::EncryptedNote
                    && observed
                        .asserted_id
                        .as_ref()
                        .is_none_or(|claimed| claimed == &old.note)
            })
        {
            return self.conflict(relative, ConflictReason::CanonicalDiverged, None);
        }
        let Ok(bytes) = carrier::materialize(&current.carrier, current.class, &current.note.note)
        else {
            return self.conflict(relative, ConflictReason::InvalidCarrier, None);
        };
        let target = Path::new(&old.path.relative);
        let slug = target
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or("note");
        let filename = carrier::conflict_filename(slug, &current.note.revision)?;
        let conflict = target.with_file_name(filename.as_str());
        let preferred = note_path(&current.folders, &current.slug).ok();
        let ancestors =
            published_ancestors(target, preferred.as_deref(), Some(old), current).to_vec();
        let copy = desired(current, ancestors.clone(), source.as_bytes());
        let copy_exists = if self.journal.has_conflict_copy(&conflict, &copy) {
            match self.read_disk(&conflict) {
                Ok(file) => file.is_some_and(|observed| observed.stamp.digest == copy.disk_digest),
                Err(error) if path_error(&error) => {
                    return self.conflict(relative, ConflictReason::UnsafePath, None);
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            false
        };
        if !copy_exists {
            match self.place(
                conflict.clone(),
                None,
                copy.clone(),
                PublishPurpose::ConflictCopy,
                None,
                source.as_bytes(),
            )? {
                Some((intent, Placement::Applied { captured, .. })) => {
                    self.journal.record_conflict_copy(&conflict, &copy)?;
                    self.finish_publication(intent, captured)?;
                }
                Some((_, Placement::Conflict(_))) => {
                    return self.conflict(relative, ConflictReason::NameCollision, Some(conflict));
                }
                None => return Ok(()),
            }
        }
        // Record the durable copy before replacing the divergent input.
        // A restart after that replacement can no longer infer the conflict.
        self.conflict(target, ConflictReason::CiphertextConflict, Some(conflict))?;
        // A moved input still owns its bytes until the copy and the
        // canonical publication are durable. Retire only that exact file.
        let (expected, retire) = if target == relative {
            (Some(stamp.clone()), None)
        } else {
            (None, Some((relative.to_owned(), stamp.clone())))
        };
        if Box::pin(self.place_note(
            target.to_owned(),
            current,
            ancestors,
            bytes,
            Some(old.clone()),
            expected,
            retire,
        ))
        .await?
        {
            // The input is now safe at its last witnessed name. A newer
            // canonical placement still needs normal pin and owner checks.
            if note_path(&current.folders, &current.slug).is_ok_and(|path| path != target) {
                self.deferred.insert(old.note.clone());
            }
        }
        Ok(())
    }

    pub(super) async fn apply_handoffs(
        &mut self,
        handoffs: &[VaultHandoff],
        changes: Option<&crate::watch::Dirty>,
    ) -> Result<bool, VaultError> {
        self.handoffs.conversion_sources.clear();
        self.handoffs.purge_paths.clear();
        let prior = std::mem::take(&mut self.handoffs.attempted);
        let dirty_keys = changes.filter(|_| !handoffs.is_empty()).map(|dirty| {
            dirty
                .paths
                .iter()
                .map(|path| watcher_key(path))
                .collect::<HashSet<PathBuf>>()
        });
        let mut converted = false;
        for handoff in handoffs {
            self.check_stop()?;
            // SQL reserves this portable name through the entire purge cut.
            if handoff.new_note.is_none() {
                self.handoffs
                    .purge_paths
                    .insert(handoff.observation.path.key.clone());
            }
            self.known.remove(&handoff.observation.path.key);
            let path = Path::new(&handoff.observation.path.relative);
            let path_key = watcher_key(path);
            self.handoffs
                .attempted
                .insert(path_key.clone(), handoff.purge_seq);
            // A blocked handoff needs new evidence, not another read of the
            // same file and CAS object on each idle poll.
            let moved_touched = dirty_keys.as_ref().is_some_and(|keys| {
                self.journal
                    .intents_for_note(&handoff.old_note)
                    .any(|intent| {
                        intent.target != path
                            && matches!(
                                &intent.action,
                                Action::Publish(action)
                                    if action.purpose == PublishPurpose::Note
                                        && action.desired.note == handoff.old_note
                            )
                            && watcher_key(&intent.target)
                                .ancestors()
                                .any(|p| keys.contains(p))
                    })
            });
            if prior.get(&path_key) == Some(&handoff.purge_seq)
                && dirty_keys
                    .as_ref()
                    .is_some_and(|keys| !path_key.ancestors().any(|p| keys.contains(p)))
                && !moved_touched
            {
                if let Some(new_note) = &handoff.new_note {
                    self.handoffs
                        .conversion_sources
                        .insert(new_note.note.clone(), path_key);
                }
                continue;
            }
            if let Some(new_note) = &handoff.new_note {
                if self.apply_conversion(handoff, path, &new_note.note).await?
                    == ConversionPublication::Pending
                {
                    self.handoffs
                        .conversion_sources
                        .insert(new_note.note.clone(), path_key);
                } else {
                    self.handoffs.attempted.remove(&path_key);
                    converted = true;
                }
            } else {
                self.withdraw_handoff(path, handoff)?;
            }
        }
        self.handoffs.conversion_paths =
            self.handoffs.conversion_sources.values().cloned().collect();
        Ok(converted)
    }

    pub(super) async fn displaced_owners(
        &self,
        stamp: &FileStamp,
    ) -> Result<Option<BTreeSet<NoteId>>, VaultError> {
        // Another client can convert the owner after this worker opened
        // the vault. Consult SQL only for a matching physical file.
        let prior = self
            .prior_displacements
            .by_file
            .get(&stamp.identity)
            .into_iter()
            .flatten()
            .map(Option::as_ref);
        let active = self.journal.intent_owners(stamp.identity);
        let mut owners = BTreeSet::new();
        for owner in prior.chain(active) {
            let Some(note) = owner else {
                return Ok(None);
            };
            if owners.insert(note.clone())
                && self
                    .store
                    .vault_is_purge_fenced(&self.config.context, &self.binding, note)
                    .await?
            {
                return Ok(None);
            }
        }
        Ok(Some(owners))
    }

    pub(super) async fn filter_handoffs(
        &mut self,
        path: &Path,
        stamp: &FileStamp,
        carrier: &NoteCarrier,
        claims: super::disk::Claims,
        bound_note: Option<&NoteId>,
    ) -> Result<Option<BTreeSet<NoteId>>, VaultError> {
        let locator = vault_path(path)?;
        // The SQL handoff can already be complete while a displaced inode
        // remains in recovery. A renamed file can also lose its ID header.
        if self.journal.has_capture_identity(stamp.identity) || claims.ambiguous {
            self.inventory_incomplete |= claims.purge;
            self.conflict(path, ConflictReason::ClaimedPurgedIdentity, None)?;
            return Ok(None);
        }
        let withdrawal = claims.first.as_ref().filter(|handoff| {
            handoff.new_note.is_none()
                && carrier
                    .asserted_id
                    .as_ref()
                    .is_none_or(|id| *id == handoff.old_note)
                && same_file(&handoff.observation.file, stamp)
        });
        // A retained move indexes its installed stage under the purged owner.
        // Wait for retirement before treating that inode as displaced.
        if let Some(handoff) = withdrawal
            && self.note_stage_blocked(&handoff.old_note, path, |stage| {
                same_file_content(stage, stamp)
            })?
        {
            self.inventory_incomplete = true;
            return Ok(None);
        }
        let Some(owners) = self.displaced_owners(stamp).await? else {
            self.inventory_incomplete |= claims.purge;
            self.conflict(path, ConflictReason::ClaimedPurgedIdentity, None)?;
            return Ok(None);
        };
        if let Some(handoff) = &claims.first {
            if withdrawal.is_some() {
                if !self.withdraw(path, stamp, &handoff.old_note)? {
                    self.inventory_incomplete = true;
                }
            } else if let Some(next) = &handoff.new_note
                && carrier.asserted_id.as_ref() == Some(&next.note)
                && carrier.class == DocClass::EncryptedNote
                && file_identity(&stamp.identity) != handoff.observation.file.identity
                && self.journal.intents_at(path).any(|intent| {
                    matches!(
                        &intent.action,
                        Action::Publish(action)
                            if action.purpose == PublishPurpose::Conversion
                                && !action.abandoned
                                && action.desired.note == next.note
                                && action
                                    .staged
                                    .as_ref()
                                    .is_some_and(|staged| same_file_content(staged, stamp))
                    )
                })
                && self
                    .journal
                    .conflicts()
                    .get(path.to_string_lossy().as_ref())
                    .is_some_and(|issue| super::disk::is_blocking_conflict(issue.reason))
            {
                // The installed encrypted successor is waiting on its own
                // conversion intent's displaced-slot conflict; keep that reason.
            } else {
                if handoff.new_note.is_none() {
                    self.inventory_incomplete = true;
                }
                self.conflict(path, ConflictReason::ClaimedPurgedIdentity, None)?;
            }
            return Ok(None);
        }
        if let Some(note) = carrier.asserted_id.as_ref()
            && bound_note != Some(note)
            && self
                .store
                .vault_is_purge_fenced(&self.config.context, &self.binding, note)
                .await?
        {
            self.conflict(path, ConflictReason::ClaimedPurgedIdentity, None)?;
            return Ok(None);
        }
        if self.has_prior_bindings
            && self
                .store
                .vault_candidate_is_quarantined(
                    &self.config.context,
                    &self.binding,
                    &locator,
                    &file_stamp(stamp),
                    carrier.asserted_id.as_ref(),
                )
                .await?
        {
            self.conflict(path, ConflictReason::ClaimedPurgedIdentity, None)?;
            return Ok(None);
        }
        Ok(Some(owners))
    }

    fn withdraw_handoff(&mut self, path: &Path, handoff: &VaultHandoff) -> Result<(), VaultError> {
        match self.read_retired_file(path) {
            Ok(Some(file)) if same_file(&handoff.observation.file, &file.stamp) => {
                let blocked = self.note_stage_blocked(&handoff.old_note, path, |stage| {
                    same_file_content(stage, &file.stamp)
                })?;
                if blocked || !self.withdraw(path, &file.stamp, &handoff.old_note)? {
                    self.inventory_incomplete = true;
                }
            }
            Ok(Some(_)) => {
                self.inventory_incomplete = true;
                self.conflict(path, ConflictReason::ClaimedPurgedIdentity, None)?;
            }
            Ok(None) => {
                if self
                    .journal
                    .conflicts()
                    .get(path.to_string_lossy().as_ref())
                    .is_some_and(|issue| {
                        (issue.reason == ConflictReason::ClaimedPurgedIdentity
                            && issue.preserved_path.is_none()
                            && !self.journal.blocks_input(path)
                            && !self.has_unresolved_purge_work(handoff))
                            || (issue.reason == ConflictReason::UnsafePath
                                && !self.journal.blocks_input(path))
                            || (issue.reason == ConflictReason::UnresolvedPublication
                                && issue.preserved_path.is_none()
                                && !self.journal.blocks_input(path)
                                && !self.has_unresolved_purge_work(handoff))
                    })
                {
                    self.clear_conflict(path)?;
                }
            }
            Err(error) if path_error(&error) => {
                self.inventory_incomplete = true;
                self.conflict(path, ConflictReason::UnsafePath, None)?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub(super) fn has_unresolved_purge_work(&self, handoff: &VaultHandoff) -> bool {
        self.has_unresolved_purge_work_excluding(handoff, None)
    }

    pub(super) fn has_unresolved_purge_work_excluding(
        &self,
        handoff: &VaultHandoff,
        exclude_intent: Option<ContentDigest>,
    ) -> bool {
        let former_path = Path::new(&handoff.observation.path.relative);
        let identity = handoff.observation.file.identity;
        let note = &handoff.old_note;
        let include = |intent: &Intent| exclude_intent.is_none_or(|id| intent.id != id);
        self.journal.intents_at(former_path).any(include)
            || self
                .journal
                .intents_for_note(note)
                .filter(|intent| include(intent))
                .any(|intent| match &intent.action {
                    Action::Publish(_) => true,
                    Action::Withdraw { owner, .. } => owner.owns_purge_note(note),
                })
            || self
                .journal
                .intents_with_identity(identity)
                .filter(|intent| include(intent))
                .any(|intent| match &intent.action {
                    Action::Withdraw { expected, .. } => {
                        file_identity(&expected.identity) == identity
                    }
                    Action::Publish(action) => action
                        .expected
                        .as_ref()
                        .is_some_and(|stamp| file_identity(&stamp.identity) == identity),
                })
            || self
                .journal
                .captures_for_key(former_path)
                .chain(self.journal.captures_with_identity(identity))
                .chain(
                    self.journal
                        .captures_for_note(note)
                        .filter(|capture| capture.owner.owns_purge_note(note)),
                )
                .any(|capture| capture.unlocated || !capture.parked)
    }

    async fn resolve_moved_note_intents(
        &mut self,
        handoff: &VaultHandoff,
        target: &Path,
        transfer_owner: &CaptureOwner,
    ) -> Result<bool, VaultError> {
        let moved: Vec<Intent> = self
            .journal
            .intents_for_note(&handoff.old_note)
            .filter(|intent| {
                intent.target != target
                    && matches!(
                        &intent.action,
                        Action::Publish(action)
                            if action.purpose == PublishPurpose::Note
                                && action.desired.note == handoff.old_note
                    )
            })
            .cloned()
            .collect();
        if moved.is_empty() {
            return Ok(true);
        }
        for mut intent in moved {
            self.check_stop()?;
            let Action::Publish(action) = &intent.action else {
                continue;
            };
            if action.abandoned {
                self.abandon_preparation_as(&mut intent, Some(transfer_owner.clone()))?;
                continue;
            }
            match publication::recover_published(self.vault, &intent) {
                Ok(Some(Placement::Applied { stamp, captured })) => {
                    self.confirm_installation(intent, stamp, captured, None, false)
                        .await?;
                }
                Ok(None) => {
                    if let Abandon::Active(preserved) =
                        self.abandon_preparation_as(&mut intent, Some(transfer_owner.clone()))?
                    {
                        self.conflict(
                            &intent.target,
                            ConflictReason::UnresolvedPublication,
                            preserved,
                        )?;
                    }
                }
                Ok(Some(Placement::Conflict(path))) => {
                    self.conflict(&intent.target, ConflictReason::ChangedWhilePublishing, path)?;
                }
                Err(error) if path_error(&error) => {
                    self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(!self
            .journal
            .intents_for_note(&handoff.old_note)
            .any(|intent| {
                intent.target != target
                    && matches!(
                        &intent.action,
                        Action::Publish(action)
                            if action.purpose == PublishPurpose::Note
                                && action.desired.note == handoff.old_note
                    )
            }))
    }

    pub(super) async fn apply_conversion(
        &mut self,
        handoff: &VaultHandoff,
        target: &Path,
        successor: &NoteId,
    ) -> Result<ConversionPublication, VaultError> {
        let transfer_owner =
            CaptureOwner::conversion(Some(handoff.old_note.clone()), successor.clone());
        // An unconfirmed move can leave another installed plaintext copy.
        // Resolve moved note intents directly before publishing the successor,
        // without requiring a full-vault inventory cut.
        if !self
            .resolve_moved_note_intents(handoff, target, &transfer_owner)
            .await?
        {
            return Ok(ConversionPublication::Pending);
        }
        let Some(current) = self
            .store
            .read_vault_note(&self.config.context, successor)
            .await?
        else {
            self.conflict(target, ConflictReason::UnresolvedPublication, None)?;
            return Ok(ConversionPublication::Pending);
        };
        if current.class != DocClass::EncryptedNote {
            self.conflict(target, ConflictReason::InvalidCarrier, None)?;
            return Ok(ConversionPublication::Pending);
        }
        let Ok(bytes) = carrier::materialize(&current.carrier, current.class, successor) else {
            self.conflict(target, ConflictReason::InvalidCarrier, None)?;
            return Ok(ConversionPublication::Pending);
        };
        let mut desired = desired(
            &current,
            handoff.observation.ancestors.clone(),
            bytes.as_bytes(),
        );
        desired.conversion_path = note_path(&current.folders, &current.slug).ok();
        // The worker may have replaced the source just before the writer
        // converted the previous binding, or previous conversion intents
        // may belong to superseded revisions or chained successors.
        let installed = self
            .journal
            .intents_at(target)
            .find(|intent| {
                matches!(&intent.action, Action::Publish(action)
                    if action.purpose == PublishPurpose::Note && !action.abandoned
                    && action.desired.note == handoff.old_note
                    && action.expected.as_ref().is_some_and(|old| same_file(&handoff.observation.file, old)))
            })
            .cloned();
        let mut current_conversion = self
            .journal
            .intents_at(target)
            .find(|intent| {
                matches!(&intent.action, Action::Publish(action)
                    if action.purpose == PublishPurpose::Conversion && !action.abandoned
                    && action.desired.same_revision_bytes(&desired))
            })
            .cloned();
        let mut prior_conversions: Vec<Intent> = self
            .journal
            .intents_at(target)
            .filter(|intent| {
                matches!(&intent.action, Action::Publish(action)
                    if action.purpose == PublishPurpose::Conversion
                    && (action.abandoned || !action.desired.same_revision_bytes(&desired)))
            })
            .cloned()
            .collect();
        let abandoned_notes: Vec<Intent> = self
            .journal
            .intents_at(target)
            .filter(|intent| {
                matches!(&intent.action, Action::Publish(action)
                    if action.purpose == PublishPurpose::Note && action.abandoned
                    && action.desired.note == handoff.old_note)
            })
            .cloned()
            .collect();
        let mut transfer = None;
        let mut applied_successor = None;
        let mut installed_expected = None;
        if let Some(mut intent) = installed {
            match publication::recover_published(self.vault, &intent) {
                Ok(Some(Placement::Applied { stamp, captured })) => {
                    transfer = Some((intent, captured));
                    installed_expected = Some(Some(stamp));
                }
                Ok(Some(Placement::Conflict(path))) => {
                    self.conflict(target, ConflictReason::ChangedWhilePublishing, path)?;
                    return Ok(ConversionPublication::Pending);
                }
                Ok(None) => {
                    match self.abandon_preparation_as(&mut intent, Some(transfer_owner.clone()))? {
                        Abandon::Done | Abandon::Recovered => {}
                        Abandon::ConflictRecorded => return Ok(ConversionPublication::Pending),
                        Abandon::Active(preserved) => {
                            self.conflict(
                                target,
                                ConflictReason::ChangedWhilePublishing,
                                preserved,
                            )?;
                            return Ok(ConversionPublication::Pending);
                        }
                    }
                }
                Err(error) if path_error(&error) => {
                    self.conflict(target, ConflictReason::UnsafePath, None)?;
                    return Ok(ConversionPublication::Pending);
                }
                Err(error) => return Err(error.into()),
            }
        }
        let expected = if let Some(expected) = installed_expected {
            expected
        } else {
            let mut applied_prior_idx = None;
            let mut applied_prior = None;
            for (idx, prior) in prior_conversions.iter().enumerate() {
                let Action::Publish(action) = &prior.action else {
                    unreachable!("selected a conversion publication");
                };
                if action.abandoned {
                    continue;
                }
                match publication::recover_published(self.vault, prior) {
                    Ok(Some(Placement::Applied { stamp, captured })) => {
                        applied_prior_idx = Some(idx);
                        applied_prior = Some((stamp, captured));
                        break;
                    }
                    Ok(Some(Placement::Conflict(path))) => {
                        self.conflict(target, ConflictReason::ChangedWhilePublishing, path)?;
                        return Ok(ConversionPublication::Pending);
                    }
                    Ok(None) => {}
                    Err(error) if path_error(&error) => {
                        self.conflict(target, ConflictReason::UnsafePath, None)?;
                        return Ok(ConversionPublication::Pending);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if let (Some(idx), Some((stamp, captured))) = (applied_prior_idx, applied_prior) {
                let prior = prior_conversions.remove(idx);
                transfer = Some((prior, captured));
                Some(stamp)
            } else if let Some(current) = &current_conversion {
                let Action::Publish(action) = &current.action else {
                    unreachable!("selected a conversion publication");
                };
                let expected = action.expected.clone();
                match publication::recover_published(self.vault, current) {
                    Ok(Some(Placement::Applied { stamp, captured })) => {
                        applied_successor = Some((current.clone(), stamp, captured));
                        None
                    }
                    Ok(Some(Placement::Conflict(path))) => {
                        self.conflict(target, ConflictReason::ChangedWhilePublishing, path)?;
                        return Ok(ConversionPublication::Pending);
                    }
                    Ok(None) => expected,
                    Err(error) if path_error(&error) => {
                        self.conflict(target, ConflictReason::UnsafePath, None)?;
                        return Ok(ConversionPublication::Pending);
                    }
                    Err(error) => return Err(error.into()),
                }
            } else if let Some(prior) = prior_conversions.first() {
                let Action::Publish(action) = &prior.action else {
                    unreachable!("selected a conversion publication");
                };
                action.expected.clone()
            } else {
                match self.read_disk(target) {
                    Ok(Some(file)) if same_file(&handoff.observation.file, &file.stamp) => {
                        Some(file.stamp)
                    }
                    Ok(Some(_)) => {
                        self.conflict(target, ConflictReason::ChangedWhilePublishing, None)?;
                        return Ok(ConversionPublication::Pending);
                    }
                    Ok(None) => {
                        self.conflict(target, ConflictReason::UnresolvedPublication, None)?;
                        return Ok(ConversionPublication::Pending);
                    }
                    Err(error) if path_error(&error) => {
                        self.conflict(target, ConflictReason::UnsafePath, None)?;
                        return Ok(ConversionPublication::Pending);
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        };
        // An intermediate file can reappear after the successor was planned.
        // Persist its verified stamp before retiring the only witness to it.
        if transfer.is_some()
            && let Some(plan) = &mut current_conversion
            && let Action::Publish(action) = &mut plan.action
            && action.expected != expected
        {
            action.expected.clone_from(&expected);
            self.journal.save_intent(plan)?;
        } else if applied_successor.is_none()
            && (transfer.is_some() || !prior_conversions.is_empty())
            && current_conversion.is_none()
        {
            // Persist the successor conversion plan carrying the transferred
            // expected stamp before retiring any prior intent.
            if !self.publication_path_allowed(target)? {
                return Ok(ConversionPublication::Pending);
            }
            publication::plan(
                &mut self.journal,
                target.to_owned(),
                expected.clone(),
                desired.clone(),
                PublishPurpose::Conversion,
                None,
            )?;
        }
        if let Some((prior, captured)) = transfer {
            // Attribute transferred plaintext/chained captures to the current
            // successor so cleanup tracking holds across A -> B -> C and RPC replays.
            self.finish_publication_as(prior, captured, Some(transfer_owner.clone()))?;
        }
        for mut prior in prior_conversions.into_iter().chain(abandoned_notes) {
            match self.abandon_preparation_as(&mut prior, Some(transfer_owner.clone()))? {
                Abandon::Done | Abandon::Recovered => {}
                Abandon::ConflictRecorded => return Ok(ConversionPublication::Pending),
                Abandon::Active(preserved) => {
                    self.conflict(target, ConflictReason::UnresolvedPublication, preserved)?;
                    return Ok(ConversionPublication::Pending);
                }
            }
        }
        if let Some((intent, stamp, captured)) = applied_successor {
            return self
                .finish_conversion_handoff(handoff, intent, stamp, captured)
                .await;
        }
        let Some((intent, Placement::Applied { stamp, captured })) = self.place(
            target.to_owned(),
            expected,
            desired,
            PublishPurpose::Conversion,
            None,
            bytes.as_bytes(),
        )?
        else {
            return Ok(ConversionPublication::Pending);
        };
        self.finish_conversion_handoff(handoff, intent, stamp, captured)
            .await
    }

    async fn finish_conversion_handoff(
        &mut self,
        handoff: &VaultHandoff,
        intent: Intent,
        stamp: FileStamp,
        captured: Option<CapturedFile>,
    ) -> Result<ConversionPublication, VaultError> {
        let Action::Publish(action) = &intent.action else {
            unreachable!("conversion uses a publication intent");
        };
        let desired = &action.desired;
        let observation = VaultObservation {
            note: desired.note.clone(),
            revision: desired.revision.clone(),
            path: vault_path(&intent.target)?,
            ancestors: desired.ancestors.clone(),
            file: file_stamp(&stamp),
            carrier_digest: desired.carrier_digest,
        };
        // Mint-and-Purge hands the checked path to the new ID. Remember
        // the canonical placement it had at conversion so equivalent
        // changes or a seed cannot immediately move the replacement.
        if let Some(canonical) = &desired.conversion_path
            && *canonical != intent.target
        {
            self.journal.remember_conversion(
                &desired.note,
                &ConversionName {
                    published: intent.target.clone(),
                    canonical: canonical.clone(),
                },
            )?;
        }
        let successor = observation.note.clone();
        // Promote any pre-existing or intermediate-hop cleanup records for the
        // replaced note before SQL retires the handoff so chained RPC replays
        // keep tracking cleanup under the current successor while preserving
        // the origin note for purge handoffs.
        self.journal.clear_conversion_name(&handoff.old_note)?;
        self.clear_move_claims(&handoff.old_note)?;
        self.promote_conversion_cleanup(&handoff.old_note, &successor)?;
        match self
            .store
            .complete_vault_handoff(
                self.config.context.clone(),
                &self.binding,
                handoff.clone(),
                observation.clone(),
            )
            .await
        {
            Ok(()) => {}
            Err(PortError::Domain(_)) => {
                // A later canonical change can replace the handoff while
                // this publication is in flight. Keep the intent for replay.
                self.conflict(&intent.target, ConflictReason::UnresolvedPublication, None)?;
                return Ok(ConversionPublication::Pending);
            }
            Err(error) => return Err(error.into()),
        }
        self.known.insert(observation.path.key.clone(), observation);
        self.finish_publication_as(
            intent,
            captured,
            Some(CaptureOwner::conversion(
                Some(handoff.old_note.clone()),
                successor.clone(),
            )),
        )?;
        Ok(if self.has_pending_cleanup(&handoff.old_note, &successor) {
            ConversionPublication::CleanupPending
        } else {
            ConversionPublication::Complete
        })
    }

    // The disk can have changed since SQL acknowledged installation. A
    // later valid ciphertext edit is still a valid conversion destination.
    pub(super) fn encrypted_destination(
        &mut self,
        path: &Path,
        note: &NoteId,
    ) -> Result<bool, VaultError> {
        match self.read_disk(path) {
            Ok(Some(file)) => Ok(super::disk::markdown(&file)
                .ok()
                .and_then(|text| carrier::inspect(text).ok())
                .is_some_and(|carrier| {
                    carrier.class == DocClass::EncryptedNote
                        && carrier.asserted_id.as_ref().is_none_or(|id| id == note)
                })),
            Ok(None) => Ok(false),
            Err(error) if path_error(&error) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    // A later edit belongs to the installed binding. Once the SQL stamp
    // proves installation, never retry the write underneath that edit.
    // Return false only if this publication has no matching confirmation.
    pub(super) async fn recover_confirmed(&mut self, intent: &Intent) -> Result<bool, VaultError> {
        let Action::Publish(action) = &intent.action else {
            return Ok(false);
        };
        if action.staged.is_none() {
            return Ok(false);
        }
        let Some(installed) = self
            .store
            .vault_observation_for(&self.config.context, &self.binding, &action.desired.note)
            .await?
        else {
            return Ok(false);
        };
        self.recover_observed_installation(intent, &installed, None)
    }

    fn recover_observed_installation(
        &mut self,
        intent: &Intent,
        installed: &VaultObservation,
        owner_override: Option<CaptureOwner>,
    ) -> Result<bool, VaultError> {
        let Action::Publish(action) = &intent.action else {
            return Ok(false);
        };
        let desired = &action.desired;
        let Some(stage) = &action.staged else {
            return Ok(false);
        };
        if installed.note != desired.note
            || installed.revision != desired.revision
            || intent.target != Path::new(&installed.path.relative)
            || !same_file(&installed.file, stage)
        {
            return Ok(false);
        }
        let Some(slot) = self.replay_slot_or_conflict(intent)? else {
            return Ok(true);
        };
        // Keep the plaintext witness until the conversion has a valid
        // encrypted destination. An absent path cannot authorize cleanup.
        if action.purpose == PublishPurpose::Conversion
            && !self.encrypted_destination(&intent.target, &desired.note)?
        {
            let reason = ConflictReason::UnresolvedPublication;
            match publication::capture_if_changed(self.vault, &slot, stage) {
                Ok(path) => self.publication_conflict(intent, reason, path)?,
                Err(error) if path_error(&error) => self.conflict(&intent.target, reason, None)?,
                Err(error) => return Err(error.into()),
            }
            return Ok(true);
        }
        match publication::recover_installation(
            self.vault,
            stage.clone(),
            action.expected.as_ref(),
            &slot,
        ) {
            Ok(Placement::Applied { captured, .. }) => {
                let clear_quarantine = matches!(
                    self.vault.check_stamp(&intent.target, Some(stage)),
                    Ok(crate::filesystem::StampMatch::Matched)
                );
                self.finish_publication_inner(
                    intent.clone(),
                    captured,
                    owner_override,
                    clear_quarantine,
                )?;
            }
            Ok(Placement::Conflict(path)) => {
                self.conflict(&intent.target, ConflictReason::ChangedWhilePublishing, path)?
            }
            Err(error) if path_error(&error) => {
                self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(true)
    }

    pub(super) async fn recover_publications(
        &mut self,
        handoffs: &[VaultHandoff],
    ) -> Result<(), VaultError> {
        // Directory enumeration can return a withdrawal before the publication
        // that owns it. Leave those withdrawals to finish_publication, even
        // when the destination still needs conflict resolution.
        let handoffs_by_target: HashMap<&Path, &VaultHandoff> = handoffs
            .iter()
            .map(|handoff| (Path::new(&handoff.observation.path.relative), handoff))
            .collect();
        let intents: Vec<_> = self.journal.intents().cloned().collect();
        for mut intent in intents {
            self.check_stop()?;
            let Action::Publish(action) = &intent.action else {
                continue;
            };
            let desired = &action.desired;
            let target_handoff = handoffs_by_target.get(intent.target.as_path()).copied();
            if action.purpose == PublishPurpose::Conversion
                && target_handoff.is_some_and(|handoff| handoff.new_note.is_some())
            {
                continue;
            }
            if action.abandoned {
                self.abandon_intent(&mut intent).await?;
                continue;
            }
            match publication::recover_published(self.vault, &intent) {
                Ok(Some(Placement::Applied { stamp, captured })) => {
                    if action.purpose == PublishPurpose::ConflictCopy {
                        self.journal.record_conflict_copy(&intent.target, desired)?;
                    } else {
                        let expected = self
                            .store
                            .vault_observation_for(
                                &self.config.context,
                                &self.binding,
                                &desired.note,
                            )
                            .await?;
                        self.confirm_installation(intent, stamp, captured, expected, true)
                            .await?;
                        continue;
                    }
                    self.finish_publication(intent, captured)?;
                }
                Ok(None) => {
                    if action.purpose != PublishPurpose::ConflictCopy
                        && self.recover_confirmed(&intent).await?
                    {
                        continue;
                    }
                    let empty =
                        publication::is_empty_preparation(self.vault, &self.journal, &intent)
                            .and_then(|empty| {
                                if empty {
                                    Ok(true)
                                } else {
                                    self.is_empty_staged_move(&intent)
                                }
                            });
                    match empty {
                        Ok(true) => {
                            self.abandon_intent(&mut intent).await?;
                            continue;
                        }
                        Ok(false) => {}
                        Err(error) if path_error(&error) => {
                            self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    }
                    // Admit any intervening editor save against the original
                    // SQL base before the seed or conversion acts on the file.
                    if action.purpose == PublishPurpose::Note && action.expected.is_some() {
                        let (note, revision) =
                            (action.desired.note.clone(), action.desired.revision.clone());
                        let Abandon::Active(preserved) = self.abandon_intent(&mut intent).await?
                        else {
                            continue;
                        };
                        let still_live_target = self
                            .store
                            .vault_note_head(&self.config.context, &note)
                            .await?
                            .is_some_and(|head| head.revision == revision)
                            && match publication::read_slot(self.vault, &intent.target) {
                                Ok(publication::SlotRead::File(_)) => true,
                                Ok(
                                    publication::SlotRead::Absent
                                    | publication::SlotRead::Unreadable,
                                ) => false,
                                Err(error) if path_error(&error) => {
                                    self.conflict(
                                        &intent.target,
                                        ConflictReason::UnsafePath,
                                        None,
                                    )?;
                                    continue;
                                }
                                Err(error) => return Err(error.into()),
                            };
                        if !still_live_target {
                            self.conflict(
                                &intent.target,
                                ConflictReason::UnresolvedPublication,
                                preserved,
                            )?;
                        } else if let Some(path) = preserved {
                            self.restore_blocking_slot_path(&intent.target, path)?;
                        }
                        continue;
                    }
                    let desired = &action.desired;
                    // The seed checks same-revision destinations in materialize
                    // once the current placement and room pin are known.
                    let latest = self
                        .store
                        .vault_note_head(&self.config.context, &desired.note)
                        .await?;
                    let orphan_conversion =
                        action.purpose == PublishPurpose::Conversion && target_handoff.is_none();
                    if orphan_conversion
                        || latest.is_none_or(|head| head.revision != desired.revision)
                    {
                        // A superseded or purged conversion intent may hold the
                        // only witness for a replaced plaintext file at target.
                        // Transfer that witness to a durable withdrawal first.
                        if action.purpose == PublishPurpose::Conversion
                            && let Some(handoff) =
                                target_handoff.filter(|handoff| handoff.new_note.is_none())
                            && let Some(expected) = action.expected.as_ref()
                            && !same_file(&handoff.observation.file, expected)
                            && self
                                .plan_withdrawal(&intent.target, expected, &handoff.old_note)?
                                .is_none()
                        {
                            continue;
                        }
                        if let Abandon::Active(preserved) = self.abandon_intent(&mut intent).await?
                        {
                            self.conflict(
                                &intent.target,
                                ConflictReason::UnresolvedPublication,
                                preserved,
                            )?;
                        }
                    } else if self.recover_stage_if_missing(&mut intent)?
                        && let Action::Publish(action) = &intent.action
                        && action.expected.is_none()
                        && action.staged.is_some()
                    {
                        let has_blocking = self
                            .journal
                            .conflicts()
                            .get(intent.target.to_string_lossy().as_ref())
                            .is_some_and(|issue| super::disk::is_blocking_conflict(issue.reason));
                        if has_blocking {
                            match publication::stage_status(self.vault, &intent) {
                                Ok(publication::StageStatus::Unapplied) => {
                                    let Some(slot) = self.replay_slot_or_conflict(&intent)? else {
                                        continue;
                                    };
                                    let own_reason = self
                                        .journal
                                        .conflicts()
                                        .get(intent.target.to_string_lossy().as_ref())
                                        .filter(|issue| {
                                            issue
                                                .preserved_path
                                                .as_ref()
                                                .and_then(|saved| saved.file_name())
                                                == slot.file_name()
                                        })
                                        .map(|issue| issue.reason);
                                    if let Some(reason) = own_reason {
                                        let sole_intent = self
                                            .journal
                                            .intents_at(&intent.target)
                                            .all(|other| other.id == intent.id);
                                        if sole_intent
                                            && matches!(
                                                reason,
                                                ConflictReason::ChangedWhilePublishing
                                                    | ConflictReason::UnresolvedPublication
                                            )
                                        {
                                            // Only the sole verified stage can clear its own
                                            // blocking slot conflict.
                                            self.clear_conflict(&intent.target)?;
                                        } else {
                                            self.revoke_retired_slot(&intent)?;
                                        }
                                    }
                                }
                                Ok(publication::StageStatus::Active(None)) => {
                                    self.revoke_missing_slot(&intent)?;
                                }
                                Ok(publication::StageStatus::Active(Some(path))) => {
                                    self.restore_blocking_slot_path(&intent.target, path)?;
                                }
                                Err(error) if path_error(&error) => {}
                                Err(error) => return Err(error.into()),
                            }
                        }
                    }
                }
                Ok(Some(Placement::Conflict(path))) => {
                    self.conflict(&intent.target, ConflictReason::ChangedWhilePublishing, path)?;
                }
                Err(error) if path_error(&error) => {
                    self.conflict(&intent.target, ConflictReason::UnsafePath, None)?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        // Take a fresh snapshot after publications have retired their children
        // and any inactive targets have been scheduled for withdrawal.
        let withdrawals = self.journal.independent_withdrawals();
        for intent in withdrawals {
            self.check_stop()?;
            self.recover_withdrawal(&intent).await?;
        }
        Ok(())
    }
}

fn published_ancestors<'a>(
    target: &Path,
    preferred: Option<&Path>,
    previous: Option<&'a VaultObservation>,
    current: &'a VaultNote,
) -> &'a [FolderId] {
    if let Some(old) = previous
        && Path::new(&old.path.relative) == target
        && preferred.is_none_or(|pref| pref != target)
    {
        &old.ancestors
    } else {
        &current.ancestors
    }
}

fn desired(current: &VaultNote, ancestors: Vec<FolderId>, bytes: &[u8]) -> DesiredFile {
    DesiredFile {
        note: current.note.note.clone(),
        revision: current.note.revision.clone(),
        ancestors,
        carrier_digest: current.carrier_digest,
        disk_digest: digest(bytes),
        conversion_path: None,
    }
}

fn observation(
    current: &VaultNote,
    target: &Path,
    ancestors: &[FolderId],
    stamp: &FileStamp,
) -> Result<VaultObservation, VaultError> {
    Ok(VaultObservation {
        note: current.note.note.clone(),
        revision: current.note.revision.clone(),
        path: vault_path(target)?,
        ancestors: ancestors.to_vec(),
        file: file_stamp(stamp),
        carrier_digest: current.carrier_digest,
    })
}
