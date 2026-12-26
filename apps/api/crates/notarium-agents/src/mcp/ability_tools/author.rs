//! Authoring operations (`create_ability`, `edit_ability`, `delete_ability`)
//! backed by ordinary ability notes (`DocClass::Skill`) and
//! per-account `ability_mutes`.
use std::collections::BTreeSet;

use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, SpaceRole},
    classes::{AbilityKind, DocClass},
    error::{PortError, ValidationReason},
    ids::*,
    model::{HistoryScope, Lifecycle, NoteRef},
    patch::{CarrierEditOrigin, CarrierPatchPlan},
    ports::{
        AbilityIdentity, AbilityRef, AbilityScope, AbilitySummary, AbilityVersion, AccountMutation,
        CanonicalEffect, CreateNoteAt, DeleteDisposition, DeleteNote, EditNote, GetNote,
        MAX_ATTACHED_SKILLS, Mutation, NoteDestination, Preconditions, RenameNote, SetAbilityMute,
        SpaceContext,
    },
    receipt::{CausalBasis, ReceiptSet},
    value::YamlValue,
};
use notarium_syntax::{
    ability::{
        ABILITIES_FOLDER_SLUG, MAX_ABILITY_DESCRIPTION_BYTES, format_skill_link,
        normalize_ability_name, parse_ability_frontmatter, project_abilities_folder_slug,
        render_ability_markdown,
    },
    carrier::Carrier,
    frontmatter::{self, FieldEdit},
    patch,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Kind, ToolCallContext, corpus, invalid, parse_explicit_identity, scope_json, session,
    validate_summary,
};
use crate::abilities::is_reserved_ability_name;
use crate::mcp::note_tools::{check_note_receipt, finish_commit_receipt_error, post_commit_error};

const CREATE_ABILITY_LABEL: &str = "notarium.mcp.create-ability.v1";
const EDIT_ABILITY_LABEL: &str = "notarium.mcp.edit-ability.v1";
const DELETE_ABILITY_LABEL: &str = "notarium.mcp.delete-ability.v1";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum ScopeTarget {
    Instance,
    Space { space: Option<String> },
    Project { project: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateArgs {
    kind: Kind,
    name: String,
    description: Option<String>,
    instructions: String,
    scope: ScopeTarget,
    skills: Option<Vec<String>>,
    #[allow(dead_code)]
    idempotency_key: Option<String>,
    #[allow(dead_code)]
    session: Option<EpisodeId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EditArgs {
    #[serde(rename = "ref")]
    reference: String,
    version_token: Option<RevisionId>,
    name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    description: Option<Option<String>>,
    instructions: Option<String>,
    skills: Option<Vec<String>>,
    muted: Option<bool>,
    #[allow(dead_code)]
    session: Option<EpisodeId>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DeleteArgs {
    #[serde(rename = "ref")]
    reference: String,
    #[allow(dead_code)]
    session: Option<EpisodeId>,
}

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

fn require_skill_write(call: &ToolCallContext<'_>, space: &SpaceId) -> Result<(), PortError> {
    call.auth.authorize_ability_mutation()?;
    let grant = call
        .auth
        .spaces()
        .get(space)
        .ok_or(DomainError::ResourceNotFound)?;
    if grant.role == SpaceRole::Viewer || !grant.write_classes.contains(&DocClass::Skill) {
        return Err(DomainError::SpaceReadOnly.into());
    }
    Ok(())
}

async fn writer(
    call: &ToolCallContext<'_>,
    history: &HistoryScope,
) -> Result<SpaceContext, PortError> {
    call.registry
        .control
        .fence_canonical_effect(
            call.auth.clone(),
            call.confined_space(history.clone()).await?,
            CanonicalEffect::AbilityAuthoring,
        )
        .await
}

fn validate_description(raw: Option<&str>) -> Result<Option<String>, PortError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    notarium_syntax::unicode::validate_content(raw)?;
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.len() > MAX_ABILITY_DESCRIPTION_BYTES {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    Ok(Some(text.to_owned()))
}

fn validate_instructions(raw: &str) -> Result<&str, PortError> {
    notarium_syntax::unicode::validate_content(raw)?;
    if raw.trim().is_empty() || raw.len() > 262_144 {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    Ok(raw)
}

fn validate_authored_name(raw: &str) -> Result<String, PortError> {
    let name = normalize_ability_name(raw)?;
    notarium_syntax::unicode::validate_component(&name)?;
    if name.eq_ignore_ascii_case("index") {
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    Ok(name)
}

fn project_id(scope: &AbilityScope) -> Option<&FolderId> {
    match scope {
        AbilityScope::Project(project) => Some(&project.folder_id),
        _ => None,
    }
}

async fn resolve_target_scope(
    call: &ToolCallContext<'_>,
    target: &ScopeTarget,
) -> Result<(SpaceContext, AbilityScope, NoteDestination), PortError> {
    let (ctx, scope, directory) = match target {
        ScopeTarget::Instance => {
            let instance_id = call
                .auth
                .instance_space()
                .cloned()
                .ok_or(DomainError::ResourceNotFound)?;
            require_skill_write(call, &instance_id)?;
            let ctx = session::space(call, &instance_id).await?;
            (ctx, AbilityScope::Instance, ABILITIES_FOLDER_SLUG)
        }
        ScopeTarget::Space { space } => {
            let ctx = match space {
                Some(selector) => session::resolve_space(call, selector).await?,
                None => {
                    let principal = call.registry.control.whoami(call.account()).await?;
                    let space_id = principal
                        .personal_space
                        .ok_or(DomainError::ResourceNotFound)?;
                    session::space(call, &space_id).await?
                }
            };
            if call.auth.is_instance_space(&ctx.scope().space_id) {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            if !ctx.auth().can_access_space_wide(&ctx.scope().space_id) {
                return Err(DomainError::ResourceNotFound.into());
            }
            require_skill_write(call, &ctx.scope().space_id)?;
            let scope = AbilityScope::Space(ctx.scope().space_id.clone());
            (ctx, scope, ABILITIES_FOLDER_SLUG)
        }
        ScopeTarget::Project { project } => {
            let (space_slug, project_slug) = session::project_handle(project)?;
            let ctx = session::space_by_slug(call, space_slug).await?;
            let space_id = &ctx.scope().space_id;
            if call.auth.is_instance_space(space_id) {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            require_skill_write(call, space_id)?;
            let info = session::resolve_project_in(call, &ctx, project_slug).await?;
            (
                ctx,
                AbilityScope::Project(info.folder),
                project_abilities_folder_slug(info.is_root),
            )
        }
    };
    let base = project_id(&scope).cloned();
    corpus::authorize_nearest_folder_write(
        call,
        &ctx,
        &ctx,
        base.clone(),
        directory,
        DocClass::Skill,
        corpus::ReadOnlyReconfinement::Immediate,
    )
    .await?;
    Ok((
        ctx,
        scope,
        NoteDestination::EnsureSuffix {
            base,
            suffix: directory.to_owned(),
        },
    ))
}

async fn resolve_role_skill_refs(
    call: &ToolCallContext<'_>,
    role_scope: &AbilityScope,
    raw_skills: &[String],
    self_identity: Option<&AbilityIdentity>,
) -> Result<Vec<AbilityIdentity>, PortError> {
    if raw_skills.len() > MAX_ATTACHED_SKILLS {
        return Err(invalid(ValidationReason::InvalidLimit));
    }
    let mut out = Vec::with_capacity(raw_skills.len());
    let mut seen = BTreeSet::new();
    let mut slug_pool: Option<Vec<AbilitySummary>> = None;
    let (space, project) = match role_scope {
        AbilityScope::Project(folder) => (Some(&folder.space_id), Some(folder)),
        AbilityScope::Space(space) => (Some(space), None),
        AbilityScope::Instance => (
            Some(
                call.auth
                    .instance_space()
                    .ok_or(DomainError::ResourceNotFound)?,
            ),
            None,
        ),
        AbilityScope::System => (None, None),
    };
    for raw in raw_skills {
        let trimmed = raw.trim();
        let summary = if let Some(explicit) =
            super::parse_explicit_identity_scoped(call, trimmed, space, project, false, None)
                .await?
        {
            explicit.into_summary(call).await?
        } else {
            let wanted = normalize_ability_name(trimmed)?;
            let candidates = match slug_pool.as_ref() {
                Some(pool) => pool,
                None => {
                    let mut loaded = crate::abilities::list_system_abilities(&call.account());
                    if let Some(instance_id) = call.auth.instance_space().cloned() {
                        match session::space(call, &instance_id).await {
                            Ok(ctx) => {
                                match call.registry.catalog.list_space_abilities(ctx, None).await {
                                    Ok(items) => loaded.extend(items),
                                    Err(err) if corpus::hidden(&err) => {}
                                    Err(err) => return Err(err),
                                }
                            }
                            Err(err) if corpus::hidden(&err) => {}
                            Err(err) => return Err(err),
                        }
                    }
                    match role_scope {
                        AbilityScope::Space(space) => match session::space(call, space).await {
                            Ok(ctx) => {
                                match call.registry.catalog.list_space_abilities(ctx, None).await {
                                    Ok(items) => loaded.extend(items),
                                    Err(err) if corpus::hidden(&err) => {}
                                    Err(err) => return Err(err),
                                }
                            }
                            Err(err) if corpus::hidden(&err) => {}
                            Err(err) => return Err(err),
                        },
                        AbilityScope::Project(project) => {
                            match session::space(call, &project.space_id).await {
                                Ok(ctx) => match call
                                    .registry
                                    .catalog
                                    .list_space_abilities(ctx, Some(project.folder_id.clone()))
                                    .await
                                {
                                    Ok(items) => loaded.extend(items),
                                    Err(err) if corpus::hidden(&err) => {}
                                    Err(err) => return Err(err),
                                },
                                Err(err) if corpus::hidden(&err) => {}
                                Err(err) => return Err(err),
                            }
                        }
                        AbilityScope::Instance | AbilityScope::System => {}
                    }
                    loaded.retain(|item| {
                        item.kind == AbilityKind::Skill
                            && item.healthy
                            && item.lifecycle == Lifecycle::Active
                            && role_scope.can_attach(&item.reference.scope)
                    });
                    slug_pool.insert(loaded)
                }
            };
            let matching: Vec<AbilitySummary> = candidates
                .iter()
                .filter(|item| item.name == wanted)
                .cloned()
                .collect();
            super::unique_best_precedence(matching)?.ok_or(DomainError::ResourceNotFound)?
        };
        validate_summary(&summary, AbilityKind::Skill)?;
        if !role_scope.can_attach(&summary.reference.scope) {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        if self_identity == Some(&summary.reference.identity) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if seen.insert(summary.reference.identity.clone()) {
            out.push(summary.reference.identity);
            if out.len() > MAX_ATTACHED_SKILLS {
                return Err(invalid(ValidationReason::InvalidLimit));
            }
        }
    }
    Ok(out)
}

fn stable_note_id(call: &ToolCallContext<'_>, label: &str) -> NoteId {
    let digest = super::super::derive_digest(
        "notarium.mcp.ability-note-id.v1",
        &[call.request_key.as_str().as_bytes(), label.as_bytes()],
    );
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    NoteId::from_bytes(bytes)
}

async fn verify_ability_replay_write(
    call: &ToolCallContext<'_>,
    space_ctx: &SpaceContext,
    note_id: &NoteId,
    scope: &AbilityScope,
    allow_absent: bool,
    causal: CausalBasis,
) -> Result<bool, PortError> {
    let observed = match call
        .registry
        .engine
        .get_note_metadata(
            space_ctx.clone(),
            GetNote {
                note: note_id.clone(),
                revision: None,
                causal,
            },
        )
        .await
    {
        Ok(observed) => observed,
        Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_absent => return Ok(false),
        Err(err) => return Err(err),
    };
    if observed.metadata.reference().space_id != space_ctx.scope().space_id
        || observed.metadata.reference().note_id != *note_id
    {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if observed.metadata.lifecycle() == Lifecycle::Purged
        || observed.metadata.current_lifecycle() == Lifecycle::Purged
        || observed.current_ability_scope.as_ref() != Some(scope)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    observed
        .metadata
        .authorize_current_write(space_ctx.auth())?;
    Ok(true)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAbilityPlan {
    history: HistoryScope,
    scope: AbilityScope,
    destination: NoteDestination,
    note_id: NoteId,
    resolved_skills: Vec<AbilityIdentity>,
}

pub(super) async fn create(
    call: &mut ToolCallContext<'_>,
    args: CreateArgs,
) -> Result<Value, PortError> {
    call.auth.authorize_ability_mutation()?;
    let kind = AbilityKind::from(args.kind);
    let name = validate_authored_name(&args.name)?;
    if is_reserved_ability_name(&name) {
        return Err(invalid(ValidationReason::DuplicateKey));
    }
    let description = validate_description(args.description.as_deref())?;
    let instructions = validate_instructions(&args.instructions)?;
    let raw_skills = args.skills.unwrap_or_default();
    if kind == AbilityKind::Skill && !raw_skills.is_empty() {
        return Err(invalid(ValidationReason::InvalidState));
    }

    let (plan, _plan_replayed) = call
        .journal_plan("create-ability-plan", || async {
            let (space_ctx, scope, destination) = resolve_target_scope(call, &args.scope).await?;
            let resolved_skills = if kind == AbilityKind::Role {
                resolve_role_skill_refs(call, &scope, &raw_skills, None).await?
            } else {
                Vec::new()
            };
            let note_id = stable_note_id(call, "create-ability");
            let existing = call
                .registry
                .catalog
                .list_space_abilities(space_ctx.clone(), project_id(&scope).cloned())
                .await?;
            let existing_in_scope = existing
                .iter()
                .filter(|item| {
                    item.reference.scope == scope
                        && item.reference.note_ref().map(|r| &r.note_id) != Some(&note_id)
                })
                .count();
            if existing_in_scope >= notarium_core::ports::MAX_ABILITIES_PER_FOLDER {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            if existing.iter().any(|item| {
                item.reference.scope == scope
                    && item.name == name
                    && item.reference.note_ref().map(|r| &r.note_id) != Some(&note_id)
            }) {
                return Err(invalid(ValidationReason::DuplicateKey));
            }
            Ok(CreateAbilityPlan {
                history: space_ctx.scope().clone(),
                scope,
                destination,
                note_id,
                resolved_skills,
            })
        })
        .await?;

    require_skill_write(call, &plan.history.space_id)?;
    if let Some(grant) = call.auth.spaces().get(&plan.history.space_id)
        && let Some(root) = &grant.project_root
        && project_id(&plan.scope) != Some(root)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let space_ctx = session::space(call, &plan.history.space_id).await?;
    space_ctx.scope().check(&plan.history)?;
    let replay_observed_live = verify_ability_replay_write(
        call,
        &space_ctx,
        &plan.note_id,
        &plan.scope,
        true,
        CausalBasis::Await(Default::default()),
    )
    .await?;
    let carrier = render_ability_markdown(
        kind,
        &name,
        description.as_deref(),
        &plan.resolved_skills,
        instructions,
    );
    let write_ctx = writer(call, space_ctx.scope()).await?;
    let post_scope = call.post_write_scope(&write_ctx)?;
    let committed = call
        .registry
        .engine
        .create_note_at(
            write_ctx,
            Mutation {
                identity: call.command_identity(space_ctx.scope(), "create-ability-note", 0),
                preconditions: Preconditions {
                    ability_scope: Some(plan.scope.clone()),
                    ..Preconditions::default()
                },
                input: CreateNoteAt {
                    note: plan.note_id.clone(),
                    destination: plan.destination,
                    slug: name.clone(),
                    class: DocClass::Skill,
                    carrier,
                    folder_page: false,
                },
            },
        )
        .await?;
    call.mark_write_outcome(committed.replayed);
    check_note_receipt(
        CREATE_ABILITY_LABEL,
        post_scope.scope(),
        &plan.note_id,
        committed.receipt.scope(),
        &committed.value.note,
    )?;
    if committed.replayed && !replay_observed_live {
        // A concurrent replay can also follow a purge or reclassification.
        verify_ability_replay_write(
            call,
            &post_scope,
            &plan.note_id,
            &plan.scope,
            false,
            CausalBasis::Exact(
                ReceiptSet::new([committed.receipt.clone()])
                    .map_err(|err| post_commit_error(CREATE_ABILITY_LABEL, err.into()))?,
            ),
        )
        .await
        .map_err(|err| {
            finish_commit_receipt_error(CREATE_ABILITY_LABEL, !call.has_real_commit(), err)
        })?;
    }

    let note_ref = notarium_core::model::NoteRef {
        space_id: space_ctx.scope().space_id.clone(),
        note_id: committed.value.note,
    };
    let identity = AbilityIdentity::Note {
        note: note_ref.clone(),
    };

    Ok(json!({
        "ref": identity.mute_key(),
        "noteId": note_ref.note_id,
        "spaceId": note_ref.space_id,
        "versionToken": committed.value.revision,
        "kind": super::kind_name(kind),
        "name": name,
        "description": description,
        "scope": scope_json(&plan.scope),
        "skills": plan.resolved_skills.iter().map(AbilityIdentity::mute_key).collect::<Vec<_>>(),
    }))
}

fn build_edit_plan(
    source: &str,
    name: Option<&str>,
    description: Option<Option<&str>>,
    skills: Option<&[AbilityIdentity]>,
    instructions: Option<&str>,
) -> Result<CarrierPatchPlan, PortError> {
    let mut edits = Vec::new();
    if let Some(name) = name {
        edits.push(FieldEdit::Set {
            key: "name".to_owned(),
            value: YamlValue::String(name.to_owned()),
        });
    }
    if let Some(desc) = description {
        match desc {
            Some(text) => edits.push(FieldEdit::Set {
                key: "description".to_owned(),
                value: YamlValue::String(text.to_owned()),
            }),
            None => edits.push(FieldEdit::Unset {
                key: "description".to_owned(),
            }),
        }
    }
    if let Some(skills) = skills {
        if skills.is_empty() {
            edits.push(FieldEdit::Unset {
                key: "skills".to_owned(),
            });
        } else {
            edits.push(FieldEdit::Set {
                key: "skills".to_owned(),
                value: YamlValue::Sequence(
                    skills
                        .iter()
                        .map(|id| YamlValue::String(format_skill_link(id)))
                        .collect(),
                ),
            });
        }
    }
    let carrier = Carrier::scan(source)?;
    let mut changes = if edits.is_empty() {
        Vec::new()
    } else {
        frontmatter::patch_frontmatter(source, DocClass::Skill, &edits)?
            .edits
            .into_iter()
            .map(|edit| (edit.origin, edit.bytes.0, edit.replacement))
            .collect()
    };
    if let Some(instructions) = instructions {
        let needs_leading_break = carrier.header.is_some()
            && carrier.body.start() > 0
            && !notarium_syntax::lines::ends_with_eol(&source[..carrier.body.start()]);
        let mut body = if needs_leading_break {
            format!("{}{instructions}", carrier.eol)
        } else {
            instructions.to_owned()
        };
        if !notarium_syntax::lines::ends_with_eol(&body) {
            body.push_str(carrier.eol);
        }
        changes.push((CarrierEditOrigin::Body, carrier.body, body));
    }
    Ok(patch::plan(source, carrier.body, changes)?)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteSpaceAnchor {
    note: NoteRef,
    history: HistoryScope,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
enum MuteTarget {
    System { name: String },
    Note(NoteSpaceAnchor),
}

impl MuteTarget {
    fn identity(&self) -> AbilityIdentity {
        match self {
            Self::System { name } => AbilityIdentity::System { name: name.clone() },
            Self::Note(anchor) => AbilityIdentity::Note {
                note: anchor.note.clone(),
            },
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
enum MutePlanMode {
    Live {
        kind: AbilityKind,
        version: AbilityVersion,
    },
    MissingUnmute,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MuteAbilityPlan {
    target: MuteTarget,
    mode: MutePlanMode,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EditContentPlan {
    identity: AbilityIdentity,
    history: HistoryScope,
    kind: AbilityKind,
    version: AbilityVersion,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    resolved_skills: Option<Vec<AbilityIdentity>>,
    rename_file: bool,
    plan_digest: ContentDigest,
}

fn version_preconditions(version: &AbilityVersion) -> Preconditions {
    Preconditions {
        revision: Some(version.revision.clone()),
        ability_scope: Some(version.scope.clone()),
        ..Preconditions::default()
    }
}

async fn load_saved_edit_source(
    call: &ToolCallContext<'_>,
    space_ctx: &SpaceContext,
    note: &NoteRef,
    saved: &EditContentPlan,
    replayed_revision: Option<RevisionId>,
    validated_name: Option<String>,
    validated_desc: Option<Option<String>>,
) -> Result<(String, String, Option<String>, Vec<String>), PortError> {
    let replayed_receipt = replayed_revision.is_some();
    let revision = replayed_revision.unwrap_or_else(|| saved.version.revision.clone());
    let snapshot = call
        .registry
        .engine
        .get_note(
            space_ctx.clone(),
            GetNote {
                note: note.note_id.clone(),
                revision: Some(revision.clone()),
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await?;
    if snapshot.document.reference() != note || snapshot.document.revision() != &revision {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    let metadata = snapshot.document.metadata();
    if metadata.lifecycle() == Lifecycle::Purged
        || metadata.current_lifecycle() == Lifecycle::Purged
        || snapshot.current_ability_scope.as_ref() != Some(&saved.version.scope)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    metadata.authorize_current_write(space_ctx.auth())?;
    let source = snapshot
        .document
        .explicit_read(space_ctx.auth())?
        .to_owned();
    let header = frontmatter::analyze(&source, DocClass::Skill)?;
    let fallback_slug = snapshot
        .provenance
        .as_ref()
        .and_then(|p| p.path.rsplit('/').next())
        .and_then(|file| file.strip_suffix(".md"))
        .unwrap_or(note.note_id.as_str());
    let parsed = parse_ability_frontmatter(header.fields.as_ref(), fallback_slug)?;
    let final_name = validated_name.unwrap_or(parsed.name);
    let final_description = match validated_desc {
        Some(val) => val,
        None => parsed.description,
    };
    let final_skills = if replayed_receipt {
        parsed
            .skills
            .iter()
            .map(super::format_skill_link_json)
            .collect()
    } else {
        match &saved.resolved_skills {
            Some(skills) => skills.iter().map(AbilityIdentity::mute_key).collect(),
            None => parsed
                .skills
                .iter()
                .map(super::format_skill_link_json)
                .collect(),
        }
    };
    Ok((source, final_name, final_description, final_skills))
}

async fn load_mute_only_metadata(
    call: &ToolCallContext<'_>,
    identity: &AbilityIdentity,
    version: &AbilityVersion,
) -> Result<(String, Option<String>, Vec<String>), PortError> {
    match identity {
        AbilityIdentity::System { .. } => match call.ability_summary(identity.clone()).await {
            Ok(summary) => Ok((
                summary.name,
                summary.description,
                summary
                    .skill_links
                    .iter()
                    .map(super::format_skill_link_json)
                    .collect(),
            )),
            Err(err) if corpus::hidden(&err) => Ok((String::new(), None, Vec::new())),
            Err(err) => Err(err),
        },
        AbilityIdentity::Note { note } => {
            let space_ctx = match session::space(call, &note.space_id).await {
                Ok(ctx) => ctx,
                Err(err) if corpus::hidden(&err) => return Ok((String::new(), None, Vec::new())),
                Err(err) => return Err(err),
            };
            let snapshot = match call
                .registry
                .engine
                .get_note(
                    space_ctx.clone(),
                    GetNote {
                        note: note.note_id.clone(),
                        revision: Some(version.revision.clone()),
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await
            {
                Ok(snapshot) => snapshot,
                Err(err) if corpus::hidden(&err) => return Ok((String::new(), None, Vec::new())),
                Err(err) => return Err(err),
            };
            if snapshot.current_ability_scope.as_ref() != Some(&version.scope) {
                if snapshot.document.metadata().current_lifecycle() == Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                return Ok((String::new(), None, Vec::new()));
            }
            let source = match snapshot.document.explicit_read(space_ctx.auth()) {
                Ok(text) => text,
                Err(err) => {
                    let port_err: PortError = err.into();
                    if corpus::hidden(&port_err) {
                        return Ok((String::new(), None, Vec::new()));
                    }
                    return Err(port_err);
                }
            };
            let fallback_slug = snapshot
                .provenance
                .as_ref()
                .and_then(|p| p.path.rsplit('/').next())
                .and_then(|file| file.strip_suffix(".md"))
                .unwrap_or(note.note_id.as_str());
            // Match `summary_from_note_tx` tolerance so mute-only replays on
            // unhealthy ability notes never fail frontmatter parsing.
            match frontmatter::analyze(source, DocClass::Skill)
                .ok()
                .and_then(|header| {
                    parse_ability_frontmatter(header.fields.as_ref(), fallback_slug).ok()
                }) {
                Some(parsed) => Ok((
                    parsed.name,
                    parsed.description,
                    parsed
                        .skills
                        .iter()
                        .map(super::format_skill_link_json)
                        .collect(),
                )),
                None => Ok((
                    notarium_syntax::unicode::lookup_key(fallback_slug),
                    None,
                    Vec::new(),
                )),
            }
        }
    }
}

pub(super) async fn edit(
    call: &mut ToolCallContext<'_>,
    args: EditArgs,
) -> Result<Value, PortError> {
    call.auth.authorize_ability_mutation()?;
    let has_content_edit = args.name.is_some()
        || args.description.is_some()
        || args.instructions.is_some()
        || args.skills.is_some();
    // Content edits mutate canonical ability notes while `muted`
    // mutates per-user Control state; reject combining both in one call so a
    // failed mute check can never leave a partially applied canonical revision.
    if (!has_content_edit && args.muted.is_none()) || (has_content_edit && args.muted.is_some()) {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    if let Some(muted_flag) = args.muted {
        edit_mute(call, args, muted_flag).await
    } else {
        edit_content(call, args).await
    }
}

fn authorize_ability_mute(
    auth: &EngineAuthContext,
    ability: &AbilityIdentity,
) -> Result<(), PortError> {
    Ok(auth.authorize_ability_mute(ability)?)
}

async fn edit_mute(
    call: &mut ToolCallContext<'_>,
    args: EditArgs,
    muted_flag: bool,
) -> Result<Value, PortError> {
    let fresh_meta = std::sync::Mutex::new(None::<(String, Option<String>, Vec<String>)>);
    let (plan, replayed) = call
        .journal_plan("edit-ability-mute-plan", || async {
            let identity = parse_explicit_identity(call, &args.reference)
                .await?
                .ok_or(DomainError::ResourceNotFound)?;
            authorize_ability_mute(&call.auth, &identity)?;
            // Resolve active Space and HistoryScope unconditionally BEFORE
            // inspecting `ability_summary` or `missing_unmute` so a missing-unmute
            // plan can never bypass active-Space or HistoryIncarnation checks.
            let target = match &identity {
                AbilityIdentity::System { name } => MuteTarget::System { name: name.clone() },
                AbilityIdentity::Note { note } => {
                    let history = session::space(call, &note.space_id).await?.scope().clone();
                    MuteTarget::Note(NoteSpaceAnchor {
                        note: note.clone(),
                        history,
                    })
                }
            };
            let summary = match call.ability_summary(identity.clone()).await {
                Ok(summary) => Some(summary),
                Err(PortError::Domain(DomainError::ResourceNotFound))
                    if !muted_flag && args.version_token.is_none() =>
                {
                    let mutes = call
                        .registry
                        .control
                        .list_ability_mutes(call.account())
                        .await?;
                    if !mutes.contains(&identity) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    None
                }
                Err(error) => return Err(error),
            };
            let Some(summary) = summary else {
                return Ok(MuteAbilityPlan {
                    target,
                    mode: MutePlanMode::MissingUnmute,
                });
            };
            if let Some(expected) = &args.version_token
                && expected != &summary.reference.revision
            {
                return Err(DomainError::RevisionConflict {
                    current: summary.reference.revision,
                    lineage: None,
                }
                .into());
            }
            let skills = summary
                .skill_links
                .iter()
                .map(super::format_skill_link_json)
                .collect();
            *fresh_meta.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((summary.name, summary.description, skills));
            Ok(MuteAbilityPlan {
                target,
                mode: MutePlanMode::Live {
                    kind: summary.kind,
                    version: AbilityVersion {
                        scope: summary.reference.scope,
                        revision: summary.reference.revision,
                    },
                },
            })
        })
        .await?;
    let identity = plan.target.identity();
    authorize_ability_mute(&call.auth, &identity)?;
    // Always re-verify active Space + HistoryIncarnation BEFORE matching mode.
    if let MuteTarget::Note(anchor) = &plan.target {
        let space_ctx = session::space(call, &anchor.note.space_id).await?;
        space_ctx.scope().check(&anchor.history)?;
    }
    let mut payload = json!({
        "outcome": "updated",
        "ref": identity.mute_key(),
    });
    if let AbilityIdentity::Note { note } = &identity {
        payload["noteId"] = json!(note.note_id);
        payload["spaceId"] = json!(note.space_id);
    }
    let expected = match plan.mode {
        MutePlanMode::MissingUnmute => None,
        MutePlanMode::Live { kind, version } => {
            let fresh = fresh_meta.into_inner().unwrap_or_else(|e| e.into_inner());
            let (name, description, skills) = if !replayed && let Some(meta) = fresh {
                meta
            } else {
                load_mute_only_metadata(call, &identity, &version).await?
            };
            payload["versionToken"] = json!(version.revision);
            payload["kind"] = json!(super::kind_name(kind));
            payload["name"] = json!(name);
            payload["description"] = json!(description);
            payload["scope"] = scope_json(&version.scope);
            payload["skills"] = json!(skills);
            Some(version)
        }
    };
    let res = call
        .registry
        .control
        .set_ability_mute(
            call.account(),
            AccountMutation {
                identity: call.account_identity(ControlRevision::ZERO, "set-ability-mute", 0),
                input: SetAbilityMute {
                    ability: identity,
                    muted: muted_flag,
                    expected,
                },
            },
        )
        .await?;
    call.mark_write_outcome(res.replayed);
    payload["muted"] = json!(res.value.muted);
    Ok(payload)
}

async fn edit_content(call: &mut ToolCallContext<'_>, args: EditArgs) -> Result<Value, PortError> {
    let validated_name = match args.name.as_deref() {
        Some(raw) => {
            let name = validate_authored_name(raw)?;
            if is_reserved_ability_name(&name) {
                return Err(invalid(ValidationReason::DuplicateKey));
            }
            Some(name)
        }
        None => None,
    };
    let validated_desc = match args.description.as_ref() {
        Some(Some(raw)) => Some(validate_description(Some(raw.as_str()))?),
        Some(None) => Some(None),
        None => None,
    };
    let validated_inst = match args.instructions.as_deref() {
        Some(raw) => Some(validate_instructions(raw)?),
        None => None,
    };

    let fresh_edit = std::sync::Mutex::new(None::<(String, String, Option<String>, Vec<String>)>);
    let (saved, replayed) = call
        .journal_plan("edit-ability-plan", || async {
            let identity = parse_explicit_identity(call, &args.reference)
                .await?
                .ok_or(DomainError::ResourceNotFound)?;
            let AbilityIdentity::Note { note } = &identity else {
                return Err(DomainError::AbilityWriteForbidden.into());
            };
            require_skill_write(call, &note.space_id)?;
            let summary = call.ability_summary(identity.clone()).await?;
            if let Some(meta) = &summary.metadata {
                meta.authorize_current_write(&call.auth)?;
            }
            if let Some(expected) = &args.version_token
                && expected != &summary.reference.revision
            {
                return Err(DomainError::RevisionConflict {
                    current: summary.reference.revision,
                    lineage: None,
                }
                .into());
            }
            let space_ctx = session::space(call, &note.space_id).await?;
            let snapshot = call
                .registry
                .engine
                .get_note(
                    space_ctx.clone(),
                    GetNote {
                        note: note.note_id.clone(),
                        revision: None,
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await?;
            let metadata = snapshot.document.metadata();
            metadata.authorize_current_write(space_ctx.auth())?;
            let scope = summary.reference.scope;
            if snapshot.document.lifecycle() != Lifecycle::Active
                || metadata.current_lifecycle() != Lifecycle::Active
                || snapshot.current_ability_scope.as_ref() != Some(&scope)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let current_rev = snapshot.document.revision().clone();
            if let Some(expected) = &args.version_token
                && expected != &current_rev
            {
                return Err(DomainError::RevisionConflict {
                    current: current_rev,
                    lineage: None,
                }
                .into());
            }
            let source = snapshot
                .document
                .explicit_read(space_ctx.auth())?
                .to_owned();
            let header = frontmatter::analyze(&source, DocClass::Skill)?;
            let current_slug = snapshot
                .provenance
                .as_ref()
                .and_then(|p| p.path.rsplit('/').next())
                .and_then(|file| file.strip_suffix(".md"));
            let fallback_slug = current_slug.unwrap_or(note.note_id.as_str());
            let parsed = parse_ability_frontmatter(header.fields.as_ref(), fallback_slug)?;
            let mut final_name = parsed.name;
            let mut final_description = parsed.description;
            let mut final_skills: Vec<String> = parsed
                .skills
                .iter()
                .map(super::format_skill_link_json)
                .collect();

            if let Some(normalized) = &validated_name {
                if normalized != &final_name {
                    let existing = call
                        .registry
                        .catalog
                        .list_space_abilities(space_ctx.clone(), project_id(&scope).cloned())
                        .await?;
                    if existing.iter().any(|item| {
                        item.reference.scope == scope
                            && item.name == *normalized
                            && item.reference.identity != identity
                    }) {
                        return Err(invalid(ValidationReason::DuplicateKey));
                    }
                }
                final_name = normalized.clone();
            }
            let rename_file = validated_name
                .as_ref()
                .is_some_and(|next| current_slug != Some(next.as_str()));
            if let Some(validated) = &validated_desc {
                final_description = validated.clone();
            }
            let new_skills = match &args.skills {
                Some(raw_skills) => {
                    if parsed.kind == AbilityKind::Skill && !raw_skills.is_empty() {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    let resolved =
                        resolve_role_skill_refs(call, &scope, raw_skills, Some(&identity)).await?;
                    final_skills = resolved.iter().map(AbilityIdentity::mute_key).collect();
                    Some(resolved)
                }
                None => None,
            };
            let plan = build_edit_plan(
                &source,
                validated_name.as_deref(),
                validated_desc.as_ref().map(|inner| inner.as_deref()),
                new_skills.as_deref(),
                validated_inst,
            )?;
            *fresh_edit.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((source, final_name, final_description, final_skills));
            Ok(EditContentPlan {
                identity,
                history: space_ctx.scope().clone(),
                kind: parsed.kind,
                version: AbilityVersion {
                    scope,
                    revision: current_rev,
                },
                resolved_skills: new_skills,
                rename_file,
                plan_digest: patch::plan_digest(&plan),
            })
        })
        .await?;

    let AbilityIdentity::Note { note } = &saved.identity else {
        return Err(DomainError::AbilityWriteForbidden.into());
    };
    require_skill_write(call, &note.space_id)?;
    let space_ctx = session::space(call, &note.space_id).await?;
    space_ctx.scope().check(&saved.history)?;
    let preconditions = version_preconditions(&saved.version);
    let identity = call.command_identity(space_ctx.scope(), "edit-ability-note", 0);
    // After a folder transfer the previous revision can belong to a different
    // project. A committed retry reads only the authorized result revision.
    let (committed, source_scope) = if replayed {
        let proof = if saved.rename_file {
            let slug = validated_name
                .clone()
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            notarium_core::ports::NoteWriteProof::Rename {
                note: note.note_id.clone(),
                slug,
                title: None,
                plan_digest: Some(saved.plan_digest),
            }
        } else {
            notarium_core::ports::NoteWriteProof::Edit {
                note: note.note_id.clone(),
                plan_digest: saved.plan_digest,
            }
        };
        let replay_ctx = writer(call, space_ctx.scope()).await?;
        let post_scope = call.post_write_scope(&replay_ctx)?;
        let committed = call
            .registry
            .engine
            .replay_note_write(
                replay_ctx,
                Mutation {
                    identity: identity.clone(),
                    preconditions: preconditions.clone(),
                    input: proof,
                },
            )
            .await?;
        if let Some(result) = &committed {
            call.mark_write_outcome(result.replayed);
            check_note_receipt(
                EDIT_ABILITY_LABEL,
                post_scope.scope(),
                &note.note_id,
                result.receipt.scope(),
                &result.value.note,
            )?;
        }
        (committed, post_scope)
    } else {
        (None, space_ctx.clone())
    };
    let fresh = fresh_edit.into_inner().unwrap_or_else(|e| e.into_inner());
    let (source, final_name, final_description, final_skills) =
        if !replayed && let Some(data) = fresh {
            data
        } else {
            load_saved_edit_source(
                call,
                &source_scope,
                note,
                &saved,
                committed
                    .as_ref()
                    .map(|result| result.value.revision.clone()),
                validated_name.clone(),
                validated_desc.clone(),
            )
            .await
            .map_err(|err| {
                if committed.is_some() {
                    finish_commit_receipt_error(EDIT_ABILITY_LABEL, !call.has_real_commit(), err)
                } else {
                    err
                }
            })?
        };
    let version_token = if let Some(result) = committed {
        result.value.revision
    } else {
        let write_ctx = writer(call, space_ctx.scope()).await?;
        let plan = build_edit_plan(
            &source,
            validated_name.as_deref(),
            validated_desc.as_ref().map(|inner| inner.as_deref()),
            saved.resolved_skills.as_deref(),
            validated_inst,
        )?;
        if notarium_syntax::patch::plan_digest(&plan) != saved.plan_digest {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let result = if saved.rename_file
            && let Some(rename_slug) = validated_name.clone()
        {
            call.registry
                .engine
                .rename_note(
                    write_ctx,
                    Mutation {
                        identity,
                        preconditions,
                        input: RenameNote {
                            note: note.note_id.clone(),
                            slug: rename_slug,
                            title: None,
                            plan: Some(plan),
                        },
                    },
                )
                .await?
        } else {
            call.registry
                .engine
                .edit_note(
                    write_ctx,
                    Mutation {
                        identity,
                        preconditions,
                        input: EditNote {
                            note: note.note_id.clone(),
                            plan,
                        },
                    },
                )
                .await?
        };
        call.mark_write_outcome(result.replayed);
        check_note_receipt(
            EDIT_ABILITY_LABEL,
            space_ctx.scope(),
            &note.note_id,
            result.receipt.scope(),
            &result.value.note,
        )?;
        result.value.revision
    };

    let muted = call
        .registry
        .control
        .ability_mute_filter(call.account())
        .await
        .map_err(|err| {
            finish_commit_receipt_error(EDIT_ABILITY_LABEL, !call.has_real_commit(), err)
        })?
        .is_muted(&AbilityRef {
            identity: saved.identity.clone(),
            scope: saved.version.scope.clone(),
            revision: version_token.clone(),
        });

    Ok(json!({
        "outcome": "updated",
        "ref": saved.identity.mute_key(),
        "noteId": note.note_id,
        "spaceId": note.space_id,
        "versionToken": version_token,
        "kind": super::kind_name(saved.kind),
        "name": final_name,
        "description": final_description,
        "scope": scope_json(&saved.version.scope),
        "muted": muted,
        "skills": final_skills,
    }))
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteAbilityPlan {
    history: HistoryScope,
    note_id: NoteId,
    version: AbilityVersion,
}

pub(super) async fn delete(
    call: &mut ToolCallContext<'_>,
    args: DeleteArgs,
) -> Result<Value, PortError> {
    call.auth.authorize_ability_mutation()?;
    let (plan, plan_replayed) = call
        .journal_plan("delete-ability-plan", || async {
            let identity = parse_explicit_identity(call, &args.reference)
                .await?
                .ok_or(DomainError::ResourceNotFound)?;
            let AbilityIdentity::Note { note } = &identity else {
                return Err(DomainError::AbilityWriteForbidden.into());
            };
            require_skill_write(call, &note.space_id)?;
            let space_ctx = session::space(call, &note.space_id).await?;
            let summary = call.ability_summary(identity.clone()).await?;
            if let Some(meta) = &summary.metadata {
                meta.authorize_current_write(&call.auth)?;
            }
            Ok(DeleteAbilityPlan {
                history: space_ctx.scope().clone(),
                note_id: note.note_id.clone(),
                version: AbilityVersion {
                    scope: summary.reference.scope,
                    revision: summary.reference.revision,
                },
            })
        })
        .await?;
    require_skill_write(call, &plan.history.space_id)?;
    let space_ctx = session::space(call, &plan.history.space_id).await?;
    space_ctx.scope().check(&plan.history)?;
    if plan_replayed {
        verify_ability_replay_write(
            call,
            &space_ctx,
            &plan.note_id,
            &plan.version.scope,
            false,
            CausalBasis::Await(Default::default()),
        )
        .await?;
    }
    let write_ctx = writer(call, space_ctx.scope()).await?;
    let identity = AbilityIdentity::Note {
        note: NoteRef {
            space_id: plan.history.space_id.clone(),
            note_id: plan.note_id.clone(),
        },
    };
    let committed = call
        .registry
        .engine
        .delete_note(
            write_ctx,
            Mutation {
                identity: call.command_identity(space_ctx.scope(), "delete-ability-note", 0),
                preconditions: version_preconditions(&plan.version),
                input: DeleteNote {
                    note: plan.note_id.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await?;
    call.mark_write_outcome(committed.replayed);
    check_note_receipt(
        DELETE_ABILITY_LABEL,
        space_ctx.scope(),
        &plan.note_id,
        committed.receipt.scope(),
        &committed.value.note,
    )?;

    Ok(json!({
        "ref": identity.mute_key(),
        "noteId": plan.note_id,
        "spaceId": plan.history.space_id,
        "versionToken": committed.value.revision,
        "deleted": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_content_plan_requires_resolved_skills_and_denies_unknown_fields() {
        let space_id = SpaceId::from_bytes([1; 16]);
        let base = EditContentPlan {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: space_id.clone(),
                    note_id: NoteId::from_bytes([3; 16]),
                },
            },
            history: HistoryScope {
                space_id: space_id.clone(),
                incarnation: HistoryIncarnation::from_bytes([2; 16]),
            },
            kind: AbilityKind::Skill,
            version: AbilityVersion {
                scope: AbilityScope::Space(space_id),
                revision: RevisionId::from_bytes([4; 16]),
            },
            resolved_skills: None,
            rename_file: false,
            plan_digest: ContentDigest::from_bytes([5; 32]),
        };
        let mut obj = serde_json::to_value(&base).unwrap();
        // Round-trip with explicit `resolved_skills: null` succeeds.
        let decoded: EditContentPlan = serde_json::from_value(obj.clone()).unwrap();
        assert!(decoded.resolved_skills.is_none());
        // Omitting `resolved_skills` must fail closed.
        obj.as_object_mut().unwrap().remove("resolved_skills");
        assert!(
            serde_json::from_value::<EditContentPlan>(obj).is_err(),
            "EditContentPlan must reject JSON omitting resolved_skills"
        );
        // Unknown field inside nested `history` must fail closed.
        let mut nested = serde_json::to_value(&base).unwrap();
        nested["history"]
            .as_object_mut()
            .unwrap()
            .insert("extra".into(), json!(1));
        assert!(
            serde_json::from_value::<EditContentPlan>(nested).is_err(),
            "nested HistoryScope inside EditContentPlan must reject unknown fields"
        );
    }
}
