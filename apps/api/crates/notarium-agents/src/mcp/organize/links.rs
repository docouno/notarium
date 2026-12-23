mod proposal;

pub(in super::super) use proposal::{
    ProposalLink, apply_links, describe_links, is_valid_link_item, plan_links,
    validate_link_proposal_input,
};

use std::collections::BTreeMap;

use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, NoteId, RevisionId, SpaceId},
    model::{HistoryScope, Lifecycle},
    ports::{
        Committed, GetNote, Link, LinkBatch, LinkTarget, Mutation, NoteMetadataSnapshot,
        NoteRevision, Preconditions, SpaceContext,
    },
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::{ToolCallContext, ToolName, corpus, decode, derive_digest, invalid};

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
                alias,
            } => JournaledTarget::Stable {
                note: note.clone(),
                project: project.clone(),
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
        || super::super::note_tools::is_note_metadata_hidden(&found.metadata, allow_trashed)
    {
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
            let allow_alias = current.metadata.current_class() == source_class
                && project.as_ref() == source_project;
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
) -> Result<(LinkTarget, Option<FolderId>), PortError> {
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
        Target::Stable { note, project, .. } => (LinkTarget::Note(note), project),
        Target::Authored { name } => (LinkTarget::AuthoredName(name), None),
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
        if snap.metadata.current_project().map(|p| p.folder_id) != note.facts.project
            || snap.metadata.current_class() != note.facts.class
        {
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
        call,
        scope,
        note,
        &observed.metadata,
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

async fn authorize(
    call: &ToolCallContext<'_>,
    scope: &SpaceContext,
    plan: &LinkPlan,
    allow_trashed_replay: bool,
    hydrated_alias: Option<NoteMetadataSnapshot>,
) -> Result<DocClass, PortError> {
    let source_class = match corpus::note_in_space_preflight(call, scope, &plan.source).await {
        Ok(source) => {
            corpus::admit_note_write(call, scope, &source).await?;
            super::super::note_tools::authorize_note_write_with_witness(
                scope,
                &source.facts,
                false,
                call,
                scope,
                &plan.source,
                None,
            )
            .await?;
            if !allow_trashed_replay && source.facts.project != plan.source_project {
                return Err(invalid(ValidationReason::ScopeMismatch));
            }
            source.facts.class
        }
        Err(PortError::Domain(DomainError::ResourceNotFound)) if allow_trashed_replay => {
            authorize_trashed_replay_source(call, scope, &plan.source).await?
        }
        Err(error) => return Err(error),
    };
    if let Target::Stable {
        note,
        project,
        alias,
    } = &plan.target
    {
        let mut target_trashed = false;
        match corpus::note_in_space(call, scope, note).await {
            Ok(target_note) => {
                corpus::admit_provider_note_read(call, scope, &target_note).await?;
                if !allow_trashed_replay && target_note.facts.project != *project {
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
    Ok(source_class)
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
                alias,
            }
        }
    };
    let plan = LinkPlan {
        scope: journaled.scope,
        source: journaled.source,
        source_project: journaled.source_project,
        expected_revision: journaled.expected_revision,
        relation: relation.to_owned(),
        target,
    };
    authorize(call, scope, &plan, replayed, hydrated_alias).await?;
    Ok((plan, proof))
}

async fn render(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    plan: &LinkPlan,
    committed: Committed<NoteRevision>,
) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.link-receipt.v1";
    scope
        .scope()
        .check(committed.receipt.scope())
        .map_err(|error| super::super::note_tools::post_commit_error(LABEL, error.into()))?;
    if committed.value.note != plan.source {
        return Err(super::super::note_tools::post_commit_error(
            LABEL,
            invalid(ValidationReason::SourceMismatch),
        ));
    }
    let exact_rev = committed.value.revision;
    if matches!(
        call.target,
        super::super::EgressTarget::InAppProvider { .. }
    ) {
        let admit: Result<(), PortError> = async {
            let current = metadata_snapshot(
                call,
                scope,
                &plan.source,
                Some(exact_rev.clone()),
                ReceiptSet::new([committed.receipt])?,
                true,
            )
            .await?;
            corpus::note_metadata(call, scope, &current.metadata).await?;
            Ok(())
        }
        .await;
        if let Err(error) = admit {
            if corpus::hidden(&error) {
                tracing::debug!(code = error.code(), "link receipt metadata unavailable");
                return Ok(json!({"ok": true}));
            }
            return Err(super::super::note_tools::post_commit_error(LABEL, error));
        }
    }
    Ok(json!({"ok": true, "noteId": plan.source, "versionToken": exact_rev}))
}

async fn render_batch(
    call: &mut ToolCallContext<'_>,
    scope: &SpaceContext,
    committed_items: Vec<(usize, Prepared, Committed<NoteRevision>)>,
    results: &mut [Option<Value>],
) -> Result<(), PortError> {
    const LABEL: &str = "notarium.mcp.link-many-batch.v1";
    if committed_items.is_empty() {
        return Ok(());
    }
    for (_, prepared, committed) in &committed_items {
        scope
            .scope()
            .check(committed.receipt.scope())
            .map_err(|error| super::super::note_tools::post_commit_error(LABEL, error.into()))?;
        if committed.value.note != prepared.plan.source {
            return Err(super::super::note_tools::post_commit_error(
                LABEL,
                invalid(ValidationReason::SourceMismatch),
            ));
        }
    }
    if matches!(
        call.target,
        super::super::EgressTarget::InAppProvider { .. }
    ) {
        let mut requests = Vec::with_capacity(committed_items.len());
        let mut target_receipts: BTreeMap<NoteId, ReceiptSet> = BTreeMap::new();
        for (_, prepared, committed) in &committed_items {
            let receipts = ReceiptSet::new([committed.receipt.clone()]).map_err(|error| {
                super::super::note_tools::post_commit_error(LABEL, error.into())
            })?;
            requests.push(GetNote {
                note: prepared.plan.source.clone(),
                revision: Some(committed.value.revision.clone()),
                causal: CausalBasis::Exact(receipts.clone()),
            });
            if let Target::Stable { note, .. } = &prepared.plan.target {
                target_receipts.entry(note.clone()).or_insert(receipts);
            }
        }
        let batch_scope = call
            .refresh_space(scope)
            .map_err(|error| super::super::note_tools::post_commit_error(LABEL, error))?;
        let mut witnessed_targets: std::collections::BTreeSet<NoteId> =
            std::collections::BTreeSet::new();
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
                .get_note_metadata_batch(batch_scope.clone(), target_requests)
                .await
            {
                Ok(target_metas) => {
                    if target_metas.len() != target_ids.len() {
                        return Err(super::super::note_tools::post_commit_error(
                            LABEL,
                            invalid(ValidationReason::SourceMismatch),
                        ));
                    }
                    for (target_id, maybe_meta) in target_ids.into_iter().zip(target_metas) {
                        let Some(current) = maybe_meta else {
                            continue;
                        };
                        if current.reference().space_id != scope.scope().space_id
                            || current.reference().note_id != target_id
                            || super::super::note_tools::is_note_metadata_hidden(&current, true)
                        {
                            continue;
                        }
                        match corpus::note_metadata(call, scope, &current).await {
                            Ok(()) => {
                                witnessed_targets.insert(target_id);
                            }
                            Err(error) if corpus::hidden(&error) => {
                                tracing::debug!(
                                    code = error.code(),
                                    "link batch target metadata unavailable"
                                );
                            }
                            Err(error) => {
                                return Err(super::super::note_tools::post_commit_error(
                                    LABEL, error,
                                ));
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
                    return Err(super::super::note_tools::post_commit_error(LABEL, error));
                }
            }
        }
        match call
            .registry
            .engine
            .get_note_metadata_batch(batch_scope, requests)
            .await
        {
            Ok(metas) => {
                if metas.len() != committed_items.len() {
                    return Err(super::super::note_tools::post_commit_error(
                        LABEL,
                        invalid(ValidationReason::SourceMismatch),
                    ));
                }
                for ((index, prepared, committed), maybe_meta) in
                    committed_items.into_iter().zip(metas)
                {
                    let exact_rev = committed.value.revision;
                    let target_ok = match &prepared.plan.target {
                        Target::Stable { note, .. } => witnessed_targets.contains(note),
                        Target::Authored { .. } => true,
                    };
                    let Some(current) = maybe_meta else {
                        results[index] = Some(json!({"index": index, "ok": true}));
                        continue;
                    };
                    if !target_ok
                        || current.reference().space_id != scope.scope().space_id
                        || current.reference().note_id != prepared.plan.source
                        || current.revision() != &exact_rev
                        || super::super::note_tools::is_note_metadata_hidden(&current, true)
                    {
                        results[index] = Some(json!({"index": index, "ok": true}));
                        continue;
                    }
                    match corpus::note_metadata(call, scope, &current).await {
                        Ok(()) => {
                            results[index] = Some(json!({
                                "index": index,
                                "ok": true,
                                "noteId": prepared.plan.source,
                                "versionToken": exact_rev,
                            }));
                        }
                        Err(error) if corpus::hidden(&error) => {
                            tracing::debug!(
                                code = error.code(),
                                "link batch receipt metadata unavailable"
                            );
                            results[index] = Some(json!({"index": index, "ok": true}));
                        }
                        Err(error) => {
                            return Err(super::super::note_tools::post_commit_error(LABEL, error));
                        }
                    }
                }
            }
            Err(error) if corpus::hidden(&error) => {
                tracing::debug!(
                    code = error.code(),
                    "link batch receipt metadata unavailable"
                );
                for (index, _, _) in committed_items {
                    results[index] = Some(json!({"index": index, "ok": true}));
                }
            }
            Err(error) => {
                return Err(super::super::note_tools::post_commit_error(LABEL, error));
            }
        }
    } else {
        for (index, prepared, committed) in committed_items {
            let exact_rev = committed.value.revision;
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
    let planned: Result<(SpaceContext, LinkPlan, Option<ContentDigest>), PortError> = async {
        let (journaled, replayed): (JournaledLinkPlan, bool) = call
            .journal_plan("link-route", || async {
                let source = NoteId::parse(&input.source)?;
                let plan = plan_link(call, source, &input.edge, true).await?;
                Ok(plan.to_journaled())
            })
            .await?;
        call.rollback_egress(pre_commit.clone());
        let scope = call.confined_space(journaled.scope.clone()).await?;
        let (plan, proof) =
            hydrate_journaled(call, &scope, journaled, &input.edge, replayed).await?;
        Ok((scope, plan, proof))
    }
    .await;
    let (scope, plan, proof) = match planned {
        Ok(ok) => ok,
        Err(error) => {
            call.rollback_egress_preserving_error_witnesses(
                pre_commit,
                &error,
                crate::mcp::PreserveErrorNotes::All,
            )?;
            return Err(error);
        }
    };
    let identity = call.command_identity(&plan.scope, "link", 0);
    let writer = match call.corpus_writer(scope.clone()).await {
        Ok(writer) => writer,
        Err(error) => {
            call.rollback_egress(pre_commit);
            return Err(error);
        }
    };
    let post_scope = match call.post_write_scope(&writer) {
        Ok(post_scope) => post_scope,
        Err(error) => {
            drop(writer);
            call.rollback_egress(pre_commit);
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
            call.rollback_egress(pre_commit);
            super::super::note_tools::witness_commit_note_error(
                call,
                &post_scope,
                &plan.source,
                &error,
                matches!(plan.target, Target::Authored { .. }),
                None,
            )
            .await?;
            return Err(error);
        }
    };
    call.mark_committed();
    render(call, &post_scope, &plan, committed).await
}

struct Prepared {
    ordinal: u16,
    proof: Option<ContentDigest>,
    plan: LinkPlan,
    witnesses: Vec<notarium_core::ports::NoteEgressWitness>,
    space_metadata: Vec<SpaceId>,
}

async fn many(call: &mut ToolCallContext<'_>, inputs: Vec<LinkInput>) -> Result<Value, PortError> {
    const LABEL: &str = "notarium.mcp.link-many-batch.v1";
    let mut results = vec![None; inputs.len()];
    let mut batches = BTreeMap::<SpaceId, Vec<Prepared>>::new();
    let mut source_counts = BTreeMap::<String, usize>::new();
    for input in &inputs {
        *source_counts.entry(input.source.clone()).or_default() += 1;
    }
    let plan_checkpoint = call.egress_checkpoint();
    let mut preserved_error_notes = Vec::new();
    let mut preserved_error_space_metadata = Vec::new();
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
            call.rollback_egress(item_checkpoint.clone());
            let scope = call.confined_space(journaled.scope.clone()).await?;
            let (plan, proof) =
                hydrate_journaled(call, &scope, journaled, &input.edge, replayed).await?;
            Ok::<_, PortError>((plan, proof))
        }
        .await;
        match planned {
            Ok((plan, proof)) => {
                let witnesses = call.observed_note_witnesses_since(&item_checkpoint);
                let space_metadata = call.observed_space_metadata_since(&item_checkpoint);
                call.rollback_egress(item_checkpoint);
                batches
                    .entry(plan.scope.space_id.clone())
                    .or_default()
                    .push(Prepared {
                        ordinal,
                        plan,
                        proof,
                        witnesses,
                        space_metadata,
                    });
            }
            Err(PortError::Domain(error))
                if !call.egress_overflowed()
                    && !matches!(
                        error,
                        DomainError::AuthenticationFailed | DomainError::RateLimited { .. }
                    )
                    && notarium_core::auth::PendingTaint::commits_on_error(&PortError::Domain(
                        error.clone(),
                    )) =>
            {
                let domain_err = PortError::Domain(error.clone());
                for witness in
                    call.preserved_error_note_witnesses_since(&item_checkpoint, &domain_err)
                {
                    if !preserved_error_notes.contains(&witness) {
                        preserved_error_notes.push(witness);
                    }
                }
                for space_id in
                    call.preserved_error_space_metadata_since(&item_checkpoint, &domain_err)
                {
                    if !preserved_error_space_metadata.contains(&space_id) {
                        preserved_error_space_metadata.push(space_id);
                    }
                }
                call.rollback_egress(item_checkpoint);
                call.abort_tentative_key(call.command_key(&label, 0)).await;
                results[index] = Some(json!({"index": index, "ok": false, "error": error.code()}));
            }
            Err(error) => {
                call.rollback_egress(plan_checkpoint);
                return Err(error);
            }
        }
    }
    // Roll back pre-commit planning target witnesses before executing batches:
    // committed items record fresh post-commit source and target witnesses in
    // `render_batch`, while failed batches/items emit zero stale target witnesses
    // (preserving only confirmed self-claim content and class-error source witnesses).
    call.rollback_egress(plan_checkpoint);
    for witness in preserved_error_notes {
        call.record_note_witness(witness)?;
    }
    for space_id in preserved_error_space_metadata {
        call.record_space_metadata_witness(&space_id)?;
    }
    for batch in batches.into_values() {
        let (scope, writer, post_scope) = match async {
            let scope = call.confined_space(batch[0].plan.scope.clone()).await?;
            let writer = call.corpus_writer(scope.clone()).await?;
            let post_scope = call.post_write_scope(&writer)?;
            Ok::<_, PortError>((scope, writer, post_scope))
        }
        .await
        {
            Ok(pair) => pair,
            Err(error) => {
                match super::super::note_tools::batch_operational_error(
                    LABEL,
                    error,
                    call.has_committed(),
                ) {
                    PortError::Domain(error)
                        if !matches!(
                            error,
                            DomainError::AuthenticationFailed | DomainError::RateLimited { .. }
                        ) =>
                    {
                        for prepared in batch {
                            call.abort_tentative_key(
                                call.command_key(&format!("link-route-{}", prepared.ordinal), 0),
                            )
                            .await;
                            let index = usize::from(prepared.ordinal);
                            results[index] = Some(json!({
                                "index": index,
                                "ok": false,
                                "error": error.code(),
                            }));
                        }
                        continue;
                    }
                    operational => return Err(operational),
                }
            }
        };
        let mut outcomes: Vec<Option<Result<Committed<NoteRevision>, DomainError>>> =
            vec![None; batch.len()];
        let mut live_positions = Vec::new();
        let mut mutations = Vec::new();
        for (pos, prepared) in batch.iter().enumerate() {
            if let Err(error) = scope.scope().check(&prepared.plan.scope) {
                outcomes[pos] = Some(Err(error));
                continue;
            }
            let identity = call.command_identity(&prepared.plan.scope, "link", prepared.ordinal);
            if let Some(digest) = prepared.proof {
                let route_key = call.command_key(&format!("link-route-{}", prepared.ordinal), 0);
                let replayed = match call
                    .registry
                    .engine
                    .replay_note_write(
                        writer.clone(),
                        prepared.plan.proof_mutation(
                            identity,
                            digest,
                            prepared.plan.expected_revision.clone(),
                        ),
                    )
                    .await
                {
                    Ok(Some(committed)) => {
                        call.mark_batch_item_committed(&route_key);
                        Ok(committed)
                    }
                    Ok(None) => Err(DomainError::ResourceNotFound),
                    Err(error) => {
                        match super::super::note_tools::batch_operational_error(
                            LABEL,
                            error,
                            call.has_committed(),
                        ) {
                            PortError::Domain(error)
                                if !matches!(
                                    error,
                                    DomainError::AuthenticationFailed
                                        | DomainError::RateLimited { .. }
                                ) =>
                            {
                                Err(error)
                            }
                            operational => return Err(operational),
                        }
                    }
                };
                outcomes[pos] = Some(replayed);
            } else {
                live_positions.push(pos);
                mutations.push(prepared.plan.mutation(identity));
            }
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
                            let route_key =
                                call.command_key(&format!("link-route-{}", batch[pos].ordinal), 0);
                            match outcome {
                                Ok(_) => call.mark_batch_item_committed(&route_key),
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
                        let err = invalid(ValidationReason::SourceMismatch);
                        return Err(if call.has_committed() {
                            super::super::note_tools::post_commit_error(LABEL, err)
                        } else {
                            err
                        });
                    }
                    for (pos, item) in live_positions.into_iter().zip(response.items) {
                        outcomes[pos] = Some(item);
                    }
                }
                Err(error) => {
                    match super::super::note_tools::batch_operational_error(
                        LABEL,
                        error,
                        call.has_committed(),
                    ) {
                        PortError::Domain(error)
                            if !matches!(
                                error,
                                DomainError::AuthenticationFailed | DomainError::RateLimited { .. }
                            ) =>
                        {
                            // Preserve outcomes of any proof-replayed items in the same
                            // Space batch; only mark the unexecuted live items failed.
                            for pos in live_positions {
                                outcomes[pos] = Some(Err(error.clone()));
                            }
                        }
                        operational => return Err(operational),
                    }
                }
            }
        } else {
            drop(writer);
        }
        let items = outcomes
            .into_iter()
            .map(|item| item.ok_or_else(|| invalid(ValidationReason::SourceMismatch)))
            .collect::<Result<Vec<_>, _>>()?;
        // Finalize every item's tentative dedup state before performing
        // response-rendering reads so a deadline/error while rendering one
        // committed item cannot strand another failed item's tentative route.
        let mut committed_items = Vec::with_capacity(batch.len());
        let mut failed_witnesses = Vec::new();
        for (prepared, outcome) in batch.into_iter().zip(items) {
            let route_key = call.command_key(&format!("link-route-{}", prepared.ordinal), 0);
            let index = usize::from(prepared.ordinal);
            match outcome {
                Ok(committed) => {
                    call.mark_batch_item_committed(&route_key);
                    committed_items.push((index, prepared, committed));
                }
                Err(error) => {
                    if crate::mcp::should_abort_tentative_plans(&PortError::Domain(error.clone())) {
                        call.abort_tentative_key(route_key).await;
                    }
                    results[index] = Some(json!({
                        "index": index,
                        "ok": false,
                        "error": error.code(),
                    }));
                    if call.is_in_app() {
                        failed_witnesses.push((
                            index,
                            prepared.plan.source,
                            matches!(prepared.plan.target, Target::Authored { .. }),
                            error,
                        ));
                    }
                }
            }
        }
        for (_, prepared, _) in &committed_items {
            for witness in &prepared.witnesses {
                call.record_note_witness(witness.clone())
                    .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
            }
            for space_id in &prepared.space_metadata {
                call.record_space_metadata_witness(space_id)
                    .map_err(|err| super::super::note_tools::post_commit_error(LABEL, err))?;
            }
        }
        for (index, source, authored, error) in failed_witnesses {
            let err = PortError::Domain(error);
            match super::super::note_tools::witness_commit_note_error(
                call,
                &post_scope,
                &source,
                &err,
                authored,
                None,
            )
            .await
            {
                Ok(()) => {}
                Err(witness_err) if corpus::hidden(&witness_err) => {
                    results[index] = Some(json!({
                        "index": index,
                        "ok": false,
                        "error": DomainError::ResourceNotFound.code(),
                    }));
                }
                Err(witness_err) => {
                    return Err(if call.has_committed() {
                        super::super::note_tools::post_commit_error(LABEL, witness_err)
                    } else {
                        super::super::note_tools::batch_operational_error(LABEL, witness_err, false)
                    });
                }
            }
        }
        render_batch(call, &post_scope, committed_items, &mut results).await?;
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
        ToolName::Link => single(call, decode(args)?).await,
        ToolName::LinkMany => many(call, decode::<LinkManyInput>(args)?.links).await,
        _ => Err(DomainError::ResourceNotFound.into()),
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
            source_project: None,
            expected_revision: Some(rev.clone()),
            relation: "secret_relation".into(),
            target: Target::Stable {
                note: target,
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
