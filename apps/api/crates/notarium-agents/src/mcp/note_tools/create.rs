use std::collections::{BTreeMap, BTreeSet};

use notarium_core::{
    DomainError,
    auth::ResourceFacts,
    classes::DocClass,
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::{CommandKey, ContentDigest, FolderId, NoteId},
    model::{FolderRef, Lifecycle, PathTarget},
    patch::{CarrierEditOrigin, CarrierPatchPlan},
    ports::{
        Committed, EditNote, FolderSnapshot, LinkTarget, Mutation, NoteRevision, Preconditions,
        SpaceContext,
    },
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
    span::ByteSpan,
    value::{Timestamp, YamlValue},
};
use notarium_syntax::{
    extract::{finalize_document, verify_generated_link_block},
    frontmatter::{self, FieldEdit},
    markdown, patch,
    unicode::{PortableFilename, lookup_key},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{command_actor, corpus, derive_digest, derive_key, organize};
use super::{
    EgressTarget, ProjectRoute, ToolCallContext, clean_path, decode, generated_slug, invalid,
    receipt_result, separator_after, session, validated_title,
};

pub(super) mod proposal;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateInput {
    project: String,
    #[serde(flatten)]
    draft: NoteDraft,
    #[serde(default)]
    folder_page: bool,
}

#[derive(Deserialize)]
struct BatchInput {
    project: String,
    notes: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoteDraft {
    body: String,
    title: Option<String>,
    path: Option<String>,
    #[serde(rename = "type")]
    note_type: Option<String>,
    tags: Option<Vec<String>>,
    #[serde(default)]
    links: Vec<organize::LinkArgs>,
    created_at: Option<Timestamp>,
    file_name: Option<String>,
    idempotency_key: Option<String>,
}

struct CreatePlacement {
    project: ProjectRoute,
    read_scope: SpaceContext,
    write_scope: SpaceContext,
    replayed: bool,
}

struct PreparedDraft {
    note: NoteId,
    command: CommandIdentity,
    title: String,
    slug: String,
    raw_path: String,
    folder_page: bool,
    carrier: String,
    link_block: Option<ByteSpan>,
    draft: NoteDraft,
}

async fn observe_project(
    call: &ToolCallContext<'_>,
    handle: &str,
) -> Result<ProjectRoute, PortError> {
    let (scope, project) = session::resolve_project_for_direct_write(call, handle).await?;
    ProjectRoute::new(&scope, project)
}

struct CreatePrecheck<'a> {
    draft_path: Option<&'a str>,
    folder_page: bool,
    links: &'a [organize::LinkArgs],
}

pub(super) fn check_cover_destination(
    anchor: &FolderSnapshot,
    tail: &str,
    moving: Option<&NoteId>,
) -> Result<(), PortError> {
    if tail.is_empty()
        && let Some(existing) = &anchor.cover_note
        && Some(existing) != moving
    {
        return Err(DomainError::PathConflict {
            target: PathTarget {
                space_id: anchor.reference.space_id.clone(),
                parent: (!anchor.is_root).then(|| anchor.reference.folder_id.clone()),
                component: "index".to_owned(),
            },
        }
        .into());
    }
    Ok(())
}

pub(super) async fn check_cover_destination_with_witness(
    witness_call: &ToolCallContext<'_>,
    witness_scope: &SpaceContext,
    anchor: &FolderSnapshot,
    tail: &str,
    moving: Option<&NoteId>,
) -> Result<(), PortError> {
    if let Err(error) = check_cover_destination(anchor, tail, moving) {
        if matches!(error, PortError::Domain(DomainError::PathConflict { .. })) {
            corpus::record_folder_origin(witness_call, witness_scope, &anchor.reference)
                .await
                .map_err(|err| witness_call.collapse_hidden(err))?;
        }
        return Err(error);
    }
    Ok(())
}

async fn placement(
    call: &ToolCallContext<'_>,
    handle: &str,
    precheck: Option<CreatePrecheck<'_>>,
) -> Result<CreatePlacement, PortError> {
    let pre_journal = call.egress_checkpoint();
    let (project, replayed): (ProjectRoute, bool) = call
        .journal_plan("create_project", || async {
            let project = observe_project(call, handle).await?;
            let read_scope = call.confined_space(project.scope.clone()).await?;
            let write_scope = read_scope.clone().restrict_to_project(&project.reference)?;
            let suffix = if let Some(raw) = precheck.as_ref().and_then(|p| p.draft_path) {
                let cleaned = clean_path(raw)?;
                super::resolve_create_path_suffix(call, &project, &cleaned).await?
            } else {
                String::new()
            };
            let (anchor, tail) = corpus::authorize_nearest_folder_write(
                call,
                &read_scope,
                &write_scope,
                Some(project.reference.folder_id.clone()),
                &suffix,
                DocClass::UserDoc,
            )
            .await?;
            if let Some(pre) = &precheck {
                if pre.folder_page {
                    check_cover_destination_with_witness(call, &read_scope, &anchor, &tail, None)
                        .await?;
                }
                for link in pre.links {
                    let _ = organize::resolve_target(
                        call,
                        None,
                        &read_scope,
                        DocClass::UserDoc,
                        Some(&project.reference.folder_id),
                        link.to.as_deref(),
                        link.to_title.as_deref(),
                    )
                    .await?;
                }
            }
            Ok(project)
        })
        .await?;
    // Clear pre-commit `CreatePrecheck` link-target witnesses before running
    // live `project_placement` so a subsequent error never inherits them.
    call.rollback_egress(pre_journal);
    project_placement(call, None, project, replayed).await
}

async fn project_placement(
    call: &ToolCallContext<'_>,
    provider_ctx: Option<(&ToolCallContext<'_>, &SpaceContext)>,
    project: ProjectRoute,
    allow_trashed_replay: bool,
) -> Result<CreatePlacement, PortError> {
    if project.scope.space_id != project.reference.space_id {
        return Err(invalid(ValidationReason::ScopeMismatch));
    }
    let read_scope = call.confined_space(project.scope.clone()).await?;
    let write_scope = read_scope.clone().restrict_to_project(&project.reference)?;
    let live_opt = match call
        .registry
        .catalog
        .folder(call.account(), project.reference.clone())
        .await
    {
        Ok(folder) => Some(folder),
        Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_trashed_replay => None,
        Err(error) => return Err(error),
    };
    let (space, active_project, ancestor_folders, write_locked, is_trashed_replay) =
        if let Some(folder) = live_opt {
            let lifecycle_hidden = if allow_trashed_replay {
                folder.lifecycle == Lifecycle::Purged
            } else {
                folder.lifecycle != Lifecycle::Active
            };
            if folder.reference != project.reference
                || folder.space.id != project.scope.space_id
                || lifecycle_hidden
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let is_trashed_replay = allow_trashed_replay && folder.lifecycle == Lifecycle::Trashed;
            (
                folder.space,
                folder.project,
                folder.ancestor_folders,
                folder.write_locked,
                is_trashed_replay,
            )
        } else {
            let trashed_account =
                notarium_core::ports::AccountContext::new(read_scope.auth().clone(), call.budget());
            let trashed = call
                .registry
                .catalog
                .trashed_folder_ancestry(trashed_account, project.reference.clone())
                .await?;
            if trashed.reference != project.reference {
                return Err(DomainError::ResourceNotFound.into());
            }
            let space = call
                .registry
                .catalog
                .space(call.budget(), project.scope.space_id.clone())
                .await?;
            project.scope.check(&space.history)?;
            (
                space.space,
                trashed.project,
                trashed.ancestors,
                trashed.write_locked,
                true,
            )
        };
    if active_project.as_ref() != Some(&project.reference.folder_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if !is_trashed_replay {
        let live = call
            .registry
            .catalog
            .project(read_scope.clone(), project.reference.clone())
            .await?;
        if live.folder != project.reference {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
    }
    corpus::admit_folder_write(
        call,
        &read_scope,
        &project.reference,
        active_project.as_ref(),
        DocClass::UserDoc,
    )
    .await?;
    let facts = ResourceFacts {
        space,
        class: DocClass::UserDoc,
        project: active_project,
        ancestor_folders,
        space_ability: false,
        folder_write_locked: write_locked,
        note: None,
    };
    if let Err(error) = write_scope.auth().authorize_direct_write(&facts, &facts) {
        if matches!(error, DomainError::SpaceReadOnly) {
            let (witness_call, witness_scope) = provider_ctx.unwrap_or((call, &read_scope));
            corpus::witness_folder_readonly_in_writable_space(
                witness_call,
                witness_scope,
                &write_scope,
                &facts.space,
                &project.reference,
            )
            .await?;
        }
        return Err(error.into());
    }
    Ok(CreatePlacement {
        project,
        read_scope,
        write_scope,
        replayed: allow_trashed_replay,
    })
}

fn validated_link_lines(draft: &NoteDraft) -> Result<String, PortError> {
    let mut lines = String::new();
    for link in &draft.links {
        lines.push_str(&organize::validated_link_line(link)?);
    }
    Ok(lines)
}

fn draft_metadata(
    draft: &NoteDraft,
    folder_page: bool,
    note: &NoteId,
) -> Result<(String, String), PortError> {
    if folder_page && draft.file_name.is_some() {
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    let title = draft_title(draft)?;
    if let Some(note_type) = &draft.note_type {
        notarium_syntax::unicode::validate_content(note_type)?;
    }
    if let Some(tags) = &draft.tags {
        for tag in tags {
            notarium_syntax::unicode::validate_content(tag)?;
        }
    }
    let slug = if folder_page {
        "index".to_owned()
    } else if let Some(name) = draft.file_name.as_deref() {
        name.rsplit_once('.')
            .filter(|(_, ext)| ext.eq_ignore_ascii_case("md"))
            .map_or(name, |(stem, _)| stem)
            .to_owned()
    } else {
        generated_slug(&title, note)
    };
    PortableFilename::note_slug(&slug)?;
    if !folder_page && lookup_key(&slug) == "index" {
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    Ok((title, slug))
}

fn validate_draft_syntax(
    draft: &NoteDraft,
    folder_page: bool,
) -> Result<(CarrierPatchPlan, usize), PortError> {
    let note = NoteId::from_bytes([1; 16]);
    let (title, _) = draft_metadata(draft, folder_page, &note)?;
    super::validate_folder_path(draft.path.as_deref().unwrap_or_default(), true)?;
    let plan = finalize_document(
        &draft.body,
        DocClass::UserDoc,
        &note,
        &fields(draft, &title),
    )?;
    let lines = validated_link_lines(draft)?;
    let links_escaped_bytes = proposal::json_escaped_str_len(&lines);
    if !lines.is_empty() {
        // Markdown reference definitions are local syntax. Reject a hidden
        // link before resolving the project or reading any link target.
        carrier_with_links(patch::apply(&draft.body, &plan)?, lines)?;
    }
    Ok((plan, links_escaped_bytes))
}

impl PreparedDraft {
    fn new(
        call: &ToolCallContext<'_>,
        placement: &CreatePlacement,
        draft: NoteDraft,
        folder_page: bool,
        position: u16,
        item_hash: Option<ContentDigest>,
    ) -> Result<Self, PortError> {
        let project = &placement.project;
        let command = item_command(call, project, &draft, position, item_hash);
        let note = stable_note_id(&command.key, &project.reference);
        let (title, slug) = draft_metadata(&draft, folder_page, &note)?;
        let lines = validated_link_lines(&draft)?;
        let raw_path = clean_path(draft.path.as_deref().unwrap_or_default())?;
        let plan = finalize_document(
            &draft.body,
            DocClass::UserDoc,
            &note,
            &fields(&draft, &title),
        )?;
        let (carrier, link_block) = carrier_with_links(patch::apply(&draft.body, &plan)?, lines)?;
        Ok(Self {
            note,
            command,
            title,
            slug,
            raw_path,
            folder_page,
            carrier,
            link_block,
            draft,
        })
    }
}

fn item_command(
    call: &ToolCallContext<'_>,
    project: &ProjectRoute,
    draft: &NoteDraft,
    position: u16,
    item_hash: Option<ContentDigest>,
) -> CommandIdentity {
    let mut command = call.command_identity(&project.scope, "create_note", position);
    if let Some(hash) = item_hash {
        command.hash = hash;
        if matches!(call.target, EgressTarget::ExternalMcp)
            && let Some(key) = &draft.idempotency_key
        {
            command.key = derive_key(
                "notarium.mcp.create-note-item.v1",
                &[
                    command_actor(&call.auth).as_bytes(),
                    project.reference.space_id.as_str().as_bytes(),
                    project.reference.folder_id.as_str().as_bytes(),
                    key.as_bytes(),
                ],
            );
        }
    }
    command
}

fn stable_note_id(key: &CommandKey, project: &FolderRef) -> NoteId {
    let digest = derive_digest(
        "notarium.mcp.created-note.v1",
        &[
            project.space_id.as_str().as_bytes(),
            project.folder_id.as_str().as_bytes(),
            key.as_str().as_bytes(),
        ],
    );
    NoteId::from_bytes(digest.as_bytes()[..16].try_into().expect("fixed digest"))
}

fn draft_title(draft: &NoteDraft) -> Result<String, PortError> {
    if let Some(title) = &draft.title {
        return validated_title(title);
    }
    let header = frontmatter::analyze(&draft.body, DocClass::UserDoc)?;
    if let Some(YamlValue::String(title)) = header
        .fields
        .as_ref()
        .and_then(|fields| fields.get("title"))
    {
        return validated_title(title);
    }
    let analysis = markdown::analyze(&draft.body, header.carrier.body)?;
    if let Some(heading) = analysis.leading_h1(&draft.body, header.carrier.body) {
        return validated_title(&heading.title);
    }
    let first = notarium_syntax::lines::with_endings(header.carrier.body.slice(&draft.body)?)
        .map(notarium_syntax::lines::strip_ending)
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?;
    validated_title(first)
}

fn fields(draft: &NoteDraft, title: &str) -> Vec<FieldEdit> {
    let mut edits = vec![FieldEdit::Set {
        key: "title".to_owned(),
        value: YamlValue::String(title.to_owned()),
    }];
    if let Some(note_type) = &draft.note_type {
        edits.push(FieldEdit::Set {
            key: "type".to_owned(),
            value: YamlValue::String(note_type.clone()),
        });
    }
    if let Some(tags) = &draft.tags {
        let mut seen = BTreeSet::new();
        let values = tags
            .iter()
            .filter_map(|tag| {
                let tag = tag.trim();
                (!tag.is_empty() && seen.insert(lookup_key(tag)))
                    .then(|| YamlValue::String(tag.to_owned()))
            })
            .collect();
        edits.push(FieldEdit::Set {
            key: "tags".to_owned(),
            value: YamlValue::Sequence(values),
        });
    }
    if let Some(created_at) = &draft.created_at {
        edits.push(FieldEdit::Set {
            key: "created".to_owned(),
            value: YamlValue::String(String::from(*created_at)),
        });
    }
    edits
}

struct PreparedLink {
    relation: String,
    target: LinkTarget,
}

async fn resolve_draft_targets(
    call: &ToolCallContext<'_>,
    provider: Option<&ToolCallContext<'_>>,
    scope: &SpaceContext,
    source_project: Option<&FolderId>,
    draft: &PreparedDraft,
) -> Result<Vec<(LinkTarget, Option<FolderId>)>, PortError> {
    let mut targets = Vec::with_capacity(draft.draft.links.len());
    for link in &draft.draft.links {
        let refreshed_scope = call.refresh_space(scope)?;
        let resolved = organize::resolve_target(
            call,
            provider,
            &refreshed_scope,
            DocClass::UserDoc,
            source_project,
            link.to.as_deref(),
            link.to_title.as_deref(),
        )
        .await?;
        targets.push(resolved);
    }
    Ok(targets)
}

fn link_lines(
    links: &[PreparedLink],
    bindings: &BTreeMap<usize, NoteId>,
) -> Result<String, PortError> {
    let mut lines = String::new();
    for (index, PreparedLink { relation, target }) in links.iter().enumerate() {
        if let LinkTarget::AuthoredName(title) = target
            && let Some(note) = bindings.get(&index)
        {
            lines.push_str(&organize::format_link_line(
                relation,
                &LinkTarget::Note(note.clone()),
                Some(title),
            )?);
        } else {
            lines.push_str(&organize::format_link_line(relation, target, None)?);
        }
    }
    Ok(lines)
}

fn carrier_with_links(
    carrier: String,
    lines: String,
) -> Result<(String, Option<ByteSpan>), PortError> {
    if lines.is_empty() {
        return Ok((carrier, None));
    }
    let header = notarium_syntax::carrier::Carrier::scan(&carrier)?;
    let analysis = markdown::analyze(&carrier, header.body)?;
    // Put graph links after the leading heading, before an open fence could
    // swallow them. Insert bytes without rewriting any authored paragraph.
    let at = analysis
        .leading_h1(&carrier, header.body)
        .map_or(header.body.start(), |heading| heading.heading_span.end());
    let (before, after) = carrier.split_at(at);
    let eol = header.eol;
    let separator = if header.header.is_some()
        && at == header.body.start()
        && !notarium_syntax::lines::ends_with_eol(before)
    {
        eol
    } else {
        separator_after(&before[header.body.start()..], eol)
    };
    let lines = notarium_syntax::lines::convert_lf(&lines, eol);
    let start = at + separator.len();
    let block = ByteSpan::new(start, start + lines.len())?;
    let carrier = format!("{before}{separator}{lines}{eol}{after}");
    verify_generated_link_block(&carrier, block)?;
    Ok((carrier, Some(block)))
}

async fn prepare_links_journaled(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    draft: &PreparedDraft,
) -> Result<Vec<PreparedLink>, PortError> {
    let source_project = Some(&placement.project.reference.folder_id);
    if !draft.draft.links.iter().any(|link| link.to.is_some()) {
        let scope = call.refresh_space(&placement.read_scope)?;
        let targets = resolve_draft_targets(call, None, &scope, source_project, draft).await?;
        return Ok(targets
            .into_iter()
            .zip(&draft.draft.links)
            .map(|((target, _), link)| PreparedLink {
                relation: link.relation.clone(),
                target,
            })
            .collect());
    }
    let (targets, replayed): (Vec<NoteId>, bool) = call
        .journal_plan_with_key(
            "create_link_targets",
            &draft.command.key,
            draft.command.hash,
            || async {
                let read_scope = call.refresh_space(&placement.read_scope)?;
                let write_scope = call.refresh_space(&placement.write_scope)?;
                let suffix =
                    super::resolve_create_path_suffix(call, &placement.project, &draft.raw_path)
                        .await?;
                corpus::authorize_nearest_folder_write(
                    call,
                    &read_scope,
                    &write_scope,
                    Some(placement.project.reference.folder_id.clone()),
                    &suffix,
                    DocClass::UserDoc,
                )
                .await?;
                let resolved =
                    resolve_draft_targets(call, None, &read_scope, source_project, draft).await?;
                Ok(resolved
                    .into_iter()
                    .filter_map(|(target, _)| match target {
                        LinkTarget::Note(note) => Some(note),
                        LinkTarget::AuthoredName(_) | LinkTarget::Folder(_) => None,
                    })
                    .collect())
            },
        )
        .await?;
    let mut stable = targets.into_iter();
    let mut links = Vec::with_capacity(draft.draft.links.len());
    for link in &draft.draft.links {
        let scope = call.refresh_space(&placement.read_scope)?;
        let target = match (link.to.as_deref(), link.to_title.as_deref()) {
            (Some(raw), None) => {
                let expected = NoteId::parse(raw)?;
                let note = stable
                    .next()
                    .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
                if note != expected {
                    return Err(invalid(ValidationReason::SourceMismatch));
                }
                if replayed {
                    match organize::resolve_target(
                        call,
                        None,
                        &scope,
                        DocClass::UserDoc,
                        source_project,
                        Some(raw),
                        None,
                    )
                    .await
                    {
                        Ok((target, _)) => target,
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                            let created_meta = super::metadata_snapshot(
                                call,
                                &scope,
                                &draft.note,
                                None,
                                notarium_core::receipt::CausalBasis::Await(Default::default()),
                            )
                            .await?;
                            if super::is_note_metadata_hidden(&created_meta.metadata, true) {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            created_meta.metadata.listing(scope.auth())?;
                            corpus::admit_note_metadata_write(call, &scope, &created_meta.metadata)
                                .await?;
                            super::authorize_metadata_note_write_with_witness(
                                call,
                                &scope,
                                &draft.note,
                                &created_meta.metadata,
                            )
                            .await?;
                            let observed = super::metadata_snapshot(
                                call,
                                &call.refresh_space(&scope)?,
                                &note,
                                None,
                                notarium_core::receipt::CausalBasis::Await(Default::default()),
                            )
                            .await?;
                            if observed.metadata.lifecycle() != Lifecycle::Trashed {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            observed.metadata.listing(scope.auth())?;
                            corpus::admit_note_metadata_write(call, &scope, &observed.metadata)
                                .await?;
                            LinkTarget::Note(note)
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    LinkTarget::Note(note)
                }
            }
            (None, Some(title)) => {
                let (target, _) = organize::resolve_target(
                    call,
                    None,
                    &scope,
                    DocClass::UserDoc,
                    source_project,
                    None,
                    Some(title),
                )
                .await?;
                target
            }
            _ => return Err(invalid(ValidationReason::InvalidQuery)),
        };
        links.push(PreparedLink {
            relation: link.relation.clone(),
            target,
        });
    }
    if stable.next().is_some() {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    Ok(links)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct JournaledCreatePath {
    stripped_segments: u16,
    raw_path_digest: ContentDigest,
}

async fn execute(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    prepared: &PreparedDraft,
) -> Result<(Committed<NoteRevision>, FolderId, SpaceContext), PortError> {
    let scope = call.refresh_space(&placement.write_scope)?;
    let project_id = placement.project.reference.folder_id.clone();
    let (suffix, suffix_replayed) = if !prepared.raw_path.is_empty()
        || (matches!(call.target, EgressTarget::ExternalMcp)
            && prepared.draft.idempotency_key.is_some())
    {
        let raw_path_digest = derive_digest(
            "notarium.mcp.create-raw-path.v1",
            &[prepared.raw_path.as_bytes()],
        );
        let (planned, replayed) = call
            .journal_plan_with_key(
                "create_path_suffix",
                &prepared.command.key,
                prepared.command.hash,
                || async {
                    let suffix = super::resolve_create_path_suffix(
                        call,
                        &placement.project,
                        &prepared.raw_path,
                    )
                    .await?;
                    let raw_segments = super::segment_count(&prepared.raw_path)?;
                    let suffix_segments = super::segment_count(&suffix)?;
                    let stripped_segments = raw_segments
                        .checked_sub(suffix_segments)
                        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                    Ok(JournaledCreatePath {
                        stripped_segments,
                        raw_path_digest,
                    })
                },
            )
            .await?;
        if planned.raw_path_digest != raw_path_digest {
            return Err(DomainError::IdempotencyKeyReused.into());
        }
        let suffix = super::strip_leading_segments(&prepared.raw_path, planned.stripped_segments)?;
        (suffix, replayed)
    } else {
        (
            super::resolve_create_path_suffix(call, &placement.project, &prepared.raw_path).await?,
            false,
        )
    };
    super::admit_destination_anchor_for_replay(
        call,
        &scope,
        &Some(project_id.clone()),
        &suffix,
        DocClass::UserDoc,
        placement.replayed || suffix_replayed,
    )
    .await?;
    let destination = if suffix.is_empty() {
        notarium_core::ports::NoteDestination::Existing(Some(project_id.clone()))
    } else {
        notarium_core::ports::NoteDestination::EnsureSuffix {
            base: Some(project_id.clone()),
            suffix: suffix.clone(),
        }
    };
    let write = Mutation {
        identity: prepared.command.clone(),
        preconditions: Preconditions::default(),
        input: notarium_core::ports::CreateNoteAt {
            note: prepared.note.clone(),
            destination,
            slug: prepared.slug.clone(),
            class: DocClass::UserDoc,
            carrier: prepared.carrier.clone(),
            folder_page: prepared.folder_page,
        },
    };
    let checked_before = super::verify_note_replay_write(
        call,
        &scope,
        &prepared.note,
        true,
        CausalBasis::Await(Default::default()),
    )
    .await?;
    // A project may have been marked below the original destination since
    // commit. Only a read-only receipt lookup may use the caller's live scope.
    let mut replay_scope = scope.clone();
    let receipt = if (placement.replayed || suffix_replayed)
        && matches!(call.target, EgressTarget::ExternalMcp)
    {
        replay_scope = call.refresh_space(&placement.read_scope)?;
        let writer = call.corpus_writer(replay_scope.clone()).await?;
        replay_scope = call.post_write_scope(&writer)?;
        let proof = Mutation {
            identity: write.identity.clone(),
            preconditions: write.preconditions.clone(),
            input: notarium_core::ports::CreateNoteAtProof {
                note: write.input.note.clone(),
                destination: write.input.destination.clone(),
                slug: write.input.slug.clone(),
                class: write.input.class,
                carrier_digest: notarium_syntax::content_digest(&write.input.carrier),
                folder_page: write.input.folder_page,
            },
        };
        call.registry
            .engine
            .replay_create_note_at(writer, proof)
            .await?
    } else {
        None
    };
    let committed = if let Some(committed) = receipt {
        committed
    } else {
        let writer = call.corpus_writer(scope).await?;
        let post_scope = call.post_write_scope(&writer)?;
        replay_scope = post_scope.clone();
        match call.registry.engine.create_note_at(writer, write).await {
            Ok(committed) => committed,
            Err(error) => {
                match &error {
                    PortError::Domain(DomainError::RevisionConflict { .. })
                    | PortError::Domain(DomainError::AbilityWriteForbidden) => {
                        call.invalidate_provider_selection(&post_scope.scope().space_id);
                        corpus::record_note_origin_by_id(call, &post_scope, &prepared.note)
                            .await
                            .map_err(|err| call.collapse_hidden(err))?;
                    }
                    PortError::Domain(DomainError::SpaceReadOnly) => {
                        call.invalidate_provider_selection(&post_scope.scope().space_id);
                        let mut witnessed_note = false;
                        if call.is_in_app() {
                            match super::metadata_snapshot(
                                call,
                                &post_scope,
                                &prepared.note,
                                None,
                                CausalBasis::Await(Default::default()),
                            )
                            .await
                            {
                                Ok(observed) => {
                                    if observed
                                        .metadata
                                        .authorize_current_space_write(post_scope.auth())
                                        .is_ok()
                                    {
                                        corpus::note_metadata(
                                            call,
                                            &post_scope,
                                            &observed.metadata,
                                        )
                                        .await
                                        .map_err(|err| call.collapse_hidden(err))?;
                                        witnessed_note = true;
                                    }
                                }
                                Err(err) if corpus::hidden(&err) => {}
                                Err(err) => return Err(err),
                            }
                        }
                        if !witnessed_note {
                            corpus::witness_nearest_live_folder_readonly(
                                call,
                                &post_scope,
                                Some(project_id),
                                &suffix,
                            )
                            .await?;
                        }
                    }
                    PortError::Domain(DomainError::PathConflict { .. }) => {
                        call.invalidate_provider_selection(&post_scope.scope().space_id);
                        corpus::record_nearest_live_folder_origin(
                            call,
                            &post_scope,
                            Some(project_id),
                            &suffix,
                        )
                        .await?;
                    }
                    PortError::Domain(DomainError::ValidationFailed { diagnostic })
                        if matches!(
                            diagnostic.reason,
                            ValidationReason::InvalidPathComponent
                                | ValidationReason::InvalidAuthority
                        ) =>
                    {
                        call.invalidate_provider_selection(&post_scope.scope().space_id);
                        corpus::record_nearest_live_folder_origin(
                            call,
                            &post_scope,
                            Some(project_id),
                            &suffix,
                        )
                        .await?;
                    }
                    _ => {}
                }
                return Err(error);
            }
        }
    };
    if committed.replayed {
        call.mark_replayed();
        if !checked_before {
            super::verify_note_replay_write(
                call,
                &replay_scope,
                &prepared.note,
                false,
                CausalBasis::Exact(ReceiptSet::new([committed.receipt.clone()])?),
            )
            .await?;
        }
    }
    call.mark_committed();
    let parent = committed.value.parent.clone();
    let committed = Committed {
        value: committed.value.note_revision(),
        receipt: committed.receipt,
        replayed: committed.replayed,
    };
    Ok((committed, parent, replay_scope))
}

async fn result(
    call: &mut ToolCallContext<'_>,
    mut post_scope: SpaceContext,
    prepared: &PreparedDraft,
    committed: Committed<NoteRevision>,
    parent: FolderId,
) -> Result<Value, PortError> {
    let note = &prepared.note;
    post_scope.budget = call.budget();
    let mut result = receipt_result(call, post_scope, note, committed, "created").await?;
    if result.get("noteId").is_some() {
        result["bodyBytes"] = json!(prepared.draft.body.len());
        result["bodyHash"] = json!(notarium_syntax::content_digest(&prepared.draft.body));
        if prepared.folder_page && matches!(call.target, EgressTarget::ExternalMcp) {
            result["folderPage"] =
                json!({ "status": "present", "folderId": parent, "noteId": note });
        }
    }
    Ok(result)
}

pub(super) async fn create_one(
    call: &mut ToolCallContext<'_>,
    raw: Value,
) -> Result<Value, PortError> {
    let input: CreateInput = decode(raw)?;
    validate_draft_syntax(&input.draft, input.folder_page)?;
    let pre_commit = call.egress_checkpoint();
    let mut created_note_id: Option<NoteId> = None;
    let prepared_commit: Result<
        (
            PreparedDraft,
            Committed<NoteRevision>,
            FolderId,
            SpaceContext,
        ),
        PortError,
    > = async {
        let placement = placement(
            call,
            &input.project,
            Some(CreatePrecheck {
                draft_path: input.draft.path.as_deref(),
                folder_page: input.folder_page,
                links: &input.draft.links,
            }),
        )
        .await?;
        let prepared =
            PreparedDraft::new(call, &placement, input.draft, input.folder_page, 0, None)?;
        created_note_id = Some(prepared.note.clone());
        prepare_links_journaled(call, &placement, &prepared).await?;
        let (committed, parent, post_scope) = execute(call, &placement, &prepared).await?;
        Ok((prepared, committed, parent, post_scope))
    }
    .await;
    let (prepared, committed, parent, post_scope) = match prepared_commit {
        Ok(ok) => ok,
        Err(error) => {
            if !call.has_real_commit() {
                call.rollback_egress_preserving_error_witnesses(
                    pre_commit,
                    &error,
                    created_note_id.as_ref().map_or(
                        crate::mcp::PreserveErrorNotes::None,
                        crate::mcp::PreserveErrorNotes::Only,
                    ),
                )?;
            }
            return Err(error);
        }
    };
    result(call, post_scope, &prepared, committed, parent).await
}

struct CreatedDraft {
    prepared: PreparedDraft,
    links: Vec<PreparedLink>,
    committed: Committed<NoteRevision>,
    parent: FolderId,
    post_scope: SpaceContext,
}

async fn create_draft(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    index: u16,
    raw: Value,
) -> Result<CreatedDraft, (Option<NoteId>, PortError)> {
    let bytes =
        serde_json::to_vec(&raw).map_err(|_| (None, invalid(ValidationReason::InvalidQuery)))?;
    let hash = derive_digest("notarium.mcp.create-note-item-arguments.v1", &[&bytes]);
    let draft = decode(raw).map_err(|err| (None, err))?;
    let prepared = PreparedDraft::new(call, placement, draft, false, index, Some(hash))
        .map_err(|err| (None, err))?;
    let note_id = prepared.note.clone();
    let links = prepare_links_journaled(call, placement, &prepared)
        .await
        .map_err(|err| (Some(note_id.clone()), err))?;
    let link_targets_key =
        ToolCallContext::journal_key(&prepared.command.key, "create_link_targets");
    let path_suffix_key = ToolCallContext::journal_key(&prepared.command.key, "create_path_suffix");
    let (committed, parent, post_scope) = match execute(call, placement, &prepared).await {
        Ok(values) => values,
        Err(error) => {
            if crate::mcp::should_abort_tentative_plans(&error) {
                call.abort_tentative_key(link_targets_key).await;
                call.abort_tentative_key(path_suffix_key).await;
            }
            return Err((Some(note_id), error));
        }
    };
    let post_commit_integrity = |reason: &str| {
        PortError::Unavailable(
            OperationalFailure::new(
                derive_digest("notarium.mcp.create-notes-batch.v1", &[reason.as_bytes()]),
                CommitEffect::Unknown,
                RetryAdvice::RetrySameCommand,
                true,
            )
            .expect("same-command retry has durable identity"),
        )
    };
    placement
        .write_scope
        .scope()
        .check(committed.receipt.scope())
        .map_err(|_| {
            (
                Some(note_id.clone()),
                post_commit_integrity("receipt_scope_mismatch"),
            )
        })?;
    if committed.value.note != prepared.note {
        return Err((
            Some(note_id),
            post_commit_integrity("receipt_note_mismatch"),
        ));
    }
    Ok(CreatedDraft {
        prepared,
        links,
        committed,
        parent,
        post_scope,
    })
}

async fn resolve_batch_links(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    draft: &CreatedDraft,
    titles: &BTreeMap<String, BTreeSet<NoteId>>,
) -> Result<Option<(Committed<NoteRevision>, SpaceContext)>, PortError> {
    let Some(block) = draft.prepared.link_block else {
        return Ok(None);
    };
    if !draft
        .links
        .iter()
        .any(|link| matches!(link.target, LinkTarget::AuthoredName(_)))
    {
        return Ok(None);
    }
    // Neighboring creates may succeed on retry. Fix this item's choices,
    // including an empty selection, before applying its revision-guarded edit.
    let command = &draft.prepared.command;
    let (bindings, _) = call
        .journal_plan_with_key(
            "create_link_bindings",
            &command.key,
            command.hash,
            || async {
                Ok(draft
                    .links
                    .iter()
                    .enumerate()
                    .filter_map(|(index, link)| {
                        let LinkTarget::AuthoredName(title) = &link.target else {
                            return None;
                        };
                        let ids = titles.get(&lookup_key(title))?;
                        match ids.first() {
                            Some(note) if ids.len() == 1 && note != &draft.prepared.note => {
                                Some((index, note.clone()))
                            }
                            _ => None,
                        }
                    })
                    .collect::<BTreeMap<_, _>>())
            },
        )
        .await?;
    let bindings_key = ToolCallContext::journal_key(&command.key, "create_link_bindings");
    let header = notarium_syntax::carrier::Carrier::scan(&draft.prepared.carrier)?;
    let resolved = link_lines(&draft.links, &bindings)?;
    let resolved = notarium_syntax::lines::convert_lf(&resolved, header.eol);
    if resolved == block.slice(&draft.prepared.carrier)? {
        call.mark_batch_item_committed(&bindings_key);
        return Ok(None);
    }
    let mut identity = command.clone();
    identity.key = derive_key(
        "notarium.mcp.create-note-link-resolution.v1",
        &[
            identity.key.as_str().as_bytes(),
            notarium_syntax::content_digest(&resolved).as_bytes(),
        ],
    );
    let scope = call
        .confined_space(placement.project.scope.clone())
        .await?
        .restrict_to_project(&placement.project.reference)?;
    let edited = async {
        let updated_block = ByteSpan::new(block.start(), block.start() + resolved.len())?;
        let plan = patch::plan(
            &draft.prepared.carrier,
            header.body,
            vec![(CarrierEditOrigin::Body, block, resolved)],
        )?;
        verify_generated_link_block(
            &patch::apply(&draft.prepared.carrier, &plan)?,
            updated_block,
        )?;
        let preconditions = Preconditions {
            revision: Some(draft.committed.value.revision.clone()),
            ..Preconditions::default()
        };
        // The link upgrade has a separate receipt. Its acknowledgement can
        // also be lost before the source directory becomes a project.
        if draft.committed.replayed && matches!(call.target, EgressTarget::ExternalMcp) {
            let current = call.refresh_space(&placement.read_scope)?;
            let writer = call.corpus_writer(current).await?;
            let post_scope = call.post_write_scope(&writer)?;
            if let Some(committed) = call
                .registry
                .engine
                .replay_note_write(
                    writer,
                    Mutation {
                        identity: identity.clone(),
                        preconditions: preconditions.clone(),
                        input: notarium_core::ports::NoteWriteProof::Edit {
                            note: draft.prepared.note.clone(),
                            plan_digest: patch::plan_digest(&plan),
                        },
                    },
                )
                .await?
            {
                return Ok((committed, post_scope));
            }
        }
        let writer = call.corpus_writer(scope).await?;
        let post_scope = call.post_write_scope(&writer)?;
        let committed = call
            .registry
            .engine
            .edit_note(
                writer,
                Mutation {
                    identity,
                    preconditions,
                    input: EditNote {
                        note: draft.prepared.note.clone(),
                        plan,
                    },
                },
            )
            .await?;
        Ok((committed, post_scope))
    }
    .await;
    match edited {
        Ok((committed, post_scope)) => {
            call.mark_batch_item_committed(&bindings_key);
            Ok(Some((committed, post_scope)))
        }
        Err(error) => {
            if crate::mcp::should_abort_tentative_plans(&error) {
                call.abort_tentative_key(bindings_key).await;
            }
            Err(error)
        }
    }
}

pub(in crate::mcp) fn post_commit_error(label: &str, error: PortError) -> PortError {
    match batch_operational_error(label, error, true) {
        PortError::Domain(domain) => PortError::Unavailable(
            OperationalFailure::new(
                derive_digest(label, &[domain.code().as_bytes()]),
                CommitEffect::Unknown,
                RetryAdvice::RetrySameCommand,
                true,
            )
            .expect("same-command retry has durable identity"),
        ),
        other => other,
    }
}

pub(in crate::mcp) fn batch_operational_error(
    label: &str,
    error: PortError,
    committed_any: bool,
) -> PortError {
    if committed_any && matches!(error, PortError::Domain(DomainError::RateLimited { .. })) {
        return PortError::Unavailable(
            OperationalFailure::new(
                derive_digest(label, &[error.code().as_bytes()]),
                CommitEffect::Unknown,
                RetryAdvice::RetrySameCommand,
                true,
            )
            .expect("same-command retry has durable identity"),
        );
    }
    if matches!(error, PortError::Domain(_)) {
        return error;
    }
    let unknown_retryable = matches!(
        &error,
        PortError::Cancelled(failure)
            | PortError::DeadlineExceeded(failure)
            | PortError::Unavailable(failure)
            | PortError::Internal(failure)
            if failure.effect() == CommitEffect::Unknown
                && failure.retry() == RetryAdvice::RetrySameCommand
    );
    if unknown_retryable {
        return error;
    }
    let unknown_any = matches!(
        &error,
        PortError::Cancelled(failure)
            | PortError::DeadlineExceeded(failure)
            | PortError::Unavailable(failure)
            | PortError::Internal(failure)
            if failure.effect() == CommitEffect::Unknown
    );
    if unknown_any || committed_any {
        let diagnostic = derive_digest(label, &[error.code().as_bytes()]);
        let failure = OperationalFailure::new(
            diagnostic,
            CommitEffect::Unknown,
            RetryAdvice::RetrySameCommand,
            true,
        )
        .expect("same-command retry has durable identity");
        match error {
            PortError::Cancelled(_) => PortError::Cancelled(failure),
            PortError::DeadlineExceeded(_) => PortError::DeadlineExceeded(failure),
            PortError::Unavailable(_) | PortError::Internal(_) => PortError::Unavailable(failure),
            PortError::Domain(domain) => PortError::Domain(domain),
        }
    } else {
        error
    }
}

pub(super) async fn create_many(
    call: &mut ToolCallContext<'_>,
    raw: Value,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.create-notes-batch.v1";
    let input: BatchInput = decode(raw)?;
    let pre_placement = call.egress_checkpoint();
    let placement = match placement(call, &input.project, None).await {
        Ok(placement) => placement,
        Err(error) => {
            call.rollback_egress_preserving_error_witnesses(
                pre_placement,
                &error,
                crate::mcp::PreserveErrorNotes::None,
            )?;
            return Err(error);
        }
    };
    let mut titles: BTreeMap<String, BTreeSet<NoteId>> = BTreeMap::new();
    let mut created = Vec::with_capacity(input.notes.len());
    // Commit independently before treating any generated ID as a valid target.
    for (index, raw) in input.notes.into_iter().enumerate() {
        let item_checkpoint = call.egress_checkpoint();
        match create_draft(call, &placement, index as u16, raw).await {
            Ok(item) => {
                titles
                    .entry(lookup_key(&item.prepared.title))
                    .or_default()
                    .insert(item.prepared.note.clone());
                created.push(Ok(item));
            }
            Err((note_id, error)) => {
                if call.egress_overflowed() {
                    call.rollback_egress(item_checkpoint);
                    return Err(if call.has_committed() {
                        post_commit_error(LABEL, error)
                    } else {
                        error
                    });
                }
                match batch_operational_error(LABEL, error, call.has_committed()) {
                    PortError::Domain(domain)
                        if !matches!(
                            domain,
                            DomainError::AuthenticationFailed | DomainError::RateLimited { .. }
                        ) =>
                    {
                        let domain_err = PortError::Domain(domain.clone());
                        if let Err(err) = call.rollback_egress_preserving_error_witnesses(
                            item_checkpoint,
                            &domain_err,
                            note_id.as_ref().map_or(
                                crate::mcp::PreserveErrorNotes::None,
                                crate::mcp::PreserveErrorNotes::Only,
                            ),
                        ) {
                            return Err(if call.has_committed() {
                                post_commit_error(LABEL, err)
                            } else {
                                err
                            });
                        }
                        created.push(Err(domain));
                    }
                    operational => {
                        call.rollback_egress(item_checkpoint);
                        return Err(operational);
                    }
                }
            }
        }
    }
    let mut results = Vec::with_capacity(created.len());
    for (index, row) in created.into_iter().enumerate() {
        let draft = match row {
            Ok(draft) => draft,
            Err(error) => {
                results.push(json!({ "index": index, "ok": false, "error": error.code() }));
                continue;
            }
        };
        let link_checkpoint = call.egress_checkpoint();
        let (committed, post_scope, link_error) =
            match resolve_batch_links(call, &placement, &draft, &titles).await {
                Ok(Some((committed, post_scope))) => (committed, post_scope, None),
                Ok(None) => (draft.committed, draft.post_scope, None),
                Err(error) => {
                    call.rollback_egress(link_checkpoint);
                    if call.egress_overflowed() {
                        return Err(post_commit_error(LABEL, error));
                    }
                    call.invalidate_provider_selection(&placement.project.scope.space_id);
                    match batch_operational_error(LABEL, error, true) {
                        PortError::Domain(domain)
                            if !matches!(
                                domain,
                                DomainError::AuthenticationFailed | DomainError::RateLimited { .. }
                            ) =>
                        {
                            let refreshed =
                                match call.confined_space(placement.project.scope.clone()).await {
                                    Ok(confined) => {
                                        match confined
                                            .restrict_to_project(&placement.project.reference)
                                        {
                                            Ok(narrowed) => Some(narrowed),
                                            Err(err)
                                                if call.is_in_app()
                                                    && corpus::hidden(&err.clone().into()) =>
                                            {
                                                None
                                            }
                                            Err(err) => {
                                                return Err(post_commit_error(LABEL, err.into()));
                                            }
                                        }
                                    }
                                    Err(err) if call.is_in_app() && corpus::hidden(&err) => None,
                                    Err(err) => return Err(post_commit_error(LABEL, err)),
                                };
                            match refreshed {
                                Some(post_scope) => {
                                    (draft.committed, post_scope, Some(domain.code()))
                                }
                                None => {
                                    results.push(json!({
                                        "index": index,
                                        "ok": true,
                                        "outcome": "created",
                                    }));
                                    continue;
                                }
                            }
                        }
                        operational => return Err(operational),
                    }
                }
            };
        let mut value = result(call, post_scope, &draft.prepared, committed, draft.parent).await?;
        if let Some(error) = link_error
            && value.get("noteId").is_some()
        {
            value["linkError"] = json!(error);
        }
        value["index"] = json!(index);
        value["ok"] = json!(true);
        results.push(value);
    }
    if !call.has_real_commit() {
        call.abort_tentative_plans().await;
    }
    Ok(json!({ "results": results }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(effect: CommitEffect, retry: RetryAdvice, idempotent: bool) -> OperationalFailure {
        OperationalFailure::new(
            ContentDigest::from_bytes([1; 32]),
            effect,
            retry,
            idempotent,
        )
        .unwrap()
    }

    #[test]
    fn proposal_field_budget_includes_the_generated_title() {
        let check = |count| {
            let body = format!("---\nitems: [{}]\n---\n# Short", "a,".repeat(count));
            let args = json!({ "project": "team/docs", "body": body });
            proposal::validate_create_input(crate::mcp::ToolName::CreateNote, &args)
        };
        assert!(!check(8187).unwrap());
        assert!(matches!(
            check(8188),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
    }

    #[test]
    fn proposal_title_limit_checks_the_generated_create_title() {
        use crate::mcp::ToolName;

        let check = |body: &str| {
            let args = json!({ "project": "team/docs", "body": body });
            proposal::validate_create_input(ToolName::CreateNote, &args)
        };
        let exact = "é".repeat(32 * 1024);
        let long = format!("{exact}x");
        assert!(!check(&format!("# {exact}")).unwrap());
        assert!(!check(&format!("---\ntitle: Short\n---\n# {long}")).unwrap());
        for body in [
            format!("# {long}"),
            format!("---\ntitle: {long}\n---\n# Short"),
            long,
        ] {
            assert!(matches!(
                check(&body),
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if json!(diagnostic.reason) == "title_too_long"
            ));
        }
    }

    #[test]
    fn batch_operational_error_preserves_variants_and_unknown_retry_advice() {
        let label = "notarium.test.batch-op.v1";

        let uncomm =
            PortError::Unavailable(op(CommitEffect::NotCommitted, RetryAdvice::Never, false));
        assert_eq!(
            batch_operational_error(label, uncomm.clone(), false),
            uncomm
        );

        let upgraded_unavail = batch_operational_error(label, uncomm, true);
        assert!(matches!(
            upgraded_unavail,
            PortError::Unavailable(f)
                if f.effect() == CommitEffect::Unknown && f.retry() == RetryAdvice::RetrySameCommand
        ));

        let cancelled =
            PortError::Cancelled(op(CommitEffect::NotCommitted, RetryAdvice::Never, false));
        let upgraded_cancel = batch_operational_error(label, cancelled, true);
        assert!(matches!(
            upgraded_cancel,
            PortError::Cancelled(f)
                if f.effect() == CommitEffect::Unknown && f.retry() == RetryAdvice::RetrySameCommand
        ));

        let deadline =
            PortError::DeadlineExceeded(op(CommitEffect::NotCommitted, RetryAdvice::Never, false));
        let upgraded_deadline = batch_operational_error(label, deadline, true);
        assert!(matches!(
            upgraded_deadline,
            PortError::DeadlineExceeded(f)
                if f.effect() == CommitEffect::Unknown && f.retry() == RetryAdvice::RetrySameCommand
        ));

        let unknown_never =
            PortError::DeadlineExceeded(op(CommitEffect::Unknown, RetryAdvice::Never, false));
        let upgraded_unknown = batch_operational_error(label, unknown_never, false);
        assert!(matches!(
            upgraded_unknown,
            PortError::DeadlineExceeded(f)
                if f.effect() == CommitEffect::Unknown && f.retry() == RetryAdvice::RetrySameCommand
        ));

        let domain = PortError::Domain(DomainError::ResourceNotFound);
        assert_eq!(batch_operational_error(label, domain.clone(), true), domain);

        let rate_limited = PortError::Domain(DomainError::RateLimited {
            retry_after_ms: 1000,
            budget: notarium_core::error::BudgetKind::Concurrency,
        });
        assert_eq!(
            batch_operational_error(label, rate_limited.clone(), false),
            rate_limited
        );
        assert!(matches!(
            batch_operational_error(label, rate_limited.clone(), true),
            PortError::Unavailable(f)
                if f.effect() == CommitEffect::Unknown && f.retry() == RetryAdvice::RetrySameCommand
        ));
        assert!(matches!(
            post_commit_error(label, rate_limited),
            PortError::Unavailable(f)
                if f.effect() == CommitEffect::Unknown && f.retry() == RetryAdvice::RetrySameCommand
        ));
        assert!(matches!(
            post_commit_error(label, invalid(ValidationReason::SourceMismatch)),
            PortError::Unavailable(f)
                if f.effect() == CommitEffect::Unknown && f.retry() == RetryAdvice::RetrySameCommand
        ));
    }
}
