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

pub(super) async fn check_cover_destination_with_witness(
    witness_call: &ToolCallContext<'_>,
    witness_scope: &SpaceContext,
    anchor: &FolderSnapshot,
    tail: &str,
    moving: Option<&NoteId>,
) -> Result<(), PortError> {
    if let Err(error) = check_cover_destination(anchor, tail, moving) {
        if matches!(error, PortError::Domain(DomainError::PathConflict { .. }))
            && let Some(origin) =
                corpus::record_folder_origin_info(witness_call, witness_scope, &anchor.reference)
                    .await?
            && origin.project != anchor.project
        {
            corpus::witness_folder_project_change(witness_call, witness_scope)?;
        }
        return Err(error);
    }
    Ok(())
}

async fn placement(
    call: &ToolCallContext<'_>,
    handle: &str,
    precheck: Option<CreatePrecheck<'_>>,
    pre_commit: &notarium_core::ports::BranchEgressScope,
) -> Result<CreatePlacement, PortError> {
    let mut observed_project: Option<ProjectRoute> = None;
    let mut observed_link_scopes = LinkTargetScopes::new();
    let project_slot = &mut observed_project;
    let link_scopes_slot = &mut observed_link_scopes;
    let journaled: Result<(ProjectRoute, bool), PortError> = call
        .journal_plan("create_project", || async {
            let mut project = observe_project(call, handle).await?;
            let read_scope = call.confined_space(project.scope.clone()).await?;
            read_scope.auth().authorize_direct_class_write_static(
                &project.scope.space_id,
                DocClass::UserDoc,
                false,
            )?;
            *project_slot = Some(project.clone());
            let write_scope = read_scope.clone().restrict_to_project(&project.reference)?;
            let suffix = if let Some(raw) = precheck.as_ref().and_then(|p| p.draft_path) {
                let cleaned = clean_path(raw)?;
                let (suffix, probed) =
                    corpus::resolve_create_project_path_suffix(call, &project, &cleaned).await?;
                project.space_metadata_probed |= probed;
                if let Some(obs) = project_slot.as_mut() {
                    obs.space_metadata_probed = project.space_metadata_probed;
                }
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
                corpus::ReadOnlyReconfinement::Immediate,
            )
            .await?;
            if anchor_drifted {
                project.space_metadata_probed = true;
                if let Some(obs) = project_slot.as_mut() {
                    obs.space_metadata_probed = true;
                }
            }
            if let Some(pre) = &precheck {
                if pre.folder_page {
                    check_cover_destination_with_witness(call, &read_scope, &anchor, &tail, None)
                        .await?;
                }
                if !pre.links.is_empty() {
                    let links_checkpoint = call.egress_checkpoint();
                    for link in pre.links {
                        organize::resolve_target(
                            call,
                            None,
                            &read_scope,
                            DocClass::UserDoc,
                            Some(&project.reference.folder_id),
                            link.to.as_deref(),
                            link.to_title.as_deref(),
                            Some(link_scopes_slot),
                        )
                        .await?;
                    }
                    // Clear precheck-only link witnesses on success so
                    // `prepare_links_journaled` emits each target witness once
                    // from live state without duplicating across a concurrent move.
                    call.rollback_egress(links_checkpoint);
                }
            }
            Ok(project)
        })
        .await;
    let (project, replayed) = match journaled {
        Ok(pair) => pair,
        Err(err) => {
            let required = observed_project.as_ref().map(|proj| {
                let req_proj = if proj.space_metadata_probed {
                    super::super::RequiredProjectScope::SpaceWide
                } else {
                    super::super::RequiredProjectScope::Project(&proj.reference.folder_id)
                };
                (&proj.scope, Some(DocClass::UserDoc), Some(req_proj))
            });
            return Err(call
                .settle_pre_commit_error_delta_checked(pre_commit.clone(), required, err, |live| {
                    link_targets_allowed(live, &observed_link_scopes)
                })
                .await);
        }
    };
    let required_project = if project.space_metadata_probed {
        super::super::RequiredProjectScope::SpaceWide
    } else {
        super::super::RequiredProjectScope::Project(&project.reference.folder_id)
    };
    let required_scope = (
        &project.scope,
        Some(DocClass::UserDoc),
        Some(required_project),
    );
    if replayed {
        let static_check: Result<(), PortError> = async {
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
            Ok(())
        }
        .await;
        if let Err(err) = static_check {
            let scope_check = if matches!(err, PortError::Domain(DomainError::SpaceReadOnly))
                && call.egress_delta_since(pre_commit).is_empty()
            {
                (&project.scope, None, None)
            } else {
                required_scope
            };
            return Err(call
                .settle_pre_commit_error_delta(pre_commit.clone(), Some(scope_check), err)
                .await);
        }
    }
    match project_placement(call, None, project.clone(), replayed).await {
        Ok(placed) => Ok(placed),
        Err(err) => Err(call
            .settle_pre_commit_error_delta(pre_commit.clone(), Some(required_scope), err)
            .await),
    }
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
            let ro_cp = witness_call.egress_checkpoint();
            let class_writable = write_scope
                .auth()
                .authorize_direct_class_write(&facts.space, DocClass::UserDoc, false)
                .is_ok();
            let witness_res = if is_trashed_replay {
                if class_writable {
                    corpus::witness_readonly_folder_or_trashed_ancestry(
                        witness_call,
                        &live_witness_scope,
                        &project.reference,
                        Some(&project.reference.folder_id),
                    )
                    .await
                } else {
                    Ok(())
                }
            } else {
                corpus::witness_folder_readonly_in_writable_space(
                    witness_call,
                    &live_witness_scope,
                    &write_scope,
                    &project.reference,
                    &facts,
                    Some(&project.reference.folder_id),
                )
                .await
            };
            if let Err(err) = witness_res {
                witness_call.rollback_egress(ro_cp);
                return Err(err);
            }
            if class_writable {
                corpus::reconfine_folder_readonly_witness(
                    witness_call,
                    &live_witness_scope,
                    &project.reference,
                    Some(&project.reference.folder_id),
                    Some(DocClass::UserDoc),
                    &ro_cp,
                )
                .await?;
            }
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
    mut resolved_scopes: Option<&mut LinkTargetScopes>,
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
            resolved_scopes.as_deref_mut(),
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

type LinkTargetScopes = BTreeSet<(Option<FolderId>, DocClass)>;
type LinkTargetNotes = BTreeMap<NoteId, BTreeSet<Option<FolderId>>>;

#[derive(Default)]
struct FailedCreateScope {
    space_metadata_probed: bool,
    link_target_scopes: LinkTargetScopes,
    trashed_replay_targets: BTreeSet<NoteId>,
}

struct FailedCreateItem {
    index: usize,
    space_metadata_probed: bool,
    link_target_scopes: LinkTargetScopes,
    trashed_replay_targets: BTreeSet<NoteId>,
    egress: notarium_core::ports::BranchEgressScope,
}

async fn trashed_target_snap_moved(
    call: &ToolCallContext<'_>,
    space_id: &notarium_core::ids::SpaceId,
    snap: &(
        notarium_core::model::HistoryScope,
        notarium_core::ids::SpaceSeq,
    ),
) -> Result<bool, PortError> {
    match super::super::session::readable_space(call, space_id).await {
        Ok(live) => Ok((live.history, live.last_seq) != *snap),
        Err(err) if corpus::hidden(&err) => Ok(true),
        Err(err) => Err(err),
    }
}

async fn live_valid_trashed_replay_metas(
    call: &ToolCallContext<'_>,
    expected_scope: &notarium_core::model::HistoryScope,
    ids: &BTreeSet<NoteId>,
) -> Result<BTreeMap<NoteId, notarium_core::classes::ClassifiedMetadata>, PortError> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let collapse_incarnation = |err: &PortError| {
        crate::mcp::is_history_incarnation_mismatch(err)
            && call.is_in_app()
            && !call.has_personal_source_mismatch()
    };
    if call.is_in_app() {
        call.invalidate_provider_selection(&expected_scope.space_id);
    }
    let scope = match call.confined_space(expected_scope.clone()).await {
        Ok(scope) => scope,
        Err(err) if collapse_incarnation(&err) || corpus::hidden(&err) => {
            return Ok(BTreeMap::new());
        }
        Err(err) => return Err(err),
    };
    let id_list: Vec<NoteId> = ids.iter().cloned().collect();
    let metas = match call
        .fetch_live_note_metadata_chunked(&scope, &id_list)
        .await
    {
        Ok(metas) => metas,
        Err(err) if collapse_incarnation(&err) || corpus::hidden(&err) => {
            return Ok(BTreeMap::new());
        }
        Err(err) => return Err(err),
    };
    let check_scope = if call.is_in_app() {
        match call.reconfine_post_write_keeping_caches(scope).await {
            Ok(reconfined) => reconfined,
            Err(err) if collapse_incarnation(&err) || corpus::hidden(&err) => {
                return Ok(BTreeMap::new());
            }
            Err(err) => return Err(err),
        }
    } else {
        scope
    };
    let mut valid = BTreeMap::new();
    for id in ids {
        let Some(live) = metas.get(id) else {
            continue;
        };
        if live.lifecycle() == Lifecycle::Purged
            || super::is_note_metadata_hidden(live, true)
            || live.listing(check_scope.auth()).is_err()
        {
            continue;
        }
        if call.is_in_app() {
            match corpus::admit_note_metadata_write(call, &check_scope, live).await {
                Ok(()) => {}
                Err(err) if collapse_incarnation(&err) || corpus::hidden(&err) => continue,
                Err(err) => return Err(err),
            }
        }
        valid.insert(id.clone(), live.clone());
    }
    Ok(valid)
}

fn has_user_doc_read_class(scope: &SpaceContext) -> bool {
    scope
        .auth()
        .spaces()
        .get(&scope.scope().space_id)
        .is_some_and(|grant| grant.read_classes.contains(&DocClass::UserDoc))
}

fn link_targets_allowed(scope: &SpaceContext, target_scopes: &LinkTargetScopes) -> bool {
    let space_id = &scope.scope().space_id;
    let Some(grant) = scope.auth().spaces().get(space_id) else {
        return false;
    };
    target_scopes.iter().all(|(project, class)| {
        grant.read_classes.contains(class)
            && match project {
                Some(project) => scope.auth().can_access_project(space_id, project),
                None => scope.auth().can_access_space_wide(space_id),
            }
    })
}

async fn confine_create_post_write(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    unpinned_scope: SpaceContext,
    space_metadata_probed: bool,
    link_target_scopes: &LinkTargetScopes,
) -> Result<(SpaceContext, SpaceContext), PortError> {
    if !call.is_in_app() {
        return Ok((unpinned_scope.clone(), unpinned_scope));
    }
    let wide = call
        .confine_post_write_scope(call.refresh_space(&unpinned_scope)?)
        .await
        .map_err(|err| call.collapse_hidden(err))?;
    if !has_user_doc_read_class(&wide) || !link_targets_allowed(&wide, link_target_scopes) {
        return Err(DomainError::ResourceNotFound.into());
    }
    if space_metadata_probed {
        corpus::witness_space_metadata(call, &wide).map_err(|err| call.collapse_hidden(err))?;
    }
    let pinned = wide
        .clone()
        .restrict_to_project(&placement.project.reference)
        .map_err(|err| call.collapse_hidden(err.into()))?;
    Ok((pinned, wide))
}

// A per-item key can outlive the request's project route. A new pin
// may hide the ancestors used in the original prefix comparison.
async fn witness_journaled_prefix(
    call: &ToolCallContext<'_>,
    project: &ProjectRoute,
    path: &str,
    previously_probed: bool,
) -> Result<bool, PortError> {
    if previously_probed {
        let scope = call.confined_space(project.scope.clone()).await?;
        corpus::witness_space_metadata(call, &scope)?;
        return Ok(true);
    }
    corpus::witness_create_prefix_probe(call, project, path).await
}

struct JournaledLinksPrepared {
    links: Vec<PreparedLink>,
    space_metadata_probed: bool,
    target_scopes: LinkTargetScopes,
    target_notes: LinkTargetNotes,
    trashed_replay_targets: BTreeSet<NoteId>,
}

async fn prepare_links_journaled(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    draft: &PreparedDraft,
    failed_scope: &mut FailedCreateScope,
    trashed_target_snap: &mut Option<(
        notarium_core::model::HistoryScope,
        notarium_core::ids::SpaceSeq,
    )>,
    reconfinement: corpus::ReadOnlyReconfinement,
) -> Result<JournaledLinksPrepared, PortError> {
    let source_project = Some(&placement.project.reference.folder_id);
    if !draft.draft.links.iter().any(|link| link.to.is_some()) {
        let scope = call.refresh_space(&placement.read_scope)?;
        let targets =
            resolve_draft_targets(call, None, &scope, source_project, draft, None).await?;
        let links = targets
            .into_iter()
            .zip(&draft.draft.links)
            .map(|((target, _, _), link)| PreparedLink {
                relation: link.relation.clone(),
                target,
            })
            .collect();
        return Ok(JournaledLinksPrepared {
            links,
            space_metadata_probed: false,
            target_scopes: BTreeSet::new(),
            target_notes: BTreeMap::new(),
            trashed_replay_targets: BTreeSet::new(),
        });
    }
    let mut closure_probed = false;
    let mut closure_scopes = LinkTargetScopes::new();
    let probed_slot = &mut closure_probed;
    let scopes_slot = &mut closure_scopes;
    let planned_res = call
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
                *probed_slot |= probed;
                let (_, _, anchor_drifted) = corpus::authorize_nearest_folder_write(
                    call,
                    &read_scope,
                    &write_scope,
                    Some(placement.project.reference.folder_id.clone()),
                    &suffix,
                    DocClass::UserDoc,
                    reconfinement,
                )
                .await?;
                *probed_slot |= anchor_drifted;
                let resolved = resolve_draft_targets(
                    call,
                    None,
                    &read_scope,
                    source_project,
                    draft,
                    Some(scopes_slot),
                )
                .await?;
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
        .await;
    failed_scope.space_metadata_probed |= closure_probed;
    failed_scope.link_target_scopes.extend(closure_scopes);
    let (planned, replayed) = planned_res?;
    let space_metadata_probed = if replayed {
        witness_journaled_prefix(
            call,
            &placement.project,
            &draft.raw_path,
            planned.space_metadata_probed,
        )
        .await?
    } else {
        planned.space_metadata_probed
    };
    failed_scope.space_metadata_probed |= space_metadata_probed;
    let mut pre_batch_snap: Option<(
        notarium_core::model::HistoryScope,
        notarium_core::ids::SpaceSeq,
    )> = None;
    let mut batch_metas = if replayed && !planned.targets.is_empty() {
        let unique_planned_ids: Vec<NoteId> = planned
            .targets
            .iter()
            .map(|(note, _, _)| note.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let scope = call.refresh_space(&placement.read_scope)?;
        // Snapshot the Space sequence locally BEFORE the initial batch read so
        // concurrent purges or drift of trashed replay targets are detected
        // without polluting `trashed_target_snap` when no targets are trashed.
        let live_space =
            super::super::session::readable_space(call, &scope.scope().space_id).await?;
        pre_batch_snap = Some((live_space.history, live_space.last_seq));
        match call
            .fetch_live_note_metadata_chunked(&scope, &unique_planned_ids)
            .await
        {
            Ok(metas) => metas,
            Err(err) => {
                failed_scope.link_target_scopes.extend(
                    planned
                        .targets
                        .iter()
                        .map(|(_, project, class)| (project.clone(), *class)),
                );
                return Err(err);
            }
        }
    } else {
        BTreeMap::new()
    };
    let mut stable = planned.targets.into_iter();
    let mut links = Vec::with_capacity(draft.draft.links.len());
    let mut link_target_scopes = BTreeSet::new();
    let mut link_target_notes = LinkTargetNotes::new();
    let mut created_meta_verified = false;
    let mut visited_ids = BTreeSet::new();
    let mut batch_refreshes: usize = 0;
    const MAX_REPLAY_BATCH_REFRESHES: usize = 8;
    let mut trashed_replay_targets: Vec<(
        NoteId,
        Option<FolderId>,
        notarium_core::classes::ClassifiedMetadata,
    )> = Vec::new();
    let mut loop_err: Option<PortError> = None;
    for (link_idx, link) in draft.draft.links.iter().enumerate() {
        let scope = call.refresh_space(&placement.read_scope)?;
        let resolved: Result<LinkTarget, PortError> = async {
            match (link.to.as_deref(), link.to_title.as_deref()) {
                (Some(raw), None) => {
                    let expected = NoteId::parse(raw)?;
                    let (note, planned_project, planned_class) = stable
                        .next()
                        .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
                    if note != expected {
                        return Err(invalid(ValidationReason::SourceMismatch));
                    }
                    link_target_notes
                        .entry(note.clone())
                        .or_default()
                        .insert(planned_project.clone());
                    link_target_scopes.insert((planned_project.clone(), planned_class));
                    if replayed {
                        let observed = match batch_metas.get(&note).cloned() {
                            Some(meta) if meta.lifecycle() == Lifecycle::Trashed => meta,
                            Some(meta) if meta.lifecycle() == Lifecycle::Active => {
                                match organize::resolve_target(
                                    call,
                                    None,
                                    &scope,
                                    DocClass::UserDoc,
                                    source_project,
                                    Some(raw),
                                    None,
                                    Some(&mut link_target_scopes),
                                )
                                .await
                                {
                                    Ok((target, live_project, live_class)) => {
                                        link_target_notes
                                            .entry(note.clone())
                                            .or_default()
                                            .insert(live_project.clone());
                                        if live_project != planned_project {
                                            corpus::witness_folder_project_change(call, &scope)?;
                                        }
                                        if let Some(live_class) = live_class {
                                            link_target_scopes.insert((live_project, live_class));
                                        }
                                        visited_ids.insert(note.clone());
                                        return Ok(target);
                                    }
                                    Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                                        if batch_refreshes >= MAX_REPLAY_BATCH_REFRESHES {
                                            return Err(DomainError::ResourceNotFound.into());
                                        }
                                        batch_refreshes += 1;
                                        let mut seen = BTreeSet::new();
                                        let mut ids_to_refresh: Vec<NoteId> = Vec::new();
                                        if seen.insert(note.clone()) {
                                            ids_to_refresh.push(note.clone());
                                        }
                                        for (trashed_id, _, _) in &trashed_replay_targets {
                                            if seen.insert(trashed_id.clone()) {
                                                ids_to_refresh.push(trashed_id.clone());
                                            }
                                        }
                                        for later in &draft.draft.links[link_idx + 1..] {
                                            if let Some(id) = later
                                                .to
                                                .as_deref()
                                                .and_then(|raw_id| NoteId::parse(raw_id).ok())
                                                && !visited_ids.contains(&id)
                                                && seen.insert(id.clone())
                                            {
                                                ids_to_refresh.push(id);
                                            }
                                        }
                                        let mut refreshed = call
                                            .fetch_live_note_metadata_chunked(
                                                &scope,
                                                &ids_to_refresh,
                                            )
                                            .await?;
                                        for id in &ids_to_refresh {
                                            if let Some(meta) = refreshed.remove(id) {
                                                batch_metas.insert(id.clone(), meta);
                                            } else {
                                                batch_metas.remove(id);
                                            }
                                        }
                                        batch_metas
                                            .get(&note)
                                            .cloned()
                                            .ok_or(DomainError::ResourceNotFound)?
                                    }
                                    Err(error) => return Err(error),
                                }
                            }
                            _ => {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                        };
                        if observed.lifecycle() != Lifecycle::Trashed
                            || super::is_note_metadata_hidden(&observed, true)
                        {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        observed.listing(scope.auth())?;
                        let observed_project = observed.current_project().map(|p| p.folder_id);
                        link_target_notes
                            .entry(note.clone())
                            .or_default()
                            .insert(observed_project.clone());
                        link_target_scopes.insert((observed_project, observed.current_class()));
                        corpus::admit_note_metadata_write(call, &scope, &observed).await?;
                        trashed_replay_targets.push((
                            note.clone(),
                            planned_project,
                            observed.clone(),
                        ));
                        visited_ids.insert(note.clone());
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
                                notarium_core::receipt::CausalBasis::Await(Default::default()),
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
                            super::authorize_metadata_note_write_with_witness(
                                call,
                                &write_scope,
                                &draft.note,
                                &created_meta,
                                reconfinement,
                            )
                            .await?;
                            created_meta_verified = true;
                        }
                        Ok(LinkTarget::Note(note))
                    } else {
                        Ok(LinkTarget::Note(note))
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
                        None,
                    )
                    .await?;
                    Ok(target)
                }
                _ => Err(invalid(ValidationReason::InvalidQuery)),
            }
        }
        .await;
        match resolved {
            Ok(target) => {
                links.push(PreparedLink {
                    relation: link.relation.clone(),
                    target,
                });
            }
            Err(err) => {
                loop_err = Some(err);
                break;
            }
        }
    }
    if loop_err.is_none() && stable.next().is_some() {
        loop_err = Some(invalid(ValidationReason::SourceMismatch));
    }
    let mut admitted_trashed_ids = BTreeSet::new();
    if !trashed_replay_targets.is_empty()
        && loop_err
            .as_ref()
            .is_none_or(notarium_core::auth::PendingTaint::commits_on_error)
    {
        if trashed_target_snap.is_none() {
            *trashed_target_snap = pre_batch_snap.clone();
        }
        let trashed_res: Result<(), PortError> = async {
            let mut scope = call.refresh_space(&placement.read_scope)?;
            // If the Space advanced since the pre-batch snapshot (e.g. a
            // previously admitted trashed target was purged, restored, or moved),
            // batch-revalidate all trashed replay targets under live reconfined
            // authorization for both InAppProvider and ExternalMcp.
            let live_space =
                super::super::session::readable_space(call, &scope.scope().space_id).await?;
            let changed_since_snap = pre_batch_snap
                .as_ref()
                .is_some_and(|(h, seq)| h != &live_space.history || live_space.last_seq > *seq);
            let mut reval_err: Option<PortError> = None;
            let mut trashed_to_witness: Vec<(
                Option<FolderId>,
                notarium_core::classes::ClassifiedMetadata,
            )> = Vec::new();
            if changed_since_snap {
                let unique_trashed_ids: Vec<NoteId> = trashed_replay_targets
                    .iter()
                    .map(|(note, _, _)| note.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let live_metas = call
                    .fetch_live_note_metadata_chunked(&scope, &unique_trashed_ids)
                    .await?;
                if call.is_in_app() {
                    scope = call.reconfine_post_write_keeping_caches(scope).await?;
                }
                for (note_id, planned_project, _) in &trashed_replay_targets {
                    let Some(live) = live_metas.get(note_id) else {
                        reval_err.get_or_insert_with(|| DomainError::ResourceNotFound.into());
                        continue;
                    };
                    if live.lifecycle() == Lifecycle::Purged
                        || super::is_note_metadata_hidden(live, true)
                        || live.listing(scope.auth()).is_err()
                    {
                        reval_err.get_or_insert_with(|| DomainError::ResourceNotFound.into());
                        continue;
                    }
                    let live_project = live.current_project().map(|p| p.folder_id);
                    link_target_notes
                        .entry(note_id.clone())
                        .or_default()
                        .insert(live_project.clone());
                    link_target_scopes.insert((live_project.clone(), live.current_class()));
                    if let Err(err) = corpus::admit_note_metadata_write(call, &scope, live).await {
                        if corpus::hidden(&err) {
                            reval_err.get_or_insert_with(|| DomainError::ResourceNotFound.into());
                            continue;
                        }
                        return Err(err);
                    }
                    // Retain every initially-trashed target admitted during
                    // revalidation (even if transiently restored to Active) so a
                    // subsequent purge before receipt settlement is never missed.
                    admitted_trashed_ids.insert(note_id.clone());
                    if live.lifecycle() == Lifecycle::Active {
                        if call.is_in_app() && !call.egress_overflowed() {
                            if let Err(err) = corpus::note_metadata(call, &scope, live).await {
                                if corpus::hidden(&err) {
                                    reval_err.get_or_insert_with(|| {
                                        DomainError::ResourceNotFound.into()
                                    });
                                    continue;
                                }
                                return Err(err);
                            }
                            if live_project != *planned_project {
                                corpus::witness_folder_project_change(call, &scope)?;
                            }
                        }
                    } else {
                        trashed_to_witness.push((planned_project.clone(), live.clone()));
                    }
                }
            } else {
                for (note_id, planned_project, observed) in &trashed_replay_targets {
                    admitted_trashed_ids.insert(note_id.clone());
                    trashed_to_witness.push((planned_project.clone(), observed.clone()));
                }
            }
            if call.is_in_app() && !call.egress_overflowed() && !trashed_to_witness.is_empty() {
                let mut preload_ids = BTreeSet::new();
                let preload_metas: Vec<_> = trashed_to_witness
                    .iter()
                    .filter(|(_, meta)| preload_ids.insert(meta.reference().note_id.clone()))
                    .map(|(_, meta)| meta.clone())
                    .collect();
                super::preload_hidden_note_containers(call, &scope, &preload_metas).await?;
                scope = call.reconfine_post_write_keeping_caches(scope).await?;
                for (planned_project, meta) in &trashed_to_witness {
                    let meta_project = meta.current_project().map(|p| p.folder_id);
                    let (container_project, next_scope) =
                        super::witness_hidden_note_container(call, &scope, meta, reconfinement)
                            .await?;
                    scope = next_scope;
                    if meta_project != *planned_project || container_project != *planned_project {
                        corpus::witness_folder_project_change(call, &scope)?;
                    }
                }
            }
            if let Some(err) = reval_err {
                return Err(err);
            }
            Ok(())
        }
        .await;
        if let Err(err) = trashed_res {
            failed_scope.link_target_scopes.extend(link_target_scopes);
            failed_scope
                .trashed_replay_targets
                .extend(admitted_trashed_ids);
            return Err(err);
        }
    }
    if let Some(err) = loop_err {
        failed_scope.link_target_scopes.extend(link_target_scopes);
        failed_scope
            .trashed_replay_targets
            .extend(admitted_trashed_ids);
        return Err(err);
    }
    Ok(JournaledLinksPrepared {
        links,
        space_metadata_probed,
        target_scopes: link_target_scopes,
        target_notes: link_target_notes,
        trashed_replay_targets: admitted_trashed_ids,
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct JournaledCreatePath {
    stripped_segments: u16,
    space_metadata_probed: bool,
    raw_path_digest: ContentDigest,
}

#[allow(clippy::too_many_arguments)]
async fn execute(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    prepared: PreparedDraft,
    links: Vec<PreparedLink>,
    links_probed: bool,
    link_target_notes: LinkTargetNotes,
    trashed_replay_targets: BTreeSet<NoteId>,
    trashed_target_snap: Option<&(
        notarium_core::model::HistoryScope,
        notarium_core::ids::SpaceSeq,
    )>,
    pre_write: &notarium_core::ports::BranchEgressScope,
    failed_scope: &mut FailedCreateScope,
    writer_error: Option<&mut Option<DomainError>>,
    mut needs_reconfine: Option<&mut bool>,
) -> Result<CreatedDraft, PortError> {
    let scope = call.refresh_space(&placement.write_scope)?;
    let project_id = placement.project.reference.folder_id.clone();
    let is_batch_item = writer_error.is_some();
    let reconfinement = if is_batch_item {
        corpus::ReadOnlyReconfinement::DeferredToBatchCut
    } else {
        corpus::ReadOnlyReconfinement::Immediate
    };
    let (suffix, suffix_replayed, path_probed) = if !prepared.raw_path.is_empty()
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
        let probed = if replayed {
            witness_journaled_prefix(
                call,
                &placement.project,
                &prepared.raw_path,
                planned.space_metadata_probed,
            )
            .await?
        } else {
            planned.space_metadata_probed
        };
        let suffix = super::strip_leading_segments(&prepared.raw_path, planned.stripped_segments)?;
        (suffix, replayed, probed)
    } else {
        let (suffix, probed) = corpus::resolve_create_project_path_suffix(
            call,
            &placement.project,
            &prepared.raw_path,
        )
        .await?;
        (suffix, false, probed)
    };
    let space_metadata_probed =
        placement.project.space_metadata_probed || links_probed || path_probed;
    failed_scope.space_metadata_probed = space_metadata_probed;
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
        reconfinement,
        Some(&mut failed_scope.link_target_scopes),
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
    let committed = if let Some(committed) = receipt {
        committed
    } else {
        let unpinned = call.refresh_space(&placement.read_scope)?;
        let required_project = if space_metadata_probed {
            super::super::RequiredProjectScope::SpaceWide
        } else {
            super::super::RequiredProjectScope::Project(&project_id)
        };
        let writer = if let Some(cached) = writer_error {
            if let Some(err) = cached.as_ref() {
                return Err(PortError::Domain(err.clone()));
            }
            if let Some(flag) = needs_reconfine.as_deref_mut() {
                *flag = true;
            }
            match call.corpus_writer(unpinned).await {
                Ok(writer) => {
                    if call.is_in_app() {
                        let space_id = &placement.project.scope.space_id;
                        let project_ok = match required_project {
                            super::super::RequiredProjectScope::Project(project) => {
                                writer.auth().can_access_project(space_id, project)
                            }
                            super::super::RequiredProjectScope::SpaceWide => {
                                writer.auth().can_access_space_wide(space_id)
                            }
                        };
                        let delta = call.egress_delta_since(pre_write);
                        if !has_user_doc_read_class(&writer)
                            || !project_ok
                            || !link_targets_allowed(&writer, &failed_scope.link_target_scopes)
                            || !crate::mcp::egress_allowed_under_scope(&writer, &delta)
                        {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    }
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
            let writer = call
                .settled_corpus_writer_checked(
                    unpinned,
                    pre_write.clone(),
                    Some(DocClass::UserDoc),
                    Some(required_project),
                    |live| link_targets_allowed(live, &failed_scope.link_target_scopes),
                )
                .await?;
            unpinned_post_scope = call.post_write_scope(&writer)?;
            writer
                .restrict_to_project(&placement.project.reference)
                .map_err(|err| {
                    let collapsed = call.collapse_hidden(err.into());
                    call.rollback_uncommitted_hidden(pre_write.clone(), &collapsed);
                    collapsed
                })?
        };
        match call.registry.engine.create_note_at(writer, write).await {
            Ok(committed) => committed,
            Err(error) => {
                if !call.is_in_app() {
                    return Err(error);
                }
                if corpus::provider_hidden(&error) {
                    if !call.has_real_commit() {
                        call.rollback_egress(pre_write.clone());
                    }
                    return Err(call.collapse_hidden(error));
                }
                if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
                    if !call.has_real_commit() {
                        call.rollback_egress(pre_write.clone());
                    }
                    return Err(error);
                }
                let executed_wide = unpinned_post_scope
                    .auth()
                    .can_access_space_wide(&unpinned_post_scope.scope().space_id);
                let witness_result: Result<bool, PortError> = Box::pin(async {
                    let confined = async || {
                        confine_create_post_write(
                            call,
                            placement,
                            unpinned_post_scope.clone(),
                            space_metadata_probed,
                            &failed_scope.link_target_scopes,
                        )
                        .await
                    };
                    match &error {
                        PortError::Domain(DomainError::RevisionConflict { .. })
                        | PortError::Domain(DomainError::AbilityWriteForbidden) => {
                            let (_, wide_scope) = confined().await?;
                            let live_project = corpus::record_note_origin_scope_by_id(
                                call,
                                &wide_scope,
                                &prepared.note,
                            )
                            .await
                            .map_err(|err| call.collapse_hidden(err))?
                            .and_then(|(project, _)| project);
                            if live_project.as_ref() != Some(&project_id) {
                                corpus::witness_folder_project_change(call, &wide_scope)
                                    .map_err(|err| call.collapse_hidden(err))?;
                            }
                        }
                        PortError::Domain(DomainError::SpaceReadOnly) => {
                            let (_, wide_scope) = confined().await?;
                            let observed = match super::metadata_snapshot(
                                call,
                                &wide_scope,
                                &prepared.note,
                                None,
                                CausalBasis::Await(Default::default()),
                            )
                            .await
                            {
                                Ok(observed) => Some(observed),
                                Err(err) if corpus::hidden(&err) => None,
                                Err(err) => return Err(err),
                            };
                            let (post_scope, wide_scope) = confined().await?;
                            let note_caused_readonly = match observed {
                                Some(observed) => {
                                    if super::can_write_note_class(&wide_scope, &observed.metadata)
                                    {
                                        super::witness_readonly_note(
                                            call,
                                            &wide_scope,
                                            &observed,
                                            reconfinement,
                                        )
                                        .await?;
                                    } else {
                                        corpus::admit_note_metadata_write(
                                            call,
                                            &wide_scope,
                                            &observed.metadata,
                                        )
                                        .await
                                        .map_err(|err| call.collapse_hidden(err))?;
                                    }
                                    if observed
                                        .metadata
                                        .current_project()
                                        .map(|p| p.folder_id)
                                        .as_ref()
                                        != Some(&project_id)
                                    {
                                        corpus::witness_folder_project_change(call, &wide_scope)
                                            .map_err(|err| call.collapse_hidden(err))?;
                                    }
                                    matches!(
                                        super::authorize_metadata_note_write(
                                            &wide_scope,
                                            &observed.metadata
                                        ),
                                        Err(PortError::Domain(DomainError::SpaceReadOnly))
                                    )
                                }
                                None => false,
                            };
                            if !note_caused_readonly {
                                corpus::witness_nearest_live_folder_readonly(
                                    call,
                                    &post_scope,
                                    &wide_scope,
                                    &project_id,
                                    &suffix,
                                    proof(),
                                    executed_wide,
                                )
                                .await?;
                            }
                        }
                        error
                            if matches!(
                                error,
                                PortError::Domain(DomainError::PathConflict { .. })
                            ) || crate::mcp::is_destination_validation_error(error) =>
                        {
                            let (_, origin_scope) = confined().await?;
                            let origin_wide = origin_scope
                                .auth()
                                .can_access_space_wide(&origin_scope.scope().space_id);
                            if let PortError::Domain(DomainError::PathConflict { target }) = error
                                && let Some(parent_id) = &target.parent
                            {
                                let parent_ref = FolderRef {
                                    space_id: target.space_id.clone(),
                                    folder_id: parent_id.clone(),
                                };
                                let parent_origin = corpus::record_folder_origin_info(
                                    call,
                                    &origin_scope,
                                    &parent_ref,
                                )
                                .await
                                .map_err(|err| call.collapse_hidden(err))?
                                .ok_or(DomainError::ResourceNotFound)?;
                                if parent_origin.project.as_ref() != Some(&project_id) {
                                    if origin_wide {
                                        corpus::witness_folder_project_change(call, &origin_scope)?;
                                    } else if executed_wide {
                                        return Err(DomainError::ResourceNotFound.into());
                                    }
                                }
                            }
                            let (anchor, tail) = corpus::resolve_nearest_live_folder(
                                call,
                                &origin_scope,
                                Some(project_id.clone()),
                                &suffix,
                            )
                            .await
                            .map_err(|err| call.collapse_hidden(err))?;
                            let origin = corpus::record_folder_origin_info(
                                call,
                                &origin_scope,
                                &anchor.reference,
                            )
                            .await?
                            .ok_or(DomainError::ResourceNotFound)?;
                            let drifted = origin.project.as_ref() != Some(&project_id)
                                || anchor.project.as_ref() != Some(&project_id);
                            if drifted {
                                if origin_wide {
                                    corpus::witness_folder_project_change(call, &origin_scope)?;
                                } else {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                            } else if !origin_wide && executed_wide && !tail.is_empty() {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                        }
                        _ if is_batch_item
                            && notarium_core::auth::PendingTaint::commits_on_error(&error) =>
                        {
                            let _ = confined().await?;
                        }
                        _ => {}
                    }
                    if !is_batch_item && notarium_core::auth::PendingTaint::commits_on_error(&error)
                    {
                        let (_, mut wide_scope) = confined().await?;
                        let pre_delta = call.egress_delta_since(pre_write);
                        if !crate::mcp::egress_allowed_under_scope(&wide_scope, &pre_delta) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        if !pre_delta.folders.is_empty() {
                            let fids: Vec<_> = pre_delta
                                .folders
                                .iter()
                                .map(|w| w.reference.folder_id.clone())
                                .collect::<BTreeSet<_>>()
                                .into_iter()
                                .collect();
                            let live_folders =
                                match call.fetch_live_folder_projects(&wide_scope, &fids).await {
                                    Ok(folders) => folders,
                                    Err(err) if corpus::hidden(&err) => {
                                        return Err(DomainError::ResourceNotFound.into());
                                    }
                                    Err(err) => return Err(err),
                                };
                            let (_, refreshed) = confined().await?;
                            wide_scope = refreshed;
                            if !has_user_doc_read_class(&wide_scope)
                                || !crate::mcp::egress_allowed_under_scope(&wide_scope, &pre_delta)
                                || !pre_delta.folders.iter().all(|w| {
                                    live_folders.get(&w.reference.folder_id) == Some(&w.project)
                                })
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                        }
                        let verified = Box::pin(verify_committed_create_targets(
                            call,
                            &wide_scope,
                            pre_write,
                            &link_target_notes,
                            &trashed_replay_targets,
                            trashed_target_snap,
                        ))
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                        wide_scope = verified.scope;
                        if verified.drifted {
                            corpus::witness_folder_project_change(call, &wide_scope)
                                .map_err(|err| call.collapse_hidden(err))?;
                        }
                        if verified.missing_or_hidden {
                            for missing in &verified.missing_ids {
                                failed_scope.trashed_replay_targets.remove(missing);
                            }
                            failed_scope.link_target_scopes = verified.surviving_target_scopes;
                        }
                        if !has_user_doc_read_class(&wide_scope)
                            || !link_targets_allowed(&wide_scope, &failed_scope.link_target_scopes)
                            || (space_metadata_probed
                                && !wide_scope
                                    .auth()
                                    .can_access_space_wide(&wide_scope.scope().space_id))
                            || !wide_scope
                                .auth()
                                .can_access_project(&wide_scope.scope().space_id, &project_id)
                            || !crate::mcp::egress_allowed_under_scope(
                                &wide_scope,
                                &call.egress_delta_since(pre_write),
                            )
                        {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        return Ok(verified.missing_or_hidden);
                    }
                    Ok(false)
                })
                .await;
                match witness_result {
                    Ok(true) => return Err(DomainError::ResourceNotFound.into()),
                    Ok(false) => return Err(error),
                    Err(err) => {
                        if !call.has_real_commit() {
                            call.rollback_egress(pre_write.clone());
                        }
                        return Err(call.collapse_hidden(err));
                    }
                }
            }
        }
    };
    const LABEL: &str = "notarium.mcp.create-notes-batch.v1";
    call.mark_write_outcome(committed.replayed);
    super::check_note_receipt(
        LABEL,
        placement.write_scope.scope(),
        &prepared.note,
        committed.receipt.scope(),
        &committed.value.note,
    )?;
    if committed.replayed && !checked_before {
        let receipt_error = |error| {
            let mapped = super::finish_commit_receipt_error(
                LABEL,
                !call.has_real_commit(),
                call.collapse_hidden(error),
            );
            if !call.has_real_commit() {
                call.rollback_egress(pre_write.clone());
            }
            mapped
        };
        let replay_write_error = |error: PortError| {
            let collapsed = if call.is_in_app() && corpus::provider_hidden(&error) {
                DomainError::ResourceNotFound.into()
            } else {
                error
            };
            let mapped =
                super::finish_commit_receipt_error(LABEL, !call.has_real_commit(), collapsed);
            if !call.has_real_commit()
                && (corpus::provider_hidden(&mapped)
                    || !notarium_core::auth::PendingTaint::commits_on_error(&mapped))
            {
                call.rollback_egress(pre_write.clone());
            }
            mapped
        };
        let (replay_scope, wide) = confine_create_post_write(
            call,
            placement,
            unpinned_post_scope,
            space_metadata_probed,
            &failed_scope.link_target_scopes,
        )
        .await
        .map_err(receipt_error)?;
        unpinned_post_scope = wide;
        super::verify_note_replay_write(
            call,
            &replay_scope,
            &prepared.note,
            false,
            CausalBasis::Exact(ReceiptSet::new([committed.receipt.clone()])?),
            reconfinement,
            Some(&mut failed_scope.link_target_scopes),
        )
        .await
        .map_err(replay_write_error)?;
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
        link_target_scopes: std::mem::take(&mut failed_scope.link_target_scopes),
        link_target_notes,
        trashed_replay_targets,
        committed,
        parent,
        post_scope: unpinned_post_scope,
        space_metadata_probed,
    })
}

struct VerifiedCreateTargets {
    drifted: bool,
    any_checked: bool,
    missing_or_hidden: bool,
    surviving_target_scopes: LinkTargetScopes,
    missing_ids: BTreeSet<NoteId>,
    scope: SpaceContext,
}

async fn verify_committed_create_targets(
    call: &ToolCallContext<'_>,
    live_read: &SpaceContext,
    pre_commit: &notarium_core::ports::BranchEgressScope,
    target_notes: &LinkTargetNotes,
    trashed_replay_targets: &BTreeSet<NoteId>,
    trashed_target_snap: Option<&(
        notarium_core::model::HistoryScope,
        notarium_core::ids::SpaceSeq,
    )>,
) -> Result<VerifiedCreateTargets, PortError> {
    if !call.is_in_app() {
        let mut missing_ids = BTreeSet::new();
        let mut any_checked = false;
        if !trashed_replay_targets.is_empty()
            && let Some(snap) = trashed_target_snap
            && trashed_target_snap_moved(call, &live_read.scope().space_id, snap).await?
        {
            any_checked = true;
            let valid =
                live_valid_trashed_replay_metas(call, live_read.scope(), trashed_replay_targets)
                    .await?;
            for id in trashed_replay_targets {
                if !valid.contains_key(id) {
                    missing_ids.insert(id.clone());
                }
            }
        }
        return Ok(VerifiedCreateTargets {
            drifted: false,
            any_checked,
            missing_or_hidden: !missing_ids.is_empty(),
            surviving_target_scopes: LinkTargetScopes::new(),
            missing_ids,
            scope: live_read.clone(),
        });
    }
    if target_notes.is_empty() && trashed_replay_targets.is_empty() {
        return Ok(VerifiedCreateTargets {
            drifted: false,
            any_checked: false,
            missing_or_hidden: false,
            surviving_target_scopes: LinkTargetScopes::new(),
            missing_ids: BTreeSet::new(),
            scope: live_read.clone(),
        });
    }
    // Use an unpinned Space-read scope when Space-wide consent is active so a
    // target that drifted to another project since planning is found and
    // witnessed with `witness_folder_project_change` rather than disappearing.
    let mut query_scope = live_read.clone();
    let pre_delta = call.egress_delta_since(pre_commit);
    if !crate::mcp::egress_allowed_under_scope(&query_scope, &pre_delta) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let pre_note_ids: BTreeSet<&NoteId> = pre_delta
        .notes
        .iter()
        .map(|w| &w.reference.note_id)
        .collect();
    let mut target_id_set: BTreeSet<NoteId> = target_notes
        .keys()
        .filter(|id| pre_note_ids.contains(id))
        .cloned()
        .collect();
    if !trashed_replay_targets.is_empty() {
        let should_recheck_trashed = match trashed_target_snap {
            Some(snap) => {
                trashed_target_snap_moved(call, &query_scope.scope().space_id, snap).await?
            }
            None => true,
        };
        if should_recheck_trashed {
            target_id_set.extend(trashed_replay_targets.iter().cloned());
        }
    }
    let target_ids: Vec<NoteId> = target_id_set.into_iter().collect();
    if target_ids.is_empty() {
        return Ok(VerifiedCreateTargets {
            drifted: false,
            any_checked: false,
            missing_or_hidden: false,
            surviving_target_scopes: LinkTargetScopes::new(),
            missing_ids: BTreeSet::new(),
            scope: query_scope,
        });
    }
    let strip_set: BTreeSet<NoteId> = target_ids.iter().cloned().collect();
    let mut metas = match call
        .fetch_live_note_metadata_chunked(&query_scope, &target_ids)
        .await
    {
        Ok(metas) => metas,
        Err(err) if corpus::hidden(&err) => return Err(DomainError::ResourceNotFound.into()),
        Err(err) => return Err(err),
    };
    call.strip_egress_notes_since(pre_commit, &strip_set);
    query_scope = call.confine_post_write_scope(query_scope).await?;
    if !has_user_doc_read_class(&query_scope)
        || !crate::mcp::egress_allowed_under_scope(
            &query_scope,
            &call.egress_delta_since(pre_commit),
        )
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let mut hidden_targets = Vec::new();
    let mut drifted = false;
    let mut surviving_target_scopes = LinkTargetScopes::new();
    let mut missing_ids = BTreeSet::new();
    for target_id in target_ids {
        let Some(current) = metas.remove(&target_id) else {
            missing_ids.insert(target_id);
            continue;
        };
        if super::is_note_metadata_hidden(&current, true) {
            missing_ids.insert(target_id);
            continue;
        }
        let planned_projects = target_notes.get(&target_id);
        match corpus::note_metadata(call, &query_scope, &current).await {
            Ok(()) => {
                let live_project = current.current_project().map(|p| p.folder_id);
                surviving_target_scopes.insert((live_project.clone(), current.current_class()));
                if planned_projects
                    .is_some_and(|planned| planned.iter().any(|p| p != &live_project))
                {
                    drifted = true;
                }
            }
            Err(err) if corpus::hidden(&err) => {
                let is_trashed = current.lifecycle() == Lifecycle::Trashed
                    || current.current_lifecycle() == Lifecycle::Trashed;
                if is_trashed && current.can_view(query_scope.auth()).is_ok() {
                    match corpus::admit_note_metadata_write(call, &query_scope, &current).await {
                        Ok(()) => {
                            hidden_targets.push((target_id, current));
                        }
                        Err(admit_err) if corpus::hidden(&admit_err) => {
                            missing_ids.insert(target_id);
                        }
                        Err(admit_err) => return Err(admit_err),
                    }
                } else {
                    missing_ids.insert(target_id);
                }
            }
            Err(err) => return Err(err),
        }
    }
    if !hidden_targets.is_empty() {
        let metas: Vec<_> = hidden_targets.iter().map(|(_, m)| m.clone()).collect();
        super::preload_hidden_note_containers(call, &query_scope, &metas).await?;
        query_scope = call
            .reconfine_post_write_keeping_caches(query_scope)
            .await?;
        if !has_user_doc_read_class(&query_scope) {
            return Err(DomainError::ResourceNotFound.into());
        }
        for (target_id, current) in hidden_targets {
            let meta_project = current.current_project().map(|p| p.folder_id);
            let (live_project, next_scope) = match super::witness_hidden_note_container(
                call,
                &query_scope,
                &current,
                corpus::ReadOnlyReconfinement::Immediate,
            )
            .await
            {
                Ok(pair) => pair,
                Err(err) if corpus::hidden(&err) => {
                    missing_ids.insert(target_id);
                    continue;
                }
                Err(err) => return Err(err),
            };
            query_scope = next_scope;
            surviving_target_scopes.insert((live_project.clone(), current.current_class()));
            if target_notes.get(&target_id).is_some_and(|planned| {
                planned
                    .iter()
                    .any(|p| p != &live_project || p != &meta_project)
            }) {
                drifted = true;
            }
        }
    }
    if !has_user_doc_read_class(&query_scope)
        || !crate::mcp::egress_allowed_under_scope(
            &query_scope,
            &call.egress_delta_since(pre_commit),
        )
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(VerifiedCreateTargets {
        drifted,
        any_checked: true,
        missing_or_hidden: !missing_ids.is_empty(),
        surviving_target_scopes,
        missing_ids,
        scope: query_scope,
    })
}

#[allow(clippy::too_many_arguments)]
async fn settle_missing_committed_targets(
    call: &ToolCallContext<'_>,
    label: &'static str,
    placement: &CreatePlacement,
    pre_commit: &notarium_core::ports::BranchEgressScope,
    space_metadata_probed: bool,
    verified: VerifiedCreateTargets,
    receipt_error: &impl Fn(PortError) -> PortError,
) -> PortError {
    if call.is_in_app() {
        let wide_scope = verified.scope;
        if verified.drifted
            && let Err(err) = corpus::witness_folder_project_change(call, &wide_scope)
        {
            return receipt_error(err);
        }
        let space_id = &placement.project.scope.space_id;
        let project_id = &placement.project.reference.folder_id;
        let delta = call.egress_delta_since(pre_commit);
        let local_allowed = has_user_doc_read_class(&wide_scope)
            && link_targets_allowed(&wide_scope, &verified.surviving_target_scopes)
            && (!space_metadata_probed || wide_scope.auth().can_access_space_wide(space_id))
            && wide_scope.auth().can_access_project(space_id, project_id)
            && crate::mcp::egress_allowed_under_scope(&wide_scope, &delta);
        let allowed = if local_allowed && !delta.is_empty() {
            let base_required = (
                &placement.project.scope,
                Some(DocClass::UserDoc),
                Some(crate::mcp::RequiredProjectScope::Project(project_id)),
            );
            match Box::pin(call.egress_delta_live_allowed_with(
                &delta,
                Some(base_required),
                |scope| {
                    (!space_metadata_probed || scope.auth().can_access_space_wide(space_id))
                        && link_targets_allowed(scope, &verified.surviving_target_scopes)
                },
            ))
            .await
            {
                Ok(ok) => ok,
                Err(err) => return receipt_error(err),
            }
        } else {
            local_allowed
        };
        if allowed {
            return super::finish_commit_receipt_error(
                label,
                !call.has_real_commit(),
                DomainError::ResourceNotFound.into(),
            );
        }
    }
    receipt_error(DomainError::ResourceNotFound.into())
}

async fn result(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    draft: &CreatedDraft,
    trashed_target_snap: Option<(
        notarium_core::model::HistoryScope,
        notarium_core::ids::SpaceSeq,
    )>,
    pre_commit: notarium_core::ports::BranchEgressScope,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.note-receipt.v1";
    let receipt_error = |error| {
        let mapped = super::finish_commit_receipt_error(
            LABEL,
            !call.has_real_commit(),
            call.collapse_hidden(error),
        );
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit.clone());
        }
        mapped
    };
    let prepared = &draft.prepared;
    let note = &prepared.note;
    let project_id = &placement.project.reference.folder_id;
    let (confined, live_read) = confine_create_post_write(
        call,
        placement,
        draft.post_scope.clone(),
        draft.space_metadata_probed,
        &draft.link_target_scopes,
    )
    .await
    .map_err(receipt_error)?;
    let verified = Box::pin(verify_committed_create_targets(
        call,
        &live_read,
        &pre_commit,
        &draft.link_target_notes,
        &draft.trashed_replay_targets,
        trashed_target_snap.as_ref(),
    ))
    .await
    .map_err(receipt_error)?;
    if verified.missing_or_hidden {
        return Err(settle_missing_committed_targets(
            call,
            LABEL,
            placement,
            &pre_commit,
            draft.space_metadata_probed,
            verified,
            &receipt_error,
        )
        .await);
    }
    let targets_drifted = verified.drifted;
    let any_targets_checked = verified.any_checked;
    let freshest_wide = verified.scope;
    let confined = if call.is_in_app() {
        freshest_wide
            .clone()
            .restrict_to_project(&placement.project.reference)
            .map_err(|err| receipt_error(err.into()))?
    } else {
        confined
    };
    let (mut result, meta_project, container_project, fresh_scope) =
        super::read_confined_note_receipt(
            call,
            &confined,
            Some(&freshest_wide),
            note,
            &draft.committed,
            "created",
        )
        .await
        .map_err(receipt_error)?;
    if call.is_in_app() {
        let wide_scope = if fresh_scope
            .auth()
            .can_access_space_wide(&fresh_scope.scope().space_id)
        {
            fresh_scope
        } else {
            // `read_confined_note_receipt` already refreshed `selection_cache`
            // post-read; confine the unpinned `freshest_wide` against that cut.
            call.confine_scope(call.refresh_space(&freshest_wide).map_err(receipt_error)?)
                .await
                .map_err(receipt_error)?
        };
        if !has_user_doc_read_class(&wide_scope)
            || !link_targets_allowed(&wide_scope, &draft.link_target_scopes)
            || (draft.space_metadata_probed
                && !wide_scope
                    .auth()
                    .can_access_space_wide(&wide_scope.scope().space_id))
            || !wide_scope
                .auth()
                .can_access_project(&wide_scope.scope().space_id, project_id)
        {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        if meta_project.as_ref() != Some(project_id)
            || container_project.as_ref() != Some(project_id)
            || targets_drifted
        {
            corpus::witness_folder_project_change(call, &wide_scope).map_err(receipt_error)?;
        }
        let delta = call.egress_delta_since(&pre_commit);
        if !crate::mcp::egress_allowed_under_scope(&wide_scope, &delta) {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        let need_fresh_cut = if let Some(pre_snap) = &trashed_target_snap {
            let moved =
                trashed_target_snap_moved(call, &placement.project.scope.space_id, pre_snap)
                    .await
                    .map_err(receipt_error)?;
            any_targets_checked || moved
        } else {
            any_targets_checked
        };
        if need_fresh_cut && (!delta.is_empty() || !draft.trashed_replay_targets.is_empty()) {
            let space_id = &placement.project.scope.space_id;
            let base_required = (
                &placement.project.scope,
                Some(DocClass::UserDoc),
                Some(crate::mcp::RequiredProjectScope::Project(project_id)),
            );
            let mut known_scopes = Vec::with_capacity(1 + draft.trashed_replay_targets.len());
            known_scopes.push(crate::mcp::RejectedKnownScope::Boundary {
                history: base_required.0,
                class: base_required.1,
                project: base_required.2,
            });
            for note_id in &draft.trashed_replay_targets {
                known_scopes.push(crate::mcp::RejectedKnownScope::TrashedNote {
                    history: &placement.project.scope,
                    note_id,
                });
            }
            let deltas: Vec<&notarium_core::ports::BranchEgressScope> = if delta.is_empty() {
                Vec::new()
            } else {
                vec![&delta]
            };
            let cut = Box::pin(call.verify_egress_batch_fresh(&deltas, &[], &known_scopes))
                .await
                .map_err(receipt_error)?;
            let allowed = cut.delta_allowed_with(call, &delta, Some(base_required), |scope| {
                (!draft.space_metadata_probed || scope.auth().can_access_space_wide(space_id))
                    && link_targets_allowed(scope, &draft.link_target_scopes)
            }) && draft
                .trashed_replay_targets
                .iter()
                .all(|id| cut.space_trashed_note_allowed(&placement.project.scope, id));
            if !allowed {
                return Err(receipt_error(DomainError::ResourceNotFound.into()));
            }
        }
    } else if !draft.trashed_replay_targets.is_empty()
        && let Some(pre_snap) = &trashed_target_snap
        && trashed_target_snap_moved(call, &placement.project.scope.space_id, pre_snap)
            .await
            .map_err(receipt_error)?
    {
        let valid = live_valid_trashed_replay_metas(
            call,
            &placement.project.scope,
            &draft.trashed_replay_targets,
        )
        .await
        .map_err(receipt_error)?;
        if valid.len() != draft.trashed_replay_targets.len() {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
    }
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
    let pre_commit = call.egress_checkpoint();
    let mut placement_scope: Option<(notarium_core::model::HistoryScope, FolderId)> = None;
    let mut failed_scope = FailedCreateScope::default();
    let mut trashed_target_snap = None;
    let prepared_commit: Result<_, PortError> = async {
        let placement = placement(
            call,
            &input.project,
            Some(CreatePrecheck {
                draft_path: input.draft.path.as_deref(),
                folder_page: input.folder_page,
                links: &input.draft.links,
            }),
            &pre_commit,
        )
        .await?;
        placement_scope = Some((
            placement.project.scope.clone(),
            placement.project.reference.folder_id.clone(),
        ));
        failed_scope.space_metadata_probed = placement.project.space_metadata_probed;
        let prepared =
            PreparedDraft::new(call, &placement, input.draft, input.folder_page, 0, None)?;
        let JournaledLinksPrepared {
            links,
            space_metadata_probed: probed,
            target_scopes: link_target_scopes,
            target_notes: link_target_notes,
            trashed_replay_targets,
        } = prepare_links_journaled(
            call,
            &placement,
            &prepared,
            &mut failed_scope,
            &mut trashed_target_snap,
            corpus::ReadOnlyReconfinement::Immediate,
        )
        .await?;
        failed_scope.space_metadata_probed |= probed;
        failed_scope.link_target_scopes.extend(link_target_scopes);
        failed_scope
            .trashed_replay_targets
            .extend(trashed_replay_targets.iter().cloned());
        let draft = execute(
            call,
            &placement,
            prepared,
            links,
            probed,
            link_target_notes,
            trashed_replay_targets,
            trashed_target_snap.as_ref(),
            &pre_commit,
            &mut failed_scope,
            None,
            None,
        )
        .await?;
        Ok((placement, draft))
    }
    .await;
    let (placement, draft) = match prepared_commit {
        Ok(ok) => ok,
        Err(error) => {
            const LABEL: &str = "notarium.mcp.note-receipt.v1";
            let finish_err = |err: PortError| {
                if call.has_committed() {
                    let err = if call.has_real_commit() {
                        call.collapse_hidden(err)
                    } else {
                        err
                    };
                    super::finish_commit_receipt_error(LABEL, !call.has_real_commit(), err)
                } else {
                    err
                }
            };
            if !call.has_real_commit() {
                if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
                    call.rollback_egress(pre_commit);
                    return Err(finish_err(error));
                }
                if call.egress_overflowed() {
                    call.rollback_egress(pre_commit);
                    return Err(finish_err(error));
                }
                if let Some((scope, project_id)) = placement_scope.as_ref() {
                    let trashed_moved = if !failed_scope.trashed_replay_targets.is_empty()
                        && let Some(pre_snap) = trashed_target_snap.as_ref()
                    {
                        match trashed_target_snap_moved(call, &scope.space_id, pre_snap).await {
                            Ok(moved) => moved,
                            Err(err) => {
                                call.rollback_egress(pre_commit);
                                return Err(finish_err(call.collapse_hidden(err)));
                            }
                        }
                    } else {
                        false
                    };
                    if call.is_in_app() {
                        let delta = call.egress_delta_since(&pre_commit);
                        let hidden_error = corpus::provider_hidden(&error);
                        if !delta.is_empty() || !hidden_error || trashed_moved {
                            let req_proj = if failed_scope.space_metadata_probed {
                                crate::mcp::RequiredProjectScope::SpaceWide
                            } else {
                                crate::mcp::RequiredProjectScope::Project(project_id)
                            };
                            let base_required = (scope, Some(DocClass::UserDoc), Some(req_proj));
                            let mut known_scopes =
                                Vec::with_capacity(1 + failed_scope.trashed_replay_targets.len());
                            known_scopes.push(crate::mcp::RejectedKnownScope::Boundary {
                                history: base_required.0,
                                class: base_required.1,
                                project: base_required.2,
                            });
                            for note_id in &failed_scope.trashed_replay_targets {
                                known_scopes.push(crate::mcp::RejectedKnownScope::TrashedNote {
                                    history: scope,
                                    note_id,
                                });
                            }
                            let deltas: Vec<&notarium_core::ports::BranchEgressScope> =
                                if delta.is_empty() {
                                    Vec::new()
                                } else {
                                    vec![&delta]
                                };
                            match Box::pin(call.verify_egress_batch_fresh(
                                &deltas,
                                &[],
                                &known_scopes,
                            ))
                            .await
                            {
                                Ok(cut) => {
                                    let allowed = cut.delta_allowed_with(
                                        call,
                                        &delta,
                                        Some(base_required),
                                        |live| {
                                            link_targets_allowed(
                                                live,
                                                &failed_scope.link_target_scopes,
                                            )
                                        },
                                    ) && failed_scope
                                        .trashed_replay_targets
                                        .iter()
                                        .all(|id| cut.space_trashed_note_allowed(scope, id));
                                    if !allowed {
                                        call.rollback_egress(pre_commit);
                                        return Err(finish_err(
                                            DomainError::ResourceNotFound.into(),
                                        ));
                                    }
                                }
                                Err(check_err) => {
                                    call.rollback_egress(pre_commit);
                                    return Err(finish_err(call.collapse_hidden(check_err)));
                                }
                            }
                        }
                        let settled = if hidden_error {
                            call.collapse_hidden(error)
                        } else {
                            error
                        };
                        return Err(finish_err(settled));
                    }
                    if trashed_moved {
                        let valid = match live_valid_trashed_replay_metas(
                            call,
                            scope,
                            &failed_scope.trashed_replay_targets,
                        )
                        .await
                        {
                            Ok(valid) => valid,
                            Err(err) => {
                                call.rollback_egress(pre_commit);
                                return Err(finish_err(err));
                            }
                        };
                        if valid.len() != failed_scope.trashed_replay_targets.len() {
                            call.rollback_egress(pre_commit);
                            return Err(finish_err(DomainError::ResourceNotFound.into()));
                        }
                    }
                }
            }
            return Err(finish_err(error));
        }
    };
    Box::pin(result(
        call,
        &placement,
        &draft,
        trashed_target_snap,
        pre_commit,
    ))
    .await
}

struct CreatedDraft {
    prepared: PreparedDraft,
    links: Vec<PreparedLink>,
    link_target_scopes: LinkTargetScopes,
    link_target_notes: LinkTargetNotes,
    trashed_replay_targets: BTreeSet<NoteId>,
    committed: Committed<NoteRevision>,
    parent: FolderId,
    post_scope: SpaceContext,
    space_metadata_probed: bool,
}

#[allow(clippy::too_many_arguments)]
async fn create_draft(
    call: &ToolCallContext<'_>,
    placement: &mut CreatePlacement,
    index: u16,
    raw: Value,
    pre_write: &notarium_core::ports::BranchEgressScope,
    failed_scope: &mut FailedCreateScope,
    trashed_target_snap: &mut Option<(
        notarium_core::model::HistoryScope,
        notarium_core::ids::SpaceSeq,
    )>,
    writer_error: &mut Option<DomainError>,
    needs_reconfine: &mut bool,
) -> Result<CreatedDraft, PortError> {
    let bytes = serde_json::to_vec(&raw).map_err(|_| invalid(ValidationReason::InvalidQuery))?;
    let hash = derive_digest("notarium.mcp.create-note-item-arguments.v1", &[&bytes]);
    let draft = decode(raw)?;
    let prepared = PreparedDraft::new(call, placement, draft, false, index, Some(hash))?;
    if let Some(err) = writer_error.as_ref() {
        return Err(PortError::Domain(err.clone()));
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
            return Err(err);
        }
    }
    failed_scope.space_metadata_probed = placement.project.space_metadata_probed;
    let JournaledLinksPrepared {
        links,
        space_metadata_probed: probed,
        target_scopes: link_target_scopes,
        target_notes: link_target_notes,
        trashed_replay_targets,
    } = prepare_links_journaled(
        call,
        placement,
        &prepared,
        failed_scope,
        trashed_target_snap,
        corpus::ReadOnlyReconfinement::DeferredToBatchCut,
    )
    .await?;
    failed_scope.space_metadata_probed |= probed;
    failed_scope.link_target_scopes.extend(link_target_scopes);
    failed_scope
        .trashed_replay_targets
        .extend(trashed_replay_targets.iter().cloned());
    let link_targets_key =
        ToolCallContext::journal_key(&prepared.command.key, "create_link_targets");
    let path_suffix_key = ToolCallContext::journal_key(&prepared.command.key, "create_path_suffix");
    let result = execute(
        call,
        placement,
        prepared,
        links,
        probed,
        link_target_notes,
        trashed_replay_targets,
        trashed_target_snap.as_ref(),
        pre_write,
        failed_scope,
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

#[allow(clippy::too_many_arguments)]
async fn render_created_batch(
    call: &ToolCallContext<'_>,
    placement: &CreatePlacement,
    items: Vec<(usize, CreatedDraft, Option<&'static str>)>,
    any_space_probe: bool,
    all_target_scopes: &LinkTargetScopes,
    batch_trashed_target_snap: Option<&(
        notarium_core::model::HistoryScope,
        notarium_core::ids::SpaceSeq,
    )>,
    results: &mut [Option<Value>],
    pre_commit: &notarium_core::ports::BranchEgressScope,
) -> Result<bool, PortError> {
    const LABEL: &str = "notarium.mcp.create-notes-batch.v1";
    if items.is_empty() {
        return Ok(false);
    }
    let receipt_error = |error| {
        let mapped = super::finish_commit_receipt_error(
            LABEL,
            !call.has_real_commit(),
            call.collapse_hidden(error),
        );
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit.clone());
        }
        mapped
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
        let mut all_trashed_replay = BTreeSet::new();
        for (_, draft, _) in &items {
            all_trashed_replay.extend(draft.trashed_replay_targets.iter().cloned());
        }
        if !all_trashed_replay.is_empty() {
            let live_read = items
                .last()
                .map(|(_, draft, _)| draft.post_scope.clone())
                .unwrap_or_else(|| placement.read_scope.clone());
            let verified = verify_committed_create_targets(
                call,
                &live_read,
                pre_commit,
                &LinkTargetNotes::new(),
                &all_trashed_replay,
                batch_trashed_target_snap,
            )
            .await
            .map_err(receipt_error)?;
            if verified.missing_or_hidden {
                return Err(receipt_error(DomainError::ResourceNotFound.into()));
            }
        }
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
        return Ok(false);
    }
    Box::pin(async {
        let expected_project = &placement.project.reference.folder_id;
        let mut all_target_notes = LinkTargetNotes::new();
        let mut all_trashed_replay = BTreeSet::new();
        for (_, draft, _) in &items {
            for (note, projects) in &draft.link_target_notes {
                all_target_notes
                    .entry(note.clone())
                    .or_default()
                    .extend(projects.iter().cloned());
            }
            all_trashed_replay.extend(draft.trashed_replay_targets.iter().cloned());
        }
        let batch_unpinned = items
            .last()
            .map(|(_, draft, _)| draft.post_scope.clone())
            .unwrap_or_else(|| placement.read_scope.clone());
        let all_post_scopes_allowed = items.iter().all(|(_, draft, _)| {
            has_user_doc_read_class(&draft.post_scope)
                && draft
                    .post_scope
                    .auth()
                    .can_access_project(&draft.post_scope.scope().space_id, expected_project)
                && (!draft.space_metadata_probed
                    || draft
                        .post_scope
                        .auth()
                        .can_access_space_wide(&draft.post_scope.scope().space_id))
                && link_targets_allowed(&draft.post_scope, &draft.link_target_scopes)
        });
        if !all_post_scopes_allowed {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        let pre_render_space =
            super::super::session::readable_space(call, &placement.project.scope.space_id)
                .await
                .map_err(receipt_error)?;
        let pre_render_snap = (pre_render_space.history, pre_render_space.last_seq);
        let (_, live_read) = confine_create_post_write(
            call,
            placement,
            batch_unpinned,
            any_space_probe,
            all_target_scopes,
        )
        .await
        .map_err(receipt_error)?;
        let verified = Box::pin(verify_committed_create_targets(
            call,
            &live_read,
            pre_commit,
            &all_target_notes,
            &all_trashed_replay,
            batch_trashed_target_snap,
        ))
        .await
        .map_err(receipt_error)?;
        if verified.missing_or_hidden {
            return Err(settle_missing_committed_targets(
                call,
                LABEL,
                placement,
                pre_commit,
                any_space_probe,
                verified,
                &receipt_error,
            )
            .await);
        }
        let targets_drifted = verified.drifted;
        let any_targets_checked = verified.any_checked;
        let freshest_wide = verified.scope;
        let confined = freshest_wide
            .clone()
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
        let (confined, mut freshest_wide) = confine_create_post_write(
            call,
            placement,
            freshest_wide,
            any_space_probe,
            all_target_scopes,
        )
        .await
        .map_err(receipt_error)?;
        if !crate::mcp::egress_allowed_under_scope(
            &freshest_wide,
            &call.egress_delta_since(pre_commit),
        ) {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        let mut hidden_metas = Vec::new();
        let mut fallback_requests = Vec::new();
        let mut project_drifted = false;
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
                        let live_project = current.current_project().map(|p| p.folder_id);
                        if live_project.as_ref() != Some(expected_project) {
                            project_drifted = true;
                        }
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
                    Err(err) if corpus::hidden(&err) => {
                        hidden_metas.push(current);
                    }
                    Err(err) => return Err(receipt_error(err)),
                }
            } else {
                fallback_requests.push(notarium_core::ports::GetNote {
                    note,
                    revision: None,
                    causal: CausalBasis::Exact(
                        ReceiptSet::new([draft.committed.receipt])
                            .map_err(|err| post_commit_error(LABEL, err.into()))?,
                    ),
                });
            }
            results[index] = Some(json!({
                "outcome": "created",
                "index": index,
                "ok": true,
            }));
        }
        if !fallback_requests.is_empty() {
            let notes: Vec<_> = fallback_requests
                .iter()
                .map(|req| req.note.clone())
                .collect();
            let heads = call
                .registry
                .engine
                .get_note_metadata_batch(freshest_wide.clone(), fallback_requests)
                .await
                .map_err(receipt_error)?;
            if heads.len() != notes.len() {
                return Err(mismatch());
            }
            freshest_wide = call
                .confine_post_write_scope(freshest_wide)
                .await
                .map_err(receipt_error)?;
            for (note, head) in notes.into_iter().zip(heads) {
                let current =
                    head.ok_or_else(|| receipt_error(DomainError::ResourceNotFound.into()))?;
                if current.reference().space_id != freshest_wide.scope().space_id
                    || current.reference().note_id != note
                {
                    return Err(mismatch());
                }
                if super::is_note_metadata_hidden(&current, true) {
                    return Err(receipt_error(DomainError::ResourceNotFound.into()));
                }
                hidden_metas.push(current);
            }
        }
        let had_hidden_metas = !hidden_metas.is_empty();
        if had_hidden_metas {
            super::preload_hidden_note_containers(call, &freshest_wide, &hidden_metas)
                .await
                .map_err(receipt_error)?;
            freshest_wide = call
                .reconfine_post_write_keeping_caches(freshest_wide)
                .await
                .map_err(receipt_error)?;
            if !has_user_doc_read_class(&freshest_wide) {
                return Err(receipt_error(DomainError::ResourceNotFound.into()));
            }
            for current in hidden_metas {
                let meta_project = current.current_project().map(|p| p.folder_id);
                let (live_project, next_scope) = super::witness_hidden_note_container(
                    call,
                    &freshest_wide,
                    &current,
                    corpus::ReadOnlyReconfinement::Immediate,
                )
                .await
                .map_err(receipt_error)?;
                freshest_wide = next_scope;
                if meta_project.as_ref() != Some(expected_project)
                    || live_project.as_ref() != Some(expected_project)
                {
                    project_drifted = true;
                }
            }
        }
        if !has_user_doc_read_class(&freshest_wide)
            || !link_targets_allowed(&freshest_wide, all_target_scopes)
            || (any_space_probe
                && !freshest_wide
                    .auth()
                    .can_access_space_wide(&freshest_wide.scope().space_id))
            || !freshest_wide
                .auth()
                .can_access_project(&freshest_wide.scope().space_id, expected_project)
        {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        if project_drifted || targets_drifted {
            corpus::witness_folder_project_change(call, &freshest_wide).map_err(receipt_error)?;
        }
        if !crate::mcp::egress_allowed_under_scope(
            &freshest_wide,
            &call.egress_delta_since(pre_commit),
        ) {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        if any_targets_checked {
            return Ok(true);
        }
        if had_hidden_metas || batch_trashed_target_snap.is_some() {
            let post_render_space =
                super::super::session::readable_space(call, &placement.project.scope.space_id)
                    .await
                    .map_err(receipt_error)?;
            let post_render_snap = (post_render_space.history, post_render_space.last_seq);
            let seq_moved = post_render_snap != pre_render_snap
                || batch_trashed_target_snap.is_some_and(|snap| *snap != post_render_snap);
            return Ok(seq_moved);
        }
        Ok(false)
    })
    .await
}

pub(super) async fn create_many(
    call: &mut ToolCallContext<'_>,
    raw: Value,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.create-notes-batch.v1";
    let pre_commit = call.egress_checkpoint();
    let input: BatchInput = decode(raw)?;
    let mut placement = placement(call, &input.project, None, &pre_commit).await?;
    let mut titles: BTreeMap<String, BTreeSet<NoteId>> = BTreeMap::new();
    let abort_item = |call: &ToolCallContext<'_>,
                      item_cp: notarium_core::ports::BranchEgressScope,
                      error: PortError|
     -> PortError {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit.clone());
        } else {
            call.rollback_egress(item_cp);
        }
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
    let mut created = Vec::with_capacity(input.notes.len());
    let mut failed_items = Vec::new();
    let mut writer_error: Option<DomainError> = None;
    let mut needs_reconfine = false;
    let mut batch_trashed_target_snap = None;
    // Commit independently before treating any generated ID as a valid target.
    for (index, raw) in input.notes.into_iter().enumerate() {
        let item_checkpoint = call.egress_checkpoint();
        let mut failed_scope = FailedCreateScope::default();
        match Box::pin(create_draft(
            call,
            &mut placement,
            index as u16,
            raw,
            &item_checkpoint,
            &mut failed_scope,
            &mut batch_trashed_target_snap,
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
                    if call.is_in_app() || !failed_scope.trashed_replay_targets.is_empty() {
                        failed_items.push(FailedCreateItem {
                            index,
                            space_metadata_probed: failed_scope.space_metadata_probed,
                            link_target_scopes: failed_scope.link_target_scopes,
                            trashed_replay_targets: failed_scope.trashed_replay_targets,
                            egress: if call.is_in_app() {
                                call.take_egress_since(item_checkpoint)
                            } else {
                                Default::default()
                            },
                        });
                    }
                    created.push(Err(domain));
                } else {
                    return Err(abort_item(call, item_checkpoint, error));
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
        let link_checkpoint = call.egress_checkpoint();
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
                    return Err(abort_item(call, link_checkpoint, error));
                }
            }
        };
        ready_to_render.push((index, draft, link_error));
    }
    let any_succeeded = !ready_to_render.is_empty();
    let mut succeeded_target_scopes: LinkTargetScopes = BTreeSet::new();
    let mut succeeded_space_probed = false;
    let mut succeeded_trashed_replay: BTreeSet<NoteId> = BTreeSet::new();
    for (_, draft, _) in &ready_to_render {
        succeeded_trashed_replay.extend(draft.trashed_replay_targets.iter().cloned());
        if call.is_in_app() {
            succeeded_space_probed |= draft.space_metadata_probed;
            succeeded_target_scopes.extend(draft.link_target_scopes.iter().cloned());
        }
    }
    let any_live_committed_targets = if any_succeeded {
        Box::pin(render_created_batch(
            call,
            &placement,
            ready_to_render,
            succeeded_space_probed,
            &succeeded_target_scopes,
            batch_trashed_target_snap.as_ref(),
            &mut results,
            &pre_commit,
        ))
        .await?
    } else if call.is_in_app() {
        let verify_all_failed: Result<(), PortError> = async {
            let live_read = call
                .confine_post_write_scope(call.refresh_space(&placement.read_scope)?)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if !has_user_doc_read_class(&live_read) {
                return Err(DomainError::ResourceNotFound.into());
            }
            let pinned = live_read
                .clone()
                .restrict_to_project(&placement.project.reference)
                .map_err(|err| call.collapse_hidden(err.into()))?;
            corpus::record_folder_origin(call, &pinned, &placement.project.reference)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            let post_read = call
                .confine_post_write_scope(call.refresh_space(&placement.read_scope)?)
                .await
                .map_err(|err| call.collapse_hidden(err))?;
            if !has_user_doc_read_class(&post_read)
                || !post_read.auth().can_access_project(
                    &placement.project.scope.space_id,
                    &placement.project.reference.folder_id,
                )
                || !crate::mcp::egress_allowed_under_scope(
                    &post_read,
                    &call.egress_delta_since(&pre_commit),
                )
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            Ok(())
        }
        .await;
        if let Err(err) = verify_all_failed {
            if !call.has_real_commit() {
                call.rollback_egress(pre_commit);
            }
            return Err(err);
        }
        false
    } else {
        false
    };
    let all_batch_trashed: BTreeSet<NoteId> = succeeded_trashed_replay
        .iter()
        .chain(
            failed_items
                .iter()
                .flat_map(|item| item.trashed_replay_targets.iter()),
        )
        .cloned()
        .collect();
    let settle_err = |err: PortError| {
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit.clone());
        }
        if call.has_committed() {
            super::finish_commit_receipt_error(
                LABEL,
                !call.has_real_commit(),
                call.collapse_hidden(err),
            )
        } else {
            super::batch_operational_error(LABEL, err, false)
        }
    };
    let trashed_seq_moved = if !all_batch_trashed.is_empty()
        && let Some(pre_snap) = batch_trashed_target_snap.as_ref()
    {
        trashed_target_snap_moved(call, &placement.project.scope.space_id, pre_snap)
            .await
            .map_err(settle_err)?
    } else {
        false
    };
    if call.is_in_app()
        && (!failed_items.is_empty() || any_live_committed_targets || trashed_seq_moved)
    {
        let space_id = &placement.project.scope.space_id;
        let project_id = &placement.project.reference.folder_id;
        let base_required = (
            &placement.project.scope,
            Some(DocClass::UserDoc),
            Some(crate::mcp::RequiredProjectScope::Project(project_id)),
        );
        let pre_delta = call.egress_delta_since(&pre_commit);
        let mut deltas: Vec<&notarium_core::ports::BranchEgressScope> = failed_items
            .iter()
            .filter(|item| !item.egress.is_empty())
            .map(|item| &item.egress)
            .collect();
        if !pre_delta.is_empty() {
            deltas.push(&pre_delta);
        }
        // Include all trashed replay targets inside `verify_egress_batch_fresh`
        // so any concurrent purge during active-target reads triggers a retry
        // and evaluates every active/trashed/item decision on one unified cut.
        let mut known_scopes = Vec::with_capacity(1 + all_batch_trashed.len());
        known_scopes.push(crate::mcp::RejectedKnownScope::Boundary {
            history: base_required.0,
            class: base_required.1,
            project: base_required.2,
        });
        for note_id in &all_batch_trashed {
            known_scopes.push(crate::mcp::RejectedKnownScope::TrashedNote {
                history: &placement.project.scope,
                note_id,
            });
        }
        let cut = Box::pin(call.verify_egress_batch_fresh(&deltas, &[], &known_scopes))
            .await
            .map_err(settle_err)?;
        let Some(live_space_scope) = cut.space_live(space_id) else {
            return Err(settle_err(DomainError::ResourceNotFound.into()));
        };
        let trashed_id_ok =
            |id: &NoteId| cut.space_trashed_note_allowed(&placement.project.scope, id);
        let succeeded_trashed_ok = succeeded_trashed_replay.iter().all(trashed_id_ok);
        if !cut.delta_allowed(call, &pre_delta, Some(base_required))
            || !succeeded_trashed_ok
            || (succeeded_space_probed && !live_space_scope.auth().can_access_space_wide(space_id))
            || !link_targets_allowed(live_space_scope, &succeeded_target_scopes)
        {
            return Err(settle_err(DomainError::ResourceNotFound.into()));
        }
        for item in failed_items {
            let item_trashed_ok = item.trashed_replay_targets.iter().all(trashed_id_ok);
            let allowed = item_trashed_ok
                && cut.delta_allowed_with(call, &item.egress, Some(base_required), |scope| {
                    (!item.space_metadata_probed || scope.auth().can_access_space_wide(space_id))
                        && link_targets_allowed(scope, &item.link_target_scopes)
                });
            if allowed {
                call.merge_egress(item.egress).map_err(settle_err)?;
            } else {
                // Preserve individually confirmed live witnesses (such as a
                // surviving sibling link target) when collapsing the item
                // error to ResourceNotFound.
                let surviving = cut.retain_allowed_egress(call, item.egress);
                if !surviving.is_empty() {
                    call.merge_egress(surviving).map_err(settle_err)?;
                }
                results[item.index] = Some(json!({
                    "index": item.index,
                    "ok": false,
                    "error": DomainError::ResourceNotFound.code(),
                }));
            }
        }
    } else if trashed_seq_moved {
        let valid_trashed_metas =
            live_valid_trashed_replay_metas(call, &placement.project.scope, &all_batch_trashed)
                .await
                .map_err(settle_err)?;
        if !succeeded_trashed_replay
            .iter()
            .all(|id| valid_trashed_metas.contains_key(id))
        {
            return Err(settle_err(DomainError::ResourceNotFound.into()));
        }
        for item in failed_items {
            if !item
                .trashed_replay_targets
                .iter()
                .all(|id| valid_trashed_metas.contains_key(id))
            {
                results[item.index] = Some(json!({
                    "index": item.index,
                    "ok": false,
                    "error": DomainError::ResourceNotFound.code(),
                }));
            }
        }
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
