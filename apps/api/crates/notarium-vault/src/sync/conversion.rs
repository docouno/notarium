//! Local conversion admission saves the exact request in private storage.
//! The canonical writer owns the handoff once the command commits.

use std::path::{Path, PathBuf};

use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{CommitEffect, PortError, ValidationReason},
    ids::{CommandKey, ContentDigest, LeaseEpoch, LineageEpoch, NoteId, PrincipalId, RevisionId},
    model::HistoryScope,
    ports::{Committed, MintAndPurge, MintAndPurgeResult, Mutation, NoteWritePort, Preconditions},
    receipt::CommandIdentity,
};
use serde::{Deserialize, Serialize};

use super::{Conversion, ConversionPublication, VaultError, Worker};
use crate::{
    carrier,
    filesystem::{FileStamp, GitBusy, path_error},
    journal::{Action, ConflictReason, PublishPurpose},
    paths::{digest, same_file},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingMint {
    pub key: CommandKey,
    scope: HistoryScope,
    actor: PrincipalId,
    hash: ContentDigest,

    old: NoteId,
    new: NoteId,
    base: RevisionId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    requested_slug: Option<String>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    revision: Option<RevisionId>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    lease: Option<LeaseEpoch>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    lineage: Option<LineageEpoch>,
    target: PathBuf,
    old_file: FileStamp,
    cipher_digest: ContentDigest,
}

impl PendingMint {
    fn request(&self, encrypted_carrier: String) -> Mutation<MintAndPurge> {
        Mutation {
            identity: CommandIdentity {
                scope: self.scope.clone(),
                actor: self.actor.clone(),
                key: self.key.clone(),
                hash: self.hash,
            },
            preconditions: Preconditions {
                revision: self.revision.clone(),
                lease: self.lease,
                lineage: self.lineage,
                schema_revision: None,
                ability_scope: None,
            },
            input: MintAndPurge {
                old_note: self.old.clone(),
                expected_revision: self.base.clone(),
                new_note: self.new.clone(),
                new_slug: self.requested_slug.clone(),
                encrypted_carrier,
            },
        }
    }

    fn same_request(&self, request: &Mutation<MintAndPurge>) -> bool {
        let saved = self.request(String::new());
        saved.identity == request.identity
            && saved.preconditions == request.preconditions
            && saved.input.old_note == request.input.old_note
            && saved.input.new_note == request.input.new_note
            && saved.input.new_slug == request.input.new_slug
            && saved.input.expected_revision == request.input.expected_revision
            && self.cipher_digest == digest(request.input.encrypted_carrier.as_bytes())
    }
}

impl Worker<'_> {
    pub(super) async fn convert(
        &mut self,
        request: Mutation<MintAndPurge>,
    ) -> Result<Conversion, VaultError> {
        self.check_stop()?;
        if request.input.encrypted_carrier.len() > crate::publication::MAX_NOTE_BYTES {
            return Err(DomainError::validation(ValidationReason::InvalidRange).into());
        }
        self.binding.scope.check(&request.identity.scope)?;
        if request.input.old_note == request.input.new_note {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        if let Some(slug) = &request.input.new_slug {
            notarium_syntax::unicode::PortableFilename::note_slug(slug)?;
            if notarium_syntax::ability::is_folder_cover_slug(slug) {
                return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
            }
        }
        // Only edit_note accepts a schema precondition, and mint_and_purge
        // rejects ability_scope. Do not stage a conversion that could be
        // replayed without the caller's condition.
        if request.preconditions.schema_revision.is_some()
            || request.preconditions.ability_scope.is_some()
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let previous = self
            .store
            .vault_observation_for(&self.config.context, &self.binding, &request.input.old_note)
            .await?;
        let saved = self.journal.mint(&request.identity.key)?;
        if saved
            .as_ref()
            .is_some_and(|item| !item.same_request(&request))
        {
            return Err(DomainError::IdempotencyKeyReused.into());
        }
        if saved.is_none()
            && request.input.new_slug.is_none()
            && let Some(head) = self
                .store
                .vault_note_head(&self.config.context, &request.input.old_note)
                .await?
            && (head.folder_page || notarium_syntax::ability::is_folder_cover_slug(&head.slug))
        {
            return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
        }
        // During checkout only a committed receipt may be read. Leave
        // even an interrupted preparation untouched until the lock clears.
        let busy = self.git_busy();
        let prepared = if let Some(saved) = saved
            && !busy
        {
            saved
        } else if let Some(previous) = previous
            && !busy
        {
            let target = PathBuf::from(&previous.path.relative);
            let file = self
                .read_disk(&target)?
                .ok_or(VaultError::ConversionConflict)?;
            if previous.revision != request.input.expected_revision
                || !same_file(&previous.file, &file.stamp)
            {
                return Err(VaultError::ConversionConflict);
            }
            carrier::materialize(
                &request.input.encrypted_carrier,
                DocClass::EncryptedNote,
                &request.input.new_note,
            )?;
            let prepared = PendingMint {
                key: request.identity.key.clone(),
                scope: request.identity.scope.clone(),
                actor: request.identity.actor.clone(),
                hash: request.identity.hash,

                old: request.input.old_note.clone(),
                new: request.input.new_note.clone(),
                base: request.input.expected_revision.clone(),
                requested_slug: request.input.new_slug.clone(),
                revision: request.preconditions.revision.clone(),
                lease: request.preconditions.lease,
                lineage: request.preconditions.lineage,
                target,
                old_file: file.stamp,
                cipher_digest: digest(request.input.encrypted_carrier.as_bytes()),
            };
            self.journal
                .save_mint(&prepared, &request.input.encrypted_carrier)?;
            prepared
        } else {
            // The original preparation may already have been retired. Use
            // the writer's exact receipt replay once the old note is fenced.
            if !self
                .store
                .vault_is_purge_fenced(&self.config.context, &self.binding, &request.input.old_note)
                .await?
            {
                return Err(VaultError::ConversionConflict);
            }
            let committed = self
                .store
                .mint_and_purge(self.config.context.clone(), request)
                .await?;
            return Ok(Conversion {
                publication: self.finish_committed_mint(&committed).await,
                committed,
            });
        };
        let committed = self.commit_prepared(&prepared, request, false).await?;
        let publication = self.finish_committed_mint(&committed).await;
        Ok(Conversion {
            committed,
            publication,
        })
    }

    async fn commit_prepared(
        &mut self,
        prepared: &PendingMint,
        request: Mutation<MintAndPurge>,
        replaying: bool,
    ) -> Result<Committed<MintAndPurgeResult>, VaultError> {
        let result = self.submit_mint(prepared, request).await;
        if let Err(error) = &result {
            // Only a lost reply needs command replay. A rejected request
            // must not take effect after the user resolves a name collision.
            let uncertain = matches!(error, VaultError::Canonical(
                PortError::Unavailable(failure) | PortError::DeadlineExceeded(failure)
                | PortError::Cancelled(failure) | PortError::Internal(failure)
            ) if failure.effect() == CommitEffect::Unknown);
            // On replay, a temporary local obstruction can delay inspection
            // of a preparation that already survived process exit.
            let blocked_replay = replaying
                && matches!(error, VaultError::Filesystem(error)
                if path_error(error) || error.get_ref().is_some_and(|cause| cause.is::<GitBusy>()));
            if !uncertain && !blocked_replay {
                self.journal
                    .clear_mint(&prepared.key)
                    .map_err(VaultError::Journal)?;
            }
        }
        if result.is_ok()
            && let Err(error) = self.journal.clear_mint(&prepared.key)
        {
            tracing::warn!(%error, "could not clear the committed private conversion preparation");
        }
        result
    }

    async fn submit_mint(
        &mut self,
        prepared: &PendingMint,
        request: Mutation<MintAndPurge>,
    ) -> Result<Committed<MintAndPurgeResult>, VaultError> {
        if !self
            .store
            .vault_is_purge_fenced(&self.config.context, &self.binding, &prepared.old)
            .await?
        {
            self.vault.check_git()?;
            // A preparation can survive a restart and a change of mount
            // or permissions. Admission always needs a fresh recovery probe.
            self.vault.probe_conversion(&prepared.target)?;
            if self
                .read_disk(&prepared.target)?
                .is_some_and(|file| file.stamp == prepared.old_file)
            {
                return Ok(self
                    .store
                    .mint_and_purge(self.config.context.clone(), request)
                    .await?);
            }
            // No writer admission or publication took place. Retire this
            // request and let normal synchronization inspect the source.
            return Err(VaultError::ConversionConflict);
        }
        Ok(self
            .store
            .mint_and_purge(self.config.context.clone(), request)
            .await?)
    }

    async fn finish_committed_mint(
        &mut self,
        committed: &Committed<MintAndPurgeResult>,
    ) -> ConversionPublication {
        self.known
            .retain(|_, obs| obs.note != committed.value.old_note);
        if self.git_busy() {
            return ConversionPublication::Pending;
        }
        let result: Result<ConversionPublication, VaultError> = async {
            let successor = &committed.value.new_note.note;
            let old = &committed.value.old_note;
            self.recover_captures(Some((old, successor)))?;
            if let Some(handoff) = self
                .store
                .vault_handoff_for(&self.config.context, &self.binding, old)
                .await?
                .filter(|handoff| {
                    handoff
                        .new_note
                        .as_ref()
                        .is_some_and(|next| &next.note == successor)
                })
            {
                let path = Path::new(&handoff.observation.path.relative);
                let publication = self.apply_conversion(&handoff, path, successor).await?;
                if publication != ConversionPublication::Pending {
                    // Replaying a receipt can retire a handoff without advancing the feed.
                    self.handoffs.through = None;
                }
                return Ok(publication);
            }
            let Some(observation) = self
                .store
                .vault_observation_for(&self.config.context, &self.binding, successor)
                .await? else {
                return Ok(ConversionPublication::Pending);
            };
            let publication_pending = self.journal.intents_for_note(successor).any(|intent| matches!(
                &intent.action, Action::Publish(action)
                    if action.purpose == PublishPurpose::Conversion && &action.desired.note == successor
            ));
            Ok(if publication_pending
                || !self.encrypted_destination(Path::new(&observation.path.relative), successor)?
            {
                ConversionPublication::Pending
            } else if self.has_pending_cleanup(old, successor) {
                ConversionPublication::CleanupPending
            } else {
                ConversionPublication::Complete
            })
        }
        .await;
        match result {
            Ok(publication)
                if publication != ConversionPublication::Pending && self.has_prior_bindings =>
            {
                let prior = self
                    .store
                    .has_prior_vault_handoff(
                        &self.config.context,
                        &self.binding,
                        &committed.value.old_note,
                        &committed.value.new_note.note,
                    )
                    .await;
                match prior {
                    Ok(false) => publication,
                    Ok(true) | Err(_) => ConversionPublication::Pending,
                }
            }
            Ok(publication) => publication,
            Err(error) => {
                tracing::warn!(%error, "encrypted conversion publication remains pending");
                ConversionPublication::Pending
            }
        }
    }

    pub(super) async fn recover_preparations(&mut self) -> Result<(), VaultError> {
        for prepared in self.journal.mints()? {
            self.check_stop()?;
            self.vault.check_git()?;
            if &prepared.scope != self.config.context.scope()
                || &prepared.actor != self.config.context.auth().principal()
            {
                continue;
            }
            let carrier = self
                .journal
                .mint_carrier(&prepared.key)
                .map_err(VaultError::Journal)?;
            if digest(carrier.as_bytes()) != prepared.cipher_digest {
                return Err(VaultError::Journal(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "private conversion carrier digest mismatch",
                )));
            }
            match self
                .commit_prepared(&prepared, prepared.request(carrier), true)
                .await
            {
                Ok(_) => {
                    // reconcile_all loads handoffs and applies every committed
                    // conversion once right after recover_preparations returns.
                    self.handoffs.through = None;
                }
                Err(VaultError::ConversionConflict) => {}
                Err(VaultError::Canonical(PortError::Domain(_))) => {
                    self.conflict(&prepared.target, ConflictReason::CanonicalDiverged, None)?;
                }
                Err(VaultError::Filesystem(error)) if path_error(&error) => {
                    self.conflict(&prepared.target, ConflictReason::UnsafePath, None)?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}
