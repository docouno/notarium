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
        ClassEgressScope, Committed, EditNote, FolderEgressScope, FolderSnapshot, LinkTarget,
        Mutation, NoteRevision, Preconditions, SpaceContext,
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
    let (scope, project) = session::resolve_project_for_direct_write(
        call,
        handle,
        session::DirectWriteKind::Class(DocClass::UserDoc),
    )
    .await?;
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

async fn placement(
    call: &ToolCallContext<'_>,
    handle: &str,
    precheck: Option<CreatePrecheck<'_>>,
) -> Result<CreatePlacement, PortError> {
    let (project, replayed): (ProjectRoute, bool) = call
        .journal_plan("create_project", || async {
            let mut project = observe_project(call, handle).await?;
            let read_scope = call.confined_space(project.scope.clone()).await?;
            read_scope.auth().authorize_direct_class_write_static(
                &project.scope.space_id,
                DocClass::UserDoc,
                false,
            )?;
            let write_scope = read_scope.clone().restrict_to_project(&project.reference)?;
            let suffix = if let Some(raw) = precheck.as_ref().and_then(|p| p.draft_path) {
                let cleaned = clean_path(raw)?;
                let (suffix, probed) =
                    corpus::resolve_create_project_path_suffix(call, &project, &cleaned).await?;
                project.space_metadata_probed |= probed;
                suffix
            } else {
                String::new()
            };
            let (anchor, tail, anchor_drifted) = corpus::authorize_nearest_folder_write(
                call,
                &read_scope,
                &write_scope,
                Some(project.reference.folder_id.clone()),
                &suffix,
                DocClass::UserDoc,
            )
            .await?;
            project.space_metadata_probed |= anchor_drifted;
            if let Some(pre) = &precheck {
                if pre.folder_page {
                    check_cover_destination(&anchor, &tail, None)?;
                }
                for link in pre.links {
                    organize::resolve_target(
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
    if replayed {
        let read_scope = call.confined_space(project.scope.clone()).await?;
        call.authorize_space_write(&read_scope)?;
        read_scope.auth().authorize_direct_class_write_static(
            &project.scope.space_id,
            DocClass::UserDoc,
            false,
        )?;
        if project.space_metadata_probed {
            corpus::witness_space_metadata(call, &read_scope)?;
        }
    }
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
    if provider_ctx.is_none() {
        call.authorize_space_write(&read_scope)?;
    }
    read_scope.auth().authorize_direct_class_write_static(
        &project.scope.space_id,
        DocClass::UserDoc,
        false,
    )?;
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
            let trashed_account = corpus::metadata_account(call, &read_scope);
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
    let (witness_call, witness_scope) = provider_ctx.unwrap_or((call, &read_scope));
    let live_witness_scope = if witness_call.is_in_app() {
        witness_call.invalidate_provider_selection(&witness_scope.scope().space_id);
        witness_call
            .confine_scope(witness_scope.clone())
            .await
            .map_err(|err| witness_call.collapse_hidden(err))?
    } else {
        witness_scope.clone()
    };
    corpus::admit_folder_write(
        witness_call,
        &live_witness_scope,
        &project.reference,
        active_project.as_ref(),
        DocClass::UserDoc,
    )
    .await
    .map_err(|err| witness_call.collapse_hidden(err))?;
    witness_call.record_folder_scope(FolderEgressScope {
        space_id: project.scope.space_id.clone(),
        project: active_project.clone(),
    })?;
    witness_call.record_class_scope(ClassEgressScope {
        space_id: project.scope.space_id.clone(),
        project: active_project.clone(),
        class: DocClass::UserDoc,
    })?;
    let facts = ResourceFacts {
        space,
        class: DocClass::UserDoc,
        project: active_project,
        ancestor_folders,
        space_ability: false,
        folder_write_locked: write_locked,
        note: None,
    };
    write_scope.auth().authorize_direct_write(&facts, &facts)?;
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
) -> Result<Vec<(LinkTarget, Option<FolderId>, Option<DocClass>)>, PortError> {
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct JournaledCreateLinkTargets {
    targets: Vec<(NoteId, Option<FolderId>, DocClass)>,
    space_metadata_probed: bool,
}

// A per-item key can outlive the request's project route. A new pin
// may hide the ancestors used in the original prefix comparison.
async fn witness_journaled_prefix(
    call: &ToolCallContext<'_>,
    project: &ProjectRoute,
    path: &str,
    previously_probed: bool,
) -> Result<(), PortError> {
    if previously_probed {
        let scope = call.confined_space(project.scope.clone()).await?;
        corpus::witness_space_metadata(call, &scope)?;
        return Ok(());
    }
    let _ = corpus::witness_create_prefix_probe(call, project, path).await?;
    Ok(())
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
            .map(|((target, _, _), link)| PreparedLink {
                relation: link.relation.clone(),
                target,
            })
            .collect());
    }
    let (planned, replayed) = call
        .journal_plan_with_key(
            "create_link_targets",
            &draft.command.key,
            draft.command.hash,
            || async {
                let read_scope = call.refresh_space(&placement.read_scope)?;
                let write_scope = call.refresh_space(&placement.write_scope)?;
                let (suffix, probed) = corpus::resolve_create_project_path_suffix(
                    call,
                    &placement.project,
                    &draft.raw_path,
                )
                .await?;
                let (_, _, anchor_drifted) = corpus::authorize_nearest_folder_write(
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
                let targets = resolved
                    .into_iter()
                    .filter_map(|(target, project, class)| match (target, class) {
                        (LinkTarget::Note(note), Some(class)) => Some((note, project, class)),
                        _ => None,
                    })
                    .collect();
                Ok(JournaledCreateLinkTargets {
                    targets,
                    space_metadata_probed: probed || anchor_drifted,
                })
            },
        )
        .await?;
    if replayed {
        witness_journaled_prefix(
            call,
            &placement.project,
            &draft.raw_path,
            planned.space_metadata_probed,
        )
        .await?;
    }
    let mut stable = planned.targets.into_iter();
    let mut links = Vec::with_capacity(draft.draft.links.len());
    let mut created_meta_verified = false;
    for link in &draft.draft.links {
        let scope = call.refresh_space(&placement.read_scope)?;
        let target = match (link.to.as_deref(), link.to_title.as_deref()) {
            (Some(raw), None) => {
                let expected = NoteId::parse(raw)?;
                let (note, _, _) = stable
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
                        Ok((target, _, _)) => target,
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                            let observed = super::metadata_snapshot(
                                call,
                                &scope,
                                &note,
                                None,
                                CausalBasis::Await(Default::default()),
                            )
                            .await?;
                            if observed.metadata.lifecycle() != Lifecycle::Trashed
                                || super::is_note_metadata_hidden(&observed.metadata, true)
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            observed.metadata.listing(scope.auth())?;
                            corpus::admit_note_metadata_write(call, &scope, &observed.metadata)
                                .await?;
                            call.record_note_metadata(&observed.metadata)?;
                            if !created_meta_verified {
                                let write_scope = if call.is_in_app() {
                                    call.refresh_space(&placement.write_scope)?
                                } else {
                                    scope.clone()
                                };
                                let created_meta = super::metadata_snapshot(
                                    call,
                                    &write_scope,
                                    &draft.note,
                                    None,
                                    CausalBasis::Await(Default::default()),
                                )
                                .await?;
                                if super::is_note_metadata_hidden(&created_meta.metadata, true) {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                                created_meta.metadata.listing(write_scope.auth())?;
                                corpus::admit_note_metadata_write(
                                    call,
                                    &write_scope,
                                    &created_meta.metadata,
                                )
                                .await?;
                                call.record_note_metadata(&created_meta.metadata)?;
                                super::authorize_metadata_note_write(
                                    &write_scope,
                                    &created_meta.metadata,
                                )?;
                                created_meta_verified = true;
                            }
                            LinkTarget::Note(note)
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    LinkTarget::Note(note)
                }
            }
            (None, Some(title)) => {
                let (target, _, _) = organize::resolve_target(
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
    space_metadata_probed: bool,
    raw_path_digest: ContentDigest,
}

async fn execute(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    prepared: PreparedDraft,
    links: Vec<PreparedLink>,
    writer_error: Option<&mut Option<DomainError>>,
    mut needs_reconfine: Option<&mut bool>,
) -> Result<CreatedDraft, PortError> {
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
                    let (suffix, probed) = corpus::resolve_create_project_path_suffix(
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
                        space_metadata_probed: probed,
                        raw_path_digest,
                    })
                },
            )
            .await?;
        if planned.raw_path_digest != raw_path_digest {
            return Err(DomainError::IdempotencyKeyReused.into());
        }
        if replayed {
            witness_journaled_prefix(
                call,
                &placement.project,
                &prepared.raw_path,
                planned.space_metadata_probed,
            )
            .await?;
        }
        let suffix = super::strip_leading_segments(&prepared.raw_path, planned.stripped_segments)?;
        (suffix, replayed)
    } else {
        let (suffix, _) = corpus::resolve_create_project_path_suffix(
            call,
            &placement.project,
            &prepared.raw_path,
        )
        .await?;
        (suffix, false)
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
    let proof = || Mutation {
        identity: prepared.command.clone(),
        preconditions: Preconditions::default(),
        input: notarium_core::ports::CreateNoteAtProof {
            note: prepared.note.clone(),
            destination: destination.clone(),
            slug: prepared.slug.clone(),
            class: DocClass::UserDoc,
            carrier_digest: notarium_syntax::content_digest(&prepared.carrier),
            folder_page: prepared.folder_page,
        },
    };
    let write = Mutation {
        identity: prepared.command.clone(),
        preconditions: Preconditions::default(),
        input: notarium_core::ports::CreateNoteAt {
            note: prepared.note.clone(),
            destination: destination.clone(),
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
    let mut unpinned_post_scope = call.refresh_space(&placement.read_scope)?;
    let receipt = if (placement.replayed || suffix_replayed)
        && matches!(call.target, EgressTarget::ExternalMcp)
    {
        if let Some(flag) = needs_reconfine.as_deref_mut() {
            *flag = true;
        }
        let writer = call.corpus_writer(unpinned_post_scope.clone()).await?;
        unpinned_post_scope = call.post_write_scope(&writer)?;
        call.registry
            .engine
            .replay_create_note_at(writer, proof())
            .await?
    } else {
        None
    };
    let is_batch = writer_error.is_some();
    let committed = if let Some(committed) = receipt {
        committed
    } else {
        let unpinned = call.refresh_space(&placement.read_scope)?;
        let writer = if let Some(cached) = writer_error {
            if let Some(err) = cached.as_ref() {
                return Err(PortError::Domain(err.clone()));
            }
            if let Some(flag) = needs_reconfine.as_deref_mut() {
                *flag = true;
            }
            match call.corpus_writer(unpinned).await {
                Ok(writer) => {
                    unpinned_post_scope = call.post_write_scope(&writer)?;
                    writer
                        .restrict_to_project(&placement.project.reference)
                        .map_err(|err| call.collapse_hidden(err.into()))?
                }
                Err(PortError::Domain(err))
                    if matches!(err, DomainError::SpaceReadOnly)
                        || corpus::provider_hidden(&PortError::Domain(err.clone())) =>
                {
                    *cached = Some(err.clone());
                    return Err(PortError::Domain(err));
                }
                Err(err) => return Err(err),
            }
        } else {
            if let Some(flag) = needs_reconfine {
                *flag = true;
            }
            let writer = call.corpus_writer(unpinned).await?;
            unpinned_post_scope = call.post_write_scope(&writer)?;
            writer
                .restrict_to_project(&placement.project.reference)
                .map_err(|err| call.collapse_hidden(err.into()))?
        };
        call.registry.engine.create_note_at(writer, write).await?
    };
    const LABEL: &str = "notarium.mcp.create-notes-batch.v1";
    if is_batch {
        let project_key = ToolCallContext::journal_key(&call.request_key, "create_project");
        let link_targets_key =
            ToolCallContext::journal_key(&prepared.command.key, "create_link_targets");
        let path_suffix_key =
            ToolCallContext::journal_key(&prepared.command.key, "create_path_suffix");
        call.mark_batch_item_outcomes(
            &[&project_key, &link_targets_key, &path_suffix_key],
            committed.replayed,
        );
    } else {
        call.mark_write_outcome(committed.replayed);
    }
    super::check_note_receipt(
        LABEL,
        placement.write_scope.scope(),
        &prepared.note,
        committed.receipt.scope(),
        &committed.value.note,
    )?;
    if committed.replayed && !checked_before {
        let receipt_error = |error| {
            super::finish_commit_receipt_error(
                LABEL,
                !call.has_real_commit(),
                call.collapse_hidden(error),
            )
        };
        let wide = if call.is_in_app() {
            call.confine_post_write_scope(unpinned_post_scope)
                .await
                .map_err(receipt_error)?
        } else {
            unpinned_post_scope
        };
        let replay_scope = if call.is_in_app() {
            wide.clone()
                .restrict_to_project(&placement.project.reference)
                .map_err(|err| receipt_error(err.into()))?
        } else {
            wide.clone()
        };
        unpinned_post_scope = wide;
        super::verify_note_replay_write(
            call,
            &replay_scope,
            &prepared.note,
            false,
            CausalBasis::Exact(ReceiptSet::new([committed.receipt.clone()])?),
        )
        .await
        .map_err(receipt_error)?;
    }
    let parent = committed.value.parent.clone();
    let committed = Committed {
        value: committed.value.note_revision(),
        receipt: committed.receipt,
        replayed: committed.replayed,
    };
    Ok(CreatedDraft {
        prepared,
        links,
        committed,
        parent,
        post_scope: unpinned_post_scope,
    })
}

async fn result(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    draft: &CreatedDraft,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.note-receipt.v1";
    let receipt_error = |error| {
        super::finish_commit_receipt_error(
            LABEL,
            !call.has_real_commit(),
            call.collapse_hidden(error),
        )
    };
    let prepared = &draft.prepared;
    let note = &prepared.note;
    let confined = if call.is_in_app() {
        let wide = call
            .confine_post_write_scope(draft.post_scope.clone())
            .await
            .map_err(receipt_error)?;
        wide.restrict_to_project(&placement.project.reference)
            .map_err(|err| receipt_error(err.into()))?
    } else {
        draft.post_scope.clone()
    };
    let mut result =
        super::read_confined_note_receipt(call, &confined, note, &draft.committed, "created")
            .await
            .map_err(receipt_error)?;
    if result.get("noteId").is_some() {
        result["bodyBytes"] = json!(prepared.draft.body.len());
        result["bodyHash"] = json!(notarium_syntax::content_digest(&prepared.draft.body));
        if prepared.folder_page && matches!(call.target, EgressTarget::ExternalMcp) {
            result["folderPage"] =
                json!({ "status": "present", "folderId": draft.parent, "noteId": note });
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
    let prepared = PreparedDraft::new(call, &placement, input.draft, input.folder_page, 0, None)?;
    let links = prepare_links_journaled(call, &placement, &prepared).await?;
    let draft = execute(call, &placement, prepared, links, None, None).await?;
    Box::pin(result(call, &placement, &draft)).await
}

struct CreatedDraft {
    prepared: PreparedDraft,
    links: Vec<PreparedLink>,
    committed: Committed<NoteRevision>,
    parent: FolderId,
    post_scope: SpaceContext,
}

struct StagedDraft {
    prepared: PreparedDraft,
    links: Vec<PreparedLink>,
}

async fn prepare_batch_draft(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    index: u16,
    raw: Value,
) -> Result<StagedDraft, PortError> {
    let bytes = serde_json::to_vec(&raw).map_err(|_| invalid(ValidationReason::InvalidQuery))?;
    let hash = derive_digest("notarium.mcp.create-note-item-arguments.v1", &[&bytes]);
    let draft = decode(raw)?;
    let prepared = PreparedDraft::new(call, placement, draft, false, index, Some(hash))?;
    let links = prepare_links_journaled(call, placement, &prepared).await?;
    Ok(StagedDraft { prepared, links })
}

async fn commit_batch_draft(
    call: &ToolCallContext<'_>,
    placement: &mut CreatePlacement,
    staged: StagedDraft,
    writer_error: &mut Option<DomainError>,
    needs_reconfine: &mut bool,
) -> Result<CreatedDraft, PortError> {
    let StagedDraft { prepared, links } = staged;
    let link_targets_key =
        ToolCallContext::journal_key(&prepared.command.key, "create_link_targets");
    let path_suffix_key = ToolCallContext::journal_key(&prepared.command.key, "create_path_suffix");
    if let Some(err) = writer_error.as_ref() {
        let port_err = PortError::Domain(err.clone());
        if crate::mcp::should_abort_tentative_plans(&port_err) {
            call.abort_tentative_key(link_targets_key).await;
            call.abort_tentative_key(path_suffix_key).await;
        }
        return Err(port_err);
    }
    if *needs_reconfine && call.is_in_app() {
        // Re-confine only after a prior draft actually acquired a writer lease.
        *needs_reconfine = false;
        let reconfined: Result<(), PortError> = async {
            placement.read_scope = call
                .confine_post_write_scope(placement.read_scope.clone())
                .await?;
            placement.write_scope = call.confine_scope(placement.write_scope.clone()).await?;
            Ok(())
        }
        .await;
        if let Err(err) = reconfined {
            if let PortError::Domain(domain) = &err
                && (matches!(domain, DomainError::SpaceReadOnly) || corpus::provider_hidden(&err))
            {
                *writer_error = Some(domain.clone());
            }
            if crate::mcp::should_abort_tentative_plans(&err) {
                call.abort_tentative_key(link_targets_key).await;
                call.abort_tentative_key(path_suffix_key).await;
            }
            return Err(err);
        }
    }
    let result = execute(
        call,
        placement,
        prepared,
        links,
        Some(writer_error),
        Some(needs_reconfine),
    )
    .await;
    if let Err(error) = &result
        && crate::mcp::should_abort_tentative_plans(error)
    {
        call.abort_tentative_key(link_targets_key).await;
        call.abort_tentative_key(path_suffix_key).await;
    }
    result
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
    let edited: Result<Option<(Committed<NoteRevision>, SpaceContext)>, PortError> = async {
        let header = notarium_syntax::carrier::Carrier::scan(&draft.prepared.carrier)?;
        let resolved = link_lines(&draft.links, &bindings)?;
        let resolved = notarium_syntax::lines::convert_lf(&resolved, header.eol);
        if resolved == block.slice(&draft.prepared.carrier)? {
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
        let unpinned_scope = call.confined_space(placement.project.scope.clone()).await?;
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
                return Ok(Some((committed, post_scope)));
            }
        }
        let writer = call.corpus_writer(unpinned_scope).await?;
        let post_scope = call.post_write_scope(&writer)?;
        let writer = writer.restrict_to_project(&placement.project.reference)?;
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
        Ok(Some((committed, post_scope)))
    }
    .await;
    match edited {
        Ok(Some((committed, post_scope))) => {
            call.mark_batch_item_outcome(&bindings_key, committed.replayed);
            Ok(Some((committed, post_scope)))
        }
        Ok(None) => {
            call.mark_batch_item_outcome(&bindings_key, draft.committed.replayed);
            Ok(None)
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

async fn render_created_batch(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    items: Vec<(usize, CreatedDraft, Option<&'static str>)>,
    results: &mut [Option<Value>],
) -> Result<(), PortError> {
    const LABEL: &str = "notarium.mcp.create-notes-batch.v1";
    if items.is_empty() {
        return Ok(());
    }
    let receipt_error = |error| {
        super::finish_commit_receipt_error(
            LABEL,
            !call.has_real_commit(),
            call.collapse_hidden(error),
        )
    };
    let mismatch = || post_commit_error(LABEL, invalid(ValidationReason::SourceMismatch));
    for (_, draft, _) in &items {
        super::check_note_receipt(
            LABEL,
            draft.post_scope.scope(),
            &draft.prepared.note,
            draft.committed.receipt.scope(),
            &draft.committed.value.note,
        )?;
    }
    if !call.is_in_app() {
        for (index, draft, link_error) in items {
            let mut value = json!({
                "noteId": draft.committed.value.note,
                "versionToken": draft.committed.value.revision,
                "outcome": "created",
                "bodyBytes": draft.prepared.draft.body.len(),
                "bodyHash": notarium_syntax::content_digest(&draft.prepared.draft.body),
                "index": index,
                "ok": true,
            });
            if let Some(error) = link_error {
                value["linkError"] = json!(error);
            }
            results[index] = Some(value);
        }
        return Ok(());
    }
    let batch_unpinned = items
        .last()
        .map(|(_, draft, _)| draft.post_scope.clone())
        .unwrap_or_else(|| placement.read_scope.clone());
    let wide = call
        .confine_post_write_scope(batch_unpinned)
        .await
        .map_err(receipt_error)?;
    let confined = wide
        .restrict_to_project(&placement.project.reference)
        .map_err(|err| receipt_error(err.into()))?;
    let mut exact_requests = Vec::with_capacity(items.len());
    for (_, draft, _) in &items {
        let receipts = ReceiptSet::new([draft.committed.receipt.clone()])
            .map_err(|err| post_commit_error(LABEL, err.into()))?;
        exact_requests.push(notarium_core::ports::GetNote {
            note: draft.prepared.note.clone(),
            revision: Some(draft.committed.value.revision.clone()),
            causal: CausalBasis::Exact(receipts),
        });
    }
    let exact_metas = match call
        .registry
        .engine
        .get_note_metadata_batch(confined.clone(), exact_requests)
        .await
    {
        Ok(metas) if metas.len() == items.len() => metas,
        Ok(_) => return Err(mismatch()),
        Err(err) if corpus::hidden(&err) => vec![None; items.len()],
        Err(err) => return Err(receipt_error(err)),
    };
    let confined = call
        .confine_post_write_scope(confined)
        .await
        .map_err(receipt_error)?;
    for ((index, draft, link_error), maybe_meta) in items.into_iter().zip(exact_metas) {
        let note = draft.prepared.note;
        if let Some(current) = maybe_meta {
            if current.reference().space_id != confined.scope().space_id
                || current.reference().note_id != note
                || current.revision() != &draft.committed.value.revision
            {
                return Err(mismatch());
            }
            if super::is_note_metadata_hidden(&current, true) {
                return Err(receipt_error(DomainError::ResourceNotFound.into()));
            }
            match corpus::note_metadata(call, &confined, &current).await {
                Ok(()) => {
                    let mut value = json!({
                        "noteId": draft.committed.value.note,
                        "versionToken": draft.committed.value.revision,
                        "outcome": "created",
                        "bodyBytes": draft.prepared.draft.body.len(),
                        "bodyHash": notarium_syntax::content_digest(&draft.prepared.draft.body),
                        "index": index,
                        "ok": true,
                    });
                    if let Some(error) = link_error {
                        value["linkError"] = json!(error);
                    }
                    results[index] = Some(value);
                    continue;
                }
                Err(err) if corpus::hidden(&err) => {}
                Err(err) => return Err(receipt_error(err)),
            }
        }
        results[index] = Some(json!({
            "outcome": "created",
            "index": index,
            "ok": true,
        }));
    }
    Ok(())
}

pub(super) async fn create_many(
    call: &mut ToolCallContext<'_>,
    raw: Value,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.create-notes-batch.v1";
    let input: BatchInput = decode(raw)?;
    let mut placement = placement(call, &input.project, None).await?;
    let mut titles: BTreeMap<String, BTreeSet<NoteId>> = BTreeMap::new();
    let abort_item = |call: &ToolCallContext<'_>, error: PortError| -> PortError {
        if call.has_committed() {
            super::finish_commit_receipt_error(
                LABEL,
                !call.has_real_commit(),
                call.collapse_hidden(error),
            )
        } else {
            call.collapse_hidden(error)
        }
    };
    // Pass 1: validate drafts and resolve all pre-existing link targets across
    // the full batch before any irreversible canonical write, so an egress
    // budget overflow aborts cleanly with `BudgetExceeded` and zero creates.
    let mut staged = Vec::with_capacity(input.notes.len());
    for (index, raw) in input.notes.into_iter().enumerate() {
        match Box::pin(prepare_batch_draft(call, &placement, index as u16, raw)).await {
            Ok(item) => staged.push(Ok(item)),
            Err(error) => {
                if !call.egress_overflowed()
                    && notarium_core::auth::PendingTaint::commits_on_error(&error)
                    && let PortError::Domain(domain) = error
                {
                    staged.push(Err(domain));
                } else {
                    return Err(abort_item(call, error));
                }
            }
        }
    }
    let mut created = Vec::with_capacity(staged.len());
    let mut writer_error: Option<DomainError> = None;
    let mut needs_reconfine = false;
    // Pass 2: commit each prepared item independently before treating any
    // generated ID as a valid intra-batch target.
    for row in staged {
        let item = match row {
            Ok(item) => item,
            Err(domain) => {
                created.push(Err(domain));
                continue;
            }
        };
        match Box::pin(commit_batch_draft(
            call,
            &mut placement,
            item,
            &mut writer_error,
            &mut needs_reconfine,
        ))
        .await
        {
            Ok(item) => {
                titles
                    .entry(lookup_key(&item.prepared.title))
                    .or_default()
                    .insert(item.prepared.note.clone());
                created.push(Ok(item));
            }
            Err(error) => {
                if !call.egress_overflowed()
                    && notarium_core::auth::PendingTaint::commits_on_error(&error)
                    && let PortError::Domain(domain) = error
                {
                    created.push(Err(domain));
                } else {
                    return Err(abort_item(call, error));
                }
            }
        }
    }
    let mut results = vec![None; created.len()];
    let mut ready_to_render = Vec::with_capacity(created.len());
    for (index, row) in created.into_iter().enumerate() {
        let mut draft = match row {
            Ok(draft) => draft,
            Err(error) => {
                let code = call.batch_domain_error_code(&error);
                results[index] = Some(json!({ "index": index, "ok": false, "error": code }));
                continue;
            }
        };
        let link_error = match resolve_batch_links(call, &placement, &draft, &titles).await {
            Ok(Some((committed, post_scope))) => {
                draft.committed = committed;
                draft.post_scope = post_scope;
                None
            }
            Ok(None) => None,
            Err(error) => {
                if !call.egress_overflowed()
                    && notarium_core::auth::PendingTaint::commits_on_error(&error)
                    && let PortError::Domain(ref domain) = error
                {
                    Some(call.batch_domain_error_code(domain))
                } else {
                    return Err(abort_item(call, error));
                }
            }
        };
        ready_to_render.push((index, draft, link_error));
    }
    let any_succeeded = !ready_to_render.is_empty();
    if any_succeeded {
        Box::pin(render_created_batch(
            call,
            &placement,
            ready_to_render,
            &mut results,
        ))
        .await?;
    }
    let results = results
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    if !any_succeeded {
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
        assert_eq!(
            super::super::finish_commit_receipt_error(label, true, rate_limited.clone()),
            rate_limited
        );
        assert!(matches!(
            post_commit_error(label, rate_limited),
            PortError::Unavailable(f)
                if f.effect() == CommitEffect::Unknown && f.retry() == RetryAdvice::RetrySameCommand
        ));
        let mismatch = invalid(ValidationReason::SourceMismatch);
        let failure = post_commit_error(label, mismatch.clone());
        assert_eq!(
            super::super::finish_commit_receipt_error(label, true, mismatch),
            failure
        );
        assert!(matches!(
            failure,
            PortError::Unavailable(f)
                if f.effect() == CommitEffect::Unknown && f.retry() == RetryAdvice::RetrySameCommand
        ));
    }
}
