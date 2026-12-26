use super::*;

const MAX_BOOTSTRAP_SCOPE_ROWS: usize = 4096;
const MAX_BOOTSTRAP_SCOPE_ITEMS: usize = 8192;

pub(crate) const BOOTSTRAP_SCOPE_PINS_SQLITE_SQL: &str = "SELECT coalesce(o.rank,0) AS rank, p.note_space, p.note_id FROM context_scope_pins p INDEXED BY context_pin_target LEFT JOIN context_order o ON o.target_kind=p.target_kind AND o.target_id=p.target_id AND o.entry_kind='note' AND o.entry_ref=('{\"space_id\":\"' || p.note_space || '\",\"note_id\":\"' || p.note_id || '\"}') WHERE p.target_kind=$1 AND p.target_id=$2 LIMIT 4097";
pub(crate) const BOOTSTRAP_SCOPE_PINS_POSTGRES_SQL: &str = "SELECT coalesce(o.rank,0) AS rank, p.note_space, p.note_id FROM v1_control.context_scope_pins p LEFT JOIN v1_control.context_order o ON o.target_kind=p.target_kind AND o.target_id=p.target_id AND o.entry_kind='note' AND o.entry_ref=('{\"space_id\":\"' || p.note_space || '\",\"note_id\":\"' || p.note_id || '\"}') WHERE p.target_kind=$1 AND p.target_id=$2 LIMIT 4097";
pub(crate) const BOOTSTRAP_SCOPE_SETS_SQLITE_SQL: &str = "SELECT coalesce(o.rank,0) AS rank, a.target_space, s.set_id, s.owner_id, s.home_space, s.name, s.note_refs, s.revision FROM context_set_attachments a INDEXED BY context_attachment_target CROSS JOIN context_sets s LEFT JOIN context_order o ON o.target_kind=a.target_kind AND o.target_id=a.target_id AND o.entry_kind='set' AND o.entry_ref=a.set_id WHERE s.set_id=a.set_id AND a.target_kind=$1 AND a.target_id=$2 LIMIT 4097";
pub(crate) const BOOTSTRAP_SCOPE_SETS_POSTGRES_SQL: &str = "SELECT coalesce(o.rank,0) AS rank, a.target_space, s.set_id, s.owner_id, s.home_space, s.name, s.note_refs, s.revision FROM v1_control.context_set_attachments a JOIN v1_control.context_sets s ON s.set_id=a.set_id LEFT JOIN v1_control.context_order o ON o.target_kind=a.target_kind AND o.target_id=a.target_id AND o.entry_kind='set' AND o.entry_ref=a.set_id WHERE a.target_kind=$1 AND a.target_id=$2 LIMIT 4097";
pub(crate) const BOOTSTRAP_FAVORITES_FIRST_SQLITE_SQL: &str = "SELECT rank, space_id, entity_id FROM favorites WHERE owner_id=$1 AND entity_kind='note' ORDER BY rank,space_id,entity_id LIMIT $2";
pub(crate) const BOOTSTRAP_FAVORITES_FIRST_POSTGRES_SQL: &str = "SELECT rank, space_id, entity_id FROM v1_control.favorites WHERE owner_id=$1 AND entity_kind='note' ORDER BY rank,space_id,entity_id LIMIT $2";
pub(crate) const BOOTSTRAP_FAVORITES_AFTER_SQLITE_SQL: &str = "SELECT rank, space_id, entity_id FROM favorites WHERE owner_id=$1 AND entity_kind='note' AND (rank,space_id,entity_id)>($2,$3,$4) ORDER BY rank,space_id,entity_id LIMIT $5";
pub(crate) const BOOTSTRAP_FAVORITES_AFTER_POSTGRES_SQL: &str = "SELECT rank, space_id, entity_id FROM v1_control.favorites WHERE owner_id=$1 AND entity_kind='note' AND (rank,space_id,entity_id)>($2,$3,$4) ORDER BY rank,space_id,entity_id LIMIT $5";

#[derive(sqlx::FromRow)]
struct PinCandidateRow {
    rank: i64,
    note_space: String,
    note_id: String,
}
#[derive(sqlx::FromRow)]
struct SetCandidateRow {
    rank: i64,
    target_space: String,
    set_id: String,
    owner_id: String,
    home_space: String,
    note_refs: String,
}
#[derive(sqlx::FromRow)]
struct FavoriteCandidateRow {
    rank: i64,
    space_id: String,
    entity_id: String,
}
#[derive(Eq, PartialEq, Ord, PartialOrd)]
struct ScopeItem {
    level: i64,
    rank: i64,
    entry: String,
    item_index: usize,
    note_space: String,
    note_id: String,
    set_home: Option<(String, String)>,
}
async fn load_bootstrap_scope_items(
    service: &ControlService,
    tx: &mut Transaction,
    current: &AccountContext,
    project: &str,
    space: &str,
    personal: &str,
) -> Result<Vec<ScopeItem>, PortError> {
    let mut targets = Vec::with_capacity(3);
    if !project.is_empty() {
        targets.push((0_i64, "project", project));
    }
    if !space.is_empty() {
        targets.push((1_i64, "space", space));
    }
    if !personal.is_empty() {
        targets.push((2_i64, "personal", personal));
    }
    let mut scope_items = Vec::new();
    for (level, kind, target_id) in targets {
        let pins = rows!(
            tx,
            PinCandidateRow,
            fetch_all,
            BOOTSTRAP_SCOPE_PINS_SQLITE_SQL,
            BOOTSTRAP_SCOPE_PINS_POSTGRES_SQL;
            kind,
            target_id
        )?;
        if pins.len() > MAX_BOOTSTRAP_SCOPE_ROWS {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        for pin in pins {
            if scope_items.len() >= MAX_BOOTSTRAP_SCOPE_ITEMS {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            scope_items.push(ScopeItem {
                level,
                rank: pin.rank,
                entry: format!("n:{}:{}", pin.note_space, pin.note_id),
                item_index: 0,
                note_space: pin.note_space,
                note_id: pin.note_id,
                set_home: None,
            });
        }
        let sets = rows!(
            tx,
            SetCandidateRow,
            fetch_all,
            BOOTSTRAP_SCOPE_SETS_SQLITE_SQL,
            BOOTSTRAP_SCOPE_SETS_POSTGRES_SQL;
            kind,
            target_id
        )?;
        if sets.len() > MAX_BOOTSTRAP_SCOPE_ROWS {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let target_project = (kind == "project")
            .then(|| serde_json::from_str::<FolderRef>(target_id).ok())
            .flatten();
        let mut parsed_sets = Vec::with_capacity(sets.len());
        let mut need_check: Vec<(String, SpaceId)> = Vec::new();
        for set in sets {
            let home = SpaceId::parse(&set.home_space)?;
            let Some(grant) = current.auth().spaces().get(&home) else {
                continue;
            };
            if grant.read_classes.is_empty() {
                continue;
            }
            let needs_db_check = if let Some(project_root) = &grant.project_root {
                let matches_current_target = set.target_space == home.as_str()
                    && target_project.as_ref().is_some_and(|folder| {
                        folder.space_id == home && &folder.folder_id == project_root
                    });
                !matches_current_target
            } else {
                false
            };
            if needs_db_check {
                need_check.push((set.set_id.clone(), home));
            }
            parsed_sets.push((set, needs_db_check));
        }
        let admitted_sets = if need_check.is_empty() {
            std::collections::BTreeSet::new()
        } else {
            let pairs: Vec<(&str, &SpaceId)> = need_check
                .iter()
                .map(|(set_id, home)| (set_id.as_str(), home))
                .collect();
            service
                .check_bundle_attachments_batch_db(tx, current, &pairs)
                .await?
        };
        for (set, needs_db_check) in parsed_sets {
            if needs_db_check && !admitted_sets.contains(&set.set_id) {
                continue;
            }
            if set.note_refs.len() > 65536 {
                return Err(invalid(ValidationReason::InvalidState));
            }
            let notes: Vec<NoteRef> = serde_json::from_str(&set.note_refs)
                .map_err(|_| invalid(ValidationReason::InvalidState))?;
            if notes.len() > 200 {
                return Err(invalid(ValidationReason::InvalidState));
            }
            let entry = format!("s:{}", set.set_id);
            let set_home = Some((set.home_space, set.owner_id));
            for (idx, note) in notes.into_iter().enumerate() {
                if scope_items.len() >= MAX_BOOTSTRAP_SCOPE_ITEMS {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
                scope_items.push(ScopeItem {
                    level,
                    rank: set.rank,
                    entry: entry.clone(),
                    item_index: idx,
                    note_space: note.space_id.to_string(),
                    note_id: note.note_id.to_string(),
                    set_home: set_home.clone(),
                });
            }
        }
    }
    scope_items.sort();
    Ok(scope_items)
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapFavCursor {
    rank: i64,
    space: SpaceId,
    note: NoteId,
}
fn deserialize_required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapCursor {
    version: u8,
    scope: ContentDigest,
    after: i64,
    #[serde(deserialize_with = "deserialize_required_option")]
    fav_after: Option<BootstrapFavCursor>,
}
#[derive(sqlx::FromRow)]
struct EntryQueryRow {
    kind: String,
    space: String,
    entity: String,
    rank: i64,
    target_space: String,
    set_owner: String,
    set_home: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryRow {
    kind: String,
    space: String,
    entity: String,
    rank: i64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryCursor {
    version: u8,
    scope: ContentDigest,
    last: EntryRow,
}

impl ControlService {
    pub async fn bootstrap_context(
        &self,
        ctx: AccountContext,
        id: EpisodeId,
        space: Option<SpaceId>,
        page: ControlPageRequest,
    ) -> Result<BootstrapContext, PortError> {
        Box::pin(self.bootstrap_context_inner(ctx, id, space, page)).await
    }

    async fn bootstrap_context_inner(
        &self,
        ctx: AccountContext,
        id: EpisodeId,
        space: Option<SpaceId>,
        page: ControlPageRequest,
    ) -> Result<BootstrapContext, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut rtx, auth) = self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let current = AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
        let first_db = budget
            .run(
                async {
                    let owner =
                        user_read(rtx.inner_mut(), current.auth().principal().as_str()).await?;
                    let loaded_ep = self.load_episode_db(rtx.inner_mut(), &current, &id).await?;
                    Ok::<_, PortError>((owner, loaded_ep))
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        let (owner, loaded_ep) = first_db?;
        let had_project = loaded_ep.row.project_id.is_some();
        let (mut episode, role_to_overlay, selected, personal, mut space_cache) = budget
            .run(
                async {
                    let mut space_cache = std::collections::BTreeMap::new();
                    let (episode, role_to_overlay) =
                        self.resolve_episode_catalog(&current, loaded_ep).await?;
                    let selected = if let Some(space) = space {
                        if current.auth().is_instance_space(&space) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let Some(grant) = current.auth().spaces().get(&space) else {
                            return Err(DomainError::ResourceNotFound.into());
                        };
                        if grant.read_classes.is_empty() {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        if episode.project_hint.is_none()
                            && !current.auth().can_access_space_wide(&space)
                        {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        if !matches!(space_cache.get(&space), Some(Some(_))) {
                            let info = self.catalog_space(&current, &space).await?;
                            space_cache.insert(space.clone(), Some(info));
                        }
                        if episode
                            .project_hint
                            .as_ref()
                            .is_some_and(|project| project.space_id != space)
                        {
                            return Err(invalid(ValidationReason::ScopeMismatch));
                        }
                        Some(space)
                    } else if let Some(project) = &episode.project_hint {
                        Some(project.space_id.clone())
                    } else if !had_project {
                        owner
                            .personal_space_id
                            .as_deref()
                            .map(SpaceId::parse)
                            .transpose()?
                            .filter(|space| current.auth().can_access_space_wide(space))
                    } else {
                        None
                    };
                    if let Some(space) = &selected
                        && !matches!(space_cache.get(space), Some(Some(_)))
                    {
                        let info = self.catalog_space(&current, space).await?;
                        space_cache.insert(space.clone(), Some(info));
                    }
                    let personal = if let Some(value) = &owner.personal_space_id {
                        let space = SpaceId::parse(value)?;
                        if current.auth().can_access_space_wide(&space) {
                            match space_cache.get(&space) {
                                Some(Some(_)) => owner.user_id.clone(),
                                Some(None) => String::new(),
                                None => match self.catalog_space(&current, &space).await {
                                    Ok(info) => {
                                        space_cache.insert(space, Some(info));
                                        owner.user_id.clone()
                                    }
                                    Err(error) if hidden(&error) => {
                                        space_cache.insert(space, None);
                                        String::new()
                                    }
                                    Err(error) => return Err(error),
                                },
                            }
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    };
                    Ok::<_, PortError>((episode, role_to_overlay, selected, personal, space_cache))
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        let had_overlay_candidate = role_to_overlay.is_some();
        let mut rtx = self.store.read(budget.clone()).await?;
        let second_db = budget
            .run(
                async {
                    let role_enabled = if let Some(reference) = role_to_overlay {
                        if !super::super::abilities::is_ability_muted_db(
                            rtx.inner_mut(),
                            current.auth().principal(),
                            &reference.identity,
                        )
                        .await?
                        {
                            Some(reference)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let space_scope = selected
                        .as_ref()
                        .filter(|space| current.auth().can_access_space_wide(space));
                    let scope = self
                        .context_digest(
                            rtx.inner_mut(),
                            &current,
                            (
                                "bootstrap",
                                &id,
                                episode.updated_at_ms,
                                &selected,
                                &space_scope,
                                &episode.project_hint,
                                &personal,
                            ),
                        )
                        .await?;
                    let cursor: Option<BootstrapCursor> = page
                        .continuation()
                        .map(|value| {
                            serde_json::from_str(value)
                                .map_err(|_| invalid(ValidationReason::InvalidQuery))
                        })
                        .transpose()?;
                    if cursor.as_ref().is_some_and(|cursor| {
                        cursor.version != 1 || cursor.scope != scope || cursor.after < 0
                    }) {
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                    let project = episode
                        .project_hint
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(|_| invalid(ValidationReason::InvalidState))?
                        .unwrap_or_default();
                    let space_str = space_scope.map_or("", SpaceId::as_str);
                    let raw_scope_items = load_bootstrap_scope_items(
                        self,
                        rtx.inner_mut(),
                        &current,
                        &project,
                        space_str,
                        &personal,
                    )
                    .await?;
                    Ok::<_, PortError>((role_enabled, scope, cursor, raw_scope_items))
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        let (role_enabled, scope, cursor, raw_scope_items) = second_db?;
        if let Some(reference) = role_enabled {
            episode.active_role = Some(reference);
        } else if had_overlay_candidate {
            episode.diagnostics.push(EpisodeDiagnostic::RoleUnavailable);
        }
        let (scope_notes, seen_scope) = budget
            .run(
                async {
                    let mut seen = std::collections::BTreeSet::new();
                    let mut scope_notes = Vec::new();
                    for item in raw_scope_items {
                        if let Some((home_str, set_owner)) = &item.set_home {
                            let home_space = SpaceId::parse(home_str)?;
                            let home_kind = match space_cache.get(&home_space) {
                                Some(Some(info)) => Some(info.space.kind),
                                Some(None) => None,
                                None => match self.catalog_space(&current, &home_space).await {
                                    Ok(info) => {
                                        let kind = info.space.kind;
                                        space_cache.insert(home_space, Some(info));
                                        Some(kind)
                                    }
                                    Err(error) if hidden(&error) => {
                                        space_cache.insert(home_space, None);
                                        None
                                    }
                                    Err(error) => return Err(error),
                                },
                            };
                            let Some(kind) = home_kind else {
                                continue;
                            };
                            if kind == SpaceKind::Personal
                                && set_owner != current.auth().principal().as_str()
                            {
                                continue;
                            }
                        }
                        let note = NoteRef {
                            space_id: SpaceId::parse(&item.note_space)?,
                            note_id: NoteId::parse(&item.note_id)?,
                        };
                        if seen.insert((note.space_id.clone(), note.note_id.clone())) {
                            scope_notes.push(note);
                        }
                    }
                    Ok::<_, PortError>((scope_notes, seen))
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        let scope_skip = cursor
            .as_ref()
            .map(|c| usize::try_from(c.after).map_err(|_| invalid(ValidationReason::CursorStale)))
            .transpose()?
            .unwrap_or(0);
        let fav_start = cursor.as_ref().and_then(|c| c.fav_after.clone());
        if scope_skip > scope_notes.len()
            || (fav_start.is_some() && scope_skip != scope_notes.len())
        {
            return Err(invalid(ValidationReason::CursorStale));
        }

        let target = usize::from(page.limit());
        let mut emitted = 0usize;
        let mut pinned = Vec::new();
        let mut favorites = Vec::new();
        let mut unavailable = 0u32;
        let mut has_more = false;
        let mut next_scope_after = scope_skip;
        let mut last_fav_cursor = fav_start.clone();

        budget
            .run(
                async {
                    let window: Vec<&NoteRef> =
                        scope_notes.iter().skip(scope_skip).take(target).collect();
                    let visible_notes = if window.is_empty() {
                        std::collections::BTreeSet::new()
                    } else {
                        self.catalog_visible_notes_batch(
                            &current,
                            window.iter().copied().cloned().collect(),
                        )
                        .await?
                    };
                    for note in window {
                        if visible_notes.contains(note) {
                            pinned.push(note.clone());
                        } else {
                            unavailable += 1;
                        }
                        emitted += 1;
                        next_scope_after += 1;
                    }
                    if scope_notes.len() > scope_skip.saturating_add(emitted) {
                        has_more = true;
                    }
                    Ok::<_, PortError>(())
                },
                CommitEffect::NotCommitted,
            )
            .await?;

        if !has_more {
            let (fav_items, fav_unavail, fav_more, fav_last) =
                Box::pin(self.bootstrap_favorites_page(
                    &budget,
                    &current,
                    &owner.user_id,
                    &seen_scope,
                    fav_start,
                    target.saturating_sub(emitted),
                    page.limit(),
                ))
                .await?;
            favorites.extend(fav_items);
            unavailable = unavailable.saturating_add(fav_unavail);
            has_more = fav_more;
            last_fav_cursor = fav_last;
        }

        let continuation = if has_more {
            Some(
                serde_json::to_string(&BootstrapCursor {
                    version: 1,
                    scope,
                    after: next_scope_after as i64,
                    fav_after: last_fav_cursor,
                })
                .map_err(|_| invalid(ValidationReason::InvalidState))?,
            )
        } else {
            None
        };
        let readable_spaces = current
            .auth()
            .spaces()
            .iter()
            .filter(|(space, grant)| {
                !current.auth().is_instance_space(space) && !grant.read_classes.is_empty()
            })
            .map(|(space, _)| space.clone())
            .collect();
        Ok(BootstrapContext {
            episode,
            selection: ContextSelection {
                space: selected,
                pinned,
                favorites,
                readable_spaces,
                unavailable,
            },
            continuation,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn bootstrap_favorites_page(
        &self,
        budget: &OperationBudget,
        current: &AccountContext,
        owner_id: &str,
        seen_scope: &std::collections::BTreeSet<(SpaceId, NoteId)>,
        fav_start: Option<BootstrapFavCursor>,
        remaining_slots: usize,
        page_limit: u16,
    ) -> Result<(Vec<NoteRef>, u32, bool, Option<BootstrapFavCursor>), PortError> {
        const MAX_SCAN: usize = 4096;
        let batch_limit = i64::from(page_limit).saturating_add(1).max(16);
        let mut scan_cursor = fav_start.clone();
        let mut last_fav_cursor = fav_start;
        let mut favorites = Vec::new();
        let mut unavailable = 0u32;
        let mut emitted = 0usize;
        let mut has_more = false;
        let mut scanned = 0usize;
        loop {
            let fetch_limit = batch_limit.min(
                i64::try_from((MAX_SCAN + 1).saturating_sub(scanned))
                    .unwrap_or(1)
                    .max(1),
            );
            let mut ftx = self.store.read(budget.clone()).await?;
            let batch_res = budget
                .run(
                    async {
                        let favs = match &scan_cursor {
                            None => rows!(
                                ftx.inner_mut(),
                                FavoriteCandidateRow,
                                fetch_all,
                                BOOTSTRAP_FAVORITES_FIRST_SQLITE_SQL,
                                BOOTSTRAP_FAVORITES_FIRST_POSTGRES_SQL;
                                owner_id,
                                fetch_limit
                            )?,
                            Some(prev) => rows!(
                                ftx.inner_mut(),
                                FavoriteCandidateRow,
                                fetch_all,
                                BOOTSTRAP_FAVORITES_AFTER_SQLITE_SQL,
                                BOOTSTRAP_FAVORITES_AFTER_POSTGRES_SQL;
                                owner_id,
                                prev.rank,
                                prev.space.as_str(),
                                prev.note.as_str(),
                                fetch_limit
                            )?,
                        };
                        Ok::<_, PortError>(favs)
                    },
                    CommitEffect::NotCommitted,
                )
                .await;
            budget.run(ftx.finish(), CommitEffect::NotCommitted).await?;
            let favs = batch_res?;
            let batch_len = favs.len();
            budget
                .run(
                    async {
                        let mut parsed = Vec::with_capacity(batch_len);
                        let mut batch_notes = Vec::new();
                        for fav in favs {
                            let fav_space = SpaceId::parse(&fav.space_id)?;
                            let fav_note = NoteId::parse(&fav.entity_id)?;
                            let readable = current
                                .auth()
                                .spaces()
                                .get(&fav_space)
                                .is_some_and(|grant| !grant.read_classes.is_empty());
                            let is_dup =
                                seen_scope.contains(&(fav_space.clone(), fav_note.clone()));
                            let note_opt = if readable && !is_dup {
                                let note = NoteRef {
                                    space_id: fav_space.clone(),
                                    note_id: fav_note.clone(),
                                };
                                batch_notes.push(note.clone());
                                Some(note)
                            } else {
                                None
                            };
                            parsed.push((fav.rank, fav_space, fav_note, note_opt));
                        }
                        let visible_notes = if batch_notes.is_empty() {
                            std::collections::BTreeSet::new()
                        } else {
                            self.catalog_visible_notes_batch(current, batch_notes)
                                .await?
                        };
                        for (rank, fav_space, fav_note, note_opt) in parsed {
                            scanned = scanned.saturating_add(1);
                            if scanned > MAX_SCAN {
                                return Err(invalid(ValidationReason::BudgetExceeded));
                            }
                            let fav_key = BootstrapFavCursor {
                                rank,
                                space: fav_space,
                                note: fav_note,
                            };
                            scan_cursor = Some(fav_key.clone());
                            let Some(note) = note_opt else {
                                continue;
                            };
                            if visible_notes.contains(&note) {
                                if emitted == remaining_slots {
                                    has_more = true;
                                    break;
                                }
                                favorites.push(note);
                                emitted += 1;
                                last_fav_cursor = Some(fav_key);
                            } else {
                                let out_of_project_fav =
                                    !current.auth().can_access_space_wide(&note.space_id);
                                if !out_of_project_fav {
                                    if emitted == remaining_slots {
                                        has_more = true;
                                        break;
                                    }
                                    unavailable += 1;
                                    emitted += 1;
                                    last_fav_cursor = Some(fav_key);
                                }
                            }
                        }
                        Ok::<_, PortError>(())
                    },
                    CommitEffect::NotCommitted,
                )
                .await?;
            if has_more || batch_len < usize::try_from(fetch_limit).unwrap_or(usize::MAX) {
                break;
            }
        }
        Ok((favorites, unavailable, has_more, last_fav_cursor))
    }
    pub async fn list_context_entries(
        &self,
        ctx: AccountContext,
        scope: ContextScope,
        page: ControlPageRequest,
    ) -> Result<ControlPage<ContextEntryInfo>, PortError> {
        Box::pin(self.list_context_entries_inner(ctx, scope, page)).await
    }

    async fn list_context_entries_inner(
        &self,
        ctx: AccountContext,
        scope: ContextScope,
        page: ControlPageRequest,
    ) -> Result<ControlPage<ContextEntryInfo>, PortError> {
        const MAX_SCAN: usize = 4096;
        let budget = OperationBudget::new(ctx.budget.clone());
        let (mut tx, auth) = self
            .open_revalidated_read(&budget, &ctx.budget.request, ctx.auth())
            .await?;
        let current = AccountContext::new(auth, budget.context(ctx.budget.request.clone()));
        let init_result = budget
            .run(
                async {
                    let owner =
                        user_read(tx.inner_mut(), current.auth().principal().as_str()).await?;
                    let key = scope_key(&owner, &scope)?;
                    Self::context_scope_grant_ok(current.auth(), &scope, &key)?;
                    let digest = self
                        .context_digest(tx.inner_mut(), &current, ("context-entries", &key))
                        .await?;
                    let cursor: Option<EntryCursor> = page
                        .continuation()
                        .map(|value| {
                            serde_json::from_str(value)
                                .map_err(|_| invalid(ValidationReason::InvalidQuery))
                        })
                        .transpose()?;
                    if cursor.as_ref().is_some_and(|cursor| {
                        cursor.version != 1
                            || cursor.scope != digest
                            || !matches!(cursor.last.kind.as_str(), "note" | "set")
                    }) {
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                    let after = cursor.map_or(
                        EntryRow {
                            rank: i64::MIN,
                            kind: String::new(),
                            space: String::new(),
                            entity: String::new(),
                        },
                        |cursor| cursor.last,
                    );
                    Ok::<_, PortError>((key, digest, after))
                },
                CommitEffect::NotCommitted,
            )
            .await;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        let (key, digest, mut after) = init_result?;
        budget
            .run(
                self.context_scope_read(&current, &scope, &key),
                CommitEffect::NotCommitted,
            )
            .await?;
        let target = usize::from(page.limit());
        let mut batch_limit = i64::from(page.limit()).saturating_add(1).max(16);
        let allowed_spaces: Vec<String> = current
            .auth()
            .spaces()
            .keys()
            .map(|id| id.as_str().to_owned())
            .collect();
        let allowed_spaces_pipe = if allowed_spaces.is_empty() {
            String::new()
        } else {
            format!("|{}|", allowed_spaces.join("|"))
        };
        let mut items = Vec::with_capacity(target);
        let mut last_visible: Option<EntryRow> = None;
        let mut has_more = false;
        let mut scanned = 0usize;
        let mut set_space_cache: BTreeMap<SpaceId, Option<SpaceKind>> = BTreeMap::new();
        loop {
            let fetch_limit = batch_limit.min(
                i64::try_from((MAX_SCAN + 1).saturating_sub(scanned))
                    .unwrap_or(1)
                    .max(1),
            );
            let mut tx = self.store.read(budget.clone()).await?;
            let batch_result = budget
                .run(
                    async {
                        let batch: Vec<EntryQueryRow> = match tx.inner_mut() {
                            Transaction::Sqlite(tx) => {
                                sqlx::query_as(include_str!("entries.sqlite.sql"))
                                    .bind(&key.kind)
                                    .bind(&key.id)
                                    .bind(after.rank)
                                    .bind(&after.kind)
                                    .bind(&after.space)
                                    .bind(&after.entity)
                                    .bind(fetch_limit)
                                    .bind(&allowed_spaces_pipe)
                                    .fetch_all(&mut **tx)
                                    .await
                                    .map_err(crate::error::database_not_committed)?
                            }
                            Transaction::Postgres(tx) => {
                                sqlx::query_as(include_str!("entries.postgres.sql"))
                                    .bind(&key.kind)
                                    .bind(&key.id)
                                    .bind(after.rank)
                                    .bind(&after.kind)
                                    .bind(&after.space)
                                    .bind(&after.entity)
                                    .bind(fetch_limit)
                                    .bind(&allowed_spaces)
                                    .fetch_all(&mut **tx)
                                    .await
                                    .map_err(crate::error::database_not_committed)?
                            }
                        };
                        let batch_len = batch.len();
                        let mut next_after = EntryRow {
                            kind: after.kind.clone(),
                            space: after.space.clone(),
                            entity: after.entity.clone(),
                            rank: after.rank,
                        };
                        let target_project = (key.kind == "project")
                            .then(|| serde_json::from_str::<FolderRef>(&key.id).ok())
                            .flatten();
                        let mut need_check: Vec<(String, SpaceId)> = Vec::new();
                        let mut parsed_homes: Vec<Option<SpaceId>> = Vec::with_capacity(batch_len);
                        for qrow in &batch {
                            if qrow.kind == "set" {
                                let _set_id = ContextSetId::parse(&qrow.entity)?;
                                let home = SpaceId::parse(&qrow.set_home)?;
                                if let Some(grant) = current.auth().spaces().get(&home)
                                    && !grant.read_classes.is_empty()
                                    && let Some(project_root) = &grant.project_root
                                {
                                    let matches_current_target = qrow.target_space == home.as_str()
                                        && target_project.as_ref().is_some_and(|folder| {
                                            folder.space_id == home
                                                && &folder.folder_id == project_root
                                        });
                                    if !matches_current_target {
                                        need_check.push((qrow.entity.clone(), home.clone()));
                                    }
                                }
                                parsed_homes.push(Some(home));
                            } else {
                                parsed_homes.push(None);
                            }
                        }
                        let admitted_sets = if need_check.is_empty() {
                            std::collections::BTreeSet::new()
                        } else {
                            let pairs: Vec<(&str, &SpaceId)> = need_check
                                .iter()
                                .map(|(set_id, home)| (set_id.as_str(), home))
                                .collect();
                            self.check_bundle_attachments_batch_db(tx.inner_mut(), &current, &pairs)
                                .await?
                        };
                        let mut candidates = Vec::with_capacity(batch_len);
                        let mut skipped_since_last = 0usize;
                        for (qrow, parsed_home) in batch.into_iter().zip(parsed_homes) {
                            let row = EntryRow {
                                kind: qrow.kind,
                                space: qrow.space,
                                entity: qrow.entity,
                                rank: qrow.rank,
                            };
                            next_after = EntryRow {
                                kind: row.kind.clone(),
                                space: row.space.clone(),
                                entity: row.entity.clone(),
                                rank: row.rank,
                            };
                            match row.kind.as_str() {
                                "set" => {
                                    let home = parsed_home.expect("parsed set home");
                                    let Some(grant) = current.auth().spaces().get(&home) else {
                                        skipped_since_last += 1;
                                        continue;
                                    };
                                    if grant.read_classes.is_empty() {
                                        skipped_since_last += 1;
                                        continue;
                                    }
                                    if let Some(project_root) = &grant.project_root {
                                        let matches_current_target = qrow.target_space
                                            == home.as_str()
                                            && target_project.as_ref().is_some_and(|folder| {
                                                folder.space_id == home
                                                    && &folder.folder_id == project_root
                                            });
                                        if !matches_current_target
                                            && !admitted_sets.contains(&row.entity)
                                        {
                                            skipped_since_last += 1;
                                            continue;
                                        }
                                    }
                                    candidates.push((
                                        skipped_since_last,
                                        row,
                                        Some((home, qrow.set_owner)),
                                    ));
                                    skipped_since_last = 0;
                                }
                                "note" => {
                                    let space_id = SpaceId::parse(&row.space)?;
                                    if current
                                        .auth()
                                        .spaces()
                                        .get(&space_id)
                                        .is_some_and(|grant| !grant.read_classes.is_empty())
                                    {
                                        candidates.push((skipped_since_last, row, None));
                                        skipped_since_last = 0;
                                    } else {
                                        skipped_since_last += 1;
                                    }
                                }
                                _ => return Err(invalid(ValidationReason::InvalidState)),
                            }
                        }
                        Ok::<_, PortError>((batch_len, next_after, candidates, skipped_since_last))
                    },
                    CommitEffect::NotCommitted,
                )
                .await;
            budget
                .run(tx.rollback(), CommitEffect::NotCommitted)
                .await?;
            let (batch_len, next_after, candidates, trailing_skipped) = batch_result?;
            after = next_after;
            let mut batch_notes = Vec::new();
            for (_, row, _) in &candidates {
                if row.kind == "note" {
                    batch_notes.push(NoteRef {
                        space_id: SpaceId::parse(&row.space)?,
                        note_id: NoteId::parse(&row.entity)?,
                    });
                }
            }
            let visible_notes = if batch_notes.is_empty() {
                std::collections::BTreeSet::new()
            } else {
                budget
                    .run(
                        self.catalog_visible_notes_batch(&current, batch_notes),
                        CommitEffect::NotCommitted,
                    )
                    .await?
            };
            for (skipped_before, row, set_home) in candidates {
                scanned = scanned.saturating_add(skipped_before).saturating_add(1);
                if scanned > MAX_SCAN {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
                let entry = match row.kind.as_str() {
                    "set" => {
                        let Some((home_space, set_owner)) = set_home else {
                            return Err(invalid(ValidationReason::InvalidState));
                        };
                        let home_kind = match set_space_cache.get(&home_space) {
                            Some(cached) => *cached,
                            None => {
                                let looked = budget
                                    .run(
                                        async {
                                            match self.catalog_space(&current, &home_space).await {
                                                Ok(info) => Ok(Some(info.space.kind)),
                                                Err(error) if hidden(&error) => Ok(None),
                                                Err(error) => Err(error),
                                            }
                                        },
                                        CommitEffect::NotCommitted,
                                    )
                                    .await?;
                                set_space_cache.insert(home_space, looked);
                                looked
                            }
                        };
                        let Some(kind) = home_kind else {
                            continue;
                        };
                        if kind == SpaceKind::Personal
                            && set_owner != current.auth().principal().as_str()
                        {
                            continue;
                        }
                        ContextEntry::Set(ContextSetId::parse(&row.entity)?)
                    }
                    "note" => {
                        let note = NoteRef {
                            space_id: SpaceId::parse(&row.space)?,
                            note_id: NoteId::parse(&row.entity)?,
                        };
                        if !visible_notes.contains(&note) {
                            continue;
                        }
                        ContextEntry::Note(note)
                    }
                    _ => return Err(invalid(ValidationReason::InvalidState)),
                };
                if items.len() == target {
                    has_more = true;
                    break;
                }
                let rank = row.rank;
                items.push(ContextEntryInfo { entry, rank });
                last_visible = Some(row);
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
            batch_limit = batch_limit.saturating_mul(2).min(512);
        }
        let continuation = if has_more {
            let last = last_visible.expect("positive page limit");
            Some(
                serde_json::to_string(&EntryCursor {
                    version: 1,
                    scope: digest,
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
}

impl ContextAdminPort for ControlService {
    fn put_context_set(
        &self,
        ctx: AccountContext,
        request: AccountMutation<PutContextSet>,
    ) -> PortFuture<'_, ControlCommit<ContextSetInfo>> {
        Box::pin(Self::put_context_set(self, ctx, request))
    }
    fn get_context_set(
        &self,
        ctx: AccountContext,
        id: ContextSetId,
    ) -> PortFuture<'_, ContextSetInfo> {
        Box::pin(Self::get_context_set(self, ctx, id))
    }
    fn list_context_sets(
        &self,
        ctx: AccountContext,
        home: SpaceId,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ContextSetInfo>> {
        Box::pin(Self::list_context_sets(self, ctx, home, page))
    }
    fn delete_context_set(
        &self,
        ctx: AccountContext,
        request: AccountMutation<DeleteContextSet>,
    ) -> PortFuture<'_, ControlCommit<()>> {
        Box::pin(Self::delete_context_set(self, ctx, request))
    }
    fn context_scope(
        &self,
        ctx: AccountContext,
        scope: ContextScope,
    ) -> PortFuture<'_, ContextScopeInfo> {
        Box::pin(Self::context_scope(self, ctx, scope))
    }
    fn list_context_entries(
        &self,
        ctx: AccountContext,
        scope: ContextScope,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ContextEntryInfo>> {
        Box::pin(Self::list_context_entries(self, ctx, scope, page))
    }
    fn set_context_attachment(
        &self,
        ctx: AccountContext,
        request: AccountMutation<SetContextAttachment>,
    ) -> PortFuture<'_, ControlCommit<ContextScopeInfo>> {
        Box::pin(Self::set_context_attachment(self, ctx, request))
    }
    fn set_context_pin(
        &self,
        ctx: AccountContext,
        request: AccountMutation<SetContextPin>,
    ) -> PortFuture<'_, ControlCommit<ContextScopeInfo>> {
        Box::pin(Self::set_context_pin(self, ctx, request))
    }
    fn set_context_order(
        &self,
        ctx: AccountContext,
        request: AccountMutation<SetContextOrder>,
    ) -> PortFuture<'_, ControlCommit<ContextScopeInfo>> {
        Box::pin(Self::set_context_order(self, ctx, request))
    }
    fn set_favorite(
        &self,
        ctx: AccountContext,
        request: AccountMutation<SetFavorite>,
    ) -> PortFuture<'_, ControlCommit<()>> {
        Box::pin(Self::set_favorite(self, ctx, request))
    }
    fn list_favorites(
        &self,
        ctx: AccountContext,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<FavoriteInfo>> {
        Box::pin(Self::list_favorites(self, ctx, page))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_cursor_requires_explicit_fav_after_field() {
        let scope = ContentDigest::from_bytes([7; 32]);
        let missing = serde_json::json!({
            "version": 1,
            "scope": scope,
            "after": 0,
        });
        assert!(
            serde_json::from_value::<BootstrapCursor>(missing).is_err(),
            "BootstrapCursor must reject JSON omitting fav_after"
        );

        let explicit_null = serde_json::json!({
            "version": 1,
            "scope": scope,
            "after": 0,
            "fav_after": null,
        });
        let parsed: BootstrapCursor = serde_json::from_value(explicit_null).unwrap();
        assert!(parsed.fav_after.is_none());

        let with_fav = serde_json::json!({
            "version": 1,
            "scope": scope,
            "after": 2,
            "fav_after": {
                "rank": 5,
                "space": SpaceId::from_bytes([1; 16]),
                "note": NoteId::from_bytes([2; 16]),
            },
        });
        let parsed_fav: BootstrapCursor = serde_json::from_value(with_fav).unwrap();
        assert_eq!(parsed_fav.fav_after.unwrap().rank, 5);
    }
}
