use std::collections::BTreeSet;

use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{NoteId, SpaceSeq},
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
                    EntityId::Folder(folder)
                        if matches!(
                            change.kind,
                            ChangeKind::Move
                                | ChangeKind::Rename
                                | ChangeKind::Restore
                                | ChangeKind::Trash
                        ) =>
                    {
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
                let folders: Vec<_> = folders.into_iter().collect();
                for chunk in folders.chunks(usize::from(PAGE)) {
                    let mut after_note = None;
                    loop {
                        self.check_stop()?;
                        let subtree = self
                            .store
                            .vault_note_ids_below_folders(
                                &self.config.context,
                                chunk,
                                after_note.as_ref(),
                                PAGE,
                            )
                            .await?;
                        if subtree.is_empty() {
                            break;
                        }
                        let done = subtree.len() < usize::from(PAGE);
                        after_note = subtree.last().map(|(note, _)| note.clone());
                        for (note, class) in subtree {
                            if class == DocClass::Skill {
                                if !abilities.contains(&note) {
                                    self.sync_changed_ability(&note).await?;
                                }
                            } else if !notes.contains(&note) {
                                self.sync_changed_note(&note).await?;
                            }
                        }
                        if done {
                            break;
                        }
                    }
                }
            }
            self.advance(page.safe_ack_end).await?;
            if page.complete {
                return Ok(true);
            }
            after = page.next;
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
        self.advance(cutoff).await?;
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
            if !self.room_pinned(&note).await? {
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
