mod proposal;

pub(in super::super) use proposal::{
    ProposalLink, apply_links, describe_links, is_valid_link_item, plan_links,
    validate_link_proposal_input,
};

use std::collections::BTreeMap;

use notarium_core::{
    DomainError,
    auth::PendingTaint,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId, SpaceId},
    model::{HistoryScope, Lifecycle},
    ports::{
        ClassEgressScope, Committed, GetNote, Link, LinkBatch, LinkTarget, Mutation,
        NoteMetadataSnapshot, NoteRevision, Preconditions, SpaceContext,
    },
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{
    ToolCallContext, ToolName, corpus, decode, derive_digest, invalid,
    note_tools::{
        check_note_receipt, finish_commit_receipt_error, is_note_metadata_hidden, post_commit_error,
    },
};

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in super::super) struct LinkArgs {
    pub relation: String,
    pub to: Option<String>,
    pub to_title: Option<String>,
}

#[derive(Deserialize)]
struct LinkInput {
    #[serde(rename = "from")]
    source: String,
    #[serde(flatten)]
    edge: LinkArgs,
}

#[derive(Deserialize)]
struct LinkManyInput {
    links: Vec<LinkInput>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct LinkPlan {
    pub scope: HistoryScope,
    pub source: NoteId,
    source_class: DocClass,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    source_project: Option<FolderId>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub expected_revision: Option<RevisionId>,
    relation: String,
    target: Target,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
enum Target {
    Stable {
        note: NoteId,
        #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
        project: Option<FolderId>,
        class: DocClass,
        #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
        alias: Option<TargetAlias>,
    },
    Authored {
        name: String,
    },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TargetAlias {
    title: String,
    revision: RevisionId,
}

/// Content-free plan persisted in `control.mcp_dedup` for direct `link` and
/// `link_many` retries. User strings (`relation`, target titles) stay out of
/// the control journal and are re-bound via digests from the caller arguments
/// and canonical metadata on execution/replay.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct JournaledLinkPlan {
    scope: HistoryScope,
    source: NoteId,
    source_class: DocClass,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    source_project: Option<FolderId>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    expected_revision: Option<RevisionId>,
    target: JournaledTarget,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
enum JournaledTarget {
    Stable {
        note: NoteId,
        #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
        project: Option<FolderId>,
        class: DocClass,
        #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
        alias_revision: Option<RevisionId>,
        #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
        alias_title_digest: Option<ContentDigest>,
    },
    Authored {
        name_digest: ContentDigest,
    },
}

fn title_digest(domain: &str, value: &str) -> ContentDigest {
    derive_digest(domain, &[value.as_bytes()])
}

impl LinkPlan {
    fn to_journaled(&self) -> JournaledLinkPlan {
        let target = match &self.target {
            Target::Stable {
                note,
                project,
                class,
                alias,
            } => JournaledTarget::Stable {
                note: note.clone(),
                project: project.clone(),
                class: *class,
                alias_revision: alias.as_ref().map(|alias| alias.revision.clone()),
                alias_title_digest: alias
                    .as_ref()
                    .map(|alias| notarium_syntax::content_digest(&alias.title)),
            },
            Target::Authored { name } => JournaledTarget::Authored {
                name_digest: title_digest("notarium.link.authored-title.v1", name),
            },
        };
        JournaledLinkPlan {
            scope: self.scope.clone(),
            source: self.source.clone(),
            source_class: self.source_class,
            source_project: self.source_project.clone(),
            expected_revision: self.expected_revision.clone(),
            target,
        }
    }

    pub(in super::super) fn mutation(&self, identity: CommandIdentity) -> Mutation<Link> {
        let (target, title) = self.target.link_parts();
        Mutation {
            identity,
            preconditions: Preconditions {
                revision: self.expected_revision.clone(),
                ..Preconditions::default()
            },
            input: Link {
                source: self.source.clone(),
                target,
                relation: self.relation.clone(),
                target_title: title,
            },
        }
    }

    pub(in super::super) fn proof_mutation(
        &self,
        identity: CommandIdentity,
        target_title_digest: ContentDigest,
        revision: Option<RevisionId>,
    ) -> Mutation<notarium_core::ports::NoteWriteProof> {
        let (target, _) = self.target.link_parts();
        Mutation {
            identity,
            preconditions: Preconditions {
                revision,
                ..Preconditions::default()
            },
            input: notarium_core::ports::NoteWriteProof::Link {
                source: self.source.clone(),
                target,
                relation: self.relation.clone(),
                target_title_digest: Some(target_title_digest),
            },
        }
    }
}

impl Target {
    fn link_parts(&self) -> (LinkTarget, Option<String>) {
        match self {
            Self::Stable { note, alias, .. } => (
                LinkTarget::Note(note.clone()),
                alias.as_ref().map(|alias| alias.title.clone()),
            ),
            Self::Authored { name } => (LinkTarget::AuthoredName(name.clone()), None),
        }
    }
}

fn authored_name(value: &str) -> Result<&str, PortError> {
    Ok(notarium_syntax::extract::validate_authored_link_name(
        value,
    )?)
}

pub(in super::super) fn validated_link_line(edge: &LinkArgs) -> Result<String, PortError> {
    let relation = notarium_syntax::extract::validate_link_relation(&edge.relation)?;
    corpus::validate_field_key(relation)?;
    let target = match (edge.to.as_deref(), edge.to_title.as_deref()) {
        (Some(id), None) => LinkTarget::Note(NoteId::parse(id)?),
        (None, Some(name)) => LinkTarget::AuthoredName(authored_name(name)?.to_owned()),
        _ => return Err(invalid(ValidationReason::InvalidQuery)),
    };
    Ok(notarium_syntax::extract::format_link_line(
        relation, &target, None,
    )?)
}

pub(in super::super) fn validate_link_args(edge: &LinkArgs) -> Result<(), PortError> {
    let _ = validated_link_line(edge)?;
    Ok(())
}

pub(in super::super) async fn has_journaled_direct_link_for_space(
    call: &ToolCallContext<'_>,
    space: &notarium_core::ids::SpaceId,
    note: &NoteId,
) -> Result<bool, PortError> {
    Ok(call
        .lookup_journal::<JournaledLinkPlan>("link-route")
        .await?
        .is_some_and(|plan| plan.scope.space_id == *space && plan.source == *note))
}

pub(in super::super) fn format_link_line(
    relation: &str,
    target: &LinkTarget,
    label: Option<&str>,
) -> Result<String, PortError> {
    let relation = notarium_syntax::extract::validate_link_relation(relation)?;
    corpus::validate_field_key(relation)?;
    Ok(notarium_syntax::extract::format_link_line(
        relation, target, label,
    )?)
}

async fn metadata_snapshot(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    revision: Option<RevisionId>,
    receipts: ReceiptSet,
    allow_trashed: bool,
) -> Result<NoteMetadataSnapshot, PortError> {
    let expected = revision.clone();
    let reading_receipt = !receipts.tokens().is_empty();
    let found = call
        .registry
        .engine
        .get_note_metadata(
            call.refresh_space(scope)?,
            GetNote {
                note: note.clone(),
                revision,
                causal: CausalBasis::Exact(receipts),
            },
        )
        .await?;
    if found.metadata.reference().space_id != scope.scope().space_id
        || found.metadata.reference().note_id != *note
        || expected
            .as_ref()
            .is_some_and(|rev| found.metadata.revision() != rev)
    {
        if reading_receipt {
            return Err(post_commit_error(
                LINK_RECEIPT,
                invalid(ValidationReason::SourceMismatch),
            ));
        }
        return Err(DomainError::ResourceNotFound.into());
    }
    if is_note_metadata_hidden(&found.metadata, allow_trashed) {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(found)
}

#[allow(clippy::too_many_arguments)]
async fn resolve(
    call: &ToolCallContext<'_>,
    provider: Option<&ToolCallContext<'_>>,
    scope: &SpaceContext,
    source_class: DocClass,
    source_project: Option<&FolderId>,
    to: Option<&str>,
    to_title: Option<&str>,
) -> Result<Target, PortError> {
    match (to, to_title) {
        (None, Some(name)) => Ok(Target::Authored {
            name: authored_name(name)?.to_owned(),
        }),
        (Some(id), None) => {
            let note = NoteId::parse(id)?;
            let check = provider.unwrap_or(call);
            let check_scope = if provider.is_some() {
                check
                    .confined_space(scope.scope().clone())
                    .await
                    .map_err(|err| check.collapse_hidden(err))?
            } else {
                scope.clone()
            };
            let target_note = corpus::note_in_space(check, &check_scope, &note)
                .await
                .map_err(|err| check.collapse_hidden(err))?;
            corpus::admit_provider_note_read(check, &check_scope, &target_note)
                .await
                .map_err(|err| check.collapse_hidden(err))?;
            check.record_class_scope(ClassEgressScope {
                space_id: check_scope.scope().space_id.clone(),
                project: target_note.facts.project.clone(),
                class: target_note.facts.class,
            })?;
            if provider.is_some() {
                corpus::note_in_space(call, scope, &note).await?;
            }
            let current =
                metadata_snapshot(call, scope, &note, None, ReceiptSet::default(), false).await?;
            corpus::note_metadata(check, &check_scope, &current.metadata)
                .await
                .map_err(|err| check.collapse_hidden(err))?;
            let project = current.metadata.current_project().map(|p| p.folder_id);
            let class = current.metadata.current_class();
            let allow_alias = class == source_class && project.as_ref() == source_project;
            let alias = if allow_alias {
                current
                    .provenance
                    .as_ref()
                    .and_then(|data| {
                        notarium_syntax::extract::validate_link_label(&data.title).ok()
                    })
                    .map(|title| TargetAlias {
                        title: title.to_owned(),
                        revision: current.metadata.revision().clone(),
                    })
            } else {
                None
            };
            Ok(Target::Stable {
                note,
                project,
                class,
                alias,
            })
        }
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

pub(in super::super) async fn resolve_target(
    call: &ToolCallContext<'_>,
    provider: Option<&ToolCallContext<'_>>,
    scope: &SpaceContext,
    source_class: DocClass,
    source_project: Option<&FolderId>,
    to: Option<&str>,
    to_title: Option<&str>,
) -> Result<(LinkTarget, Option<FolderId>, Option<DocClass>), PortError> {
    let target = resolve(
        call,
        provider,
        scope,
        source_class,
        source_project,
        to,
        to_title,
    )
    .await?;
    Ok(match target {
        Target::Stable {
            note,
            project,
            class,
            ..
        } => (LinkTarget::Note(note), project, Some(class)),
        Target::Authored { name } => (LinkTarget::AuthoredName(name), None, None),
    })
}

pub(super) fn validate_single_link(source: &NoteId, edge: &LinkArgs) -> Result<(), PortError> {
    validate_link_args(edge)?;
    if let Some(to) = edge.to.as_deref()
        && NoteId::parse(to)? == *source
    {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    Ok(())
}

/// Normalize a link without writing. Confirmation can request a source revision
/// even when the live batch execution normally uses the canonical implicit base.
async fn plan_link(
    call: &ToolCallContext<'_>,
    source: NoteId,
    edge: &LinkArgs,
    observe_revision: bool,
) -> Result<LinkPlan, PortError> {
    validate_single_link(&source, edge)?;
    let (scope, note) = if let Some(pin) = call.auth.pinned_write_space() {
        let scope = super::super::session::space(call, pin).await?;
        scope.auth().authorize_space_write_static(pin)?;
        let note = corpus::note_in_space_preflight(call, &scope, &source).await?;
        (scope, note)
    } else {
        corpus::locate_note_preflight(call, &source).await?
    };
    plan_link_located(call, None, scope, note, edge, observe_revision).await
}

async fn plan_link_located(
    call: &ToolCallContext<'_>,
    provider_ctx: Option<(&ToolCallContext<'_>, &SpaceContext)>,
    scope: SpaceContext,
    note: notarium_core::ports::CatalogNote,
    edge: &LinkArgs,
    observe_revision: bool,
) -> Result<LinkPlan, PortError> {
    let source = note.reference.note_id.clone();
    validate_single_link(&source, edge)?;
    corpus::admit_note_write(call, &scope, &note).await?;
    let (check, check_scope) = provider_ctx.unwrap_or((call, &scope));
    check.record_class_scope(ClassEgressScope {
        space_id: check_scope.scope().space_id.clone(),
        project: note.facts.project.clone(),
        class: note.facts.class,
    })?;
    if provider_ctx.is_some() {
        super::super::note_tools::authorize_proposal_note_class(note.facts.class)?;
    }
    super::super::note_tools::authorize_note_write(&scope, &note.facts)?;
    let provider = provider_ctx.map(|(p, _)| p);
    let target = resolve(
        call,
        provider,
        &scope,
        note.facts.class,
        note.facts.project.as_ref(),
        edge.to.as_deref(),
        edge.to_title.as_deref(),
    )
    .await?;
    let (link_target, title) = target.link_parts();
    format_link_line(&edge.relation, &link_target, title.as_deref())?;
    let source_snapshot = if observe_revision || matches!(target, Target::Authored { .. }) {
        let snap = metadata_snapshot(
            call,
            &scope,
            &note.reference.note_id,
            None,
            ReceiptSet::default(),
            false,
        )
        .await?;
        let project_changed =
            snap.metadata.current_project().map(|p| p.folder_id) != note.facts.project;
        if project_changed || snap.metadata.current_class() != note.facts.class {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        if let Some((provider, provider_scope)) = provider_ctx {
            corpus::admit_note_metadata_write(provider, provider_scope, &snap.metadata)
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
        }
        Some(snap)
    } else {
        None
    };
    match &target {
        Target::Stable { note, .. } if note == &source => {
            return Err(invalid(ValidationReason::InvalidQuery));
        }
        Target::Authored { name } => {
            // Reject self-claiming authored wikilinks strictly against `source`
            // alone (never inspecting other notes, eliminating cross-note
            // existence oracles and egress witness pollution). Canonical `link`
            // / `link_many` re-enforces this check atomically on commit.
            let pinned_rev = source_snapshot
                .as_ref()
                .map(|snapshot| snapshot.metadata.revision().clone());
            let self_claimed = check
                .registry
                .engine
                .note_claims_authored_link(
                    check.refresh_space(check_scope)?,
                    source.clone(),
                    pinned_rev,
                    name.clone(),
                )
                .await
                .map_err(|err| check.collapse_hidden(err))?;
            if self_claimed {
                return Err(invalid(ValidationReason::InvalidQuery));
            }
        }
        Target::Stable { .. } => (),
    }
    if let Some((provider, provider_scope)) = provider_ctx
        && let Some(snapshot) = &source_snapshot
    {
        corpus::note_metadata(provider, provider_scope, &snapshot.metadata)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
    }
    Ok(LinkPlan {
        scope: scope.scope().clone(),
        source,
        source_class: note.facts.class,
        source_project: note.facts.project,
        expected_revision: if observe_revision {
            source_snapshot
                .as_ref()
                .map(|snapshot| snapshot.metadata.revision().clone())
        } else {
            None
        },
        relation: edge.relation.trim().to_owned(),
        target,
    })
}

async fn authorize_trashed_replay_source(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
) -> Result<(DocClass, Option<FolderId>), PortError> {
    if scope.auth().taint().is_tainted() {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    if scope
        .auth()
        .pinned_write_space()
        .is_some_and(|pin| pin != &scope.scope().space_id)
    {
        return Err(DomainError::SpaceReadOnly.into());
    }
    let observed = call
        .registry
        .engine
        .get_note_metadata(
            scope.clone(),
            GetNote {
                note: note.clone(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await?;
    if observed.metadata.reference().space_id != scope.scope().space_id
        || observed.metadata.reference().note_id != *note
        || observed.metadata.lifecycle() != Lifecycle::Trashed
        || is_note_metadata_hidden(&observed.metadata, true)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    observed.metadata.listing(scope.auth())?;
    let live_class = observed.metadata.current_class();
    let live_project = observed.metadata.current_project().map(|p| p.folder_id);
    corpus::admit_note_metadata_write(call, scope, &observed.metadata).await?;
    call.record_note_metadata(&observed.metadata)?;
    super::super::note_tools::authorize_metadata_note_write(scope, &observed.metadata)?;
    Ok((live_class, live_project))
}

// If a former head is outside today's grant, a fresh link may still use
// the same admitted title. A different live title proves no such thing:
// only an existing receipt can complete the original command.
async fn resolve_link_label(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    note: &NoteId,
    revision: RevisionId,
    expected: ContentDigest,
    allow_trashed: bool,
) -> Result<Option<NoteMetadataSnapshot>, PortError> {
    let (found, historical_hidden) = match metadata_snapshot(
        call,
        scope,
        note,
        Some(revision),
        ReceiptSet::default(),
        allow_trashed,
    )
    .await
    {
        Ok(found) => (found, false),
        Err(PortError::Domain(DomainError::ResourceNotFound)) => (
            metadata_snapshot(
                call,
                scope,
                note,
                None,
                ReceiptSet::default(),
                allow_trashed,
            )
            .await?,
            true,
        ),
        Err(error) => return Err(error),
    };
    let title = found
        .provenance
        .as_ref()
        .map(|metadata| metadata.title.trim());
    if title.map(notarium_syntax::content_digest) == Some(expected) {
        Ok(Some(found))
    } else if historical_hidden {
        Ok(None)
    } else {
        Err(invalid(ValidationReason::SourceMismatch))
    }
}

async fn authorize_source(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    source_id: &NoteId,
    source_project: Option<&FolderId>,
    allow_trashed_replay: bool,
) -> Result<(DocClass, Option<FolderId>), PortError> {
    call.authorize_space_write(scope)?;
    match corpus::note_in_space_preflight(call, scope, source_id).await {
        Ok(source) => {
            corpus::admit_note_write(call, scope, &source).await?;
            call.record_class_scope(ClassEgressScope {
                space_id: scope.scope().space_id.clone(),
                project: source.facts.project.clone(),
                class: source.facts.class,
            })?;
            super::super::note_tools::authorize_note_write(scope, &source.facts)?;
            if !allow_trashed_replay && source.facts.project.as_ref() != source_project {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            Ok((source.facts.class, source.facts.project))
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_trashed_replay => {
            authorize_trashed_replay_source(call, scope, source_id).await
        }
        Err(error) => Err(error),
    }
}

async fn authorize_target(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    target: &Target,
    allow_trashed_replay: bool,
    hydrated_alias: Option<NoteMetadataSnapshot>,
) -> Result<(), PortError> {
    if let Target::Stable {
        note,
        project,
        class,
        alias,
    } = target
    {
        let mut target_trashed = false;
        match corpus::note_in_space(call, scope, note).await {
            Ok(target_note) => {
                corpus::admit_provider_note_read(call, scope, &target_note).await?;
                call.record_class_scope(ClassEgressScope {
                    space_id: scope.scope().space_id.clone(),
                    project: target_note.facts.project.clone(),
                    class: target_note.facts.class,
                })?;
                if !allow_trashed_replay
                    && (target_note.facts.project != *project || target_note.facts.class != *class)
                {
                    return Err(invalid(ValidationReason::ScopeMismatch));
                }
            }
            Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_trashed_replay => {
                let live = call
                    .registry
                    .engine
                    .get_note_metadata(
                        scope.clone(),
                        GetNote {
                            note: note.clone(),
                            revision: None,
                            causal: CausalBasis::Await(Default::default()),
                        },
                    )
                    .await?;
                if live.metadata.reference().space_id != scope.scope().space_id
                    || live.metadata.reference().note_id != *note
                    || live.metadata.lifecycle() != Lifecycle::Trashed
                    || is_note_metadata_hidden(&live.metadata, true)
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                live.metadata.listing(scope.auth())?;
                corpus::admit_note_metadata_write(call, scope, &live.metadata).await?;
                call.record_note_metadata(&live.metadata)?;
                target_trashed = true;
            }
            Err(error) => return Err(error),
        }
        if let Some(alias) = alias {
            let current = match hydrated_alias {
                Some(found) => found,
                None => resolve_link_label(
                    call,
                    scope,
                    note,
                    alias.revision.clone(),
                    notarium_syntax::content_digest(&alias.title),
                    allow_trashed_replay,
                )
                .await?
                .ok_or(DomainError::ResourceNotFound)?,
            };
            let title = current
                .provenance
                .as_ref()
                .map(|metadata| metadata.title.trim());
            if title != Some(alias.title.as_str()) {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            let alias_project = current.metadata.current_project().map(|p| p.folder_id);
            let alias_class = current.metadata.current_class();
            if target_trashed {
                current.metadata.listing(scope.auth())?;
                corpus::admit_note_metadata_write(call, scope, &current.metadata).await?;
                call.record_note_metadata(&current.metadata)?;
            } else {
                corpus::note_metadata(call, scope, &current.metadata).await?;
                if !allow_trashed_replay && (alias_project != *project || alias_class != *class) {
                    return Err(invalid(ValidationReason::ScopeMismatch));
                }
            }
        }
    }
    Ok(())
}

async fn hydrate_journaled(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    journaled: JournaledLinkPlan,
    edge: &LinkArgs,
    replayed: bool,
) -> Result<(LinkPlan, Option<ContentDigest>), PortError> {
    let mut proof = None;
    let mut hydrated_alias = None;
    let relation = edge.relation.trim();
    if relation.is_empty() {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    let (source_class, _) = authorize_source(
        call,
        scope,
        &journaled.source,
        journaled.source_project.as_ref(),
        replayed,
    )
    .await?;
    let target = match journaled.target {
        JournaledTarget::Authored { name_digest } => {
            let raw = edge
                .to_title
                .as_deref()
                .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
            let name = authored_name(raw)?;
            if title_digest("notarium.link.authored-title.v1", name) != name_digest {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            Target::Authored {
                name: name.to_owned(),
            }
        }
        JournaledTarget::Stable {
            note,
            project,
            class,
            alias_revision,
            alias_title_digest,
        } => {
            let raw_to = edge
                .to
                .as_deref()
                .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
            if NoteId::parse(raw_to)? != note {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            let alias = match (alias_revision, alias_title_digest) {
                (Some(revision), Some(expected_digest)) => {
                    hydrated_alias =
                        resolve_link_label(call, scope, &note, revision, expected_digest, replayed)
                            .await?;
                    if let Some(found) = &hydrated_alias {
                        let title = found
                            .provenance
                            .as_ref()
                            .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?
                            .title
                            .trim();
                        Some(TargetAlias {
                            title: title.to_owned(),
                            revision: found.metadata.revision().clone(),
                        })
                    } else {
                        proof = Some(expected_digest);
                        None
                    }
                }
                (None, None) => None,
                _ => return Err(invalid(ValidationReason::SourceMismatch)),
            };
            Target::Stable {
                note,
                project,
                class,
                alias,
            }
        }
    };
    let plan = LinkPlan {
        scope: journaled.scope,
        source: journaled.source,
        source_class,
        source_project: journaled.source_project,
        expected_revision: journaled.expected_revision,
        relation: relation.to_owned(),
        target,
    };
    authorize_target(call, scope, &plan.target, replayed, hydrated_alias).await?;
    Ok((plan, proof))
}

const LINK_RECEIPT: &str = "notarium.mcp.link-receipt.v1";

async fn render(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    plan: &LinkPlan,
    committed: Committed<NoteRevision>,
) -> Result<Value, PortError> {
    let receipt_error = |error| {
        finish_commit_receipt_error(
            LINK_RECEIPT,
            committed.replayed,
            call.collapse_hidden(error),
        )
    };
    check_note_receipt(
        LINK_RECEIPT,
        scope.scope(),
        &plan.source,
        committed.receipt.scope(),
        &committed.value.note,
    )?;
    let exact_rev = committed.value.revision.clone();
    if call.is_in_app() {
        let confined = call
            .confine_post_write_scope(scope.clone())
            .await
            .map_err(receipt_error)?;
        let admit: Result<(), PortError> = async {
            let current = metadata_snapshot(
                call,
                &confined,
                &plan.source,
                Some(exact_rev.clone()),
                ReceiptSet::new([committed.receipt.clone()])?,
                true,
            )
            .await?;
            let post_confined = call.confine_post_write_scope(confined.clone()).await?;
            corpus::note_metadata(call, &post_confined, &current.metadata).await?;
            Ok(())
        }
        .await;
        match admit {
            Ok(()) => {}
            Err(error) if corpus::hidden(&error) => {
                return Ok(json!({"ok": true}));
            }
            Err(error) => return Err(receipt_error(error)),
        }
    }
    Ok(json!({"ok": true, "noteId": plan.source, "versionToken": exact_rev}))
}

async fn render_batch(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    committed_items: Vec<(usize, Prepared, Committed<NoteRevision>)>,
    results: &mut [Option<Value>],
) -> Result<(), PortError> {
    const LABEL: &str = "notarium.mcp.link-many-batch.v1";
    if committed_items.is_empty() {
        return Ok(());
    }
    let receipt_error = |error| {
        finish_commit_receipt_error(LABEL, !call.has_real_commit(), call.collapse_hidden(error))
    };
    let mismatch = || post_commit_error(LABEL, invalid(ValidationReason::SourceMismatch));
    for (_, prepared, committed) in &committed_items {
        check_note_receipt(
            LABEL,
            scope.scope(),
            &prepared.plan.source,
            committed.receipt.scope(),
            &committed.value.note,
        )?;
    }
    if call.is_in_app() {
        let confined = call
            .confine_post_write_scope(scope.clone())
            .await
            .map_err(receipt_error)?;
        let mut requests = Vec::with_capacity(committed_items.len());
        for (_, prepared, committed) in &committed_items {
            let receipts = ReceiptSet::new([committed.receipt.clone()])
                .map_err(|error| post_commit_error(LABEL, error.into()))?;
            requests.push(GetNote {
                note: prepared.plan.source.clone(),
                revision: Some(committed.value.revision.clone()),
                causal: CausalBasis::Exact(receipts),
            });
        }
        let metas = match call
            .registry
            .engine
            .get_note_metadata_batch(confined.clone(), requests)
            .await
        {
            Ok(metas) if metas.len() == committed_items.len() => metas,
            Ok(_) => return Err(mismatch()),
            Err(error) if corpus::hidden(&error) => vec![None; committed_items.len()],
            Err(error) => return Err(receipt_error(error)),
        };
        let confined = call
            .confine_post_write_scope(confined)
            .await
            .map_err(receipt_error)?;
        for ((index, prepared, committed), maybe_meta) in committed_items.into_iter().zip(metas) {
            let source = prepared.plan.source;
            if let Some(current) = maybe_meta {
                if current.reference().space_id != scope.scope().space_id
                    || current.reference().note_id != source
                    || current.revision() != &committed.value.revision
                {
                    return Err(mismatch());
                }
                if is_note_metadata_hidden(&current, true) {
                    return Err(receipt_error(DomainError::ResourceNotFound.into()));
                }
                match corpus::note_metadata(call, &confined, &current).await {
                    Ok(()) => {
                        results[index] = Some(json!({
                            "index": index,
                            "ok": true,
                            "noteId": source,
                            "versionToken": committed.value.revision,
                        }));
                        continue;
                    }
                    Err(error) if corpus::hidden(&error) => {}
                    Err(error) => return Err(receipt_error(error)),
                }
            }
            results[index] = Some(json!({"index": index, "ok": true}));
        }
    } else {
        for (index, prepared, committed) in committed_items {
            let exact_rev = committed.value.revision.clone();
            results[index] = Some(json!({
                "index": index,
                "ok": true,
                "noteId": prepared.plan.source,
                "versionToken": exact_rev,
            }));
        }
    }
    Ok(())
}

async fn single(call: &mut ToolCallContext<'_>, input: LinkInput) -> Result<Value, PortError> {
    let (journaled, replayed): (JournaledLinkPlan, bool) = call
        .journal_plan("link-route", || async {
            let source = NoteId::parse(&input.source)?;
            let plan = plan_link(call, source, &input.edge, true).await?;
            Ok(plan.to_journaled())
        })
        .await?;
    if journaled.expected_revision.is_none() || journaled.source != NoteId::parse(&input.source)? {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let scope = call.confined_space(journaled.scope.clone()).await?;
    call.authorize_space_write(&scope)?;
    let (plan, proof) = hydrate_journaled(call, &scope, journaled, &input.edge, replayed).await?;
    let identity = call.command_identity(&plan.scope, "link", 0);
    let writer = call.corpus_writer(scope).await?;
    let post_scope = call.post_write_scope(&writer)?;
    let committed = if let Some(digest) = proof {
        call.registry
            .engine
            .replay_note_write(
                writer,
                plan.proof_mutation(identity, digest, plan.expected_revision.clone()),
            )
            .await
            .and_then(|opt| opt.ok_or_else(|| DomainError::ResourceNotFound.into()))?
    } else {
        call.registry
            .engine
            .link(writer, plan.mutation(identity))
            .await?
    };
    call.mark_write_outcome(committed.replayed);
    render(call, &post_scope, &plan, committed).await
}

struct Prepared {
    ordinal: u16,
    proof: Option<ContentDigest>,
    plan: LinkPlan,
}

const LINKS_MANY_LABEL: &str = "notarium.mcp.link-many-batch.v1";

fn links_many_batch_error(call: &ToolCallContext<'_>, error: PortError) -> PortError {
    if call.has_committed() {
        finish_commit_receipt_error(
            LINKS_MANY_LABEL,
            !call.has_real_commit(),
            call.collapse_hidden(error),
        )
    } else {
        super::super::note_tools::batch_operational_error(LINKS_MANY_LABEL, error, false)
    }
}

async fn abort_links_many_batch(call: &ToolCallContext<'_>, error: PortError) -> PortError {
    if crate::mcp::should_abort_tentative_plans(&error) {
        call.abort_tentative_plans().await;
    }
    links_many_batch_error(call, error)
}

async fn many(call: &mut ToolCallContext<'_>, inputs: Vec<LinkInput>) -> Result<Value, PortError> {
    if let Some(pin) = call.auth.pinned_write_space() {
        let scope = super::super::session::space(call, pin).await?;
        scope.auth().authorize_space_write_static(pin)?;
    }
    let mut results = vec![None; inputs.len()];
    let mut batches = BTreeMap::<SpaceId, Vec<Prepared>>::new();
    let mut source_counts = BTreeMap::<String, usize>::new();
    for input in &inputs {
        *source_counts.entry(input.source.clone()).or_default() += 1;
    }
    let item_error =
        |error: &DomainError| PendingTaint::commits_on_error(&PortError::Domain(error.clone()));
    for (index, input) in inputs.into_iter().enumerate() {
        let ordinal = u16::try_from(index).map_err(|_| invalid(ValidationReason::InvalidLimit))?;
        let label = format!("link-route-{ordinal}");
        let observe_rev = source_counts.get(&input.source).copied().unwrap_or(0) == 1
            && input.edge.to_title.is_some();
        let planned = async {
            let (journaled, replayed): (JournaledLinkPlan, bool) = call
                .journal_plan(&label, || async {
                    let source = NoteId::parse(&input.source)?;
                    let plan = plan_link(call, source, &input.edge, observe_rev).await?;
                    Ok(plan.to_journaled())
                })
                .await?;
            if journaled.source != NoteId::parse(&input.source)?
                || journaled.expected_revision.is_some() != observe_rev
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
            let scope = call.confined_space(journaled.scope.clone()).await?;
            call.authorize_space_write(&scope)?;
            hydrate_journaled(call, &scope, journaled, &input.edge, replayed).await
        }
        .await;
        match planned {
            Ok((plan, proof)) => {
                batches
                    .entry(plan.scope.space_id.clone())
                    .or_default()
                    .push(Prepared {
                        ordinal,
                        plan,
                        proof,
                    });
            }
            Err(PortError::Domain(error)) if !call.egress_overflowed() && item_error(&error) => {
                call.abort_tentative_key(call.command_key(&label, 0)).await;
                let code = call.batch_domain_error_code(&error);
                results[index] = Some(json!({"index": index, "ok": false, "error": code}));
            }
            Err(error) => return Err(call.collapse_hidden(error)),
        }
    }
    while let Some((_, batch)) = batches.pop_first() {
        let (scope, mut post_scope) = match call.confined_space(batch[0].plan.scope.clone()).await {
            Ok(scope) => {
                let post_scope = scope.clone();
                (scope, post_scope)
            }
            Err(PortError::Domain(error)) if item_error(&error) => {
                let port_error = PortError::Domain(error.clone());
                let should_abort = super::super::should_abort_tentative_plans(&port_error);
                let code = call.batch_domain_error_code(&error);
                for prepared in batch {
                    if should_abort {
                        call.abort_tentative_key(
                            call.command_key(&format!("link-route-{}", prepared.ordinal), 0),
                        )
                        .await;
                    }
                    let index = usize::from(prepared.ordinal);
                    results[index] = Some(json!({"index": index, "ok": false, "error": code}));
                }
                continue;
            }
            Err(error) => return Err(abort_links_many_batch(call, error).await),
        };
        let mut outcomes: Vec<Option<Result<Committed<NoteRevision>, DomainError>>> =
            vec![None; batch.len()];
        let mut live_positions = Vec::new();
        let mut mutations = Vec::new();
        let mut writer_error: Option<DomainError> = None;
        for (pos, prepared) in batch.iter().enumerate() {
            if let Err(error) = scope.scope().check(&prepared.plan.scope) {
                if !item_error(&error) {
                    return Err(abort_links_many_batch(call, error.into()).await);
                }
                outcomes[pos] = Some(Err(error));
                continue;
            }
            let identity = call.command_identity(&prepared.plan.scope, "link", prepared.ordinal);
            if let Some(digest) = prepared.proof {
                if let Some(error) = &writer_error {
                    outcomes[pos] = Some(Err(error.clone()));
                    continue;
                }
                let route_key = call.command_key(&format!("link-route-{}", prepared.ordinal), 0);
                let writer = match call.corpus_writer(scope.clone()).await {
                    Ok(writer) => writer,
                    Err(PortError::Domain(error)) if item_error(&error) => {
                        writer_error = Some(error.clone());
                        outcomes[pos] = Some(Err(error));
                        continue;
                    }
                    Err(error) => return Err(abort_links_many_batch(call, error).await),
                };
                post_scope = call
                    .post_write_scope(&writer)
                    .map_err(|err| links_many_batch_error(call, err))?;
                let replayed = match call
                    .registry
                    .engine
                    .replay_note_write(
                        writer,
                        prepared.plan.proof_mutation(
                            identity,
                            digest,
                            prepared.plan.expected_revision.clone(),
                        ),
                    )
                    .await
                {
                    Ok(Some(committed)) => {
                        call.mark_batch_item_outcome(&route_key, committed.replayed);
                        Ok(committed)
                    }
                    Ok(None) => Err(DomainError::ResourceNotFound),
                    Err(PortError::Domain(error)) if item_error(&error) => Err(error),
                    Err(error) => return Err(abort_links_many_batch(call, error).await),
                };
                outcomes[pos] = Some(replayed);
            } else {
                live_positions.push(pos);
                mutations.push(prepared.plan.mutation(identity));
            }
        }
        if !mutations.is_empty() {
            let writer = if let Some(error) = &writer_error {
                for pos in &live_positions {
                    outcomes[*pos] = Some(Err(error.clone()));
                }
                None
            } else {
                match call.corpus_writer(scope.clone()).await {
                    Ok(writer) => Some(writer),
                    Err(PortError::Domain(error)) if item_error(&error) => {
                        for pos in &live_positions {
                            outcomes[*pos] = Some(Err(error.clone()));
                        }
                        None
                    }
                    Err(error) => return Err(abort_links_many_batch(call, error).await),
                }
            };
            if let Some(writer) = writer {
                post_scope = call
                    .post_write_scope(&writer)
                    .map_err(|err| links_many_batch_error(call, err))?;
                match call
                    .registry
                    .engine
                    .link_many(writer, LinkBatch { items: mutations })
                    .await
                {
                    Ok(response) => {
                        if response.items.len() != live_positions.len() {
                            for (&pos, outcome) in live_positions.iter().zip(&response.items) {
                                let route_key = call
                                    .command_key(&format!("link-route-{}", batch[pos].ordinal), 0);
                                match outcome {
                                    Ok(item) => {
                                        call.mark_batch_item_outcome(&route_key, item.replayed)
                                    }
                                    Err(error)
                                        if crate::mcp::should_abort_tentative_plans(
                                            &PortError::Domain(error.clone()),
                                        ) =>
                                    {
                                        call.abort_tentative_key(route_key).await;
                                    }
                                    Err(_) => {}
                                }
                            }
                            return Err(post_commit_error(
                                LINKS_MANY_LABEL,
                                invalid(ValidationReason::SourceMismatch),
                            ));
                        }
                        for (pos, item) in live_positions.into_iter().zip(response.items) {
                            outcomes[pos] = Some(item);
                        }
                    }
                    Err(PortError::Domain(error)) if item_error(&error) => {
                        // Preserve proof replays when only the live mutations failed.
                        for pos in live_positions {
                            outcomes[pos] = Some(Err(error.clone()));
                        }
                    }
                    Err(error) => return Err(abort_links_many_batch(call, error).await),
                }
            }
        }
        let items = outcomes
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                post_commit_error(LINKS_MANY_LABEL, invalid(ValidationReason::SourceMismatch))
            })?;
        // Finalize every item's tentative dedup state before performing
        // response-rendering reads so a deadline/error while rendering one
        // committed item cannot strand another failed item's tentative route.
        let mut committed_items = Vec::with_capacity(batch.len());
        let mut failure = None;
        for (prepared, outcome) in batch.into_iter().zip(items) {
            let route_key = call.command_key(&format!("link-route-{}", prepared.ordinal), 0);
            let index = usize::from(prepared.ordinal);
            match outcome {
                Ok(committed) => {
                    call.mark_batch_item_outcome(&route_key, committed.replayed);
                    committed_items.push((index, prepared, committed));
                }
                Err(error) => {
                    if crate::mcp::should_abort_tentative_plans(&PortError::Domain(error.clone())) {
                        call.abort_tentative_key(route_key).await;
                    }
                    if !item_error(&error) {
                        failure.get_or_insert(PortError::Domain(error));
                        continue;
                    }
                    let code = call.batch_domain_error_code(&error);
                    results[index] = Some(json!({
                        "index": index,
                        "ok": false,
                        "error": code,
                    }));
                }
            }
        }
        if let Some(error) = failure {
            return Err(abort_links_many_batch(call, error).await);
        }
        Box::pin(render_batch(
            call,
            &post_scope,
            committed_items,
            &mut results,
        ))
        .await?;
    }
    let results = results
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    Ok(json!({ "results": results }))
}

pub(super) async fn handle(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    args: Value,
) -> Result<Value, PortError> {
    match name {
        ToolName::Link => Box::pin(single(call, decode(args)?)).await,
        ToolName::LinkMany => Box::pin(many(call, decode::<LinkManyInput>(args)?.links)).await,
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_keeps_valid_items_when_another_source_id_is_malformed() {
        let source = NoteId::from_bytes([1; 16]);
        let batch: LinkManyInput = decode(json!({
            "links": [
                {"from": "nt_bad", "relation": "related", "toTitle": "Later note"},
                {"from": source, "relation": "related", "toTitle": "Later note"}
            ],
        }))
        .unwrap();
        assert!(NoteId::parse(&batch.links[0].source).is_err());
        assert_eq!(NoteId::parse(&batch.links[1].source).unwrap(), source);
    }

    #[test]
    fn stable_link_labels_accept_a_full_title_and_omit_invalid_markup() {
        use notarium_syntax::extract::validate_link_label;
        let title = "é".repeat(notarium_core::document::MAX_NOTE_TITLE_BYTES / 2);
        assert_eq!(validate_link_label(&title).unwrap(), title);
        let target = NoteId::from_bytes([2; 16]);
        assert_eq!(
            format_link_line(
                "related",
                &LinkTarget::Note(target.clone()),
                validate_link_label("A|B").ok()
            )
            .unwrap(),
            format!("- related: [[{target}]]\n"),
        );
    }

    #[test]
    fn formats_stable_alias_and_title_only_targets() {
        let note = NoteId::from_bytes([1; 16]);
        assert_eq!(
            format_link_line("relates", &LinkTarget::Note(note.clone()), Some("Proof")).unwrap(),
            format!("- relates: [[{note}|Proof]]\n"),
        );
        assert_eq!(
            format_link_line(
                "relates",
                &LinkTarget::AuthoredName("A later note".into()),
                None
            )
            .unwrap(),
            "- relates: [[A later note]]\n",
        );
        assert_eq!(authored_name("Architecture").unwrap(), "Architecture");
        for invalid in [
            note.to_string(),
            FolderId::from_bytes([9; 16]).to_string(),
            "../Other".into(),
            "A\nB".into(),
        ] {
            assert!(authored_name(&invalid).is_err());
        }
    }

    #[test]
    fn journaled_link_plan_is_content_free() {
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([1; 16]),
            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([2; 16]),
        };
        let source = NoteId::from_bytes([3; 16]);
        let target = NoteId::from_bytes([4; 16]);
        let rev = RevisionId::from_bytes([5; 16]);

        let stable = LinkPlan {
            scope: scope.clone(),
            source: source.clone(),
            source_class: DocClass::UserDoc,
            source_project: None,
            expected_revision: Some(rev.clone()),
            relation: "secret_relation".into(),
            target: Target::Stable {
                note: target,
                class: DocClass::UserDoc,
                project: None,
                alias: Some(TargetAlias {
                    title: "Confidential Target Title".into(),
                    revision: rev,
                }),
            },
        };
        let encoded_stable = serde_json::to_string(&stable.to_journaled()).unwrap();
        assert!(!encoded_stable.contains("secret_relation"));
        assert!(!encoded_stable.contains("Confidential Target Title"));

        let authored = LinkPlan {
            scope,
            source,
            source_class: DocClass::UserDoc,
            source_project: None,
            expected_revision: None,
            relation: "secret_relation".into(),
            target: Target::Authored {
                name: "Confidential Forward Title".into(),
            },
        };
        let encoded_authored = serde_json::to_string(&authored.to_journaled()).unwrap();
        assert!(!encoded_authored.contains("secret_relation"));
        assert!(!encoded_authored.contains("Confidential Forward Title"));
    }
}
