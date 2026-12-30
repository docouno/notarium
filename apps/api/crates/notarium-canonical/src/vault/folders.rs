use notarium_core::{
    DomainError,
    auth::EngineAuthContext,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{FolderId, RevisionId, SpaceId},
    model::PathTarget,
    ports::{CommandSeqRange, SpaceContext},
};
use notarium_syntax::unicode::PortableFilename;

use super::{
    VaultBinding, VaultFolder,
    content::is_vault_note,
    storage::{check_write_actor, require_binding_tx},
};
use crate::{
    CanonicalStore, SpaceRecord,
    changes::{EffectBodyV1, StoredAwaitReasonV1, build_effect_payload_draft},
    codec::{new_prefixed_hex_id, normalize_slug_key, now_utc_timestamp, ordered_id_16},
    domain::{
        common::{
            CommandDeadline, FolderAncestryCache, MAX_FOLDER_DEPTH, build_resource_facts_tx,
            check_folder_portable_note_collision_tx,
        },
        folder_paths::try_insert_child,
    },
    runtime::load_space_record,
    sql_exec::BackendConn,
    writer::{ItemCommitArtifacts, PreparedWriteIntent},
};

#[derive(Clone)]
struct FolderComponent {
    parent: FolderId,
    slug: String,
    folded: String,
}

fn vault_folder_key(name: &str) -> Result<String, PortError> {
    PortableFilename::parse(name)?;
    notarium_syntax::ability::validate_project_display_name(name)?;
    let key = normalize_slug_key(name)?;
    if key.starts_with('.') {
        return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
    }
    Ok(key)
}

async fn active_folder_at_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    parent: &FolderId,
    folded: &str,
) -> Result<Option<VaultFolder>, PortError> {
    let row: Option<(String, String, String)> = query!(
        tx,
        query_as,
        "SELECT folder_id, slug, head_rev_id FROM folder_heads
         WHERE space_id = $1 AND parent_folder_id = $2 AND slug_fold = $3
           AND lifecycle_state = 'active' AND is_root = 0",
        fetch_optional,
        space.as_str(),
        parent.as_str(),
        folded
    )?;
    row.map(|(id, name, revision)| {
        Ok(VaultFolder {
            id: FolderId::parse(&id)?,
            parent: parent.clone(),
            name,
            revision: RevisionId::parse(&revision)?,
        })
    })
    .transpose()
}

impl FolderComponent {
    fn conflict(&self, space: &SpaceRecord) -> PortError {
        DomainError::PathConflict {
            target: PathTarget {
                space_id: space.scope.space_id.clone(),
                parent: Some(self.parent.clone()),
                component: self.slug.clone(),
            },
        }
        .into()
    }

    async fn authorize(
        &self,
        tx: &mut BackendConn<'_>,
        auth: &EngineAuthContext,
        space: &SpaceRecord,
        class: DocClass,
    ) -> Result<(), PortError> {
        let (facts, ancestors) =
            build_resource_facts_tx(tx, &space.space, &self.parent, class, None, None, true)
                .await?;
        auth.authorize_direct_write(&facts, &facts)?;
        if ancestors.ancestors.len() > MAX_FOLDER_DEPTH {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        Ok(())
    }

    async fn resolve_existing(
        &self,
        tx: &mut BackendConn<'_>,
        ctx: &SpaceContext,
        space: &SpaceRecord,
        class: DocClass,
    ) -> Result<Option<FolderId>, PortError> {
        self.authorize(tx, ctx.auth(), space, class).await?;
        if let Some(folder) =
            active_folder_at_tx(tx, &space.scope.space_id, &self.parent, &self.folded).await?
        {
            let (facts, _) =
                build_resource_facts_tx(tx, &space.space, &folder.id, class, None, None, true)
                    .await?;
            ctx.auth().authorize_direct_write(&facts, &facts)?;
            return Ok(Some(folder.id));
        }
        check_folder_portable_note_collision_tx(
            tx,
            &space.space,
            &space.root_folder_id,
            Some(ctx.auth()),
            &self.parent,
            &self.slug,
            &self.folded,
            false,
        )
        .await?;
        Ok(None)
    }
}

impl CanonicalStore {
    /// Looks up a folder by its portable sibling key and returns its exact
    /// current spelling and revision under the active vault binding.
    pub async fn vault_folder_at(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        parent: Option<&FolderId>,
        name: &str,
    ) -> Result<Option<VaultFolder>, PortError> {
        let folded = vault_folder_key(name)?;
        let parent = parent.cloned();
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            let ctx = ctx.clone();
            let binding = binding.clone();
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                require_binding_tx(tx, &ctx, &space, &binding).await?;
                let parent = parent.as_ref().unwrap_or(&space.root_folder_id);
                let mut ancestry = FolderAncestryCache::default();
                let parent_facts = ancestry
                    .load_ancestry_tx(tx, &space.scope.space_id, parent, true)
                    .await?;
                ctx.auth()
                    .can_view_folder(&space.space, parent_facts.project.as_ref())?;
                let folder =
                    active_folder_at_tx(tx, &space.scope.space_id, parent, &folded).await?;
                if let Some(folder) = &folder {
                    let facts = ancestry
                        .load_ancestry_tx(tx, &space.scope.space_id, &folder.id, true)
                        .await?;
                    ctx.auth()
                        .can_view_folder(&space.space, facts.project.as_ref())?;
                }
                Ok(folder)
            })
        })
        .await
    }

    /// Renames a vault ancestor folder only while the active binding, the
    /// note's live ancestor chain and folded folder path, and the disk watch
    /// fence still match the observed state inside the write transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn rename_vault_folder_for_note(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        note: notarium_core::ids::NoteId,
        expected_note_revision: notarium_core::ids::RevisionId,
        expected_ancestors: Vec<FolderId>,
        expected_folder_path: String,
        request: notarium_core::ports::Mutation<notarium_core::ports::RenameFolder>,
        watch_fence: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<notarium_core::ports::FolderWriteOutcome, PortError> {
        crate::domain::folders::rename_for_vault_note(
            self,
            ctx,
            request,
            crate::domain::folders::VaultFolderRenameGuard {
                binding: binding.clone(),
                note,
                expected_note_revision,
                expected_ancestors,
                expected_folder_path,
                watch_fence: std::sync::Arc::new(watch_fence),
            },
        )
        .await
    }

    /// Resolves or creates an ordinary path component with live user authority
    /// for a vault-managed note class (`UserDoc` or `EncryptedNote`).
    pub async fn resolve_vault_folder(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        parent: Option<FolderId>,
        name: &str,
        class: DocClass,
    ) -> Result<FolderId, PortError> {
        if ctx.confirmed_chat_step().is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        if !is_vault_note(class) {
            return Err(DomainError::validation(ValidationReason::ClassMismatch).into());
        }
        let authority = ctx.canonical_effect().cloned();
        if let Some(guard) = &authority {
            guard.check()?;
        }
        let folded = vault_folder_key(name)?;
        let slug = name.to_owned();
        let deadline = CommandDeadline::start(&ctx.budget, "resolve_vault_folder");
        let prepared = deadline
            .prepare(&ctx.budget, || {
                self.with_read_tx_budget(Some(&ctx.budget), |tx| {
                    let ctx = ctx.clone();
                    let inner = self.inner.clone();
                    let binding = binding.clone();
                    Box::pin(async move {
                        let space = load_space_record(tx, &ctx.scope().space_id).await?;
                        check_write_actor(ctx.auth(), ctx.scope(), &space)?;
                        ctx.auth()
                            .authorize_direct_class_write(&space.space, class, false)?;
                        require_binding_tx(tx, &ctx, &space, &binding).await?;
                        let folder = FolderComponent {
                            parent: parent.unwrap_or_else(|| space.root_folder_id.clone()),
                            slug,
                            folded,
                        };
                        let existing = folder.resolve_existing(tx, &ctx, &space, class).await?;
                        inner.check_writer_epoch(&space.scope.space_id, space.active_epoch)?;
                        Ok((space, folder, existing))
                    })
                })
            })
            .await;
        if let Some(guard) = &authority {
            guard.check()?;
        }
        let (space, folder, existing) = prepared?;
        if let Some(existing) = existing {
            return Ok(existing);
        }

        let budget = ctx.budget.clone();
        let inner = self.inner.clone();
        let binding = binding.clone();
        let intent = PreparedWriteIntent {
            scope: space.scope,
            active_epoch: space.active_epoch,
            idempotency: None,
            source_note_ids: Vec::new(),
            staged_bytes: 0,
            required_semantic_cut: None,
            execute: Box::new(move |tx, item| {
                Box::pin(async move {
                    let space = load_space_record(tx, &ctx.scope().space_id).await?;
                    check_write_actor(ctx.auth(), ctx.scope(), &space)?;
                    ctx.auth()
                        .authorize_direct_class_write(&space.space, class, false)?;
                    require_binding_tx(tx, &ctx, &space, &binding).await?;
                    if let Some(existing) = folder.resolve_existing(tx, &ctx, &space, class).await?
                    {
                        inner.check_writer_epoch(&space.scope.space_id, space.active_epoch)?;
                        return Ok(ItemCommitArtifacts::unsequenced(
                            CanonicalStore::encode_command_outcome(&existing)?,
                        ));
                    }

                    let folder_id = FolderId::from_bytes(ordered_id_16()?);
                    let (seq, _) = item.preview_seq_range(1)?;
                    let event = try_insert_child(
                        tx,
                        &space,
                        ctx.auth(),
                        &folder.parent,
                        &folder_id,
                        &folder.slug,
                        &folder.folded,
                        seq,
                        seq,
                        now_utc_timestamp()?,
                        None,
                        false,
                    )
                    .await?;
                    inner.check_writer_epoch(&space.scope.space_id, space.active_epoch)?;
                    let Some(event) = event else {
                        let existing = folder
                            .resolve_existing(tx, &ctx, &space, class)
                            .await?
                            .ok_or_else(|| folder.conflict(&space))?;
                        inner.check_writer_epoch(&space.scope.space_id, space.active_epoch)?;
                        return Ok(ItemCommitArtifacts::unsequenced(
                            CanonicalStore::encode_command_outcome(&existing)?,
                        ));
                    };
                    item.alloc_next_seq()?;

                    let command_id = new_prefixed_hex_id("cmd_")?;
                    let command_kind = "create_folder";
                    let effect = build_effect_payload_draft(
                        format!("eff:{command_id}"),
                        space.scope,
                        CommandSeqRange::new(seq, seq)?,
                        command_kind,
                        EffectBodyV1::AwaitProjection {
                            reason: StoredAwaitReasonV1::Structural,
                        },
                        Vec::new(),
                    )?;
                    Ok(ItemCommitArtifacts {
                        command_id,
                        command_kind: command_kind.to_owned(),
                        events: vec![event],
                        change_payload: Some(effect),
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: Vec::new(),
                        receipt_owner_note_ids: Vec::new(),
                        response_bytes: CanonicalStore::encode_command_outcome(&folder_id)?,
                        receipt_only: false,
                    })
                })
            }),
        };
        deadline
            .submit_with_effect(self, &budget, intent, authority)
            .await
    }
}
