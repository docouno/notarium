use std::collections::{BTreeMap, BTreeSet};

use futures_util::TryStreamExt;
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, ResourceFacts, SpaceKind, SpaceLifecycle},
    classes::{AbilityKind, ClassifiedMetadata, DocClass},
    document::{MAX_BATCH_METADATA_BYTES, charge_metadata},
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId, SpaceId, SpaceSeq},
    model::{FolderRef, HistoryScope, Lifecycle, NoteRef},
    ports::{
        AbilityIdentity, AbilityRef, AbilityScope, AbilitySkillLink, AbilitySummary,
        AccountContext, MAX_ATTACHED_SKILLS, PortFuture, ScheduleAbilityLease, SpaceContext,
    },
};
use notarium_syntax::ability::{
    ABILITIES_FOLDER_SLUG, parse_ability_frontmatter, project_abilities_folder_slug,
};

use crate::{
    CanonicalStore, SpaceRecord,
    codec::{
        RevisionMetadataPayload, doc_class_from_db, internal_not_committed, lifecycle_from_db,
    },
    domain::common::{
        BatchNoteHead, FolderAncestryCache, FolderAncestryFacts, NoteRevisionMetaRow,
        RawAncestryRow, build_resource_facts_tx, load_active_abilities_folders_batch_tx,
        load_note_head_row_tx, load_note_heads_batch_tx, load_note_revisions_batch_tx,
    },
    runtime::{
        load_space_record, pg_read_error, purge_fenced_note_ids_tx, read_immutable_revision_tx,
    },
    sql_exec::BackendConn,
};

use super::folder_metadata;

const MAX_ABILITIES_PER_FOLDER: i64 = notarium_core::ports::MAX_ABILITIES_PER_FOLDER as i64;
const MAX_PROJECT_ABILITIES_PROJECTS: usize = notarium_core::ports::MAX_PROJECT_ABILITIES_PROJECTS;
const MAX_PROJECT_ABILITIES_BATCH: i64 = notarium_core::ports::MAX_PROJECT_ABILITIES_BATCH as i64;

struct SchedulePin {
    guard: Option<super::egress::CanonicalDisclosureGuard>,
    history: HistoryScope,
    abilities: Vec<AbilitySummary>,
}

impl ScheduleAbilityLease for SchedulePin {
    fn history(&self) -> &HistoryScope {
        &self.history
    }

    fn abilities(&self) -> &[AbilitySummary] {
        &self.abilities
    }

    fn pin_deadline(&self) -> Option<std::time::Instant> {
        self.guard
            .as_ref()
            .and_then(|g| g.pg_hold_deadline().map(tokio::time::Instant::into_std))
    }

    fn close(&mut self) -> PortFuture<'_, ()> {
        Box::pin(async move {
            if let Some(guard) = self.guard.take() {
                guard.release_clean().await;
            }
            Ok(())
        })
    }
}

async fn find_active_abilities_folder_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    project: Option<&FolderId>,
    cache: &mut FolderAncestryCache,
) -> Result<Option<FolderId>, PortError> {
    let parent = project.unwrap_or(&space.root_folder_id);
    let slug = project.map_or(ABILITIES_FOLDER_SLUG, |id| {
        project_abilities_folder_slug(id == &space.root_folder_id)
    });
    let sql = "SELECT folder_id, parent_folder_id, is_root, is_project, slug, slug_fold,
                      write_lock_json IS NOT NULL AS write_locked, lifecycle_state, cover_note_id,
                      head_rev_id, updated_seq FROM folder_heads
               WHERE space_id = $1 AND parent_folder_id = $2
                 AND slug_fold = $3 AND lifecycle_state = 'active'
                 AND is_root = 0 AND is_project = 0
               LIMIT 1";
    let raw: Option<RawAncestryRow> = db!(read tx, sqlx::query_as(sql), fetch_optional,
        space.scope.space_id.as_str(), parent.as_str(), slug)?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let row = raw.decode()?;
    let id = row.folder_id.clone();
    cache.insert_preloaded_row(space.scope.space_id.clone(), row);
    Ok(Some(id))
}

pub(super) struct PreloadedAbilityNotes {
    pub(super) fenced: std::collections::HashSet<NoteId>,
    pub(super) heads: BTreeMap<NoteId, BatchNoteHead>,
    pub(super) revs: BTreeMap<RevisionId, NoteRevisionMetaRow>,
}

pub(super) async fn preload_ability_notes_batch_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    note_ids: &[NoteId],
    ancestry_cache: &mut FolderAncestryCache,
    remaining: &mut usize,
) -> Result<PreloadedAbilityNotes, PortError> {
    if note_ids.is_empty() {
        return Ok(PreloadedAbilityNotes {
            fenced: std::collections::HashSet::new(),
            heads: BTreeMap::new(),
            revs: BTreeMap::new(),
        });
    }
    let mut unique: Vec<NoteId> = note_ids.to_vec();
    unique.sort();
    unique.dedup();
    let fenced = purge_fenced_note_ids_tx(tx, &space.scope.space_id, &unique).await?;
    let unfenced: Vec<NoteId> = unique
        .into_iter()
        .filter(|id| !fenced.contains(id))
        .collect();
    let heads = if unfenced.is_empty() {
        BTreeMap::new()
    } else {
        load_note_heads_batch_tx(tx, &space.scope.space_id, &unfenced).await?
    };
    let mut rev_ids: Vec<RevisionId> = heads.values().map(|h| h.head_rev_id.clone()).collect();
    rev_ids.sort();
    rev_ids.dedup();
    let revs = if rev_ids.is_empty() {
        BTreeMap::new()
    } else {
        load_note_revisions_batch_tx(
            tx,
            &space.scope.space_id,
            &rev_ids,
            Some(space.scope.incarnation.as_bytes().as_slice()),
            remaining,
        )
        .await?
    };
    let parents: Vec<FolderId> = heads.values().map(|h| h.parent_folder_id.clone()).collect();
    if !parents.is_empty() {
        ancestry_cache
            .preload_batch_tx(tx, &space.scope.space_id, &parents)
            .await?;
    }
    Ok(PreloadedAbilityNotes {
        fenced,
        heads,
        revs,
    })
}

/// A directory move can change a skill's scope without changing its revision.
/// Reuse the same ancestry as authorization, including on receipt replay.
pub(crate) fn check_ability_scope(
    facts: &ResourceFacts,
    ancestry: &FolderAncestryFacts,
    expected: Option<&AbilityScope>,
) -> Result<(), PortError> {
    if let Some(expected) = expected
        && (facts.class != DocClass::Skill
            || ancestry.ability_scope(&facts.space).as_ref() != Some(expected))
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

/// The placement check only observed the nearest existing folder. Resolve
/// the actual directory after creating the suffix in the same transaction.
pub(crate) async fn check_created_ability_directory_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    parent: &FolderId,
    class: DocClass,
    expected: Option<&AbilityScope>,
) -> Result<(), PortError> {
    if expected.is_none() {
        return Ok(());
    }
    let (facts, ancestry) =
        build_resource_facts_tx(tx, &space.space, parent, class, None, None, true).await?;
    check_ability_scope(&facts, &ancestry, expected)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn summary_from_note_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    note_id: &NoteId,
    parent_folder_id: &FolderId,
    slug: &str,
    head_rev_id: &RevisionId,
    doc_class: DocClass,
    lifecycle: Lifecycle,
    content_digest: Option<ContentDigest>,
    updated_seq: SpaceSeq,
    preloaded_metadata: Option<Option<Vec<u8>>>,
    ancestry_cache: &mut FolderAncestryCache,
    ignore_keeper_pin_mask: bool,
) -> Result<Option<AbilitySummary>, PortError> {
    if doc_class != DocClass::Skill || lifecycle != Lifecycle::Active {
        return Ok(None);
    }
    let (facts, ancestry) = match ancestry_cache
        .build_resource_facts_tx(
            tx,
            &space.space,
            parent_folder_id,
            doc_class,
            None,
            Some(note_id.clone()),
            true,
        )
        .await
    {
        Ok(pair) => pair,
        Err(PortError::Domain(DomainError::ResourceNotFound)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some(scope) = ancestry.ability_scope(&space.space) else {
        // A skill outside an ability directory has no authoring scope.
        return Ok(None);
    };
    let visible = if ignore_keeper_pin_mask {
        auth.can_view_skill_for_shadowing(&facts, matches!(scope, AbilityScope::Space(_)))
    } else {
        auth.can_view_resource(&facts).is_ok()
    };
    if !visible {
        return Ok(None);
    }

    let digest = content_digest.ok_or_else(|| {
        internal_not_committed(
            "ability_note_missing_digest",
            "active skill note lacks digest",
        )
    })?;
    let note_ref = NoteRef {
        space_id: space.scope.space_id.clone(),
        note_id: note_id.clone(),
    };
    let metadata = ClassifiedMetadata::from_canonical(
        note_ref.clone(),
        head_rev_id.clone(),
        facts,
        lifecycle,
        digest,
    )?;

    let raw_fields = match preloaded_metadata {
        Some(Some(bytes)) => {
            let env = crate::codec::RevisionMetadataEnvelope::decode(&bytes)?;
            match env.payload {
                RevisionMetadataPayload::Note(nm) => nm.raw_fields,
                _ => None,
            }
        }
        Some(None) => None,
        None => {
            let rev =
                read_immutable_revision_tx(tx, &space.scope, "note", note_id.as_str(), updated_seq)
                    .await?;
            match rev.map(|r| r.metadata.payload) {
                Some(RevisionMetadataPayload::Note(nm)) => nm.raw_fields,
                _ => None,
            }
        }
    };
    let (kind, name, description, skill_links, healthy) =
        match parse_ability_frontmatter(raw_fields.as_ref(), slug) {
            Ok(parsed) => (
                parsed.kind,
                parsed.name,
                parsed.description,
                parsed.skills,
                true,
            ),
            Err(_) => (
                AbilityKind::Skill,
                notarium_syntax::unicode::lookup_key(slug),
                None,
                Vec::new(),
                false,
            ),
        };
    Ok(Some(AbilitySummary {
        reference: AbilityRef {
            identity: AbilityIdentity::Note { note: note_ref },
            scope,
            revision: head_rev_id.clone(),
        },
        kind,
        name,
        description,
        lifecycle,
        healthy,
        skill_links,
        metadata: Some(metadata),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn scan_abilities_folder_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    folder_id: &FolderId,
    ancestry_cache: &mut FolderAncestryCache,
    out: &mut Vec<AbilitySummary>,
    ignore_keeper_pin_mask: bool,
    remaining: &mut usize,
) -> Result<(), PortError> {
    if !auth
        .spaces()
        .get(&space.scope.space_id)
        .is_some_and(|g| g.read_classes.contains(&DocClass::Skill))
    {
        return Ok(());
    }
    let keeper_pins: Option<Vec<&str>> =
        if matches!(auth.kind(), notarium_core::auth::PrincipalKind::Keeper(_))
            && !ignore_keeper_pin_mask
        {
            let ids: Vec<&str> = auth
                .readonly_abilities()
                .iter()
                .filter(|r| r.space_id == space.scope.space_id)
                .map(|r| r.note_id.as_str())
                .collect();
            if ids.is_empty() {
                return Ok(());
            }
            Some(ids)
        } else {
            None
        };
    let fetch_limit = MAX_ABILITIES_PER_FOLDER + 1;
    type RawAbility = (
        String,
        String,
        String,
        String,
        Option<Vec<u8>>,
        String,
        i64,
        Option<Vec<u8>>,
    );
    let postgres = tx.is_postgres();
    let mut stream = match (&mut *tx, keeper_pins) {
        (BackendConn::Sqlite(c), None) => sqlx::query_as::<_, RawAbility>(
            "SELECT nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id, nh.content_blake3,
                    nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
               FROM note_heads nh INDEXED BY idx_note_heads_active_skills
               LEFT JOIN revisions r
                 ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
              WHERE nh.space_id = $1 AND nh.parent_folder_id = $2
                AND nh.doc_class = 'skill' AND nh.lifecycle_state = 'active'
                AND NOT EXISTS (
                    SELECT 1 FROM revision_purge_fences pf
                    WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                )
              ORDER BY nh.note_id
              LIMIT $3",
        )
        .bind(space.scope.space_id.as_str())
        .bind(folder_id.as_str())
        .bind(fetch_limit)
        .fetch(&mut **c),
        (BackendConn::Sqlite(c), Some(pins)) => {
            let encoded = serde_json::to_string(&pins).map_err(|err| {
                internal_not_committed("encode_keeper_ability_pins", err.to_string())
            })?;
            sqlx::query_as::<_, RawAbility>(
                "SELECT nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id, nh.content_blake3,
                        nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
                   FROM json_each(?4) AS kp
                   CROSS JOIN note_heads nh
                   LEFT JOIN revisions r
                     ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
                  WHERE nh.space_id = ?1 AND nh.parent_folder_id = ?2
                    AND nh.note_id = kp.value
                    AND nh.doc_class = 'skill' AND nh.lifecycle_state = 'active'
                    AND NOT EXISTS (
                        SELECT 1 FROM revision_purge_fences pf
                        WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                    )
                  ORDER BY nh.note_id
                  LIMIT ?3",
            )
            .bind(space.scope.space_id.as_str())
            .bind(folder_id.as_str())
            .bind(fetch_limit)
            .bind(encoded)
            .fetch(&mut **c)
        }
        (BackendConn::Postgres(c), None) => sqlx::query_as::<_, RawAbility>(
            "SELECT nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id, nh.content_blake3,
                    nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
               FROM note_heads nh
               LEFT JOIN revisions r
                 ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
              WHERE nh.space_id = $1 AND nh.parent_folder_id = $2
                AND nh.doc_class = 'skill' AND nh.lifecycle_state = 'active'
                AND NOT EXISTS (
                    SELECT 1 FROM revision_purge_fences pf
                    WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                )
              ORDER BY nh.note_id COLLATE \"C\"
              LIMIT $3",
        )
        .bind(space.scope.space_id.as_str())
        .bind(folder_id.as_str())
        .bind(fetch_limit)
        .fetch(&mut **c),
        (BackendConn::Postgres(c), Some(pins)) => sqlx::query_as::<_, RawAbility>(
            "SELECT nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id, nh.content_blake3,
                    nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
               FROM note_heads nh
               LEFT JOIN revisions r
                 ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
              WHERE nh.space_id = $1 AND nh.parent_folder_id = $2
                AND nh.note_id = ANY($4::text[])
                AND nh.doc_class = 'skill' AND nh.lifecycle_state = 'active'
                AND NOT EXISTS (
                    SELECT 1 FROM revision_purge_fences pf
                    WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                )
              ORDER BY nh.note_id COLLATE \"C\"
              LIMIT $3",
        )
        .bind(space.scope.space_id.as_str())
        .bind(folder_id.as_str())
        .bind(fetch_limit)
        .bind(pins)
        .fetch(&mut **c),
    };
    let mut rows = Vec::new();
    while let Some(row) = stream.try_next().await.map_err(|error| {
        if postgres {
            pg_read_error("pg_list_space_abilities", error)
        } else {
            internal_not_committed("sqlite_list_space_abilities", error.to_string())
        }
    })? {
        charge_metadata(remaining, row.7.as_ref().map_or(0, Vec::len))?;
        rows.push(row);
    }
    drop(stream);
    if rows.len() > MAX_ABILITIES_PER_FOLDER as usize {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    for (note_raw, slug, class_raw, rev_raw, digest_raw, lc_raw, seq_raw, meta_bytes) in rows {
        let note_id = NoteId::parse(&note_raw)?;
        let rev_id = RevisionId::parse(&rev_raw)?;
        let doc_class = doc_class_from_db(&class_raw)?;
        let lifecycle = lifecycle_from_db(&lc_raw)?;
        let updated_seq = crate::codec::i64_to_space_seq(seq_raw)?;
        let digest = digest_raw
            .map(|b| {
                let arr: [u8; 32] = b
                    .try_into()
                    .map_err(|_| internal_not_committed("bad_digest", "expected 32 bytes"))?;
                Ok::<_, PortError>(ContentDigest::from_bytes(arr))
            })
            .transpose()?;
        if let Some(summary) = summary_from_note_tx(
            tx,
            auth,
            space,
            &note_id,
            folder_id,
            &slug,
            &rev_id,
            doc_class,
            lifecycle,
            digest,
            updated_seq,
            Some(meta_bytes),
            ancestry_cache,
            ignore_keeper_pin_mask,
        )
        .await?
        {
            out.push(summary);
        }
    }
    Ok(())
}

pub(super) async fn list_space_abilities(
    store: &CanonicalStore,
    ctx: SpaceContext,
    project: Option<FolderId>,
) -> Result<Vec<AbilitySummary>, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let Some(grant) = auth.spaces().get(&scope.space_id) else {
                    return Err(DomainError::ResourceNotFound.into());
                };
                if grant.read_classes.is_empty() {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if space.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let can_read_skills = grant.read_classes.contains(&DocClass::Skill);
                let mut cache = FolderAncestryCache::default();
                let mut out = Vec::new();
                let mut remaining = MAX_BATCH_METADATA_BYTES;
                let can_read_root_abilities = space.space.kind == SpaceKind::Instance
                    || grant.project_root.is_none()
                    || (matches!(auth.kind(), notarium_core::auth::PrincipalKind::Keeper(_))
                        && !auth.readonly_abilities_in_project_only()
                        && auth.has_readonly_abilities_in_space(&space.scope.space_id));
                if can_read_skills
                    && can_read_root_abilities
                    && let Some(root_ab) =
                        find_active_abilities_folder_tx(tx, &space, None, &mut cache).await?
                {
                    scan_abilities_folder_tx(
                        tx,
                        &auth,
                        &space,
                        &root_ab,
                        &mut cache,
                        &mut out,
                        false,
                        &mut remaining,
                    )
                    .await?;
                }
                if let Some(project_id) = project
                    && space.space.kind != SpaceKind::Instance
                {
                    if !auth.can_access_project(&space.scope.space_id, &project_id) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let anc = cache
                        .load_ancestry_tx(tx, &space.scope.space_id, &project_id, true)
                        .await?;
                    auth.can_view_folder(&space.space, anc.project.as_ref())?;
                    if can_read_skills
                        && anc.project.as_ref() == Some(&project_id)
                        && let Some(proj_ab) = find_active_abilities_folder_tx(
                            tx,
                            &space,
                            Some(&project_id),
                            &mut cache,
                        )
                        .await?
                    {
                        scan_abilities_folder_tx(
                            tx,
                            &auth,
                            &space,
                            &proj_ab,
                            &mut cache,
                            &mut out,
                            false,
                            &mut remaining,
                        )
                        .await?;
                    }
                }
                out.sort_by(|a, b| {
                    a.reference
                        .scope
                        .precedence()
                        .cmp(&b.reference.scope.precedence())
                        .then_with(|| a.name.cmp(&b.name))
                        .then_with(|| a.reference.identity.cmp(&b.reference.identity))
                });
                Ok(out)
            })
        })
        .await
}

struct ProjectAbilities {
    items: Vec<AbilitySummary>,
    remaining_bytes: usize,
    remaining_rows: i64,
}

async fn batch_scan_project_abilities_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    folder_ids: &[FolderId],
    ancestry_cache: &mut FolderAncestryCache,
    out: &mut ProjectAbilities,
) -> Result<(), PortError> {
    if folder_ids.is_empty()
        || !auth
            .spaces()
            .get(&space.scope.space_id)
            .is_some_and(|g| g.read_classes.contains(&DocClass::Skill))
    {
        return Ok(());
    }
    let keeper_pins: Option<Vec<&str>> =
        if matches!(auth.kind(), notarium_core::auth::PrincipalKind::Keeper(_)) {
            let ids: Vec<&str> = auth
                .readonly_abilities()
                .iter()
                .filter(|r| r.space_id == space.scope.space_id)
                .map(|r| r.note_id.as_str())
                .collect();
            if ids.is_empty() {
                return Ok(());
            }
            Some(ids)
        } else {
            None
        };
    let ab_ids: Vec<&str> = folder_ids.iter().map(FolderId::as_str).collect();
    let fetch_limit = out.remaining_rows + 1;
    type RawAbility = (
        String,
        String,
        String,
        String,
        String,
        Option<Vec<u8>>,
        String,
        i64,
        Option<Vec<u8>>,
    );
    let postgres = tx.is_postgres();
    let mut stream = match (&mut *tx, keeper_pins) {
        (BackendConn::Sqlite(c), None) => {
            let encoded = serde_json::to_string(&ab_ids).map_err(|err| {
                internal_not_committed("encode_abilities_notes_batch", err.to_string())
            })?;
            sqlx::query_as::<_, RawAbility>(
                "SELECT nh.parent_folder_id, nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id,
                        nh.content_blake3, nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
                 FROM json_each(?2) AS j
                 CROSS JOIN note_heads nh INDEXED BY idx_note_heads_active_skills
                 LEFT JOIN revisions r
                   ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
                 WHERE nh.space_id = ?1
                   AND nh.parent_folder_id = j.value
                   AND nh.doc_class = 'skill'
                   AND nh.lifecycle_state = 'active'
                   AND NOT EXISTS (
                       SELECT 1 FROM revision_purge_fences pf
                       WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                   )
                 LIMIT ?3",
            )
            .bind(space.scope.space_id.as_str())
            .bind(encoded)
            .bind(fetch_limit)
            .fetch(&mut **c)
        }
        (BackendConn::Sqlite(c), Some(pins)) => {
            let encoded_ab = serde_json::to_string(&ab_ids).map_err(|err| {
                internal_not_committed("encode_abilities_notes_batch", err.to_string())
            })?;
            let encoded_pins = serde_json::to_string(&pins).map_err(|err| {
                internal_not_committed("encode_keeper_ability_pins", err.to_string())
            })?;
            sqlx::query_as::<_, RawAbility>(
                "SELECT nh.parent_folder_id, nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id,
                        nh.content_blake3, nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
                 FROM json_each(?4) AS kp
                 CROSS JOIN note_heads nh
                 LEFT JOIN revisions r
                   ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
                 WHERE nh.space_id = ?1
                   AND nh.note_id = kp.value
                   AND +nh.parent_folder_id IN (SELECT value FROM json_each(?2))
                   AND nh.doc_class = 'skill'
                   AND nh.lifecycle_state = 'active'
                   AND NOT EXISTS (
                       SELECT 1 FROM revision_purge_fences pf
                       WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                   )
                 LIMIT ?3",
            )
            .bind(space.scope.space_id.as_str())
            .bind(encoded_ab)
            .bind(fetch_limit)
            .bind(encoded_pins)
            .fetch(&mut **c)
        }
        (BackendConn::Postgres(c), None) => sqlx::query_as::<_, RawAbility>(
            "SELECT nh.parent_folder_id, nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id,
                    nh.content_blake3, nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
             FROM note_heads nh
             LEFT JOIN revisions r
               ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
             WHERE nh.space_id = $1
               AND nh.parent_folder_id = ANY($2::text[])
               AND nh.doc_class = 'skill'
               AND nh.lifecycle_state = 'active'
               AND NOT EXISTS (
                   SELECT 1 FROM revision_purge_fences pf
                   WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
               )
             LIMIT $3",
        )
        .bind(space.scope.space_id.as_str())
        .bind(&ab_ids)
        .bind(fetch_limit)
        .fetch(&mut **c),
        (BackendConn::Postgres(c), Some(pins)) => sqlx::query_as::<_, RawAbility>(
            "SELECT nh.parent_folder_id, nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id,
                    nh.content_blake3, nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
             FROM note_heads nh
             LEFT JOIN revisions r
               ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
             WHERE nh.space_id = $1
               AND nh.parent_folder_id = ANY($2::text[])
               AND nh.note_id = ANY($4::text[])
               AND nh.doc_class = 'skill'
               AND nh.lifecycle_state = 'active'
               AND NOT EXISTS (
                   SELECT 1 FROM revision_purge_fences pf
                   WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
               )
             LIMIT $3",
        )
        .bind(space.scope.space_id.as_str())
        .bind(&ab_ids)
        .bind(fetch_limit)
        .bind(pins)
        .fetch(&mut **c),
    };
    let mut rows = Vec::new();
    while let Some(row) = stream.try_next().await.map_err(|error| {
        if postgres {
            pg_read_error("pg_list_project_abilities", error)
        } else {
            internal_not_committed("sqlite_list_project_abilities", error.to_string())
        }
    })? {
        charge_metadata(&mut out.remaining_bytes, row.8.as_ref().map_or(0, Vec::len))?;
        rows.push(row);
    }
    drop(stream);
    if rows.len() > out.remaining_rows as usize {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    out.remaining_rows -= rows.len() as i64;
    let mut per_folder: BTreeMap<FolderId, usize> = BTreeMap::new();
    for (parent_raw, note_raw, slug, class_raw, rev_raw, digest_raw, lc_raw, seq_raw, meta_bytes) in
        rows
    {
        let folder_id = FolderId::parse(&parent_raw)?;
        let count = per_folder.entry(folder_id.clone()).or_insert(0);
        *count += 1;
        if *count > MAX_ABILITIES_PER_FOLDER as usize {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let note_id = NoteId::parse(&note_raw)?;
        let rev_id = RevisionId::parse(&rev_raw)?;
        let doc_class = doc_class_from_db(&class_raw)?;
        let lifecycle = lifecycle_from_db(&lc_raw)?;
        let updated_seq = crate::codec::i64_to_space_seq(seq_raw)?;
        let digest = digest_raw
            .map(|b| {
                let arr: [u8; 32] = b
                    .try_into()
                    .map_err(|_| internal_not_committed("bad_digest", "expected 32 bytes"))?;
                Ok::<_, PortError>(ContentDigest::from_bytes(arr))
            })
            .transpose()?;
        if let Some(summary) = summary_from_note_tx(
            tx,
            auth,
            space,
            &note_id,
            &folder_id,
            &slug,
            &rev_id,
            doc_class,
            lifecycle,
            digest,
            updated_seq,
            Some(meta_bytes),
            ancestry_cache,
            false,
        )
        .await?
        {
            out.items.push(summary);
        }
    }
    Ok(())
}

pub(super) async fn list_project_abilities(
    store: &CanonicalStore,
    ctx: SpaceContext,
    projects: Vec<FolderId>,
) -> Result<Vec<AbilitySummary>, PortError> {
    if projects.len() > MAX_PROJECT_ABILITIES_PROJECTS {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    if projects.is_empty() {
        return Ok(Vec::new());
    }
    let Some(grant) = ctx.auth().spaces().get(&ctx.scope().space_id) else {
        return Err(DomainError::ResourceNotFound.into());
    };
    if grant.read_classes.is_empty() {
        return Err(DomainError::ResourceNotFound.into());
    }
    let skills = grant.read_classes.contains(&DocClass::Skill);
    let mut projects = projects;
    projects.retain(|id| ctx.auth().can_access_project(&ctx.scope().space_id, id));
    projects.sort_unstable();
    projects.dedup();

    // Select existing ability directories before loading potentially deep
    // chains. Every page must still represent one canonical state.
    let deadline =
        crate::domain::common::CommandDeadline::start(&ctx.budget, "list_project_abilities");
    let mut budget = ctx.budget.clone();
    let mut out = ProjectAbilities {
        items: Vec::new(),
        remaining_bytes: MAX_BATCH_METADATA_BYTES,
        remaining_rows: MAX_PROJECT_ABILITIES_BATCH,
    };
    let mut pending = None;
    let mut cut = None;
    loop {
        budget.remaining = deadline.remaining(&ctx.budget)?;
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let requested = std::mem::take(&mut projects);
        let (page, rest, seq) = store
            .with_read_tx_budget(Some(&budget), |tx| {
                Box::pin(async move {
                    let space = load_space_record(tx, &scope.space_id).await?;
                    space.scope.check(&scope)?;
                    if space.space.lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    if cut.is_some_and(|seq| seq != space.last_seq) {
                        return Err(DomainError::validation(ValidationReason::CursorStale).into());
                    }
                    if space.space.kind == SpaceKind::Instance || !skills {
                        return Ok((out, None, space.last_seq));
                    }
                    let mut dirs = match pending {
                        Some(dirs) => dirs,
                        None => load_active_abilities_folders_batch_tx(
                            tx,
                            &scope.space_id,
                            &space.root_folder_id,
                            &requested,
                        )
                        .await?
                        .into_iter(),
                    };
                    let batch: Vec<_> = dirs.by_ref().take(8).collect();
                    let parents: Vec<_> = batch.iter().map(|(id, _)| id.clone()).collect();
                    let mut cache = FolderAncestryCache::default();
                    cache
                        .preload_batch_tx(tx, &scope.space_id, &parents)
                        .await?;
                    let mut folders = Vec::with_capacity(parents.len());
                    for (project_id, row) in batch {
                        let anc = match cache
                            .load_ancestry_tx(tx, &scope.space_id, &project_id, true)
                            .await
                        {
                            Ok(anc) => anc,
                            Err(PortError::Domain(
                                DomainError::ResourceNotFound | DomainError::AccessDenied,
                            )) => continue,
                            Err(error) => return Err(error),
                        };
                        if anc.project.as_ref() == Some(&project_id)
                            && auth
                                .can_view_folder(&space.space, anc.project.as_ref())
                                .is_ok()
                        {
                            folders.push(row.folder_id.clone());
                            cache.insert_preloaded_row(scope.space_id.clone(), row);
                        }
                    }
                    batch_scan_project_abilities_tx(
                        tx, &auth, &space, &folders, &mut cache, &mut out,
                    )
                    .await?;
                    Ok((out, (dirs.len() > 0).then_some(dirs), space.last_seq))
                })
            })
            .await?;
        out = page;
        if rest.is_none() {
            break;
        }
        pending = rest;
        cut = Some(seq);
    }
    out.items.sort_by(|a, b| {
        a.reference
            .scope
            .precedence()
            .cmp(&b.reference.scope.precedence())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.reference.identity.cmp(&b.reference.identity))
    });
    Ok(out.items)
}

pub(super) async fn ability_summary(
    store: &CanonicalStore,
    ctx: AccountContext,
    identity: AbilityIdentity,
) -> Result<AbilitySummary, PortError> {
    let AbilityIdentity::Note { note } = identity else {
        return Err(DomainError::ResourceNotFound.into());
    };
    let auth = ctx.auth().clone();
    store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                if auth
                    .spaces()
                    .get(&note.space_id)
                    .is_none_or(|g| g.read_classes.is_empty())
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let space = load_space_record(tx, &note.space_id).await?;
                if space.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if crate::runtime::is_note_purge_fenced_tx(
                    tx,
                    &note.space_id,
                    note.note_id.as_str(),
                )
                .await?
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let head = load_note_head_row_tx(tx, &note.space_id, &note.note_id).await?;
                let mut cache = FolderAncestryCache::default();
                let summary = summary_from_note_tx(
                    tx,
                    &auth,
                    &space,
                    &note.note_id,
                    &head.parent_folder_id,
                    &head.slug,
                    &head.head_rev_id,
                    head.doc_class,
                    head.lifecycle,
                    head.content_digest,
                    head.updated_seq,
                    None,
                    &mut cache,
                    false,
                )
                .await?;
                summary.ok_or_else(|| DomainError::ResourceNotFound.into())
            })
        })
        .await
}

pub(super) async fn locate_ability_summaries(
    store: &CanonicalStore,
    ctx: AccountContext,
    note: NoteId,
) -> Result<Vec<AbilitySummary>, PortError> {
    let auth = ctx.auth().clone();
    let spaces: Vec<String> = auth
        .spaces()
        .iter()
        .filter(|(_, grant)| grant.read_classes.contains(&DocClass::Skill))
        .map(|(id, _)| id.as_str().to_owned())
        .collect();
    if spaces.is_empty() {
        return Ok(Vec::new());
    }
    store
        .with_read_tx_budget(Some(&ctx.budget), move |tx| {
            Box::pin(async move {
                let matched: Vec<String> = match tx {
                    BackendConn::Sqlite(conn) => {
                        let encoded = serde_json::to_string(&spaces).map_err(|err| {
                            internal_not_committed("encode_locate_ability_spaces", err.to_string())
                        })?;
                        sqlx::query_scalar(
                            "SELECT nh.space_id FROM json_each($1) AS s
                             CROSS JOIN note_heads nh
                             WHERE nh.space_id = s.value
                               AND nh.doc_class = 'skill'
                               AND nh.note_id = $2
                               AND nh.lifecycle_state = 'active'
                             ORDER BY nh.space_id",
                        )
                        .bind(encoded)
                        .bind(note.as_str())
                        .fetch_all(&mut **conn)
                        .await
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query_scalar(
                            "SELECT space_id FROM note_heads
                             WHERE space_id = ANY($1)
                               AND doc_class = 'skill'
                               AND note_id = $2
                               AND lifecycle_state = 'active'
                             ORDER BY space_id COLLATE \"C\"",
                        )
                        .bind(&spaces)
                        .bind(note.as_str())
                        .fetch_all(&mut **conn)
                        .await
                    }
                }
                .map_err(|err| pg_read_error("locate_ability_summaries", err))?;
                let mut cache = FolderAncestryCache::default();
                let mut out = Vec::with_capacity(matched.len());
                for raw_space in matched {
                    let space_id = SpaceId::parse(&raw_space)?;
                    let space = match load_space_record(tx, &space_id).await {
                        Ok(space) => space,
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                        Err(err) => return Err(err),
                    };
                    if space.space.lifecycle != SpaceLifecycle::Active {
                        continue;
                    }
                    if crate::runtime::is_note_purge_fenced_tx(tx, &space_id, note.as_str()).await?
                    {
                        continue;
                    }
                    let head = match load_note_head_row_tx(tx, &space_id, &note).await {
                        Ok(head) => head,
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => continue,
                        Err(err) => return Err(err),
                    };
                    if let Some(summary) = summary_from_note_tx(
                        tx,
                        &auth,
                        &space,
                        &note,
                        &head.parent_folder_id,
                        &head.slug,
                        &head.head_rev_id,
                        head.doc_class,
                        head.lifecycle,
                        head.content_digest,
                        head.updated_seq,
                        None,
                        &mut cache,
                        false,
                    )
                    .await?
                    {
                        out.push(summary);
                    }
                }
                Ok(out)
            })
        })
        .await
}

pub(super) async fn ability_summaries(
    store: &CanonicalStore,
    ctx: AccountContext,
    identities: Vec<AbilityIdentity>,
) -> Result<Vec<AbilitySummary>, PortError> {
    if identities.is_empty() {
        return Ok(Vec::new());
    }
    if identities.len() == 1 {
        return Ok(vec![
            ability_summary(store, ctx, identities.into_iter().next().expect("one")).await?,
        ]);
    }
    let mut notes = Vec::with_capacity(identities.len());
    let mut by_space: BTreeMap<SpaceId, Vec<NoteId>> = BTreeMap::new();
    for identity in identities {
        let AbilityIdentity::Note { note } = identity else {
            return Err(DomainError::ResourceNotFound.into());
        };
        by_space
            .entry(note.space_id.clone())
            .or_default()
            .push(note.note_id.clone());
        notes.push(note);
    }
    let auth = ctx.auth().clone();
    store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let mut spaces = BTreeMap::new();
                let mut preloaded_by_space = BTreeMap::new();
                let mut remaining = MAX_BATCH_METADATA_BYTES;
                let mut cache = FolderAncestryCache::default();
                for (space_id, mut note_ids) in by_space {
                    if auth
                        .spaces()
                        .get(&space_id)
                        .is_none_or(|g| g.read_classes.is_empty())
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let space = load_space_record(tx, &space_id).await?;
                    if space.space.lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    note_ids.sort();
                    note_ids.dedup();
                    let batch = preload_ability_notes_batch_tx(
                        tx,
                        &space,
                        &note_ids,
                        &mut cache,
                        &mut remaining,
                    )
                    .await?;
                    if !batch.fenced.is_empty() || batch.heads.len() != note_ids.len() {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    preloaded_by_space.insert(space_id.clone(), batch);
                    spaces.insert(space_id, space);
                }
                let mut out = Vec::with_capacity(notes.len());
                for note in &notes {
                    let space = spaces
                        .get(&note.space_id)
                        .ok_or(DomainError::ResourceNotFound)?;
                    let batch = preloaded_by_space
                        .get(&note.space_id)
                        .ok_or(DomainError::ResourceNotFound)?;
                    let head = batch
                        .heads
                        .get(&note.note_id)
                        .ok_or(DomainError::ResourceNotFound)?;
                    let preloaded_meta = batch
                        .revs
                        .get(&head.head_rev_id)
                        .filter(|rev| rev.entity_key == note.note_id.as_str())
                        .map(|rev| Some(rev.raw_metadata.clone()));
                    let summary = summary_from_note_tx(
                        tx,
                        &auth,
                        space,
                        &note.note_id,
                        &head.parent_folder_id,
                        &head.slug,
                        &head.head_rev_id,
                        head.doc_class,
                        head.lifecycle,
                        head.content_digest,
                        head.updated_seq,
                        preloaded_meta,
                        &mut cache,
                        false,
                    )
                    .await?;
                    out.push(summary.ok_or(DomainError::ResourceNotFound)?);
                }
                Ok(out)
            })
        })
        .await
}

fn schedule_target_space(auth: &EngineAuthContext) -> Result<SpaceId, PortError> {
    let inst = auth.instance_space();
    let mut non_instance: Vec<&SpaceId> = auth
        .spaces()
        .keys()
        .filter(|id| inst != Some(*id))
        .collect();
    if non_instance.len() != 1 {
        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
    }
    let target = non_instance.pop().expect("one non-instance space").clone();
    if let Some(pin) = auth.pinned_write_space()
        && pin != &target
    {
        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
    }
    if let Some(inst_id) = inst
        && let Some(inst_grant) = auth.spaces().get(inst_id)
        && !inst_grant.write_classes.is_empty()
    {
        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
    }
    Ok(target)
}

pub(super) async fn pin_schedule_checked(
    store: &CanonicalStore,
    ctx: AccountContext,
    refs: Vec<AbilityRef>,
    muted: BTreeSet<AbilityIdentity>,
) -> Result<notarium_core::ports::ScheduleAbilityPin, PortError> {
    if refs.len() > MAX_ATTACHED_SKILLS + 1 {
        return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
    }
    let mut initial_mismatch = refs
        .iter()
        .any(|reference| muted.contains(&reference.identity));
    let target_space = schedule_target_space(ctx.auth())?;
    let grant = ctx
        .auth()
        .spaces()
        .get(&target_space)
        .ok_or(DomainError::ResourceNotFound)?;
    let mut pin_spaces = BTreeSet::from([target_space.clone()]);
    let inst_space = ctx.auth().instance_space().cloned();
    for reference in &refs {
        if let AbilityIdentity::Note { note } = &reference.identity {
            if note.space_id != target_space && inst_space.as_ref() != Some(&note.space_id) {
                initial_mismatch = true;
                continue;
            }
            pin_spaces.insert(note.space_id.clone());
        }
    }

    #[derive(Clone, Copy, Eq, PartialEq)]
    enum PinOutcome {
        Ready,
        Mismatched,
        ProjectUnavailable,
    }
    let started = std::time::Instant::now();
    let (mut guard, history, abilities, outcome) = loop {
        let mut iter_budget = ctx.budget.clone();
        iter_budget.remaining = ctx.budget.remaining.saturating_sub(started.elapsed());
        let mut guard = store
            .pin_disclosure(
                &iter_budget,
                &pin_spaces,
                &ctx.budget.cancellation,
                super::egress::PgDisclosureMode::HoldForShare,
            )
            .await?;
        let snapshot_deadline = guard.snapshot_deadline();
        let attempt = {
            let query = async {
                let (history, abilities, outcome, needs_inst_pin) = {
                    let mut tx = guard.connection();
                    let mut spaces = BTreeMap::new();
                    let mut mismatched = initial_mismatch;
                    for sid in &pin_spaces {
                        let rec = match load_space_record(&mut tx, sid).await {
                            Ok(rec) => rec,
                            Err(PortError::Domain(DomainError::ResourceNotFound))
                                if sid != &target_space =>
                            {
                                // Skip missing secondary (Instance) Space without
                                // forcing `mismatched`: if `refs` requires it, the
                                // per-ref lookup below marks `mismatched`; otherwise
                                // target-Space-only slug schedules stay valid.
                                continue;
                            }
                            Err(err) => return Err(err),
                        };
                        if rec.space.lifecycle != SpaceLifecycle::Active
                            || (sid != &target_space && rec.space.kind != SpaceKind::Instance)
                        {
                            if sid == &target_space {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            // Keep the `FOR SHARE` lock on the inactive/non-Instance
                            // secondary Space row, but omit it from active slug candidates.
                            continue;
                        }
                        spaces.insert(sid.clone(), rec);
                    }
                    let target_rec = spaces
                        .get(&target_space)
                        .ok_or(DomainError::ResourceNotFound)?;
                    if target_rec.space.kind == SpaceKind::Instance || grant.read_classes.is_empty()
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let mut project_unavailable = false;
                    if let Some(project) = &grant.project_root {
                        let reference = FolderRef {
                            space_id: target_space.clone(),
                            folder_id: project.clone(),
                        };
                        match folder_metadata(&mut tx, ctx.auth(), target_rec, reference).await {
                            Ok((_, row)) if row.is_project => {}
                            Ok(_) | Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                                project_unavailable = true;
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    let mut abilities = Vec::with_capacity(refs.len());
                    let mut live_ancestry = FolderAncestryCache::default();
                    let mut remaining = MAX_BATCH_METADATA_BYTES;
                    if project_unavailable {
                        (
                            target_rec.scope.clone(),
                            Vec::new(),
                            PinOutcome::ProjectUnavailable,
                            false,
                        )
                    } else {
                        if !mismatched {
                            let mut ref_notes_by_space: BTreeMap<SpaceId, Vec<NoteId>> =
                                BTreeMap::new();
                            for reference in &refs {
                                let AbilityIdentity::Note { note } = &reference.identity else {
                                    continue;
                                };
                                if spaces.contains_key(&note.space_id) {
                                    ref_notes_by_space
                                        .entry(note.space_id.clone())
                                        .or_default()
                                        .push(note.note_id.clone());
                                }
                            }
                            let mut preloaded_refs = BTreeMap::new();
                            for (space_id, note_ids) in ref_notes_by_space {
                                if let Some(space_rec) = spaces.get(&space_id) {
                                    let batch = preload_ability_notes_batch_tx(
                                        &mut tx,
                                        space_rec,
                                        &note_ids,
                                        &mut live_ancestry,
                                        &mut remaining,
                                    )
                                    .await?;
                                    preloaded_refs.insert(space_id, batch);
                                }
                            }
                            for reference in &refs {
                                let AbilityIdentity::Note { note } = &reference.identity else {
                                    continue;
                                };
                                let Some(space_rec) = spaces.get(&note.space_id) else {
                                    mismatched = true;
                                    break;
                                };
                                let Some(batch) = preloaded_refs.get(&note.space_id) else {
                                    mismatched = true;
                                    break;
                                };
                                if batch.fenced.contains(&note.note_id) {
                                    mismatched = true;
                                    break;
                                }
                                let Some(head) = batch.heads.get(&note.note_id) else {
                                    mismatched = true;
                                    break;
                                };
                                let preloaded_meta = batch
                                    .revs
                                    .get(&head.head_rev_id)
                                    .filter(|rev| rev.entity_key == note.note_id.as_str())
                                    .map(|rev| Some(rev.raw_metadata.clone()));
                                let Some(current) = summary_from_note_tx(
                                    &mut tx,
                                    ctx.auth(),
                                    space_rec,
                                    &note.note_id,
                                    &head.parent_folder_id,
                                    &head.slug,
                                    &head.head_rev_id,
                                    head.doc_class,
                                    head.lifecycle,
                                    head.content_digest,
                                    head.updated_seq,
                                    preloaded_meta,
                                    &mut live_ancestry,
                                    false,
                                )
                                .await?
                                else {
                                    mismatched = true;
                                    break;
                                };
                                if !current.healthy || &current.reference != reference {
                                    mismatched = true;
                                    break;
                                }
                                abilities.push(current);
                            }
                        }
                        // Guard slug-based and unqualified note-ID skill links on any pinned Role
                        // against higher-precedence shadowing or equal-precedence ambiguity.
                        let needs_slug_check = !mismatched
                            && abilities.iter().any(|item| {
                                item.kind == AbilityKind::Role
                                    && item
                                        .skill_links
                                        .iter()
                                        .any(|link| matches!(link, AbilitySkillLink::Slug(_)))
                            });
                        let has_inst_skill_grant = inst_space.as_ref().is_some_and(|inst| {
                            ctx.auth().spaces().get(inst).is_some_and(|grant| {
                                grant.read_classes.contains(&DocClass::Skill)
                                    && grant.project_root.is_none()
                            })
                        });
                        if needs_slug_check && inst_space.is_some() && !has_inst_skill_grant {
                            mismatched = true;
                        }
                        let need_inst_for_pin = (needs_slug_check || mismatched)
                            && has_inst_skill_grant
                            && inst_space
                                .as_ref()
                                .is_some_and(|inst| !pin_spaces.contains(inst));
                        if need_inst_for_pin {
                            (
                                target_rec.scope.clone(),
                                Vec::new(),
                                if mismatched {
                                    PinOutcome::Mismatched
                                } else {
                                    PinOutcome::Ready
                                },
                                true,
                            )
                        } else {
                            if !mismatched
                                && verify_schedule_shadowing_tx(
                                    &mut tx,
                                    ctx.auth(),
                                    &target_space,
                                    grant.project_root.as_ref(),
                                    &spaces,
                                    &abilities,
                                    &refs,
                                    &muted,
                                    &mut live_ancestry,
                                    &mut remaining,
                                )
                                .await?
                            {
                                mismatched = true;
                            }
                            if mismatched
                                && has_inst_skill_grant
                                && inst_space
                                    .as_ref()
                                    .is_some_and(|inst| !pin_spaces.contains(inst))
                            {
                                (
                                    target_rec.scope.clone(),
                                    Vec::new(),
                                    PinOutcome::Mismatched,
                                    true,
                                )
                            } else if mismatched {
                                (
                                    target_rec.scope.clone(),
                                    Vec::new(),
                                    PinOutcome::Mismatched,
                                    false,
                                )
                            } else {
                                (
                                    target_rec.scope.clone(),
                                    abilities,
                                    PinOutcome::Ready,
                                    false,
                                )
                            }
                        }
                    }
                };
                guard.check()?;
                Ok::<_, PortError>((history, abilities, outcome, needs_inst_pin))
            };
            tokio::select! {
                biased;
                _ = ctx.budget.cancellation.cancelled() => Err(super::egress::cancelled()),
                _ = tokio::time::sleep_until(snapshot_deadline) => Err(super::egress::expired()),
                result = query => result,
            }
        };
        match attempt {
            Ok((_, _, _, true)) => {
                guard.release_clean().await;
                if let Some(inst) = &inst_space {
                    pin_spaces.insert(inst.clone());
                }
            }
            Ok((history, abilities, outcome, false)) => break (guard, history, abilities, outcome),
            Err(error) => {
                return Err(guard
                    .finish_snapshot_error(error, &ctx.budget.cancellation)
                    .await);
            }
        }
    };
    guard.finish_snapshot().await;
    let lease: Box<dyn ScheduleAbilityLease> = Box::new(SchedulePin {
        guard: Some(guard),
        history,
        abilities,
    });
    match outcome {
        PinOutcome::Ready => Ok(notarium_core::ports::ScheduleAbilityPin::Ready(lease)),
        PinOutcome::Mismatched => Ok(notarium_core::ports::ScheduleAbilityPin::Mismatched(lease)),
        PinOutcome::ProjectUnavailable => {
            Ok(notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(lease))
        }
    }
}

pub(super) async fn pin_ability_revision(
    store: &CanonicalStore,
    ctx: AccountContext,
    note: NoteRef,
    expected: RevisionId,
) -> Result<Box<dyn ScheduleAbilityLease>, PortError> {
    if !ctx.auth().spaces().contains_key(&note.space_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let pin_spaces = BTreeSet::from([note.space_id.clone()]);
    let mut guard = store
        .pin_disclosure(
            &ctx.budget,
            &pin_spaces,
            &ctx.budget.cancellation,
            super::egress::PgDisclosureMode::HoldForShare,
        )
        .await?;
    let snapshot_deadline = guard.snapshot_deadline();
    let attempt = {
        let query = async {
            let (history, summary) = {
                let mut tx = guard.connection();
                let space_rec = load_space_record(&mut tx, &note.space_id).await?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if crate::runtime::is_note_purge_fenced_tx(
                    &mut tx,
                    &note.space_id,
                    note.note_id.as_str(),
                )
                .await?
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let head = load_note_head_row_tx(&mut tx, &note.space_id, &note.note_id).await?;
                let mut live_ancestry = FolderAncestryCache::default();
                let summary = summary_from_note_tx(
                    &mut tx,
                    ctx.auth(),
                    &space_rec,
                    &note.note_id,
                    &head.parent_folder_id,
                    &head.slug,
                    &head.head_rev_id,
                    head.doc_class,
                    head.lifecycle,
                    head.content_digest,
                    head.updated_seq,
                    None,
                    &mut live_ancestry,
                    false,
                )
                .await?
                .ok_or(DomainError::ResourceNotFound)?;
                if summary.reference.revision != expected {
                    return Err(DomainError::RevisionConflict {
                        current: summary.reference.revision,
                        lineage: None,
                    }
                    .into());
                }
                (space_rec.scope, summary)
            };
            guard.check()?;
            Ok::<_, PortError>((history, summary))
        };
        tokio::select! {
            biased;
            _ = ctx.budget.cancellation.cancelled() => Err(super::egress::cancelled()),
            _ = tokio::time::sleep_until(snapshot_deadline) => Err(super::egress::expired()),
            result = query => result,
        }
    };
    let (history, summary) = match attempt {
        Ok(pair) => pair,
        Err(error) => {
            return Err(guard
                .finish_snapshot_error(error, &ctx.budget.cancellation)
                .await);
        }
    };
    guard.finish_snapshot().await;
    Ok(Box::new(SchedulePin {
        guard: Some(guard),
        history,
        abilities: vec![summary],
    }))
}

/// Shared SSOT verifier for slug-link shadowing, equal-precedence slug
/// ambiguity, and unqualified note-ID shadowing across both schedule pinning
/// (`pin_schedule_abilities_checked`) and atomic egress pinning
/// (`verify_approved_abilities_tx`). Returns `Ok(true)` if any approved Role's
/// shadowable skill links are shadowed or ambiguous under the live snapshot.
#[allow(clippy::too_many_arguments)]
pub(super) async fn verify_schedule_shadowing_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    target_space: &SpaceId,
    project_root: Option<&FolderId>,
    spaces: &BTreeMap<SpaceId, SpaceRecord>,
    abilities: &[AbilitySummary],
    refs: &[AbilityRef],
    muted: &BTreeSet<AbilityIdentity>,
    live_ancestry: &mut FolderAncestryCache,
    remaining: &mut usize,
) -> Result<bool, PortError> {
    let needs_slug_check = abilities.iter().any(|item| {
        item.kind == AbilityKind::Role
            && item
                .skill_links
                .iter()
                .any(|link| matches!(link, AbilitySkillLink::Slug(_)))
    });
    if needs_slug_check {
        let mut live_catalog = Vec::new();
        for space_rec in spaces.values() {
            let root_visible = space_rec.space.kind == SpaceKind::Instance
                || auth
                    .spaces()
                    .get(&space_rec.scope.space_id)
                    .is_some_and(|g| g.project_root.is_none())
                || (matches!(auth.kind(), notarium_core::auth::PrincipalKind::Keeper(_))
                    && !auth.readonly_abilities_in_project_only());
            if root_visible
                && let Some(root_ab) =
                    find_active_abilities_folder_tx(tx, space_rec, None, live_ancestry).await?
            {
                scan_abilities_folder_tx(
                    tx,
                    auth,
                    space_rec,
                    &root_ab,
                    live_ancestry,
                    &mut live_catalog,
                    true,
                    remaining,
                )
                .await?;
            }
            if &space_rec.scope.space_id == target_space
                && let Some(project_id) = project_root
                && let Some(proj_ab) =
                    find_active_abilities_folder_tx(tx, space_rec, Some(project_id), live_ancestry)
                        .await?
            {
                scan_abilities_folder_tx(
                    tx,
                    auth,
                    space_rec,
                    &proj_ab,
                    live_ancestry,
                    &mut live_catalog,
                    true,
                    remaining,
                )
                .await?;
            }
        }
        let unmuted_live: Vec<&AbilitySummary> = live_catalog
            .iter()
            .filter(|cand| !muted.contains(&cand.reference.identity))
            .collect();
        for role in abilities.iter().filter(|a| a.kind == AbilityKind::Role) {
            for link in &role.skill_links {
                if let AbilitySkillLink::Slug(slug) = link {
                    let winners =
                        notarium_core::ports::select_best_slug_matches(role, slug, &unmuted_live);
                    if !winners.is_empty()
                        && (winners.len() != 1 || !refs.contains(&winners[0].reference))
                    {
                        return Ok(true);
                    }
                }
            }
        }
    }

    // Unqualified note-ID links prefer a skill in the role's own Space over an
    // Instance-Space fallback with the same `NoteId`.
    let mut shadow_by_space = BTreeMap::<SpaceId, BTreeMap<NoteId, BTreeSet<&AbilityScope>>>::new();
    for role in abilities.iter().filter(|a| a.kind == AbilityKind::Role) {
        let Some(role_note) = role.reference.note_ref() else {
            continue;
        };
        if role.reference.scope == AbilityScope::Instance {
            continue;
        }
        if !spaces.contains_key(&role_note.space_id) {
            continue;
        }
        for link in &role.skill_links {
            let AbilitySkillLink::Note {
                space_id: None,
                note_id,
            } = link
            else {
                continue;
            };
            let preferred_id = AbilityIdentity::Note {
                note: NoteRef {
                    space_id: role_note.space_id.clone(),
                    note_id: note_id.clone(),
                },
            };
            if refs.iter().any(|r| r.identity == preferred_id) {
                continue;
            }
            shadow_by_space
                .entry(role_note.space_id.clone())
                .or_default()
                .entry(note_id.clone())
                .or_default()
                .insert(&role.reference.scope);
        }
    }
    for (space_id, candidates) in shadow_by_space {
        let note_ids: Vec<_> = candidates.keys().cloned().collect();
        let Some(role_space_rec) = spaces.get(&space_id) else {
            continue;
        };
        let batch =
            preload_ability_notes_batch_tx(tx, role_space_rec, &note_ids, live_ancestry, remaining)
                .await?;
        for note_id in &note_ids {
            if batch.fenced.contains(note_id) {
                continue;
            }
            let Some(head) = batch.heads.get(note_id) else {
                continue;
            };
            let preloaded_meta = batch
                .revs
                .get(&head.head_rev_id)
                .filter(|rev| rev.entity_key == note_id.as_str())
                .map(|rev| Some(rev.raw_metadata.clone()));
            if summary_from_note_tx(
                tx,
                auth,
                role_space_rec,
                note_id,
                &head.parent_folder_id,
                &head.slug,
                &head.head_rev_id,
                head.doc_class,
                head.lifecycle,
                head.content_digest,
                head.updated_seq,
                preloaded_meta,
                live_ancestry,
                true,
            )
            .await?
            .is_some_and(|summary| {
                candidates[note_id]
                    .iter()
                    .any(|scope| scope.can_attach(&summary.reference.scope))
            }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use sqlx::{Connection, Row};

    #[tokio::test]
    async fn sqlite_skill_queries_use_active_skills_index() {
        let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
            .await
            .unwrap();
        for stmt in crate::schema::split_sql_statements(crate::schema::SQLITE_BASELINE_DDL) {
            sqlx::query(sqlx::AssertSqlSafe(stmt))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        let queries = [
            "EXPLAIN QUERY PLAN
             SELECT nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id, nh.content_blake3,
                    nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
               FROM note_heads nh INDEXED BY idx_note_heads_active_skills
               LEFT JOIN revisions r
                 ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
              WHERE nh.space_id = 's' AND nh.parent_folder_id = 'f'
                AND nh.doc_class = 'skill' AND nh.lifecycle_state = 'active'
                AND NOT EXISTS (
                    SELECT 1 FROM revision_purge_fences pf
                    WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                )
              ORDER BY nh.note_id
              LIMIT 10",
            "EXPLAIN QUERY PLAN
             SELECT nh.parent_folder_id, nh.note_id, nh.slug, nh.doc_class, nh.head_rev_id,
                    nh.content_blake3, nh.lifecycle_state, nh.updated_seq, r.metadata_msgpack
               FROM json_each('[\"f\"]') AS j
               CROSS JOIN note_heads nh INDEXED BY idx_note_heads_active_skills
               LEFT JOIN revisions r
                 ON r.space_id = nh.space_id AND r.rev_id = nh.head_rev_id
              WHERE nh.space_id = 's'
                AND nh.parent_folder_id = j.value
                AND nh.doc_class = 'skill'
                AND nh.lifecycle_state = 'active'
                AND NOT EXISTS (
                    SELECT 1 FROM revision_purge_fences pf
                    WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                )
              LIMIT 10",
            "EXPLAIN QUERY PLAN
             SELECT COUNT(*) FROM (
                SELECT 1 FROM note_heads nh INDEXED BY idx_note_heads_active_skills
                 WHERE nh.space_id = 's' AND nh.parent_folder_id = 'f'
                   AND nh.doc_class = 'skill' AND nh.lifecycle_state = 'active'
                   AND nh.note_id <> ''
                   AND NOT EXISTS (
                       SELECT 1 FROM revision_purge_fences pf
                        WHERE pf.space_id = nh.space_id AND pf.note_id = nh.note_id
                   )
                 LIMIT 10
             )",
        ];
        for sql in queries {
            let rows = sqlx::query(sql).fetch_all(&mut conn).await.unwrap();
            let details: Vec<String> = rows
                .into_iter()
                .map(|r| r.get::<String, _>("detail"))
                .collect();
            assert!(
                details
                    .iter()
                    .any(|d| d.contains("idx_note_heads_active_skills")),
                "expected idx_note_heads_active_skills in plan: {details:?}"
            );
        }
    }
}
