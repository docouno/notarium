mod compaction;
mod content;
mod queue;
mod read;
pub mod search;
mod submission;

use read::{filter_branch_referenced_notes_tx, read_chat_impl};

#[cfg(feature = "test-support")]
pub use queue::OTHER_HUMAN_ON_BRANCH_SQL;
#[cfg(feature = "test-support")]
pub use read::SQLITE_READ_CHAT_WIN_SQL;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) use content::{
    DerivedChatEntryMeta, decode_turn, load_current_chats_for_egress_space_batch_tx,
    verify_confirmed_chat_step_tx,
};
pub use content::{ModelTurn, verify_chat_body, verify_chat_egress_scope};
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PrincipalKind, Space, SpaceKind, SpaceLifecycle},
    error::{PortError, ValidationReason},
    ids::{
        AgentRunId, ChatThreadId, CommandKey, ContentDigest, FolderId, LeaseEpoch, NoteId,
        PendingInputId, PrincipalId, RevisionId, SpaceId, SpaceSeq, ThreadEntrySeq,
    },
    model::{HistoryScope, Lifecycle, NoteRef},
    ports::{
        AppendChat, CanonicalChatProposal, ChatBody, ChatBranch, ChatContentRead, ChatEntry,
        ChatEntryKind, ChatInputBody, ChatPort, ChatProposalRead, ChatRead, ChatRunRequest,
        ChatThread, ChatThreadKind, ClaimChatRun, ClaimChatRunOutcome, Committed, ConsumePending,
        ConsumedPending, CreateChat, DismissPending, FinishChatRunOutcome, ForkChat,
        HydratedChatEntry, Mutation, PortFuture, Preconditions, QueuedChatInput, RedactChatEntry,
        RedactedChat, SpaceContext, SubmitUserChatInput, SubmitUserChatOutcome,
    },
    receipt::MutationReceiptToken,
};
pub(crate) use search::jump_to_ancestors_at_depth_batch_tx;
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::{
    CanonicalStore,
    blobs::{
        BlobOwnerKind, BlobReferenceClaim, PreparedBlobSource, RetirementReason, StagedBlobTicket,
        activate_and_bind_blob_ref_tx, bind_existing_active_blob_ref_tx,
        release_owner_blob_refs_tx, release_owners_blob_refs_batch_tx,
    },
    changes::{EffectBodyV1, StoredAwaitReasonV1, build_effect_payload_draft},
    codec::{
        RevisionMetadataEnvelope, RevisionMetadataPayload, ThreadRevisionMetadata,
        chat_thread_kind_from_db, chat_thread_kind_to_db, encode_timestamp_parts,
        internal_not_committed, new_prefixed_hex_id, new_revision_id, now_utc_timestamp,
    },
    domain::{
        common::{
            CommandDeadline, FolderAncestryCache, derive_command_identity_spec,
            extract_agent_run_from_auth, validate_mutation_identity,
        },
        notes::{read_space_and_receipt_staged, try_replay_completed_receipt_staged},
    },
    runtime::{insert_revision_row, load_space_record},
    sql_exec::BackendConn,
    writer::{BatchEventDraft, ItemCommitArtifacts, ItemExecCtx, PreparedWriteIntent},
};
use submission::{StoredQueuedChatMetadataV1, StoredUserChatSubmissionV1, UserInputReceipt};

pub const PENDING_CHAT_QUEUE_LIMIT: u8 = 16;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredChatThreadV1 {
    id: ChatThreadId,
    space: SpaceId,
    kind: ChatThreadKind,
    owner: PrincipalId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    project_folder: Option<FolderId>,
    head: ThreadEntrySeq,
    revision: RevisionId,
    updated_seq: SpaceSeq,
    taint_mask: u32,
    title: String,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    active_run: Option<AgentRunId>,
}

impl From<StoredChatThreadV1> for ChatThread {
    fn from(s: StoredChatThreadV1) -> Self {
        Self {
            id: s.id,
            space: s.space,
            kind: s.kind,
            owner: s.owner,
            project_folder: s.project_folder,
            head: s.head,
            revision: s.revision,
            updated_seq: s.updated_seq,
            tainted: s.taint_mask != 0,
            taint_mask: s.taint_mask,
            title: s.title.into(),
            active_run: s.active_run,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCommittedChatThreadV1 {
    value: StoredChatThreadV1,
    receipt: MutationReceiptToken,
}

impl StoredCommittedChatThreadV1 {
    fn into_committed(self, replayed: bool) -> Committed<ChatThread> {
        Committed {
            value: self.value.into(),
            receipt: self.receipt,
            replayed,
        }
    }
}

impl crate::writer::replay::VerifyReplayedOutcome for StoredCommittedChatThreadV1 {
    fn verify_replayed(
        &self,
        scope: &HistoryScope,
        canonical_seq: SpaceSeq,
        idemp: &crate::writer::CommandIdentitySpec,
    ) -> Result<(), PortError> {
        crate::writer::replay::verify_receipt_token(&self.receipt, scope, canonical_seq)?;
        if !idemp.matches_chat_thread(&self.value.id) {
            return Err(crate::writer::replay::corrupt_replayed_target(
                "replayed chat thread receipt does not match target thread",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum StoredChatEntryKindV1 {
    Human,
    Model,
    Tool { call_id: CommandKey },
    Compaction,
    Redacted,
}

impl From<&ChatEntryKind> for StoredChatEntryKindV1 {
    fn from(k: &ChatEntryKind) -> Self {
        match k {
            ChatEntryKind::Human => Self::Human,
            ChatEntryKind::Model => Self::Model,
            ChatEntryKind::Tool { call_id } => Self::Tool {
                call_id: call_id.clone(),
            },
            ChatEntryKind::Compaction => Self::Compaction,
            ChatEntryKind::Redacted => Self::Redacted,
        }
    }
}

impl From<StoredChatEntryKindV1> for ChatEntryKind {
    fn from(k: StoredChatEntryKindV1) -> Self {
        match k {
            StoredChatEntryKindV1::Human => Self::Human,
            StoredChatEntryKindV1::Model => Self::Model,
            StoredChatEntryKindV1::Tool { call_id } => Self::Tool { call_id },
            StoredChatEntryKindV1::Compaction => Self::Compaction,
            StoredChatEntryKindV1::Redacted => Self::Redacted,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum StoredChatBodyV1 {
    Inline(String),
    Blob(ContentDigest),
    Redacted,
}

impl From<&ChatBody> for StoredChatBodyV1 {
    fn from(b: &ChatBody) -> Self {
        match b {
            ChatBody::Inline(s) => Self::Inline(s.clone()),
            ChatBody::Blob(d) => Self::Blob(*d),
            ChatBody::Redacted => Self::Redacted,
        }
    }
}

impl From<StoredChatBodyV1> for ChatBody {
    fn from(b: StoredChatBodyV1) -> Self {
        match b {
            StoredChatBodyV1::Inline(s) => Self::Inline(s),
            StoredChatBodyV1::Blob(d) => Self::Blob(d),
            StoredChatBodyV1::Redacted => Self::Redacted,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredChatEntryV1 {
    thread: ChatThreadId,
    seq: ThreadEntrySeq,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    parent: Option<ThreadEntrySeq>,
    is_chain_node: bool,
    depth: u32,
    ancestors: Vec<ThreadEntrySeq>,
    author: PrincipalId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    run: Option<AgentRunId>,
    kind: StoredChatEntryKindV1,
    body: StoredChatBodyV1,
    tainted: bool,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    compacts_through: Option<ThreadEntrySeq>,
    referenced_notes: Vec<NoteRef>,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    thread_revision: Option<RevisionId>,
}

impl From<&ChatEntry> for StoredChatEntryV1 {
    fn from(e: &ChatEntry) -> Self {
        Self {
            thread: e.thread.clone(),
            seq: e.seq,
            parent: e.parent,
            is_chain_node: e.is_chain_node,
            depth: e.depth,
            ancestors: e.ancestors.clone(),
            author: e.author.clone(),
            run: e.run.clone(),
            kind: (&e.kind).into(),
            body: (&e.body).into(),
            tainted: e.tainted,
            compacts_through: e.compacts_through,
            referenced_notes: e.referenced_notes.clone(),
            thread_revision: e.thread_revision.clone(),
        }
    }
}

impl From<StoredChatEntryV1> for ChatEntry {
    fn from(s: StoredChatEntryV1) -> Self {
        Self {
            thread: s.thread,
            seq: s.seq,
            parent: s.parent,
            is_chain_node: s.is_chain_node,
            depth: s.depth,
            ancestors: s.ancestors,
            author: s.author,
            run: s.run,
            kind: s.kind.into(),
            body: s.body.into(),
            tainted: s.tainted,
            compacts_through: s.compacts_through,
            referenced_notes: s.referenced_notes,
            thread_revision: s.thread_revision,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCommittedChatEntryV1 {
    value: StoredChatEntryV1,
    receipt: MutationReceiptToken,
}

impl StoredCommittedChatEntryV1 {
    fn into_committed_with_replay(self, replayed: bool) -> Committed<ChatEntry> {
        Committed {
            value: self.value.into(),
            receipt: self.receipt,
            replayed,
        }
    }

    fn sanitized_for_redaction(&self) -> Self {
        let mut copy = self.clone();
        copy.value.is_chain_node = true;
        copy.value.kind = StoredChatEntryKindV1::Redacted;
        copy.value.body = StoredChatBodyV1::Redacted;
        copy.value.compacts_through = None;
        copy.value.referenced_notes = Vec::new();
        copy
    }
}

impl crate::writer::replay::VerifyReplayedOutcome for StoredCommittedChatEntryV1 {
    fn verify_replayed(
        &self,
        scope: &HistoryScope,
        canonical_seq: SpaceSeq,
        idemp: &crate::writer::CommandIdentitySpec,
    ) -> Result<(), PortError> {
        crate::writer::replay::verify_receipt_token(&self.receipt, scope, canonical_seq)?;
        if !idemp.matches_chat_thread(&self.value.thread) {
            return Err(crate::writer::replay::corrupt_replayed_target(
                "replayed chat entry receipt does not match target thread",
            ));
        }
        Ok(())
    }
}

struct PendingChatInput {
    id: PendingInputId,
    thread: ChatThreadId,
    sender: PrincipalId,
    body: String,
    queued_base_leaf: ThreadEntrySeq,
    in_flight_run: AgentRunId,
    mentions_agent: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum StoredConsumedPendingV1 {
    AlreadyConsumed,
    BranchChanged {
        queued: ThreadEntrySeq,
        current: ThreadEntrySeq,
    },
    AppendedWithIntervention {
        entry: Box<StoredChatEntryV1>,
        intervening_human: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCommittedConsumedPendingV1 {
    value: StoredConsumedPendingV1,
    receipt: MutationReceiptToken,
}

impl StoredCommittedConsumedPendingV1 {
    fn into_committed_with_replay(self, replayed: bool) -> Committed<ConsumedPending> {
        let val = match self.value {
            StoredConsumedPendingV1::AppendedWithIntervention {
                entry,
                intervening_human,
            } => ConsumedPending::Appended {
                entry: Box::new((*entry).into()),
                intervening_human,
            },
            StoredConsumedPendingV1::AlreadyConsumed => ConsumedPending::AlreadyConsumed,
            StoredConsumedPendingV1::BranchChanged { queued, current } => {
                ConsumedPending::BranchChanged { queued, current }
            }
        };
        Committed {
            value: val,
            receipt: self.receipt,
            replayed,
        }
    }

    fn sanitized_for_redaction(&self) -> Self {
        match &self.value {
            StoredConsumedPendingV1::AppendedWithIntervention { entry: e, .. } => {
                let mut copy = (**e).clone();
                copy.is_chain_node = true;
                copy.kind = StoredChatEntryKindV1::Redacted;
                copy.body = StoredChatBodyV1::Redacted;
                copy.referenced_notes = Vec::new();
                Self {
                    value: StoredConsumedPendingV1::AppendedWithIntervention {
                        entry: Box::new(copy),
                        intervening_human: true,
                    },
                    receipt: self.receipt.clone(),
                }
            }
            _ => self.clone(),
        }
    }
}

impl crate::writer::replay::VerifyReplayedOutcome for StoredCommittedConsumedPendingV1 {
    fn verify_replayed(
        &self,
        scope: &HistoryScope,
        canonical_seq: SpaceSeq,
        idemp: &crate::writer::CommandIdentitySpec,
    ) -> Result<(), PortError> {
        crate::writer::replay::verify_receipt_token(&self.receipt, scope, canonical_seq)?;
        if !idemp.is_chat_policy() {
            return Err(crate::writer::replay::corrupt_replayed_target(
                "replayed pending chat receipt policy mismatch",
            ));
        }
        if let StoredConsumedPendingV1::AppendedWithIntervention { entry, .. } = &self.value
            && !idemp.matches_chat_thread(&entry.thread)
        {
            return Err(crate::writer::replay::corrupt_replayed_target(
                "replayed consumed chat entry does not match target thread",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRedactedChatV1 {
    thread: ChatThreadId,
    entry: ThreadEntrySeq,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    parent: Option<ThreadEntrySeq>,
    invalidated_contexts: Vec<ThreadEntrySeq>,
    thread_revision: RevisionId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCommittedRedactedChatV1 {
    value: StoredRedactedChatV1,
    receipt: MutationReceiptToken,
}

impl StoredCommittedRedactedChatV1 {
    fn into_committed(self, replayed: bool) -> Committed<RedactedChat> {
        Committed {
            value: RedactedChat {
                thread: self.value.thread,
                entry: self.value.entry,
                parent: self.value.parent,
                invalidated_contexts: self.value.invalidated_contexts,
                thread_revision: self.value.thread_revision,
            },
            receipt: self.receipt,
            replayed,
        }
    }
}

impl crate::writer::replay::VerifyReplayedOutcome for StoredCommittedRedactedChatV1 {
    fn verify_replayed(
        &self,
        scope: &HistoryScope,
        canonical_seq: SpaceSeq,
        idemp: &crate::writer::CommandIdentitySpec,
    ) -> Result<(), PortError> {
        crate::writer::replay::verify_receipt_token(&self.receipt, scope, canonical_seq)?;
        if !idemp.matches_chat_thread(&self.value.thread)
            || !idemp.matches_chat_entry(self.value.entry)
        {
            return Err(crate::writer::replay::corrupt_replayed_target(
                "replayed redacted chat receipt does not match target thread or entry",
            ));
        }
        Ok(())
    }
}

impl ChatPort for CanonicalStore {
    fn read_chat(&self, ctx: SpaceContext, request: ChatRead) -> PortFuture<'_, ChatBranch> {
        let store = self.clone();
        Box::pin(async move {
            if store.is_postgres() {
                return Self::run_pg_read_request(
                    ctx.budget.clone(),
                    read_chat_impl(&store, ctx, request),
                )
                .await;
            }
            read_chat_impl(&store, ctx, request).await
        })
    }

    fn read_chat_context(
        &self,
        ctx: SpaceContext,
        request: ChatRead,
    ) -> PortFuture<'_, ChatBranch> {
        Box::pin(compaction::context(self, ctx, request))
    }

    fn read_chat_compaction_prefix(
        &self,
        ctx: SpaceContext,
        request: ChatRead,
    ) -> PortFuture<'_, notarium_core::ports::ChatCompactionPrefix> {
        Box::pin(compaction::hydrated_prefix(self, ctx, request))
    }

    fn read_chat_contents(
        &self,
        ctx: SpaceContext,
        request: ChatContentRead,
    ) -> PortFuture<'_, Vec<HydratedChatEntry>> {
        Box::pin(content::read_chat_contents(self, ctx, request))
    }

    fn read_chat_proposal(
        &self,
        ctx: SpaceContext,
        request: ChatProposalRead,
    ) -> PortFuture<'_, CanonicalChatProposal> {
        Box::pin(content::read_chat_proposal(self, ctx, request))
    }

    fn create_chat(
        &self,
        ctx: SpaceContext,
        request: Mutation<CreateChat>,
    ) -> PortFuture<'_, Committed<ChatThread>> {
        let store = self.clone();
        Box::pin(async move { create_chat_impl(&store, ctx, request).await })
    }

    fn fork_chat(
        &self,
        ctx: SpaceContext,
        request: Mutation<ForkChat>,
    ) -> PortFuture<'_, Committed<ChatThread>> {
        let store = self.clone();
        Box::pin(async move { fork_chat_impl(&store, ctx, request).await })
    }

    fn append_chat(
        &self,
        ctx: SpaceContext,
        request: Mutation<AppendChat>,
    ) -> PortFuture<'_, Committed<ChatEntry>> {
        let store = self.clone();
        Box::pin(async move { append_chat_impl(&store, ctx, request).await })
    }

    fn submit_user_chat_input(
        &self,
        ctx: SpaceContext,
        request: SubmitUserChatInput,
    ) -> PortFuture<'_, SubmitUserChatOutcome> {
        Box::pin(submission::submit(self, ctx, request))
    }

    fn lookup_user_chat_input(
        &self,
        ctx: SpaceContext,
        request: &SubmitUserChatInput,
    ) -> PortFuture<'_, Option<SubmitUserChatOutcome>> {
        let boundary = crate::runtime::taint::BoundaryTaint::new();
        let idemp = submission::identity(&ctx, request, &boundary);
        Box::pin(async move { submission::lookup(self, ctx, idemp?, boundary).await })
    }

    fn consume_chat_input(
        &self,
        ctx: SpaceContext,
        request: Mutation<ConsumePending>,
    ) -> PortFuture<'_, Committed<ConsumedPending>> {
        let store = self.clone();
        Box::pin(async move { consume_chat_input_impl(&store, ctx, request).await })
    }

    fn list_pending_chat_inputs(
        &self,
        ctx: SpaceContext,
        thread: ChatThreadId,
    ) -> PortFuture<'_, Vec<QueuedChatInput>> {
        Box::pin(queue::list_pending(self, ctx, thread))
    }

    fn dismiss_chat_input(
        &self,
        ctx: SpaceContext,
        request: DismissPending,
    ) -> PortFuture<'_, bool> {
        Box::pin(queue::dismiss_pending(self, ctx, request))
    }

    fn claim_active_run(
        &self,
        ctx: SpaceContext,
        request: ClaimChatRun,
    ) -> PortFuture<'_, ClaimChatRunOutcome> {
        Box::pin(queue::claim(self, ctx, request))
    }

    fn finish_run_if_queue_empty(
        &self,
        ctx: SpaceContext,
        request: ChatRunRequest,
    ) -> PortFuture<'_, notarium_core::ports::ReclaimChatRunOutcome> {
        Box::pin(queue::finish(
            self,
            ctx,
            request,
            queue::FinishMode::ActiveOwner,
            None,
        ))
    }

    fn recover_active_run(
        &self,
        ctx: SpaceContext,
        request: ChatRunRequest,
    ) -> PortFuture<'_, notarium_core::ports::ReclaimChatRunOutcome> {
        Box::pin(queue::finish(
            self,
            ctx,
            request,
            queue::FinishMode::RecoverPriorOwner,
            None,
        ))
    }

    fn reclaim_local_abandoned_run(
        &self,
        authority: notarium_core::ports::ServiceAuthority,
        ctx: SpaceContext,
        request: ChatRunRequest,
    ) -> PortFuture<'_, notarium_core::ports::ReclaimChatRunOutcome> {
        Box::pin(queue::finish(
            self,
            ctx,
            request,
            queue::FinishMode::ReclaimLocalAbandoned,
            Some(authority),
        ))
    }

    fn redact_chat_entry(
        &self,
        ctx: SpaceContext,
        request: Mutation<RedactChatEntry>,
    ) -> PortFuture<'_, Committed<RedactedChat>> {
        let store = self.clone();
        Box::pin(async move { redact_chat_entry_impl(&store, ctx, request).await })
    }
}

pub(crate) fn authorize_chat_write_on_space(
    auth: &EngineAuthContext,
    space: &Space,
) -> Result<(), PortError> {
    if auth.is_proposal_read()
        || (auth.in_app_provider().is_some()
            && !matches!(
                auth.kind(),
                PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
            ))
    {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    auth.authorize_write_space_pin(space)?;
    if space.kind == SpaceKind::Instance {
        return Err(DomainError::AccessDenied.into());
    }
    if auth.spaces()[&space.id].project_root.is_some()
        && auth.keeper_log().is_none()
        && !matches!(auth.kind(), PrincipalKind::AgentRun(_))
    {
        return Err(DomainError::SpaceReadOnly.into());
    }
    Ok(())
}

fn forbid_project_agent_run(auth: &EngineAuthContext, space: &Space) -> Result<(), PortError> {
    if matches!(auth.kind(), PrincipalKind::AgentRun(_))
        && auth
            .spaces()
            .get(&space.id)
            .is_some_and(|grant| grant.project_root.is_some())
    {
        return Err(DomainError::SpaceReadOnly.into());
    }
    Ok(())
}

fn forbid_keeper_chat_mutation(auth: &EngineAuthContext) -> Result<(), PortError> {
    if matches!(auth.kind(), PrincipalKind::Keeper(_)) || auth.keeper_log().is_some() {
        return Err(DomainError::SpaceReadOnly.into());
    }
    Ok(())
}

fn forbid_agent_run_chat_mutation(auth: &EngineAuthContext) -> Result<(), PortError> {
    if matches!(auth.kind(), PrincipalKind::AgentRun(_))
        || auth.is_proposal_read()
        || auth.in_app_provider().is_some()
    {
        return Err(DomainError::SpaceReadOnly.into());
    }
    Ok(())
}

/// Change listings have no selected leaf, so use the live thread audit state.
pub(crate) async fn can_view_live_thread_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    thread: &ChatThreadId,
) -> Result<u32, PortError> {
    let head = load_thread_head_tx(tx, &space.id, thread).await?;
    let mask = head.taint_mask();
    auth.can_view_chat_thread(
        space,
        thread,
        head.kind,
        &head.owner,
        head.project_folder.as_ref(),
        mask != 0,
    )?;
    Ok(mask)
}

#[derive(Clone, Copy)]
pub(super) enum ThreadAccessMode {
    Mutate,
    ClaimLifecycle,
    ClosingClaimRelease,
}

pub(crate) async fn authorize_chat_replay_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    thread: &ChatThreadId,
) -> Result<(notarium_core::auth::PendingTaint, bool), PortError> {
    authorize_chat_write_on_space(auth, space)?;
    let th = load_thread_head_opt_tx(tx, &space.id, thread)
        .await?
        .ok_or(DomainError::ResourceNotFound)?;
    let taint = admit_thread(auth, space, &th, ThreadAccessMode::Mutate)?;
    let shared_or_group = th.kind == ChatThreadKind::SpaceGroup || space.kind == SpaceKind::Shared;
    Ok((taint, shared_or_group))
}

/// Single SSOT thread-level admission gate driven strictly by the monotonic
/// `chat_threads.ext_space_tainted_mask` bitmask.
pub(super) fn admit_thread(
    auth: &EngineAuthContext,
    space: &Space,
    th: &ThreadHeadRow,
    mode: ThreadAccessMode,
) -> Result<notarium_core::auth::PendingTaint, PortError> {
    let tainted_bits = th.taint_mask();
    let tainted = tainted_bits != 0;

    if matches!(mode, ThreadAccessMode::ClosingClaimRelease) {
        // Only a principal with live write authority on the thread may inspect
        // or release its own closing claim after archival.
        let Some(grant) = auth.spaces().get(&space.id) else {
            return Err(DomainError::ResourceNotFound.into());
        };
        let project_matches = grant
            .project_root
            .as_ref()
            .is_none_or(|root| th.project_folder.as_ref() == Some(root));
        let audience_ok = !(th.kind == ChatThreadKind::Personal
            && auth.chat_audience() == Some(notarium_core::auth::ChatAudience::Shared));
        let writable_grant = grant.role != notarium_core::auth::SpaceRole::Viewer
            && auth.bearer_scope() != Some(notarium_core::ports::BearerScope::Read);
        if !writable_grant
            || auth.pinned_write_space() != Some(&space.id)
            || th.kind == ChatThreadKind::KeeperLog
            || !project_matches
            || !audience_ok
            || (th.kind != ChatThreadKind::SpaceGroup && &th.owner != auth.principal())
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if tainted && (th.kind == ChatThreadKind::SpaceGroup || space.kind == SpaceKind::Shared) {
            return Err(DomainError::CrossSpaceTainted.into());
        }
        return Ok(notarium_core::auth::PendingTaint::from_bits(tainted_bits));
    }

    if space.lifecycle != SpaceLifecycle::Active || !auth.spaces().contains_key(&space.id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    // Verify visibility and Personal-chat/KeeperLog/project-scope read access
    // BEFORE returning SpaceReadOnly or CrossSpaceTainted so callers cannot
    // distinguish invisible threads from absent threads.
    auth.can_view_chat_thread(
        space,
        &th.thread_id,
        th.kind,
        &th.owner,
        th.project_folder.as_ref(),
        false,
    )?;
    if (matches!(auth.kind(), PrincipalKind::Keeper(_)) || auth.keeper_log().is_some())
        && (th.kind != ChatThreadKind::KeeperLog
            || auth.keeper_log() != Some(&th.thread_id)
            || auth
                .spaces()
                .get(&space.id)
                .and_then(|grant| grant.project_root.as_ref())
                != th.project_folder.as_ref())
    {
        return Err(DomainError::SpaceReadOnly.into());
    }
    if matches!(auth.kind(), PrincipalKind::AgentRun(_))
        && (th.kind == ChatThreadKind::KeeperLog
            || auth
                .spaces()
                .get(&space.id)
                .and_then(|grant| grant.project_root.as_ref())
                .is_some_and(|root| th.project_folder.as_ref() != Some(root)))
    {
        return Err(DomainError::SpaceReadOnly.into());
    }
    let pending_taint = auth.check_chat_thread_read_mask(
        space,
        &th.thread_id,
        th.kind,
        &th.owner,
        th.project_folder.as_ref(),
        tainted_bits,
    )?;
    let enforce_caller_taint = matches!(mode, ThreadAccessMode::Mutate);
    if ((enforce_caller_taint && auth.taint().is_tainted()) || tainted)
        && (th.kind == ChatThreadKind::SpaceGroup || space.kind == SpaceKind::Shared)
    {
        pending_taint.discard();
        return Err(DomainError::CrossSpaceTainted.into());
    }
    Ok(pending_taint)
}

async fn require_leaf_exists_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    leaf: ThreadEntrySeq,
) -> Result<(), PortError> {
    if leaf == ThreadEntrySeq::ZERO {
        return Ok(());
    }
    if load_entry_depth_tx(tx, space, thread, leaf)
        .await?
        .is_none()
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct ThreadHeadRow {
    pub(crate) thread_id: ChatThreadId,
    pub(crate) kind: ChatThreadKind,
    pub(crate) owner: PrincipalId,
    pub(crate) project_folder: Option<FolderId>,
    title: String,
    head_leaf_seq: ThreadEntrySeq,
    head_rev_id: RevisionId,
    updated_seq: SpaceSeq,
    next_entry_seq: ThreadEntrySeq,
    active_run_id: Option<AgentRunId>,
    active_run_epoch: Option<LeaseEpoch>,
    active_run_generation: Option<String>,
    tainted_mask: i64,
}

pub(crate) fn decode_chat_taint_mask(raw: i64) -> u32 {
    if raw != 0 {
        u32::try_from(raw).unwrap_or(notarium_core::auth::TAINT_EXTERNAL_SPACE)
    } else {
        0
    }
}

/// Authoritative thread taint mask merge across live `chat_threads` state and
/// a `ThreadRevisionMetadata` snapshot.
pub(crate) fn merge_thread_taint_mask(live_mask: u32, rev_explicit_mask: u32) -> u32 {
    live_mask | rev_explicit_mask
}

impl ThreadHeadRow {
    pub(crate) fn taint_mask(&self) -> u32 {
        decode_chat_taint_mask(self.tainted_mask)
    }
}

#[allow(clippy::type_complexity)]
fn parse_thread_head_row(
    thread_id: ChatThreadId,
    raw: (
        String,
        String,
        Option<String>,
        String,
        i64,
        String,
        i64,
        i64,
        Option<String>,
        i64,
        Option<i64>,
        Option<String>,
    ),
) -> Result<ThreadHeadRow, PortError> {
    let (
        kind_raw,
        owner_raw,
        proj_opt,
        title,
        head_leaf_raw,
        head_rev_raw,
        updated_seq_raw,
        next_entry_raw,
        run_opt,
        tainted_mask,
        raw_epoch,
        active_run_generation,
    ) = raw;
    let (kind, owner, project_folder, head_leaf_seq) =
        parse_thread_access(&kind_raw, &owner_raw, proj_opt.as_deref(), head_leaf_raw)?;
    let head_rev_id = RevisionId::parse(&head_rev_raw)
        .map_err(|_| internal_not_committed("corrupt_thread_rev", "invalid head_rev_id"))?;
    let updated_seq = crate::codec::i64_to_space_seq(updated_seq_raw)?;
    let next_entry_seq =
        ThreadEntrySeq::new(u64::try_from(next_entry_raw).map_err(|_| {
            internal_not_committed("corrupt_next_entry", "negative next_entry_seq")
        })?)?;
    let active_run_id = match run_opt {
        Some(s) => Some(
            AgentRunId::parse(&s)
                .map_err(|_| internal_not_committed("corrupt_thread_run", "invalid AgentRunId"))?,
        ),
        None => None,
    };

    Ok(ThreadHeadRow {
        thread_id,
        kind,
        owner,
        project_folder,
        title,
        head_leaf_seq,
        head_rev_id,
        updated_seq,
        next_entry_seq,
        active_run_id,
        active_run_epoch: raw_epoch
            .map(|epoch| LeaseEpoch::new(epoch as u64))
            .transpose()?,
        active_run_generation,
        tainted_mask,
    })
}

/// Search, change seeds and provider admission only need visibility and the live branch tip.
#[derive(Clone, Debug)]
pub(crate) struct ThreadAccessRow {
    pub(crate) thread_id: ChatThreadId,
    pub(crate) kind: ChatThreadKind,
    pub(crate) owner: PrincipalId,
    pub(crate) project_folder: Option<FolderId>,
    head_leaf_seq: ThreadEntrySeq,
    tainted_mask: i64,
}

impl ThreadAccessRow {
    pub(crate) fn taint_mask(&self) -> u32 {
        decode_chat_taint_mask(self.tainted_mask)
    }
}

fn parse_thread_access(
    kind_raw: &str,
    owner_raw: &str,
    proj_opt: Option<&str>,
    head_leaf_raw: i64,
) -> Result<
    (
        ChatThreadKind,
        PrincipalId,
        Option<FolderId>,
        ThreadEntrySeq,
    ),
    PortError,
> {
    let kind = chat_thread_kind_from_db(kind_raw)?;
    let owner = PrincipalId::parse(owner_raw)
        .map_err(|_| internal_not_committed("corrupt_thread_owner", "invalid owner_id"))?;
    let project_folder = match proj_opt {
        Some(s) => Some(
            FolderId::parse(s)
                .map_err(|_| internal_not_committed("corrupt_thread_proj", "invalid FolderId"))?,
        ),
        None => None,
    };
    let head_leaf_seq = ThreadEntrySeq::new(
        u64::try_from(head_leaf_raw)
            .map_err(|_| internal_not_committed("corrupt_head_leaf", "negative head_leaf_seq"))?,
    )?;
    Ok((kind, owner, project_folder, head_leaf_seq))
}

pub(crate) async fn load_thread_heads_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_ids: &[ChatThreadId],
) -> Result<BTreeMap<ChatThreadId, ThreadAccessRow>, PortError> {
    type RawAccess = (String, String, String, Option<String>, i64, i64);
    let mut out = BTreeMap::new();
    for chunk in thread_ids.chunks(200) {
        let ids: Vec<_> = chunk.iter().map(ChatThreadId::as_str).collect();
        let rows = match tx {
            BackendConn::Sqlite(conn) => {
                let json = serde_json::to_string(&ids)
                    .map_err(|err| internal_not_committed("encode_thread_ids", err.to_string()))?;
                sqlx::query_as::<_, RawAccess>(
                    "SELECT thread_id, kind, owner_id, project_folder_id, head_leaf_seq, ext_space_tainted_mask
                     FROM chat_threads WHERE space_id = ?1 AND thread_id IN (SELECT value FROM json_each(?2))",
                )
                .bind(space_id.as_str())
                .bind(json)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_load_threads_batch", err.to_string()))?
            }
            BackendConn::Postgres(conn) => sqlx::query_as::<_, RawAccess>(
                "SELECT thread_id, kind, owner_id, project_folder_id, head_leaf_seq, ext_space_tainted_mask::BIGINT
                 FROM chat_threads WHERE space_id = $1 AND thread_id = ANY($2)",
            )
            .bind(space_id.as_str())
            .bind(&ids)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_threads_batch", err))?,
        };
        for (id, kind, owner, project, tip, tainted_mask) in rows {
            let thread_id = ChatThreadId::parse(&id)
                .map_err(|_| internal_not_committed("corrupt_thread_id", "invalid thread_id"))?;
            let (kind, owner, project_folder, head_leaf_seq) =
                parse_thread_access(&kind, &owner, project.as_deref(), tip)?;
            out.insert(
                thread_id.clone(),
                ThreadAccessRow {
                    thread_id,
                    kind,
                    owner,
                    project_folder,
                    head_leaf_seq,
                    tainted_mask,
                },
            );
        }
    }
    Ok(out)
}

async fn load_thread_head_opt_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
) -> Result<Option<ThreadHeadRow>, PortError> {
    #[allow(clippy::type_complexity)]
    let raw: Option<(
        String,
        String,
        Option<String>,
        String,
        i64,
        String,
        i64,
        i64,
        Option<String>,
        i64,
        Option<i64>,
        Option<String>,
    )> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT kind, owner_id, project_folder_id, title, head_leaf_seq,
                        head_rev_id, updated_seq, next_entry_seq, active_run_id, ext_space_tainted_mask,
                        active_run_epoch, active_run_generation
                 FROM chat_threads WHERE space_id = ? AND thread_id = ?",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_thread", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("kind"),
                    row.get("owner_id"),
                    row.get("project_folder_id"),
                    row.get("title"),
                    row.get("head_leaf_seq"),
                    row.get("head_rev_id"),
                    row.get("updated_seq"),
                    row.get("next_entry_seq"),
                    row.get("active_run_id"),
                    row.get("ext_space_tainted_mask"),
                    row.get("active_run_epoch"),
                    row.get("active_run_generation"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT kind, owner_id, project_folder_id, title, head_leaf_seq,
                        head_rev_id, updated_seq, next_entry_seq, active_run_id, ext_space_tainted_mask::BIGINT AS tainted_mask,
                        active_run_epoch, active_run_generation
                 FROM chat_threads WHERE space_id = $1 AND thread_id = $2",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_thread", err))?;
            r.map(|row| {
                (
                    row.get("kind"),
                    row.get("owner_id"),
                    row.get("project_folder_id"),
                    row.get("title"),
                    row.get("head_leaf_seq"),
                    row.get("head_rev_id"),
                    row.get("updated_seq"),
                    row.get("next_entry_seq"),
                    row.get("active_run_id"),
                    row.get("tainted_mask"),
                    row.get("active_run_epoch"),
                    row.get("active_run_generation"),
                )
            })
        }
    };

    raw.map(|row| parse_thread_head_row(thread_id.clone(), row))
        .transpose()
}

async fn load_thread_head_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
) -> Result<ThreadHeadRow, PortError> {
    load_thread_head_opt_tx(tx, space_id, thread_id)
        .await?
        .ok_or_else(|| DomainError::ResourceNotFound.into())
}

fn entry_kind_to_db(kind: &ChatEntryKind) -> (&'static str, Option<&str>) {
    match kind {
        ChatEntryKind::Human => ("human", None),
        ChatEntryKind::Model => ("model", None),
        ChatEntryKind::Tool { call_id } => ("tool", Some(call_id.as_str())),
        ChatEntryKind::Compaction => ("compaction", None),
        ChatEntryKind::Redacted => ("redacted", None),
    }
}

fn entry_kind_from_db(
    kind: &str,
    tool_call_id: Option<String>,
) -> Result<ChatEntryKind, PortError> {
    match kind {
        "human" => Ok(ChatEntryKind::Human),
        "model" => Ok(ChatEntryKind::Model),
        "tool" => {
            let raw = tool_call_id.ok_or_else(|| {
                internal_not_committed("corrupt_tool_call_id", "tool entry missing tool_call_id")
            })?;
            let key = CommandKey::parse(&raw)
                .map_err(|_| internal_not_committed("corrupt_tool_key", "invalid CommandKey"))?;
            Ok(ChatEntryKind::Tool { call_id: key })
        }
        "compaction" => Ok(ChatEntryKind::Compaction),
        "redacted" => Ok(ChatEntryKind::Redacted),
        other => Err(internal_not_committed(
            "corrupt_chat_entry_kind",
            format!("unexpected chat entry kind '{other}'"),
        )),
    }
}

/// Jumps along `anc_256_seq` / `anc_16_seq` / `parent_seq` from `start_seq` (whose depth is `>= target_depth`)
/// to the exact ancestor at `target_depth` in a single bounded PK-indexed recursive query.
pub(crate) async fn jump_to_ancestor_at_depth_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    start_seq: ThreadEntrySeq,
    target_depth: u32,
) -> Result<Option<ThreadEntrySeq>, PortError> {
    let start_i64 = start_seq.get() as i64;
    let target_i64 = i64::from(target_depth);
    let landed_opt: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "WITH RECURSIVE jump(entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq, hops) AS (
                 SELECT entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq, 0
                 FROM chat_entries
                 WHERE space_id = ? AND thread_id = ? AND entry_seq = ?
                 UNION ALL
                 SELECT e.entry_seq, e.branch_depth, e.parent_seq, e.anc_16_seq, e.anc_256_seq, j.hops + 1
                 FROM jump j
                 CROSS JOIN chat_entries e
                 WHERE e.space_id = ?
                   AND e.thread_id = ?
                   AND e.entry_seq = CASE
                       WHEN j.branch_depth - ? >= 256 AND j.anc_256_seq IS NOT NULL THEN j.anc_256_seq
                       WHEN j.branch_depth - ? >= 16 AND j.anc_16_seq IS NOT NULL THEN j.anc_16_seq
                       ELSE j.parent_seq
                   END
                   AND j.branch_depth > ? AND j.hops < 100000
             )
             SELECT entry_seq FROM jump WHERE branch_depth = ? LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(start_i64)
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(target_i64)
        .bind(target_i64)
        .bind(target_i64)
        .bind(target_i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_jump_ancestor", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "WITH RECURSIVE jump(entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq, hops) AS (
                 SELECT entry_seq, branch_depth::BIGINT, parent_seq, anc_16_seq, anc_256_seq, 0::BIGINT
                 FROM chat_entries
                 WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3
                 UNION ALL
                 SELECT e.entry_seq, e.branch_depth::BIGINT, e.parent_seq, e.anc_16_seq, e.anc_256_seq, j.hops + 1
                 FROM jump j
                 JOIN LATERAL (
                     SELECT entry_seq, branch_depth, parent_seq, anc_16_seq, anc_256_seq
                     FROM chat_entries
                     WHERE space_id = $1
                       AND thread_id = $2
                       AND entry_seq = CASE
                           WHEN j.branch_depth - $4 >= 256 AND j.anc_256_seq IS NOT NULL THEN j.anc_256_seq
                           WHEN j.branch_depth - $4 >= 16 AND j.anc_16_seq IS NOT NULL THEN j.anc_16_seq
                           ELSE j.parent_seq
                       END
                     LIMIT 1
                 ) e ON true
                 WHERE j.branch_depth > $4 AND j.hops < 100000
             )
             SELECT entry_seq FROM jump WHERE branch_depth = $4 LIMIT 1",
        )
        // Use an unnamed statement so PostgreSQL never reuses a cached small-table
        // plan across threads of vastly different depths.
        .persistent(false)
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(start_i64)
        .bind(target_i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_jump_ancestor", err))?,
    };

    match landed_opt {
        Some(raw) => Ok(Some(ThreadEntrySeq::new(u64::try_from(raw).map_err(
            |_| internal_not_committed("corrupt_jump_seq", "negative entry_seq"),
        )?)?)),
        None => Ok(None),
    }
}

async fn load_entry_depth_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    entry_seq: ThreadEntrySeq,
) -> Result<Option<u32>, PortError> {
    let seq_i64 = entry_seq.get() as i64;
    let raw: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT branch_depth FROM chat_entries
             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(seq_i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_entry_depth", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT branch_depth::BIGINT
             FROM chat_entries
             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(seq_i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_entry_depth", err))?,
    };

    match raw {
        Some(d) => {
            let depth = u32::try_from(d).map_err(|_| {
                internal_not_committed("corrupt_branch_depth", "invalid branch_depth")
            })?;
            Ok(Some(depth))
        }
        None => Ok(None),
    }
}

struct ParentSkipInfo {
    parent_opt: Option<ThreadEntrySeq>,
    depth: u32,
    anc_16: Option<ThreadEntrySeq>,
    anc_256: Option<ThreadEntrySeq>,
    parent_tainted: bool,
    parent_egress_anchor: Option<ThreadEntrySeq>,
    parent_run_id: Option<String>,
}

async fn compute_skip_pointers_for_parent_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    thread_kind: ChatThreadKind,
    parent: ThreadEntrySeq,
) -> Result<ParentSkipInfo, PortError> {
    if parent == ThreadEntrySeq::ZERO {
        return Ok(ParentSkipInfo {
            parent_opt: None,
            depth: 0,
            anc_16: None,
            anc_256: None,
            parent_tainted: false,
            parent_egress_anchor: None,
            parent_run_id: None,
        });
    }
    type ParentSkipRow = (i64, i64, Option<i64>, i64, Option<String>, Option<i64>, i64);
    let parent_row: Option<ParentSkipRow> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT branch_depth, ext_space_tainted, egress_anchor_seq,
                    CASE WHEN branch_egress_json IS NOT NULL THEN 1 ELSE 0 END AS has_egress_json,
                    agent_run_id, parent_seq, human_origin
             FROM chat_entries
             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(parent.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_parent_skip_info", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT branch_depth::BIGINT, ext_space_tainted::BIGINT, egress_anchor_seq,
                    CASE WHEN branch_egress_json IS NOT NULL THEN 1::BIGINT ELSE 0::BIGINT END AS has_egress_json,
                    agent_run_id, parent_seq, human_origin::BIGINT
             FROM chat_entries
             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(parent.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_parent_skip_info", err))?,
    };
    let Some((
        parent_depth_raw,
        parent_tainted_raw,
        anchor_raw,
        has_egress_json,
        parent_run_id,
        grandparent_seq,
        parent_human_origin,
    )) = parent_row
    else {
        return Err(DomainError::ResourceNotFound.into());
    };
    let parent_depth = u32::try_from(parent_depth_raw)
        .map_err(|_| internal_not_committed("corrupt_branch_depth", "invalid branch_depth"))?;
    if parent_human_origin != 0 && parent_human_origin != 1 {
        return Err(internal_not_committed(
            "corrupt_human_origin",
            format!(
                "parent entry {} has invalid human_origin {parent_human_origin}",
                parent.get()
            ),
        ));
    }
    if has_egress_json != 0 {
        if anchor_raw != Some(parent.get() as i64) || parent_human_origin != 0 {
            return Err(internal_not_committed(
                "corrupt_egress_anchor",
                format!(
                    "parent entry {} has invalid own branch_egress_json (anchor={anchor_raw:?}, human_origin={parent_human_origin})",
                    parent.get()
                ),
            ));
        }
    } else if let Some(gp_seq) = grandparent_seq {
        type GrandparentRow = (Option<i64>, i64, Option<String>);
        let gp: Option<GrandparentRow> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(
                "SELECT egress_anchor_seq,
                        CASE WHEN branch_egress_json IS NOT NULL THEN 1 ELSE 0 END,
                        agent_run_id
                 FROM chat_entries
                 WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(gp_seq)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_gp_egress_info", err.to_string()))?,
            BackendConn::Postgres(conn) => sqlx::query_as(
                "SELECT egress_anchor_seq,
                        CASE WHEN branch_egress_json IS NOT NULL THEN 1::BIGINT ELSE 0::BIGINT END,
                        agent_run_id
                 FROM chat_entries
                 WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(gp_seq)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_gp_egress_info", err))?,
        };
        let Some((gp_anchor, gp_has_json, gp_run_id)) = gp else {
            return Err(internal_not_committed(
                "corrupt_egress_anchor",
                format!(
                    "parent entry {} references missing grandparent {}",
                    parent.get(),
                    gp_seq
                ),
            ));
        };
        if gp_has_json != 0 && gp_anchor != Some(gp_seq) {
            return Err(internal_not_committed(
                "corrupt_egress_anchor",
                format!(
                    "grandparent entry {} has branch_egress_json without matching egress_anchor_seq ({gp_anchor:?})",
                    gp_seq
                ),
            ));
        }
        let keeper_reset = thread_kind == ChatThreadKind::KeeperLog
            && parent_human_origin == 0
            && parent_run_id.as_deref() != gp_run_id.as_deref();
        let expected_anchor = if keeper_reset { None } else { gp_anchor };
        if anchor_raw != expected_anchor {
            return Err(internal_not_committed(
                "corrupt_egress_anchor",
                format!(
                    "parent entry {} egress_anchor_seq ({anchor_raw:?}) does not match inherited anchor ({expected_anchor:?})",
                    parent.get()
                ),
            ));
        }
    } else if anchor_raw.is_some() {
        return Err(internal_not_committed(
            "corrupt_egress_anchor",
            format!(
                "root parent entry {} has egress_anchor_seq ({anchor_raw:?}) without branch_egress_json",
                parent.get()
            ),
        ));
    }
    let parent_egress_anchor = anchor_raw.map(queue::seq_from_db).transpose()?;
    if let Some(anchor_seq) = parent_egress_anchor {
        let (anchor_raw_json, anchor_depth) =
            load_anchor_egress_json_tx(tx, space_id, thread_id, anchor_seq).await?;
        let _ = content::decode_egress_scope(space_id, &anchor_raw_json)?;
        if anchor_seq != parent {
            if anchor_depth >= parent_depth {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!(
                        "parent entry {} (depth {parent_depth}) has invalid anchor {} (depth {anchor_depth})",
                        parent.get(),
                        anchor_seq.get()
                    ),
                ));
            }
            let actual =
                jump_to_ancestor_at_depth_tx(tx, space_id, thread_id, parent, anchor_depth).await?;
            if actual != Some(anchor_seq) {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!(
                        "parent entry {} egress anchor {} is not on its branch ancestry",
                        parent.get(),
                        anchor_seq.get()
                    ),
                ));
            }
        }
    }
    let depth = parent_depth
        .checked_add(1)
        .ok_or_else(|| DomainError::validation(ValidationReason::SequenceOverflow))?;

    let anc_16 = if depth >= 16 {
        let target_16 = depth - 16;
        let found = jump_to_ancestor_at_depth_tx(tx, space_id, thread_id, parent, target_16)
            .await?
            .ok_or_else(|| {
                internal_not_committed("missing_anc_16", "failed to resolve anc_16_seq")
            })?;
        Some(found)
    } else {
        None
    };

    let anc_256 = if depth >= 256 {
        let target_256 = depth - 256;
        let start = anc_16.expect("depth >= 256 implies anc_16 is Some");
        let found = jump_to_ancestor_at_depth_tx(tx, space_id, thread_id, start, target_256)
            .await?
            .ok_or_else(|| {
                internal_not_committed("missing_anc_256", "failed to resolve anc_256_seq")
            })?;
        Some(found)
    } else {
        None
    };

    Ok(ParentSkipInfo {
        parent_opt: Some(parent),
        depth,
        anc_16,
        anc_256,
        parent_tainted: parent_tainted_raw != 0,
        parent_egress_anchor,
        parent_run_id,
    })
}

fn build_ancestors_vec(
    anc_16: Option<ThreadEntrySeq>,
    anc_256: Option<ThreadEntrySeq>,
) -> Vec<ThreadEntrySeq> {
    let mut v = Vec::new();
    if let Some(a16) = anc_16 {
        v.push(a16);
    }
    if let Some(a256) = anc_256 {
        v.push(a256);
    }
    v
}

/// Thread titles retain their original spelling in the head and its revisions.
pub fn valid_chat_title(title: &str) -> bool {
    !title.trim().is_empty() && !title.contains('\0')
}

fn authorize_create_chat_static(
    auth: &EngineAuthContext,
    space: &Space,
    input: &CreateChat,
) -> Result<u32, PortError> {
    let keeper = matches!(auth.kind(), PrincipalKind::Keeper(_)) || auth.keeper_log().is_some();
    if (keeper || input.kind == ChatThreadKind::KeeperLog)
        && (input.kind != ChatThreadKind::KeeperLog
            || auth.keeper_log() != Some(&input.thread)
            || auth
                .spaces()
                .get(&space.id)
                .and_then(|grant| grant.project_root.as_ref())
                != input.project_folder.as_ref())
    {
        return Err(DomainError::SpaceReadOnly.into());
    }
    auth.can_view_chat_thread(
        space,
        &input.thread,
        input.kind,
        &input.owner,
        input.project_folder.as_ref(),
        false,
    )?;
    let caller_taint_bits = auth.taint().bits();
    if caller_taint_bits != 0
        && (input.kind == ChatThreadKind::SpaceGroup || space.kind == SpaceKind::Shared)
    {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    Ok(caller_taint_bits)
}

async fn create_chat_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<CreateChat>,
) -> Result<Committed<ChatThread>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "create_chat");
    validate_mutation_identity(&ctx, &request.identity)?;
    crate::domain::common::require_empty_preconditions(&request.preconditions)?;
    if request.input.owner != *ctx.auth().principal() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if !valid_chat_title(&request.input.title) {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }

    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;
    authorize_chat_write_on_space(ctx.auth(), &space_rec.space)?;
    forbid_agent_run_chat_mutation(ctx.auth())?;
    forbid_project_agent_run(ctx.auth(), &space_rec.space)?;
    authorize_create_chat_static(ctx.auth(), &space_rec.space, &request.input)?;

    let mut fp = blake3::Hasher::new();
    fp.update(request.input.thread.as_str().as_bytes());
    fp.update(&[0]);
    fp.update(chat_thread_kind_to_db(request.input.kind).as_bytes());
    fp.update(&[0]);
    fp.update(request.input.owner.as_str().as_bytes());
    fp.update(&[0]);
    if let Some(pf) = &request.input.project_folder {
        fp.update(pf.as_str().as_bytes());
    }
    fp.update(&[0]);
    fp.update(request.input.title.as_bytes());
    let boundary = crate::runtime::taint::BoundaryTaint::new();
    let idemp = derive_command_identity_spec(
        &ctx,
        &request.identity,
        "create_chat",
        fp.finalize().as_bytes(),
    )
    .for_create_chat(ctx.auth(), &request.input.thread, &boundary);

    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let auth = ctx.auth().clone();
    let input = request.input;
    let tx_boundary = boundary.clone();

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                authorize_chat_write_on_space(&auth, &live_space.space)?;
                forbid_agent_run_chat_mutation(&auth)?;
                forbid_project_agent_run(&auth, &live_space.space)?;
                let caller_taint_bits =
                    authorize_create_chat_static(&auth, &live_space.space, &input)?;
                if let Some(existing) =
                    load_thread_head_opt_tx(tx, &scope.space_id, &input.thread).await?
                {
                    let dup_taint = admit_thread(
                        &auth,
                        &live_space.space,
                        &existing,
                        ThreadAccessMode::Mutate,
                    )?;
                    tx_boundary.stage(dup_taint);
                    return Err(DomainError::validation(ValidationReason::DuplicateKey).into());
                }

                if let Some(pf) = &input.project_folder {
                    let mut cache = FolderAncestryCache::default();
                    cache
                        .preload_batch_tx(tx, &scope.space_id, std::slice::from_ref(pf))
                        .await?;
                    let ancestry = cache
                        .load_ancestry_tx(tx, &scope.space_id, pf, true)
                        .await?;
                    if ancestry.project.as_ref() != Some(pf) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                }

                let meta = ThreadRevisionMetadata {
                    thread_id: input.thread.clone(),
                    kind: input.kind,
                    owner_id: input.owner.clone(),
                    project_folder_id: input.project_folder.clone(),
                    title: input.title.clone(),
                    head_leaf_seq: ThreadEntrySeq::ZERO,
                    taint_mask: caller_taint_bits,
                }
                .encode_for_creation()?;

                let seq = item_ctx.alloc_next_seq()?;
                let rev_id = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let kind_str = chat_thread_kind_to_db(input.kind);
                let taint_mask: i64 = i64::from(caller_taint_bits);

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "INSERT INTO chat_threads (
                                space_id, history_incarnation, thread_id, kind, owner_id,
                                project_folder_id, title, head_leaf_seq, head_rev_id,
                                next_entry_seq, active_run_id, ext_space_tainted_mask,
                                created_seq, updated_seq, created_at_sec, created_at_nsec,
                                updated_at_sec, updated_at_nsec
                             ) VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, 1, NULL, ?, ?, ?, ?, ?, ?, ?)",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(scope.incarnation.as_bytes().as_slice())
                        .bind(input.thread.as_str())
                        .bind(kind_str)
                        .bind(input.owner.as_str())
                        .bind(input.project_folder.as_ref().map(FolderId::as_str))
                        .bind(&input.title)
                        .bind(rev_id.as_str())
                        .bind(taint_mask)
                        .bind(seq_i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(sec)
                        .bind(nsec)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_create_chat", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "INSERT INTO chat_threads (
                                space_id, history_incarnation, thread_id, kind, owner_id,
                                project_folder_id, title, head_leaf_seq, head_rev_id,
                                next_entry_seq, active_run_id, ext_space_tainted_mask,
                                created_seq, updated_seq, created_at_sec, created_at_nsec,
                                updated_at_sec, updated_at_nsec
                             ) VALUES ($1, $2, $3, $4, $5, $6, $7, 0, $8, 1, NULL, $9, $10, $10, $11, $12, $11, $12)",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(scope.incarnation.as_bytes().as_slice())
                        .bind(input.thread.as_str())
                        .bind(kind_str)
                        .bind(input.owner.as_str())
                        .bind(input.project_folder.as_ref().map(FolderId::as_str))
                        .bind(&input.title)
                        .bind(rev_id.as_str())
                        .bind(taint_mask)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_create_chat", err.to_string()))?;
                    }
                }

                let run_opt = extract_agent_run_from_auth(&auth);
                insert_revision_row(
                    tx,
                    &scope,
                    &rev_id,
                    "thread",
                    input.thread.as_str(),
                    seq,
                    seq,
                    None,
                    None,
                    None,
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                let thread_val = StoredChatThreadV1 {
                    id: input.thread.clone(),
                    space: scope.space_id.clone(),
                    kind: input.kind,
                    owner: input.owner,
                    project_folder: input.project_folder,
                    title: input.title,
                    active_run: None,
                    head: ThreadEntrySeq::ZERO,
                    revision: rev_id.clone(),
                    updated_seq: seq,
                    taint_mask: caller_taint_bits,
                };
                let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                let stored_resp = StoredCommittedChatThreadV1 {
                    value: thread_val,
                    receipt,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;
                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope.clone(),
                    range,
                    "create_chat",
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::UnknownEffect,
                    },
                    Vec::new(),
                )?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "create_chat".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "thread".to_owned(),
                        entity_id: input.thread.as_str().to_owned(),
                        op_kind: "create".to_owned(),
                        rev_id,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: Vec::new(),
                    response_bytes: resp_bytes,
                })
            })
        }),
    };

    let (stored, replayed) = match deadline
        .submit_with_replay::<StoredCommittedChatThreadV1>(store, &ctx.budget, intent)
        .await
    {
        Ok(ok) => ok,
        Err(err) => {
            return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
        }
    };
    let committed_mask = merge_thread_taint_mask(0, stored.value.taint_mask);
    if committed_mask != 0 {
        ctx.auth().taint().mark_bits(committed_mask);
    }
    Ok(stored.into_committed(replayed))
}

async fn fork_chat_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<ForkChat>,
) -> Result<Committed<ChatThread>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "fork_chat");
    validate_mutation_identity(&ctx, &request.identity)?;
    forbid_keeper_chat_mutation(ctx.auth())?;
    crate::domain::common::require_revision_only(&request.preconditions)?;
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;
    forbid_agent_run_chat_mutation(ctx.auth())?;
    forbid_project_agent_run(ctx.auth(), &space_rec.space)?;

    let fp = format!(
        "thread={};parent={}",
        request.input.thread.as_str(),
        request.input.parent.get()
    );
    let boundary = crate::runtime::taint::BoundaryTaint::new();
    let idemp = derive_command_identity_spec(&ctx, &request.identity, "fork_chat", fp.as_bytes())
        .with_preconditions(&request.preconditions)
        .for_chat(ctx.auth(), &request.input.thread, Vec::new(), &boundary);

    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let auth = ctx.auth().clone();
    let preconditions = request.preconditions;
    let input = request.input;
    let tx_boundary = boundary.clone();

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                authorize_chat_write_on_space(&auth, &live_space.space)?;
                forbid_agent_run_chat_mutation(&auth)?;
                forbid_project_agent_run(&auth, &live_space.space)?;

                let th = load_thread_head_tx(tx, &scope.space_id, &input.thread).await?;
                let fork_taint =
                    admit_thread(&auth, &live_space.space, &th, ThreadAccessMode::Mutate)?;
                tx_boundary.stage_bits(fork_taint.bits());
                if th.kind == ChatThreadKind::KeeperLog
                    && !matches!(auth.kind(), PrincipalKind::Keeper(_))
                {
                    fork_taint.discard();
                    return Err(DomainError::SpaceReadOnly.into());
                }
                if th.active_run_id.is_some() || auth.taint().is_tainted() {
                    fork_taint.discard();
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                if let Err(err) =
                    require_leaf_exists_tx(tx, &scope.space_id, &input.thread, input.parent).await
                {
                    fork_taint.discard();
                    return Err(err);
                }

                if let Some(expected_rev) = &preconditions.revision
                    && *expected_rev != th.head_rev_id
                {
                    fork_taint.discard();
                    return Err(DomainError::RevisionConflict {
                        current: th.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                if auth.taint().is_tainted() {
                    fork_taint.discard();
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }

                let seq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let leaf_i64 = input.parent.get() as i64;
                let th_taint_mask = th.taint_mask();
                let taint_mask: i64 = i64::from(th_taint_mask);

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE chat_threads
                             SET head_leaf_seq = ?, head_rev_id = ?, ext_space_tainted_mask = ?,
                                 updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?
                             WHERE space_id = ? AND thread_id = ?",
                        )
                        .bind(leaf_i64)
                        .bind(new_rev.as_str())
                        .bind(taint_mask)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_fork_chat", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE chat_threads
                             SET head_leaf_seq = $1, head_rev_id = $2, ext_space_tainted_mask = $3,
                                 updated_seq = $4, updated_at_sec = $5, updated_at_nsec = $6
                             WHERE space_id = $7 AND thread_id = $8",
                        )
                        .bind(leaf_i64)
                        .bind(new_rev.as_str())
                        .bind(taint_mask)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_fork_chat", err.to_string()))?;
                    }
                }

                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(
                    ThreadRevisionMetadata {
                        thread_id: th.thread_id.clone(),
                        kind: th.kind,
                        owner_id: th.owner.clone(),
                        project_folder_id: th.project_folder.clone(),
                        title: th.title.clone(),
                        head_leaf_seq: input.parent,
                        taint_mask: th_taint_mask,
                    },
                ))
                .encode()?;

                let run_opt = extract_agent_run_from_auth(&auth);
                insert_revision_row(
                    tx,
                    &scope,
                    &new_rev,
                    "thread",
                    th.thread_id.as_str(),
                    seq,
                    seq,
                    Some(&th.head_rev_id),
                    None,
                    None,
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                let thread_val = StoredChatThreadV1 {
                    id: th.thread_id.clone(),
                    space: scope.space_id.clone(),
                    kind: th.kind,
                    owner: th.owner,
                    project_folder: th.project_folder,
                    title: th.title,
                    active_run: th.active_run_id,
                    head: input.parent,
                    revision: new_rev.clone(),
                    updated_seq: seq,
                    taint_mask: th_taint_mask,
                };
                item_ctx.record_delivery_taint(auth.clone(), fork_taint);
                let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                let stored_resp = StoredCommittedChatThreadV1 {
                    value: thread_val,
                    receipt,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;
                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope.clone(),
                    range,
                    "fork_chat",
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::UnknownEffect,
                    },
                    Vec::new(),
                )?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "fork_chat".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "thread".to_owned(),
                        entity_id: th.thread_id.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id: new_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: Vec::new(),
                    response_bytes: resp_bytes,
                })
            })
        }),
    };

    let (stored, replayed) = match deadline
        .submit_with_replay::<StoredCommittedChatThreadV1>(store, &ctx.budget, intent)
        .await
    {
        Ok(ok) => ok,
        Err(err) => {
            return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
        }
    };
    let committed_mask = merge_thread_taint_mask(0, stored.value.taint_mask);
    if committed_mask != 0 {
        ctx.auth().taint().mark_bits(committed_mask);
    }
    Ok(stored.into_committed(replayed))
}

async fn append_chat_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    mut request: Mutation<AppendChat>,
) -> Result<Committed<ChatEntry>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "append_chat");
    validate_mutation_identity(&ctx, &request.identity)?;
    crate::domain::common::require_revision_only(&request.preconditions)?;
    if request.input.kind == ChatEntryKind::Redacted {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    let is_run = matches!(
        ctx.auth().kind(),
        PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
    );
    let kind_authorized = match request.input.kind {
        ChatEntryKind::Human => ctx.auth().is_interactive_direct_human(),
        ChatEntryKind::Model | ChatEntryKind::Tool { .. } | ChatEntryKind::Compaction => is_run,
        ChatEntryKind::Redacted => false,
    };
    if ctx.auth().is_proposal_read() || !kind_authorized {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if (!request.input.tool_calls.is_empty()
        || request.input.interruption.is_some()
        || request.input.egress_delta.is_some()
        || request.input.proposed_diff.is_some())
        && !is_run
    {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    let (format, proposal) = content::prepare(&mut request.input)?;
    let delta_json = request
        .input
        .egress_delta
        .as_ref()
        .filter(|delta| !delta.is_empty())
        .map(content::encode_egress_scope)
        .transpose()?;
    let ChatInputBody::Text(body_text) = &request.input.body;
    if body_text.len() > ChatInputBody::MAX_ENTRY_BYTES
        || request.input.referenced_notes.len() > AppendChat::MAX_REFERENCED_NOTES
    {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }

    let mut fp = blake3::Hasher::new();
    fp.update(request.input.thread.as_str().as_bytes());
    fp.update(&[0]);
    fp.update(&request.input.parent.get().to_be_bytes());
    fp.update(&[0]);
    let (k_str, tc_opt) = entry_kind_to_db(&request.input.kind);
    fp.update(k_str.as_bytes());
    if let Some(tc) = tc_opt {
        fp.update(tc.as_bytes());
    }
    fp.update(&[0]);
    fp.update(&[1]);
    fp.update(body_text.as_bytes());
    for r in &request.input.referenced_notes {
        fp.update(r.space_id.as_str().as_bytes());
        fp.update(r.note_id.as_str().as_bytes());
    }
    fp.update(&[u8::from(request.input.tainted)]);
    if format != content::BodyFormat::Plain
        || request.input.compacts_through.is_some()
        || delta_json.is_some()
        || proposal.is_some()
    {
        fp.update(b"chat-derived-v2");
        fp.update(&format.db().to_be_bytes());
        if let Some(through) = request.input.compacts_through {
            fp.update(b"compacts-through");
            fp.update(&through.get().to_be_bytes());
        }
        if let Some(delta) = &delta_json {
            fp.update(b"egress-delta");
            fp.update(delta.as_bytes());
        }
        if let Some(proposal) = &proposal {
            fp.update(b"chat-proposal-v1");
            fp.update(proposal.effect_kind.as_db_str().as_bytes());
            fp.update(&[0]);
            fp.update(proposal.envelope.as_bytes());
        }
    }
    let boundary = crate::runtime::taint::BoundaryTaint::new();
    let idemp = derive_command_identity_spec(
        &ctx,
        &request.identity,
        "append_chat",
        fp.finalize().as_bytes(),
    )
    .with_preconditions(&request.preconditions)
    .with_chat_body(&request.input.body, &request.input.referenced_notes)
    .for_chat(
        ctx.auth(),
        &request.input.thread,
        request.input.referenced_notes.clone(),
        &boundary,
    );

    let (space_rec, replayed) = match deadline
        .prepare_read(&ctx.budget, || {
            read_space_and_receipt_staged::<StoredCommittedChatEntryV1>(
                store,
                ctx.scope(),
                &idemp,
                Some(&ctx.budget),
            )
        })
        .await
    {
        Ok(ok) => ok,
        Err(err) => {
            return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
        }
    };
    if let Some((mut replayed, replay_taint)) = replayed {
        // Older receipts can retain a compaction detail whose checkpoint was
        // already invalidated. Resolve its current visibility before returning it.
        if matches!(replayed.value.kind, StoredChatEntryKindV1::Compaction) {
            let limit = notarium_core::ports::PageLimit::new(1)?;
            let staged_ctx = ctx.with_staged_taint();
            let branch = match deadline
                .prepare(&ctx.budget, || {
                    store.read_chat(
                        staged_ctx.clone(),
                        ChatRead {
                            thread: replayed.value.thread.clone(),
                            leaf: replayed.value.seq,
                            before: None,
                            after: None,
                            max_entries: limit,
                        },
                    )
                })
                .await
            {
                Ok(branch) => branch,
                Err(err) => {
                    let mut merged = replay_taint;
                    merged.merge(notarium_core::auth::PendingTaint::from_bits(
                        staged_ctx.auth().taint().bits(),
                    ));
                    if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
                        merged.discard();
                        return Err(deadline_err);
                    }
                    return merged.finish_boundary(ctx.auth(), Err(err));
                }
            };
            ctx.commit_staged_taint(&staged_ctx);
            if !branch.entries.first().is_some_and(|entry| {
                entry.seq == replayed.value.seq && entry.kind == ChatEntryKind::Compaction
            }) {
                replayed = replayed.sanitized_for_redaction();
            }
        }
        replay_taint.commit(ctx.auth());
        if replayed.value.tainted && !ctx.auth().taint().is_tainted() {
            ctx.auth().taint().mark_external_read();
        }
        return Ok(replayed.into_committed_with_replay(true));
    }

    if request.input.kind == ChatEntryKind::Human {
        let ChatInputBody::Text(text) = &request.input.body;
        content::require_human_text(text)?;
    }

    let ChatInputBody::Text(text) = &request.input.body;
    let large_text = if text.len() as u64 > ChatInputBody::INLINE_MAX_BYTES {
        authorize_chat_write_on_space(ctx.auth(), &space_rec.space)?;
        let prepared = deadline
            .prepare(&ctx.budget, || {
                PreparedBlobSource::prepare_async(text.as_bytes(), store.blob_codec())
            })
            .await?;
        let ticket = deadline
            .prepare(&ctx.budget, || {
                store.stage_blob_for_batch(
                    &space_rec.scope,
                    space_rec.active_epoch,
                    &prepared,
                    ctx.canonical_effect(),
                )
            })
            .await?;
        Some(ticket)
    } else {
        None
    };
    #[cfg(feature = "test-support")]
    crate::test_pause::pause().await;

    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let auth = ctx.auth().clone();
    let preconditions: Preconditions = request.preconditions;
    let input = request.input;
    let owner_store = store.clone();
    let tx_boundary = boundary.clone();

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: large_text
            .as_ref()
            .map_or(0, |ticket| ticket.compressed_size),
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                append_chat_tx(
                    &owner_store,
                    tx,
                    item_ctx,
                    AppendChatWrite {
                        auth,
                        preconditions,
                        input,
                        format,
                        proposal,
                        staged: large_text,
                        receipt_kind: UserInputReceipt::Standalone,
                        boundary: tx_boundary,
                    },
                )
                .await
            })
        }),
    };

    let result: Result<(StoredCommittedChatEntryV1, bool), PortError> = deadline
        .submit_with_replay(store, &ctx.budget, intent)
        .await;
    let (stored, replayed) = match result {
        Ok(ok) => ok,
        Err(err) => {
            return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
        }
    };
    if stored.value.tainted && !ctx.auth().taint().is_tainted() {
        ctx.auth().taint().mark_external_read();
    }
    Ok(stored.into_committed_with_replay(replayed))
}

struct AppendChatWrite {
    auth: EngineAuthContext,
    preconditions: Preconditions,
    input: AppendChat,
    format: content::BodyFormat,
    proposal: Option<content::PreparedProposal>,
    staged: Option<StagedBlobTicket>,
    receipt_kind: UserInputReceipt,
    boundary: crate::runtime::taint::BoundaryTaint,
}

#[allow(clippy::too_many_arguments)]
async fn validate_compaction_cut_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    th: &ThreadHeadRow,
    preconditions: &Preconditions,
    parent: ThreadEntrySeq,
    parent_depth: u32,
    through: ThreadEntrySeq,
    run_opt: Option<&AgentRunId>,
) -> Result<(), PortError> {
    validate_compaction_cut_tx_with_limits(
        tx,
        space_id,
        thread_id,
        th,
        preconditions,
        parent,
        parent_depth,
        through,
        run_opt,
        8,
        100_000,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn validate_compaction_cut_tx_with_limits(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    th: &ThreadHeadRow,
    preconditions: &Preconditions,
    parent: ThreadEntrySeq,
    parent_depth: u32,
    through: ThreadEntrySeq,
    run_opt: Option<&AgentRunId>,
    max_fast_candidate_pages: usize,
    max_walk_hops: i64,
) -> Result<(), PortError> {
    let mismatch = || PortError::from(DomainError::validation(ValidationReason::SourceMismatch));
    if through == ThreadEntrySeq::ZERO || through > parent {
        return Err(mismatch());
    }
    if preconditions.revision.is_some() && th.head_leaf_seq != parent {
        return Err(DomainError::RevisionConflict {
            current: th.head_rev_id.clone(),
            lineage: None,
        }
        .into());
    }
    let cut_row: Option<(String, Option<String>, i64)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                    agent_run_id, branch_depth
             FROM chat_entries
             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(through.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_compaction_cut", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                    agent_run_id, branch_depth::BIGINT
             FROM chat_entries
             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(through.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_compaction_cut", err))?,
    };
    let Some((cut_kind, cut_run_id, cut_depth_raw)) = cut_row else {
        return Err(mismatch());
    };
    if cut_kind == "compaction" || cut_kind == "redacted" {
        return Err(mismatch());
    }
    if th.kind == ChatThreadKind::KeeperLog
        && cut_run_id.as_deref() != run_opt.map(AgentRunId::as_str)
    {
        return Err(mismatch());
    }
    let cut_depth = u32::try_from(cut_depth_raw).map_err(|_| mismatch())?;
    if through < parent {
        if cut_depth >= parent_depth {
            return Err(mismatch());
        }
        let landed =
            jump_to_ancestor_at_depth_tx(tx, space_id, thread_id, parent, cut_depth).await?;
        if landed != Some(through) {
            return Err(mismatch());
        }
        // Verify the first live successor after `through` (if any) is not a
        // `Tool` entry so we never split a `Model(tool_calls) -> Tool*` group.
        // Walk up from bounded windows of up to 256 depths above `cut_depth`
        // in one recursive CTE per window instead of 2K sequential queries.
        let mut window_lo = cut_depth + 1;
        while window_lo <= parent_depth {
            let window_hi = parent_depth.min(window_lo.saturating_add(255));
            let window_top = if window_hi == parent_depth {
                parent
            } else {
                jump_to_ancestor_at_depth_tx(tx, space_id, thread_id, parent, window_hi)
                    .await?
                    .ok_or_else(mismatch)?
            };
            let first_live_kind: Option<String> = match tx {
                BackendConn::Sqlite(conn) => sqlx::query_scalar(
                    "WITH RECURSIVE chain(entry_seq, parent_seq, branch_depth, eff_kind, inline_text, hops) AS (
                         SELECT entry_seq, parent_seq, branch_depth,
                                CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                                inline_text, 0
                         FROM chat_entries
                         WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3
                         UNION ALL
                         SELECT e.entry_seq, e.parent_seq, e.branch_depth,
                                CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END,
                                e.inline_text, c.hops + 1
                         FROM chain c
                         JOIN chat_entries e
                           ON e.space_id = ?1 AND e.thread_id = ?2 AND e.entry_seq = c.parent_seq
                         WHERE c.branch_depth > ?4 AND c.hops < 256
                     )
                     SELECT eff_kind FROM chain
                     WHERE branch_depth >= ?4
                       AND eff_kind NOT IN ('redacted', 'compaction')
                       AND NOT (eff_kind = 'human' AND inline_text IS NOT NULL AND inline_text = '')
                     ORDER BY branch_depth ASC
                     LIMIT 1",
                )
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(window_top.get() as i64)
                .bind(i64::from(window_lo))
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_compaction_next", err.to_string())
                })?,
                BackendConn::Postgres(conn) => sqlx::query_scalar(
                    "WITH RECURSIVE chain(entry_seq, parent_seq, branch_depth, eff_kind, inline_text, hops) AS (
                         SELECT entry_seq, parent_seq, branch_depth,
                                CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                                inline_text, 0
                         FROM chat_entries
                         WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3
                         UNION ALL
                         SELECT e.entry_seq, e.parent_seq, e.branch_depth,
                                CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END,
                                e.inline_text, c.hops + 1
                         FROM chain c
                         JOIN chat_entries e
                           ON e.space_id = $1 AND e.thread_id = $2 AND e.entry_seq = c.parent_seq
                         WHERE c.branch_depth > $4 AND c.hops < 256
                     )
                     SELECT eff_kind FROM chain
                     WHERE branch_depth >= $4
                       AND eff_kind NOT IN ('redacted', 'compaction')
                       AND NOT (eff_kind = 'human' AND inline_text IS NOT NULL AND inline_text = '')
                     ORDER BY branch_depth ASC
                     LIMIT 1",
                )
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(window_top.get() as i64)
                .bind(i32::try_from(window_lo).unwrap_or(i32::MAX))
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_compaction_next", err))?,
            };
            if let Some(kind) = first_live_kind {
                if kind == "tool" {
                    return Err(mismatch());
                }
                break;
            }
            window_lo = window_hi + 1;
        }
    }

    // Strict forward progress over any live compaction already on this branch.
    // Fast-scan at most 8 pages of live compactions with cached depth ancestors,
    // then fall back to walking the active branch directly if sibling forks
    // contain many unrelated compactions.
    let mut cursor_max = parent.get() as i64;
    let mut depth_ancestors: BTreeMap<u32, Option<i64>> = BTreeMap::new();
    depth_ancestors.insert(parent_depth, Some(parent.get() as i64));
    let mut fast_exhausted = max_fast_candidate_pages == 0;
    for _ in 0..max_fast_candidate_pages {
        let candidates: Vec<(i64, i32, Option<i64>)> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(
                "SELECT entry_seq, CAST(branch_depth AS INTEGER), compacts_through
                 FROM chat_entries INDEXED BY idx_chat_entries_compaction
                 WHERE space_id = ? AND thread_id = ?
                   AND kind = 'compaction' AND checkpoint_stale = 0
                   AND entry_seq <= ?
                 ORDER BY entry_seq DESC
                 LIMIT 64",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(cursor_max)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_prev_compaction", err.to_string()))?,
            BackendConn::Postgres(conn) => sqlx::query_as(
                "SELECT entry_seq, CAST(branch_depth AS INTEGER), compacts_through
                 FROM chat_entries
                 WHERE space_id = $1 AND thread_id = $2
                   AND kind = 'compaction' AND checkpoint_stale = 0
                   AND entry_seq <= $3
                 ORDER BY entry_seq DESC
                 LIMIT 64",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(cursor_max)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_prev_compaction", err))?,
        };
        let page_len = candidates.len();
        let mut last_seq = cursor_max;
        let mut needed_depths: BTreeSet<u32> = BTreeSet::new();
        for (cand_seq, cand_depth, _) in &candidates {
            if *cand_depth >= 0
                && (*cand_depth as u32) <= parent_depth
                && *cand_seq != parent.get() as i64
            {
                let d = *cand_depth as u32;
                if !depth_ancestors.contains_key(&d) {
                    needed_depths.insert(d);
                }
            }
        }
        if !needed_depths.is_empty() {
            let jump_reqs: Vec<(ChatThreadId, ThreadEntrySeq, u32)> = needed_depths
                .iter()
                .map(|&d| (thread_id.clone(), parent, d))
                .collect();
            let jumped =
                search::jump_to_ancestors_at_depth_batch_tx(tx, space_id, &jump_reqs).await?;
            for d in needed_depths {
                let landed = jumped
                    .get(&(thread_id.clone(), parent, d))
                    .map(|seq| seq.get() as i64);
                depth_ancestors.insert(d, landed);
            }
        }
        for (cand_seq, cand_depth, prev_through) in candidates {
            last_seq = cand_seq;
            if cand_depth < 0 || cand_depth as u32 > parent_depth {
                continue;
            }
            let is_ancestor = if cand_seq == parent.get() as i64 {
                true
            } else {
                depth_ancestors.get(&(cand_depth as u32)).copied().flatten() == Some(cand_seq)
            };
            if is_ancestor {
                if !prev_through.is_some_and(|prev| prev < through.get() as i64) {
                    return Err(mismatch());
                }
                return Ok(());
            }
        }
        if page_len < 64 || last_seq <= 1 {
            return Ok(());
        }
        cursor_max = last_seq - 1;
        fast_exhausted = true;
    }
    if fast_exhausted {
        type CompactionWalkRow = (String, i64, Option<i64>, Option<i64>, i64);
        let terminal: Option<CompactionWalkRow> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(
                "WITH RECURSIVE walk(entry_seq, parent_seq, kind, checkpoint_stale, compacts_through, hops) AS (
                     SELECT entry_seq, parent_seq, kind, checkpoint_stale, compacts_through, 0
                     FROM chat_entries
                     WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3
                     UNION ALL
                     SELECT e.entry_seq, e.parent_seq, e.kind, e.checkpoint_stale, e.compacts_through, w.hops + 1
                     FROM walk w
                     JOIN chat_entries e
                       ON e.space_id = ?1 AND e.thread_id = ?2 AND e.entry_seq = w.parent_seq
                     WHERE w.parent_seq IS NOT NULL
                       AND NOT (w.kind = 'compaction' AND w.checkpoint_stale = 0)
                       AND w.hops < ?4
                 )
                 SELECT kind, checkpoint_stale, compacts_through, parent_seq, hops FROM walk
                 WHERE (kind = 'compaction' AND checkpoint_stale = 0) OR hops = ?4
                 ORDER BY hops ASC
                 LIMIT 1",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(parent.get() as i64)
            .bind(max_walk_hops)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_prev_compaction_walk", err.to_string()))?,
            BackendConn::Postgres(conn) => sqlx::query_as(
                "WITH RECURSIVE walk(entry_seq, parent_seq, kind, checkpoint_stale, compacts_through, hops) AS (
                     SELECT entry_seq, parent_seq, kind, checkpoint_stale, compacts_through, 0::BIGINT
                     FROM chat_entries
                     WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3
                     UNION ALL
                     SELECT e.entry_seq, e.parent_seq, e.kind, e.checkpoint_stale, e.compacts_through, w.hops + 1
                     FROM walk w
                     JOIN chat_entries e
                       ON e.space_id = $1 AND e.thread_id = $2 AND e.entry_seq = w.parent_seq
                     WHERE w.parent_seq IS NOT NULL
                       AND NOT (w.kind = 'compaction' AND w.checkpoint_stale = 0)
                       AND w.hops < $4
                 )
                 SELECT kind, checkpoint_stale::BIGINT, compacts_through, parent_seq, hops FROM walk
                 WHERE (kind = 'compaction' AND checkpoint_stale = 0) OR hops = $4
                 ORDER BY hops ASC
                 LIMIT 1",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(parent.get() as i64)
            .bind(max_walk_hops)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_prev_compaction_walk", err))?,
        };
        if let Some((kind, stale, prev, parent_seq, hops)) = terminal {
            if kind == "compaction" && stale == 0 {
                if !prev.is_some_and(|p| p < through.get() as i64) {
                    return Err(mismatch());
                }
            } else if hops >= max_walk_hops && parent_seq.is_some() {
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
        }
    }
    Ok(())
}

async fn load_anchor_egress_json_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    anchor_seq: ThreadEntrySeq,
) -> Result<(String, u32), PortError> {
    type AnchorJsonRow = (Option<String>, Option<i64>, i64);
    let anchor_row: Option<AnchorJsonRow> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT branch_egress_json, egress_anchor_seq, branch_depth FROM chat_entries
             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(anchor_seq.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_egress_anchor", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT branch_egress_json, egress_anchor_seq, branch_depth::BIGINT FROM chat_entries
             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(anchor_seq.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_egress_anchor", err))?,
    };
    let Some((Some(raw), self_anchor, depth_raw)) = anchor_row else {
        return Err(internal_not_committed(
            "corrupt_egress_anchor",
            format!(
                "inherited branch egress anchor {} missing or null",
                anchor_seq.get()
            ),
        ));
    };
    if self_anchor != Some(anchor_seq.get() as i64) {
        return Err(internal_not_committed(
            "corrupt_egress_anchor",
            format!(
                "inherited branch egress anchor {} does not self-reference ({self_anchor:?})",
                anchor_seq.get()
            ),
        ));
    }
    let depth = u32::try_from(depth_raw)
        .map_err(|_| internal_not_committed("corrupt_branch_depth", "invalid branch_depth"))?;
    Ok((raw, depth))
}

#[allow(clippy::too_many_arguments)]
async fn compute_entry_egress_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space_id: &SpaceId,
    chat_space_seq: SpaceSeq,
    thread_id: &ChatThreadId,
    entry_seq: ThreadEntrySeq,
    inherited_anchor: Option<ThreadEntrySeq>,
    delta: Option<&notarium_core::ports::BranchEgressScope>,
    boundary: &crate::runtime::taint::BoundaryTaint,
) -> Result<
    (
        Option<String>,
        Option<ThreadEntrySeq>,
        notarium_core::auth::PendingTaint,
    ),
    PortError,
> {
    let Some(delta) = delta.filter(|d| !d.is_empty()) else {
        if let Some(anchor_seq) = inherited_anchor {
            let (raw, _) = load_anchor_egress_json_tx(tx, space_id, thread_id, anchor_seq).await?;
            let _ = content::decode_egress_scope(space_id, &raw)?;
        }
        return Ok((
            None,
            inherited_anchor,
            notarium_core::auth::PendingTaint::CLEAN,
        ));
    };
    let mut merged = if let Some(anchor_seq) = inherited_anchor {
        let (raw, _) = load_anchor_egress_json_tx(tx, space_id, thread_id, anchor_seq).await?;
        content::decode_egress_scope(space_id, &raw)?
    } else {
        notarium_core::ports::BranchEgressScope::default()
    };

    if inherited_anchor.is_some() && merged.contains_all(delta) {
        let (covered_notes, covered_folders) = merged.witnesses_covered_by_buckets(delta);
        let mut collapse_taint = notarium_core::auth::PendingTaint::CLEAN;
        if !covered_notes.is_empty() || !covered_folders.is_empty() {
            let verified = crate::catalog::egress::verify_witnesses_for_collapse_tx(
                tx,
                auth,
                space_id,
                chat_space_seq,
                &covered_notes,
                &covered_folders,
                boundary,
            )
            .await?;
            merged.check_bucket_incarnations(&verified.watermarks)?;
            collapse_taint.merge(verified.taint);
            if merged.absorb_note_bucket_services(&verified.note_bucket_services) {
                let encoded = content::encode_egress_scope(&merged)?;
                return Ok((Some(encoded), Some(entry_seq), collapse_taint));
            }
        }
        return Ok((None, inherited_anchor, collapse_taint));
    }

    merged.merge_from(delta);
    content::check_egress_spaces(space_id, &merged)?;
    let preserve_exact_skills = matches!(auth.kind(), PrincipalKind::Keeper(_));
    let (collapse_notes, collapse_folders) = merged.plan_bucket_collapse(preserve_exact_skills);
    let mut collapse_taint = notarium_core::auth::PendingTaint::CLEAN;
    if !collapse_notes.is_empty() || !collapse_folders.is_empty() {
        let verified = crate::catalog::egress::verify_witnesses_for_collapse_tx(
            tx,
            auth,
            space_id,
            chat_space_seq,
            &collapse_notes,
            &collapse_folders,
            boundary,
        )
        .await?;
        merged.collapse_oversized_buckets_with_watermarks(
            &verified.watermarks,
            &verified.note_bucket_services,
            preserve_exact_skills,
        )?;
        collapse_taint.merge(verified.taint);
    }
    let encoded = content::encode_egress_scope(&merged)?;
    Ok((Some(encoded), Some(entry_seq), collapse_taint))
}

async fn append_chat_tx(
    store: &CanonicalStore,
    tx: &mut BackendConn<'_>,
    item_ctx: &mut ItemExecCtx,
    write: AppendChatWrite,
) -> Result<ItemCommitArtifacts, PortError> {
    let AppendChatWrite {
        auth,
        preconditions,
        input,
        format,
        proposal,
        staged,
        receipt_kind,
        boundary,
    } = write;
    let scope = item_ctx.scope.clone();
    let active_epoch = item_ctx.active_epoch;
    let live_space = load_space_record(tx, &scope.space_id).await?;
    authorize_chat_write_on_space(&auth, &live_space.space)?;

    let th = load_thread_head_tx(tx, &scope.space_id, &input.thread).await?;
    let thread_taint = admit_thread(&auth, &live_space.space, &th, ThreadAccessMode::Mutate)?;
    boundary.stage_bits(thread_taint.bits());
    if th.kind == ChatThreadKind::KeeperLog && !matches!(auth.kind(), PrincipalKind::Keeper(_)) {
        thread_taint.discard();
        return Err(DomainError::SpaceReadOnly.into());
    }
    if let PrincipalKind::AgentRun(run) = auth.kind()
        && let Err(err) = queue::authorize_run_claim(store, &live_space, &th, run)
    {
        thread_taint.discard();
        return Err(err);
    }
    // Non-run callers are already restricted to interactive `DirectHuman`
    // `ChatEntryKind::Human` messages in `append_chat_impl`. Allowing a
    // concurrent human message on `head_leaf_seq` intentionally advances the
    // leaf so an in-flight `AgentRun` fails CAS cleanly rather than replying
    // to stale context, while branching off an older `parent` stays rejected.
    if th.active_run_id.is_some() && input.parent != th.head_leaf_seq {
        thread_taint.discard();
        return Err(DomainError::RevisionConflict {
            current: th.head_rev_id,
            lineage: None,
        }
        .into());
    }
    if proposal.is_some()
        && (th.kind != ChatThreadKind::Personal
            || live_space.space.kind != SpaceKind::Personal
            || !matches!(auth.kind(), PrincipalKind::AgentRun(_)))
    {
        thread_taint.discard();
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    // Check `preconditions.revision` BEFORE touching any foreign Space's
    // `referenced_notes` so a stale expected revision cannot act as a
    // zero-taint foreign note existence oracle.
    if let Some(expected_rev) = &preconditions.revision
        && *expected_rev != th.head_rev_id
    {
        thread_taint.discard();
        return Err(DomainError::RevisionConflict {
            current: th.head_rev_id,
            lineage: None,
        }
        .into());
    }
    let skip = match compute_skip_pointers_for_parent_tx(
        tx,
        &scope.space_id,
        &input.thread,
        th.kind,
        input.parent,
    )
    .await
    {
        Ok(skip) => skip,
        Err(err) => {
            thread_taint.discard();
            return Err(err);
        }
    };

    // Validate local thread compaction and proposal ancestry BEFORE touching
    // any foreign Space's `referenced_notes` or egress collapse so local
    // rejections cannot act as zero-taint foreign-note existence oracles.
    let run_opt = extract_agent_run_from_auth(&auth);
    if let Some(through) = input.compacts_through {
        if input.parent == ThreadEntrySeq::ZERO {
            thread_taint.discard();
            return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
        }
        if let Err(err) = validate_compaction_cut_tx(
            tx,
            &scope.space_id,
            &input.thread,
            &th,
            &preconditions,
            input.parent,
            skip.depth.saturating_sub(1),
            through,
            run_opt.as_ref(),
        )
        .await
        {
            thread_taint.discard();
            return Err(err);
        }
    }
    let proposal_model_seq = if proposal.is_some() {
        match content::find_proposal_model_entry_tx(
            tx,
            &scope.space_id,
            &input.thread,
            skip.parent_opt,
            auth.principal(),
            run_opt.as_ref(),
        )
        .await
        {
            Ok(seq) => Some(seq),
            Err(err) => {
                thread_taint.discard();
                return Err(err);
            }
        }
    } else {
        None
    };

    let shared_or_group =
        th.kind == ChatThreadKind::SpaceGroup || live_space.space.kind == SpaceKind::Shared;
    let mut ref_taint = notarium_core::auth::TaintScope::new(&auth);
    ref_taint.stage(thread_taint);
    let mut effective_tainted =
        th.taint_mask() != 0 || auth.taint().is_tainted() || input.tainted || skip.parent_tainted;
    if let Some(delta) = &input.egress_delta {
        let delta_taint = content::authorize_recorded_egress_delta(&scope.space_id, &auth, delta)?;
        if delta_taint.will_taint() {
            effective_tainted = true;
        }
        ref_taint.stage(delta_taint);
    }
    if effective_tainted && shared_or_group {
        ref_taint.into_pending().discard();
        return Err(DomainError::CrossSpaceTainted.into());
    }
    let mut folder_cache = FolderAncestryCache::default();
    let mut owner_notes = Vec::new();
    let mut refs_by_space: BTreeMap<SpaceId, Vec<NoteId>> = BTreeMap::new();
    for nref in &input.referenced_notes {
        refs_by_space
            .entry(nref.space_id.clone())
            .or_default()
            .push(nref.note_id.clone());
    }
    struct LoadedRefSpace {
        space: Space,
        fenced: BTreeSet<NoteId>,
        heads: BTreeMap<NoteId, crate::domain::common::BatchNoteHead>,
    }
    let mut loaded_ref_spaces: BTreeMap<SpaceId, LoadedRefSpace> = BTreeMap::new();

    for nref in &input.referenced_notes {
        if !loaded_ref_spaces.contains_key(&nref.space_id) {
            let target_space_obj = if nref.space_id == scope.space_id {
                live_space.space.clone()
            } else {
                if auth
                    .spaces()
                    .get(&nref.space_id)
                    .is_none_or(|g| g.read_classes.is_empty())
                {
                    ref_taint.into_pending().discard();
                    return Err(DomainError::ResourceNotFound.into());
                }
                if shared_or_group && !auth.is_instance_space(&nref.space_id) {
                    // Reject non-Instance foreign references on Shared/SpaceGroup
                    // threads purely from auth claims before touching foreign DB rows
                    // so live Active vs Archived Space lifecycle cannot be probed.
                    ref_taint.into_pending().discard();
                    return Err(DomainError::CrossSpaceTainted.into());
                }
                let target_space = crate::runtime::load_space_record(tx, &nref.space_id).await?;
                if target_space.space.lifecycle != SpaceLifecycle::Active {
                    ref_taint.into_pending().discard();
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut ref_boundary = auth.check_space_boundary(&target_space.space)?;
                boundary.stage_bits(ref_boundary.bits());
                if shared_or_group && target_space.space.kind != SpaceKind::Instance {
                    // Defense in depth: if DB kind disagrees with auth's instance_space
                    // claim, reject after staging boundary taint so pinned callers cannot
                    // probe foreign Space state without taint.
                    ref_taint.into_pending().discard();
                    return Err(DomainError::CrossSpaceTainted.into());
                }
                if target_space.space.kind != SpaceKind::Instance {
                    ref_boundary.merge(notarium_core::auth::PendingTaint::external());
                    effective_tainted = true;
                }
                boundary.stage_bits(ref_boundary.bits());
                ref_taint.stage(ref_boundary);
                target_space.space
            };
            let mut note_ids = refs_by_space
                .get(&nref.space_id)
                .cloned()
                .unwrap_or_default();
            note_ids.sort();
            note_ids.dedup();
            let fenced = crate::domain::common::load_purge_fenced_notes_batch_tx(
                tx,
                &nref.space_id,
                &note_ids,
            )
            .await?;
            let heads =
                crate::domain::common::load_note_heads_batch_tx(tx, &nref.space_id, &note_ids)
                    .await?;
            let seeds: Vec<FolderId> = heads.values().map(|h| h.parent_folder_id.clone()).collect();
            folder_cache
                .preload_batch_tx(tx, &nref.space_id, &seeds)
                .await?;
            loaded_ref_spaces.insert(
                nref.space_id.clone(),
                LoadedRefSpace {
                    space: target_space_obj,
                    fenced,
                    heads,
                },
            );
        }
        let loaded = loaded_ref_spaces
            .get(&nref.space_id)
            .expect("space preloaded above");
        if loaded.fenced.contains(&nref.note_id) {
            ref_taint.into_pending().discard();
            return Err(DomainError::ResourceNotFound.into());
        }
        let Some(nhead) = loaded.heads.get(&nref.note_id) else {
            ref_taint.into_pending().discard();
            return Err(DomainError::ResourceNotFound.into());
        };
        if nhead.lifecycle == Lifecycle::Purged {
            ref_taint.into_pending().discard();
            return Err(DomainError::ResourceNotFound.into());
        }
        let (facts, _) = folder_cache
            .build_resource_facts_tx(
                tx,
                &loaded.space,
                &nhead.parent_folder_id,
                nhead.doc_class,
                nhead.memory_slot.as_ref(),
                Some(nhead.note_id.clone()),
                false,
            )
            .await?;
        ref_taint.stage(auth.check_read(&facts)?);
        if nref.space_id == scope.space_id {
            owner_notes.push(nref.note_id.clone());
        }
    }
    let pending_ref_taint = ref_taint.into_pending();
    let pending_ref_bits = pending_ref_taint.bits();
    pending_ref_taint.discard();
    if pending_ref_bits != 0 || auth.taint().is_tainted() {
        effective_tainted = true;
    }

    if effective_tainted && shared_or_group {
        return Err(DomainError::CrossSpaceTainted.into());
    }

    let entry_seq = th.next_entry_seq;
    let next_entry_seq = entry_seq.checked_next()?;
    let (preview_seq, _) = item_ctx.preview_seq_range(1)?;
    let inherited_anchor = if th.kind == ChatThreadKind::KeeperLog
        && skip.parent_run_id.as_deref() != run_opt.as_ref().map(AgentRunId::as_str)
    {
        None
    } else {
        skip.parent_egress_anchor
    };
    let (branch_egress_json, egress_anchor_seq, collapse_taint) = compute_entry_egress_tx(
        tx,
        &auth,
        &scope.space_id,
        preview_seq,
        &input.thread,
        entry_seq,
        inherited_anchor,
        input.egress_delta.as_ref(),
        &boundary,
    )
    .await?;
    let collapse_bits = collapse_taint.bits();
    boundary.stage(collapse_taint);

    // Single authoritative snapshot of ambient caller taint after all read-`.await`
    // steps and strictly before allocating sequence numbers or mutating rows/blobs.
    let caller_taint_bits = auth.taint().bits();
    let mut new_taint_bits: u32 =
        th.taint_mask() | caller_taint_bits | pending_ref_bits | collapse_bits;
    if input.tainted || (skip.parent_tainted && new_taint_bits == 0) {
        new_taint_bits |= notarium_core::auth::TAINT_EXTERNAL_SPACE;
    }
    if new_taint_bits != 0 && shared_or_group {
        return Err(DomainError::CrossSpaceTainted.into());
    }
    if proposal.is_some() && new_taint_bits == 0 {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    let seq = item_ctx.alloc_next_seq()?;
    debug_assert_eq!(seq, preview_seq);
    let entry_rev = new_revision_id()?;
    let new_thread_rev = new_revision_id()?;
    let now_ts = now_utc_timestamp()?;
    let (sec, nsec) = encode_timestamp_parts(now_ts);
    let seq_i64 = seq.get() as i64;

    let ChatInputBody::Text(s) = &input.body;
    let (inline_text, payload_digest, body_out) = match staged {
        Some(ticket) => {
            let digest = ticket.digest;
            item_ctx.record_staged_ticket(ticket.clone());
            activate_and_bind_blob_ref_tx(
                tx,
                &scope,
                active_epoch,
                &BlobReferenceClaim {
                    ticket,
                    owner_kind: BlobOwnerKind::ChatEntry,
                    owner_id: format!("{}:{}", input.thread.as_str(), entry_seq.get()),
                    owner_rev_id: entry_rev.as_str().to_owned(),
                    resource_key: "body".to_owned(),
                },
                seq,
            )
            .await?;
            (None, Some(digest), ChatBody::Blob(digest))
        }
        None => (Some(s.clone()), None, ChatBody::Inline(s.clone())),
    };

    let (kind_str, tool_call_opt) = entry_kind_to_db(&input.kind);
    let refs_json = serde_json::to_string(&input.referenced_notes)
        .map_err(|err| internal_not_committed("encode_chat_refs", err.to_string()))?;

    let delivery_taint = notarium_core::auth::PendingTaint::from_bits(new_taint_bits);
    item_ctx.record_delivery_taint(auth.clone(), delivery_taint);

    insert_chat_entry_row_tx(
        tx,
        &scope.space_id,
        &input.thread,
        entry_seq,
        skip.parent_opt,
        &entry_rev,
        kind_str,
        tool_call_opt,
        auth.principal(),
        run_opt.as_ref(),
        inline_text.as_deref(),
        payload_digest,
        &refs_json,
        format,
        input.compacts_through,
        branch_egress_json.as_deref(),
        egress_anchor_seq,
        new_taint_bits != 0,
        skip.depth,
        skip.anc_16,
        skip.anc_256,
        seq,
    )
    .await?;

    if let (Some(proposal), Some(model_entry_seq), Some(call_id)) =
        (proposal.as_ref(), proposal_model_seq, tool_call_opt)
    {
        content::insert_chat_proposal_tx(
            tx,
            &scope.space_id,
            &input.thread,
            entry_seq,
            model_entry_seq,
            call_id,
            proposal,
            seq,
        )
        .await?;
    }

    let thread_tainted = new_taint_bits != 0;
    let taint_mask: i64 = i64::from(new_taint_bits);

    update_thread_after_append_tx(
        tx,
        &scope.space_id,
        &input.thread,
        entry_seq,
        &new_thread_rev,
        next_entry_seq,
        taint_mask,
        seq_i64,
        sec,
        nsec,
    )
    .await?;

    let meta =
        RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(ThreadRevisionMetadata {
            thread_id: th.thread_id.clone(),
            kind: th.kind,
            owner_id: th.owner.clone(),
            project_folder_id: th.project_folder.clone(),
            title: th.title.clone(),
            head_leaf_seq: entry_seq,
            taint_mask: new_taint_bits,
        }))
        .encode()?;

    insert_revision_row(
        tx,
        &scope,
        &new_thread_rev,
        "thread",
        th.thread_id.as_str(),
        seq,
        seq,
        Some(&th.head_rev_id),
        None,
        None,
        &meta,
        auth.principal(),
        run_opt.as_ref(),
        now_ts,
    )
    .await?;

    // Chat entries are not rollbackable corpus mutations; do not record a
    // synthetic `agent_run_heads` row for chat-only appends so zero-edit
    // private/Keeper runs remain invisible to foreign rollback probes.

    let entry_val = ChatEntry {
        thread: input.thread.clone(),
        seq: entry_seq,
        parent: skip.parent_opt,
        is_chain_node: true,
        depth: skip.depth,
        ancestors: build_ancestors_vec(skip.anc_16, skip.anc_256),
        author: auth.principal().clone(),
        run: run_opt,
        kind: input.kind,
        body: body_out,
        tainted: thread_tainted,
        compacts_through: input.compacts_through,
        referenced_notes: input.referenced_notes,
        thread_revision: Some(new_thread_rev.clone()),
    };
    let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
    let stored_full = StoredCommittedChatEntryV1 {
        value: (&entry_val).into(),
        receipt,
    };
    let stored_sanitized = stored_full.sanitized_for_redaction();
    let encode = |entry| match receipt_kind {
        UserInputReceipt::Standalone => CanonicalStore::encode_command_outcome(&entry),
        UserInputReceipt::Submission => {
            CanonicalStore::encode_command_outcome(&StoredUserChatSubmissionV1::Appended(entry))
        }
    };
    let full_bytes = encode(stored_full)?;
    let sanitized_bytes = encode(stored_sanitized)?;

    let cmd_id = new_prefixed_hex_id("cmd_")?;
    let payload_id = format!("eff:{cmd_id}");
    let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
    let cp = build_effect_payload_draft(
        payload_id,
        scope.clone(),
        range,
        "append_chat",
        EffectBodyV1::AwaitProjection {
            reason: StoredAwaitReasonV1::UnknownEffect,
        },
        owner_notes.clone(),
    )?;

    Ok(ItemCommitArtifacts {
        command_id: cmd_id,
        command_kind: "append_chat".to_owned(),
        events: vec![BatchEventDraft {
            space_seq: seq,
            entity_type: "thread".to_owned(),
            entity_id: input.thread.as_str().to_owned(),
            op_kind: "edit".to_owned(),
            rev_id: new_thread_rev,
            lifecycle: Lifecycle::Active,
            doc_class: None,
        }],
        change_payload: Some(cp),
        receipt_detail_blob: Some(full_bytes.clone()),
        receipt_sanitized_blob: sanitized_bytes,
        receipt_owner_note_ids: owner_notes,
        response_bytes: full_bytes,
    })
}

#[allow(clippy::too_many_arguments)]
async fn insert_chat_entry_row_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    entry_seq: ThreadEntrySeq,
    parent_opt: Option<ThreadEntrySeq>,
    entry_rev: &RevisionId,
    kind_str: &str,
    tool_call_opt: Option<&str>,
    author: &PrincipalId,
    run_opt: Option<&AgentRunId>,
    inline_text: Option<&str>,
    payload_digest: Option<ContentDigest>,
    refs_json: &str,
    format: content::BodyFormat,
    compacts_through: Option<ThreadEntrySeq>,
    branch_egress_json: Option<&str>,
    egress_anchor_seq: Option<ThreadEntrySeq>,
    tainted: bool,
    depth: u32,
    anc_16: Option<ThreadEntrySeq>,
    anc_256: Option<ThreadEntrySeq>,
    created_space_seq: SpaceSeq,
) -> Result<(), PortError> {
    let e_i64 = entry_seq.get() as i64;
    let p_i64 = parent_opt.map(|p| p.get() as i64);
    let a16_i64 = anc_16.map(|a| a.get() as i64);
    let a256_i64 = anc_256.map(|a| a.get() as i64);
    let ct_i64 = compacts_through.map(|c| c.get() as i64);
    let ea_i64 = egress_anchor_seq.map(|a| a.get() as i64);
    let d_bytes = payload_digest.as_ref().map(|d| d.as_bytes().as_slice());
    let taint_i32 = i32::from(u8::from(tainted));
    let cseq_i64 = created_space_seq.get() as i64;

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO chat_entries (
                    space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                    tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                    referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                    anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq, checkpoint_stale,
                    human_origin, body_format, compacts_through, branch_egress_json, egress_anchor_seq
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, NULL, 0, ?, ?, ?, ?, ?)",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(e_i64)
            .bind(p_i64)
            .bind(entry_rev.as_str())
            .bind(kind_str)
            .bind(tool_call_opt)
            .bind(author.as_str())
            .bind(run_opt.map(AgentRunId::as_str))
            .bind(inline_text)
            .bind(d_bytes)
            .bind(refs_json)
            .bind(taint_i32)
            .bind(i64::from(depth))
            .bind(a16_i64)
            .bind(a256_i64)
            .bind(cseq_i64)
            .bind(i32::from(kind_str == "human"))
            .bind(format.db())
            .bind(ct_i64)
            .bind(branch_egress_json)
            .bind(ea_i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_chat_entry", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO chat_entries (
                    space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                    tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                    referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                    anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq, checkpoint_stale,
                    human_origin, body_format, compacts_through, branch_egress_json, egress_anchor_seq
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 1, $14, $15, $16, $17, NULL, 0, $18, $19, $20, $21, $22)",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(e_i64)
            .bind(p_i64)
            .bind(entry_rev.as_str())
            .bind(kind_str)
            .bind(tool_call_opt)
            .bind(author.as_str())
            .bind(run_opt.map(AgentRunId::as_str))
            .bind(inline_text)
            .bind(d_bytes)
            .bind(refs_json)
            .bind(i16::try_from(taint_i32).unwrap_or(0))
            .bind(i32::try_from(depth).map_err(|_| {
                DomainError::validation(ValidationReason::SequenceOverflow)
            })?)
            .bind(a16_i64)
            .bind(a256_i64)
            .bind(cseq_i64)
            .bind(i32::from(kind_str == "human"))
            .bind(format.db())
            .bind(ct_i64)
            .bind(branch_egress_json)
            .bind(ea_i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_chat_entry", err.to_string()))?;
        }
    }
    crate::projection_chat::write_chat_note_refs_json_tx(
        tx,
        space_id.as_str(),
        thread_id.as_str(),
        e_i64,
        cseq_i64,
        refs_json,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn update_thread_after_append_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    head_leaf_seq: ThreadEntrySeq,
    new_rev: &RevisionId,
    next_entry_seq: ThreadEntrySeq,
    taint_mask: i64,
    seq_i64: i64,
    sec: i64,
    nsec: i32,
) -> Result<(), PortError> {
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE chat_threads
                 SET head_leaf_seq = ?, head_rev_id = ?, next_entry_seq = ?,
                     ext_space_tainted_mask = ext_space_tainted_mask | ?, updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?
                 WHERE space_id = ? AND thread_id = ?",
            )
            .bind(head_leaf_seq.get() as i64)
            .bind(new_rev.as_str())
            .bind(next_entry_seq.get() as i64)
            .bind(taint_mask)
            .bind(seq_i64)
            .bind(sec)
            .bind(nsec)
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_upd_thread_append", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE chat_threads
                 SET head_leaf_seq = $1, head_rev_id = $2, next_entry_seq = $3,
                     ext_space_tainted_mask = ext_space_tainted_mask | $4, updated_seq = $5, updated_at_sec = $6, updated_at_nsec = $7
                 WHERE space_id = $8 AND thread_id = $9",
            )
            .bind(head_leaf_seq.get() as i64)
            .bind(new_rev.as_str())
            .bind(next_entry_seq.get() as i64)
            .bind(taint_mask)
            .bind(seq_i64)
            .bind(sec)
            .bind(nsec)
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_upd_thread_append", err.to_string()))?;
        }
    }
    Ok(())
}

async fn queue_admission_count_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    id: &PendingInputId,
) -> Result<i64, PortError> {
    const COUNTS: &str = "SELECT
        (SELECT COUNT(*) FROM chat_pending_inputs WHERE space_id=$1 AND thread_id=$2 AND input_id=$3),
        (SELECT COUNT(*) FROM chat_pending_inputs WHERE space_id=$1 AND thread_id=$2 AND status='pending')";
    let (duplicates, pending): (i64, i64) = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_as(COUNTS)
                .bind(space.as_str())
                .bind(thread.as_str())
                .bind(id.as_str())
                .fetch_one(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as(COUNTS)
                .bind(space.as_str())
                .bind(thread.as_str())
                .bind(id.as_str())
                .fetch_one(&mut **conn)
                .await
        }
    }
    .map_err(|err| crate::runtime::pg_read_error("queue_admission_counts", err))?;
    if duplicates != 0 {
        return Err(DomainError::validation(ValidationReason::DuplicateKey).into());
    }
    Ok(pending)
}

async fn enqueue_chat_tx(
    tx: &mut BackendConn<'_>,
    item_ctx: &mut ItemExecCtx,
    input: PendingChatInput,
    head: &ThreadHeadRow,
    taint_bits: u32,
    staged: Option<StagedBlobTicket>,
) -> Result<ItemCommitArtifacts, PortError> {
    let scope = item_ctx.scope.clone();
    let next_ordinal: i64 = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM chat_pending_inputs
             WHERE space_id = ? AND thread_id = ?",
        )
        .bind(scope.space_id.as_str())
        .bind(input.thread.as_str())
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_next_ordinal", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT (COALESCE(MAX(ordinal), 0) + 1)::BIGINT FROM chat_pending_inputs
             WHERE space_id = $1 AND thread_id = $2",
        )
        .bind(scope.space_id.as_str())
        .bind(input.thread.as_str())
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_next_ordinal", err.to_string()))?,
    };

    let seq = item_ctx.alloc_next_seq()?;
    let ev_rev = new_revision_id()?;
    let seq_i64 = seq.get() as i64;

    let (inline_opt, payload_opt) = match staged {
        None => (Some(input.body.as_str()), None),
        Some(ticket) => {
            let digest = ticket.digest;
            item_ctx.record_staged_ticket(ticket.clone());
            let owner_id = format!("{}:{}", input.thread.as_str(), input.id.as_str());
            activate_and_bind_blob_ref_tx(
                tx,
                &item_ctx.scope,
                item_ctx.active_epoch,
                &BlobReferenceClaim {
                    ticket,
                    owner_kind: BlobOwnerKind::ChatPendingInput,
                    owner_id,
                    owner_rev_id: ev_rev.as_str().to_owned(),
                    resource_key: "body".to_owned(),
                },
                seq,
            )
            .await?;
            (None, Some(digest))
        }
    };

    let d_bytes = payload_opt.as_ref().map(|d| d.as_bytes().as_slice());
    let mentions_i32 = i32::from(u8::from(input.mentions_agent));

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO chat_pending_inputs (
                    space_id, thread_id, input_id, ordinal, author_id,
                    inline_text, payload_blake3, queued_base_leaf_seq,
                    in_flight_run_id, mentions_agent, status, enqueued_seq, consumed_entry_seq
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, NULL)",
            )
            .bind(scope.space_id.as_str())
            .bind(input.thread.as_str())
            .bind(input.id.as_str())
            .bind(next_ordinal)
            .bind(input.sender.as_str())
            .bind(inline_opt)
            .bind(d_bytes)
            .bind(input.queued_base_leaf.get() as i64)
            .bind(input.in_flight_run.as_str())
            .bind(mentions_i32)
            .bind(seq_i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_ins_pending", err.to_string()))?;
            let current_mask = head.taint_mask();
            let new_mask = current_mask | taint_bits;
            if new_mask != current_mask {
                let mask_i64 = i64::from(new_mask);
                sqlx::query(
                    "UPDATE chat_threads SET ext_space_tainted_mask = ext_space_tainted_mask | ?
                     WHERE space_id = ? AND thread_id = ?",
                )
                .bind(mask_i64)
                .bind(scope.space_id.as_str())
                .bind(input.thread.as_str())
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_taint_thread_pending", err.to_string())
                })?;
            }
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO chat_pending_inputs (
                    space_id, thread_id, input_id, ordinal, author_id,
                    inline_text, payload_blake3, queued_base_leaf_seq,
                    in_flight_run_id, mentions_agent, status, enqueued_seq, consumed_entry_seq
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'pending', $11, NULL)",
            )
            .bind(scope.space_id.as_str())
            .bind(input.thread.as_str())
            .bind(input.id.as_str())
            .bind(next_ordinal)
            .bind(input.sender.as_str())
            .bind(inline_opt)
            .bind(d_bytes)
            .bind(input.queued_base_leaf.get() as i64)
            .bind(input.in_flight_run.as_str())
            .bind(i16::try_from(mentions_i32).unwrap_or(0))
            .bind(seq_i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_ins_pending", err.to_string()))?;
            let current_mask = head.taint_mask();
            let new_mask = current_mask | taint_bits;
            if new_mask != current_mask {
                let mask_i64 = i64::from(new_mask);
                sqlx::query(
                    "UPDATE chat_threads SET ext_space_tainted_mask = ext_space_tainted_mask | $1
                     WHERE space_id = $2 AND thread_id = $3",
                )
                .bind(mask_i64)
                .bind(scope.space_id.as_str())
                .bind(input.thread.as_str())
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_taint_thread_pending", err.to_string())
                })?;
            }
        }
    }

    let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
    let resp_bytes = CanonicalStore::encode_command_outcome(&StoredUserChatSubmissionV1::Queued(
        StoredQueuedChatMetadataV1 {
            receipt,
            thread: input.thread.clone(),
            id: input.id,
            sender: input.sender,
            queued_base_leaf: input.queued_base_leaf,
            in_flight_run: input.in_flight_run,
            mentions_agent: input.mentions_agent,
        },
    ))?;
    let cmd_id = new_prefixed_hex_id("cmd_")?;
    let payload_id = format!("eff:{cmd_id}");
    let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
    let cp = build_effect_payload_draft(
        payload_id,
        scope.clone(),
        range,
        "queue_chat_input",
        EffectBodyV1::AwaitProjection {
            reason: StoredAwaitReasonV1::UnknownEffect,
        },
        Vec::new(),
    )?;

    Ok(ItemCommitArtifacts {
        command_id: cmd_id,
        command_kind: "queue_chat_input".to_owned(),
        events: vec![BatchEventDraft {
            space_seq: seq,
            entity_type: "thread".to_owned(),
            entity_id: input.thread.as_str().to_owned(),
            op_kind: "edit".to_owned(),
            rev_id: ev_rev,
            lifecycle: Lifecycle::Active,
            doc_class: None,
        }],
        change_payload: Some(cp),
        receipt_detail_blob: None,
        receipt_sanitized_blob: resp_bytes.clone(),
        receipt_owner_note_ids: Vec::new(),
        response_bytes: resp_bytes,
    })
}

async fn consume_chat_input_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<ConsumePending>,
) -> Result<Committed<ConsumedPending>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "consume_chat_input");
    validate_mutation_identity(&ctx, &request.identity)?;
    forbid_keeper_chat_mutation(ctx.auth())?;
    if !ctx.auth().is_interactive_direct_human() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    crate::domain::common::require_revision_only(&request.preconditions)?;
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let mut fp = format!(
        "thread={};input={};run={};leaf={}",
        request.input.thread.as_str(),
        request.input.input.as_str(),
        request.input.expected_run.as_str(),
        request.input.current_leaf.get()
    );
    if request.input.expected_active_run != request.input.expected_run {
        fp.push_str(";active=");
        fp.push_str(request.input.expected_active_run.as_str());
    }
    let boundary = crate::runtime::taint::BoundaryTaint::new();
    let idemp =
        derive_command_identity_spec(&ctx, &request.identity, "consume_chat_input", fp.as_bytes())
            .with_preconditions(&request.preconditions)
            .for_chat(ctx.auth(), &request.input.thread, Vec::new(), &boundary);

    let replayed = match deadline
        .prepare(&ctx.budget, || {
            try_replay_completed_receipt_staged::<StoredCommittedConsumedPendingV1>(
                store,
                &space_rec.scope,
                &idemp,
                Some(&ctx.budget),
            )
        })
        .await
    {
        Ok(replayed) => replayed,
        Err(err) => {
            return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
        }
    };
    if let Some((replayed, replay_taint)) = replayed {
        replay_taint.commit(ctx.auth());
        return Ok(replayed.into_committed_with_replay(true));
    }

    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let auth = ctx.auth().clone();
    let preconditions = request.preconditions;
    let input = request.input;
    let owner_store = store.clone();
    let tx_boundary = boundary.clone();

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                authorize_chat_write_on_space(&auth, &live_space.space)?;

                let th = load_thread_head_tx(tx, &scope.space_id, &input.thread).await?;
                let consume_taint =
                    admit_thread(&auth, &live_space.space, &th, ThreadAccessMode::Mutate)?;
                let consume_taint_bits = consume_taint.bits();
                tx_boundary.stage(consume_taint);
                if th.kind == ChatThreadKind::KeeperLog
                    && !matches!(auth.kind(), PrincipalKind::Keeper(_))
                {
                    return Err(DomainError::SpaceReadOnly.into());
                }
                require_leaf_exists_tx(tx, &scope.space_id, &input.thread, input.current_leaf)
                    .await?;
                queue::authorize_run_claim(
                    &owner_store,
                    &live_space,
                    &th,
                    &input.expected_active_run,
                )?;
                if let Some(expected_rev) = &preconditions.revision
                    && *expected_rev != th.head_rev_id
                {
                    return Err(DomainError::RevisionConflict {
                        current: th.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }

                #[allow(clippy::type_complexity)]
                let pending_row: Option<(
                    String,
                    Option<String>,
                    Option<Vec<u8>>,
                    i64,
                    String,
                    String,
                )> = match tx {
                    BackendConn::Sqlite(conn) => {
                        let r = sqlx::query(
                            "SELECT author_id, inline_text, payload_blake3, queued_base_leaf_seq,
                                    in_flight_run_id, status
                             FROM chat_pending_inputs
                             WHERE space_id = ? AND thread_id = ? AND input_id = ?",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .bind(input.input.as_str())
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_load_pending", err.to_string())
                        })?;
                        r.map(|row| {
                            (
                                row.get("author_id"),
                                row.get("inline_text"),
                                row.get("payload_blake3"),
                                row.get("queued_base_leaf_seq"),
                                row.get("in_flight_run_id"),
                                row.get("status"),
                            )
                        })
                    }
                    BackendConn::Postgres(conn) => {
                        let r = sqlx::query(
                            "SELECT author_id, inline_text, payload_blake3, queued_base_leaf_seq,
                                    in_flight_run_id, status
                             FROM chat_pending_inputs
                             WHERE space_id = $1 AND thread_id = $2 AND input_id = $3",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .bind(input.input.as_str())
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_load_pending", err.to_string())
                        })?;
                        r.map(|row| {
                            (
                                row.get("author_id"),
                                row.get("inline_text"),
                                row.get("payload_blake3"),
                                row.get("queued_base_leaf_seq"),
                                row.get("in_flight_run_id"),
                                row.get("status"),
                            )
                        })
                    }
                };

                let Some((author_raw, inline_opt, blob_opt, queued_raw, run_raw, status)) =
                    pending_row
                else {
                    return Err(DomainError::ResourceNotFound.into());
                };

                if author_raw != auth.principal().as_str() {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if status == "consumed" {
                    let seq = item_ctx.alloc_next_seq()?;
                    let ev_rev = new_revision_id()?;
                    let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                    let stored = StoredCommittedConsumedPendingV1 {
                        value: StoredConsumedPendingV1::AlreadyConsumed,
                        receipt,
                    };
                    let resp_bytes = CanonicalStore::encode_command_outcome(&stored)?;
                    let cmd_id = new_prefixed_hex_id("cmd_")?;
                    item_ctx.record_delivery_taint(
                        auth.clone(),
                        notarium_core::auth::PendingTaint::from_bits(consume_taint_bits),
                    );
                    return Ok(ItemCommitArtifacts {
                        command_id: cmd_id,
                        command_kind: "consume_chat_input".to_owned(),
                        events: vec![BatchEventDraft {
                            space_seq: seq,
                            entity_type: "thread".to_owned(),
                            entity_id: input.thread.as_str().to_owned(),
                            op_kind: "edit".to_owned(),
                            rev_id: ev_rev,
                            lifecycle: Lifecycle::Active,
                            doc_class: None,
                        }],
                        change_payload: None,
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: resp_bytes.clone(),
                        receipt_owner_note_ids: Vec::new(),
                        response_bytes: resp_bytes,
                    });
                }
                if status != "pending" {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                if run_raw != input.expected_run.as_str() {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                if input.current_leaf != th.head_leaf_seq {
                    return Err(DomainError::RevisionConflict {
                        current: th.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                queue::require_oldest_pending(tx, &scope.space_id, &input.thread, &input.input)
                    .await?;

                let queued_leaf =
                    ThreadEntrySeq::new(u64::try_from(queued_raw).map_err(|_| {
                        internal_not_committed(
                            "corrupt_queued_leaf",
                            "negative queued_base_leaf_seq",
                        )
                    })?)?;

                // Verify continuation ancestry: `queued_leaf` must be an ancestor of (or equal to) `current_leaf`.
                let branch_matches = if queued_leaf == ThreadEntrySeq::ZERO {
                    if input.current_leaf == ThreadEntrySeq::ZERO {
                        true
                    } else {
                        load_entry_depth_tx(tx, &scope.space_id, &input.thread, input.current_leaf)
                            .await?
                            .is_some()
                    }
                } else if input.current_leaf == ThreadEntrySeq::ZERO {
                    false
                } else {
                    let Some(cur_depth) =
                        load_entry_depth_tx(tx, &scope.space_id, &input.thread, input.current_leaf)
                            .await?
                    else {
                        return Err(DomainError::ResourceNotFound.into());
                    };
                    let Some(queued_depth) =
                        load_entry_depth_tx(tx, &scope.space_id, &input.thread, queued_leaf)
                            .await?
                    else {
                        return Err(DomainError::ResourceNotFound.into());
                    };
                    if cur_depth < queued_depth {
                        false
                    } else if cur_depth == queued_depth {
                        input.current_leaf == queued_leaf
                    } else {
                        jump_to_ancestor_at_depth_tx(
                            tx,
                            &scope.space_id,
                            &input.thread,
                            input.current_leaf,
                            queued_depth,
                        )
                        .await?
                            == Some(queued_leaf)
                    }
                };

                if !branch_matches {
                    // Leave `chat_pending_inputs` untouched in `status = 'pending'` so caller can decide explicitly!
                    let seq = item_ctx.alloc_next_seq()?;
                    let ev_rev = new_revision_id()?;
                    let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                    let stored = StoredCommittedConsumedPendingV1 {
                        value: StoredConsumedPendingV1::BranchChanged {
                            queued: queued_leaf,
                            current: input.current_leaf,
                        },
                        receipt,
                    };
                    let resp_bytes = CanonicalStore::encode_command_outcome(&stored)?;
                    let cmd_id = new_prefixed_hex_id("cmd_")?;
                    item_ctx.record_delivery_taint(
                        auth.clone(),
                        notarium_core::auth::PendingTaint::from_bits(consume_taint_bits),
                    );
                    return Ok(ItemCommitArtifacts {
                        command_id: cmd_id,
                        command_kind: "consume_chat_input".to_owned(),
                        events: vec![BatchEventDraft {
                            space_seq: seq,
                            entity_type: "thread".to_owned(),
                            entity_id: input.thread.as_str().to_owned(),
                            op_kind: "edit".to_owned(),
                            rev_id: ev_rev,
                            lifecycle: Lifecycle::Active,
                            doc_class: None,
                        }],
                        change_payload: None,
                        receipt_detail_blob: None,
                        receipt_sanitized_blob: resp_bytes.clone(),
                        receipt_owner_note_ids: Vec::new(),
                        response_bytes: resp_bytes,
                    });
                }

                let intervening_human = queue::other_human_on_branch(
                    tx,
                    &scope.space_id,
                    &input.thread,
                    input.current_leaf,
                    queued_leaf,
                    &author_raw,
                )
                .await?;
                let skip = compute_skip_pointers_for_parent_tx(
                    tx,
                    &scope.space_id,
                    &input.thread,
                    th.kind,
                    input.current_leaf,
                )
                .await?;

                let author = PrincipalId::parse(&author_raw).map_err(|_| {
                    internal_not_committed("corrupt_pending_author", "invalid PrincipalId")
                })?;
                let verified_blob_digest = if inline_opt.is_none() {
                    let Some(b) = blob_opt else {
                        return Err(internal_not_committed(
                            "corrupt_pending_body",
                            "pending input missing body",
                        ));
                    };
                    let arr: [u8; 32] = b.try_into().map_err(|_| {
                        internal_not_committed("corrupt_pending_digest", "digest != 32B")
                    })?;
                    let digest = ContentDigest::from_bytes(arr);
                    let meta =
                        crate::blobs::load_active_blob_meta_tx(tx, &scope.space_id, digest).await?;
                    if meta.raw_size > ChatInputBody::MAX_ENTRY_BYTES as u64 {
                        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
                    }
                    Some(digest)
                } else {
                    None
                };

                // Single authoritative snapshot of ambient caller taint after all read-`.await`
                // steps and strictly before allocating sequence numbers or mutating DB state.
                let caller_taint_bits = auth.taint().bits();
                let mut new_taint_bits: u32 =
                    th.taint_mask() | caller_taint_bits | consume_taint_bits;
                if skip.parent_tainted && new_taint_bits == 0 {
                    new_taint_bits |= notarium_core::auth::TAINT_EXTERNAL_SPACE;
                }
                let effective_tainted = new_taint_bits != 0;
                if effective_tainted
                    && (th.kind == ChatThreadKind::SpaceGroup
                        || live_space.space.kind == SpaceKind::Shared)
                {
                    return Err(DomainError::CrossSpaceTainted.into());
                }

                auth.can_view_chat_thread(
                    &live_space.space,
                    &th.thread_id,
                    th.kind,
                    &th.owner,
                    th.project_folder.as_ref(),
                    effective_tainted,
                )?;
                let entry_seq = th.next_entry_seq;
                let next_entry_seq = entry_seq.checked_next()?;
                let seq = item_ctx.alloc_next_seq()?;
                let entry_rev = new_revision_id()?;
                let new_thread_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;

                let (inline_for_entry, digest_opt, body_out) = if let Some(txt) = inline_opt {
                    (Some(txt.clone()), None, ChatBody::Inline(txt))
                } else if let Some(digest) = verified_blob_digest {
                    let entry_owner = format!("{}:{}", input.thread.as_str(), entry_seq.get());
                    bind_existing_active_blob_ref_tx(
                        tx,
                        &scope.space_id,
                        BlobOwnerKind::ChatEntry,
                        &entry_owner,
                        entry_rev.as_str(),
                        "body",
                        digest,
                        seq,
                    )
                    .await?;
                    let pending_owner =
                        format!("{}:{}", input.thread.as_str(), input.input.as_str());
                    let _ = release_owner_blob_refs_tx(
                        tx,
                        &scope.space_id,
                        BlobOwnerKind::ChatPendingInput,
                        &pending_owner,
                    )
                    .await?;
                    (None, Some(digest), ChatBody::Blob(digest))
                } else {
                    return Err(internal_not_committed(
                        "corrupt_pending_body",
                        "pending input missing body",
                    ));
                };

                insert_chat_entry_row_tx(
                    tx,
                    &scope.space_id,
                    &input.thread,
                    entry_seq,
                    skip.parent_opt,
                    &entry_rev,
                    "human",
                    None,
                    &author,
                    Some(&input.expected_active_run),
                    inline_for_entry.as_deref(),
                    digest_opt,
                    "[]",
                    content::BodyFormat::Plain,
                    None,
                    None,
                    skip.parent_egress_anchor,
                    effective_tainted,
                    skip.depth,
                    skip.anc_16,
                    skip.anc_256,
                    seq,
                )
                .await?;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE chat_pending_inputs
                             SET status = 'consumed', inline_text = '', payload_blake3 = NULL, consumed_entry_seq = ?
                             WHERE space_id = ? AND thread_id = ? AND input_id = ?",
                        )
                        .bind(entry_seq.get() as i64)
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .bind(input.input.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_consume_pending", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE chat_pending_inputs
                             SET status = 'consumed', inline_text = '', payload_blake3 = NULL, consumed_entry_seq = $1
                             WHERE space_id = $2 AND thread_id = $3 AND input_id = $4",
                        )
                        .bind(entry_seq.get() as i64)
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .bind(input.input.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_consume_pending", err.to_string())
                        })?;
                    }
                }

                let taint_mask = i64::from(new_taint_bits);
                update_thread_after_append_tx(
                    tx,
                    &scope.space_id,
                    &input.thread,
                    entry_seq,
                    &new_thread_rev,
                    next_entry_seq,
                    taint_mask,
                    seq_i64,
                    sec,
                    nsec,
                )
                .await?;

                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(
                    ThreadRevisionMetadata {
                        thread_id: th.thread_id.clone(),
                        kind: th.kind,
                        owner_id: th.owner.clone(),
                        project_folder_id: th.project_folder.clone(),
                        title: th.title.clone(),
                        head_leaf_seq: entry_seq,
                        taint_mask: new_taint_bits,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope,
                    &new_thread_rev,
                    "thread",
                    th.thread_id.as_str(),
                    seq,
                    seq,
                    Some(&th.head_rev_id),
                    None,
                    None,
                    &meta,
                    auth.principal(),
                    Some(&input.expected_active_run),
                    now_ts,
                )
                .await?;

                let entry_val = ChatEntry {
                    thread: input.thread.clone(),
                    seq: entry_seq,
                    parent: skip.parent_opt,
                    is_chain_node: true,
                    depth: skip.depth,
                    ancestors: build_ancestors_vec(skip.anc_16, skip.anc_256),
                    author,
                    run: Some(input.expected_active_run),
                    kind: ChatEntryKind::Human,
                    body: body_out,
                    tainted: effective_tainted,
                    compacts_through: None,
                    referenced_notes: Vec::new(),
                    thread_revision: Some(new_thread_rev.clone()),
                };
                let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                let stored_full = StoredCommittedConsumedPendingV1 {
                    value: StoredConsumedPendingV1::AppendedWithIntervention {
                        entry: Box::new((&entry_val).into()),
                        intervening_human,
                    },
                    receipt,
                };
                let stored_sanitized = stored_full.sanitized_for_redaction();
                let full_bytes = CanonicalStore::encode_command_outcome(&stored_full)?;
                let sanitized_bytes = CanonicalStore::encode_command_outcome(&stored_sanitized)?;

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope.clone(),
                    range,
                    "consume_chat_input",
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::UnknownEffect,
                    },
                    Vec::new(),
                )?;

                item_ctx.record_delivery_taint(
                    auth.clone(),
                    notarium_core::auth::PendingTaint::from_bits(new_taint_bits),
                );
                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "consume_chat_input".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "thread".to_owned(),
                        entity_id: input.thread.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id: new_thread_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: Some(full_bytes.clone()),
                    receipt_sanitized_blob: sanitized_bytes,
                    receipt_owner_note_ids: Vec::new(),
                    response_bytes: full_bytes,
                })
            })
        }),
    };

    let result: Result<(StoredCommittedConsumedPendingV1, bool), PortError> = deadline
        .submit_with_replay(store, &ctx.budget, intent)
        .await;
    match result {
        Ok((stored, replayed)) => Ok(stored.into_committed_with_replay(replayed)),
        Err(err) => boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err),
    }
}

/// Give a healthy store a short opportunity to reclaim bytes inline. Once the
/// receipt is committed, a slow backend or a competing local guard is GC's concern.
async fn wait_for_redaction_gc(
    budget: &notarium_core::ports::CallBudget,
    started: tokio::time::Instant,
    gc: impl std::future::Future,
) {
    let remaining = budget.remaining.saturating_sub(started.elapsed());
    let grace = remaining.min(std::time::Duration::from_millis(50));
    if !grace.is_zero() {
        tokio::select! {
            biased;
            () = budget.cancellation.cancelled() => {},
            _ = tokio::time::timeout(grace, gc) => {},
        }
    }
}

async fn redact_chat_entry_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<RedactChatEntry>,
) -> Result<Committed<RedactedChat>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "redact_chat_entry");
    let started = tokio::time::Instant::now();
    validate_mutation_identity(&ctx, &request.identity)?;
    forbid_keeper_chat_mutation(ctx.auth())?;
    crate::domain::common::require_revision_only(&request.preconditions)?;
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;
    forbid_agent_run_chat_mutation(ctx.auth())?;
    forbid_project_agent_run(ctx.auth(), &space_rec.space)?;

    let fp = format!(
        "thread={};entry={};expected_rev={}",
        request.input.thread.as_str(),
        request.input.entry.get(),
        request.input.expected_thread_revision.as_str()
    );
    let boundary = crate::runtime::taint::BoundaryTaint::new();
    let idemp =
        derive_command_identity_spec(&ctx, &request.identity, "redact_chat_entry", fp.as_bytes())
            .with_preconditions(&request.preconditions)
            .for_chat_redaction(
                ctx.auth(),
                &request.input.thread,
                request.input.entry,
                &boundary,
            );

    if idemp.canonical_effect().is_none() {
        let replayed = match deadline
            .prepare(&ctx.budget, || {
                try_replay_completed_receipt_staged::<StoredCommittedRedactedChatV1>(
                    store,
                    &space_rec.scope,
                    &idemp,
                    Some(&ctx.budget),
                )
            })
            .await
        {
            Ok(replayed) => replayed,
            Err(err) => {
                return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
            }
        };
        if let Some((replayed, replay_taint)) = replayed {
            replay_taint.commit(ctx.auth());
            let committed = replayed.into_committed(true);
            store.record_replayed_erasure(
                committed.receipt.scope(),
                space_rec.active_epoch,
                committed.receipt.seq(),
                false,
            );
            return Ok(committed);
        }
    }

    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let auth = ctx.auth().clone();
    let preconditions = request.preconditions;
    let input = request.input;

    let cleanup_store = store.clone();
    #[cfg(feature = "test-support")]
    let max_spine_rows_override = {
        let v = store
            .inner
            .max_anc256_spine_rows_override
            .load(Ordering::Acquire);
        (v > 0).then_some(v)
    };
    #[cfg(not(feature = "test-support"))]
    let max_spine_rows_override: Option<i64> = None;
    #[cfg(feature = "test-support")]
    let fallback_hits = Arc::clone(&store.inner.downward_compaction_fallback_hits);
    let (attempted, first_attempt) = tokio::sync::oneshot::channel();
    let committed_in_writer = Arc::new(AtomicBool::new(false));
    let observe_commit = Arc::clone(&committed_in_writer);
    let tx_boundary = boundary.clone();
    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                authorize_chat_write_on_space(&auth, &live_space.space)?;
                forbid_agent_run_chat_mutation(&auth)?;
                forbid_project_agent_run(&auth, &live_space.space)?;

                let th = load_thread_head_tx(tx, &scope.space_id, &input.thread).await?;
                let redact_taint =
                    admit_thread(&auth, &live_space.space, &th, ThreadAccessMode::Mutate)?;
                tx_boundary.stage_bits(redact_taint.bits());
                if input.expected_thread_revision != th.head_rev_id {
                    redact_taint.discard();
                    return Err(DomainError::RevisionConflict {
                        current: th.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                if let Some(prec_rev) = &preconditions.revision
                    && *prec_rev != th.head_rev_id
                {
                    redact_taint.discard();
                    return Err(DomainError::RevisionConflict {
                        current: th.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }

                let entry_i64 = input.entry.get() as i64;
                let entry_info: Option<(String, Option<i64>, i64, i64)> = match tx {
                    BackendConn::Sqlite(conn) => {
                        let r = sqlx::query(
                            "SELECT kind, parent_seq, created_space_seq, branch_depth FROM chat_entries
                             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .bind(entry_i64)
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_load_redact_entry", err.to_string())
                        })?;
                        r.map(|row| {
                            (
                                row.get("kind"),
                                row.get("parent_seq"),
                                row.get("created_space_seq"),
                                row.get("branch_depth"),
                            )
                        })
                    }
                    BackendConn::Postgres(conn) => {
                        let r = sqlx::query(
                            "SELECT kind, parent_seq, created_space_seq, branch_depth::BIGINT AS branch_depth FROM chat_entries
                             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .bind(entry_i64)
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_load_redact_entry", err.to_string())
                        })?;
                        r.map(|row| {
                            (
                                row.get("kind"),
                                row.get("parent_seq"),
                                row.get("created_space_seq"),
                                row.get("branch_depth"),
                            )
                        })
                    }
                };

                let Some((redacted_kind, direct_parent_opt, created_space_seq, target_depth_raw)) =
                    entry_info
                else {
                    redact_taint.discard();
                    return Err(DomainError::ResourceNotFound.into());
                };
                let target_depth = u32::try_from(target_depth_raw).map_err(|_| {
                    internal_not_committed("corrupt_branch_depth", "invalid branch_depth")
                })?;
                let shared_or_group = th.kind == ChatThreadKind::SpaceGroup
                    || live_space.space.kind == SpaceKind::Shared;
                if shared_or_group && (th.taint_mask() | auth.taint().bits()) != 0 {
                    redact_taint.discard();
                    return Err(DomainError::CrossSpaceTainted.into());
                }

                let seq = item_ctx.alloc_next_seq()?;
                let new_thread_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;

                // Clear body, tool_call_id, compacts_through, referenced_notes_json; preserve parent/depth/skip
                // connectivity AND opaque branch_egress_json/egress_anchor_seq for downstream fencing.
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE chat_entries
                             SET kind = 'redacted', tool_call_id = NULL, inline_text = NULL,
                                 payload_blake3 = NULL, referenced_notes_json = '[]',
                                 compacts_through = NULL, body_format = 0,
                                 is_chain_node = 1, redacted_at_seq = COALESCE(redacted_at_seq, ?)
                             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
                        )
                        .bind(seq_i64)
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .bind(entry_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_redact_entry", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE chat_entries
                             SET kind = 'redacted', tool_call_id = NULL, inline_text = NULL,
                                 payload_blake3 = NULL, referenced_notes_json = '[]',
                                 compacts_through = NULL, body_format = 0,
                                 is_chain_node = 1, redacted_at_seq = COALESCE(redacted_at_seq, $1)
                             WHERE space_id = $2 AND thread_id = $3 AND entry_seq = $4",
                        )
                        .bind(seq_i64)
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .bind(entry_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_redact_entry", err.to_string())
                        })?;
                    }
                }

                crate::projection_chat::clear_chat_note_refs_tx(
                    tx,
                    &scope.space_id,
                    &input.thread,
                    entry_i64,
                )
                .await?;

                content::clear_chat_proposals_for_redaction_tx(
                    tx,
                    &scope.space_id,
                    &input.thread,
                    entry_i64,
                    &redacted_kind,
                )
                .await?;

                // Release the CAS reference owned by this chat entry.
                let entry_owner = format!("{}:{}", input.thread.as_str(), input.entry.get());
                let mut zero_ref_digests = release_owner_blob_refs_tx(
                    tx,
                    &scope.space_id,
                    BlobOwnerKind::ChatEntry,
                    &entry_owner,
                )
                .await?;

                // Sanitize original append/consume `command_receipts` detail payload so replaying never leaks redacted text!
                sanitize_chat_entry_receipt_tx(tx, &scope, created_space_seq).await?;

                // Walk strictly up `parent_seq` chain (NEVER `MAX(entry_seq)`) to nearest non-redacted ancestor!
                let nearest_non_redacted = match direct_parent_opt {
                    None => None,
                    Some(p_i64) => {
                        find_nearest_non_redacted_ancestor_tx(
                            tx,
                            &scope.space_id,
                            &input.thread,
                            p_i64,
                        )
                        .await?
                    }
                };

                // Mark ONLY true descendant `compaction` checkpoints stale via idx_chat_entries_compaction + skip pointers.
                // Re-redacting an already-redacted tombstone cannot expose earlier content and must not
                // invalidate post-redaction compactions created after the original redaction.
                let invalidated_contexts = if redacted_kind == "redacted" {
                    Vec::new()
                } else {
                    mark_descendant_compactions_stale_tx(
                        tx,
                        &scope,
                        &input.thread,
                        input.entry,
                        target_depth,
                        seq_i64,
                        &mut zero_ref_digests,
                        max_spine_rows_override,
                        #[cfg(feature = "test-support")]
                        Some(&fallback_hits),
                    )
                    .await?
                };

                // End peer admission and record the physical work with the reference removal.
                // A backup holds the bytes, but cannot extend ownership of a chat payload.
                let mut retirements = Vec::new();
                for digest in &zero_ref_digests {
                    if let Some(id) = crate::blobs::initiate_digest_retirement_tx(
                        tx,
                        &scope,
                        active_epoch,
                        *digest,
                        RetirementReason::Gc,
                        None,
                    )
                    .await?
                    {
                        retirements.push(id);
                    }
                }
                if !retirements.is_empty() {
                    item_ctx.retain_until_batch_commit(cleanup_store.retirement_handoff(
                        &scope,
                        active_epoch,
                        retirements,
                        Some(attempted),
                    ));
                }

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE chat_threads
                             SET head_rev_id = ?, updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?
                             WHERE space_id = ? AND thread_id = ?",
                        )
                        .bind(new_thread_rev.as_str())
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_upd_thread_redact", err.to_string()))?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE chat_threads
                             SET head_rev_id = $1, updated_seq = $2, updated_at_sec = $3, updated_at_nsec = $4
                             WHERE space_id = $5 AND thread_id = $6",
                        )
                        .bind(new_thread_rev.as_str())
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(scope.space_id.as_str())
                        .bind(input.thread.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_upd_thread_redact", err.to_string()))?;
                    }
                }

                let th_taint_mask = th.taint_mask();
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(
                    ThreadRevisionMetadata {
                        thread_id: th.thread_id.clone(),
                        kind: th.kind,
                        owner_id: th.owner.clone(),
                        project_folder_id: th.project_folder.clone(),
                        title: th.title.clone(),
                        head_leaf_seq: th.head_leaf_seq,
                        taint_mask: th_taint_mask,
                    },
                ))
                .encode()?;

                let run_opt = extract_agent_run_from_auth(&auth);
                insert_revision_row(
                    tx,
                    &scope,
                    &new_thread_rev,
                    "thread",
                    th.thread_id.as_str(),
                    seq,
                    seq,
                    Some(&th.head_rev_id),
                    None,
                    None,
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                let stored_resp = StoredCommittedRedactedChatV1 {
                    value: StoredRedactedChatV1 {
                        thread: input.thread.clone(),
                        entry: input.entry,
                        parent: nearest_non_redacted,
                        invalidated_contexts,
                        thread_revision: new_thread_rev.clone(),
                    },
                    receipt,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;
                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope.clone(),
                    range,
                    "redact_chat_entry",
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::UnknownEffect,
                    },
                    Vec::new(),
                )?;

                item_ctx.on_commit(move || observe_commit.store(true, Ordering::Release));
                item_ctx.record_delivery_taint(auth.clone(), redact_taint);
                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "redact_chat_entry".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "thread".to_owned(),
                        entity_id: input.thread.as_str().to_owned(),
                        op_kind: "redact".to_owned(),
                        rev_id: new_thread_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: Vec::new(),
                    response_bytes: resp_bytes,
                })
            })
        }),
    };

    let (stored, replayed): (StoredCommittedRedactedChatV1, bool) = match deadline
        .submit_with_replay(store, &ctx.budget, intent)
        .await
    {
        Ok(ok) => ok,
        Err(err) => {
            return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
        }
    };
    let committed = stored.into_committed(replayed);
    if !committed_in_writer.load(Ordering::Acquire) {
        store.record_replayed_erasure(
            committed.receipt.scope(),
            space_rec.active_epoch,
            committed.receipt.seq(),
            false,
        );
    }
    wait_for_redaction_gc(
        &ctx.budget,
        started,
        crate::blobs::retirement_worker::handoff_outcome(first_attempt),
    )
    .await;
    Ok(committed)
}

async fn sanitize_chat_entry_receipt_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    created_space_seq: i64,
) -> Result<(), PortError> {
    let payload_ids: Vec<String> = match tx {
        BackendConn::Sqlite(conn) => {
            let pids: Vec<String> = sqlx::query_scalar(
                "SELECT response_payload_id FROM command_receipts
                 WHERE space_id = ? AND history_incarnation = ? AND canonical_seq = ?
                   AND response_payload_id IS NOT NULL",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(created_space_seq)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_find_chat_rcpt", err.to_string()))?;

            sqlx::query(
                "UPDATE command_receipts SET response_payload_id = NULL
                 WHERE space_id = ? AND history_incarnation = ? AND canonical_seq = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(created_space_seq)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_null_chat_rcpt", err.to_string()))?;
            pids
        }
        BackendConn::Postgres(conn) => {
            let pids: Vec<String> = sqlx::query_scalar(
                "SELECT response_payload_id FROM command_receipts
                 WHERE space_id = $1 AND history_incarnation = $2 AND canonical_seq = $3
                   AND response_payload_id IS NOT NULL",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(created_space_seq)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_find_chat_rcpt", err.to_string()))?;

            sqlx::query(
                "UPDATE command_receipts SET response_payload_id = NULL
                 WHERE space_id = $1 AND history_incarnation = $2 AND canonical_seq = $3",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(created_space_seq)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_null_chat_rcpt", err.to_string()))?;
            pids
        }
    };

    for pid in payload_ids {
        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(
                    "UPDATE change_payloads SET erased_by_purge = 1, effect_msgpack = NULL
                     WHERE space_id = ? AND payload_id = ?",
                )
                .bind(scope.space_id.as_str())
                .bind(&pid)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_erase_chat_rcpt", err.to_string()))?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "UPDATE change_payloads SET erased_by_purge = 1, effect_msgpack = NULL
                     WHERE space_id = $1 AND payload_id = $2",
                )
                .bind(scope.space_id.as_str())
                .bind(&pid)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_erase_chat_rcpt", err.to_string()))?;
            }
        }
    }
    Ok(())
}

async fn find_nearest_non_redacted_ancestor_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    start_parent_seq: i64,
) -> Result<Option<ThreadEntrySeq>, PortError> {
    const CHUNK_HOPS: i64 = 10_000;
    const MAX_CHUNKS: usize = 20;
    let mut cursor = start_parent_seq;
    for _ in 0..MAX_CHUNKS {
        let terminal: Option<(i64, Option<i64>, String, i64)> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(
                "WITH RECURSIVE anc(entry_seq, parent_seq, kind, hops) AS (
                     SELECT entry_seq, parent_seq, CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END, 0
                     FROM chat_entries
                     WHERE space_id = ? AND thread_id = ? AND entry_seq = ?
                     UNION ALL
                     SELECT e.entry_seq, e.parent_seq, CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END, a.hops + 1
                     FROM anc a
                     JOIN chat_entries e
                       ON e.space_id = ? AND e.thread_id = ? AND e.entry_seq = a.parent_seq
                     WHERE a.kind = 'redacted' AND a.parent_seq IS NOT NULL AND a.hops < ?
                 )
                 SELECT entry_seq, parent_seq, kind, hops
                 FROM anc
                 WHERE kind <> 'redacted' OR parent_seq IS NULL OR hops = ?
                 ORDER BY hops ASC
                 LIMIT 1",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(cursor)
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(CHUNK_HOPS)
            .bind(CHUNK_HOPS)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_nearest_non_redacted", err.to_string()))?,
            BackendConn::Postgres(conn) => sqlx::query_as(
                "WITH RECURSIVE anc(entry_seq, parent_seq, kind, hops) AS (
                     SELECT entry_seq, parent_seq, CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END, 0::BIGINT
                     FROM chat_entries
                     WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3
                     UNION ALL
                     SELECT e.entry_seq, e.parent_seq, CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END, a.hops + 1
                     FROM anc a
                     JOIN chat_entries e
                       ON e.space_id = $1 AND e.thread_id = $2 AND e.entry_seq = a.parent_seq
                     WHERE a.kind = 'redacted' AND a.parent_seq IS NOT NULL AND a.hops < $4
                 )
                 SELECT entry_seq, parent_seq, kind, hops
                 FROM anc
                 WHERE kind <> 'redacted' OR parent_seq IS NULL OR hops = $4
                 ORDER BY hops ASC
                 LIMIT 1",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(cursor)
            .bind(CHUNK_HOPS)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_nearest_non_redacted", err.to_string()))?,
        };

        let Some((entry_seq, parent_seq, kind, _hops)) = terminal else {
            return Ok(None);
        };
        if kind != "redacted" {
            return Ok(Some(ThreadEntrySeq::new(
                u64::try_from(entry_seq).map_err(|_| {
                    internal_not_committed("corrupt_non_redacted_seq", "negative entry_seq")
                })?,
            )?));
        }
        let Some(next_parent) = parent_seq else {
            return Ok(None);
        };
        cursor = next_parent;
    }
    Err(DomainError::validation(ValidationReason::BudgetExceeded).into())
}

async fn sanitize_chat_entry_receipts_batch_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    created_space_seqs: &[i64],
) -> Result<(), PortError> {
    if created_space_seqs.is_empty() {
        return Ok(());
    }
    if created_space_seqs.len() == 1 {
        return sanitize_chat_entry_receipt_tx(tx, scope, created_space_seqs[0]).await;
    }
    let mut payload_ids = BTreeSet::new();
    for chunk in created_space_seqs.chunks(200) {
        let pids: Vec<String> = match tx {
            BackendConn::Sqlite(conn) => {
                let encoded = serde_json::to_string(chunk).map_err(|_| {
                    internal_not_committed("encode_chat_rcpt_batch", "json encode failed")
                })?;
                let pids: Vec<String> = sqlx::query_scalar(
                    "SELECT response_payload_id FROM command_receipts
                     WHERE space_id = ?1 AND history_incarnation = ?2
                       AND canonical_seq IN (SELECT CAST(value AS INTEGER) FROM json_each(?3))
                       AND response_payload_id IS NOT NULL",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(&encoded)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_find_chat_rcpt_batch", err.to_string())
                })?;

                sqlx::query(
                    "UPDATE command_receipts SET response_payload_id = NULL
                     WHERE space_id = ?1 AND history_incarnation = ?2
                       AND canonical_seq IN (SELECT CAST(value AS INTEGER) FROM json_each(?3))",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(&encoded)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_null_chat_rcpt_batch", err.to_string())
                })?;
                pids
            }
            BackendConn::Postgres(conn) => {
                let pids: Vec<String> = sqlx::query_scalar(
                    "SELECT response_payload_id FROM command_receipts
                     WHERE space_id = $1 AND history_incarnation = $2
                       AND canonical_seq = ANY($3::bigint[])
                       AND response_payload_id IS NOT NULL",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(chunk)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_find_chat_rcpt_batch", err.to_string())
                })?;

                sqlx::query(
                    "UPDATE command_receipts SET response_payload_id = NULL
                     WHERE space_id = $1 AND history_incarnation = $2
                       AND canonical_seq = ANY($3::bigint[])",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(chunk)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_null_chat_rcpt_batch", err.to_string())
                })?;
                pids
            }
        };
        payload_ids.extend(pids);
    }

    let pids_vec: Vec<String> = payload_ids.into_iter().collect();
    for chunk in pids_vec.chunks(200) {
        match tx {
            BackendConn::Sqlite(conn) => {
                let encoded = serde_json::to_string(chunk).map_err(|_| {
                    internal_not_committed("encode_chat_payload_batch", "json encode failed")
                })?;
                sqlx::query(
                    "UPDATE change_payloads SET erased_by_purge = 1, effect_msgpack = NULL
                     WHERE space_id = ?1 AND payload_id IN (SELECT value FROM json_each(?2))",
                )
                .bind(scope.space_id.as_str())
                .bind(&encoded)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_erase_chat_rcpt_batch", err.to_string())
                })?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "UPDATE change_payloads SET erased_by_purge = 1, effect_msgpack = NULL
                     WHERE space_id = $1 AND payload_id = ANY($2::text[])",
                )
                .bind(scope.space_id.as_str())
                .bind(chunk)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_erase_chat_rcpt_batch", err.to_string())
                })?;
            }
        }
    }
    Ok(())
}

const MAX_SPINE_ROWS: i64 = 100_000;

/// The recursive UNION visits shared ancestors once per query. Redaction
/// passes the remaining allowance across queries for successive pages.
pub(super) async fn walk_anc_256_spine_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    start_seqs: &[i64],
    spine_base: u32,
    max_spine_rows_override: Option<i64>,
) -> Result<Option<std::collections::HashMap<i64, (u32, Option<i64>)>>, PortError> {
    if start_seqs.is_empty() {
        return Ok(Some(std::collections::HashMap::new()));
    }
    let max_spine_rows = max_spine_rows_override.unwrap_or(MAX_SPINE_ROWS);
    if max_spine_rows <= 0 {
        return Ok(None);
    }
    let rows: Vec<(i64, i32, Option<i64>)> = match tx {
        BackendConn::Sqlite(conn) => {
            let encoded = serde_json::to_string(start_seqs)
                .map_err(|_| internal_not_committed("encode_spine_starts", "json encode failed"))?;
            sqlx::query_as(
                "WITH RECURSIVE spine(entry_seq, branch_depth, anc_256_seq) AS (
                     SELECT e.entry_seq, CAST(e.branch_depth AS INTEGER), e.anc_256_seq
                     FROM json_each(?3) s
                     CROSS JOIN chat_entries e
                     WHERE e.space_id = ?1 AND e.thread_id = ?2
                       AND e.entry_seq = CAST(s.value AS INTEGER)
                     UNION
                     SELECT e.entry_seq, CAST(e.branch_depth AS INTEGER), e.anc_256_seq
                     FROM spine sp
                     CROSS JOIN chat_entries e
                     WHERE e.space_id = ?1 AND e.thread_id = ?2
                       AND e.entry_seq = sp.anc_256_seq
                       AND sp.anc_256_seq IS NOT NULL
                       AND sp.branch_depth > ?4
                       AND e.branch_depth < sp.branch_depth
                 )
                 SELECT entry_seq, branch_depth, anc_256_seq FROM spine LIMIT ?5",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(&encoded)
            .bind(i64::from(spine_base))
            .bind(max_spine_rows + 1)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_walk_anc256_spine", err.to_string()))?
        }
        BackendConn::Postgres(conn) => sqlx::query_as(
            "WITH RECURSIVE spine(entry_seq, branch_depth, anc_256_seq) AS (
                 SELECT e.entry_seq, CAST(e.branch_depth AS INTEGER), e.anc_256_seq
                 FROM UNNEST($3::bigint[]) AS s(seq)
                 CROSS JOIN LATERAL (
                     SELECT entry_seq, branch_depth, anc_256_seq
                     FROM chat_entries ce
                     WHERE ce.space_id = $1 AND ce.thread_id = $2
                       AND ce.entry_seq = s.seq
                     LIMIT 1
                 ) e
                 UNION
                 SELECT e.entry_seq, CAST(e.branch_depth AS INTEGER), e.anc_256_seq
                 FROM spine sp
                 CROSS JOIN LATERAL (
                     SELECT entry_seq, branch_depth, anc_256_seq
                     FROM chat_entries ce
                     WHERE ce.space_id = $1 AND ce.thread_id = $2
                       AND ce.entry_seq = sp.anc_256_seq
                     LIMIT 1
                 ) e
                 WHERE sp.anc_256_seq IS NOT NULL
                   AND sp.branch_depth > $4
                   AND e.branch_depth < sp.branch_depth
             )
             SELECT entry_seq, branch_depth, anc_256_seq FROM spine LIMIT $5",
        )
        // Use an unnamed statement so PostgreSQL never reuses a cached small-table
        // plan across threads of vastly different depths.
        .persistent(false)
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(start_seqs)
        .bind(i64::from(spine_base))
        .bind(max_spine_rows + 1)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_walk_anc256_spine", err))?,
    };
    if rows.len() > max_spine_rows as usize {
        return Ok(None);
    }
    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for (seq, depth, anc_256) in rows {
        let depth_u32 = u32::try_from(depth)
            .map_err(|_| internal_not_committed("corrupt_spine_depth", "negative branch_depth"))?;
        map.insert(seq, (depth_u32, anc_256));
    }
    Ok(Some(map))
}

#[cfg(feature = "test-support")]
pub const SQLITE_DESC_COMPACTIONS_DOWNWARD_SQL: &str = SQLITE_DESC_COMPACTIONS_DOWNWARD_SQL_INNER;

#[cfg(feature = "test-support")]
pub const PG_DESC_COMPACTIONS_DOWNWARD_SQL: &str = PG_DESC_COMPACTIONS_DOWNWARD_SQL_INNER;

const SQLITE_DESC_COMPACTIONS_DOWNWARD_SQL_INNER: &str =
    "WITH RECURSIVE desc_tree(entry_seq, kind, checkpoint_stale) AS (
         SELECT entry_seq, kind, checkpoint_stale
         FROM chat_entries
         WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3
         UNION ALL
         SELECT e.entry_seq, e.kind, e.checkpoint_stale
         FROM desc_tree d
         CROSS JOIN chat_entries e INDEXED BY idx_chat_entries_parent
         WHERE e.space_id = ?1 AND e.thread_id = ?2
           AND e.parent_seq IS NOT NULL
           AND e.parent_seq = d.entry_seq
           AND e.entry_seq > d.entry_seq
     )
     SELECT entry_seq
     FROM desc_tree
     WHERE entry_seq > ?3 AND kind = 'compaction' AND checkpoint_stale = 0
     ORDER BY entry_seq ASC";

const PG_DESC_COMPACTIONS_DOWNWARD_SQL_INNER: &str =
    "WITH RECURSIVE desc_tree(entry_seq, kind, checkpoint_stale) AS (
         SELECT entry_seq, kind, checkpoint_stale
         FROM chat_entries
         WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3
         UNION ALL
         SELECT e.entry_seq, e.kind, e.checkpoint_stale
         FROM desc_tree d
         JOIN chat_entries e
           ON e.space_id = $1 AND e.thread_id = $2
          AND e.parent_seq IS NOT NULL
          AND e.parent_seq = d.entry_seq
          AND e.entry_seq > d.entry_seq
     )
     SELECT entry_seq
     FROM desc_tree
     WHERE entry_seq > $3 AND kind = 'compaction' AND checkpoint_stale = 0
     ORDER BY entry_seq ASC";

async fn descendant_compactions_downward_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    target_entry_seq: i64,
) -> Result<Vec<i64>, PortError> {
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(SQLITE_DESC_COMPACTIONS_DOWNWARD_SQL_INNER)
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(target_entry_seq)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_desc_compactions_downward", err.to_string())
            }),
        BackendConn::Postgres(conn) => sqlx::query_scalar(PG_DESC_COMPACTIONS_DOWNWARD_SQL_INNER)
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(target_entry_seq)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_desc_compactions_downward", err.to_string())),
    }
}

/// SQLite can queue a whole level before an outer LIMIT stops recursion.
/// Follow only the first child and the next sibling in the parent index.
/// The seed has no sibling, and rowids are local to this statement.
async fn probe_chat_subtree_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    target_raw: i64,
    limit: i64,
    offset: i64,
) -> Result<Vec<(i64, bool)>, PortError> {
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "WITH RECURSIVE tree(entry_seq, parent_seq, rid, live) AS (
                 SELECT CAST(?3 AS BIGINT), NULL, NULL, FALSE WHERE EXISTS (
                     SELECT 1 FROM chat_entries INDEXED BY idx_chat_entries_compaction
                     WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq > ?3
                       AND kind = 'compaction' AND checkpoint_stale = 0
                     LIMIT 1 OFFSET ?5
                 )
                 UNION ALL
                 SELECT e.entry_seq, e.parent_seq, e.rowid, e.kind = 'compaction' AND e.checkpoint_stale = 0
                 FROM tree p CROSS JOIN chat_entries e
                 WHERE e.rowid IN (
                     (SELECT c.rowid FROM chat_entries c INDEXED BY idx_chat_entries_parent
                      WHERE c.space_id = ?1 AND c.thread_id = ?2 AND c.parent_seq = p.entry_seq
                      ORDER BY c.rowid LIMIT 1),
                     (SELECT s.rowid FROM chat_entries s INDEXED BY idx_chat_entries_parent
                      WHERE s.space_id = ?1 AND s.thread_id = ?2 AND s.parent_seq = p.parent_seq
                        AND s.rowid > p.rid ORDER BY s.rowid LIMIT 1)
                 )
             )
             SELECT entry_seq, live FROM tree LIMIT ?4",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(target_raw)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_probe_chat_subtree", err.to_string())),
        BackendConn::Postgres(conn) => sqlx::query_as(
            "WITH RECURSIVE tree(entry_seq, live) AS (
                 SELECT CAST($3 AS BIGINT), FALSE WHERE EXISTS (
                     SELECT 1 FROM chat_entries
                     WHERE space_id = $1 AND thread_id = $2 AND entry_seq > $3
                       AND kind = 'compaction' AND checkpoint_stale = 0
                     LIMIT 1 OFFSET $5
                 )
                 UNION ALL
                 SELECT e.entry_seq, e.kind = 'compaction' AND e.checkpoint_stale = 0
                 FROM tree p CROSS JOIN LATERAL (
                     SELECT entry_seq, kind, checkpoint_stale FROM chat_entries
                     WHERE space_id = $1 AND thread_id = $2
                       AND parent_seq IS NOT NULL AND parent_seq = p.entry_seq LIMIT $4
                 ) e
             )
             SELECT entry_seq, live FROM tree LIMIT $4",
        )
        .bind(space_id.as_str())
        .bind(thread_id.as_str())
        .bind(target_raw)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("pg_probe_chat_subtree", err.to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
async fn mark_descendant_compactions_stale_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    thread_id: &ChatThreadId,
    target_entry_seq: ThreadEntrySeq,
    target_depth: u32,
    redaction_seq: i64,
    zero_refs: &mut Vec<ContentDigest>,
    max_spine_rows_override: Option<i64>,
    #[cfg(feature = "test-support")] fallback_hits: Option<&std::sync::atomic::AtomicU64>,
) -> Result<Vec<ThreadEntrySeq>, PortError> {
    const FAST_PROBE_PAGE: usize = 256;
    let space_id = &scope.space_id;
    let target_raw = target_entry_seq.get() as i64;

    // A checkpoint can require several ancestor lookups. Grow the probe
    // while there is at least one unaccounted candidate per four rows
    // of work so far. Charge each index prefix and tree to the same
    // budget as the paged ancestor checks, including repeated reads.
    const PROBE_GROWTH: i64 = 4;
    let mut remaining = MAX_SPINE_ROWS;
    let mut limit = 65_i64;
    let mut known = 0;
    let mut matched = Vec::new();
    let mut more = loop {
        let offset = known + (MAX_SPINE_ROWS - remaining) / PROBE_GROWTH;
        limit = limit.min(remaining - offset);
        if limit <= 0 {
            break true;
        }
        let subtree =
            probe_chat_subtree_tx(tx, space_id, thread_id, target_raw, limit, offset).await?;
        remaining -= offset + subtree.len() as i64;
        if subtree.is_empty() {
            // Only the first empty probe proves there are no later checkpoints.
            break offset != 0;
        }
        if subtree.len() < limit as usize {
            matched.extend(
                subtree
                    .into_iter()
                    .filter_map(|(seq, live)| live.then_some(seq)),
            );
            break false;
        }
        known = subtree.iter().filter(|(_, live)| *live).count() as i64;
        limit = (limit - 1) * PROBE_GROWTH + 1;
    };

    let mut spine_remaining = max_spine_rows_override.unwrap_or(MAX_SPINE_ROWS);
    let mut cursor = target_raw;
    let mut resolved_base: std::collections::HashMap<i64, Option<i64>> =
        std::collections::HashMap::new();
    let mut verified_base: std::collections::HashMap<i64, bool> = std::collections::HashMap::new();
    let mut use_downward_cte = false;
    let spine_base = ((target_depth / 256) + 1) * 256;
    while more {
        let page_limit = (remaining + 1).min(FAST_PROBE_PAGE as i64);
        let page: Vec<(i64, i32)> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(
                "SELECT entry_seq, CAST(branch_depth AS INTEGER)
                 FROM chat_entries INDEXED BY idx_chat_entries_compaction
                 WHERE space_id = ?1 AND thread_id = ?2
                   AND kind = 'compaction' AND checkpoint_stale = 0
                   AND entry_seq > ?3
                 ORDER BY entry_seq ASC
                 LIMIT ?4",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(cursor)
            .bind(page_limit)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_desc_compactions", err.to_string()))?,
            BackendConn::Postgres(conn) => sqlx::query_as(
                "SELECT entry_seq, CAST(branch_depth AS INTEGER)
                 FROM chat_entries
                 WHERE space_id = $1 AND thread_id = $2
                   AND kind = 'compaction' AND checkpoint_stale = 0
                   AND entry_seq > $3
                 ORDER BY entry_seq ASC
                 LIMIT $4",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(cursor)
            .bind(page_limit)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_desc_compactions", err.to_string()))?,
        };
        let Some(&(last_seq, _)) = page.last() else {
            break;
        };
        if page.len() as i64 > remaining {
            use_downward_cte = true;
            break;
        }
        remaining -= page.len() as i64;
        more = page.len() == FAST_PROBE_PAGE;
        cursor = last_seq;
        let mut near_eligible: Vec<(i64, ThreadEntrySeq)> = Vec::new();
        let mut near_reqs: Vec<(ChatThreadId, ThreadEntrySeq, u32)> = Vec::new();
        let mut far_eligible: Vec<(i64, ThreadEntrySeq, u32)> = Vec::new();
        let mut align_reqs: Vec<(ChatThreadId, ThreadEntrySeq, u32)> = Vec::new();

        for (cand_raw, cand_depth_raw) in page {
            if cand_depth_raw < 0 || (cand_depth_raw as u32) <= target_depth {
                continue;
            }
            let cand_depth = cand_depth_raw as u32;
            let cand_seq = queue::seq_from_db(cand_raw)?;
            if cand_depth - target_depth < 256 {
                near_eligible.push((cand_raw, cand_seq));
                near_reqs.push((thread_id.clone(), cand_seq, target_depth));
            } else {
                let aligned_depth = (cand_depth / 256) * 256;
                far_eligible.push((cand_raw, cand_seq, aligned_depth));
                if aligned_depth < cand_depth {
                    align_reqs.push((thread_id.clone(), cand_seq, aligned_depth));
                }
            }
        }

        if !near_reqs.is_empty() {
            let jumped =
                search::jump_to_ancestors_at_depth_batch_tx(tx, space_id, &near_reqs).await?;
            for (cand_raw, cand_seq) in near_eligible {
                if jumped.get(&(thread_id.clone(), cand_seq, target_depth))
                    == Some(&target_entry_seq)
                {
                    matched.push(cand_raw);
                }
            }
        }

        if !far_eligible.is_empty() {
            let aligned_map = if align_reqs.is_empty() {
                BTreeMap::new()
            } else {
                search::jump_to_ancestors_at_depth_batch_tx(tx, space_id, &align_reqs).await?
            };
            let mut cand_aligned: Vec<(i64, i64, u32)> = Vec::with_capacity(far_eligible.len());
            let mut spine_starts_set = BTreeSet::new();
            for (cand_raw, cand_seq, aligned_depth) in far_eligible {
                let aligned_seq = if aligned_depth == 0 {
                    continue;
                } else if let Some(&landed) =
                    aligned_map.get(&(thread_id.clone(), cand_seq, aligned_depth))
                {
                    landed.get() as i64
                } else {
                    cand_raw
                };
                if aligned_depth > spine_base && !resolved_base.contains_key(&aligned_seq) {
                    spine_starts_set.insert(aligned_seq);
                }
                cand_aligned.push((cand_raw, aligned_seq, aligned_depth));
            }

            let spine_edges = if spine_starts_set.is_empty() {
                std::collections::HashMap::new()
            } else {
                let spine_starts: Vec<i64> = spine_starts_set.into_iter().collect();
                match walk_anc_256_spine_tx(
                    tx,
                    space_id,
                    thread_id,
                    &spine_starts,
                    spine_base,
                    Some(spine_remaining.min(remaining)),
                )
                .await?
                {
                    Some(edges) => {
                        remaining -= edges.len() as i64;
                        spine_remaining -= edges.len() as i64;
                        edges
                    }
                    None => {
                        use_downward_cte = true;
                        break;
                    }
                }
            };

            let mut unique_base_nodes = BTreeSet::new();
            let mut path = Vec::new();
            let mut cutoff_hit = false;
            for &(_, aligned_seq, aligned_depth) in &cand_aligned {
                if let Some(&cached) = resolved_base.get(&aligned_seq) {
                    if let Some(base_seq) = cached
                        && !verified_base.contains_key(&base_seq)
                    {
                        unique_base_nodes.insert(base_seq);
                    }
                    continue;
                }
                path.clear();
                let landed = if aligned_depth == spine_base {
                    path.push(aligned_seq);
                    Some(aligned_seq)
                } else {
                    let mut cur = aligned_seq;
                    loop {
                        if let Some(&cached) = resolved_base.get(&cur) {
                            break cached;
                        }
                        if path.len() >= MAX_SPINE_ROWS as usize {
                            cutoff_hit = true;
                            break None;
                        }
                        path.push(cur);
                        let Some(&(depth, anc_256)) = spine_edges.get(&cur) else {
                            break None;
                        };
                        if depth == spine_base {
                            break Some(cur);
                        }
                        if depth < spine_base {
                            break None;
                        }
                        let Some(next) = anc_256 else {
                            break None;
                        };
                        cur = next;
                    }
                };
                if cutoff_hit {
                    break;
                }
                if let Some(base_seq) = landed
                    && !verified_base.contains_key(&base_seq)
                {
                    unique_base_nodes.insert(base_seq);
                }
                for node in path.drain(..) {
                    resolved_base.insert(node, landed);
                }
            }

            if cutoff_hit {
                use_downward_cte = true;
                break;
            }
            if !unique_base_nodes.is_empty() {
                let mut final_reqs = Vec::with_capacity(unique_base_nodes.len());
                for base_raw in &unique_base_nodes {
                    final_reqs.push((
                        thread_id.clone(),
                        queue::seq_from_db(*base_raw)?,
                        target_depth,
                    ));
                }
                let final_jumped =
                    search::jump_to_ancestors_at_depth_batch_tx(tx, space_id, &final_reqs).await?;
                for base_raw in unique_base_nodes {
                    let base_seq = queue::seq_from_db(base_raw)?;
                    let is_match = final_jumped.get(&(thread_id.clone(), base_seq, target_depth))
                        == Some(&target_entry_seq);
                    verified_base.insert(base_raw, is_match);
                }
            }
            for (cand_raw, aligned_seq, _) in cand_aligned {
                if let Some(Some(base_raw)) = resolved_base.get(&aligned_seq)
                    && verified_base.get(base_raw).copied().unwrap_or(false)
                {
                    matched.push(cand_raw);
                }
            }
        }
    }

    let mut raw_seqs: Vec<i64> = if use_downward_cte {
        #[cfg(feature = "test-support")]
        if let Some(counter) = fallback_hits {
            counter.fetch_add(1, Ordering::AcqRel);
        }
        descendant_compactions_downward_tx(tx, space_id, thread_id, target_raw).await?
    } else {
        matched
    };

    if raw_seqs.is_empty() {
        return Ok(Vec::new());
    }
    raw_seqs.sort_unstable();
    raw_seqs.dedup();

    // 2. Batch stale updates, note-ref cleanup, blob-ref release, and receipt sanitization.
    let mut out = Vec::with_capacity(raw_seqs.len());
    for chunk in raw_seqs.chunks(200) {
        let created_seqs: Vec<i64> = match tx {
            BackendConn::Sqlite(conn) => {
                let encoded = serde_json::to_string(chunk).map_err(|_| {
                    internal_not_committed("encode_mark_compaction_stale", "json encode failed")
                })?;
                sqlx::query_scalar(
                    "UPDATE chat_entries SET checkpoint_stale = 1, kind='redacted', inline_text=NULL,
                            payload_blake3=NULL, referenced_notes_json='[]', compacts_through=NULL,
                            body_format=0, redacted_at_seq=COALESCE(redacted_at_seq, ?4)
                     WHERE space_id = ?1 AND thread_id = ?2
                       AND entry_seq IN (SELECT CAST(value AS INTEGER) FROM json_each(?3))
                     RETURNING created_space_seq",
                )
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(&encoded)
                .bind(redaction_seq)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_mark_compaction_stale", err.to_string())
                })?
            }
            BackendConn::Postgres(conn) => sqlx::query_scalar(
                "UPDATE chat_entries SET checkpoint_stale = 1, kind='redacted', inline_text=NULL,
                        payload_blake3=NULL, referenced_notes_json='[]', compacts_through=NULL,
                        body_format=0, redacted_at_seq=COALESCE(redacted_at_seq, $4)
                 WHERE space_id = $1 AND thread_id = $2
                   AND entry_seq = ANY($3::bigint[])
                 RETURNING created_space_seq",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(chunk)
            .bind(redaction_seq)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_mark_compaction_stale", err.to_string()))?,
        };
        crate::projection_chat::clear_chat_note_refs_batch_tx(tx, space_id, thread_id, chunk)
            .await?;
        let owners: Vec<String> = chunk
            .iter()
            .map(|raw| format!("{}:{raw}", thread_id.as_str()))
            .collect();
        zero_refs.extend(
            release_owners_blob_refs_batch_tx(tx, space_id, BlobOwnerKind::ChatEntry, &owners)
                .await?,
        );
        sanitize_chat_entry_receipts_batch_tx(tx, scope, &created_seqs).await?;
        for &raw in chunk {
            out.push(ThreadEntrySeq::new(u64::try_from(raw).map_err(|_| {
                internal_not_committed("corrupt_compaction_seq", "negative entry_seq")
            })?)?);
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanonicalConfig, CanonicalRuntime, CreateSpaceSpec};
    use notarium_core::{
        auth::{EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman},
        classes::DocClass,
        epoch::DataRoot,
        ids::{
            CommandKey, FolderId, GrantId, HistoryIncarnation, InstallationId, LeaseEpoch,
            PrincipalId, RequestId, SpaceId,
        },
        ports::{CallBudget, Cancellation, ChatPort, Preconditions},
        receipt::CommandIdentity,
    };
    use std::time::Duration;

    #[test]
    fn stored_thread_rejects_a_second_taint_field() {
        use crate::codec::{MAX_MSGPACK_DECODE_BYTES, decode_msgpack_bounded, encode_msgpack};

        let mut map = serde_json::to_value(StoredChatThreadV1 {
            id: ChatThreadId::from_bytes([1; 16]),
            space: SpaceId::from_bytes([2; 16]),
            kind: ChatThreadKind::Personal,
            owner: PrincipalId::from_bytes([3; 16]),
            project_folder: None,
            head: ThreadEntrySeq::ZERO,
            revision: RevisionId::from_bytes([4; 16]),
            updated_seq: SpaceSeq::ZERO,
            taint_mask: 0,
            title: "Thread".into(),
            active_run: None,
        })
        .unwrap();
        let decode = |map: &serde_json::Value| {
            let bytes = encode_msgpack(map).unwrap();
            decode_msgpack_bounded::<StoredChatThreadV1>(&bytes, MAX_MSGPACK_DECODE_BYTES)
        };
        assert!(!ChatThread::from(decode(&map).unwrap()).tainted);
        map["tainted"] = true.into();
        assert!(matches!(decode(&map), Err(PortError::Internal(_))));
    }

    #[tokio::test]
    async fn thread_access_batch_reads_only_admission_fields() {
        use notarium_core::auth::TAINT_SECRET_CONTENT;
        use sqlx::Connection;

        let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
            .await
            .unwrap();
        // Keep titles and run state out of the batch used by search, egress and change seeds.
        sqlx::query(
            "CREATE TEMP TABLE chat_threads (
                space_id TEXT, thread_id TEXT, kind TEXT, owner_id TEXT, project_folder_id TEXT,
                head_leaf_seq INTEGER, ext_space_tainted_mask INTEGER,
                PRIMARY KEY (space_id, thread_id)
            )",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let space = SpaceId::from_bytes([1; 16]);
        let owner = PrincipalId::from_bytes([2; 16]);
        let project = FolderId::from_bytes([3; 16]);
        let thread = ChatThreadId::from_bytes([4; 16]);
        sqlx::query("INSERT INTO chat_threads VALUES (?, ?, 'space_group', ?, ?, 37, ?)")
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(owner.as_str())
            .bind(project.as_str())
            .bind(i64::from(TAINT_SECRET_CONTENT))
            .execute(&mut conn)
            .await
            .unwrap();

        // The only matching thread is in the second chunk.
        let mut ids = vec![ChatThreadId::from_bytes([5; 16]); 200];
        ids.push(thread.clone());
        let mut tx = BackendConn::Sqlite(&mut conn);
        let heads = load_thread_heads_batch_tx(&mut tx, &space, &ids)
            .await
            .unwrap();
        assert_eq!(heads.len(), 1);
        let head = &heads[&thread];
        assert_eq!(head.thread_id, thread);
        assert_eq!(head.kind, ChatThreadKind::SpaceGroup);
        assert_eq!(head.owner, owner);
        assert_eq!(head.project_folder, Some(project));
        assert_eq!(head.head_leaf_seq.get(), 37);
        assert_eq!(head.taint_mask(), TAINT_SECRET_CONTENT);
        let other = SpaceId::from_bytes([6; 16]);
        assert!(
            load_thread_heads_batch_tx(&mut tx, &other, &ids)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn validate_compaction_cut_enforces_hop_cap_and_allows_exact_depth_control() {
        let dir = std::env::temp_dir().join(format!(
            "notarium-compaction-hop-cap-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = DataRoot::new(dir.clone());
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([0x65; 16]),
            root,
        ))
        .await
        .unwrap();

        let owner = PrincipalId::from_bytes([0x65; 16]);
        let scope = store
            .create_space(CreateSpaceSpec {
                space_id: SpaceId::from_bytes([0x65; 16]),
                incarnation: HistoryIncarnation::from_bytes([0x65; 16]),
                root_folder_id: FolderId::from_bytes([0x65; 16]),
                slug: "hop-cap".into(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap()
            .scope;
        let grant = SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([0x65; 16]),
            BTreeMap::from([(scope.space_id.clone(), grant)]),
            true,
        ));
        let ctx = SpaceContext::new(
            auth,
            scope.clone(),
            CallBudget {
                request: RequestId::from_bytes([0x65; 16]),
                remaining: Duration::from_secs(10),
                cancellation: Cancellation::default(),
            },
        )
        .unwrap();

        let thread = ChatThreadId::from_bytes([0x75; 16]);
        store
            .create_chat(
                ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes([0x01; 16]),
                        hash: ContentDigest::from_bytes([0x01; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateChat {
                        thread: thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner.clone(),
                        project_folder: None,
                        title: "Hop cap".into(),
                    },
                },
            )
            .await
            .unwrap();

        // Build a 9-row chain (`e1 -> e2 -> ... -> e9`, 8 parent hops from `e9` to root `e1`).
        let mut parent = ThreadEntrySeq::ZERO;
        let mut first = ThreadEntrySeq::ZERO;
        for step in 1u8..=9 {
            let seq = store
                .append_chat(
                    ctx.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: scope.clone(),
                            actor: owner.clone(),
                            key: CommandKey::from_bytes([step + 1; 16]),
                            hash: ContentDigest::from_bytes([step + 1; 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: AppendChat {
                            thread: thread.clone(),
                            parent,
                            kind: ChatEntryKind::Human,
                            body: ChatInputBody::Text(format!("msg {step}")),
                            referenced_notes: Vec::new(),
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            tainted: false,
                        },
                    },
                )
                .await
                .unwrap()
                .value
                .seq;
            if step == 1 {
                first = seq;
            }
            parent = seq;
        }
        let tip = parent;
        let space_id = scope.space_id.clone();

        // Fallback walk with `max_walk_hops = 7` (< 8 hops to root) MUST fail with `BudgetExceeded`.
        let capped_err = store
            .with_read_tx(|tx| {
                let space_id = space_id.clone();
                let thread = thread.clone();
                Box::pin(async move {
                    let th = load_thread_head_tx(tx, &space_id, &thread).await?;
                    validate_compaction_cut_tx_with_limits(
                        tx,
                        &space_id,
                        &thread,
                        &th,
                        &Preconditions::default(),
                        tip,
                        9,
                        first,
                        None,
                        0,
                        7,
                    )
                    .await
                })
            })
            .await;
        assert!(
            matches!(
                capped_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "fallback walk below chain depth must fail with BudgetExceeded, got {capped_err:?}"
        );

        // Exact-depth control: `max_walk_hops = 8` reaches root (`parent_seq IS NULL`) and succeeds.
        store
            .with_read_tx(|tx| {
                let space_id = space_id.clone();
                let thread = thread.clone();
                Box::pin(async move {
                    let th = load_thread_head_tx(tx, &space_id, &thread).await?;
                    validate_compaction_cut_tx_with_limits(
                        tx,
                        &space_id,
                        &thread,
                        &th,
                        &Preconditions::default(),
                        tip,
                        9,
                        first,
                        None,
                        0,
                        8,
                    )
                    .await
                })
            })
            .await
            .expect("exact-depth fallback walk must succeed");

        // Fast-path control: with `max_fast_candidate_pages = 2`, no fallback walk is needed.
        store
            .with_read_tx(|tx| {
                let space_id = space_id.clone();
                let thread = thread.clone();
                Box::pin(async move {
                    let th = load_thread_head_tx(tx, &space_id, &thread).await?;
                    validate_compaction_cut_tx_with_limits(
                        tx,
                        &space_id,
                        &thread,
                        &th,
                        &Preconditions::default(),
                        tip,
                        9,
                        first,
                        None,
                        2,
                        3,
                    )
                    .await
                })
            })
            .await
            .expect("fast compaction candidate scan must succeed even with low fallback hop cap");

        runtime.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
