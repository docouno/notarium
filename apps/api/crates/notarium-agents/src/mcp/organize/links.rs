mod proposal;

pub(in super::super) use proposal::{
    LinkProposalContext, ProposalLink, apply_links, describe_links, is_valid_link_item, plan_links,
    validate_link_proposal_input,
};

use std::collections::{BTreeMap, BTreeSet};

use notarium_core::{
    DomainError,
    auth::PendingTaint,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId, SpaceId, SpaceSeq},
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
#[serde(deny_unknown_fields)]
pub(in super::super) struct LinkPlan {
    pub scope: HistoryScope,
    pub source: NoteId,
    source_class: DocClass,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    source_project: Option<FolderId>,
    #[serde(skip)]
    source_drifted: bool,
    #[serde(skip)]
    extra_scopes: BTreeSet<(Option<FolderId>, DocClass)>,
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
    if super::super::note_tools::is_note_metadata_hidden(&found.metadata, allow_trashed) {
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
    mut observed_targets: Option<&mut BTreeSet<(Option<FolderId>, DocClass)>>,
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
            if let Some(targets) = observed_targets.as_deref_mut() {
                targets.insert((target_note.facts.project.clone(), target_note.facts.class));
            }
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
            if let Some(targets) = observed_targets {
                targets.insert((project.clone(), class));
            }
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

#[allow(clippy::too_many_arguments)]
pub(in super::super) async fn resolve_target(
    call: &ToolCallContext<'_>,
    provider: Option<&ToolCallContext<'_>>,
    scope: &SpaceContext,
    source_class: DocClass,
    source_project: Option<&FolderId>,
    to: Option<&str>,
    to_title: Option<&str>,
    observed_targets: Option<&mut BTreeSet<(Option<FolderId>, DocClass)>>,
) -> Result<(LinkTarget, Option<FolderId>, Option<DocClass>), PortError> {
    let target = resolve(
        call,
        provider,
        scope,
        source_class,
        source_project,
        to,
        to_title,
        observed_targets,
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
type ObservedLinkScope = (HistoryScope, DocClass, Option<FolderId>);

async fn plan_link(
    call: &ToolCallContext<'_>,
    source: NoteId,
    edge: &LinkArgs,
    observe_revision: bool,
    observed_scope: &mut Option<ObservedLinkScope>,
    observed_targets: &mut BTreeSet<(Option<FolderId>, DocClass)>,
    reconfinement: corpus::ReadOnlyReconfinement,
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
    plan_link_located(
        call,
        None,
        scope,
        note,
        edge,
        observe_revision,
        Some(observed_scope),
        observed_targets,
        reconfinement,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn plan_link_located(
    call: &ToolCallContext<'_>,
    provider_ctx: Option<(&ToolCallContext<'_>, &SpaceContext)>,
    scope: SpaceContext,
    note: notarium_core::ports::CatalogNote,
    edge: &LinkArgs,
    observe_revision: bool,
    observed_scope: Option<&mut Option<ObservedLinkScope>>,
    observed_targets: &mut BTreeSet<(Option<FolderId>, DocClass)>,
    reconfinement: corpus::ReadOnlyReconfinement,
) -> Result<LinkPlan, PortError> {
    let source = note.reference.note_id.clone();
    validate_single_link(&source, edge)?;
    corpus::admit_note_write(call, &scope, &note).await?;
    if let Some(slot) = observed_scope {
        *slot = Some((
            scope.scope().clone(),
            note.facts.class,
            note.facts.project.clone(),
        ));
    }
    let (check, check_scope) = provider_ctx.unwrap_or((call, &scope));
    super::super::note_tools::authorize_note_write_with_witness(
        &scope,
        &note.facts,
        provider_ctx.is_some(),
        check,
        check_scope,
        &source,
        None,
        reconfinement,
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
        Some(observed_targets),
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
                    if let Target::Stable {
                        note: target_id, ..
                    } = &target
                    {
                        let _ =
                            corpus::record_note_origin_scope_by_id(check, check_scope, target_id)
                                .await
                                .map_err(|err| check.collapse_hidden(err))?;
                    }
                    if project_changed {
                        corpus::witness_folder_project_change(check, check_scope)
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
                if let Some(snapshot) = &source_snapshot {
                    corpus::note_metadata(check, check_scope, &snapshot.metadata)
                        .await
                        .map_err(|err| check.collapse_hidden(err))?;
                } else {
                    let _ = corpus::record_note_origin_scope_by_id(check, check_scope, &source)
                        .await
                        .map_err(|err| check.collapse_hidden(err))?;
                }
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
        source_drifted: false,
        extra_scopes: BTreeSet::new(),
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
    observed_targets: Option<&mut BTreeSet<(Option<FolderId>, DocClass)>>,
    reconfinement: corpus::ReadOnlyReconfinement,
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
        || super::super::note_tools::is_note_metadata_hidden(&observed.metadata, true)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    observed.metadata.listing(scope.auth())?;
    let live_class = observed.metadata.current_class();
    let live_project = observed.metadata.current_project().map(|p| p.folder_id);
    if let Some(targets) = observed_targets {
        targets.insert((live_project.clone(), live_class));
    }
    corpus::admit_note_metadata_write(call, scope, &observed.metadata).await?;
    super::super::note_tools::authorize_metadata_note_write_with_witness(
        call,
        scope,
        note,
        &observed,
        reconfinement,
    )
    .await?;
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

#[allow(clippy::too_many_arguments)]
async fn authorize_source(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    source_id: &NoteId,
    source_project: Option<&FolderId>,
    target_note: Option<&NoteId>,
    allow_trashed_replay: bool,
    plan_checkpoint: Option<&BranchEgressScope>,
    mut observed_targets: Option<&mut BTreeSet<(Option<FolderId>, DocClass)>>,
    reconfinement: corpus::ReadOnlyReconfinement,
) -> Result<(DocClass, Option<FolderId>), PortError> {
    call.authorize_space_write(scope)?;
    match corpus::note_in_space_preflight(call, scope, source_id).await {
        Ok(source) => {
            if let Some(targets) = observed_targets.as_deref_mut() {
                targets.insert((source.facts.project.clone(), source.facts.class));
            }
            corpus::admit_note_write(call, scope, &source).await?;
            super::super::note_tools::authorize_note_write_with_witness(
                scope,
                &source.facts,
                false,
                call,
                scope,
                source_id,
                None,
                reconfinement,
            )
            .await?;
            if !allow_trashed_replay && source.facts.project.as_ref() != source_project {
                if call.is_in_app() {
                    if let Some(checkpoint) = plan_checkpoint {
                        call.rollback_egress(checkpoint.clone());
                    }
                    let witness: Result<(), PortError> = async {
                        let _ = corpus::record_note_origin_scope_by_id(call, scope, source_id)
                            .await
                            .map_err(|err| call.collapse_hidden(err))?;
                        if let Some(target_id) = target_note {
                            let _ = corpus::record_note_origin_scope_by_id(call, scope, target_id)
                                .await
                                .map_err(|err| call.collapse_hidden(err))?;
                        }
                        corpus::witness_folder_project_change(call, scope)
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
            Ok((source.facts.class, source.facts.project))
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_trashed_replay => {
            authorize_trashed_replay_source(call, scope, source_id, observed_targets, reconfinement)
                .await
        }
        Err(error) => Err(error),
    }
}

type DeferredTrashedTarget = (Option<FolderId>, notarium_core::classes::ClassifiedMetadata);

#[allow(clippy::too_many_arguments)]
async fn authorize_target(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    source_id: &NoteId,
    target: &Target,
    allow_trashed_replay: bool,
    hydrated_alias: Option<NoteMetadataSnapshot>,
    plan_checkpoint: Option<&BranchEgressScope>,
    mut observed_targets: Option<&mut BTreeSet<(Option<FolderId>, DocClass)>>,
    deferred_trashed_target: Option<&mut Option<DeferredTrashedTarget>>,
    reconfinement: corpus::ReadOnlyReconfinement,
) -> Result<Vec<(Option<FolderId>, DocClass)>, PortError> {
    if let Target::Stable {
        note,
        project,
        class,
        alias,
    } = target
    {
        if let Some(targets) = observed_targets.as_deref_mut() {
            targets.insert((project.clone(), *class));
        }
        let witness_scope_mismatch = |project_changed: bool| async move {
            if call.is_in_app() {
                // Drop the stale pre-move target witness recorded during planning
                // so exact live witness verification never sees two projects for `note`,
                // while preserving both source and live target class/origin witnesses.
                if let Some(checkpoint) = plan_checkpoint {
                    call.rollback_egress(checkpoint.clone());
                }
                let witness: Result<(), PortError> = async {
                    let _ = corpus::record_note_origin_scope_by_id(call, scope, source_id)
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                    let _ = corpus::record_note_origin_scope_by_id(call, scope, note)
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                    if project_changed {
                        corpus::witness_folder_project_change(call, scope)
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
            Err::<(), PortError>(invalid(ValidationReason::ScopeMismatch))
        };
        let mut target_trashed = false;
        let live_scope = match corpus::note_in_space(call, scope, note).await {
            Ok(target_note) => {
                corpus::admit_provider_note_read(call, scope, &target_note).await?;
                if let Some(targets) = observed_targets.as_deref_mut() {
                    targets.insert((target_note.facts.project.clone(), target_note.facts.class));
                }
                if !allow_trashed_replay
                    && (target_note.facts.project != *project || target_note.facts.class != *class)
                {
                    witness_scope_mismatch(target_note.facts.project != *project).await?;
                }
                if allow_trashed_replay && call.is_in_app() && target_note.facts.project != *project
                {
                    corpus::witness_folder_project_change(call, scope)?;
                }
                (target_note.facts.project, target_note.facts.class)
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
                let live_project = live.metadata.current_project().map(|p| p.folder_id);
                let live_class = live.metadata.current_class();
                if let Some(targets) = observed_targets.as_deref_mut() {
                    targets.insert((live_project.clone(), live_class));
                }
                if call.is_in_app() {
                    if let Some(deferred) = deferred_trashed_target {
                        *deferred = Some((project.clone(), live.metadata.clone()));
                    } else {
                        let (container_project, next_scope) = witness_hidden_note_container(
                            call,
                            scope,
                            &live.metadata,
                            reconfinement,
                        )
                        .await?;
                        if live_project != *project || container_project != *project {
                            corpus::witness_folder_project_change(call, &next_scope)?;
                        }
                    }
                }
                target_trashed = true;
                (live_project, live_class)
            }
            Err(error) => return Err(error),
        };
        let mut live_scopes = vec![live_scope];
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
            if let Some(targets) = observed_targets.as_deref_mut() {
                targets.insert((alias_project.clone(), alias_class));
            }
            live_scopes.push((alias_project.clone(), alias_class));
            if target_trashed {
                current.metadata.listing(scope.auth())?;
                corpus::admit_note_metadata_write(call, scope, &current.metadata).await?;
                if allow_trashed_replay && call.is_in_app() && alias_project != *project {
                    corpus::witness_folder_project_change(call, scope)?;
                }
            } else {
                corpus::note_metadata(call, scope, &current.metadata).await?;
                if !allow_trashed_replay && (alias_project != *project || alias_class != *class) {
                    witness_scope_mismatch(alias_project != *project).await?;
                }
                if allow_trashed_replay && call.is_in_app() && alias_project != *project {
                    corpus::witness_folder_project_change(call, scope)?;
                }
            }
        } else if !target_trashed
            && call.is_in_app()
            && let Some((origin_project, origin_class)) =
                corpus::record_note_origin_scope_by_id(call, scope, note).await?
        {
            if let Some(targets) = observed_targets {
                targets.insert((origin_project.clone(), origin_class));
            }
            live_scopes.push((origin_project.clone(), origin_class));
            if origin_project != *project || origin_class != *class {
                if allow_trashed_replay {
                    if origin_project != *project {
                        corpus::witness_folder_project_change(call, scope)?;
                    }
                } else {
                    witness_scope_mismatch(origin_project != *project).await?;
                }
            }
        }
        return Ok(live_scopes);
    }
    Ok(Vec::new())
}

#[allow(clippy::too_many_arguments)]
async fn hydrate_journaled(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    journaled: JournaledLinkPlan,
    edge: &LinkArgs,
    replayed: bool,
    plan_checkpoint: &BranchEgressScope,
    observed_targets: &mut BTreeSet<(Option<FolderId>, DocClass)>,
    defer_trashed_target_witness: bool,
    reconfinement: corpus::ReadOnlyReconfinement,
) -> Result<
    (
        LinkPlan,
        Option<ContentDigest>,
        Option<DeferredTrashedTarget>,
    ),
    PortError,
> {
    let mut proof = None;
    let mut hydrated_alias = None;
    let relation = edge.relation.trim();
    if relation.is_empty() {
        return Err(invalid(ValidationReason::SourceMismatch));
    }
    if let JournaledTarget::Stable { project, class, .. } = &journaled.target {
        observed_targets.insert((project.clone(), *class));
    }
    let target_note_id = match &journaled.target {
        JournaledTarget::Stable { note, .. } => Some(note),
        JournaledTarget::Authored { .. } => None,
    };
    let (source_class, live_source_project) = authorize_source(
        call,
        scope,
        &journaled.source,
        journaled.source_project.as_ref(),
        target_note_id,
        replayed,
        Some(plan_checkpoint),
        Some(observed_targets),
        reconfinement,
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
                        observed_targets.insert((
                            found.metadata.current_project().map(|p| p.folder_id),
                            found.metadata.current_class(),
                        ));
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
    let mut extra_scopes = BTreeSet::new();
    let source_drifted = live_source_project != journaled.source_project;
    if source_drifted {
        extra_scopes.insert((live_source_project, source_class));
    }
    let mut plan = LinkPlan {
        scope: journaled.scope,
        source: journaled.source,
        source_class,
        source_project: journaled.source_project,
        source_drifted,
        extra_scopes,
        expected_revision: journaled.expected_revision,
        relation: relation.to_owned(),
        target,
    };
    let mut deferred_trashed_target = None;
    let live_target_scopes = authorize_target(
        call,
        scope,
        &plan.source,
        &plan.target,
        replayed,
        hydrated_alias,
        Some(plan_checkpoint),
        Some(observed_targets),
        defer_trashed_target_witness.then_some(&mut deferred_trashed_target),
        reconfinement,
    )
    .await?;
    plan.extra_scopes.extend(live_target_scopes);
    Ok((plan, proof, deferred_trashed_target))
}

const LINK_RECEIPT: &str = "notarium.mcp.link-receipt.v1";

fn plan_allowed_post_write(scope: &SpaceContext, plan: &LinkPlan) -> bool {
    let space_id = &scope.scope().space_id;
    let Some(grant) = scope.auth().spaces().get(space_id) else {
        return false;
    };
    let scope_ok = |project: Option<&FolderId>, class: DocClass| {
        grant.read_classes.contains(&class)
            && match project {
                Some(project) => scope.auth().can_access_project(space_id, project),
                None => scope.auth().can_access_space_wide(space_id),
            }
    };
    let source_ok = scope_ok(plan.source_project.as_ref(), plan.source_class);
    let target_ok = match &plan.target {
        Target::Stable { project, class, .. } => scope_ok(project.as_ref(), *class),
        Target::Authored { .. } => true,
    };
    let extra_ok = plan
        .extra_scopes
        .iter()
        .all(|(project, class)| scope_ok(project.as_ref(), *class));
    source_ok && target_ok && extra_ok
}

fn target_allowed_post_write(scope: &SpaceContext, plan: &LinkPlan) -> bool {
    let space_id = &scope.scope().space_id;
    let Some(grant) = scope.auth().spaces().get(space_id) else {
        return false;
    };
    match &plan.target {
        Target::Stable { project, class, .. } => {
            grant.read_classes.contains(class)
                && match project {
                    Some(project) => scope.auth().can_access_project(space_id, project),
                    None => scope.auth().can_access_space_wide(space_id),
                }
        }
        Target::Authored { .. } => false,
    }
}

type SettledStableTargets = (
    BTreeSet<NoteId>,
    Vec<(NoteId, notarium_core::classes::ClassifiedMetadata)>,
    bool,
    SpaceContext,
);

/// Re-verify live metadata for every committed `Target::Stable` note, re-emitting
/// live `NoteEgressWitness`es and collecting hidden/trashed targets for deferred
/// single-batch container witnessing. Fails closed if any committed target is
/// missing/purged or hidden batch fails.
async fn settle_committed_stable_targets(
    call: &ToolCallContext<'_>,
    confined: &SpaceContext,
    target_receipts: BTreeMap<NoteId, ReceiptSet>,
    planned_target_projects: &BTreeMap<NoteId, BTreeSet<Option<FolderId>>>,
    label: &str,
) -> Result<SettledStableTargets, PortError> {
    let mut witnessed_targets = BTreeSet::new();
    let mut hidden_targets = Vec::new();
    if target_receipts.is_empty() {
        return Ok((witnessed_targets, hidden_targets, false, confined.clone()));
    }
    let mismatch = || post_commit_error(label, invalid(ValidationReason::SourceMismatch));
    let target_ids: Vec<NoteId> = target_receipts.keys().cloned().collect();
    let target_requests: Vec<GetNote> = target_receipts
        .into_iter()
        .map(|(note, receipts)| GetNote {
            note,
            revision: None,
            causal: CausalBasis::Exact(receipts),
        })
        .collect();
    let target_metas = match call
        .registry
        .engine
        .get_note_metadata_batch(confined.clone(), target_requests)
        .await
    {
        Ok(metas) if metas.len() == target_ids.len() => metas,
        Ok(_) => return Err(mismatch()),
        Err(error) if corpus::hidden(&error) => return Err(DomainError::ResourceNotFound.into()),
        Err(error) => return Err(error),
    };
    let confined = if call.is_in_app() {
        call.confine_post_write_scope(confined.clone()).await?
    } else {
        confined.clone()
    };
    let mut target_drifted = false;
    for (target_id, maybe_meta) in target_ids.into_iter().zip(target_metas) {
        let current = maybe_meta.ok_or(DomainError::ResourceNotFound)?;
        if current.reference().space_id != confined.scope().space_id
            || current.reference().note_id != target_id
        {
            return Err(mismatch());
        }
        if is_note_metadata_hidden(&current, true) {
            return Err(DomainError::ResourceNotFound.into());
        }
        match corpus::note_metadata(call, &confined, &current).await {
            Ok(()) => {
                let live_project = current.current_project().map(|p| p.folder_id);
                if planned_target_projects
                    .get(&target_id)
                    .is_some_and(|planned| planned.iter().any(|p| p != &live_project))
                {
                    target_drifted = true;
                }
                witnessed_targets.insert(target_id);
            }
            Err(error) if corpus::hidden(&error) => {
                hidden_targets.push((target_id, current));
            }
            Err(error) => return Err(error),
        }
    }
    Ok((witnessed_targets, hidden_targets, target_drifted, confined))
}

async fn render(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    plan: &LinkPlan,
    committed: Committed<NoteRevision>,
    pre_commit: BranchEgressScope,
) -> Result<Value, PortError> {
    let receipt_error = |error| {
        let mapped = finish_commit_receipt_error(
            LINK_RECEIPT,
            committed.replayed,
            call.collapse_hidden(error),
        );
        if !call.has_real_commit() {
            call.rollback_egress(pre_commit.clone());
        }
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
        let mut confined = call
            .confine_post_write_scope(scope.clone())
            .await
            .map_err(receipt_error)?;
        if !plan_allowed_post_write(&confined, plan) {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        let pre_delta = call.egress_delta_since(&pre_commit);
        if !crate::mcp::egress_allowed_under_scope(&confined, &pre_delta) {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        let mut target_drifted = false;
        let target_ok = if let Target::Stable { note, project, .. } = &plan.target {
            if pre_delta
                .notes
                .iter()
                .any(|witness| &witness.reference.note_id == note)
            {
                let receipts = ReceiptSet::new([committed.receipt.clone()])
                    .map_err(|err| post_commit_error(LINK_RECEIPT, err.into()))?;
                let mut target_receipts = BTreeMap::new();
                target_receipts.insert(note.clone(), receipts);
                let mut planned_projects: BTreeMap<NoteId, BTreeSet<Option<FolderId>>> =
                    BTreeMap::new();
                planned_projects
                    .entry(note.clone())
                    .or_default()
                    .insert(project.clone());
                let strip_set: BTreeSet<NoteId> = [note.clone()].into_iter().collect();
                call.strip_egress_notes_since(&pre_commit, &strip_set);
                let (witnessed, hidden_targets, drifted, refreshed) =
                    settle_committed_stable_targets(
                        call,
                        &confined,
                        target_receipts,
                        &planned_projects,
                        LINK_RECEIPT,
                    )
                    .await
                    .map_err(receipt_error)?;
                confined = refreshed;
                target_drifted |= drifted;
                if !hidden_targets.is_empty() {
                    let metas: Vec<_> = hidden_targets.iter().map(|(_, m)| m.clone()).collect();
                    preload_hidden_note_containers(call, &confined, &metas)
                        .await
                        .map_err(receipt_error)?;
                    confined = call
                        .reconfine_post_write_keeping_caches(confined)
                        .await
                        .map_err(receipt_error)?;
                    for (target_id, current) in hidden_targets {
                        let meta_project = current.current_project().map(|p| p.folder_id);
                        let (live_project, next_confined) = witness_hidden_note_container(
                            call,
                            &confined,
                            &current,
                            corpus::ReadOnlyReconfinement::Immediate,
                        )
                        .await
                        .map_err(receipt_error)?;
                        confined = next_confined;
                        if planned_projects.get(&target_id).is_some_and(|planned| {
                            planned
                                .iter()
                                .any(|p| p != &live_project || p != &meta_project)
                        }) {
                            target_drifted = true;
                        }
                    }
                }
                if !plan_allowed_post_write(&confined, plan)
                    || !crate::mcp::egress_allowed_under_scope(
                        &confined,
                        &call.egress_delta_since(&pre_commit),
                    )
                {
                    return Err(receipt_error(DomainError::ResourceNotFound.into()));
                }
                witnessed.contains(note)
            } else {
                false
            }
        } else {
            true
        };
        let admit: Result<(SpaceContext, bool), PortError> = if target_ok {
            async {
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
                if !plan_allowed_post_write(&post_confined, plan) {
                    return Err(DomainError::ResourceNotFound.into());
                }
                corpus::note_metadata(call, &post_confined, &current.metadata).await?;
                let source_drifted =
                    current.metadata.current_project().map(|p| p.folder_id) != plan.source_project;
                Ok((post_confined, source_drifted))
            }
            .await
        } else {
            Err(DomainError::ResourceNotFound.into())
        };
        let (final_confined, source_drifted, hidden_source) = match admit {
            Ok((post_confined, source_drifted)) => (post_confined, source_drifted, false),
            Err(error) if corpus::hidden(&error) => {
                let (meta_project, container_project, fresh_confined) =
                    super::super::note_tools::witness_hidden_note_receipt(
                        call,
                        &confined,
                        &plan.source,
                        &committed,
                    )
                    .await
                    .map_err(receipt_error)?;
                if !plan_allowed_post_write(&fresh_confined, plan) {
                    return Err(receipt_error(DomainError::ResourceNotFound.into()));
                }
                (
                    fresh_confined,
                    meta_project != plan.source_project || container_project != plan.source_project,
                    true,
                )
            }
            Err(error) => return Err(receipt_error(error)),
        };
        if target_drifted || source_drifted || plan.source_drifted {
            corpus::witness_folder_project_change(call, &final_confined).map_err(receipt_error)?;
        }
        let delta = call.egress_delta_since(&pre_commit);
        if !crate::mcp::egress_allowed_under_scope(&final_confined, &delta) {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        if matches!(plan.target, Target::Stable { .. }) && !delta.is_empty() {
            let allowed = Box::pin(call.egress_delta_live_allowed_with(
                &delta,
                Some((&plan.scope, None, None)),
                |live| plan_allowed_post_write(live, plan),
            ))
            .await
            .map_err(receipt_error)?;
            if !allowed {
                return Err(receipt_error(DomainError::ResourceNotFound.into()));
            }
        }
        if hidden_source {
            return Ok(json!({"ok": true}));
        }
    }
    Ok(json!({"ok": true, "noteId": plan.source, "versionToken": exact_rev}))
}

async fn render_batch(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    committed_items: Vec<(usize, Prepared, Committed<NoteRevision>)>,
    results: &mut [Option<Value>],
    plan_checkpoint: &BranchEgressScope,
    pre_plan_snap: Option<&(HistoryScope, SpaceSeq)>,
) -> Result<bool, PortError> {
    const LABEL: &str = "notarium.mcp.link-many-batch.v1";
    if committed_items.is_empty() {
        return Ok(false);
    }
    let receipt_error = |error| {
        let mapped = finish_commit_receipt_error(
            LABEL,
            !call.has_real_commit(),
            call.collapse_hidden(error),
        );
        if !call.has_real_commit() {
            call.rollback_egress(plan_checkpoint.clone());
        }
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
        let had_preexisting_folders = !committed_egress.folders.is_empty();
        let pre_render_space = super::super::session::readable_space(call, &scope.scope().space_id)
            .await
            .map_err(receipt_error)?;
        let pre_render_snap = (pre_render_space.history, pre_render_space.last_seq);
        let mut confined = call
            .confine_post_write_scope(scope.clone())
            .await
            .map_err(receipt_error)?;
        if committed_items
            .iter()
            .any(|(_, prepared, _)| !plan_allowed_post_write(&confined, &prepared.plan))
        {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        if !crate::mcp::egress_allowed_under_scope(&confined, &committed_egress) {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        let active_target_notes: BTreeSet<NoteId> = committed_egress
            .notes
            .iter()
            .map(|witness| witness.reference.note_id.clone())
            .collect();
        let mut requests = Vec::with_capacity(committed_items.len());
        let mut target_receipts: BTreeMap<NoteId, ReceiptSet> = BTreeMap::new();
        let mut planned_target_projects: BTreeMap<NoteId, BTreeSet<Option<FolderId>>> =
            BTreeMap::new();
        for (_, prepared, committed) in &committed_items {
            let receipts = ReceiptSet::new([committed.receipt.clone()])
                .map_err(|error| post_commit_error(LABEL, error.into()))?;
            requests.push(GetNote {
                note: prepared.plan.source.clone(),
                revision: Some(committed.value.revision.clone()),
                causal: CausalBasis::Exact(receipts.clone()),
            });
            if let Target::Stable { note, project, .. } = &prepared.plan.target
                && active_target_notes.contains(note)
            {
                target_receipts.entry(note.clone()).or_insert(receipts);
                planned_target_projects
                    .entry(note.clone())
                    .or_default()
                    .insert(project.clone());
            }
        }
        let (witnessed_targets, hidden_targets, mut target_drifted, refreshed) =
            settle_committed_stable_targets(
                call,
                &confined,
                target_receipts,
                &planned_target_projects,
                LABEL,
            )
            .await
            .map_err(receipt_error)?;
        confined = refreshed;
        // Strip pre-write target note witnesses from `committed_egress`: live targets
        // were just re-witnessed above (avoiding stale pre-move `SourceMismatch`), and
        // hidden/trashed targets are container-witnessed in the unified hidden pass below.
        if !planned_target_projects.is_empty() {
            committed_egress.notes.retain(|witness| {
                !planned_target_projects.contains_key(&witness.reference.note_id)
            });
            if !committed_items
                .iter()
                .all(|(_, prepared, _)| plan_allowed_post_write(&confined, &prepared.plan))
                || !crate::mcp::egress_allowed_under_scope(&confined, &committed_egress)
                || !crate::mcp::egress_allowed_under_scope(
                    &confined,
                    &call.egress_delta_since(plan_checkpoint),
                )
            {
                return Err(receipt_error(DomainError::ResourceNotFound.into()));
            }
        }
        let committed_plans: Vec<LinkPlan> = committed_items
            .iter()
            .map(|(_, prepared, _)| prepared.plan.clone())
            .collect();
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
        confined = call
            .confine_post_write_scope(confined)
            .await
            .map_err(receipt_error)?;
        if !committed_plans
            .iter()
            .all(|plan| plan_allowed_post_write(&confined, plan))
            || !crate::mcp::egress_allowed_under_scope(&confined, &committed_egress)
            || !crate::mcp::egress_allowed_under_scope(
                &confined,
                &call.egress_delta_since(plan_checkpoint),
            )
        {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        let mut hidden_sources = Vec::new();
        let mut fallback_requests = Vec::new();
        let mut source_drifted = committed_plans.iter().any(|plan| plan.source_drifted);
        for ((index, prepared, committed), maybe_meta) in committed_items.into_iter().zip(metas) {
            let source = prepared.plan.source;
            let source_project = prepared.plan.source_project;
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
                    Target::Stable { note, .. } => witnessed_targets.contains(note),
                    Target::Authored { .. } => true,
                };
                if target_ok {
                    match corpus::note_metadata(call, &confined, &current).await {
                        Ok(()) => {
                            if current.current_project().map(|p| p.folder_id) != source_project {
                                source_drifted = true;
                            }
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
                hidden_sources.push((source_project, current));
            } else {
                fallback_requests.push((
                    source_project,
                    GetNote {
                        note: source,
                        revision: None,
                        causal: CausalBasis::Exact(
                            ReceiptSet::new([committed.receipt])
                                .map_err(|error| post_commit_error(LABEL, error.into()))?,
                        ),
                    },
                ));
            }
            results[index] = Some(json!({"index": index, "ok": true}));
        }
        // Exact revisions already carry current placement. Only missing rows need a head read.
        if !fallback_requests.is_empty() {
            let (fallback_projects, fallback_reqs): (Vec<_>, Vec<_>) =
                fallback_requests.into_iter().unzip();
            let sources: Vec<_> = fallback_reqs.iter().map(|req| req.note.clone()).collect();
            let heads = call
                .registry
                .engine
                .get_note_metadata_batch(confined.clone(), fallback_reqs)
                .await
                .map_err(receipt_error)?;
            if heads.len() != sources.len() {
                return Err(mismatch());
            }
            confined = call
                .confine_post_write_scope(confined)
                .await
                .map_err(receipt_error)?;
            for ((source_project, source), head) in
                fallback_projects.into_iter().zip(sources).zip(heads)
            {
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
                hidden_sources.push((source_project, current));
            }
        }
        let had_hidden_any = !hidden_targets.is_empty() || !hidden_sources.is_empty();
        if had_hidden_any {
            let metas: Vec<_> = hidden_targets
                .iter()
                .map(|(_, m)| m.clone())
                .chain(hidden_sources.iter().map(|(_, m)| m.clone()))
                .collect();
            preload_hidden_note_containers(call, &confined, &metas)
                .await
                .map_err(receipt_error)?;
            confined = call
                .reconfine_post_write_keeping_caches(confined)
                .await
                .map_err(receipt_error)?;
            for (target_id, current) in hidden_targets {
                let meta_project = current.current_project().map(|p| p.folder_id);
                let (live_project, next_confined) = witness_hidden_note_container(
                    call,
                    &confined,
                    &current,
                    corpus::ReadOnlyReconfinement::Immediate,
                )
                .await
                .map_err(receipt_error)?;
                confined = next_confined;
                if planned_target_projects
                    .get(&target_id)
                    .is_some_and(|planned| {
                        planned
                            .iter()
                            .any(|p| p != &live_project || p != &meta_project)
                    })
                {
                    target_drifted = true;
                }
            }
            for (source_project, current) in hidden_sources {
                let meta_project = current.current_project().map(|p| p.folder_id);
                let (live_project, next_confined) = witness_hidden_note_container(
                    call,
                    &confined,
                    &current,
                    corpus::ReadOnlyReconfinement::Immediate,
                )
                .await
                .map_err(receipt_error)?;
                confined = next_confined;
                if meta_project != source_project || live_project != source_project {
                    source_drifted = true;
                }
            }
        }
        if !committed_plans
            .iter()
            .all(|plan| plan_allowed_post_write(&confined, plan))
            || !crate::mcp::egress_allowed_under_scope(&confined, &committed_egress)
            || !crate::mcp::egress_allowed_under_scope(
                &confined,
                &call.egress_delta_since(plan_checkpoint),
            )
        {
            return Err(receipt_error(DomainError::ResourceNotFound.into()));
        }
        if target_drifted || source_drifted {
            corpus::witness_folder_project_change(call, &confined).map_err(receipt_error)?;
        }
        call.merge_egress(committed_egress).map_err(receipt_error)?;
        if !witnessed_targets.is_empty() {
            return Ok(true);
        }
        if had_hidden_any || had_preexisting_folders {
            let post_render_space =
                super::super::session::readable_space(call, &scope.scope().space_id)
                    .await
                    .map_err(receipt_error)?;
            let post_render_snap = (post_render_space.history, post_render_space.last_seq);
            let seq_moved = post_render_snap != pre_render_snap
                || (had_preexisting_folders && pre_plan_snap != Some(&post_render_snap));
            return Ok(seq_moved);
        }
        return Ok(false);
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
    Ok(false)
}

async fn settle_single_link_hidden_error(
    call: &ToolCallContext<'_>,
    pre_commit: BranchEgressScope,
    post_scope: SpaceContext,
    plan: &LinkPlan,
    collapsed: PortError,
) -> PortError {
    let confirmed_target_witness = if call.is_in_app()
        && let Target::Stable { note, .. } = &plan.target
    {
        let delta = call.egress_delta_since(&pre_commit);
        let space_id = &post_scope.scope().space_id;
        let had_space_metadata = delta.space_metadata.contains(space_id);
        let had_space_projects = delta.space_projects.contains(space_id);
        delta
            .notes
            .iter()
            .rev()
            .find(|w| w.reference.note_id == *note)
            .map(|w| {
                (
                    w.project.clone(),
                    w.class,
                    had_space_metadata,
                    had_space_projects,
                )
            })
    } else {
        None
    };
    call.rollback_uncommitted_hidden(pre_commit, &collapsed);
    // If target `T` was already admitted during hydration and remains live,
    // visible, and unchanged after `S` vanished or access narrowed to `T`'s
    // project at the write fence, preserve its confirmed egress witness (and
    // any still-authorized Space-wide witnesses) on `commits_on_error`.
    if let Some((confirmed_project, confirmed_class, had_space_metadata, had_space_projects)) =
        confirmed_target_witness
        && notarium_core::auth::PendingTaint::commits_on_error(&collapsed)
        && let Target::Stable { note, .. } = &plan.target
    {
        let pre_confined = match call.confine_post_write_scope(post_scope).await {
            Ok(scope) => scope,
            Err(err) if corpus::hidden(&err) => return collapsed,
            Err(err) => return err,
        };
        let metas = match call
            .fetch_live_note_metadata_chunked(&pre_confined, std::slice::from_ref(note))
            .await
        {
            Ok(metas) => metas,
            Err(err) if corpus::hidden(&err) => return collapsed,
            Err(err) => return err,
        };
        let post_confined = match call.confine_post_write_scope(pre_confined).await {
            Ok(scope) => scope,
            Err(err) if corpus::hidden(&err) => return collapsed,
            Err(err) => return err,
        };
        let space_id = &post_confined.scope().space_id;
        let space_wide_ok = (!had_space_metadata && !had_space_projects)
            || post_confined.auth().can_access_space_wide(space_id);
        if space_wide_ok
            && let Some(meta) = metas.get(note).filter(|meta| {
                !is_note_metadata_hidden(meta, false)
                    && meta.can_view(post_confined.auth()).is_ok()
                    && post_confined
                        .auth()
                        .spaces()
                        .get(space_id)
                        .is_some_and(|grant| grant.read_classes.contains(&meta.current_class()))
                    && meta.current_project().map(|p| p.folder_id) == confirmed_project
                    && meta.current_class() == confirmed_class
            })
        {
            if let Err(err) = corpus::note_metadata(call, &post_confined, meta).await {
                if !corpus::hidden(&err) {
                    return err;
                }
            } else {
                if had_space_metadata && let Err(err) = call.record_space_metadata_witness(space_id)
                {
                    return err;
                }
                if had_space_projects && let Err(err) = call.record_space_projects_witness(space_id)
                {
                    return err;
                }
            }
        }
    }
    collapsed
}

async fn single(call: &mut ToolCallContext<'_>, input: LinkInput) -> Result<Value, PortError> {
    let pre_commit = call.egress_checkpoint();
    let mut observed_scope: Option<ObservedLinkScope> = None;
    let mut observed_targets = BTreeSet::new();
    let (journaled, replayed): (JournaledLinkPlan, bool) = match call
        .journal_plan("link-route", || async {
            let source = NoteId::parse(&input.source)?;
            let plan = plan_link(
                call,
                source,
                &input.edge,
                true,
                &mut observed_scope,
                &mut observed_targets,
                corpus::ReadOnlyReconfinement::Immediate,
            )
            .await?;
            Ok(plan.to_journaled())
        })
        .await
    {
        Ok(pair) => pair,
        Err(error) => {
            let required = observed_scope.as_ref().map(|(scope, class, project)| {
                (
                    scope,
                    Some(*class),
                    Some(super::super::RequiredProjectScope::from_option(
                        project.as_ref(),
                    )),
                )
            });
            return Err(call
                .settle_pre_commit_error_delta_checked(pre_commit, required, error, |live| {
                    let space_id = &live.scope().space_id;
                    let Some(grant) = live.auth().spaces().get(space_id) else {
                        return false;
                    };
                    observed_targets.iter().all(|(project, class)| {
                        grant.read_classes.contains(class)
                            && match project {
                                Some(project) => live.auth().can_access_project(space_id, project),
                                None => live.auth().can_access_space_wide(space_id),
                            }
                    })
                })
                .await);
        }
    };
    if !replayed {
        // Drop pre-hydration planning witnesses so `hydrate_journaled` is
        // the single source of live pre-write witnesses and an
        // `authorize_source` `SpaceReadOnly` cannot leak `plan_link`'s target.
        call.rollback_egress(pre_commit.clone());
    }
    if journaled.expected_revision.is_none() || journaled.source != NoteId::parse(&input.source)? {
        return Err(invalid(ValidationReason::InvalidState));
    }
    let mut static_space_readonly = false;
    let prepared: Result<_, PortError> = async {
        let scope = call.confined_space(journaled.scope.clone()).await?;
        static_space_readonly = true;
        call.authorize_space_write(&scope)?;
        static_space_readonly = false;
        let (plan, proof, _) = hydrate_journaled(
            call,
            &scope,
            journaled.clone(),
            &input.edge,
            replayed,
            &pre_commit,
            &mut observed_targets,
            false,
            corpus::ReadOnlyReconfinement::Immediate,
        )
        .await?;
        Ok((scope, plan, proof))
    }
    .await;
    let (scope, plan, proof) = match prepared {
        Ok(tuple) => tuple,
        Err(error) => {
            let is_static_ro = static_space_readonly
                && matches!(error, PortError::Domain(DomainError::SpaceReadOnly));
            let required_scope = if is_static_ro {
                (&journaled.scope, None, None)
            } else {
                (
                    &journaled.scope,
                    Some(journaled.source_class),
                    Some(super::super::RequiredProjectScope::from_option(
                        journaled.source_project.as_ref(),
                    )),
                )
            };
            return Err(call
                .settle_pre_commit_error_delta_checked(
                    pre_commit,
                    Some(required_scope),
                    error,
                    |live| {
                        if is_static_ro {
                            return true;
                        }
                        let space_id = &live.scope().space_id;
                        let Some(grant) = live.auth().spaces().get(space_id) else {
                            return false;
                        };
                        observed_targets.iter().all(|(project, class)| {
                            grant.read_classes.contains(class)
                                && match project {
                                    Some(project) => {
                                        live.auth().can_access_project(space_id, project)
                                    }
                                    None => live.auth().can_access_space_wide(space_id),
                                }
                        })
                    },
                )
                .await);
        }
    };
    let identity = call.command_identity(&plan.scope, "link", 0);
    let required_project =
        super::super::RequiredProjectScope::from_option(plan.source_project.as_ref());
    let writer = match call.corpus_writer(scope.clone()).await {
        Ok(writer) => {
            if call.is_in_app() {
                let space_id = &scope.scope().space_id;
                let grant = writer.auth().spaces().get(space_id);
                let class_ok = grant.is_some_and(|g| g.read_classes.contains(&plan.source_class));
                let project_ok = match required_project {
                    super::super::RequiredProjectScope::Project(project) => {
                        writer.auth().can_access_project(space_id, project)
                    }
                    super::super::RequiredProjectScope::SpaceWide => {
                        writer.auth().can_access_space_wide(space_id)
                    }
                };
                let delta = call.egress_delta_since(&pre_commit);
                if !class_ok
                    || !project_ok
                    || !plan_allowed_post_write(&writer, &plan)
                    || !crate::mcp::egress_allowed_under_scope(&writer, &delta)
                {
                    if call.has_real_commit() {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let post_scope = call.post_write_scope(&writer)?;
                    return Err(Box::pin(settle_single_link_hidden_error(
                        call,
                        pre_commit,
                        post_scope,
                        &plan,
                        DomainError::ResourceNotFound.into(),
                    ))
                    .await);
                }
            }
            writer
        }
        Err(error) => {
            if call.is_in_app() && !call.has_real_commit() && corpus::provider_hidden(&error) {
                let collapsed = call.collapse_hidden(error);
                match call.refresh_space(&scope) {
                    Ok(post_scope) => {
                        return Err(Box::pin(settle_single_link_hidden_error(
                            call, pre_commit, post_scope, &plan, collapsed,
                        ))
                        .await);
                    }
                    Err(refresh_err) => {
                        call.rollback_egress(pre_commit);
                        return Err(refresh_err);
                    }
                }
            }
            return Err(Box::pin(call.settle_pre_write_writer_error_checked(
                pre_commit,
                scope.scope(),
                Some(plan.source_class),
                Some(required_project),
                error,
                |live| plan_allowed_post_write(live, &plan),
            ))
            .await);
        }
    };
    let post_scope = call.post_write_scope(&writer)?;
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
                return Err(Box::pin(settle_single_link_hidden_error(
                    call, pre_commit, post_scope, &plan, collapsed,
                ))
                .await);
            }
            if !PendingTaint::commits_on_error(&error) {
                if !call.has_real_commit() {
                    call.rollback_egress(pre_commit);
                }
                return Err(error);
            }
            let witness: Result<(), PortError> = async {
                super::super::note_tools::witness_commit_note_error(
                    call,
                    &post_scope,
                    &plan.source,
                    plan.source_class,
                    plan.source_project.as_ref(),
                    &error,
                    super::super::note_tools::CommitErrorTarget::Note(if plan.source_drifted {
                        super::super::note_tools::SpaceWitness::ProjectDrift
                    } else {
                        super::super::note_tools::SpaceWitness::None
                    }),
                )
                .await?;
                if call.is_in_app() && PendingTaint::commits_on_error(&error) {
                    let confined = call
                        .confine_post_write_scope(post_scope.clone())
                        .await
                        .map_err(|err| call.collapse_hidden(err))?;
                    if !plan_allowed_post_write(&confined, &plan) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let pre_delta = call.egress_delta_since(&pre_commit);
                    if !crate::mcp::egress_allowed_under_scope(&confined, &pre_delta) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let target_note = match &plan.target {
                        Target::Stable { note, .. }
                            if pre_delta
                                .notes
                                .iter()
                                .any(|witness| &witness.reference.note_id == note) =>
                        {
                            Some(note.clone())
                        }
                        _ => None,
                    };
                    let mut note_ids: BTreeSet<NoteId> = pre_delta
                        .notes
                        .iter()
                        .filter(|w| w.reference.note_id != plan.source)
                        .map(|w| w.reference.note_id.clone())
                        .collect();
                    if let Some(note) = &target_note {
                        note_ids.insert(note.clone());
                    }
                    let folder_ids: Vec<FolderId> = pre_delta
                        .folders
                        .iter()
                        .map(|w| w.reference.folder_id.clone())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    if !note_ids.is_empty() || !folder_ids.is_empty() {
                        if pre_delta
                            .notes
                            .iter()
                            .any(|w| w.reference.note_id == plan.source)
                        {
                            note_ids.insert(plan.source.clone());
                        }
                        let mut metas = if note_ids.is_empty() {
                            BTreeMap::new()
                        } else {
                            let ids: Vec<_> = note_ids.into_iter().collect();
                            match call.fetch_live_note_metadata_chunked(&confined, &ids).await {
                                Ok(metas) => metas,
                                Err(err) if corpus::hidden(&err) => {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                                Err(err) => return Err(err),
                            }
                        };
                        let live_folders = if folder_ids.is_empty() {
                            BTreeMap::new()
                        } else {
                            match call
                                .fetch_live_folder_projects(&confined, &folder_ids)
                                .await
                            {
                                Ok(folders) => folders,
                                Err(err) if corpus::hidden(&err) => {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                                Err(err) => return Err(err),
                            }
                        };
                        let mut reconfined = call
                            .confine_post_write_scope(confined.clone())
                            .await
                            .map_err(|err| call.collapse_hidden(err))?;
                        if !plan_allowed_post_write(&reconfined, &plan) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        if !pre_delta
                            .folders
                            .iter()
                            .all(|w| live_folders.get(&w.reference.folder_id) == Some(&w.project))
                        {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        for w in &pre_delta.notes {
                            if target_note.as_ref() == Some(&w.reference.note_id) {
                                continue;
                            }
                            let Some(meta) = metas.get(&w.reference.note_id) else {
                                return Err(DomainError::ResourceNotFound.into());
                            };
                            if is_note_metadata_hidden(meta, false)
                                || meta.can_view(reconfined.auth()).is_err()
                                || meta.current_project().map(|p| p.folder_id) != w.project
                                || meta.current_class() != w.class
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                        }
                        if let Target::Stable { note, project, .. } = &plan.target
                            && target_note.as_ref() == Some(note)
                        {
                            let strip_set: BTreeSet<NoteId> = [note.clone()].into_iter().collect();
                            call.strip_egress_notes_since(&pre_commit, &strip_set);
                            let live = metas.remove(note).ok_or(DomainError::ResourceNotFound)?;
                            if is_note_metadata_hidden(&live, true)
                                || !reconfined
                                    .auth()
                                    .spaces()
                                    .get(&reconfined.scope().space_id)
                                    .is_some_and(|grant| {
                                        grant.read_classes.contains(&live.current_class())
                                    })
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            match corpus::note_metadata(call, &reconfined, &live).await {
                                Ok(()) => {
                                    if live.current_project().map(|p| p.folder_id) != *project {
                                        corpus::witness_folder_project_change(call, &reconfined)
                                            .map_err(|err| call.collapse_hidden(err))?;
                                    }
                                }
                                Err(err)
                                    if corpus::hidden(&err)
                                        && (live.lifecycle() == Lifecycle::Trashed
                                            || live.current_lifecycle() == Lifecycle::Trashed) =>
                                {
                                    let meta_project = live.current_project().map(|p| p.folder_id);
                                    let (live_project, next_reconfined) =
                                        witness_hidden_note_container(
                                            call,
                                            &reconfined,
                                            &live,
                                            corpus::ReadOnlyReconfinement::Immediate,
                                        )
                                        .await
                                        .map_err(|err| call.collapse_hidden(err))?;
                                    reconfined = next_reconfined;
                                    if !plan_allowed_post_write(&reconfined, &plan) {
                                        return Err(DomainError::ResourceNotFound.into());
                                    }
                                    if meta_project != *project || live_project != *project {
                                        corpus::witness_folder_project_change(call, &reconfined)
                                            .map_err(|err| call.collapse_hidden(err))?;
                                    }
                                }
                                Err(err) if corpus::hidden(&err) => {
                                    return Err(DomainError::ResourceNotFound.into());
                                }
                                Err(err) => return Err(err),
                            }
                        }
                        if !crate::mcp::egress_allowed_under_scope(
                            &reconfined,
                            &call.egress_delta_since(&pre_commit),
                        ) {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    }
                }
                Ok(())
            }
            .await;
            if let Err(err) = witness {
                if !call.has_real_commit() {
                    call.rollback_egress(pre_commit);
                }
                return Err(call.collapse_hidden(err));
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
    trashed_target: Option<DeferredTrashedTarget>,
    egress: BranchEgressScope,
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

async fn abort_links_many_batch(
    call: &ToolCallContext<'_>,
    plan_checkpoint: &BranchEgressScope,
    current: &[Prepared],
    remaining: &BTreeMap<SpaceId, Vec<Prepared>>,
    error: PortError,
) -> PortError {
    if crate::mcp::should_abort_tentative_plans(&error) {
        call.abort_tentative_plans().await;
    }
    if !call.has_real_commit() {
        call.rollback_egress(plan_checkpoint.clone());
    } else if !call.egress_overflowed() && PendingTaint::commits_on_error(&error) {
        for ready in current.iter().chain(remaining.values().flatten()) {
            if let Err(overflow) = call.merge_egress(ready.egress.clone()) {
                return links_many_batch_error(call, overflow);
            }
        }
    }
    links_many_batch_error(call, error)
}

async fn abort_links_many_item(
    call: &ToolCallContext<'_>,
    plan_checkpoint: &BranchEgressScope,
    item_cp: BranchEgressScope,
    remaining: &BTreeMap<SpaceId, Vec<Prepared>>,
    error: PortError,
) -> PortError {
    call.restore_egress(item_cp);
    abort_links_many_batch(call, plan_checkpoint, &[], remaining, error).await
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
    struct PlanningFailedItem {
        index: usize,
        delta: BranchEgressScope,
        required_scope: Option<(HistoryScope, Option<DocClass>, Option<Option<FolderId>>)>,
        target_scopes: BTreeSet<(Option<FolderId>, DocClass)>,
    }
    let plan_checkpoint = call.egress_checkpoint();
    let mut planning_failed: Vec<PlanningFailedItem> = Vec::new();
    let mut space_pre_plan_snaps: BTreeMap<SpaceId, (HistoryScope, SpaceSeq)> = BTreeMap::new();
    for (index, input) in inputs.into_iter().enumerate() {
        let ordinal = u16::try_from(index).map_err(|_| invalid(ValidationReason::InvalidLimit))?;
        let label = format!("link-route-{ordinal}");
        let observe_rev = source_counts.get(&input.source).copied().unwrap_or(0) == 1
            && input.edge.to_title.is_some();
        let item_checkpoint = call.egress_checkpoint();
        let mut observed_scope: Option<ObservedLinkScope> = None;
        let mut observed_targets = BTreeSet::new();
        let mut post_journal_scope: Option<ObservedLinkScope> = None;
        let mut static_space_readonly = false;
        let planned = async {
            let (journaled, replayed): (JournaledLinkPlan, bool) = call
                .journal_plan(&label, || async {
                    let source = NoteId::parse(&input.source)?;
                    let plan = plan_link(
                        call,
                        source,
                        &input.edge,
                        observe_rev,
                        &mut observed_scope,
                        &mut observed_targets,
                        corpus::ReadOnlyReconfinement::DeferredToBatchCut,
                    )
                    .await?;
                    Ok(plan.to_journaled())
                })
                .await?;
            post_journal_scope = Some((
                journaled.scope.clone(),
                journaled.source_class,
                journaled.source_project.clone(),
            ));
            if !replayed {
                // Drop pre-hydration planning witnesses so `hydrate_journaled` is
                // the single source of live pre-write witnesses and an
                // `authorize_source` `SpaceReadOnly` cannot leak `plan_link`'s target.
                call.rollback_egress(item_checkpoint.clone());
            }
            if journaled.source != NoteId::parse(&input.source)?
                || journaled.expected_revision.is_some() != observe_rev
            {
                return Err(invalid(ValidationReason::InvalidState));
            }
            let scope = call.confined_space(journaled.scope.clone()).await?;
            static_space_readonly = true;
            call.authorize_space_write(&scope)?;
            static_space_readonly = false;
            if call.is_in_app() && !space_pre_plan_snaps.contains_key(&journaled.scope.space_id) {
                let live =
                    super::super::session::readable_space(call, &journaled.scope.space_id).await?;
                space_pre_plan_snaps.insert(
                    journaled.scope.space_id.clone(),
                    (live.history, live.last_seq),
                );
            }
            let (plan, proof, trashed_target) = hydrate_journaled(
                call,
                &scope,
                journaled,
                &input.edge,
                replayed,
                &item_checkpoint,
                &mut observed_targets,
                true,
                corpus::ReadOnlyReconfinement::DeferredToBatchCut,
            )
            .await?;
            Ok::<_, PortError>((plan, proof, trashed_target))
        }
        .await;
        match planned {
            Ok((plan, proof, trashed_target)) => {
                batches
                    .entry(plan.scope.space_id.clone())
                    .or_default()
                    .push(Prepared {
                        ordinal,
                        plan,
                        proof,
                        trashed_target,
                        egress: call.take_egress_since(item_checkpoint),
                    });
            }
            Err(PortError::Domain(error)) if !call.egress_overflowed() && item_error(&error) => {
                let hidden = corpus::provider_hidden(&PortError::Domain(error.clone()));
                if call.is_in_app() {
                    let delta = call.take_egress_since(item_checkpoint);
                    let required_scope = if hidden {
                        None
                    } else if let Some((scope, class, project)) =
                        post_journal_scope.or(observed_scope)
                    {
                        if static_space_readonly && matches!(error, DomainError::SpaceReadOnly) {
                            Some((scope, None, None))
                        } else {
                            Some((scope, Some(class), Some(project)))
                        }
                    } else {
                        None
                    };
                    let target_scopes = if hidden
                        || (static_space_readonly && matches!(error, DomainError::SpaceReadOnly))
                    {
                        BTreeSet::new()
                    } else {
                        observed_targets
                    };
                    if !hidden
                        && (!delta.is_empty()
                            || required_scope.is_some()
                            || !target_scopes.is_empty())
                    {
                        planning_failed.push(PlanningFailedItem {
                            index,
                            delta,
                            required_scope,
                            target_scopes,
                        });
                    }
                }
                call.abort_tentative_key(call.command_key(&label, 0)).await;
                let code = call.batch_domain_error_code(&error);
                results[index] = Some(json!({"index": index, "ok": false, "error": code}));
            }
            Err(error) => {
                // Nothing has committed during planning and zero per-item results
                // are returned; roll back uncommitted buffered item deltas instead
                // of blindly merging unverified witnesses on fatal errors.
                call.rollback_egress(plan_checkpoint);
                return Err(call.collapse_hidden(error));
            }
        }
    }
    let batch_count = batches.len();
    let mut any_failed_confined_none = false;
    let mut any_succeeded = false;
    let mut any_live_committed_targets = false;
    let mut any_failed_mid_loop_async = false;
    let mut any_mixed_committed_and_failed = false;
    let mut all_committed_plans: Vec<LinkPlan> = Vec::new();
    let mut all_accepted_failed: Vec<(usize, LinkPlan, BranchEgressScope, bool)> = Vec::new();
    struct LinksManyRejectOut<'a> {
        results: &'a mut [Option<Value>],
        accepted_failed: &'a mut Vec<(usize, LinkPlan, BranchEgressScope, bool)>,
        any_failed_confined_none: &'a mut bool,
        any_failed_mid_loop_async: &'a mut bool,
    }
    async fn reject_links_many_items(
        call: &ToolCallContext<'_>,
        items: impl IntoIterator<Item = Prepared>,
        domain: &DomainError,
        space_level_hidden: bool,
        out: &mut LinksManyRejectOut<'_>,
    ) {
        let port_error = PortError::Domain(domain.clone());
        let should_abort = super::super::should_abort_tentative_plans(&port_error);
        let hidden = call.is_in_app() && corpus::provider_hidden(&port_error);
        let code = call.batch_domain_error_code(domain);
        for prepared in items {
            if should_abort {
                call.abort_tentative_key(
                    call.command_key(&format!("link-route-{}", prepared.ordinal), 0),
                )
                .await;
            }
            let index = usize::from(prepared.ordinal);
            out.results[index] = Some(json!({
                "index": index,
                "ok": false,
                "error": code,
            }));
            if call.is_in_app() && !hidden {
                out.accepted_failed
                    .push((index, prepared.plan, prepared.egress, false));
                *out.any_failed_mid_loop_async = true;
            }
        }
        if hidden && space_level_hidden {
            *out.any_failed_confined_none = true;
        }
    }
    while let Some((_, mut batch)) = batches.pop_first() {
        let mut reject_out = LinksManyRejectOut {
            results: &mut results,
            accepted_failed: &mut all_accepted_failed,
            any_failed_confined_none: &mut any_failed_confined_none,
            any_failed_mid_loop_async: &mut any_failed_mid_loop_async,
        };
        let (mut scope, mut post_scope) =
            match call.confined_space(batch[0].plan.scope.clone()).await {
                Ok(scope) => {
                    let post_scope = scope.clone();
                    (scope, post_scope)
                }
                Err(PortError::Domain(error)) if item_error(&error) => {
                    reject_links_many_items(call, batch, &error, true, &mut reject_out).await;
                    continue;
                }
                Err(error) => {
                    return Err(abort_links_many_batch(
                        call,
                        &plan_checkpoint,
                        &batch,
                        &batches,
                        error,
                    )
                    .await);
                }
            };
        if call.is_in_app() && batch.iter().any(|p| p.trashed_target.is_some()) {
            let mut preload_metas = Vec::new();
            let mut surviving = Vec::with_capacity(batch.len());
            let mut iter = batch.into_iter();
            while let Some(prepared) = iter.next() {
                if let Some((_, meta)) = &prepared.trashed_target {
                    if meta.can_view(scope.auth()).is_err() {
                        reject_links_many_items(
                            call,
                            [prepared],
                            &DomainError::ResourceNotFound,
                            false,
                            &mut reject_out,
                        )
                        .await;
                        continue;
                    }
                    match corpus::admit_note_metadata_write(call, &scope, meta).await {
                        Ok(()) => preload_metas.push(meta.clone()),
                        Err(PortError::Domain(domain)) if item_error(&domain) => {
                            reject_links_many_items(
                                call,
                                [prepared],
                                &domain,
                                false,
                                &mut reject_out,
                            )
                            .await;
                            continue;
                        }
                        Err(err) => {
                            surviving.push(prepared);
                            surviving.extend(iter);
                            return Err(abort_links_many_batch(
                                call,
                                &plan_checkpoint,
                                &surviving,
                                &batches,
                                err,
                            )
                            .await);
                        }
                    }
                }
                surviving.push(prepared);
            }
            batch = surviving;
            if batch.is_empty() {
                continue;
            }
            if !preload_metas.is_empty() {
                let mut preload_ok = true;
                if let Err(err) = preload_hidden_note_containers(call, &scope, &preload_metas).await
                {
                    if let PortError::Domain(domain) = &err
                        && item_error(domain)
                    {
                        let (trashed_items, live_items): (Vec<_>, Vec<_>) =
                            batch.into_iter().partition(|p| p.trashed_target.is_some());
                        reject_links_many_items(
                            call,
                            trashed_items,
                            domain,
                            live_items.is_empty(),
                            &mut reject_out,
                        )
                        .await;
                        batch = live_items;
                        if batch.is_empty() {
                            continue;
                        }
                        preload_ok = false;
                    } else {
                        return Err(abort_links_many_batch(
                            call,
                            &plan_checkpoint,
                            &batch,
                            &batches,
                            err,
                        )
                        .await);
                    }
                }
                if preload_ok {
                    scope = match call.reconfine_post_write_keeping_caches(scope).await {
                        Ok(reconfined) => reconfined,
                        Err(PortError::Domain(domain)) if item_error(&domain) => {
                            reject_links_many_items(call, batch, &domain, true, &mut reject_out)
                                .await;
                            continue;
                        }
                        Err(err) => {
                            return Err(abort_links_many_batch(
                                call,
                                &plan_checkpoint,
                                &batch,
                                &batches,
                                err,
                            )
                            .await);
                        }
                    };
                    post_scope = scope.clone();
                    let mut witnessed_batch = Vec::with_capacity(batch.len());
                    let mut iter = batch.into_iter();
                    while let Some(mut prepared) = iter.next() {
                        if let Some((planned_project, meta)) = prepared.trashed_target.take() {
                            let item_cp = call.egress_checkpoint();
                            let witnessed: Result<(), PortError> = async {
                                let live_project = meta.current_project().map(|p| p.folder_id);
                                let (container_project, next_scope) =
                                    witness_hidden_note_container(
                                        call,
                                        &scope,
                                        &meta,
                                        corpus::ReadOnlyReconfinement::DeferredToBatchCut,
                                    )
                                    .await?;
                                if live_project != planned_project
                                    || container_project != planned_project
                                {
                                    corpus::witness_folder_project_change(call, &next_scope)?;
                                }
                                Ok(())
                            }
                            .await;
                            match witnessed {
                                Ok(()) => {
                                    let delta = call.take_egress_since(item_cp);
                                    prepared.egress.merge_from(&delta);
                                    witnessed_batch.push(prepared);
                                }
                                Err(PortError::Domain(domain)) if item_error(&domain) => {
                                    call.restore_egress(item_cp);
                                    reject_links_many_items(
                                        call,
                                        [prepared],
                                        &domain,
                                        false,
                                        &mut reject_out,
                                    )
                                    .await;
                                }
                                Err(err) => {
                                    call.restore_egress(item_cp);
                                    witnessed_batch.push(prepared);
                                    witnessed_batch.extend(iter);
                                    return Err(abort_links_many_batch(
                                        call,
                                        &plan_checkpoint,
                                        &witnessed_batch,
                                        &batches,
                                        err,
                                    )
                                    .await);
                                }
                            }
                        } else {
                            witnessed_batch.push(prepared);
                        }
                    }
                    batch = witnessed_batch;
                    if batch.is_empty() {
                        continue;
                    }
                }
            }
        }
        let mut outcomes: Vec<Option<Result<Committed<NoteRevision>, DomainError>>> =
            vec![None; batch.len()];
        let mut live_positions = Vec::new();
        let mut mutations = Vec::new();
        let mut writer_error: Option<DomainError> = None;
        for (pos, prepared) in batch.iter().enumerate() {
            if let Err(error) = scope.scope().check(&prepared.plan.scope) {
                if !item_error(&error) {
                    return Err(abort_links_many_batch(
                        call,
                        &plan_checkpoint,
                        &batch,
                        &batches,
                        error.into(),
                    )
                    .await);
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
                    Err(error) => {
                        return Err(abort_links_many_batch(
                            call,
                            &plan_checkpoint,
                            &batch,
                            &batches,
                            error,
                        )
                        .await);
                    }
                };
                post_scope = call
                    .post_write_scope(&writer)
                    .map_err(|err| links_many_batch_error(call, err))?;
                if call.is_in_app()
                    && (!plan_allowed_post_write(&writer, &prepared.plan)
                        || !crate::mcp::egress_allowed_under_scope(&writer, &prepared.egress))
                {
                    outcomes[pos] = Some(Err(DomainError::ResourceNotFound));
                    continue;
                }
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
                    Err(error) => {
                        return Err(abort_links_many_batch(
                            call,
                            &plan_checkpoint,
                            &batch,
                            &batches,
                            error,
                        )
                        .await);
                    }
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
                    Err(error) => {
                        return Err(abort_links_many_batch(
                            call,
                            &plan_checkpoint,
                            &batch,
                            &batches,
                            error,
                        )
                        .await);
                    }
                }
            };
            if let Some(writer) = writer {
                post_scope = call
                    .post_write_scope(&writer)
                    .map_err(|err| links_many_batch_error(call, err))?;
                if call.is_in_app() {
                    let mut kept_positions = Vec::with_capacity(live_positions.len());
                    let mut kept_mutations = Vec::with_capacity(mutations.len());
                    for (pos, mutation) in live_positions.into_iter().zip(mutations) {
                        if plan_allowed_post_write(&writer, &batch[pos].plan)
                            && crate::mcp::egress_allowed_under_scope(&writer, &batch[pos].egress)
                        {
                            kept_positions.push(pos);
                            kept_mutations.push(mutation);
                        } else {
                            outcomes[pos] = Some(Err(DomainError::ResourceNotFound));
                        }
                    }
                    live_positions = kept_positions;
                    mutations = kept_mutations;
                }
                if !mutations.is_empty() {
                    match call
                        .registry
                        .engine
                        .link_many(writer, LinkBatch { items: mutations })
                        .await
                    {
                        Ok(response) => {
                            if response.items.len() != live_positions.len() {
                                for (&pos, outcome) in live_positions.iter().zip(&response.items) {
                                    let route_key = call.command_key(
                                        &format!("link-route-{}", batch[pos].ordinal),
                                        0,
                                    );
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
                        Err(error) => {
                            return Err(abort_links_many_batch(
                                call,
                                &plan_checkpoint,
                                &batch,
                                &batches,
                                error,
                            )
                            .await);
                        }
                    }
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
                    let code = call.batch_domain_error_code(&error);
                    results[index] = Some(json!({
                        "index": index,
                        "ok": false,
                        "error": code,
                    }));
                    if call.is_in_app() {
                        failed_witnesses.push((index, prepared, error));
                    }
                }
            }
        }
        if let Some(error) = failure {
            if call.has_real_commit() && PendingTaint::commits_on_error(&error) {
                for (_, prepared, _) in &committed_items {
                    abort_egress.merge_from(&prepared.egress);
                }
                for (_, prepared, _) in &failed_witnesses {
                    abort_egress.merge_from(&prepared.egress);
                }
                call.merge_egress(abort_egress)
                    .map_err(|err| links_many_batch_error(call, err))?;
            }
            return Err(abort_links_many_batch(call, &plan_checkpoint, &[], &batches, error).await);
        }
        let had_committed_in_space = !committed_items.is_empty();
        any_succeeded |= had_committed_in_space;
        any_mixed_committed_and_failed |= had_committed_in_space && !failed_witnesses.is_empty();
        let space_committed_plans: Vec<LinkPlan> = if call.is_in_app() {
            committed_items
                .iter()
                .map(|(_, prepared, _)| prepared.plan.clone())
                .collect()
        } else {
            Vec::new()
        };
        let pre_plan_snap = space_pre_plan_snaps.get(&post_scope.scope().space_id);
        any_live_committed_targets |= Box::pin(render_batch(
            call,
            &post_scope,
            committed_items,
            &mut results,
            &plan_checkpoint,
            pre_plan_snap,
        ))
        .await?;
        if !failed_witnesses.is_empty() {
            let failed_confined = match call.confine_post_write_scope(post_scope.clone()).await {
                Ok(confined) => Some(confined),
                Err(error) if corpus::hidden(&error) => None,
                Err(error) => {
                    return Err(abort_links_many_batch(
                        call,
                        &plan_checkpoint,
                        &[],
                        &batches,
                        error,
                    )
                    .await);
                }
            };
            let mut active_failed = Vec::with_capacity(failed_witnesses.len());
            if let Some(confined) = failed_confined {
                for (index, prepared, error) in failed_witnesses {
                    let hidden_err = corpus::provider_hidden(&PortError::Domain(error.clone()));
                    let allowed = if hidden_err {
                        target_allowed_post_write(&confined, &prepared.plan)
                    } else {
                        plan_allowed_post_write(&confined, &prepared.plan)
                    };
                    if allowed {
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
                    let port_err = PortError::Domain(error.clone());
                    !corpus::provider_hidden(&port_err)
                        && (requires_note_origin_only(error)
                            || crate::mcp::is_destination_validation_error(&port_err))
                };
                let origins: BTreeSet<_> = active_failed
                    .iter()
                    .filter(|(_, _, error)| origin_only(error))
                    .map(|(_, prepared, _)| prepared.plan.source.clone())
                    .collect();
                let readonly_sources: BTreeSet<_> = active_failed
                    .iter()
                    .filter(|(_, _, error)| matches!(error, DomainError::SpaceReadOnly))
                    .map(|(_, prepared, _)| prepared.plan.source.clone())
                    .collect();
                let failed_target_ids: BTreeSet<_> = active_failed
                    .iter()
                    .filter_map(|(_, prepared, _)| match &prepared.plan.target {
                        Target::Stable { note, .. } => Some(note.clone()),
                        Target::Authored { .. } => None,
                    })
                    .collect();
                let extra_failed_note_ids: BTreeSet<_> = active_failed
                    .iter()
                    .flat_map(|(_, prepared, _)| {
                        prepared
                            .egress
                            .notes
                            .iter()
                            .filter(|w| w.reference.space_id == confined.scope().space_id)
                            .map(|w| w.reference.note_id.clone())
                    })
                    .collect();
                let all_failed_ids: Vec<_> = origins
                    .iter()
                    .chain(readonly_sources.iter())
                    .chain(failed_target_ids.iter())
                    .chain(extra_failed_note_ids.iter())
                    .cloned()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let failed_folder_ids: Vec<FolderId> = active_failed
                    .iter()
                    .flat_map(|(_, prepared, _)| {
                        prepared
                            .egress
                            .folders
                            .iter()
                            .filter(|w| w.reference.space_id == confined.scope().space_id)
                            .map(|w| w.reference.folder_id.clone())
                    })
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                // Fetch all read-only metadata and folder disclosures before
                // re-confining and before mutating `call.egress`.
                let failed_metas = if all_failed_ids.is_empty() {
                    BTreeMap::new()
                } else {
                    match call
                        .fetch_live_note_metadata_chunked(&confined, &all_failed_ids)
                        .await
                    {
                        Ok(metas) => metas,
                        Err(err) if corpus::hidden(&err) => BTreeMap::new(),
                        Err(err) => {
                            return Err(abort_links_many_batch(
                                call,
                                &plan_checkpoint,
                                &[],
                                &batches,
                                err,
                            )
                            .await);
                        }
                    }
                };
                let live_failed_folders = if failed_folder_ids.is_empty() {
                    BTreeMap::new()
                } else {
                    match call
                        .fetch_live_folder_projects(&confined, &failed_folder_ids)
                        .await
                    {
                        Ok(folders) => folders,
                        Err(err) if corpus::hidden(&err) => BTreeMap::new(),
                        Err(err) => {
                            return Err(abort_links_many_batch(
                                call,
                                &plan_checkpoint,
                                &[],
                                &batches,
                                err,
                            )
                            .await);
                        }
                    }
                };
                let mut post_confined = if all_failed_ids.is_empty() && failed_folder_ids.is_empty()
                {
                    Some(confined.clone())
                } else {
                    match call.confine_post_write_scope(confined.clone()).await {
                        Ok(reconfined) => Some(reconfined),
                        Err(err) if corpus::hidden(&err) => None,
                        Err(err) => {
                            return Err(abort_links_many_batch(
                                call,
                                &plan_checkpoint,
                                &[],
                                &batches,
                                err,
                            )
                            .await);
                        }
                    }
                };
                if let Some(ref pc) = post_confined {
                    // Preload hidden containers for both trashed readonly sources
                    // and trashed failed targets before emitting any witnesses,
                    // then re-confine once if preloading performed async reads.
                    let mut preload_metas = Vec::new();
                    let mut preloaded_ids = BTreeSet::new();
                    for (_, prepared, error) in &active_failed {
                        if !plan_allowed_post_write(pc, &prepared.plan) {
                            continue;
                        }
                        if matches!(error, DomainError::SpaceReadOnly)
                            && let Some(meta) = failed_metas.get(&prepared.plan.source)
                            && meta.authorize_current_space_write(pc.auth()).is_ok()
                            && (meta.lifecycle() == Lifecycle::Trashed
                                || meta.current_lifecycle() == Lifecycle::Trashed)
                            && !is_note_metadata_hidden(meta, true)
                            && meta.can_view(pc.auth()).is_ok()
                            && preloaded_ids.insert(prepared.plan.source.clone())
                        {
                            preload_metas.push(meta.clone());
                        }
                        if !corpus::provider_hidden(&PortError::Domain(error.clone()))
                            && let Target::Stable { note, .. } = &prepared.plan.target
                            && prepared
                                .egress
                                .notes
                                .iter()
                                .any(|w| w.reference.note_id == *note)
                            && let Some(meta) = failed_metas.get(note)
                            && is_note_metadata_hidden(meta, false)
                            && !is_note_metadata_hidden(meta, true)
                            && meta.can_view(pc.auth()).is_ok()
                            && pc
                                .auth()
                                .spaces()
                                .get(&pc.scope().space_id)
                                .is_some_and(|grant| {
                                    grant.read_classes.contains(&meta.current_class())
                                })
                            && preloaded_ids.insert(note.clone())
                        {
                            preload_metas.push(meta.clone());
                        }
                    }
                    if !preload_metas.is_empty() {
                        match preload_hidden_note_containers(call, pc, &preload_metas).await {
                            Ok(()) => {}
                            Err(err) if corpus::hidden(&err) => {}
                            Err(err) => {
                                return Err(abort_links_many_batch(
                                    call,
                                    &plan_checkpoint,
                                    &[],
                                    &batches,
                                    err,
                                )
                                .await);
                            }
                        }
                        post_confined =
                            match call.reconfine_post_write_keeping_caches(pc.clone()).await {
                                Ok(reconfined) => Some(reconfined),
                                Err(err) if corpus::hidden(&err) => None,
                                Err(err) => {
                                    return Err(abort_links_many_batch(
                                        call,
                                        &plan_checkpoint,
                                        &[],
                                        &batches,
                                        err,
                                    )
                                    .await);
                                }
                            };
                    }
                }
                let Some(mut post_confined) = post_confined else {
                    any_failed_confined_none = true;
                    if had_committed_in_space {
                        if !call.has_real_commit() {
                            call.rollback_egress(plan_checkpoint);
                        }
                        return Err(links_many_batch_error(
                            call,
                            DomainError::ResourceNotFound.into(),
                        ));
                    }
                    for (index, _, _) in active_failed {
                        results[index] = Some(json!({
                            "index": index,
                            "ok": false,
                            "error": DomainError::ResourceNotFound.code(),
                        }));
                    }
                    continue;
                };
                let mut accepted_failed: Vec<(usize, LinkPlan, BranchEgressScope, bool)> =
                    Vec::with_capacity(active_failed.len());
                let mut any_mid_loop_async = false;
                for (index, mut prepared, error) in active_failed {
                    let item_cp = call.egress_checkpoint();
                    let hidden_err = corpus::provider_hidden(&PortError::Domain(error.clone()));
                    let folders_fresh = prepared.egress.folders.iter().all(|w| {
                        w.reference.space_id == post_confined.scope().space_id
                            && live_failed_folders.get(&w.reference.folder_id) == Some(&w.project)
                    });
                    let target_note_id = match &prepared.plan.target {
                        Target::Stable { note, .. } => Some(note.clone()),
                        Target::Authored { .. } => None,
                    };
                    let other_notes_fresh = prepared.egress.notes.iter().all(|w| {
                        if target_note_id.as_ref() == Some(&w.reference.note_id) {
                            return true;
                        }
                        w.reference.space_id == post_confined.scope().space_id
                            && failed_metas.get(&w.reference.note_id).is_some_and(|meta| {
                                !is_note_metadata_hidden(meta, false)
                                    && meta.current_project().map(|p| p.folder_id) == w.project
                                    && meta.current_class() == w.class
                            })
                    });
                    let mut admitted = if hidden_err {
                        target_allowed_post_write(&post_confined, &prepared.plan)
                            && other_notes_fresh
                    } else {
                        plan_allowed_post_write(&post_confined, &prepared.plan)
                            && folders_fresh
                            && other_notes_fresh
                    };
                    if hidden_err {
                        prepared.egress.folders.clear();
                    }
                    let mut source_container_drifted = false;
                    if admitted {
                        if origin_only(&error) {
                            admitted = match failed_metas.get(&prepared.plan.source) {
                                Some(current) => {
                                    match corpus::note_metadata(call, &post_confined, current).await
                                    {
                                        Ok(()) => true,
                                        Err(err) if corpus::hidden(&err) => false,
                                        Err(err) => {
                                            return Err(abort_links_many_item(
                                                call,
                                                &plan_checkpoint,
                                                item_cp,
                                                &batches,
                                                err,
                                            )
                                            .await);
                                        }
                                    }
                                }
                                None => false,
                            };
                        } else if matches!(error, DomainError::SpaceReadOnly) {
                            admitted = match failed_metas.get(&prepared.plan.source) {
                                Some(current)
                                    if current
                                        .authorize_current_space_write(post_confined.auth())
                                        .is_err() =>
                                {
                                    match corpus::admit_note_metadata_write(
                                        call,
                                        &post_confined,
                                        current,
                                    )
                                    .await
                                    {
                                        Ok(()) => true,
                                        Err(err) if corpus::hidden(&err) => false,
                                        Err(err) => {
                                            return Err(abort_links_many_item(
                                                call,
                                                &plan_checkpoint,
                                                item_cp,
                                                &batches,
                                                err,
                                            )
                                            .await);
                                        }
                                    }
                                }
                                Some(current) => {
                                    match corpus::note_metadata(call, &post_confined, current).await
                                    {
                                        Ok(()) => true,
                                        Err(err)
                                            if corpus::hidden(&err)
                                                && (current.lifecycle() == Lifecycle::Trashed
                                                    || current.current_lifecycle()
                                                        == Lifecycle::Trashed) =>
                                        {
                                            match corpus::admit_note_metadata_write(
                                                call,
                                                &post_confined,
                                                current,
                                            )
                                            .await
                                            {
                                                Ok(()) => match witness_hidden_note_container(
                                                    call,
                                                    &post_confined,
                                                    current,
                                                    corpus::ReadOnlyReconfinement::DeferredToBatchCut,
                                                )
                                                .await
                                                {
                                                    Ok((container_project, next_confined)) => {
                                                        any_mid_loop_async = true;
                                                        post_confined = next_confined;
                                                        source_container_drifted = container_project
                                                            != prepared.plan.source_project;
                                                        plan_allowed_post_write(
                                                            &post_confined,
                                                            &prepared.plan,
                                                        )
                                                    }
                                                    Err(e) if corpus::hidden(&e) => {
                                                        any_mid_loop_async = true;
                                                        false
                                                    }
                                                    Err(e) => return Err(abort_links_many_item(call, &plan_checkpoint, item_cp, &batches, e).await),
                                                },
                                                Err(e) if corpus::hidden(&e) => false,
                                                Err(e) => return Err(abort_links_many_item(call, &plan_checkpoint, item_cp, &batches, e).await),
                                            }
                                        }
                                        Err(err) if corpus::hidden(&err) => false,
                                        Err(err) => return Err(abort_links_many_item(call, &plan_checkpoint, item_cp, &batches, err).await),
                                    }
                                }
                                None => false,
                            };
                        }
                    }
                    if admitted
                        && !hidden_err
                        && (prepared.plan.source_drifted
                            || source_container_drifted
                            || ((origin_only(&error)
                                || matches!(error, DomainError::SpaceReadOnly))
                                && failed_metas.get(&prepared.plan.source).is_some_and(|meta| {
                                    meta.current_project().map(|p| p.folder_id)
                                        != prepared.plan.source_project
                                })))
                    {
                        match corpus::witness_folder_project_change(call, &post_confined) {
                            Ok(()) => {}
                            Err(err) if corpus::hidden(&err) => admitted = false,
                            Err(err) => {
                                return Err(abort_links_many_item(
                                    call,
                                    &plan_checkpoint,
                                    item_cp,
                                    &batches,
                                    err,
                                )
                                .await);
                            }
                        }
                    }
                    let admitted = if !admitted {
                        false
                    } else if let Target::Stable { note, project, .. } = &prepared.plan.target {
                        let confirmed_target_witness = prepared
                            .egress
                            .notes
                            .iter()
                            .rev()
                            .find(|witness| witness.reference.note_id == *note)
                            .map(|witness| (witness.project.clone(), witness.class));
                        let only_target_notes = prepared
                            .egress
                            .notes
                            .iter()
                            .all(|witness| witness.reference.note_id == *note);
                        // Strip pre-write target witnesses and replace with
                        // verified live target metadata (or container witness if
                        // trashed) so moved/trashed targets never poison
                        // `verify_exact_witnesses_live_tx` or drop `Skill` scope.
                        prepared
                            .egress
                            .notes
                            .retain(|witness| witness.reference.note_id != *note);
                        if let Some((ref confirmed_project, confirmed_class)) =
                            confirmed_target_witness
                            && let Some(meta) = failed_metas.get(note).filter(|meta| {
                                !is_note_metadata_hidden(meta, true)
                                    && meta.can_view(post_confined.auth()).is_ok()
                                    && post_confined
                                        .auth()
                                        .spaces()
                                        .get(&post_confined.scope().space_id)
                                        .is_some_and(|grant| {
                                            grant.read_classes.contains(&meta.current_class())
                                        })
                            })
                        {
                            let live_project = meta.current_project().map(|p| p.folder_id);
                            let live_class = meta.current_class();
                            if !is_note_metadata_hidden(meta, false) {
                                if hidden_err {
                                    if only_target_notes
                                        && live_project == *confirmed_project
                                        && live_class == confirmed_class
                                    {
                                        match corpus::note_metadata(call, &post_confined, meta)
                                            .await
                                        {
                                            Ok(()) => true,
                                            Err(err) if corpus::hidden(&err) => false,
                                            Err(err) => {
                                                return Err(abort_links_many_item(
                                                    call,
                                                    &plan_checkpoint,
                                                    item_cp,
                                                    &batches,
                                                    err,
                                                )
                                                .await);
                                            }
                                        }
                                    } else {
                                        false
                                    }
                                } else {
                                    match corpus::note_metadata(call, &post_confined, meta).await {
                                        Ok(()) => {
                                            if live_project != *project {
                                                match corpus::witness_folder_project_change(
                                                    call,
                                                    &post_confined,
                                                ) {
                                                    Ok(()) => true,
                                                    Err(err) if corpus::hidden(&err) => false,
                                                    Err(err) => {
                                                        return Err(abort_links_many_item(
                                                            call,
                                                            &plan_checkpoint,
                                                            item_cp,
                                                            &batches,
                                                            err,
                                                        )
                                                        .await);
                                                    }
                                                }
                                            } else {
                                                true
                                            }
                                        }
                                        Err(err) if corpus::hidden(&err) => false,
                                        Err(err) => {
                                            return Err(abort_links_many_item(
                                                call,
                                                &plan_checkpoint,
                                                item_cp,
                                                &batches,
                                                err,
                                            )
                                            .await);
                                        }
                                    }
                                }
                            } else if hidden_err {
                                false
                            } else {
                                match corpus::admit_note_metadata_write(call, &post_confined, meta)
                                    .await
                                {
                                    Ok(()) => {
                                        match witness_hidden_note_container(
                                            call,
                                            &post_confined,
                                            meta,
                                            corpus::ReadOnlyReconfinement::DeferredToBatchCut,
                                        )
                                        .await
                                        {
                                            Ok((container_project, next_confined)) => {
                                                any_mid_loop_async = true;
                                                post_confined = next_confined;
                                                if !plan_allowed_post_write(
                                                    &post_confined,
                                                    &prepared.plan,
                                                ) {
                                                    false
                                                } else if live_project != *project
                                                    || container_project != *project
                                                {
                                                    match corpus::witness_folder_project_change(
                                                        call,
                                                        &post_confined,
                                                    ) {
                                                        Ok(()) => true,
                                                        Err(err) if corpus::hidden(&err) => false,
                                                        Err(err) => {
                                                            return Err(abort_links_many_item(
                                                                call,
                                                                &plan_checkpoint,
                                                                item_cp,
                                                                &batches,
                                                                err,
                                                            )
                                                            .await);
                                                        }
                                                    }
                                                } else {
                                                    true
                                                }
                                            }
                                            Err(err) if corpus::hidden(&err) => {
                                                any_mid_loop_async = true;
                                                false
                                            }
                                            Err(err) => {
                                                return Err(abort_links_many_item(
                                                    call,
                                                    &plan_checkpoint,
                                                    item_cp,
                                                    &batches,
                                                    err,
                                                )
                                                .await);
                                            }
                                        }
                                    }
                                    Err(err) if corpus::hidden(&err) => false,
                                    Err(err) => {
                                        return Err(abort_links_many_item(
                                            call,
                                            &plan_checkpoint,
                                            item_cp,
                                            &batches,
                                            err,
                                        )
                                        .await);
                                    }
                                }
                            }
                        } else {
                            confirmed_target_witness.is_none() && !hidden_err
                        }
                    } else {
                        !hidden_err
                    };
                    if admitted
                        && crate::mcp::egress_allowed_under_scope(&post_confined, &prepared.egress)
                        && crate::mcp::egress_allowed_under_scope(
                            &post_confined,
                            &call.egress_delta_since(&item_cp),
                        )
                    {
                        let mut item_egress = call.take_egress_since(item_cp);
                        item_egress.merge_from(&prepared.egress);
                        accepted_failed.push((index, prepared.plan, item_egress, hidden_err));
                    } else {
                        call.restore_egress(item_cp);
                        results[index] = Some(json!({
                            "index": index,
                            "ok": false,
                            "error": DomainError::ResourceNotFound.code(),
                        }));
                    }
                }
                any_failed_mid_loop_async |= any_mid_loop_async;
                let final_post_confined = if any_mid_loop_async {
                    match call
                        .reconfine_post_write_keeping_caches(post_confined)
                        .await
                    {
                        Ok(final_scope) => Some(final_scope),
                        Err(err) if corpus::hidden(&err) => None,
                        Err(err) => {
                            return Err(abort_links_many_batch(
                                call,
                                &plan_checkpoint,
                                &[],
                                &batches,
                                err,
                            )
                            .await);
                        }
                    }
                } else {
                    Some(post_confined)
                };
                if let Some(final_scope) = final_post_confined {
                    if had_committed_in_space
                        && (!space_committed_plans
                            .iter()
                            .all(|plan| plan_allowed_post_write(&final_scope, plan))
                            || !crate::mcp::egress_allowed_for_space(
                                &final_scope,
                                &call.egress_delta_since(&plan_checkpoint),
                            ))
                    {
                        if !call.has_real_commit() {
                            call.rollback_egress(plan_checkpoint);
                        }
                        return Err(links_many_batch_error(
                            call,
                            DomainError::ResourceNotFound.into(),
                        ));
                    }
                    for (index, plan, item_egress, target_only) in accepted_failed {
                        let plan_ok = if target_only {
                            target_allowed_post_write(&final_scope, &plan)
                        } else {
                            plan_allowed_post_write(&final_scope, &plan)
                        };
                        if plan_ok
                            && crate::mcp::egress_allowed_under_scope(&final_scope, &item_egress)
                        {
                            all_accepted_failed.push((index, plan, item_egress, target_only));
                        } else {
                            results[index] = Some(json!({
                                "index": index,
                                "ok": false,
                                "error": DomainError::ResourceNotFound.code(),
                            }));
                        }
                    }
                } else {
                    any_failed_confined_none = true;
                    if had_committed_in_space {
                        if !call.has_real_commit() {
                            call.rollback_egress(plan_checkpoint);
                        }
                        return Err(links_many_batch_error(
                            call,
                            DomainError::ResourceNotFound.into(),
                        ));
                    }
                    for (index, _, _, _) in accepted_failed {
                        results[index] = Some(json!({
                            "index": index,
                            "ok": false,
                            "error": DomainError::ResourceNotFound.code(),
                        }));
                    }
                }
            } else {
                any_failed_confined_none = true;
                if had_committed_in_space {
                    if !call.has_real_commit() {
                        call.rollback_egress(plan_checkpoint);
                    }
                    return Err(links_many_batch_error(
                        call,
                        DomainError::ResourceNotFound.into(),
                    ));
                }
                for (index, _, _) in failed_witnesses {
                    results[index] = Some(json!({
                        "index": index,
                        "ok": false,
                        "error": DomainError::ResourceNotFound.code(),
                    }));
                }
            }
        }
        if !space_committed_plans.is_empty() {
            all_committed_plans.extend(space_committed_plans);
        }
    }
    let need_post_batch_cut = !planning_failed.is_empty()
        || batch_count > 1
        || any_live_committed_targets
        || any_failed_mid_loop_async
        || any_mixed_committed_and_failed;
    if call.is_in_app()
        && need_post_batch_cut
        && (!planning_failed.is_empty()
            || !all_accepted_failed.is_empty()
            || !all_committed_plans.is_empty())
    {
        let existing_delta = call.egress_delta_since(&plan_checkpoint);
        let mut deltas: Vec<&BranchEgressScope> = planning_failed
            .iter()
            .filter(|item| !item.delta.is_empty())
            .map(|item| &item.delta)
            .chain(
                all_accepted_failed
                    .iter()
                    .filter(|(_, _, egress, _)| !egress.is_empty())
                    .map(|(_, _, egress, _)| egress),
            )
            .collect();
        if !existing_delta.is_empty() {
            deltas.push(&existing_delta);
        }
        let mut known_scopes: Vec<crate::mcp::RejectedKnownScope<'_>> = Vec::new();
        for plan in &all_committed_plans {
            known_scopes.push(crate::mcp::RejectedKnownScope::SpaceOnly(&plan.scope));
        }
        for (_, plan, _, _) in &all_accepted_failed {
            known_scopes.push(crate::mcp::RejectedKnownScope::SpaceOnly(&plan.scope));
        }
        for item in &planning_failed {
            if let Some((history, _, _)) = &item.required_scope {
                known_scopes.push(crate::mcp::RejectedKnownScope::SpaceOnly(history));
                for (project, class) in &item.target_scopes {
                    known_scopes.push(crate::mcp::RejectedKnownScope::Boundary {
                        history,
                        class: Some(*class),
                        project: Some(super::super::RequiredProjectScope::from_option(
                            project.as_ref(),
                        )),
                    });
                }
            }
        }
        let cut = Box::pin(call.verify_egress_batch_fresh(&deltas, &[], &known_scopes))
            .await
            .map_err(|err| {
                if !call.has_real_commit() {
                    call.rollback_egress(plan_checkpoint.clone());
                }
                links_many_batch_error(call, err)
            })?;
        let committed_plans_ok = all_committed_plans.iter().all(|plan| {
            cut.space_live(&plan.scope.space_id).is_some_and(|live| {
                live.scope() == &plan.scope && plan_allowed_post_write(live, plan)
            })
        });
        if (!existing_delta.is_empty() && !cut.delta_allowed(call, &existing_delta, None))
            || !committed_plans_ok
        {
            if !call.has_real_commit() {
                call.rollback_egress(plan_checkpoint);
            }
            return Err(links_many_batch_error(
                call,
                DomainError::ResourceNotFound.into(),
            ));
        }
        for (index, plan, item_egress, target_only) in all_accepted_failed {
            let plan_ok = cut.space_live(&plan.scope.space_id).is_some_and(|live| {
                live.scope() == &plan.scope
                    && if target_only {
                        target_allowed_post_write(live, &plan)
                    } else {
                        plan_allowed_post_write(live, &plan)
                    }
            });
            let egress_ok = item_egress.is_empty() || cut.delta_allowed(call, &item_egress, None);
            if plan_ok && egress_ok {
                if !item_egress.is_empty() {
                    call.merge_egress(item_egress)
                        .map_err(|err| links_many_batch_error(call, err))?;
                }
            } else {
                results[index] = Some(json!({
                    "index": index,
                    "ok": false,
                    "error": DomainError::ResourceNotFound.code(),
                }));
            }
        }
        if cut.has_hidden_space() {
            any_failed_confined_none = true;
        }
        for PlanningFailedItem {
            index,
            delta,
            required_scope,
            target_scopes,
        } in planning_failed
        {
            let req_tuple = required_scope.as_ref().map(|(history, class, project)| {
                (
                    history,
                    *class,
                    project
                        .as_ref()
                        .map(|p| super::super::RequiredProjectScope::from_option(p.as_ref())),
                )
            });
            let targets_ok = match required_scope.as_ref() {
                Some((history, _, _)) => target_scopes.iter().all(|(project, class)| {
                    cut.known_scope_allowed(&crate::mcp::RejectedKnownScope::Boundary {
                        history,
                        class: Some(*class),
                        project: Some(super::super::RequiredProjectScope::from_option(
                            project.as_ref(),
                        )),
                    })
                }),
                None => true,
            };
            if cut.delta_allowed(call, &delta, req_tuple) && targets_ok {
                if !delta.is_empty() {
                    call.merge_egress(delta)
                        .map_err(|err| links_many_batch_error(call, err))?;
                }
            } else {
                results[index] = Some(json!({
                    "index": index,
                    "ok": false,
                    "error": DomainError::ResourceNotFound.code(),
                }));
            }
        }
    } else if call.is_in_app() && !all_accepted_failed.is_empty() {
        for (_, _, item_egress, _) in all_accepted_failed {
            if !item_egress.is_empty() {
                call.merge_egress(item_egress)
                    .map_err(|err| links_many_batch_error(call, err))?;
            }
        }
    }
    if call.is_in_app() && any_failed_confined_none && !any_succeeded && !call.has_real_commit() {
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
            source_drifted: false,
            extra_scopes: BTreeSet::new(),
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
            source_drifted: false,
            extra_scopes: BTreeSet::new(),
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
