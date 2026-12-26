use std::{collections::BTreeSet, sync::Arc, time::Duration};

use notarium_core::{
    DomainError,
    auth::{PendingTaint, SpaceKind},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId},
    model::Lifecycle,
    ports::{
        Committed, DeleteDisposition, DeleteNote, ExternalObservation, ExternalObservationResult,
        MoveNote, Mutation, NoteRevision, SpaceContext, VaultObservationCommit,
    },
};
use notarium_syntax::unicode::{PortableFilename, lookup_key};
use serde::Serialize;

use super::{
    VaultBinding, VaultFileStamp, VaultImport, VaultNote, VaultNoteHead, VaultObservation,
    VaultPath, VaultSchema,
    storage::{
        active_binding_tx, check_actor, check_file, check_page, check_path, check_write_actor,
        delete_observation_tx, guarded_candidate_tx, observation_changed, observation_for_key_tx,
        observation_for_note_tx, path_conflict, path_digest, require_binding_tx,
        upsert_indexed_observation_tx,
    },
};
use crate::{
    CanonicalStore, SpaceRecord,
    codec::{
        RevisionMetadataEnvelope, RevisionMetadataPayload, i64_to_space_seq,
        internal_not_committed, unavailable_retryable,
    },
    domain::{
        common::{
            CommandDeadline, FolderAncestryCache, NoteHeadRow, StoredCommittedNoteRevV1,
            load_current_space_schema_tx, load_folder_ancestry_tx, load_note_head_row_opt_tx,
        },
        notes,
    },
    runtime::{are_any_notes_purge_fenced_tx, is_note_purge_fenced_tx, load_space_record},
    sql_exec::BackendConn,
    writer::{CommandIdentitySpec, PreparedWriteIntent},
};

// Direct active children and direct active notes stream strictly in index order
// with no recursive CTEs or temporary B-trees. A trashed parent still exposes
// its direct active descendants so callers can traverse downward for withdrawal.
pub const SQLITE_VAULT_FOLDER_CHILDREN_SQL: &str = "SELECT folder_id
FROM folder_heads INDEXED BY idx_folder_heads_parent_lifecycle
WHERE space_id = $1 AND parent_folder_id = $2
  AND lifecycle_state = 'active'
  AND folder_id > $3
ORDER BY folder_id
LIMIT $4";

pub const PG_VAULT_FOLDER_CHILDREN_SQL: &str = "SELECT folder_id
FROM folder_heads
WHERE space_id = $1 AND parent_folder_id = $2
  AND lifecycle_state = 'active'
  AND folder_id COLLATE \"C\" > $3
ORDER BY folder_id COLLATE \"C\"
LIMIT $4";

pub const SQLITE_VAULT_FOLDER_NOTES_SQL: &str = "SELECT note_id, doc_class
FROM note_heads INDEXED BY idx_note_heads_parent_lifecycle
WHERE space_id = $1 AND parent_folder_id = $2
  AND lifecycle_state = 'active'
  AND note_id > $3
  AND (
      (doc_class = 'user-doc' AND $4 = 1)
      OR (doc_class = 'encrypted-note' AND $5 = 1)
      OR (doc_class = 'skill' AND $6 = 1)
  )
ORDER BY note_id
LIMIT $7";

pub const PG_VAULT_FOLDER_NOTES_SQL: &str = "SELECT note_id, doc_class
FROM note_heads
WHERE space_id = $1 AND parent_folder_id = $2
  AND lifecycle_state = 'active'
  AND note_id COLLATE \"C\" > $3
  AND (
      (doc_class = 'user-doc' AND $4 = 1)
      OR (doc_class = 'encrypted-note' AND $5 = 1)
      OR (doc_class = 'skill' AND $6 = 1)
  )
ORDER BY note_id COLLATE \"C\"
LIMIT $7";

pub(super) fn is_vault_note(class: DocClass) -> bool {
    matches!(class, DocClass::UserDoc | DocClass::EncryptedNote)
}

#[derive(Eq, PartialEq)]
struct VaultNoteMetadata {
    taint: PendingTaint,
    note: NoteRevision,
    class: DocClass,
    parent: FolderId,
    ancestors: Vec<FolderId>,
    folder_path: String,
    slug: String,
    folder_page: bool,
    writable: bool,
    digest: ContentDigest,
}

#[derive(Clone, Copy)]
enum VaultRead {
    Document,
    Ability,
}

async fn load_active_note_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    ctx: &SpaceContext,
    note: &NoteId,
    kind: VaultRead,
) -> Result<Option<(NoteHeadRow, String, Vec<FolderId>, bool, bool, PendingTaint)>, PortError> {
    let Some(head) = load_note_head_row_opt_tx(tx, &space.scope.space_id, note).await? else {
        return Ok(None);
    };
    let allowed = match kind {
        VaultRead::Document => is_vault_note(head.doc_class),
        VaultRead::Ability => head.doc_class == DocClass::Skill,
    };
    if !allowed
        || head.lifecycle != Lifecycle::Active
        || is_note_purge_fenced_tx(tx, &space.scope.space_id, note.as_str()).await?
    {
        return Ok(None);
    }
    let mut cache = FolderAncestryCache::default();
    // A missing active ancestor withdraws a publication. An operational
    // error must never look like the document has gone away.
    let (facts, ancestry) = match cache
        .build_resource_facts_tx(
            tx,
            &space.space,
            &head.parent_folder_id,
            head.doc_class,
            head.memory_slot.as_ref(),
            Some(note.clone()),
            true,
        )
        .await
    {
        Ok(value) => value,
        Err(PortError::Domain(DomainError::ResourceNotFound)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let Ok(taint) = ctx.auth().check_read(&facts) else {
        return Ok(None);
    };
    if matches!(kind, VaultRead::Ability) && ancestry.ability_scope(&space.space).is_none() {
        return Ok(None);
    }
    let folder_page = ancestry.cover_note.as_ref() == Some(note);
    let writable = matches!(kind, VaultRead::Document)
        && check_write_actor(ctx.auth(), ctx.scope(), space).is_ok()
        && ctx.auth().authorize_direct_write(&facts, &facts).is_ok()
        && (!folder_page
            || ctx
                .auth()
                .folder_mutation_class(&space.space.id)
                .is_ok_and(|class| {
                    let folder_facts = ancestry.for_folder(&space.space, class);
                    ctx.auth()
                        .authorize_direct_write(&folder_facts, &folder_facts)
                        .is_ok()
                }));
    let ancestors = ancestry.ancestors.iter().rev().skip(1).cloned().collect();
    Ok(Some((
        head,
        ancestry.folder_path,
        ancestors,
        folder_page,
        writable,
        taint,
    )))
}

pub(crate) async fn require_vault_note_ancestors_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    ctx: &SpaceContext,
    note: &NoteId,
    expected_revision: &notarium_core::ids::RevisionId,
    expected_prefix: &[FolderId],
    expected_folder_path_key: &str,
) -> Result<(), PortError> {
    let Some((head, live_folder_path, live_ancestors, _, _, _)) =
        load_active_note_tx(tx, space, ctx, note, VaultRead::Document).await?
    else {
        return Err(observation_changed());
    };
    if &head.head_rev_id != expected_revision
        || !live_ancestors.starts_with(expected_prefix)
        || lookup_key(&live_folder_path) != expected_folder_path_key
    {
        return Err(observation_changed());
    }
    Ok(())
}

async fn load_note_metadata_tx(
    tx: &mut BackendConn<'_>,
    ctx: &SpaceContext,
    note: &NoteId,
    kind: VaultRead,
) -> Result<Option<VaultNoteMetadata>, PortError> {
    let space = load_space_record(tx, &ctx.scope().space_id).await?;
    check_actor(ctx.auth(), ctx.scope(), &space)?;
    let Some((head, folder_path, ancestors, folder_page, writable, taint)) =
        load_active_note_tx(tx, &space, ctx, note, kind).await?
    else {
        return Ok(None);
    };
    let digest = head.content_digest.ok_or_else(|| {
        internal_not_committed("vault_note_digest_missing", "active note lacks a carrier")
    })?;
    Ok(Some(VaultNoteMetadata {
        taint,
        note: NoteRevision {
            note: note.clone(),
            revision: head.head_rev_id,
        },
        parent: head.parent_folder_id,
        ancestors,
        class: head.doc_class,
        folder_path,
        slug: head.slug,
        folder_page,
        writable,
        digest,
    }))
}

pub(super) async fn require_vault_publication_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    ctx: &SpaceContext,
    observation: &VaultObservation,
) -> Result<(), PortError> {
    let Some((head, _, _, _, _, _)) =
        load_active_note_tx(tx, space, ctx, &observation.note, VaultRead::Document).await?
    else {
        return Err(DomainError::ResourceNotFound.into());
    };
    if head.head_rev_id == observation.revision {
        if head.content_digest != Some(observation.carrier_digest) {
            return Err(DomainError::validation(ValidationReason::InvalidDigest).into());
        }
        return Ok(());
    }

    // The checked publication can already be on disk when another canonical
    // writer commits. Keep the exact historic witness so the next feed event
    // can compare-and-swap this publication to the newer head.
    let row: Option<(Vec<u8>, Option<Vec<u8>>, i64)> = query!(
        tx,
        query_as,
        "SELECT metadata_msgpack, content_blake3, visibility_seq FROM revisions
         WHERE space_id = $1 AND history_incarnation = $2 AND rev_id = $3
           AND entity_type = 'note' AND entity_key = $4 AND visibility_seq <= $5",
        fetch_optional,
        space.scope.space_id.as_str(),
        space.scope.incarnation.as_bytes().as_slice(),
        observation.revision.as_str(),
        observation.note.as_str(),
        space.last_seq.get() as i64
    )?;
    let Some((metadata, digest, seq)) = row else {
        return Err(DomainError::ResourceNotFound.into());
    };
    let RevisionMetadataPayload::Note(previous) =
        RevisionMetadataEnvelope::decode(&metadata)?.payload
    else {
        return Err(internal_not_committed(
            "vault_revision_corrupt",
            "expected note metadata",
        ));
    };
    if previous.note_id != observation.note
        || previous.lifecycle != Lifecycle::Active
        || previous.doc_class != head.doc_class
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    if previous.content_digest != Some(observation.carrier_digest)
        || digest.as_deref() != Some(observation.carrier_digest.as_bytes().as_slice())
    {
        return Err(DomainError::validation(ValidationReason::InvalidDigest).into());
    }
    let (facts, _) = FolderAncestryCache::at_cut(&space.scope, i64_to_space_seq(seq)?)
        .build_resource_facts_tx(
            tx,
            &space.space,
            &previous.parent_folder_id,
            previous.doc_class,
            previous.memory_slot.as_ref(),
            Some(observation.note.clone()),
            true,
        )
        .await?;
    ctx.auth().can_view_resource(&facts)?;
    Ok(())
}

impl CanonicalStore {
    pub async fn vault_head(
        &self,
        ctx: &SpaceContext,
    ) -> Result<notarium_core::ids::SpaceSeq, PortError> {
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            let ctx = ctx.clone();
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                check_actor(ctx.auth(), ctx.scope(), &space)?;
                Ok(space.last_seq)
            })
        })
        .await
    }

    /// Authorized, current-only carrier and placement for a vault publication.
    pub async fn read_vault_note(
        &self,
        ctx: &SpaceContext,
        note: &NoteId,
    ) -> Result<Option<VaultNote>, PortError> {
        self.read_vault_note_with(ctx, note, VaultRead::Document, async || {})
            .await
    }

    /// Authorized document class and current revision for a vault note without reading CAS.
    pub async fn vault_note_head(
        &self,
        ctx: &SpaceContext,
        note: &NoteId,
    ) -> Result<Option<VaultNoteHead>, PortError> {
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            let ctx = ctx.clone();
            let note = note.clone();
            Box::pin(async move {
                let meta = load_note_metadata_tx(tx, &ctx, &note, VaultRead::Document).await?;
                Ok(meta.map(|m| VaultNoteHead {
                    class: m.class,
                    revision: m.note.revision,
                    folder_path: m.folder_path,
                    ancestors: m.ancestors,
                    slug: m.slug,
                    folder_page: m.folder_page,
                    writable: m.writable,
                }))
            })
        })
        .await
    }

    /// Read a bound, visible Skill in a structural abilities folder. This
    /// separate, read-only path never admits Skills for external observations.
    pub async fn read_vault_ability(
        &self,
        ctx: &SpaceContext,
        note: &NoteId,
    ) -> Result<Option<VaultNote>, PortError> {
        self.read_vault_note_with(ctx, note, VaultRead::Ability, async || {})
            .await
    }

    #[cfg(feature = "test-support")]
    pub async fn read_vault_note_with_recheck_hook(
        &self,
        ctx: &SpaceContext,
        note: &NoteId,
        before_recheck: impl AsyncFnMut(),
    ) -> Result<Option<VaultNote>, PortError> {
        self.read_vault_note_with(ctx, note, VaultRead::Document, before_recheck)
            .await
    }

    async fn read_vault_note_with(
        &self,
        ctx: &SpaceContext,
        note: &NoteId,
        kind: VaultRead,
        mut before_recheck: impl AsyncFnMut(),
    ) -> Result<Option<VaultNote>, PortError> {
        let deadline = CommandDeadline::start(&ctx.budget, "read_vault_note");
        for _ in 0..3 {
            let record = deadline
                .prepare(&ctx.budget, || {
                    self.with_read_tx_budget(Some(&ctx.budget), |tx| {
                        let ctx = ctx.clone();
                        let note = note.clone();
                        let store = self.clone();
                        Box::pin(async move {
                            let Some(metadata) =
                                load_note_metadata_tx(tx, &ctx, &note, kind).await?
                            else {
                                return Ok(None);
                            };
                            let read = store
                                .try_prepare_local_blob_read_in_tx(
                                    tx,
                                    &ctx.scope().space_id,
                                    metadata.digest,
                                )
                                .await?;
                            Ok(Some((metadata, read)))
                        })
                    })
                })
                .await?;
            let Some((metadata, local_read)) = record else {
                return Ok(None);
            };
            let bytes = deadline
                .prepare(&ctx.budget, || async {
                    match local_read {
                        Some(read) => {
                            let publication = read.publication_id().to_owned();
                            let outcome = read.read_verified_or_not_found_async().await?;
                            self.resolve_local_read_outcome(
                                &ctx.scope().space_id,
                                &publication,
                                outcome,
                                Some(&ctx.budget),
                            )
                            .await
                        }
                        None => {
                            self.read_verified_blob_with_budget(
                                ctx.scope(),
                                metadata.digest,
                                Some(&ctx.budget),
                            )
                            .await
                        }
                    }
                })
                .await;
            before_recheck().await;
            let current = deadline
                .prepare(&ctx.budget, || {
                    self.with_read_tx_budget(Some(&ctx.budget), |tx| {
                        let ctx = ctx.clone();
                        let note = note.clone();
                        Box::pin(async move { load_note_metadata_tx(tx, &ctx, &note, kind).await })
                    })
                })
                .await?;
            let Some(current) = current else {
                return Ok(None);
            };
            if current != metadata {
                continue;
            }
            let carrier = String::from_utf8(bytes?).map_err(|_| {
                internal_not_committed("vault_note_utf8", "canonical carrier is not UTF-8")
            })?;
            current.taint.commit(ctx.auth());
            return Ok(Some(VaultNote {
                note: metadata.note,
                class: metadata.class,
                parent: metadata.parent,
                ancestors: metadata.ancestors,
                folders: metadata
                    .folder_path
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
                slug: metadata.slug,
                carrier,
                carrier_digest: metadata.digest,
            }));
        }
        Err(unavailable_retryable(
            "vault_head_contended",
            "the authorized vault note changed during each carrier read",
            Duration::from_millis(25),
        ))
    }

    /// Discover a bounded keyset page of direct active child folders under
    /// `parent`. A trashed `parent` still exposes its direct active children
    /// so callers can traverse downward to withdraw publications.
    pub async fn vault_folder_children(
        &self,
        ctx: &SpaceContext,
        parent: &FolderId,
        after: Option<&FolderId>,
        limit: u16,
    ) -> Result<Vec<FolderId>, PortError> {
        let limit = check_page(limit)?;
        let parent = parent.clone();
        let after = after.map_or("", FolderId::as_str).to_owned();
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            let ctx = ctx.clone();
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                // check_actor limits this read to an interactive, Space-wide
                // human.
                check_actor(ctx.auth(), ctx.scope(), &space)?;
                let sid = &space.scope.space_id;
                let sql = match tx {
                    BackendConn::Sqlite(_) => SQLITE_VAULT_FOLDER_CHILDREN_SQL,
                    BackendConn::Postgres(_) => PG_VAULT_FOLDER_CHILDREN_SQL,
                };
                let rows: Vec<String> = query!(
                    tx,
                    query_scalar,
                    sql,
                    fetch_all,
                    sid.as_str(),
                    parent.as_str(),
                    &after,
                    limit
                )?;
                rows.into_iter()
                    .map(|folder| FolderId::parse(&folder).map_err(Into::into))
                    .collect()
            })
        })
        .await
    }

    /// Discover a bounded keyset page of direct active notes in `folder`
    /// filtered to the caller's readable vault document classes. A trashed
    /// `folder` still exposes its direct active notes for withdrawal, and
    /// publication independently rechecks active ancestry, current authority
    /// and revision.
    pub async fn vault_folder_notes(
        &self,
        ctx: &SpaceContext,
        folder: &FolderId,
        after: Option<&NoteId>,
        limit: u16,
    ) -> Result<Vec<(NoteId, DocClass)>, PortError> {
        let limit = check_page(limit)?;
        let folder = folder.clone();
        let after = after.map_or("", NoteId::as_str).to_owned();
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            let ctx = ctx.clone();
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                // check_actor limits this read to an interactive, Space-wide
                // human. Only class grants and the Instance rule remain.
                check_actor(ctx.auth(), ctx.scope(), &space)?;
                let sid = &space.scope.space_id;
                let classes = ctx.auth().readable_classes_for_project(sid, None);
                let user_ok =
                    space.space.kind != SpaceKind::Instance && classes.contains(&DocClass::UserDoc);
                let encrypted_ok = space.space.kind != SpaceKind::Instance
                    && classes.contains(&DocClass::EncryptedNote);
                let skill_ok = classes.contains(&DocClass::Skill);
                if !user_ok && !encrypted_ok && !skill_ok {
                    return Ok(Vec::new());
                }
                let sql = match tx {
                    BackendConn::Sqlite(_) => SQLITE_VAULT_FOLDER_NOTES_SQL,
                    BackendConn::Postgres(_) => PG_VAULT_FOLDER_NOTES_SQL,
                };
                let rows: Vec<(String, String)> = query!(
                    tx,
                    query_as,
                    sql,
                    fetch_all,
                    sid.as_str(),
                    folder.as_str(),
                    &after,
                    i32::from(user_ok),
                    i32::from(encrypted_ok),
                    i32::from(skill_ok),
                    limit
                )?;
                rows.into_iter()
                    .map(|(note, class)| {
                        Ok((
                            NoteId::parse(&note)?,
                            crate::codec::doc_class_from_db(&class)?,
                        ))
                    })
                    .collect()
            })
        })
        .await
    }

    pub async fn read_vault_schema(
        &self,
        ctx: &SpaceContext,
    ) -> Result<Option<VaultSchema>, PortError> {
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            let ctx = ctx.clone();
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                // The accepted descriptor belongs to the Space. Trashing
                // its carrier leaves the descriptor in force until replaced
                // or purged, as in space_schema_snapshot. check_actor enforces
                // Space-level metadata visibility as well.
                check_actor(ctx.auth(), ctx.scope(), &space)?;
                Ok(load_current_space_schema_tx(tx, &space.scope.space_id)
                    .await?
                    .map(|schema| VaultSchema {
                        revision: schema.schema_revision,
                        fingerprint: schema.descriptor_fingerprint,
                        fields: schema.fields,
                    }))
            })
        })
        .await
    }

    /// Guarded automatic import. The ID written into the normalized carrier
    /// must not hide the original ID from the permanent purge fence.
    pub async fn import_vault_note(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        request: Mutation<VaultImport>,
    ) -> Result<Committed<NoteRevision>, PortError> {
        if request.input.create.folder_page || !is_vault_note(request.input.create.class) {
            return Err(DomainError::validation(ValidationReason::ClassMismatch).into());
        }
        check_path(&request.input.path)?;
        check_file(&request.input.file)?;
        let guard = VaultWrite {
            binding: binding.clone(),
            import_class: Some(request.input.create.class),
            watch_fence: None,
            change: VaultChange::Import {
                note: request.input.create.note.clone(),
                claimed: request.input.claimed_note,
                displaced_owners: request.input.displaced_owners,
                destination: Destination {
                    key_digest: path_digest(&request.input.path.key),
                    parent: request.input.create.parent.clone(),
                    slug: request.input.create.slug.clone(),
                },
                path: request.input.path,
                file: request.input.file,
            },
        };
        Box::pin(notes::create_note_with_vault(
            self,
            ctx,
            Mutation {
                input: request.input.create,
                identity: request.identity,
                preconditions: request.preconditions,
            },
            Some(Box::new(guard)),
        ))
        .await
    }

    /// Applies a move inferred from a vault path transition only while the
    /// watcher still confirms the observed paths. The synchronous fence runs
    /// in the writer and must perform only a bounded in-process check.
    #[allow(clippy::too_many_arguments)]
    pub async fn move_vault_note(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        expected: VaultObservation,
        expected_ancestors: Vec<FolderId>,
        new_path: VaultPath,
        mut request: Mutation<MoveNote>,
        still_safe: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Committed<NoteRevision>, PortError> {
        check_path(&new_path)?;
        let target = request.input.note.clone();
        set_expected_revision(&mut request, &expected, &target)?;
        let destination = Destination {
            key_digest: path_digest(&new_path.key),
            parent: request.input.parent.clone(),
            slug: request.input.slug.clone(),
        };
        let fence: WatchFence = Arc::new(still_safe);
        Box::pin(notes::move_note_with_vault(
            self,
            ctx,
            request,
            Some(Box::new(VaultWrite {
                binding: binding.clone(),
                import_class: None,
                watch_fence: Some(fence),
                change: VaultChange::Move {
                    expected,
                    expected_ancestors,
                    destination,
                    path: new_path,
                },
            })),
        ))
        .await
    }

    /// Applies a deletion inferred from filesystem absence only while the
    /// watcher still confirms the observation cut. The synchronous fence
    /// runs in the writer and must perform only a bounded in-process check.
    pub async fn trash_vault_note(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        expected: VaultObservation,
        mut request: Mutation<DeleteNote>,
        still_safe: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Committed<NoteRevision>, PortError> {
        if request.input.disposition != DeleteDisposition::Trash {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let target = request.input.note.clone();
        set_expected_revision(&mut request, &expected, &target)?;
        let fence: WatchFence = Arc::new(still_safe);
        Box::pin(notes::delete_note_with_vault(
            self,
            ctx,
            request,
            Some(Box::new(VaultWrite {
                binding: binding.clone(),
                import_class: None,
                watch_fence: Some(fence),
                change: VaultChange::Trash { expected },
            })),
        ))
        .await
    }

    pub async fn accept_vault_observation(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        expected: VaultObservation,
        observed: VaultFileStamp,
        claimed: Option<NoteId>,
        request: Mutation<ExternalObservation>,
    ) -> Result<ExternalObservationResult, PortError> {
        check_file(&observed)?;
        if request.input.note != expected.note
            || request.input.base_revision != expected.revision
            || request.input.disk_identity != observed.identity
            || claimed.as_ref().is_some_and(|id| id != &expected.note)
        {
            return Err(observation_changed());
        }
        let claimed_note = claimed.is_some();
        let guard = VaultWrite {
            binding: binding.clone(),
            import_class: None,
            change: VaultChange::Edit {
                expected,
                observed: observed.clone(),
                claimed_note,
            },
            watch_fence: None,
        };
        let commit = VaultObservationCommit {
            prior: guard.observation_witness()?,
            observed,
            claimed_note,
        };
        notes::accept_external_observation_with_vault(
            self,
            ctx,
            request,
            Some(Box::new((guard, commit))),
        )
        .await
    }

    pub async fn vault_is_purge_fenced(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        note: &NoteId,
    ) -> Result<bool, PortError> {
        let note = note.clone();
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(async move {
                is_note_purge_fenced_tx(tx, &binding.scope.space_id, note.as_str()).await
            })
        })
        .await
    }
}

fn set_expected_revision<T>(
    request: &mut Mutation<T>,
    expected: &VaultObservation,
    target: &NoteId,
) -> Result<(), PortError> {
    if &expected.note != target
        || request
            .preconditions
            .revision
            .as_ref()
            .is_some_and(|rev| rev != &expected.revision)
    {
        return Err(observation_changed());
    }
    request.preconditions.revision = Some(expected.revision.clone());
    Ok(())
}

type WatchFence = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
pub(crate) struct VaultWrite {
    binding: VaultBinding,
    import_class: Option<DocClass>,
    change: VaultChange,
    watch_fence: Option<WatchFence>,
}

#[derive(Clone, Serialize)]
enum VaultChange {
    Import {
        note: NoteId,
        claimed: Option<NoteId>,
        displaced_owners: BTreeSet<NoteId>,
        destination: Destination,
        path: VaultPath,
        file: VaultFileStamp,
    },
    Move {
        expected: VaultObservation,
        expected_ancestors: Vec<FolderId>,
        destination: Destination,
        path: VaultPath,
    },
    Trash {
        expected: VaultObservation,
    },
    Edit {
        expected: VaultObservation,
        observed: VaultFileStamp,
        claimed_note: bool,
    },
}

#[derive(Clone, Serialize)]
struct Destination {
    key_digest: ContentDigest,
    parent: Option<FolderId>,
    slug: String,
}

impl Destination {
    async fn require_path(
        &self,
        tx: &mut BackendConn<'_>,
        space: &SpaceRecord,
        path: &VaultPath,
    ) -> Result<Vec<FolderId>, PortError> {
        let parent = self.parent.as_ref().unwrap_or(&space.root_folder_id);
        let ancestors = load_folder_ancestry_tx(tx, &space.scope.space_id, parent, true).await?;
        let filename = PortableFilename::note_slug(&self.slug)?;
        let name = if ancestors.folder_path.is_empty() {
            filename.as_str().to_owned()
        } else {
            format!("{}/{}", ancestors.folder_path, filename.as_str())
        };
        if lookup_key(&name) != lookup_key(&path.relative) {
            return Err(observation_changed());
        }
        Ok(ancestors.ancestors.iter().rev().skip(1).cloned().collect())
    }
}

impl VaultWrite {
    pub(crate) fn observation_witness(&self) -> Result<ContentDigest, PortError> {
        let bytes = CanonicalStore::encode_command_outcome(&(
            self.binding.generation,
            self.binding.root_identity,
            &self.change,
        ))?;
        let mut hasher = blake3::Hasher::new_derive_key("notarium v1 vault observation witness");
        hasher.update(&bytes);
        Ok(ContentDigest::from_bytes(*hasher.finalize().as_bytes()))
    }

    pub(crate) async fn prepare_observation_commit(
        tx: &mut BackendConn<'_>,
        ctx: &SpaceContext,
        space: &SpaceRecord,
        input: &ExternalObservation,
        commit: &VaultObservationCommit,
    ) -> Result<(VaultBinding, VaultObservation), PortError> {
        check_write_actor(ctx.auth(), ctx.scope(), space)?;
        check_file(&commit.observed)?;
        if input.disk_identity != commit.observed.identity {
            return Err(observation_changed());
        }
        let binding = active_binding_tx(tx, &space.scope, ctx.auth())
            .await?
            .filter(|binding| binding.scope == space.scope)
            .ok_or_else(observation_changed)?;
        let mut expected = observation_for_note_tx(tx, &binding, &input.note)
            .await?
            .ok_or_else(observation_changed)?;
        let current = Self {
            binding: binding.clone(),
            import_class: None,
            change: VaultChange::Edit {
                expected: expected.clone(),
                observed: commit.observed.clone(),
                claimed_note: commit.claimed_note,
            },
            watch_fence: None,
        };
        if expected.revision != input.base_revision
            || current.observation_witness()? != commit.prior
        {
            return Err(observation_changed());
        }
        guarded_candidate_tx(
            tx,
            &binding,
            &expected.path,
            path_digest(&expected.path.key),
            &commit.observed,
            commit.claimed_note.then_some(&expected.note),
            true,
        )
        .await?;
        expected.file = commit.observed.clone();
        Ok((binding, expected))
    }

    pub(crate) fn binding(&self) -> &VaultBinding {
        &self.binding
    }

    pub(crate) async fn require_current_binding(
        &self,
        store: &CanonicalStore,
        ctx: &SpaceContext,
    ) -> Result<(), PortError> {
        if let Some(guard) = ctx.canonical_effect() {
            guard.check()?;
        }
        let inner = std::sync::Arc::clone(&store.inner);
        let expected = self.binding.clone();
        let import_class = self.import_class;
        let result = store
            .with_read_tx_budget(Some(&ctx.budget), |tx| {
                let ctx = ctx.clone();
                Box::pin(async move {
                    let space = load_space_record(tx, &ctx.scope().space_id).await?;
                    check_write_actor(ctx.auth(), ctx.scope(), &space)?;
                    if let Some(class) = import_class {
                        ctx.auth()
                            .authorize_direct_class_write(&space.space, class, false)?;
                    }
                    inner.check_writer_epoch(&space.scope.space_id, space.active_epoch)?;
                    require_binding_tx(tx, &ctx, &space, &expected).await?;
                    Ok(())
                })
            })
            .await;
        if let Some(guard) = ctx.canonical_effect() {
            guard.check()?;
        }
        result
    }

    pub(crate) fn bind_command(&self, idemp: &mut CommandIdentitySpec) -> Result<(), PortError> {
        let witness = CanonicalStore::encode_command_outcome(&(
            self.binding.generation,
            self.binding.root_identity,
            &self.change,
        ))?;
        let mut hash = blake3::Hasher::new();
        hash.update(b"vault-command-v1");
        hash.update(idemp.command_hash.as_bytes());
        hash.update(&witness);
        idemp.command_hash = ContentDigest::from_bytes(*hash.finalize().as_bytes());
        idemp.require_vault_binding(&self.binding)
    }

    pub(crate) fn check_watch_fence(&self) -> Result<(), PortError> {
        if self.watch_fence.as_ref().is_some_and(|fence| !fence()) {
            return Err(observation_changed());
        }
        Ok(())
    }

    pub(crate) fn wrap(
        self,
        ctx: SpaceContext,
        mut intent: PreparedWriteIntent,
        create_digest: Option<ContentDigest>,
    ) -> PreparedWriteIntent {
        let original = intent.execute;
        intent.execute = Box::new(move |tx, item| {
            Box::pin(async move {
                let dest_ancestors = self.check(tx, &ctx).await?;
                self.check_watch_fence()?;
                let fence = self.watch_fence.clone();
                let result = original(tx, item).await?;
                self.apply(tx, &result.response_bytes, create_digest, dest_ancestors)
                    .await?;
                if let Some(fence) = fence {
                    if !fence() {
                        return Err(observation_changed());
                    }
                    item.require_before_commit(move || {
                        fence().then_some(()).ok_or_else(observation_changed)
                    });
                }
                Ok(result)
            })
        });
        intent
    }

    pub(crate) async fn check(
        &self,
        tx: &mut BackendConn<'_>,
        ctx: &SpaceContext,
    ) -> Result<Option<Vec<FolderId>>, PortError> {
        let space = load_space_record(tx, &ctx.scope().space_id).await?;
        require_binding_tx(tx, ctx, &space, &self.binding).await?;
        match &self.change {
            VaultChange::Import {
                note,
                claimed,
                displaced_owners,
                destination,
                path,
                file,
            } => {
                // Conversion can commit between disk admission and this write,
                // even if the displaced file no longer carries its original ID.
                let mut note_ids: Vec<_> = std::iter::once(note)
                    .chain(claimed)
                    .chain(displaced_owners)
                    .cloned()
                    .collect();
                note_ids.sort_unstable();
                note_ids.dedup();
                if are_any_notes_purge_fenced_tx(tx, &space.scope.space_id, &note_ids).await? {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if observation_for_key_tx(tx, &self.binding, &path.key, destination.key_digest)
                    .await?
                    .is_some()
                {
                    return Err(path_conflict(&self.binding, path));
                }
                let dest_ancestors = destination.require_path(tx, &space, path).await?;
                guarded_candidate_tx(
                    tx,
                    &self.binding,
                    path,
                    destination.key_digest,
                    file,
                    claimed.as_ref(),
                    false,
                )
                .await?;
                Ok(Some(dest_ancestors))
            }
            VaultChange::Move { expected, .. }
            | VaultChange::Trash { expected }
            | VaultChange::Edit { expected, .. } => {
                if observation_for_note_tx(tx, &self.binding, &expected.note)
                    .await?
                    .as_ref()
                    != Some(expected)
                {
                    return Err(observation_changed());
                }
                let Some((head, live_folder_path, live_ancestors, _, _, _)) =
                    load_active_note_tx(tx, &space, ctx, &expected.note, VaultRead::Document)
                        .await?
                else {
                    return Err(DomainError::ResourceNotFound.into());
                };
                match &self.change {
                    VaultChange::Move {
                        expected,
                        expected_ancestors,
                        destination,
                        path,
                    } => {
                        let dest_ancestors = destination.require_path(tx, &space, path).await?;
                        guarded_candidate_tx(
                            tx,
                            &self.binding,
                            path,
                            destination.key_digest,
                            &expected.file,
                            Some(&expected.note),
                            false,
                        )
                        .await?;
                        if head.head_rev_id == expected.revision {
                            let expected_parent = expected
                                .path
                                .relative
                                .rsplit_once('/')
                                .map_or("", |(dir, _)| dir);
                            if &live_ancestors != expected_ancestors
                                || lookup_key(&live_folder_path) != lookup_key(expected_parent)
                            {
                                return Err(observation_changed());
                            }
                        }
                        Ok(Some(dest_ancestors))
                    }
                    VaultChange::Edit {
                        expected,
                        observed,
                        claimed_note,
                    } => {
                        guarded_candidate_tx(
                            tx,
                            &self.binding,
                            &expected.path,
                            path_digest(&expected.path.key),
                            observed,
                            claimed_note.then_some(&expected.note),
                            true,
                        )
                        .await?;
                        Ok(None)
                    }
                    VaultChange::Trash { .. } | VaultChange::Import { .. } => Ok(None),
                }
            }
        }
    }

    async fn apply(
        self,
        tx: &mut BackendConn<'_>,
        response: &[u8],
        create_digest: Option<ContentDigest>,
        dest_ancestors: Option<Vec<FolderId>>,
    ) -> Result<(), PortError> {
        match self.change {
            VaultChange::Import {
                note,
                path,
                file,
                destination,
                ..
            } => {
                let carrier_digest = create_digest.ok_or_else(|| {
                    internal_not_committed(
                        "vault_import_digest_missing",
                        "creation digest not available",
                    )
                })?;
                let ancestors = dest_ancestors.ok_or_else(|| {
                    internal_not_committed(
                        "vault_import_ancestors_missing",
                        "destination ancestors not available",
                    )
                })?;
                let stored: StoredCommittedNoteRevV1 = decode_note_result(response)?;
                let observed = VaultObservation {
                    note,
                    revision: stored.value.revision,
                    path,
                    ancestors,
                    file,
                    carrier_digest,
                };
                upsert_indexed_observation_tx(tx, &self.binding, &observed, destination.key_digest)
                    .await?;
            }
            VaultChange::Move {
                mut expected,
                expected_ancestors: _,
                path,
                destination,
            } => {
                let ancestors = dest_ancestors.ok_or_else(|| {
                    internal_not_committed(
                        "vault_move_ancestors_missing",
                        "destination ancestors not available",
                    )
                })?;
                let stored: StoredCommittedNoteRevV1 = decode_note_result(response)?;
                expected.path = path;
                expected.ancestors = ancestors;
                expected.revision = stored.value.revision;
                upsert_indexed_observation_tx(tx, &self.binding, &expected, destination.key_digest)
                    .await?;
            }
            VaultChange::Trash { expected } => {
                delete_observation_tx(tx, &self.binding, &expected.note).await?;
            }
            VaultChange::Edit { .. } => {}
        }
        Ok(())
    }
}

fn decode_note_result(bytes: &[u8]) -> Result<StoredCommittedNoteRevV1, PortError> {
    rmp_serde::from_slice(bytes)
        .map_err(|err| internal_not_committed("vault_note_result", err.to_string()))
}
