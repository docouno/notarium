mod proposal;

pub(in super::super) use proposal::{
    ProposalLink, apply_links, describe_links, is_valid_link_item, plan_links,
    validate_link_proposal_input,
};

use std::collections::{BTreeMap, BTreeSet};

use notarium_core::{
    DomainError,
    auth::PendingTaint,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId, SpaceId},
    model::{HistoryScope, Lifecycle},
    ports::{
        BranchEgressScope, Committed, GetNote, Link, LinkBatch, LinkTarget, Mutation,
        NoteMetadataSnapshot, NoteRevision, Preconditions, SpaceContext,
    },
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{
    ToolCallContext, ToolName, corpus, decode, derive_digest, invalid,
    note_tools::{
        check_note_receipt, finish_commit_receipt_error, is_note_metadata_hidden,
        post_commit_error, preload_hidden_note_containers, requires_note_origin_only,
        witness_hidden_note_container,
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
pub(in super::super) struct LinkPlan {
    pub scope: HistoryScope,
    pub source: NoteId,
    source_class: DocClass,
    source_project: Option<FolderId>,
    pub expected_revision: Option<RevisionId>,
    relation: String,
    target: Target,
}

#[derive(Clone, Deserialize, Serialize)]
enum Target {
    Stable {
        note: NoteId,
        project: Option<FolderId>,
        class: DocClass,
        alias: Option<TargetAlias>,
    },
    Authored {
        name: String,
    },
}

#[derive(Clone, Deserialize, Serialize)]
struct TargetAlias {
    title: String,
    revision: RevisionId,
}

/// Content-free plan persisted in `control.mcp_dedup` for direct `link` and
/// `link_many` retries. User strings (`relation`, target titles) stay out of
/// the control journal and are re-bound via digests from the caller arguments
/// and canonical metadata on execution/replay.
#[derive(Clone, Deserialize, Serialize)]
struct JournaledLinkPlan {
    scope: HistoryScope,
    source: NoteId,
    source_project: Option<FolderId>,
    expected_revision: Option<RevisionId>,
    target: JournaledTarget,
}

#[derive(Clone, Deserialize, Serialize)]
enum JournaledTarget {
    Stable {
        note: NoteId,
        project: Option<FolderId>,
        class: DocClass,
        alias_revision: Option<RevisionId>,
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
    if super::super::note_tools::is_note_metadata_hidden(&found.metadata, allow_trashed) {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(found)
}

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
pub(in super::super) async fn plan_link(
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
    super::super::note_tools::authorize_note_write_with_witness(
        &scope,
        &note.facts,
        provider_ctx.is_some(),
        check,
        check_scope,
        &source,
        None,
    )
    .await?;
    let provider = provider_ctx.map(|(p, _)| p);
    let pre_resolve = check.egress_checkpoint();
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
            if check.is_in_app() {
                check.rollback_egress(pre_resolve.clone());
                let witness: Result<(), PortError> = async {
                    corpus::note_metadata(check, check_scope, &snap.metadata)
                        .await
                        .map_err(|err| check.collapse_hidden(err))?;
                    if project_changed {
                        corpus::witness_space_metadata(check, check_scope)
                            .map_err(|err| check.collapse_hidden(err))?;
                    }
                    Ok(())
                }
                .await;
                if let Err(err) = witness {
                    check.rollback_uncommitted_hidden(pre_resolve, &err);
                    return Err(err);
                }
            }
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
                corpus::record_note_origin_by_id(check, check_scope, &source)
                    .await
                    .map_err(|err| check.collapse_hidden(err))?;
                return Err(invalid(ValidationReason::InvalidQuery));
            }
        }
        Target::Stable { .. } => (),
    }
    if let Some((provider, provider_scope)) = provider_ctx
        && source_snapshot.is_some()
    {
        corpus::record_note_origin_by_id(provider, provider_scope, &source)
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
) -> Result<DocClass, PortError> {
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
        || super::super::note_tools::is_note_metadata_hidden(&observed.metadata, true)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    observed.metadata.listing(scope.auth())?;
    corpus::admit_note_metadata_write(call, scope, &observed.metadata).await?;
    super::super::note_tools::authorize_metadata_note_write_with_witness(
        call, scope, note, &observed,
    )
    .await?;
    Ok(observed.metadata.class())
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
    plan_checkpoint: Option<&BranchEgressScope>,
) -> Result<DocClass, PortError> {
    call.authorize_space_write(scope)?;
    match corpus::note_in_space_preflight(call, scope, source_id).await {
        Ok(source) => {
            corpus::admit_note_write(call, scope, &source).await?;
            super::super::note_tools::authorize_note_write_with_witness(
                scope,
                &source.facts,
                false,
                call,
                scope,
                source_id,
                None,
            )
            .await?;
            if !allow_trashed_replay && source.facts.project.as_ref() != source_project {
                if call.is_in_app() {
                    if let Some(checkpoint) = plan_checkpoint {
                        call.rollback_egress(checkpoint.clone());
                    }
                    let witness: Result<(), PortError> = async {
                        corpus::record_note_origin_by_id(call, scope, source_id)
                            .await
                            .map_err(|err| call.collapse_hidden(err))?;
                        corpus::witness_space_metadata(call, scope)
                            .map_err(|err| call.collapse_hidden(err))?;
                        Ok(())
                    }
                    .await;
                    if let Err(err) = witness {
                        if let Some(checkpoint) = plan_checkpoint {
                            call.rollback_uncommitted_hidden(checkpoint.clone(), &err);
                        }
                        return Err(err);
                    }
                }
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            Ok(source.facts.class)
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
    source_id: &NoteId,
    target: &Target,
    allow_trashed_replay: bool,
    hydrated_alias: Option<NoteMetadataSnapshot>,
    plan_checkpoint: Option<&BranchEgressScope>,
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
                if !allow_trashed_replay
                    && (target_note.facts.project != *project || target_note.facts.class != *class)
                {
                    if call.is_in_app() {
                        // Drop the stale pre-move target witness recorded during planning
                        // so exact live witness verification never sees two projects for `note`,
                        // while preserving both source and live target class/origin witnesses.
                        if let Some(checkpoint) = plan_checkpoint {
                            call.rollback_egress(checkpoint.clone());
                        }
                        let project_changed = target_note.facts.project != *project;
                        let witness: Result<(), PortError> = async {
                            corpus::record_note_origin_by_id(call, scope, source_id)
                                .await
                                .map_err(|err| call.collapse_hidden(err))?;
                            corpus::record_note_origin_by_id(call, scope, note)
                                .await
                                .map_err(|err| call.collapse_hidden(err))?;
                            if project_changed {
                                corpus::witness_space_metadata(call, scope)
                                    .map_err(|err| call.collapse_hidden(err))?;
                            }
                            Ok(())
                        }
                        .await;
                        if let Err(err) = witness {
                            if let Some(checkpoint) = plan_checkpoint {
                                call.rollback_uncommitted_hidden(checkpoint.clone(), &err);
                            }
                            return Err(err);
                        }
                    }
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
                    || super::super::note_tools::is_note_metadata_hidden(&live.metadata, true)
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                live.metadata.listing(scope.auth())?;
                corpus::admit_note_metadata_write(call, scope, &live.metadata).await?;
                if call.is_in_app() {
                    witness_hidden_note_container(call, scope, &live.metadata).await?;
                }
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
            if target_trashed {
                current.metadata.listing(scope.auth())?;
                corpus::admit_note_metadata_write(call, scope, &current.metadata).await?;
            } else {
                corpus::note_metadata(call, scope, &current.metadata).await?;
            }
        } else if !target_trashed {
            corpus::record_note_origin_by_id(call, scope, note).await?;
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
    plan_checkpoint: &BranchEgressScope,
) -> Result<(LinkPlan, Option<ContentDigest>), PortError> {
    let mut proof = None;
    let mut hydrated_alias = None;
    let relation = edge.relation.trim();
    if relation.is_empty() {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    let source_class = authorize_source(
        call,
        scope,
        &journaled.source,
        journaled.source_project.as_ref(),
        replayed,
        Some(plan_checkpoint),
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
    authorize_target(
        call,
        scope,
        &plan.source,
        &plan.target,
        replayed,
        hydrated_alias,
        Some(plan_checkpoint),
    )
    .await?;
    Ok((plan, proof))
}

const LINK_RECEIPT: &str = "notarium.mcp.link-receipt.v1";

fn plan_allowed_post_write(scope: &SpaceContext, plan: &LinkPlan) -> bool {
    let space_id = &scope.scope().space_id;
    let Some(grant) = scope.auth().spaces().get(space_id) else {
        return false;
    };
    let source_class_ok = grant.read_classes.contains(&plan.source_class);
    let source_project_ok = match &plan.source_project {
        Some(project) => scope.auth().can_access_project(space_id, project),
        None => scope.auth().can_access_space_wide(space_id),
    };
    let target_ok = match &plan.target {
        Target::Stable { project, class, .. } => {
            grant.read_classes.contains(class)
                && match project {
                    Some(project) => scope.auth().can_access_project(space_id, project),
                    None => scope.auth().can_access_space_wide(space_id),
                }
        }
        Target::Authored { .. } => true,
    };
    source_class_ok && source_project_ok && target_ok
}

async fn render(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    plan: &LinkPlan,
    committed: Committed<NoteRevision>,
    pre_commit: BranchEgressScope,
) -> Result<Value, PortError> {
    let receipt_error = |error| {
        let mapped = finish_commit_receipt_error(LINK_RECEIPT, committed.replayed, error);
        call.rollback_uncommitted_hidden(pre_commit.clone(), &mapped);
        mapped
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
        if !plan_allowed_post_write(&confined, plan) {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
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
            corpus::note_metadata(call, &confined, &current.metadata).await?;
            Ok(())
        }
        .await;
        if let Err(error) = admit {
            if corpus::hidden(&error) {
                super::super::note_tools::witness_hidden_note_receipt(
                    call,
                    &confined,
                    &plan.source,
                    &committed,
                )
                .await
                .map_err(receipt_error)?;
                return Ok(json!({"ok": true}));
            }
            return Err(receipt_error(error));
        }
    }
    Ok(json!({"ok": true, "noteId": plan.source, "versionToken": exact_rev}))
}

async fn render_batch(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    committed_items: Vec<(usize, Prepared, Committed<NoteRevision>)>,
    results: &mut [Option<Value>],
    plan_checkpoint: &BranchEgressScope,
) -> Result<(), PortError> {
    const LABEL: &str = "notarium.mcp.link-many-batch.v1";
    if committed_items.is_empty() {
        return Ok(());
    }
    let receipt_error = |error| {
        let mapped = finish_commit_receipt_error(LABEL, !call.has_real_commit(), error);
        call.rollback_uncommitted_hidden(plan_checkpoint.clone(), &mapped);
        mapped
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
    let mut committed_egress = BranchEgressScope::default();
    for (_, prepared, _) in &committed_items {
        committed_egress.merge_from(&prepared.egress);
    }
    if call.is_in_app() {
        let confined = call
            .confine_post_write_scope(scope.clone())
            .await
            .map_err(receipt_error)?;
        if committed_items
            .iter()
            .any(|(_, prepared, _)| !plan_allowed_post_write(&confined, &prepared.plan))
        {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        let mut requests = Vec::with_capacity(committed_items.len());
        let mut target_receipts: BTreeMap<NoteId, ReceiptSet> = BTreeMap::new();
        let mut planned_target_projects: BTreeMap<NoteId, Option<FolderId>> = BTreeMap::new();
        for (_, prepared, committed) in &committed_items {
            let receipts = ReceiptSet::new([committed.receipt.clone()])
                .map_err(|error| post_commit_error(LABEL, error.into()))?;
            requests.push(GetNote {
                note: prepared.plan.source.clone(),
                revision: Some(committed.value.revision.clone()),
                causal: CausalBasis::Exact(receipts.clone()),
            });
            if let Target::Stable { note, project, .. } = &prepared.plan.target {
                target_receipts.entry(note.clone()).or_insert(receipts);
                planned_target_projects
                    .entry(note.clone())
                    .or_insert_with(|| project.clone());
            }
        }
        let mut witnessed_targets: BTreeMap<NoteId, Option<FolderId>> = BTreeMap::new();
        if !target_receipts.is_empty() {
            let target_ids: Vec<NoteId> = target_receipts.keys().cloned().collect();
            let target_requests: Vec<GetNote> = target_receipts
                .into_iter()
                .map(|(note, receipts)| GetNote {
                    note,
                    revision: None,
                    causal: CausalBasis::Exact(receipts),
                })
                .collect();
            match call
                .registry
                .engine
                .get_note_metadata_batch(confined.clone(), target_requests)
                .await
            {
                Ok(target_metas) => {
                    if target_metas.len() != target_ids.len() {
                        return Err(mismatch());
                    }
                    for (target_id, maybe_meta) in target_ids.into_iter().zip(target_metas) {
                        let Some(current) = maybe_meta else {
                            continue;
                        };
                        if current.reference().space_id != scope.scope().space_id
                            || current.reference().note_id != target_id
                        {
                            return Err(mismatch());
                        }
                        if is_note_metadata_hidden(&current, true) {
                            continue;
                        }
                        match corpus::note_metadata(call, &confined, &current).await {
                            Ok(()) => {
                                let live_project = current.current_project().map(|p| p.folder_id);
                                witnessed_targets.insert(target_id, live_project);
                            }
                            Err(error) if corpus::hidden(&error) => {
                                tracing::debug!(
                                    code = error.code(),
                                    "link batch target metadata unavailable"
                                );
                            }
                            Err(error) => {
                                return Err(receipt_error(error));
                            }
                        }
                    }
                }
                Err(error) if corpus::hidden(&error) => {
                    tracing::debug!(
                        code = error.code(),
                        "link batch target metadata unavailable"
                    );
                }
                Err(error) => {
                    return Err(receipt_error(error));
                }
            }
        }
        let mut target_drifted = false;
        for (target_id, planned_project) in &planned_target_projects {
            if let Some(live_project) = witnessed_targets.get(target_id)
                && live_project != planned_project
            {
                target_drifted = true;
            }
        }
        if target_drifted {
            corpus::witness_space_metadata(call, &confined).map_err(receipt_error)?;
        }
        // Strip pre-write target note witnesses from `committed_egress`: live targets
        // were just re-witnessed above (avoiding stale pre-move `SourceMismatch`), and
        // hidden/trashed targets are witnessed via their container rather than a dead note.
        if !planned_target_projects.is_empty() {
            committed_egress.notes.retain(|witness| {
                !planned_target_projects.contains_key(&witness.reference.note_id)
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
        let mut hidden_sources = Vec::new();
        let mut fallback_requests = Vec::new();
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
                let target_ok = match &prepared.plan.target {
                    Target::Stable { note, .. } => witnessed_targets.contains_key(note),
                    Target::Authored { .. } => true,
                };
                if target_ok {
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
                hidden_sources.push(current);
            } else {
                fallback_requests.push(GetNote {
                    note: source,
                    revision: None,
                    causal: CausalBasis::Exact(
                        ReceiptSet::new([committed.receipt])
                            .map_err(|error| post_commit_error(LABEL, error.into()))?,
                    ),
                });
            }
            results[index] = Some(json!({"index": index, "ok": true}));
        }
        // Exact revisions already carry current placement. Only missing rows need a head read.
        if !fallback_requests.is_empty() {
            let sources: Vec<_> = fallback_requests
                .iter()
                .map(|req| req.note.clone())
                .collect();
            let heads = call
                .registry
                .engine
                .get_note_metadata_batch(confined.clone(), fallback_requests)
                .await
                .map_err(receipt_error)?;
            if heads.len() != sources.len() {
                return Err(mismatch());
            }
            for (source, head) in sources.into_iter().zip(heads) {
                let current =
                    head.ok_or_else(|| receipt_error(DomainError::ResourceNotFound.into()))?;
                if current.reference().space_id != scope.scope().space_id
                    || current.reference().note_id != source
                {
                    return Err(mismatch());
                }
                if is_note_metadata_hidden(&current, true) {
                    return Err(receipt_error(DomainError::ResourceNotFound.into()));
                }
                hidden_sources.push(current);
            }
        }
        if !hidden_sources.is_empty() {
            preload_hidden_note_containers(call, &confined, &hidden_sources)
                .await
                .map_err(receipt_error)?;
            for current in hidden_sources {
                witness_hidden_note_container(call, &confined, &current)
                    .await
                    .map_err(receipt_error)?;
            }
        }
        call.merge_egress(committed_egress).map_err(receipt_error)?;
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
    let pre_commit = call.egress_checkpoint();
    let prepared: Result<_, PortError> = async {
        let (journaled, replayed): (JournaledLinkPlan, bool) = call
            .journal_plan("link-route", || async {
                let source = NoteId::parse(&input.source)?;
                let plan = plan_link(call, source, &input.edge, true).await?;
                Ok(plan.to_journaled())
            })
            .await?;
        let scope = call.confined_space(journaled.scope.clone()).await?;
        let (plan, proof) =
            hydrate_journaled(call, &scope, journaled, &input.edge, replayed, &pre_commit).await?;
        let identity = call.command_identity(&plan.scope, "link", 0);
        let writer = call.corpus_writer(scope).await?;
        let post_scope = call.post_write_scope(&writer)?;
        Ok((plan, proof, identity, writer, post_scope))
    }
    .await;
    let (plan, proof, identity, writer, post_scope) = match prepared {
        Ok(tuple) => tuple,
        Err(error) => {
            call.rollback_uncommitted_hidden(pre_commit, &error);
            return Err(error);
        }
    };
    let committed = match if let Some(digest) = proof {
        call.registry
            .engine
            .replay_note_write(
                writer,
                plan.proof_mutation(identity, digest, plan.expected_revision.clone()),
            )
            .await
            .and_then(|opt| opt.ok_or_else(|| DomainError::ResourceNotFound.into()))
    } else {
        call.registry
            .engine
            .link(writer, plan.mutation(identity))
            .await
    } {
        Ok(committed) => committed,
        Err(error) => {
            if corpus::provider_hidden(&error) {
                let collapsed = call.collapse_hidden(error);
                call.rollback_uncommitted_hidden(pre_commit, &collapsed);
                return Err(collapsed);
            }
            let witness: Result<(), PortError> = async {
                if call.is_in_app() && PendingTaint::commits_on_error(&error) {
                    let confined = call
                        .confine_post_write_scope(post_scope.clone())
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                    if !plan_allowed_post_write(&confined, &plan) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                }
                super::super::note_tools::witness_commit_note_error(
                    call,
                    &post_scope,
                    &plan.source,
                    plan.source_class,
                    plan.source_project.as_ref(),
                    &error,
                    None,
                )
                .await
            }
            .await;
            if let Err(err) = witness {
                call.rollback_uncommitted_hidden(pre_commit, &err);
                return Err(err);
            }
            return Err(error);
        }
    };
    call.mark_write_outcome(committed.replayed);
    render(call, &post_scope, &plan, committed, pre_commit).await
}

struct Prepared {
    ordinal: u16,
    proof: Option<ContentDigest>,
    plan: LinkPlan,
    egress: BranchEgressScope,
}

async fn witness_failed_origins(
    call: &ToolCallContext<'_>,
    confined: &SpaceContext,
    sources: BTreeSet<NoteId>,
) -> Result<BTreeSet<NoteId>, PortError> {
    let mut admitted = BTreeSet::new();
    if sources.is_empty() {
        return Ok(admitted);
    }
    let requests = sources
        .iter()
        .map(|source| GetNote {
            note: source.clone(),
            revision: None,
            causal: CausalBasis::Await(Default::default()),
        })
        .collect();
    let metadata = call
        .registry
        .engine
        .get_note_metadata_batch(confined.with_preflight_taint(), requests)
        .await?;
    if metadata.len() != sources.len() {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    for (source, current) in sources.into_iter().zip(metadata) {
        let Some(current) = current else { continue };
        if current.reference().space_id != confined.scope().space_id
            || current.reference().note_id != source
        {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        match corpus::note_metadata(call, confined, &current).await {
            Ok(()) => {
                admitted.insert(source);
            }
            Err(error) if corpus::hidden(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(admitted)
}

async fn witness_failed_readonly(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    confined: &SpaceContext,
    sources: BTreeSet<NoteId>,
) -> Result<(BTreeSet<NoteId>, SpaceContext), PortError> {
    let mut admitted = BTreeSet::new();
    if sources.is_empty() {
        return Ok((admitted, confined.clone()));
    }
    let requests = sources
        .iter()
        .map(|source| GetNote {
            note: source.clone(),
            revision: None,
            causal: CausalBasis::Await(Default::default()),
        })
        .collect();
    let metadata = call
        .registry
        .engine
        .get_note_metadata_batch(confined.with_preflight_taint(), requests)
        .await?;
    if metadata.len() != sources.len() {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    // Consent can change while the rejected batch's metadata read is in flight.
    let post_confined = call.confine_post_write_scope(scope.clone()).await?;
    let mut hidden_trashed = Vec::new();
    for (source, current) in sources.into_iter().zip(metadata) {
        let Some(current) = current else { continue };
        if current.reference().space_id != post_confined.scope().space_id
            || current.reference().note_id != source
        {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        if current
            .authorize_current_space_write(post_confined.auth())
            .is_err()
        {
            match corpus::admit_note_metadata_write(call, &post_confined, &current).await {
                Ok(()) => {
                    admitted.insert(source);
                }
                Err(error) if corpus::hidden(&error) => {}
                Err(error) => return Err(error),
            }
            continue;
        }
        match corpus::note_metadata(call, &post_confined, &current).await {
            Ok(()) => {
                admitted.insert(source);
            }
            Err(error)
                if corpus::hidden(&error)
                    && (current.lifecycle() == Lifecycle::Trashed
                        || current.current_lifecycle() == Lifecycle::Trashed) =>
            {
                match corpus::admit_note_metadata_write(call, &post_confined, &current).await {
                    Ok(()) if current.can_view(post_confined.auth()).is_ok() => {
                        hidden_trashed.push((source, current));
                    }
                    Ok(()) => {}
                    Err(err) if corpus::hidden(&err) => {}
                    Err(err) => return Err(err),
                }
            }
            Err(error) if corpus::hidden(&error) => {}
            Err(error) => return Err(error),
        }
    }
    if !hidden_trashed.is_empty() {
        let metas: Vec<_> = hidden_trashed
            .iter()
            .map(|(_, meta)| meta.clone())
            .collect();
        match preload_hidden_note_containers(call, &post_confined, &metas).await {
            Ok(()) => {}
            Err(error) if corpus::hidden(&error) => {}
            Err(error) => return Err(error),
        }
        for (source, current) in hidden_trashed {
            match witness_hidden_note_container(call, &post_confined, &current).await {
                Ok(_) => {
                    admitted.insert(source);
                }
                Err(error) if corpus::hidden(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok((admitted, post_confined))
}

async fn many(call: &mut ToolCallContext<'_>, inputs: Vec<LinkInput>) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.link-many-batch.v1";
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
    let item_error = |error: &DomainError| {
        !matches!(error, DomainError::AuthenticationFailed)
            && PendingTaint::commits_on_error(&PortError::Domain(error.clone()))
    };
    let plan_checkpoint = call.egress_checkpoint();
    for (index, input) in inputs.into_iter().enumerate() {
        let ordinal = u16::try_from(index).map_err(|_| invalid(ValidationReason::InvalidLimit))?;
        let label = format!("link-route-{ordinal}");
        let observe_rev = source_counts.get(&input.source).copied().unwrap_or(0) == 1
            && input.edge.to_title.is_some();
        let item_checkpoint = call.egress_checkpoint();
        let planned = async {
            let (journaled, replayed): (JournaledLinkPlan, bool) = call
                .journal_plan(&label, || async {
                    let source = NoteId::parse(&input.source)?;
                    let plan = plan_link(call, source, &input.edge, observe_rev).await?;
                    Ok(plan.to_journaled())
                })
                .await?;
            let scope = call.confined_space(journaled.scope.clone()).await?;
            let (plan, proof) = hydrate_journaled(
                call,
                &scope,
                journaled,
                &input.edge,
                replayed,
                &item_checkpoint,
            )
            .await?;
            Ok::<_, PortError>((plan, proof))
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
                        egress: call.take_egress_since(item_checkpoint),
                    });
            }
            Err(PortError::Domain(error)) if !call.egress_overflowed() && item_error(&error) => {
                if corpus::provider_hidden(&PortError::Domain(error.clone())) {
                    let _ = call.take_egress_since(item_checkpoint);
                }
                call.abort_tentative_key(call.command_key(&label, 0)).await;
                results[index] = Some(json!({"index": index, "ok": false, "error": error.code()}));
            }
            Err(error) => {
                if call.egress_overflowed() {
                    call.rollback_egress(plan_checkpoint);
                } else if PendingTaint::commits_on_error(&error) {
                    for ready in batches.into_values().flatten() {
                        call.merge_egress(ready.egress)?;
                    }
                }
                return Err(error);
            }
        }
    }
    let mut any_failed_confined_none = false;
    while let Some((_, batch)) = batches.pop_first() {
        let batch_error = |error| {
            if call.has_committed() {
                finish_commit_receipt_error(LABEL, !call.has_real_commit(), error)
            } else {
                super::super::note_tools::batch_operational_error(LABEL, error, false)
            }
        };
        let abort = |error: PortError, current: &[Prepared]| {
            if !call.egress_overflowed() && PendingTaint::commits_on_error(&error) {
                for ready in current.iter().chain(batches.values().flatten()) {
                    if let Err(overflow) = call.merge_egress(ready.egress.clone()) {
                        return batch_error(overflow);
                    }
                }
            }
            batch_error(error)
        };
        let (scope, mut post_scope) = match async {
            let scope = call.confined_space(batch[0].plan.scope.clone()).await?;
            let post_scope = call.post_write_scope(&scope)?;
            Ok::<_, PortError>((scope, post_scope))
        }
        .await
        {
            Ok(pair) => pair,
            Err(PortError::Domain(error)) if item_error(&error) => {
                let hidden = corpus::provider_hidden(&PortError::Domain(error.clone()));
                for prepared in batch {
                    if !hidden && !call.is_in_app() {
                        call.merge_egress(prepared.egress).map_err(batch_error)?;
                    }
                    call.abort_tentative_key(
                        call.command_key(&format!("link-route-{}", prepared.ordinal), 0),
                    )
                    .await;
                    let index = usize::from(prepared.ordinal);
                    let code = if hidden {
                        DomainError::ResourceNotFound.code()
                    } else {
                        error.code()
                    };
                    results[index] = Some(json!({
                        "index": index,
                        "ok": false,
                        "error": code,
                    }));
                }
                if hidden {
                    any_failed_confined_none = true;
                }
                continue;
            }
            Err(error) => return Err(abort(error, &batch)),
        };
        let mut outcomes: Vec<Option<Result<Committed<NoteRevision>, DomainError>>> =
            vec![None; batch.len()];
        let mut live_positions = Vec::new();
        let mut mutations = Vec::new();
        for (pos, prepared) in batch.iter().enumerate() {
            if let Err(error) = scope.scope().check(&prepared.plan.scope) {
                if !item_error(&error) {
                    return Err(abort(error.into(), &batch));
                }
                outcomes[pos] = Some(Err(error));
                continue;
            }
            let identity = call.command_identity(&prepared.plan.scope, "link", prepared.ordinal);
            if let Some(digest) = prepared.proof {
                let route_key = call.command_key(&format!("link-route-{}", prepared.ordinal), 0);
                let writer = match call.corpus_writer(scope.clone()).await {
                    Ok(writer) => writer,
                    Err(PortError::Domain(error)) if item_error(&error) => {
                        outcomes[pos] = Some(Err(error));
                        continue;
                    }
                    Err(error) => return Err(abort(error, &batch)),
                };
                post_scope = call.post_write_scope(&writer).map_err(batch_error)?;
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
                    Err(error) => return Err(abort(error, &batch)),
                };
                outcomes[pos] = Some(replayed);
            } else {
                live_positions.push(pos);
                mutations.push(prepared.plan.mutation(identity));
            }
        }
        if !mutations.is_empty() {
            let writer = match call.corpus_writer(scope.clone()).await {
                Ok(writer) => Some(writer),
                Err(PortError::Domain(error)) if item_error(&error) => {
                    for pos in &live_positions {
                        outcomes[*pos] = Some(Err(error.clone()));
                    }
                    None
                }
                Err(error) => return Err(abort(error, &batch)),
            };
            if let Some(writer) = writer {
                post_scope = call.post_write_scope(&writer).map_err(batch_error)?;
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
                                LABEL,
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
                    Err(error) => return Err(abort(error, &batch)),
                }
            }
        }
        let items = outcomes
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| post_commit_error(LABEL, invalid(ValidationReason::SourceMismatch)))?;
        // Finalize every item's tentative dedup state before performing
        // response-rendering reads so a deadline/error while rendering one
        // committed item cannot strand another failed item's tentative route.
        let mut committed_items = Vec::with_capacity(batch.len());
        let mut failed_witnesses = Vec::new();
        let mut failure = None;
        let mut abort_egress = BranchEgressScope::default();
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
                        abort_egress.merge_from(&prepared.egress);
                        failure.get_or_insert(PortError::Domain(error));
                        continue;
                    }
                    results[index] = Some(json!({
                        "index": index,
                        "ok": false,
                        "error": error.code(),
                    }));
                    if call.is_in_app() {
                        failed_witnesses.push((index, prepared, error));
                    }
                }
            }
        }
        if let Some(error) = failure {
            if PendingTaint::commits_on_error(&error) {
                for (_, prepared, _) in &committed_items {
                    abort_egress.merge_from(&prepared.egress);
                }
                for (_, prepared, _) in &failed_witnesses {
                    abort_egress.merge_from(&prepared.egress);
                }
                call.merge_egress(abort_egress).map_err(batch_error)?;
            }
            return Err(abort(error, &[]));
        }
        if !failed_witnesses.is_empty() {
            let failed_confined = match call.confine_post_write_scope(post_scope.clone()).await {
                Ok(confined) => Some(confined),
                Err(error) if corpus::hidden(&error) => None,
                Err(error) => return Err(abort(error, &[])),
            };
            let mut active_failed = Vec::with_capacity(failed_witnesses.len());
            if let Some(confined) = failed_confined {
                for (index, prepared, error) in failed_witnesses {
                    if plan_allowed_post_write(&confined, &prepared.plan) {
                        active_failed.push((index, prepared, error));
                    } else {
                        results[index] = Some(json!({
                            "index": index,
                            "ok": false,
                            "error": DomainError::ResourceNotFound.code(),
                        }));
                    }
                }
                let origin_only = |error: &DomainError| {
                    requires_note_origin_only(error)
                        || crate::mcp::is_destination_validation_error(&PortError::Domain(
                            error.clone(),
                        ))
                };
                let origins: BTreeSet<_> = active_failed
                    .iter()
                    .filter(|(_, _, error)| origin_only(error))
                    .map(|(_, prepared, _)| prepared.plan.source.clone())
                    .collect();
                let admitted_origins = match witness_failed_origins(call, &confined, origins).await
                {
                    Ok(admitted) => admitted,
                    Err(error) if corpus::hidden(&error) => BTreeSet::new(),
                    Err(error) => return Err(abort(error, &[])),
                };
                let readonly_sources: BTreeSet<_> = active_failed
                    .iter()
                    .filter(|(_, _, error)| matches!(error, DomainError::SpaceReadOnly))
                    .map(|(_, prepared, _)| prepared.plan.source.clone())
                    .collect();
                let (admitted_readonly, readonly_confined) =
                    match witness_failed_readonly(call, &post_scope, &confined, readonly_sources)
                        .await
                    {
                        Ok(pair) => pair,
                        Err(error) if corpus::hidden(&error) => (BTreeSet::new(), confined.clone()),
                        Err(error) => return Err(abort(error, &[])),
                    };
                let hidden_target_ids: BTreeSet<_> = active_failed
                    .iter()
                    .filter_map(|(_, prepared, error)| {
                        if !origin_only(error)
                            && !matches!(error, DomainError::SpaceReadOnly)
                            && corpus::provider_hidden(&PortError::Domain(error.clone()))
                            && let Target::Stable { note, .. } = &prepared.plan.target
                        {
                            Some(note.clone())
                        } else {
                            None
                        }
                    })
                    .collect();
                let (live_hidden_targets, hidden_confined) = if hidden_target_ids.is_empty() {
                    (BTreeMap::new(), confined.clone())
                } else {
                    let ids: Vec<_> = hidden_target_ids.into_iter().collect();
                    let requests: Vec<_> = ids
                        .iter()
                        .map(|note| GetNote {
                            note: note.clone(),
                            revision: None,
                            causal: CausalBasis::Await(Default::default()),
                        })
                        .collect();
                    let metas = match call
                        .registry
                        .engine
                        .get_note_metadata_batch(confined.with_preflight_taint(), requests)
                        .await
                    {
                        Ok(metas) if metas.len() == ids.len() => metas,
                        Ok(_) => {
                            return Err(abort(invalid(ValidationReason::SourceMismatch), &[]));
                        }
                        Err(err) if corpus::hidden(&err) => vec![None; ids.len()],
                        Err(err) => return Err(abort(err, &[])),
                    };
                    match call.confine_post_write_scope(post_scope.clone()).await {
                        Ok(reconfined) => {
                            let mut live = BTreeMap::new();
                            for (id, maybe_meta) in ids.into_iter().zip(metas) {
                                let Some(meta) = maybe_meta else { continue };
                                if meta.reference().space_id != reconfined.scope().space_id
                                    || meta.reference().note_id != id
                                {
                                    return Err(abort(
                                        invalid(ValidationReason::SourceMismatch),
                                        &[],
                                    ));
                                }
                                if !is_note_metadata_hidden(&meta, false)
                                    && meta.can_view(reconfined.auth()).is_ok()
                                {
                                    live.insert(
                                        id,
                                        (
                                            meta.current_project().map(|p| p.folder_id),
                                            meta.current_class(),
                                            meta,
                                        ),
                                    );
                                }
                            }
                            (live, reconfined)
                        }
                        Err(err) if corpus::hidden(&err) => (BTreeMap::new(), confined.clone()),
                        Err(err) => return Err(abort(err, &[])),
                    }
                };
                let mut survived_egress = BranchEgressScope::default();
                for (index, prepared, error) in active_failed {
                    let admitted = if origin_only(&error) {
                        admitted_origins.contains(&prepared.plan.source)
                    } else if matches!(error, DomainError::SpaceReadOnly) {
                        admitted_readonly.contains(&prepared.plan.source)
                            && plan_allowed_post_write(&readonly_confined, &prepared.plan)
                    } else if corpus::provider_hidden(&PortError::Domain(error.clone())) {
                        match &prepared.plan.target {
                            Target::Stable {
                                note,
                                project,
                                class,
                                ..
                            } => {
                                let only_target_notes = prepared
                                    .egress
                                    .notes
                                    .iter()
                                    .all(|witness| witness.reference.note_id == *note);
                                if only_target_notes
                                    && plan_allowed_post_write(&hidden_confined, &prepared.plan)
                                    && let Some((live_project, live_class, meta)) =
                                        live_hidden_targets.get(note)
                                    && live_project == project
                                    && live_class == class
                                {
                                    match corpus::note_metadata(call, &hidden_confined, meta).await
                                    {
                                        Ok(()) => true,
                                        Err(err) if corpus::hidden(&err) => false,
                                        Err(err) => return Err(abort(err, &[])),
                                    }
                                } else {
                                    false
                                }
                            }
                            Target::Authored { .. } => false,
                        }
                    } else {
                        match super::super::note_tools::witness_commit_note_error(
                            call,
                            &post_scope,
                            &prepared.plan.source,
                            prepared.plan.source_class,
                            prepared.plan.source_project.as_ref(),
                            &PortError::Domain(error),
                            None,
                        )
                        .await
                        {
                            Ok(()) => true,
                            Err(err) if corpus::hidden(&err) => false,
                            Err(err) => return Err(abort(err, &[])),
                        }
                    };
                    if admitted {
                        survived_egress.merge_from(&prepared.egress);
                    } else {
                        results[index] = Some(json!({
                            "index": index,
                            "ok": false,
                            "error": DomainError::ResourceNotFound.code(),
                        }));
                    }
                }
                call.merge_egress(survived_egress).map_err(batch_error)?;
            } else {
                any_failed_confined_none = true;
                for (index, _, _) in failed_witnesses {
                    results[index] = Some(json!({
                        "index": index,
                        "ok": false,
                        "error": DomainError::ResourceNotFound.code(),
                    }));
                }
            }
        }
        render_batch(
            call,
            &post_scope,
            committed_items,
            &mut results,
            &plan_checkpoint,
        )
        .await?;
    }
    if any_failed_confined_none && !call.has_committed() && !call.has_real_commit() {
        call.rollback_egress(plan_checkpoint);
        return Err(DomainError::ResourceNotFound.into());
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
        for invalid in [
            note.to_string(),
            "abcdefghijkl".into(),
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
