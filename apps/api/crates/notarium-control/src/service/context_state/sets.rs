use super::*;
use crate::store::statements::read_rows;

pub(crate) const LIST_CONTEXT_SETS_PROJECT_SQLITE_SQL: &str = "SELECT s.* FROM context_set_attachments a INDEXED BY context_attachment_target CROSS JOIN context_sets s WHERE a.target_kind='project' AND a.target_id=$3 AND a.target_space=$1 AND a.set_id>$2 AND s.set_id=a.set_id AND s.home_space=$1 ORDER BY a.set_id LIMIT $4";
pub(crate) const LIST_CONTEXT_SETS_PROJECT_POSTGRES_SQL: &str = "SELECT s.* FROM v1_control.context_set_attachments a JOIN v1_control.context_sets s ON s.set_id=a.set_id WHERE a.target_kind='project' AND a.target_id=$3 AND a.target_space=$1 AND a.set_id>$2 AND s.home_space=$1 ORDER BY a.set_id LIMIT $4";
pub(crate) const LIST_CONTEXT_SETS_PROJECTS_SQLITE_SQL: &str = "WITH matched(set_id) AS MATERIALIZED (SELECT DISTINCT a.set_id FROM json_each(?3) j CROSS JOIN context_set_attachments a INDEXED BY context_attachment_target WHERE a.target_kind='project' AND a.target_id=j.value AND a.target_space=?1 AND a.set_id>?2) SELECT s.* FROM matched m CROSS JOIN context_sets s ON s.set_id=m.set_id WHERE s.home_space=?1 ORDER BY s.set_id LIMIT ?4";
pub(crate) const LIST_CONTEXT_SETS_PROJECTS_POSTGRES_SQL: &str = "SELECT s.* FROM (SELECT DISTINCT m.set_id FROM unnest($3::text[]) AS t(target_id) CROSS JOIN LATERAL (SELECT a.set_id FROM v1_control.context_set_attachments a JOIN v1_control.context_sets s2 ON s2.set_id=a.set_id WHERE a.target_kind='project' AND a.target_id=t.target_id AND a.target_space=$1 AND a.set_id>$2 AND s2.home_space=$1 ORDER BY a.set_id LIMIT $4) m) picked JOIN v1_control.context_sets s ON s.set_id=picked.set_id ORDER BY s.set_id LIMIT $4";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u8,
    scope: ContentDigest,
    last: ContextSetId,
}
fn notes(row: &ContextSetsRow) -> Result<Vec<NoteRef>, PortError> {
    if row.note_refs.len() > 65536 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let notes: Vec<NoteRef> = serde_json::from_str(&row.note_refs)
        .map_err(|_| invalid(ValidationReason::InvalidState))?;
    if notes.len() > 200 {
        return Err(invalid(ValidationReason::InvalidState));
    }
    Ok(notes)
}
pub(super) async fn bundle(
    tx: &mut Transaction,
    id: &ContextSetId,
    lock: bool,
) -> Result<Option<ContextSetsRow>, PortError> {
    if lock {
        rows!(tx,ContextSetsRow,fetch_optional,"SELECT * FROM context_sets WHERE set_id=$1","SELECT * FROM v1_control.context_sets WHERE set_id=$1 FOR UPDATE";id.as_str())
    } else {
        rows!(tx,ContextSetsRow,fetch_optional,"SELECT * FROM context_sets WHERE set_id=$1","SELECT * FROM v1_control.context_sets WHERE set_id=$1";id.as_str())
    }
}
pub(super) async fn attachments(
    tx: &mut Transaction,
    id: &ContextSetId,
) -> Result<Vec<ContextSetAttachmentsRow>, PortError> {
    let result = rows!(tx,ContextSetAttachmentsRow,fetch_all,"SELECT * FROM context_set_attachments WHERE set_id=$1 ORDER BY target_space,target_kind,target_id LIMIT 65","SELECT * FROM v1_control.context_set_attachments WHERE set_id=$1 ORDER BY target_space,target_kind,target_id LIMIT 65";id.as_str())?;
    if result.len() > 64 {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    Ok(result)
}
fn attachment_keys(values: &[ContextSetAttachmentsRow]) -> Vec<(&str, &str, &str, &str, i64)> {
    values
        .iter()
        .map(|row| {
            (
                row.target_space.as_str(),
                row.target_kind.as_str(),
                row.target_id.as_str(),
                row.owner_id.as_str(),
                row.revision,
            )
        })
        .collect()
}
impl ControlService {
    async fn observe_context_attachments(
        &self,
        budget: &OperationBudget,
        id: &ContextSetId,
    ) -> Result<Vec<ContextSetAttachmentsRow>, PortError> {
        let values = budget.run(async { read_rows!(&self.store.backend,ContextSetAttachmentsRow,fetch_all,
            "SELECT * FROM context_set_attachments WHERE set_id=$1 ORDER BY target_space,target_kind,target_id LIMIT 65",
            "SELECT * FROM v1_control.context_set_attachments WHERE set_id=$1 ORDER BY target_space,target_kind,target_id LIMIT 65";id.as_str()) }, CommitEffect::NotCommitted).await?;
        if values.len() > 64 {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        Ok(values)
    }
    pub(super) async fn check_bundle_attachment_db(
        &self,
        tx: &mut Transaction,
        ctx: &AccountContext,
        row: &ContextSetsRow,
    ) -> Result<(), PortError> {
        let home = SpaceId::parse(&row.home_space)?;
        let grant = ctx
            .auth()
            .spaces()
            .get(&home)
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.read_classes.is_empty() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let Some(projects) = ctx.auth().confined_projects_in_space(&home) else {
            return Ok(());
        };
        if projects.is_empty() {
            return Err(DomainError::ResourceNotFound.into());
        }
        if projects.len() == 1 {
            let target = serde_json::to_string(&FolderRef {
                space_id: home.clone(),
                folder_id: projects[0].clone(),
            })
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
            let allowed = rows!(tx,ContextSetAttachmentsRow,fetch_optional,"SELECT * FROM context_set_attachments WHERE set_id=$1 AND target_kind='project' AND target_id=$2 AND target_space=$3","SELECT * FROM v1_control.context_set_attachments WHERE set_id=$1 AND target_kind='project' AND target_id=$2 AND target_space=$3";&row.set_id,&target,home.as_str())?;
            if allowed.is_none() {
                return Err(DomainError::ResourceNotFound.into());
            }
            return Ok(());
        }
        let targets: Vec<String> = projects
            .iter()
            .map(|folder_id| {
                serde_json::to_string(&FolderRef {
                    space_id: home.clone(),
                    folder_id: folder_id.clone(),
                })
                .map_err(|_| invalid(ValidationReason::InvalidState))
            })
            .collect::<Result<_, _>>()?;
        let allowed = match tx {
            Transaction::Sqlite(tx) => {
                let targets_json = serde_json::to_string(&targets)
                    .map_err(|_| invalid(ValidationReason::InvalidState))?;
                sqlx::query_scalar::<_, i64>(
                    "SELECT 1 FROM json_each(?3) j CROSS JOIN context_set_attachments a WHERE a.set_id = ?1 AND a.target_kind = 'project' AND a.target_id = j.value AND a.target_space = ?2 LIMIT 1",
                )
                .bind(&row.set_id)
                .bind(home.as_str())
                .bind(&targets_json)
                .fetch_optional(&mut **tx)
                .await
                .map_err(crate::error::database_not_committed)?
                .is_some()
            }
            Transaction::Postgres(tx) => {
                sqlx::query_scalar::<_, i32>(
                    "SELECT 1 FROM v1_control.context_set_attachments WHERE set_id = $1 AND target_kind = 'project' AND target_space = $2 AND target_id = ANY($3::text[]) LIMIT 1",
                )
                .bind(&row.set_id)
                .bind(home.as_str())
                .bind(&targets)
                .fetch_optional(&mut **tx)
                .await
                .map_err(crate::error::database_not_committed)?
                .is_some()
            }
        };
        if !allowed {
            return Err(DomainError::ResourceNotFound.into());
        }
        Ok(())
    }
    async fn context_bundle_info(
        &self,
        ctx: &AccountContext,
        row: ContextSetsRow,
        preloaded_home: Option<&CatalogSpace>,
        note_cache: &mut BTreeMap<(SpaceId, NoteId), bool>,
    ) -> Result<ContextSetInfo, PortError> {
        let home = SpaceId::parse(&row.home_space)?;
        let grant = ctx
            .auth()
            .spaces()
            .get(&home)
            .ok_or(DomainError::ResourceNotFound)?;
        if grant.read_classes.is_empty() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let kind = if let Some(space) = preloaded_home.filter(|s| s.space.id == home) {
            space.space.kind
        } else {
            self.catalog_space(ctx, &home).await?.space.kind
        };
        if kind == SpaceKind::Personal && row.owner_id != ctx.auth().principal().as_str() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let mut visible = Vec::new();
        let mut unavailable = 0;
        let bundle_notes = notes(&row)?;
        let missing: Vec<NoteRef> = bundle_notes
            .iter()
            .filter(|note| !note_cache.contains_key(&(note.space_id.clone(), note.note_id.clone())))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let found = self
                .catalog_visible_notes_batch(ctx, missing.clone())
                .await?;
            for note in missing {
                let is_vis = found.contains(&note);
                note_cache.insert((note.space_id, note.note_id), is_vis);
            }
        }
        for note in bundle_notes {
            let is_visible = note_cache
                .get(&(note.space_id.clone(), note.note_id.clone()))
                .copied()
                .unwrap_or(false);
            if is_visible {
                visible.push(note);
            } else {
                unavailable += 1;
            }
        }
        Ok(ContextSetInfo {
            id: ContextSetId::parse(&row.set_id)?,
            owner: PrincipalId::parse(&row.owner_id)?,
            home,
            name: row.name,
            notes: visible,
            unavailable,
            revision: ControlRevision::new(row.revision as u64)?,
        })
    }
    pub async fn get_context_set(
        &self,
        ctx: AccountContext,
        id: ContextSetId,
    ) -> Result<ContextSetInfo, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut tx, auth) = self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let current = AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
        let db_result = budget
            .run(
                async {
                    let row = bundle(tx.inner_mut(), &id, false)
                        .await?
                        .ok_or(DomainError::ResourceNotFound)?;
                    self.check_bundle_attachment_db(tx.inner_mut(), &current, &row)
                        .await?;
                    Ok::<_, PortError>(row)
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let row = db_result?;
        budget
            .run(
                async {
                    let mut cache = BTreeMap::new();
                    self.context_bundle_info(&current, row, None, &mut cache)
                        .await
                },
                CommitEffect::NotCommitted,
            )
            .await
    }
    pub async fn list_context_sets(
        &self,
        ctx: AccountContext,
        home: SpaceId,
        page: ControlPageRequest,
    ) -> Result<ControlPage<ContextSetInfo>, PortError> {
        const MAX_SCAN: usize = 4096;
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut tx, auth) = self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let current = AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
        let init_result = budget
            .run(
                async {
                    let grant = current
                        .auth()
                        .spaces()
                        .get(&home)
                        .ok_or(DomainError::ResourceNotFound)?;
                    if grant.read_classes.is_empty() {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let confined_targets = current
                        .auth()
                        .confined_projects_in_space(&home)
                        .map(|projects| {
                            projects
                                .into_iter()
                                .map(|folder_id| {
                                    serde_json::to_string(&FolderRef {
                                        space_id: home.clone(),
                                        folder_id,
                                    })
                                    .map_err(|_| invalid(ValidationReason::InvalidState))
                                })
                                .collect::<Result<Vec<String>, _>>()
                        })
                        .transpose()?;
                    if confined_targets.as_ref().is_some_and(Vec::is_empty) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let scope = self
                        .context_digest(
                            tx.inner_mut(),
                            &current,
                            ("context-sets", &home, &confined_targets),
                        )
                        .await?;
                    let cursor: Option<Cursor> = page
                        .continuation()
                        .map(|value| {
                            serde_json::from_str(value)
                                .map_err(|_| invalid(ValidationReason::InvalidQuery))
                        })
                        .transpose()?;
                    if cursor
                        .as_ref()
                        .is_some_and(|cursor| cursor.version != 1 || cursor.scope != scope)
                    {
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                    let after = cursor.map_or_else(String::new, |cursor| cursor.last.to_string());
                    Ok::<_, PortError>((scope, after, confined_targets))
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let (scope, mut after, confined_targets) = init_result?;
        let single_project_target = confined_targets
            .as_deref()
            .and_then(|targets| (targets.len() == 1).then(|| targets[0].as_str()));
        let multi_project_targets_json = match confined_targets.as_deref() {
            Some(targets) if targets.len() > 1 => Some(
                serde_json::to_string(targets)
                    .map_err(|_| invalid(ValidationReason::InvalidState))?,
            ),
            _ => None,
        };
        let home_space = budget
            .run(
                self.catalog_space(&current, &home),
                CommitEffect::NotCommitted,
            )
            .await?;
        let target = usize::from(page.limit());
        let batch_limit = i64::from(page.limit()).saturating_add(1).max(16);
        let mut items = Vec::with_capacity(target);
        let mut has_more = false;
        let mut scanned = 0usize;
        loop {
            let fetch_limit = batch_limit.min(
                i64::try_from((MAX_SCAN + 1).saturating_sub(scanned))
                    .unwrap_or(1)
                    .max(1),
            );
            let (mut tx, batch_auth) = self
                .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
                .await?;
            let batch_result = budget
                .run(
                    async {
                        let batch_grant = batch_auth
                            .spaces()
                            .get(&home)
                            .ok_or(DomainError::ResourceNotFound)?;
                        if batch_grant.read_classes.is_empty() {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let batch_confined_targets = batch_auth
                            .confined_projects_in_space(&home)
                            .map(|projects| {
                                projects
                                    .into_iter()
                                    .map(|folder_id| {
                                        serde_json::to_string(&FolderRef {
                                            space_id: home.clone(),
                                            folder_id,
                                        })
                                        .map_err(|_| invalid(ValidationReason::InvalidState))
                                    })
                                    .collect::<Result<Vec<String>, _>>()
                            })
                            .transpose()?;
                        if batch_confined_targets != confined_targets {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let values = if let Some(target_proj) = single_project_target {
                            rows!(
                                tx.inner_mut(),
                                ContextSetsRow,
                                fetch_all,
                                LIST_CONTEXT_SETS_PROJECT_SQLITE_SQL,
                                LIST_CONTEXT_SETS_PROJECT_POSTGRES_SQL;
                                home.as_str(),
                                &after,
                                target_proj,
                                fetch_limit
                            )?
                        } else if let Some(targets) = confined_targets.as_deref() {
                            match tx.inner_mut() {
                                Transaction::Sqlite(conn) => sqlx::query_as::<_, ContextSetsRow>(
                                    LIST_CONTEXT_SETS_PROJECTS_SQLITE_SQL,
                                )
                                .bind(home.as_str())
                                .bind(&after)
                                .bind(multi_project_targets_json.as_deref().unwrap_or("[]"))
                                .bind(fetch_limit)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(crate::error::database_not_committed)?,
                                Transaction::Postgres(conn) => sqlx::query_as::<_, ContextSetsRow>(
                                    LIST_CONTEXT_SETS_PROJECTS_POSTGRES_SQL,
                                )
                                .bind(home.as_str())
                                .bind(&after)
                                .bind(targets)
                                .bind(fetch_limit)
                                .fetch_all(&mut **conn)
                                .await
                                .map_err(crate::error::database_not_committed)?,
                            }
                        } else {
                            rows!(
                                tx.inner_mut(),
                                ContextSetsRow,
                                fetch_all,
                                "SELECT * FROM context_sets WHERE home_space=$1 AND set_id>$2 ORDER BY set_id LIMIT $3",
                                "SELECT * FROM v1_control.context_sets WHERE home_space=$1 AND set_id>$2 ORDER BY set_id LIMIT $3";
                                home.as_str(),
                                &after,
                                fetch_limit
                            )?
                        };
                        let batch_len = values.len();
                        let mut next_after = after.clone();
                        let mut allowed_rows = Vec::with_capacity(batch_len);
                        for row in values {
                            next_after = row.set_id.clone();
                            // SQL already enforced `home_space = $1` and any single/multi-project confinement.
                            allowed_rows.push((0usize, row));
                        }
                        Ok::<_, PortError>((batch_len, next_after, allowed_rows, 0usize))
                    },
                    CommitEffect::NotCommitted,
                )
                .await;
            budget
                .run(tx.rollback(), CommitEffect::NotCommitted)
                .await?;
            let (batch_len, next_after, allowed_rows, trailing_skipped) = batch_result?;
            after = next_after;
            let batch_ctx =
                AccountContext::new(batch_auth, budget.context(ctx.budget.request.clone()));
            let mut note_cache = BTreeMap::new();
            let mut batch_notes = Vec::new();
            for (_, row) in &allowed_rows {
                if home_space.space.kind == SpaceKind::Personal
                    && row.owner_id != batch_ctx.auth().principal().as_str()
                {
                    continue;
                }
                batch_notes.extend(notes(row)?);
            }
            if !batch_notes.is_empty() {
                let found = budget
                    .run(
                        self.catalog_visible_notes_batch(&batch_ctx, batch_notes.clone()),
                        CommitEffect::NotCommitted,
                    )
                    .await?;
                for note in batch_notes {
                    let is_vis = found.contains(&note);
                    note_cache.insert((note.space_id, note.note_id), is_vis);
                }
            }
            for (skipped_before, row) in allowed_rows {
                scanned = scanned.saturating_add(skipped_before).saturating_add(1);
                if scanned > MAX_SCAN {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
                let value = budget
                    .run(
                        async {
                            match self
                                .context_bundle_info(
                                    &batch_ctx,
                                    row,
                                    Some(&home_space),
                                    &mut note_cache,
                                )
                                .await
                            {
                                Ok(value) => Ok(Some(value)),
                                Err(error) if hidden(&error) => Ok(None),
                                Err(error) => Err(error),
                            }
                        },
                        CommitEffect::NotCommitted,
                    )
                    .await?;
                let Some(value) = value else {
                    continue;
                };
                if items.len() == target {
                    has_more = true;
                    break;
                }
                items.push(value);
            }
            if !has_more {
                scanned = scanned.saturating_add(trailing_skipped);
                if scanned > MAX_SCAN {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
            }
            if has_more || batch_len < usize::try_from(fetch_limit).unwrap_or(usize::MAX) {
                break;
            }
        }
        let continuation = if has_more {
            let last = items.last().expect("positive page limit").id.clone();
            Some(
                serde_json::to_string(&Cursor {
                    version: 1,
                    scope,
                    last,
                })
                .map_err(|_| invalid(ValidationReason::InvalidState))?,
            )
        } else {
            None
        };
        Ok(ControlPage {
            items,
            continuation,
        })
    }
    pub async fn put_context_set(
        &self,
        ctx: AccountContext,
        request: AccountMutation<PutContextSet>,
    ) -> Result<ControlCommit<ContextSetInfo>, PortError> {
        if request.input.name.is_empty()
            || request.input.name.chars().count() > 128
            || request.input.name.contains('\0')
            || request.input.notes.len() > 200
        {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let encoded = serde_json::to_string(&request.input.notes)
            .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
        if encoded.len() > 65536 {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let command = Command::new(request.identity, "put-context-set", &request.input)?;
        command.require(ctx.auth().principal(), ctx.auth().principal())?;
        ctx.auth().authorize_human_management()?;
        require_unpinned_human(ctx.auth())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let observed = {
            let same_home = budget
                .run(
                    async {
                        read_rows!(
                            &self.store.backend,
                            (i64,),
                            fetch_optional,
                            "SELECT CAST(1 AS BIGINT) FROM context_sets WHERE set_id=$1 AND home_space=$2",
                            "SELECT CAST(1 AS BIGINT) FROM v1_control.context_sets WHERE set_id=$1 AND home_space=$2";
                            request.input.id.as_str(),
                            request.input.home.as_str()
                        )
                    },
                    CommitEffect::NotCommitted,
                )
                .await?
                .is_some();
            if same_home {
                self.observe_context_attachments(&budget, &request.input.id)
                    .await?
            } else {
                Vec::new()
            }
        };
        let space_kinds_precheck: Result<BTreeMap<SpaceId, SpaceKind>, PortError> = async {
            let current = self.current_account(&ctx, &budget).await?;
            let mut required = BTreeMap::from([(request.input.home.clone(), true)]);
            for note in &request.input.notes {
                required.entry(note.space_id.clone()).or_insert(false);
                budget
                    .run(
                        self.catalog_note(&current, note),
                        CommitEffect::NotCommitted,
                    )
                    .await?;
            }
            budget
                .run(
                    self.context_precheck_spaces(&current, &required),
                    CommitEffect::NotCommitted,
                )
                .await
        }
        .await;
        #[derive(Clone, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct SavedContextSetMeta {
            owner: PrincipalId,
            revision: ControlRevision,
        }
        let mut tx = self.store.write(budget.clone()).await?;
        let (revision, current_ctx, saved_meta, replayed) = budget.run(async {
            let owner = self.context_manager(tx.inner_mut(), &ctx).await?;
            if let Some((revision, saved)) = command.replay::<SavedContextSetMeta>(tx.inner_mut()).await? {
                let auth = self.revalidate(tx.inner_mut(), ctx.auth()).await?;
                if auth
                    .spaces()
                    .get(&request.input.home)
                    .is_none_or(|grant| grant.read_classes.is_empty() || grant.project_root.is_some())
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                return Ok((
                    revision,
                    AccountContext::new(auth, budget.context(ctx.budget.request.clone())),
                    saved.value,
                    true,
                ));
            }
            let space_kinds = space_kinds_precheck?;
            expect_revision(&owner, command.identity.expected)?;
            let mut spaces = BTreeMap::from([(request.input.home.clone(), true)]);
            for row in &observed { spaces.insert(SpaceId::parse(&row.target_space)?, true); }
            let mut required = BTreeMap::from([(request.input.home.clone(), true)]);
            for note in &request.input.notes { spaces.entry(note.space_id.clone()).or_insert(false); required.entry(note.space_id.clone()).or_insert(false); }
            self.context_write_spaces(tx.inner_mut(), &ctx, &owner, &required, &spaces, &space_kinds).await?;
            let old = bundle(tx.inner_mut(), &request.input.id, true).await?;
            if old.as_ref().is_some_and(|row| row.home_space != request.input.home.as_str()) { return Err(DomainError::ResourceNotFound.into()); }
            if old.is_none() && request.input.expected.is_some() { return Err(DomainError::ResourceNotFound.into()); }
            let actual = old.as_ref().map(|row| ControlRevision::new(row.revision as u64)).transpose()?;
            if actual != request.input.expected { return Err(DomainError::ControlRevisionConflict { current: actual.unwrap_or(ControlRevision::ZERO) }.into()); }
            let current_attachments = attachments(tx.inner_mut(), &request.input.id).await?;
            if attachment_keys(&current_attachments) != attachment_keys(&observed) { return Err(invalid(ValidationReason::CursorStale)); }
            for row in &current_attachments {
                let key = ScopeKey { kind: row.target_kind.clone(), id: row.target_id.clone(), space: SpaceId::parse(&row.target_space)? };
                // Editing a referenced bundle invalidates consumer cursors. It
                // does not edit their attachment or acquire their content rights.
                decode_scope(&key, &row.owner_id)?;
            }
            let row = ContextSetsRow { set_id: request.input.id.to_string(), owner_id: old.as_ref().map_or_else(|| owner.user_id.clone(), |row| row.owner_id.clone()), home_space: request.input.home.to_string(), name: request.input.name.clone(), note_refs: encoded.clone(), revision: next(old.as_ref().map_or(0, |row| row.revision))?, created_at: old.as_ref().map_or(self.clock.now_ms()?, |row| row.created_at) };
            let record = TargetRecord::from(row.clone());
            record.validate()?;
            if old.is_none() {
                record.insert_or_conflict(tx.inner_mut()).await?;
            } else { execute!(tx.inner_mut(),"UPDATE context_sets SET name=$1,note_refs=$2,revision=$3 WHERE set_id=$4","UPDATE v1_control.context_sets SET name=$1,note_refs=$2,revision=$3 WHERE set_id=$4";&row.name,&row.note_refs,row.revision,&row.set_id)?; }
            let revision = self.bump_context_spaces(tx.inner_mut(), &owner, &spaces).await?;
            let meta = SavedContextSetMeta {
                owner: PrincipalId::parse(&row.owner_id)?,
                revision: ControlRevision::new(row.revision as u64)?,
            };
            command.save(tx.inner_mut(), revision, &SavedResult { value: meta.clone(), events: vec![] }, self.clock.now_ms()?).await?;
            Ok((revision, ctx.clone(), meta, false))
        }, CommitEffect::NotCommitted).await?;
        budget.commit_tx(tx).await?;
        let value = if !replayed {
            ContextSetInfo {
                id: request.input.id,
                owner: saved_meta.owner,
                home: request.input.home,
                name: request.input.name,
                notes: request.input.notes,
                unavailable: 0,
                revision: saved_meta.revision,
            }
        } else {
            budget
                .run(
                    async {
                        let mut visible = Vec::with_capacity(request.input.notes.len());
                        let mut unavailable = 0u16;
                        for note in request.input.notes {
                            match self.catalog_note(&current_ctx, &note).await {
                                Ok(_) => visible.push(note),
                                Err(error) if hidden(&error) => unavailable += 1,
                                Err(error) => return Err(error),
                            }
                        }
                        Ok::<_, PortError>(ContextSetInfo {
                            id: request.input.id,
                            owner: saved_meta.owner,
                            home: request.input.home,
                            name: request.input.name,
                            notes: visible,
                            unavailable,
                            revision: saved_meta.revision,
                        })
                    },
                    CommitEffect::Unknown,
                )
                .await
                .map_err(post_commit_context_set_read_error)?
        };
        Ok(ControlCommit { revision, value })
    }
    pub async fn delete_context_set(
        &self,
        ctx: AccountContext,
        request: AccountMutation<DeleteContextSet>,
    ) -> Result<ControlCommit<()>, PortError> {
        let command = Command::new(request.identity, "delete-context-set", &request.input)?;
        command.require(ctx.auth().principal(), ctx.auth().principal())?;
        ctx.auth().authorize_human_management()?;
        require_unpinned_human(ctx.auth())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let current = self.current_account(&ctx, &budget).await?;
        let observed_home = budget.run(async { read_rows!(&self.store.backend,ContextSetsRow,fetch_optional,"SELECT * FROM context_sets WHERE set_id=$1","SELECT * FROM v1_control.context_sets WHERE set_id=$1";request.input.id.as_str()) }, CommitEffect::NotCommitted).await?;
        let observed_home = match observed_home {
            Some(home_row) => {
                let home = SpaceId::parse(&home_row.home_space)?;
                if current.auth().spaces().contains_key(&home) {
                    Some((home_row, home))
                } else {
                    None
                }
            }
            None => None,
        };
        let observed = if observed_home.is_some() {
            self.observe_context_attachments(&budget, &request.input.id)
                .await?
        } else {
            Vec::new()
        };
        let space_kinds = if let Some((_, home)) = &observed_home {
            budget
                .run(
                    self.context_precheck_spaces(&current, &BTreeMap::from([(home.clone(), true)])),
                    CommitEffect::NotCommitted,
                )
                .await?
        } else {
            BTreeMap::new()
        };
        let mut tx = self.store.write(budget.clone()).await?;
        let revision = budget.run(async {
            let owner = self.context_manager(tx.inner_mut(), &ctx).await?;
            if let Some((revision, _)) = command.replay::<()>(tx.inner_mut()).await? { return Ok(revision); }
            let home = observed_home
                .as_ref()
                .map(|(_, home)| home.clone())
                .ok_or(DomainError::ResourceNotFound)?;
            expect_revision(&owner, command.identity.expected)?;
            let mut spaces = BTreeMap::from([(home.clone(), true)]);
            for row in &observed { spaces.insert(SpaceId::parse(&row.target_space)?, true); }
            self.context_write_spaces(tx.inner_mut(), &ctx, &owner, &BTreeMap::from([(home.clone(), true)]), &spaces, &space_kinds).await?;
            let row = bundle(tx.inner_mut(), &request.input.id, true).await?.ok_or(DomainError::ResourceNotFound)?;
            if row.home_space != home.as_str() { return Err(invalid(ValidationReason::CursorStale)); }
            if row.revision as u64 != request.input.expected.get() { return Err(DomainError::ControlRevisionConflict { current: ControlRevision::new(row.revision as u64)? }.into()); }
            let current = attachments(tx.inner_mut(), &request.input.id).await?;
            if attachment_keys(&current) != attachment_keys(&observed) { return Err(invalid(ValidationReason::CursorStale)); }
            for attachment in current {
                let key = ScopeKey { kind: attachment.target_kind, id: attachment.target_id, space: SpaceId::parse(&attachment.target_space)? };
                decode_scope(&key, &attachment.owner_id)?;
                execute!(tx.inner_mut(),"DELETE FROM context_order WHERE target_kind=$1 AND target_id=$2 AND entry_kind='set' AND entry_ref=$3","DELETE FROM v1_control.context_order WHERE target_kind=$1 AND target_id=$2 AND entry_kind='set' AND entry_ref=$3";&key.kind,&key.id,request.input.id.as_str())?;
            }
            execute!(tx.inner_mut(),"DELETE FROM context_sets WHERE set_id=$1","DELETE FROM v1_control.context_sets WHERE set_id=$1";request.input.id.as_str())?;
            let revision = self.bump_context_spaces(tx.inner_mut(), &owner, &spaces).await?;
            command.save(tx.inner_mut(), revision, &SavedResult { value: (), events: vec![] }, self.clock.now_ms()?).await?;
            Ok(revision)
        }, CommitEffect::NotCommitted).await?;
        budget.commit_tx(tx).await?;
        Ok(ControlCommit {
            revision,
            value: (),
        })
    }
}

fn post_commit_context_set_read_error(error: PortError) -> PortError {
    let diagnostic = ContentDigest::from_bytes(
        *blake3::hash(format!("context-set-post-commit-read:{}", error.code()).as_bytes())
            .as_bytes(),
    );
    let make = || {
        notarium_core::error::OperationalFailure::new(
            diagnostic,
            CommitEffect::Unknown,
            notarium_core::error::RetryAdvice::RetrySameCommand,
            true,
        )
        .expect("same-command retry has durable identity")
    };
    match error {
        PortError::Cancelled(f)
            if f.effect() == CommitEffect::Unknown
                && f.retry() == notarium_core::error::RetryAdvice::RetrySameCommand =>
        {
            PortError::Cancelled(f)
        }
        PortError::DeadlineExceeded(f)
            if f.effect() == CommitEffect::Unknown
                && f.retry() == notarium_core::error::RetryAdvice::RetrySameCommand =>
        {
            PortError::DeadlineExceeded(f)
        }
        PortError::Unavailable(f)
            if f.effect() == CommitEffect::Unknown
                && f.retry() == notarium_core::error::RetryAdvice::RetrySameCommand =>
        {
            PortError::Unavailable(f)
        }
        PortError::Internal(f)
            if f.effect() == CommitEffect::Unknown
                && f.retry() == notarium_core::error::RetryAdvice::RetrySameCommand =>
        {
            PortError::Internal(f)
        }
        PortError::Cancelled(_) => PortError::Cancelled(make()),
        PortError::DeadlineExceeded(_) => PortError::DeadlineExceeded(make()),
        PortError::Unavailable(_) => PortError::Unavailable(make()),
        PortError::Internal(_) => PortError::Internal(make()),
        PortError::Domain(_) => PortError::Unavailable(make()),
    }
}
