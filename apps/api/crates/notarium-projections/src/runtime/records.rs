use std::collections::{BTreeMap, BTreeSet};

use notarium_canonical::domain::common::MAX_FOLDER_DEPTH;
use notarium_canonical::{
    codec::{encode_msgpack, evaluate_fields_with_schema},
    projection_read::{ProjectedSchemaSnapshot, ProjectionFolder, ProjectionNote, ProjectionRank},
};
use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{Diagnostic, PortError, ValidationReason},
    ids::*,
    model::{HistoryScope, Lifecycle},
    ports::MemorySlotBinding,
    query::{FieldObservation, FieldSchema, FieldValue},
    value::YamlValue,
};
use notarium_syntax::{
    ability::ABILITIES_FOLDER_SLUG,
    extract::{ExtractedDocDelta, extract},
    markdown::card_preview,
    unicode::lookup_key,
};

use crate::{
    derived::{
        ProjectedFolder, ProjectedNote, ProjectedViewDescriptor, ProjectedViewRank,
        ProjectionSchema,
    },
    index::{IndexNote, NotePartition, NoteSortHeader},
    nota::{CompiledViews, DescriptorState, ViewInput, ViewKind, compile_projected_views},
};

use super::checkpoint_error;

#[derive(Default)]
pub(super) struct FolderCatalog {
    pub(super) rows: BTreeMap<FolderId, ProjectedFolder>,
}

pub(super) struct FolderLocation {
    pub(super) dense: Vec<u32>,
    pub(super) ids: Vec<FolderId>,
    pub(super) trashed: bool,
    pub(super) write_locked: bool,
    pub(super) project: Option<FolderId>,
    pub(super) partition: NotePartition,
    pub(super) display_path: String,
    pub(super) norm_path: String,
}

impl FolderLocation {
    pub(super) fn space_ability(&self, class: DocClass) -> bool {
        class == DocClass::Skill && self.norm_path == ABILITIES_FOLDER_SLUG
    }

    pub(super) fn note_partition(
        &self,
        class: DocClass,
        slot: Option<&MemorySlotBinding>,
    ) -> NotePartition {
        let project_memory = slot.is_some_and(MemorySlotBinding::is_project);
        if class.is_space_service(self.ids.len() == 1, project_memory) {
            NotePartition::SpaceService
        } else {
            self.partition
        }
    }

    pub(super) fn note_project(
        &self,
        class: DocClass,
        slot: Option<&MemorySlotBinding>,
    ) -> Option<FolderId> {
        match self.note_partition(class, slot) {
            NotePartition::NearestProject(_) => self.project.clone(),
            NotePartition::SpaceService | NotePartition::UnassignedOrdinary => None,
        }
    }
}

impl FolderCatalog {
    pub(super) fn location(&self, folder: &FolderId) -> Result<FolderLocation, PortError> {
        let mut dense = Vec::new();
        let mut ids = Vec::new();
        let mut display = Vec::new();
        let mut norm = Vec::new();
        let mut parent = Some(folder);
        let mut trashed = false;
        let mut write_locked = false;
        let mut project = None;
        let mut partition = NotePartition::UnassignedOrdinary;
        let mut seen_large = std::collections::HashSet::new();
        while let Some(id) = parent {
            if ids.len() > MAX_FOLDER_DEPTH
                || if ids.len() > 16 {
                    !seen_large.insert(id.clone())
                } else {
                    ids.contains(id)
                }
            {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            if ids.len() == 16 {
                seen_large.extend(ids.iter().cloned());
                seen_large.insert(id.clone());
            }
            let row = self.rows.get(id).ok_or(DomainError::ResourceNotFound)?;
            if row.parent_folder_id.is_some() {
                display.push(row.slug.as_str());
                norm.push(row.slug_fold.as_str());
            }
            dense.push(row.dense_folder_id);
            ids.push(id.clone());
            trashed |= row.lifecycle != Lifecycle::Active;
            write_locked |= row.write_locked;
            // Only the direct .abilities child of the physical root belongs
            // to the Space. Nested .abilities directories inherit their project.
            if row.parent_folder_id.is_none() && norm.last() == Some(&ABILITIES_FOLDER_SLUG) {
                partition = NotePartition::SpaceService;
                project = None;
            } else if project.is_none() && row.is_project {
                project = Some(id.clone());
                partition = NotePartition::NearestProject(row.dense_folder_id);
            }
            parent = row.parent_folder_id.as_ref();
        }
        display.reverse();
        norm.reverse();
        Ok(FolderLocation {
            dense,
            ids,
            trashed,
            write_locked,
            project,
            partition,
            display_path: display.join("/"),
            norm_path: norm.join("/"),
        })
    }

    pub(super) fn put(
        &mut self,
        scope: &HistoryScope,
        folder: ProjectionFolder,
        next_dense: &mut u64,
        retained_dense: Option<u32>,
    ) -> Result<(), PortError> {
        let m = folder.metadata;
        let (dense, count, norm_path_prefix, display_path_prefix, project_folder_id) =
            match self.rows.get(&m.folder_id) {
                Some(old) => (
                    old.dense_folder_id,
                    old.active_note_count,
                    old.norm_path_prefix.clone(),
                    old.display_path_prefix.clone(),
                    old.project_folder_id.clone(),
                ),
                None => (
                    match retained_dense {
                        Some(dense) => dense,
                        None => allocate_dense(next_dense)?,
                    },
                    0,
                    None,
                    String::new(),
                    None,
                ),
            };
        self.rows.insert(
            m.folder_id.clone(),
            ProjectedFolder {
                space_id: scope.space_id.clone(),
                folder_id: m.folder_id,
                dense_folder_id: dense,
                parent_folder_id: m.parent_folder_id,
                slug: m.slug,
                slug_fold: m.slug_fold,
                display_name: m.display_name,
                norm_path_prefix,
                display_path_prefix,
                is_project: m.is_project,
                project_slug: m.project_slug,
                project_folder_id,
                cover_note_id: m.cover_note_id,
                write_locked: m.write_locked,
                lifecycle: m.lifecycle,
                head_rev_id: folder.revision_id,
                active_note_count: count,
            },
        );
        Ok(())
    }

    /// Recompute cached display/normalized paths and nearest-project ownership
    /// top-down for the subtrees rooted at `roots` in O(F + |subtree|) time.
    pub(super) fn refresh_subtree(&mut self, roots: &[FolderId]) -> Result<usize, PortError> {
        if roots.is_empty() {
            return Ok(0);
        }
        let mut children: std::collections::HashMap<FolderId, Vec<FolderId>> =
            std::collections::HashMap::new();
        for (id, row) in &self.rows {
            if let Some(parent) = &row.parent_folder_id {
                children.entry(parent.clone()).or_default().push(id.clone());
            }
        }
        // Build the affected set once, then propagate strictly top-down from
        // every root whose parent is outside the affected set.
        let mut affected = std::collections::HashSet::new();
        let mut stack: Vec<FolderId> = roots
            .iter()
            .filter(|id| self.rows.contains_key(*id))
            .cloned()
            .collect();
        while let Some(id) = stack.pop() {
            if affected.insert(id.clone())
                && let Some(kids) = children.get(&id)
            {
                stack.extend(kids.iter().cloned());
            }
        }
        let mut queue = std::collections::VecDeque::new();
        for id in &affected {
            let parent_affected = self
                .rows
                .get(id)
                .and_then(|row| row.parent_folder_id.as_ref())
                .is_some_and(|parent| affected.contains(parent));
            if !parent_affected {
                queue.push_back(id.clone());
            }
        }
        let mut refreshed = 0usize;
        // Maps each refreshed folder to `(depth_from_root, in_space_abilities)`.
        let mut visited: std::collections::HashMap<FolderId, (usize, bool)> =
            std::collections::HashMap::with_capacity(affected.len());
        while let Some(id) = queue.pop_front() {
            if visited.contains_key(&id) {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            // Compute the root of each affected component via `location()` once,
            // then derive every descendant directly from its refreshed parent.
            let (display_path, norm_path, project_id, depth, in_space_abilities) = {
                let row = self.rows.get(&id).ok_or(DomainError::ResourceNotFound)?;
                let parent_state = row
                    .parent_folder_id
                    .as_ref()
                    .and_then(|parent| visited.get(parent).copied().map(|st| (parent, st)));
                if let Some((parent_id, (parent_depth, parent_space_abilities))) = parent_state {
                    let depth = parent_depth + 1;
                    if depth > MAX_FOLDER_DEPTH {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    }
                    let parent = self
                        .rows
                        .get(parent_id)
                        .ok_or(DomainError::ResourceNotFound)?;
                    let display = if parent.display_path_prefix.is_empty() {
                        row.slug.clone()
                    } else {
                        format!("{}/{}", parent.display_path_prefix, row.slug)
                    };
                    let parent_trashed = parent.norm_path_prefix.is_none();
                    let trashed = parent_trashed || row.lifecycle != Lifecycle::Active;
                    let norm = (!trashed).then(|| {
                        let prefix = parent.norm_path_prefix.as_deref().unwrap_or("");
                        if prefix.is_empty() {
                            row.slug_fold.clone()
                        } else {
                            format!("{prefix}/{}", row.slug_fold)
                        }
                    });
                    // Only the direct `.abilities` child of the physical root
                    // breaks project inheritance as SpaceService.
                    let in_space_abilities = parent_space_abilities
                        || (parent.parent_folder_id.is_none()
                            && row.slug_fold == ABILITIES_FOLDER_SLUG);
                    let project = if in_space_abilities {
                        None
                    } else if row.is_project {
                        Some(id.clone())
                    } else {
                        parent.project_folder_id.clone()
                    };
                    (display, norm, project, depth, in_space_abilities)
                } else {
                    let location = self.location(&id)?;
                    (
                        location.display_path,
                        (!location.trashed).then_some(location.norm_path),
                        location.project,
                        location.ids.len().saturating_sub(1),
                        location.partition == NotePartition::SpaceService,
                    )
                }
            };
            visited.insert(id.clone(), (depth, in_space_abilities));
            let row = self
                .rows
                .get_mut(&id)
                .expect("folder key from this catalog");
            row.display_path_prefix = display_path;
            row.norm_path_prefix = norm_path;
            row.project_folder_id = project_id;
            refreshed += 1;
            if let Some(kids) = children.get(&id) {
                for kid in kids {
                    if affected.contains(kid) {
                        queue.push_back(kid.clone());
                    }
                }
            }
        }
        if visited.len() != affected.len() {
            // A disconnected cycle within `affected` would leave unvisited nodes.
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        Ok(refreshed)
    }

    pub(super) fn refresh_paths(&mut self) -> Result<(), PortError> {
        let roots: Vec<FolderId> = self
            .rows
            .iter()
            .filter_map(|(id, row)| row.parent_folder_id.is_none().then_some(id.clone()))
            .collect();
        if roots.len() == 1 && self.refresh_subtree(&roots)? == self.rows.len() {
            return Ok(());
        }
        let ids = self.rows.keys().cloned().collect::<Vec<_>>();
        self.refresh_subtree(&ids)?;
        Ok(())
    }
}

pub(super) fn allocate_dense(next: &mut u64) -> Result<u32, PortError> {
    let dense = u32::try_from(*next)
        .ok()
        .filter(|dense| *dense < u32::MAX)
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidLimit))?;
    *next += 1;
    Ok(dense)
}

#[derive(Clone)]
pub(super) struct NoteProjection {
    pub(super) row: ProjectedNote,
    pub(super) views: CompiledViews,
    pub(super) links: Vec<String>,
    pub(super) evaluated: BTreeMap<String, FieldObservation<FieldValue>>,
    pub(super) tags: Vec<String>,
}

pub(super) fn field_observations(
    note: &ProjectionNote,
    fields: &BTreeMap<String, FieldSchema>,
) -> BTreeMap<String, FieldObservation<FieldValue>> {
    if note.metadata.doc_class == DocClass::EncryptedNote {
        return BTreeMap::new();
    }
    evaluate_fields_with_schema(
        note.metadata.raw_fields.as_ref(),
        note.header_diagnostic.as_ref(),
        Some(fields),
    )
}

pub(super) fn project_note(
    scope: &HistoryScope,
    note: ProjectionNote,
    dense_id: u32,
    location: &FolderLocation,
    source: Option<&str>,
    fields: &BTreeMap<String, FieldSchema>,
) -> Result<NoteProjection, PortError> {
    let observations = field_observations(&note, fields);
    let m = note.metadata;
    let plain = m.doc_class != DocClass::EncryptedNote;
    let (blocks, tags, links, preview) = if let Some(source) = source.filter(|_| plain) {
        let ExtractedDocDelta::Plain(extracted) =
            extract(source, m.doc_class, &m.note_id, &m.title, None)?
        else {
            return Err(DomainError::validation(ValidationReason::ClassMismatch).into());
        };
        let preview = card_preview(source)?;
        (
            extracted.views,
            extracted
                .tags
                .into_iter()
                .map(|tag| tag.key)
                .collect::<Vec<_>>(),
            extracted
                .links
                .into_iter()
                .map(|link| link.raw)
                .collect::<Vec<_>>(),
            preview,
        )
    } else {
        (Vec::new(), Vec::new(), Vec::new(), String::new())
    };
    let raw = if plain { m.raw_fields.as_ref() } else { None };
    let diagnostic = if plain {
        note.header_diagnostic.as_ref()
    } else {
        None
    };
    let blocks: Vec<_> = blocks.into_iter().map(ViewInput::from).collect();
    let views = compile_projected_views(&blocks, fields);
    let merged_tags = effective_tags(&tags, raw);
    let row = ProjectedNote {
        space_id: scope.space_id.clone(),
        dense_id,
        note_id: m.note_id,
        rev_id: note.revision_id,
        parent_folder_id: m.parent_folder_id,
        dense_folder_id: *location
            .dense
            .first()
            .ok_or(DomainError::ResourceNotFound)?,
        slug: m.slug,
        slug_fold: m.slug_fold,
        title_fold: if plain {
            lookup_key(&m.title)
        } else {
            String::new()
        },
        title: if plain { m.title } else { String::new() },
        preview,
        doc_class: m.doc_class,
        memory_slot: m.memory_slot,
        lifecycle: m.lifecycle,
        byte_size: m.byte_size,
        content_digest: m.content_digest,
        created_at_sec: note.created_at.unix_seconds(),
        created_at_nsec: note.created_at.nanosecond(),
        updated_at_sec: note.updated_at.unix_seconds(),
        updated_at_nsec: note.updated_at.nanosecond(),
        raw_fields_msgpack: encode_msgpack(&raw)?,
        header_diagnostic_msgpack: encode_msgpack(&diagnostic)?,
        evaluated_fields_msgpack: encode_msgpack(&observations)?,
        diagnostics_msgpack: if plain {
            encode_msgpack(&m.diagnostics)?
        } else {
            encode_msgpack(&Vec::<Diagnostic>::new())?
        },
        tags_msgpack: encode_msgpack(&tags)?,
        view_blocks_msgpack: encode_msgpack(&blocks)?,
        rank_version: note.rank_version,
        has_pending_nota: views.has_pending_nota,
        has_invalid_nota: views.has_invalid_nota,
    };
    Ok(NoteProjection {
        row,
        views,
        links,
        evaluated: observations,
        tags: merged_tags,
    })
}

pub(super) type EvaluatedNoteParts = (
    CompiledViews,
    BTreeMap<String, FieldObservation<FieldValue>>,
    Vec<String>,
);

pub(super) fn reevaluate(
    row: &mut ProjectedNote,
    fields: &BTreeMap<String, FieldSchema>,
) -> Result<EvaluatedNoteParts, PortError> {
    if row.doc_class == DocClass::EncryptedNote {
        return Ok((CompiledViews::default(), BTreeMap::new(), Vec::new()));
    }
    let raw = note_raw_fields(row)?;
    let diagnostic: Option<Diagnostic> = decode(&row.header_diagnostic_msgpack)?;
    let blocks: Vec<ViewInput> = decode(&row.view_blocks_msgpack)?;
    let inline: Vec<String> = decode(&row.tags_msgpack)?;
    let evaluated = evaluate_fields_with_schema(raw.as_ref(), diagnostic.as_ref(), Some(fields));
    let merged_tags = effective_tags(&inline, raw.as_ref());
    row.evaluated_fields_msgpack = encode_msgpack(&evaluated)?;
    let views = compile_projected_views(&blocks, fields);
    row.has_pending_nota = views.has_pending_nota;
    row.has_invalid_nota = views.has_invalid_nota;
    Ok((views, evaluated, merged_tags))
}

pub(super) fn persisted_schema(
    snapshot: &ProjectedSchemaSnapshot,
) -> Result<ProjectionSchema, PortError> {
    Ok(ProjectionSchema {
        note_id: snapshot.schema_note_id.clone(),
        revision: snapshot.schema_rev_id.clone(),
        fingerprint: snapshot.descriptor_fingerprint,
        fields_msgpack: encode_msgpack(&snapshot.fields)?,
    })
}

pub(super) fn descriptors(
    row: &ProjectedNote,
    views: CompiledViews,
    schema: Option<&ProjectionSchema>,
) -> Result<Vec<ProjectedViewDescriptor>, PortError> {
    views
        .descriptors
        .into_iter()
        .map(|(key, state)| {
            let compiled = match &state {
                DescriptorState::Ready(descriptor) => Some(encode_msgpack(descriptor)?),
                DescriptorState::Rejected(_) => None,
            };
            let (view_kind, diagnostics) = match &state {
                DescriptorState::Ready(descriptor) => {
                    let kind = match descriptor.kind {
                        ViewKind::Table => "table",
                        ViewKind::List => "list",
                        ViewKind::Board => "board",
                        ViewKind::Calendar => "calendar",
                    };
                    (Some(kind.to_owned()), Vec::new())
                }
                DescriptorState::Rejected(reason) => (
                    None,
                    vec![Diagnostic {
                        reason: *reason,
                        location: None,
                    }],
                ),
            };
            Ok(ProjectedViewDescriptor {
                space_id: row.space_id.clone(),
                view_note_id: row.note_id.clone(),
                view_key: key,
                view_note_rev_id: row.rev_id.clone(),
                schema_rev_id: schema.map(|schema| schema.revision.clone()),
                state: match &state {
                    DescriptorState::Ready(_) => "ready",
                    DescriptorState::Rejected(ValidationReason::PendingView) => "pending",
                    DescriptorState::Rejected(_) => "invalid",
                }
                .to_owned(),
                view_kind,
                view_fingerprint: compiled
                    .as_ref()
                    .map(|bytes| ContentDigest::from_bytes(*blake3::hash(bytes).as_bytes())),
                compiled_msgpack: compiled,
                diagnostics_msgpack: encode_msgpack(&diagnostics)?,
            })
        })
        .collect()
}

pub(super) fn rank_row(
    scope: &HistoryScope,
    rank: ProjectionRank,
) -> Result<ProjectedViewRank, PortError> {
    let m = rank.metadata;
    let (group_key_msgpack, group_key_hex) =
        notarium_canonical::codec::group_key_hex(&m.group_key)?;
    Ok(ProjectedViewRank {
        space_id: scope.space_id.clone(),
        view_note_id: m.view_note_id,
        view_key: m.view_key,
        target_note_id: m.target_note_id,
        group_key_hex,
        group_key_msgpack,
        sort_rank_lexo: m.sort_rank_lexo,
        rank_rev_id: rank.revision_id,
        placement_revision: m.placement_revision,
        updated_seq: rank.visibility_seq,
    })
}

pub(super) use crate::derived::decode_payload as decode;

pub(super) fn note_raw_fields(
    row: &ProjectedNote,
) -> Result<Option<BTreeMap<String, YamlValue>>, PortError> {
    decode(&row.raw_fields_msgpack)
}

pub(crate) fn effective_tags(
    inline: &[String],
    raw: Option<&BTreeMap<String, YamlValue>>,
) -> Vec<String> {
    let mut tags = inline.iter().cloned().collect::<BTreeSet<_>>();
    if let Some(YamlValue::Sequence(values)) = raw.and_then(|values| values.get("tags")) {
        tags.extend(values.iter().filter_map(|value| match value {
            YamlValue::String(tag) => Some(lookup_key(tag)),
            _ => None,
        }));
    }
    tags.into_iter().collect()
}

pub(super) fn index_note(
    row: &ProjectedNote,
    location: &FolderLocation,
    apply: impl FnOnce(IndexNote<'_>) -> Result<(), crate::index::IndexError>,
) -> Result<(), PortError> {
    let fields = row.evaluated_fields()?;
    let inline: Vec<String> = decode(&row.tags_msgpack)?;
    let raw = note_raw_fields(row)?;
    let tags = effective_tags(&inline, raw.as_ref());
    index_note_with_parts(row, location, &fields, &tags, apply)
}

pub(super) fn index_projected_note(
    outcome: &NoteProjection,
    location: &FolderLocation,
    apply: impl FnOnce(IndexNote<'_>) -> Result<(), crate::index::IndexError>,
) -> Result<(), PortError> {
    index_note_with_parts(
        &outcome.row,
        location,
        &outcome.evaluated,
        &outcome.tags,
        apply,
    )
}

pub(super) fn index_note_with_parts(
    row: &ProjectedNote,
    location: &FolderLocation,
    fields: &BTreeMap<String, FieldObservation<FieldValue>>,
    tags: &[String],
    apply: impl FnOnce(IndexNote<'_>) -> Result<(), crate::index::IndexError>,
) -> Result<(), PortError> {
    apply(IndexNote {
        dense: row.dense_id,
        id: &row.note_id,
        header: NoteSortHeader::new(
            row.updated_at()?,
            row.created_at()?,
            row.dense_folder_id,
            row.doc_class,
            row.lifecycle,
        ),
        ancestors: &location.dense,
        partition: location.note_partition(row.doc_class, row.memory_slot.as_ref()),
        trashed_ancestor: location.trashed,
        fields,
        tags,
    })
    .map_err(checkpoint_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder_row(
        id: FolderId,
        parent: Option<FolderId>,
        dense: u32,
        slug: &str,
        is_project: bool,
    ) -> ProjectedFolder {
        ProjectedFolder {
            space_id: SpaceId::from_bytes([1; 16]),
            folder_id: id,
            dense_folder_id: dense,
            parent_folder_id: parent,
            slug: slug.into(),
            slug_fold: slug.to_ascii_lowercase(),
            display_name: slug.into(),
            norm_path_prefix: None,
            display_path_prefix: String::new(),
            is_project,
            project_slug: is_project.then(|| slug.into()),
            project_folder_id: None,
            cover_note_id: None,
            write_locked: false,
            lifecycle: Lifecycle::Active,
            head_rev_id: RevisionId::from_bytes([1; 16]),
            active_note_count: 0,
        }
    }

    #[test]
    fn refresh_subtree_only_recomputes_affected_branch_and_guards_deep_cycles() {
        let root = FolderId::from_bytes([1; 16]);
        let branch = FolderId::from_bytes([2; 16]);
        let child = FolderId::from_bytes([3; 16]);
        let sibling = FolderId::from_bytes([4; 16]);
        let sibling_child = FolderId::from_bytes([5; 16]);

        let mut catalog = FolderCatalog::default();
        for row in [
            folder_row(root.clone(), None, 0, "root", false),
            folder_row(branch.clone(), Some(root.clone()), 1, "Branch", false),
            folder_row(child.clone(), Some(branch.clone()), 2, "Child", false),
            folder_row(sibling.clone(), Some(root.clone()), 3, "Sibling", false),
            folder_row(
                sibling_child.clone(),
                Some(sibling.clone()),
                4,
                "Leaf",
                false,
            ),
        ] {
            catalog.rows.insert(row.folder_id.clone(), row);
        }
        catalog.refresh_paths().unwrap();
        assert_eq!(catalog.rows[&child].display_path_prefix, "Branch/Child");
        assert_eq!(
            catalog.rows[&sibling_child].display_path_prefix,
            "Sibling/Leaf"
        );

        // Rename `Branch` -> `Renamed` and refresh only its subtree (2 folders, not all 5).
        catalog.rows.get_mut(&branch).unwrap().slug = "Renamed".into();
        catalog.rows.get_mut(&branch).unwrap().slug_fold = "renamed".into();
        let refreshed = catalog
            .refresh_subtree(std::slice::from_ref(&branch))
            .unwrap();
        assert_eq!(refreshed, 2);
        assert_eq!(catalog.rows[&branch].display_path_prefix, "Renamed");
        assert_eq!(catalog.rows[&child].display_path_prefix, "Renamed/Child");
        assert_eq!(
            catalog.rows[&sibling_child].display_path_prefix,
            "Sibling/Leaf"
        );

        // Deep chain (>16 hops) with a cycle must be caught cleanly by the HashSet guard.
        let mut cyc_catalog = FolderCatalog::default();
        for i in 1u128..=20 {
            let id = FolderId::from_bytes(i.to_be_bytes());
            let parent = FolderId::from_bytes((if i == 20 { 1 } else { i + 1 }).to_be_bytes());
            cyc_catalog.rows.insert(
                id.clone(),
                folder_row(id, Some(parent), i as u32, &format!("f{i}"), false),
            );
        }
        let target = FolderId::from_bytes(1u128.to_be_bytes());
        assert!(cyc_catalog.location(&target).is_err());

        // Descendant exceeding MAX_FOLDER_DEPTH under a valid root must fail refresh_subtree.
        let mut deep_catalog = FolderCatalog::default();
        let deep_root = FolderId::from_bytes(100u128.to_be_bytes());
        deep_catalog.rows.insert(
            deep_root.clone(),
            folder_row(deep_root.clone(), None, 0, "root", true),
        );
        let mut prev = deep_root.clone();
        for depth in 1..=(MAX_FOLDER_DEPTH + 1) {
            let id = FolderId::from_bytes((100 + depth as u128).to_be_bytes());
            deep_catalog.rows.insert(
                id.clone(),
                folder_row(
                    id.clone(),
                    Some(prev),
                    depth as u32,
                    &format!("d{depth}"),
                    false,
                ),
            );
            prev = id;
        }
        assert!(
            deep_catalog
                .refresh_subtree(std::slice::from_ref(&deep_root))
                .is_err()
        );
    }
}
