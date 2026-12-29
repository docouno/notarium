use std::collections::{BTreeSet, HashSet, VecDeque};

use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{FolderId, NoteId, SpaceSeq},
    ports::{ChangeKind, ChangeRead, ChangeReadResult, EntityId, PageLimit},
    receipt::ChangeCursor,
};

use super::{PAGE, VaultError, Worker};

impl Worker<'_> {
    pub(super) async fn read_changes(&mut self) -> Result<bool, VaultError> {
        let through = self.store.vault_head(&self.config.context).await?;
        let mut after = ChangeCursor {
            scope: self.binding.scope.clone(),
            after: self.binding.cursor,
        };
        if after.after == through {
            return Ok(true);
        }
        // A Space descriptor can change even when class filtering hides
        // its UserDoc event. Check once before acknowledging this range.
        self.reserved
            .refresh_schema(self.vault, &self.store, &self.config.context)
            .await?;
        loop {
            self.check_stop()?;
            let result = self
                .store
                .read_changes(
                    self.config.context.clone(),
                    ChangeRead::Log {
                        after,
                        through,
                        limit: PageLimit::new(200)?,
                    },
                )
                .await;
            let page = match result {
                Ok(ChangeReadResult::Log(page)) => page,
                Ok(ChangeReadResult::Seed(_)) => return Err(invalid_cutoff()),
                Err(error) if needs_seed(&error) => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            let mut notes = BTreeSet::new();
            let mut folders = BTreeSet::new();
            let mut abilities = BTreeSet::new();
            for change in page.changes {
                match change.entity {
                    EntityId::Note(note) => {
                        if change.class.is_none_or(|class| class == DocClass::Skill) {
                            abilities.insert(note.clone());
                        }
                        if change.class.is_none_or(allowed_class)
                            && !(change.kind == ChangeKind::Edit
                                && self.confirmed_edits.get(&note).is_some_and(
                                    |(revision, seq)| {
                                        revision == &change.revision && change.cursor.after == *seq
                                    },
                                ))
                        {
                            notes.insert(note);
                        }
                    }
                    EntityId::Folder(folder) if change.folder_effects.physical_path_changed => {
                        folders.insert(folder);
                    }
                    _ => {}
                }
            }
            for note in &notes {
                self.sync_changed_note(note).await?;
            }
            for ability in &abilities {
                self.sync_changed_ability(ability).await?;
            }
            if !folders.is_empty() {
                let direct_notes: HashSet<NoteId> = notes.into_iter().collect();
                let direct_abilities: HashSet<NoteId> = abilities.into_iter().collect();
                let mut visited_folders: HashSet<FolderId> = HashSet::with_capacity(folders.len());
                let mut queue: VecDeque<FolderId> = VecDeque::with_capacity(folders.len());
                for folder in folders {
                    if visited_folders.insert(folder.clone()) {
                        queue.push_back(folder);
                    }
                }
                while let Some(folder) = queue.pop_front() {
                    let mut after_note: Option<NoteId> = None;
                    loop {
                        self.check_stop()?;
                        let page_notes = self
                            .store
                            .vault_folder_notes(
                                &self.config.context,
                                &folder,
                                after_note.as_ref(),
                                PAGE,
                            )
                            .await?;
                        if page_notes.is_empty() {
                            break;
                        }
                        let done = page_notes.len() < usize::from(PAGE);
                        after_note = page_notes.last().map(|(note, _)| note.clone());
                        for (note, class) in page_notes {
                            if class == DocClass::Skill {
                                if self.config.owned_abilities.binary_search(&note).is_ok()
                                    && !direct_abilities.contains(&note)
                                {
                                    self.sync_changed_ability(&note).await?;
                                }
                            } else if !direct_notes.contains(&note) {
                                self.sync_changed_note(&note).await?;
                            }
                        }
                        if done {
                            break;
                        }
                    }
                    let mut after_folder: Option<FolderId> = None;
                    loop {
                        self.check_stop()?;
                        let children = self
                            .store
                            .vault_folder_children(
                                &self.config.context,
                                &folder,
                                after_folder.as_ref(),
                                PAGE,
                            )
                            .await?;
                        if children.is_empty() {
                            break;
                        }
                        let done = children.len() < usize::from(PAGE);
                        after_folder = children.last().cloned();
                        for child in children {
                            if visited_folders.insert(child.clone()) {
                                queue.push_back(child);
                            }
                        }
                        if done {
                            break;
                        }
                    }
                }
                // An empty canonical folder whose name collided with a waiting
                // local file (e.g. folder `manual.md` blocking file `manual.md`)
                // yields zero child notes; release parked path waiters once on
                // any physical folder change so blocked imports retry promptly.
                self.release_all_path_waiters();
            }
            self.advance(page.safe_ack_end).await?;
            if page.complete {
                return Ok(true);
            }
            after = page.next;
        }
    }

    fn release_all_path_waiters(&mut self) {
        self.resolved_folders.clear();
        if self.waiting_for_path.is_empty() {
            return;
        }
        let keys: Vec<String> = self.waiting_for_path.keys().cloned().collect();
        for key in keys {
            let notes = self.release_waiters(&key);
            self.deferred.extend(notes);
        }
    }

    async fn sync_changed_note(&mut self, note: &NoteId) -> Result<(), VaultError> {
        self.check_stop()?;
        // Retry a blocked conversion on changes to its successor.
        // Unrelated commits cannot change a witnessed purge file.
        if let Some(source) = self.handoffs.conversion_sources.get(note) {
            self.handoffs.attempted.remove(source);
            self.handoffs.through = None;
            return Ok(());
        }
        self.materialize(note).await
    }

    async fn sync_changed_ability(&mut self, ability: &NoteId) -> Result<(), VaultError> {
        self.check_stop()?;
        if self.config.owned_abilities.binary_search(ability).is_ok() {
            self.reserved
                .sync_ability(self.vault, &self.store, &self.config.context, ability)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn seed(&mut self) -> Result<bool, VaultError> {
        self.names_dirty |= !self.unpublished_names.is_empty();
        self.unpublished_names.clear();
        // A page carries IDs only. Materialize rechecks the current head and
        // authority one file at a time. Replay from the pre-scan cutoff to
        // cover changes behind the keyset cursor while the scan was running.
        let cutoff = self.store.vault_head(&self.config.context).await?;
        let mut after = None;
        loop {
            self.check_stop()?;
            let page = self
                .store
                .vault_publication_ids(&self.config.context, &self.binding, after.as_ref(), PAGE)
                .await?;
            if page.is_empty() {
                break;
            }
            after = page.last().cloned();
            for id in page {
                self.check_stop()?;
                self.materialize(&id).await?;
            }
        }
        self.reserved
            .retain_abilities(self.vault, &self.config.owned_abilities)?;
        self.reserved
            .sync_schema(self.vault, &self.store, &self.config.context)
            .await?;
        for ability in &self.config.owned_abilities {
            self.check_stop()?;
            self.reserved
                .sync_ability(self.vault, &self.store, &self.config.context, ability)
                .await?;
        }
        let cursor_advanced = cutoff > self.binding.cursor;
        self.advance(cutoff).await?;
        // A concurrent empty-folder rename/deletion between `reconcile_disk`
        // and `seed()` advances `vault_head()` without changing any notes or
        // abilities; wake parked path waiters so `reconcile_all` / the next
        // dirty pass retries them even when `read_changes()` starts at `cutoff`.
        if cursor_advanced {
            self.release_all_path_waiters();
        }
        self.read_changes().await
    }

    async fn advance(&mut self, next: SpaceSeq) -> Result<(), VaultError> {
        if next > self.binding.cursor {
            self.store
                .advance_vault_cursor(
                    self.config.context.clone(),
                    &self.binding,
                    self.binding.cursor,
                    next,
                )
                .await?;
            self.binding.cursor = next;
        }
        Ok(())
    }

    pub(super) async fn resume_deferred(&mut self) -> Result<bool, VaultError> {
        let mut attempted = false;
        for note in self.deferred.clone() {
            self.check_stop()?;
            // Disk admission owns the retry until it releases this note.
            if !self.deferred_disk.contains_key(&note) && !self.room_pinned(&note).await? {
                attempted = true;
                self.materialize(&note).await?;
            }
        }
        if self.check_renames && !self.git_busy() {
            attempted = true;
            self.check_renames = false;
            self.resolve_rename_cycles().await?;
        }
        Ok(attempted)
    }
}

fn allowed_class(class: DocClass) -> bool {
    matches!(class, DocClass::UserDoc | DocClass::EncryptedNote)
}

fn invalid_cutoff() -> VaultError {
    DomainError::validation(ValidationReason::InvalidCutoff).into()
}

fn needs_seed(error: &PortError) -> bool {
    matches!(error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
        if matches!(diagnostic.reason, ValidationReason::PurgeResync | ValidationReason::CursorStale))
}
