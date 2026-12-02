//! Authoring operations (`create_ability`, `edit_ability`, `delete_ability`)
//! backed by ordinary `.abilities/*.md` (`DocClass::Skill`) notes and
//! per-account `ability_mutes`.
use std::collections::BTreeSet;

use notarium_core::{
    DomainError,
    auth::SpaceRole,
    classes::{AbilityKind, DocClass},
    error::{PortError, ValidationReason},
    ids::*,
    model::{HistoryScope, Lifecycle, NoteRef},
    patch::{CarrierEditOrigin, CarrierPatchPlan},
    ports::{
        AbilityIdentity, AbilityScope, AbilitySummary, AccountMutation, CanonicalEffect,
        CreateNoteAt, DeleteDisposition, DeleteNote, EditNote, GetNote, MAX_ATTACHED_SKILLS,
        Mutation, NoteDestination, Preconditions, RenameNote, SetAbilityMute, SpaceContext,
    },
    receipt::CausalBasis,
    value::YamlValue,
};
use notarium_syntax::{
    ability::{
        ABILITIES_FOLDER_SLUG, MAX_ABILITY_DESCRIPTION_BYTES, format_skill_link,
        normalize_ability_name, parse_ability_frontmatter, render_ability_markdown,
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

fn require_skill_write(
    auth: &notarium_core::auth::EngineAuthContext,
    space: &SpaceId,
) -> Result<(), PortError> {
    auth.authorize_ability_mutation()?;
    let grant = auth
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
            call.space(history.clone())?,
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

async fn resolve_target_scope(
    call: &ToolCallContext<'_>,
    target: &ScopeTarget,
) -> Result<(SpaceContext, AbilityScope, Option<FolderId>), PortError> {
    match target {
        ScopeTarget::Instance => {
            let instance_id = call
                .auth
                .instance_space()
                .cloned()
                .ok_or(DomainError::ResourceNotFound)?;
            require_skill_write(&call.auth, &instance_id)?;
            let ctx = session::space(call, &instance_id).await?;
            Ok((ctx, AbilityScope::Instance, None))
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
            require_skill_write(&call.auth, &ctx.scope().space_id)?;
            let scope = AbilityScope::Space(ctx.scope().space_id.clone());
            Ok((ctx, scope, None))
        }
        ScopeTarget::Project { project } => {
            let info = session::resolve_project(call, project).await?;
            if call.auth.is_instance_space(&info.folder.space_id) {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            require_skill_write(&call.auth, &info.folder.space_id)?;
            let ctx = session::space(call, &info.folder.space_id).await?;
            let folder_id = info.folder.folder_id.clone();
            Ok((ctx, AbilityScope::Project(info.folder), Some(folder_id)))
        }
    }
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
    for raw in raw_skills {
        let trimmed = raw.trim();
        let summary = if let Some(identity) = parse_explicit_identity(call, trimmed).await? {
            call.registry
                .catalog
                .ability_summary(call.account(), identity)
                .await?
        } else {
            let wanted = normalize_ability_name(trimmed)?;
            let mut candidates = crate::abilities::list_system_abilities(&call.account());
            if let Some(instance_id) = call.auth.instance_space().cloned() {
                match session::space(call, &instance_id).await {
                    Ok(ctx) => match call.registry.catalog.list_space_abilities(ctx, None).await {
                        Ok(items) => candidates.extend(items),
                        Err(err) if corpus::hidden(&err) => {}
                        Err(err) => return Err(err),
                    },
                    Err(err) if corpus::hidden(&err) => {}
                    Err(err) => return Err(err),
                }
            }
            match role_scope {
                AbilityScope::Space(space) => match session::space(call, space).await {
                    Ok(ctx) => match call.registry.catalog.list_space_abilities(ctx, None).await {
                        Ok(items) => candidates.extend(items),
                        Err(err) if corpus::hidden(&err) => {}
                        Err(err) => return Err(err),
                    },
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
                            Ok(items) => candidates.extend(items),
                            Err(err) if corpus::hidden(&err) => {}
                            Err(err) => return Err(err),
                        },
                        Err(err) if corpus::hidden(&err) => {}
                        Err(err) => return Err(err),
                    }
                }
                AbilityScope::Instance | AbilityScope::System => {}
            }
            let matching: Vec<AbilitySummary> = candidates
                .into_iter()
                .filter(|item| {
                    item.kind == AbilityKind::Skill
                        && item.name == wanted
                        && item.healthy
                        && item.lifecycle == Lifecycle::Active
                        && role_scope.can_attach(&item.reference.scope)
                })
                .collect();
            super::unique_best_precedence(matching)?.ok_or(DomainError::ResourceNotFound)?
        };
        if let Some(meta) = &summary.metadata {
            call.record_external_note_metadata(meta.clone());
        } else if let AbilityIdentity::Note { note } = &summary.reference.identity {
            call.record_external_space(note.space_id.clone());
        }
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

#[derive(serde::Serialize, serde::Deserialize)]
struct CreateAbilityPlan {
    space_id: SpaceId,
    scope: AbilityScope,
    base_folder: Option<FolderId>,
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

    let (plan, plan_replayed) = match call
        .lookup_journal::<CreateAbilityPlan>("create-ability-plan")
        .await?
    {
        Some(saved) => {
            require_skill_write(&call.auth, &saved.space_id)?;
            (saved, true)
        }
        None => {
            let (space_ctx, scope, base_folder) = resolve_target_scope(call, &args.scope).await?;
            let resolved_skills = if kind == AbilityKind::Role {
                resolve_role_skill_refs(call, &scope, &raw_skills, None).await?
            } else {
                Vec::new()
            };
            let note_id = stable_note_id(call, "create-ability");
            // Guard against folder capacity overflow and logical name collisions
            // in the same scope before journaling or writing.
            let existing = call
                .registry
                .catalog
                .list_space_abilities(space_ctx.clone(), base_folder.clone())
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
            let prepared = CreateAbilityPlan {
                space_id: space_ctx.scope().space_id.clone(),
                scope: scope.clone(),
                base_folder: base_folder.clone(),
                note_id: note_id.clone(),
                resolved_skills: resolved_skills.clone(),
            };
            let saved = call
                .journal("create-ability-plan", || async move { Ok(prepared) })
                .await?;
            let raced = saved.space_id != space_ctx.scope().space_id
                || saved.scope != scope
                || saved.base_folder != base_folder
                || saved.note_id != note_id
                || saved.resolved_skills != resolved_skills;
            (saved, raced)
        }
    };

    const CREATE_ABILITY_LABEL: &str = "notarium.mcp.create-ability.v1";
    let space_ctx = session::space(call, &plan.space_id).await.map_err(|err| {
        super::super::note_tools::batch_operational_error(CREATE_ABILITY_LABEL, err, plan_replayed)
    })?;
    let carrier = render_ability_markdown(
        kind,
        &name,
        description.as_deref(),
        &plan.resolved_skills,
        instructions,
    );
    let write_ctx = writer(call, space_ctx.scope()).await.map_err(|err| {
        super::super::note_tools::batch_operational_error(CREATE_ABILITY_LABEL, err, plan_replayed)
    })?;
    let committed = call
        .registry
        .engine
        .create_note_at(
            write_ctx,
            Mutation {
                identity: call.command_identity(space_ctx.scope(), "create-ability-note", 0),
                preconditions: Preconditions::default(),
                input: CreateNoteAt {
                    note: plan.note_id,
                    destination: NoteDestination::EnsureSuffix {
                        base: plan.base_folder,
                        suffix: ABILITIES_FOLDER_SLUG.to_owned(),
                    },
                    slug: name.clone(),
                    class: DocClass::Skill,
                    carrier,
                    folder_page: false,
                },
            },
        )
        .await
        .map_err(|err| {
            super::super::note_tools::batch_operational_error(
                CREATE_ABILITY_LABEL,
                err,
                plan_replayed,
            )
        })?;
    call.mark_committed();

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
        let body = if instructions.ends_with('\n') {
            instructions.to_owned()
        } else {
            format!("{instructions}\n")
        };
        changes.push((CarrierEditOrigin::Body, carrier.body, body));
    }
    Ok(patch::plan(source, carrier.body, changes)?)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EditAbilityPlan {
    identity: AbilityIdentity,
    kind: AbilityKind,
    scope: AbilityScope,
    base_revision: RevisionId,
    resolved_skills: Option<Vec<AbilityIdentity>>,
    #[serde(default)]
    rename_file: bool,
}

async fn load_saved_edit_source(
    call: &ToolCallContext<'_>,
    space_ctx: &SpaceContext,
    note: &NoteRef,
    saved: &EditAbilityPlan,
    validated_name: Option<String>,
    validated_desc: Option<Option<String>>,
) -> Result<(String, String, Option<String>, Vec<String>), PortError> {
    let snapshot = call
        .registry
        .engine
        .get_note(
            space_ctx.clone(),
            GetNote {
                note: note.note_id.clone(),
                revision: Some(saved.base_revision.clone()),
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await?;
    call.record_external_trashed_replay_write_note_metadata(snapshot.document.metadata());
    if snapshot.document.class() != DocClass::Skill {
        return Err(DomainError::ResourceNotFound.into());
    }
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
    let final_skills = match &saved.resolved_skills {
        Some(skills) => skills.iter().map(AbilityIdentity::mute_key).collect(),
        None => parsed
            .skills
            .iter()
            .map(super::format_skill_link_json)
            .collect(),
    };
    Ok((source, final_name, final_description, final_skills))
}

async fn load_mute_only_metadata(
    call: &ToolCallContext<'_>,
    saved: &EditAbilityPlan,
) -> Result<(String, Option<String>, Vec<String>), PortError> {
    match &saved.identity {
        AbilityIdentity::System { .. } => {
            match call
                .registry
                .catalog
                .ability_summary(call.account(), saved.identity.clone())
                .await
            {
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
            }
        }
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
                        revision: Some(saved.base_revision.clone()),
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await
            {
                Ok(snapshot) => snapshot,
                Err(err) if corpus::hidden(&err) => return Ok((String::new(), None, Vec::new())),
                Err(err) => return Err(err),
            };
            call.record_external_trashed_replay_read_note_metadata(snapshot.document.metadata());
            if snapshot.document.class() != DocClass::Skill {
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
            // unhealthy `.abilities/*.md` notes never fail frontmatter parsing.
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
                None => Ok((fallback_slug.to_owned(), None, Vec::new())),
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
    // Content edits mutate canonical `.abilities/*.md` notes while `muted`
    // mutates per-user Control state; reject combining both in one call so a
    // failed mute check can never leave a partially applied canonical revision.
    if (!has_content_edit && args.muted.is_none()) || (has_content_edit && args.muted.is_some()) {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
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

    const EDIT_ABILITY_LABEL: &str = "notarium.mcp.edit-ability.v1";
    let existing_plan = call
        .lookup_journal::<EditAbilityPlan>("edit-ability-plan")
        .await?;
    let mut plan_replayed = existing_plan.is_some();
    let identity = if let Some(saved) = &existing_plan {
        saved.identity.clone()
    } else {
        parse_explicit_identity(call, &args.reference)
            .await?
            .ok_or(DomainError::ResourceNotFound)?
    };

    let (
        mut kind,
        mut scope,
        mut version_token,
        mut final_name,
        mut final_description,
        mut final_skills,
    ) = if let Some(saved) = &existing_plan {
        (
            saved.kind,
            saved.scope.clone(),
            saved.base_revision.clone(),
            String::new(),
            None,
            Vec::new(),
        )
    } else {
        let summary = call
            .registry
            .catalog
            .ability_summary(call.account(), identity.clone())
            .await?;
        if let Some(meta) = &summary.metadata {
            call.record_external_note_metadata(meta.clone());
        } else if let Some(note) = summary.reference.note_ref() {
            call.record_external_space(note.space_id.clone());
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
        let skills = summary
            .skill_links
            .iter()
            .map(super::format_skill_link_json)
            .collect();
        (
            summary.kind,
            summary.reference.scope,
            summary.reference.revision,
            summary.name,
            summary.description,
            skills,
        )
    };

    if has_content_edit {
        let AbilityIdentity::Note { note } = &identity else {
            return Err(DomainError::AbilityWriteForbidden.into());
        };
        require_skill_write(&call.auth, &note.space_id)?;
        let space_ctx = session::space(call, &note.space_id).await.map_err(|err| {
            super::super::note_tools::batch_operational_error(
                EDIT_ABILITY_LABEL,
                err,
                plan_replayed,
            )
        })?;

        let (base_rev, source, new_name, new_description, new_skills, rename_file) =
            if let Some(saved) = existing_plan {
                let (source, name, desc, skills) = load_saved_edit_source(
                    call,
                    &space_ctx,
                    note,
                    &saved,
                    validated_name.clone(),
                    validated_desc.clone(),
                )
                .await
                .map_err(|err| {
                    super::super::note_tools::batch_operational_error(EDIT_ABILITY_LABEL, err, true)
                })?;
                final_name = name;
                final_description = desc;
                final_skills = skills;
                (
                    saved.base_revision,
                    source,
                    validated_name,
                    validated_desc,
                    saved.resolved_skills,
                    saved.rename_file,
                )
            } else {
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
                call.record_external_note_metadata(snapshot.document.metadata());
                let in_abilities_dir = snapshot
                    .provenance
                    .as_ref()
                    .and_then(|p| p.path.rsplit_once('/'))
                    .is_some_and(|(dir, _)| {
                        dir == ABILITIES_FOLDER_SLUG
                            || dir.ends_with(&format!("/{ABILITIES_FOLDER_SLUG}"))
                    });
                if snapshot.document.class() != DocClass::Skill
                    || snapshot.document.lifecycle() != Lifecycle::Active
                    || !in_abilities_dir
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
                let parsed = parse_ability_frontmatter(header.fields.as_ref(), &final_name)?;

                let new_name = match validated_name {
                    Some(normalized) => {
                        if normalized != final_name {
                            let project_folder = match &scope {
                                AbilityScope::Project(p) => Some(p.folder_id.clone()),
                                _ => None,
                            };
                            let existing = call
                                .registry
                                .catalog
                                .list_space_abilities(space_ctx.clone(), project_folder)
                                .await?;
                            if existing.iter().any(|item| {
                                item.reference.scope == scope
                                    && item.name == normalized
                                    && item.reference.identity != identity
                            }) {
                                return Err(invalid(ValidationReason::DuplicateKey));
                            }
                        }
                        final_name = normalized.clone();
                        Some(normalized)
                    }
                    None => None,
                };
                let current_slug = snapshot
                    .provenance
                    .as_ref()
                    .and_then(|p| p.path.rsplit('/').next())
                    .and_then(|file| file.strip_suffix(".md"));
                let rename_file = new_name
                    .as_ref()
                    .is_some_and(|next| current_slug != Some(next.as_str()));

                let new_description = match validated_desc {
                    Some(validated) => {
                        final_description = validated.clone();
                        Some(validated)
                    }
                    None => None,
                };

                let new_skills = match &args.skills {
                    Some(raw_skills) => {
                        if parsed.kind == AbilityKind::Skill && !raw_skills.is_empty() {
                            return Err(invalid(ValidationReason::InvalidState));
                        }
                        let resolved =
                            resolve_role_skill_refs(call, &scope, raw_skills, Some(&identity))
                                .await?;
                        final_skills = resolved.iter().map(AbilityIdentity::mute_key).collect();
                        Some(resolved)
                    }
                    None => None,
                };

                let _ = build_edit_plan(
                    &source,
                    new_name.as_deref(),
                    new_description.as_ref().map(|inner| inner.as_deref()),
                    new_skills.as_deref(),
                    validated_inst,
                )?;
                let prepared = EditAbilityPlan {
                    identity: identity.clone(),
                    kind,
                    scope: scope.clone(),
                    base_revision: current_rev.clone(),
                    resolved_skills: new_skills.clone(),
                    rename_file,
                };
                let saved = call
                    .journal("edit-ability-plan", || async move { Ok(prepared) })
                    .await?;
                if saved.base_revision != current_rev
                    || saved.resolved_skills != new_skills
                    || saved.kind != kind
                    || saved.scope != scope
                {
                    plan_replayed = true;
                    kind = saved.kind;
                    scope = saved.scope.clone();
                    let (saved_source, name, desc, skills) = load_saved_edit_source(
                        call,
                        &space_ctx,
                        note,
                        &saved,
                        new_name.clone(),
                        new_description.clone(),
                    )
                    .await
                    .map_err(|err| {
                        super::super::note_tools::batch_operational_error(
                            EDIT_ABILITY_LABEL,
                            err,
                            true,
                        )
                    })?;
                    final_name = name;
                    final_description = desc;
                    final_skills = skills;
                    (
                        saved.base_revision,
                        saved_source,
                        new_name,
                        new_description,
                        saved.resolved_skills,
                        saved.rename_file,
                    )
                } else {
                    (
                        saved.base_revision,
                        source,
                        new_name,
                        new_description,
                        saved.resolved_skills,
                        saved.rename_file,
                    )
                }
            };

        let plan = build_edit_plan(
            &source,
            new_name.as_deref(),
            new_description.as_ref().map(|inner| inner.as_deref()),
            new_skills.as_deref(),
            validated_inst,
        )?;
        let write_ctx = writer(call, space_ctx.scope()).await.map_err(|err| {
            super::super::note_tools::batch_operational_error(
                EDIT_ABILITY_LABEL,
                err,
                plan_replayed,
            )
        })?;
        let mut edit_base_rev = base_rev;
        let mut renamed_slug = false;
        if rename_file && let Some(rename_slug) = new_name.clone() {
            let renamed = call
                .registry
                .engine
                .rename_note(
                    write_ctx.clone(),
                    Mutation {
                        identity: call.command_identity(
                            space_ctx.scope(),
                            "edit-ability-rename",
                            0,
                        ),
                        preconditions: Preconditions {
                            revision: Some(edit_base_rev),
                            ..Preconditions::default()
                        },
                        input: RenameNote {
                            note: note.note_id.clone(),
                            slug: rename_slug,
                            title: None,
                        },
                    },
                )
                .await
                .map_err(|err| {
                    super::super::note_tools::batch_operational_error(
                        EDIT_ABILITY_LABEL,
                        err,
                        plan_replayed,
                    )
                })?;
            call.mark_committed();
            edit_base_rev = renamed.value.revision;
            renamed_slug = true;
        }
        let committed = call
            .registry
            .engine
            .edit_note(
                write_ctx,
                Mutation {
                    identity: call.command_identity(space_ctx.scope(), "edit-ability-note", 0),
                    preconditions: Preconditions {
                        revision: Some(edit_base_rev),
                        ..Preconditions::default()
                    },
                    input: EditNote {
                        note: note.note_id.clone(),
                        plan,
                    },
                },
            )
            .await
            .map_err(|err| {
                if renamed_slug {
                    super::super::note_tools::post_commit_error(EDIT_ABILITY_LABEL, err)
                } else {
                    super::super::note_tools::batch_operational_error(
                        EDIT_ABILITY_LABEL,
                        err,
                        plan_replayed,
                    )
                }
            })?;
        call.mark_committed();
        version_token = committed.value.revision;
    } else if let Some(saved) = existing_plan {
        let (name, desc, skills) = load_mute_only_metadata(call, &saved).await.map_err(|err| {
            super::super::note_tools::batch_operational_error(EDIT_ABILITY_LABEL, err, true)
        })?;
        final_name = name;
        final_description = desc;
        final_skills = skills;
    } else {
        let prepared = EditAbilityPlan {
            identity: identity.clone(),
            kind,
            scope: scope.clone(),
            base_revision: version_token.clone(),
            resolved_skills: None,
            rename_file: false,
        };
        let saved = call
            .journal("edit-ability-plan", || async move { Ok(prepared) })
            .await?;
        if saved.base_revision != version_token || saved.kind != kind || saved.scope != scope {
            plan_replayed = true;
            kind = saved.kind;
            scope = saved.scope.clone();
            version_token = saved.base_revision.clone();
            let (name, desc, skills) =
                load_mute_only_metadata(call, &saved).await.map_err(|err| {
                    super::super::note_tools::batch_operational_error(EDIT_ABILITY_LABEL, err, true)
                })?;
            final_name = name;
            final_description = desc;
            final_skills = skills;
        }
    }

    let muted = if let Some(muted_flag) = args.muted {
        let res = call
            .registry
            .control
            .set_ability_mute(
                call.account(),
                AccountMutation {
                    identity: call.account_identity(ControlRevision::ZERO, "set-ability-mute", 0),
                    input: SetAbilityMute {
                        ability: identity.clone(),
                        muted: muted_flag,
                    },
                },
            )
            .await
            .map_err(|err| {
                super::super::note_tools::batch_operational_error(
                    EDIT_ABILITY_LABEL,
                    err,
                    plan_replayed,
                )
            })?;
        call.mark_committed();
        res.value.muted
    } else {
        call.registry
            .control
            .list_ability_mutes(call.account())
            .await
            .map_err(|err| {
                if has_content_edit {
                    super::super::note_tools::post_commit_error(EDIT_ABILITY_LABEL, err)
                } else {
                    super::super::note_tools::batch_operational_error(
                        EDIT_ABILITY_LABEL,
                        err,
                        plan_replayed,
                    )
                }
            })?
            .contains(&identity)
    };

    let mut payload = json!({
        "outcome": "updated",
        "ref": identity.mute_key(),
        "versionToken": version_token,
        "kind": super::kind_name(kind),
        "name": final_name,
        "description": final_description,
        "scope": scope_json(&scope),
        "muted": muted,
        "skills": final_skills,
    });
    if let AbilityIdentity::Note { note } = &identity {
        payload["noteId"] = json!(note.note_id);
        payload["spaceId"] = json!(note.space_id);
    }
    Ok(payload)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DeleteAbilityPlan {
    space_id: SpaceId,
    note_id: NoteId,
    revision: RevisionId,
}

pub(super) async fn delete(
    call: &mut ToolCallContext<'_>,
    args: DeleteArgs,
) -> Result<Value, PortError> {
    call.auth.authorize_ability_mutation()?;
    const DELETE_ABILITY_LABEL: &str = "notarium.mcp.delete-ability.v1";
    let (plan, plan_replayed) = match call
        .lookup_journal::<DeleteAbilityPlan>("delete-ability-plan")
        .await?
    {
        Some(saved) => {
            require_skill_write(&call.auth, &saved.space_id)?;
            (saved, true)
        }
        None => {
            let identity = parse_explicit_identity(call, &args.reference)
                .await?
                .ok_or(DomainError::ResourceNotFound)?;
            let AbilityIdentity::Note { note } = &identity else {
                return Err(DomainError::AbilityWriteForbidden.into());
            };
            let summary = call
                .registry
                .catalog
                .ability_summary(call.account(), identity.clone())
                .await?;
            if let Some(meta) = &summary.metadata {
                call.record_external_note_metadata(meta.clone());
            } else {
                call.record_external_space(note.space_id.clone());
            }
            require_skill_write(&call.auth, &note.space_id)?;
            let prepared = DeleteAbilityPlan {
                space_id: note.space_id.clone(),
                note_id: note.note_id.clone(),
                revision: summary.reference.revision.clone(),
            };
            let saved = call
                .journal("delete-ability-plan", || async move { Ok(prepared) })
                .await?;
            let raced = saved.space_id != note.space_id
                || saved.note_id != note.note_id
                || saved.revision != summary.reference.revision;
            (saved, raced)
        }
    };
    let space_ctx = session::space(call, &plan.space_id).await.map_err(|err| {
        super::super::note_tools::batch_operational_error(DELETE_ABILITY_LABEL, err, plan_replayed)
    })?;
    let write_ctx = writer(call, space_ctx.scope()).await.map_err(|err| {
        super::super::note_tools::batch_operational_error(DELETE_ABILITY_LABEL, err, plan_replayed)
    })?;
    let identity = AbilityIdentity::Note {
        note: NoteRef {
            space_id: plan.space_id.clone(),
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
                preconditions: Preconditions {
                    revision: Some(plan.revision),
                    ..Preconditions::default()
                },
                input: DeleteNote {
                    note: plan.note_id.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .map_err(|err| {
            super::super::note_tools::batch_operational_error(
                DELETE_ABILITY_LABEL,
                err,
                plan_replayed,
            )
        })?;
    call.mark_committed();

    Ok(json!({
        "ref": identity.mute_key(),
        "noteId": plan.note_id,
        "spaceId": plan.space_id,
        "versionToken": committed.value.revision,
        "deleted": true,
    }))
}
