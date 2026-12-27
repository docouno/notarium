use super::{PortFuture, ServiceAuthority, SpaceContext, types::*};
use crate::{
    DomainError, classes::ClassifiedMetadata, ids::*, model::*, query::*, receipt::CausalBasis,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceSchemaSnapshot {
    #[serde(deserialize_with = "crate::ports::control::deserialize_required_option")]
    pub revision: Option<RevisionId>,
    pub fields: BTreeMap<String, FieldSchema>,
}

pub trait NoteReadPort: Send + Sync {
    fn resolve_folder_path(
        &self,
        ctx: SpaceContext,
        base: Option<FolderId>,
        path: String,
    ) -> PortFuture<'_, Option<FolderSnapshot>>;
    fn list_child_folders(
        &self,
        ctx: SpaceContext,
        request: ChildFoldersRequest,
    ) -> PortFuture<'_, ChildFolders>;
    /// Returns `true` when `authored_name` matches any of `note`'s own wikilink
    /// keys (live filename slug, live title, frontmatter `slug`/`aliases`, or
    /// `note`'s own historical `note_aliases`), without inspecting other notes.
    fn note_claims_authored_link(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        revision: Option<RevisionId>,
        authored_name: String,
    ) -> PortFuture<'_, bool>;
    fn space_schema(&self, ctx: SpaceContext) -> PortFuture<'_, BTreeMap<String, FieldSchema>> {
        Box::pin(async move { Ok(self.space_schema_snapshot(ctx, None).await?.fields) })
    }
    /// Read either the current field schema (`revision == None`) or an exact
    /// historical schema revision (`revision == Some(rev)`), returning its
    /// revision identity alongside the fields so retries can replay against the
    /// original schema without journaling user content.
    fn space_schema_snapshot(
        &self,
        ctx: SpaceContext,
        revision: Option<RevisionId>,
    ) -> PortFuture<'_, SpaceSchemaSnapshot>;
    fn project_bootstrap_snapshot(
        &self,
        ctx: SpaceContext,
        project: FolderRef,
        children_limit: PageLimit,
    ) -> PortFuture<'_, ProjectBootstrapSnapshot>;
    /// Count visible notes in the selected project's subtree, excluding covers
    /// and Space services. A project grant admits only its exact assignment.
    /// When a bootstrap cut is supplied, reject structure or cover changes with CursorStale.
    fn project_note_counts(
        &self,
        ctx: SpaceContext,
        project: FolderRef,
        causal: crate::receipt::CausalBasis,
        expected_folder_cut: Option<SpaceSeq>,
    ) -> PortFuture<'_, ProjectNoteCounts>;
    fn get_note(&self, ctx: SpaceContext, request: GetNote) -> PortFuture<'_, NoteSnapshot>;
    fn get_note_metadata(
        &self,
        ctx: SpaceContext,
        request: GetNote,
    ) -> PortFuture<'_, NoteMetadataSnapshot>;
    /// Read only the classified facts needed for receipts, preserving input
    /// order and duplicates. Missing, purged or inaccessible notes yield `None`.
    /// The canonical adapter reads the batch in one transaction.
    fn get_note_metadata_batch(
        &self,
        ctx: SpaceContext,
        requests: Vec<GetNote>,
    ) -> PortFuture<'_, Vec<Option<ClassifiedMetadata>>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(requests.len());
            for request in requests {
                match self.get_note_metadata(ctx.clone(), request).await {
                    Ok(meta) => out.push(Some(meta.metadata)),
                    Err(super::PortError::Domain(
                        DomainError::ResourceNotFound | DomainError::AccessDenied,
                    )) => out.push(None),
                    Err(error) => return Err(error),
                }
            }
            Ok(out)
        })
    }
    fn list_notes(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<NoteQuery>,
    ) -> PortFuture<'_, FolderPage>;
    fn recent_activity(
        &self,
        ctx: SpaceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult>;
    fn read_changes(
        &self,
        ctx: SpaceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult>;
}
pub trait NoteWritePort: Send + Sync {
    fn ensure_folder_path(
        &self,
        ctx: SpaceContext,
        request: Mutation<EnsureFolderPath>,
    ) -> PortFuture<'_, EnsuredFolder>;
    fn create_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<CreateNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>>;
    fn create_note_at(
        &self,
        ctx: SpaceContext,
        request: Mutation<CreateNoteAt>,
    ) -> PortFuture<'_, Committed<NotePlacement>>;
    fn replay_create_note_at(
        &self,
        ctx: SpaceContext,
        request: Mutation<CreateNoteAtProof>,
    ) -> PortFuture<'_, Option<Committed<NotePlacement>>>;
    /// Look up the committed destination without applying a mutation. Verify
    /// write authority even when the destination folder is now write-locked.
    fn replay_note_placement_parent(
        &self,
        ctx: SpaceContext,
        request: Mutation<NotePlacementReplayProof>,
    ) -> PortFuture<'_, Option<FolderRef>>;
    fn replay_note_write(
        &self,
        ctx: SpaceContext,
        request: Mutation<NoteWriteProof>,
    ) -> PortFuture<'_, Option<Committed<NoteRevision>>>;
    fn edit_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<EditNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>>;
    fn delete_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<DeleteNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>>;
    fn mint_and_purge(
        &self,
        ctx: SpaceContext,
        request: Mutation<MintAndPurge>,
    ) -> PortFuture<'_, Committed<MintAndPurgeResult>>;
    fn move_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<MoveNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>>;
    fn move_note_to(
        &self,
        ctx: SpaceContext,
        request: Mutation<MoveNoteTo>,
    ) -> PortFuture<'_, Committed<NotePlacement>>;
    fn rename_note(
        &self,
        ctx: SpaceContext,
        request: Mutation<RenameNote>,
    ) -> PortFuture<'_, Committed<NoteRevision>>;
    fn move_folder(
        &self,
        ctx: SpaceContext,
        request: Mutation<MoveFolder>,
    ) -> PortFuture<'_, Committed<FolderRevision>>;
    fn rename_folder(
        &self,
        ctx: SpaceContext,
        request: Mutation<RenameFolder>,
    ) -> PortFuture<'_, Committed<FolderRevision>>;
    fn rename_project(
        &self,
        ctx: SpaceContext,
        request: Mutation<RenameProject>,
    ) -> PortFuture<'_, Committed<FolderRevision>>;
    fn mark_project(
        &self,
        ctx: SpaceContext,
        request: Mutation<MarkProject>,
    ) -> PortFuture<'_, Committed<FolderRevision>>;
    fn set_project_archived(
        &self,
        ctx: SpaceContext,
        request: Mutation<SetProjectArchived>,
    ) -> PortFuture<'_, Committed<FolderRevision>>;
    fn accept_batch(
        &self,
        ctx: SpaceContext,
        request: AcceptBatch,
    ) -> PortFuture<'_, BatchResult<NoteRevision>>;
    fn append_memory(
        &self,
        ctx: SpaceContext,
        request: Mutation<AppendMemory>,
    ) -> PortFuture<'_, Committed<MemoryAppendResult>>;
    fn link(
        &self,
        ctx: SpaceContext,
        request: Mutation<Link>,
    ) -> PortFuture<'_, Committed<NoteRevision>>;
    fn link_many(
        &self,
        ctx: SpaceContext,
        request: LinkBatch,
    ) -> PortFuture<'_, BatchResult<NoteRevision>>;
    /// Resolve the current rollback plan internally. The durable command is
    /// identified by the run, even after a successful rollback changes the plan.
    fn rollback_agent_run_by_id(
        &self,
        ctx: SpaceContext,
        request: Mutation<AgentRunId>,
    ) -> PortFuture<'_, Committed<RollbackResult>>;
    fn accept_external_observation(
        &self,
        ctx: SpaceContext,
        request: Mutation<ExternalObservation>,
    ) -> PortFuture<'_, ExternalObservationResult>;
}
pub trait ChatPort: Send + Sync {
    fn read_chat(&self, ctx: SpaceContext, request: ChatRead) -> PortFuture<'_, ChatBranch>;
    /// A bounded prompt window. A live prefix checkpoint is presented before
    /// its retained original suffix, with its durable sequence unchanged.
    /// Prompt windows omit historical empty human entries, which remain available
    /// through the audit reader.
    fn read_chat_context(&self, ctx: SpaceContext, request: ChatRead)
    -> PortFuture<'_, ChatBranch>;
    /// Read the oldest logical window when the suffix extends beyond a single page.
    fn read_chat_compaction_prefix(
        &self,
        ctx: SpaceContext,
        request: ChatRead,
    ) -> PortFuture<'_, ChatCompactionPrefix>;
    fn read_chat_contents(
        &self,
        ctx: SpaceContext,
        request: ChatContentRead,
    ) -> PortFuture<'_, Vec<HydratedChatEntry>>;
    fn read_chat_proposal(
        &self,
        ctx: SpaceContext,
        request: ChatProposalRead,
    ) -> PortFuture<'_, CanonicalChatProposal>;
    fn create_chat(
        &self,
        ctx: SpaceContext,
        request: Mutation<CreateChat>,
    ) -> PortFuture<'_, Committed<ChatThread>>;
    fn fork_chat(
        &self,
        ctx: SpaceContext,
        request: Mutation<ForkChat>,
    ) -> PortFuture<'_, Committed<ChatThread>>;
    fn append_chat(
        &self,
        ctx: SpaceContext,
        request: Mutation<AppendChat>,
    ) -> PortFuture<'_, Committed<ChatEntry>>;
    fn submit_user_chat_input(
        &self,
        ctx: SpaceContext,
        request: SubmitUserChatInput,
    ) -> PortFuture<'_, SubmitUserChatOutcome>;
    fn lookup_user_chat_input(
        &self,
        ctx: SpaceContext,
        request: &SubmitUserChatInput,
    ) -> PortFuture<'_, Option<SubmitUserChatOutcome>>;
    fn consume_chat_input(
        &self,
        ctx: SpaceContext,
        request: Mutation<ConsumePending>,
    ) -> PortFuture<'_, Committed<ConsumedPending>>;
    fn list_pending_chat_inputs(
        &self,
        ctx: SpaceContext,
        thread: ChatThreadId,
    ) -> PortFuture<'_, Vec<QueuedChatInput>>;
    fn dismiss_chat_input(
        &self,
        ctx: SpaceContext,
        request: DismissPending,
    ) -> PortFuture<'_, bool>;
    fn claim_active_run(
        &self,
        ctx: SpaceContext,
        request: ClaimChatRun,
    ) -> PortFuture<'_, ClaimChatRunOutcome>;
    fn finish_run_if_queue_empty(
        &self,
        ctx: SpaceContext,
        request: ChatRunRequest,
    ) -> PortFuture<'_, ReclaimChatRunOutcome>;
    fn recover_active_run(
        &self,
        ctx: SpaceContext,
        request: ChatRunRequest,
    ) -> PortFuture<'_, ReclaimChatRunOutcome>;
    /// Reclaim a same-generation claim abandoned by the local supervisor after
    /// verifying no live run owns `request.expected_run` in this process.
    fn reclaim_local_abandoned_run(
        &self,
        authority: ServiceAuthority,
        ctx: SpaceContext,
        request: ChatRunRequest,
    ) -> PortFuture<'_, ReclaimChatRunOutcome>;
    fn redact_chat_entry(
        &self,
        ctx: SpaceContext,
        request: Mutation<RedactChatEntry>,
    ) -> PortFuture<'_, Committed<RedactedChat>>;
}
pub trait ViewGraphPort: Send + Sync {
    fn query_view(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<ViewQuery>,
    ) -> PortFuture<'_, ViewResult>;
    fn move_board_card(
        &self,
        ctx: SpaceContext,
        request: Mutation<MoveBoardCard>,
    ) -> PortFuture<'_, Committed<BoardMoveResult>>;
    fn query_graph(&self, ctx: SpaceContext, request: GraphQuery) -> PortFuture<'_, GraphResult>;
}
pub trait LinkReadPort: Send + Sync {
    fn note_links(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        direction: NoteLinkDirection,
        after: Option<NoteLinkCursor>,
        limit: PageLimit,
    ) -> PortFuture<'_, NoteLinkPage>;
    fn chat_backlinks(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        causal: CausalBasis,
    ) -> PortFuture<'_, Vec<ChatBacklink>> {
        Box::pin(async move {
            let limit = PageLimit::new(50).expect("fixed page limit");
            Ok(self
                .chat_backlinks_page(ctx, note, causal, None, limit)
                .await?
                .links)
        })
    }
    fn chat_backlinks_page(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        causal: CausalBasis,
        after: Option<ChatBacklinkCursor>,
        limit: PageLimit,
    ) -> PortFuture<'_, ChatBacklinkPage>;
}
/// Admit ranked note metadata before counting a result or loading its chunks.
/// The final consumer still validates the exact source when disclosing its content.
pub trait SearchRecipient: Send + Sync {
    /// A recipient that supplies only recall framing can skip metadata preflight.
    fn filters_notes(&self) -> bool {
        true
    }
    /// True when `admit` enforces policy beyond the query's structural
    /// placement and class filters, requiring canonical metadata preflight even
    /// when the projection cut matches the live canonical head.
    fn requires_steady_state_preflight(&self) -> bool {
        self.filters_notes()
    }
    fn admit<'a>(&'a self, card: &'a crate::classes::ClassifiedMetadata) -> PortFuture<'a, bool>;
    /// Additional context tokens charged by recall for a delivered chunk.
    fn framing_tokens(&self, _note: &NoteId, _first_chunk: bool) -> u32 {
        0
    }
    /// Context tokens charged by recall for a title-only note with no chunks.
    fn title_only_framing_tokens(&self, note: &NoteId) -> u32 {
        self.framing_tokens(note, true)
    }
    /// Maximum total tokens (chunk + framing) that a single note may consume in
    /// the caller's final recall budget. Used by multi-Space recall so local
    /// per-Space packing never admits notes whose chunks plus framing cannot
    /// fit into the caller's `budgetTokens`.
    fn max_note_tokens(&self) -> Option<u32> {
        None
    }
    /// Non-encrypted document classes the calling model may have observed when
    /// authoring this query. Remote query embedding must cover every class here.
    fn query_source_classes(&self) -> Option<std::collections::BTreeSet<crate::classes::DocClass>> {
        None
    }
    /// Project confinement of the calling model's provider policy when authoring
    /// this query: `Some(Some(project))` when confined to `project`, `Some(None)`
    /// when Space-wide/unconfined, or `None` when not an in-app provider call.
    fn query_source_project(&self) -> Option<Option<FolderRef>> {
        None
    }
}

pub trait SearchPort: Send + Sync {
    fn search(&self, ctx: SpaceContext, request: SearchQuery) -> PortFuture<'_, SearchResult> {
        self.search_for(ctx, request, None)
    }
    fn search_for<'a>(
        &'a self,
        ctx: SpaceContext,
        request: SearchQuery,
        recipient: Option<&'a dyn SearchRecipient>,
    ) -> PortFuture<'a, SearchResult>;
    fn recall(&self, ctx: SpaceContext, request: RecallQuery) -> PortFuture<'_, SearchResult> {
        self.recall_for(ctx, request, None)
    }
    fn recall_for<'a>(
        &'a self,
        ctx: SpaceContext,
        request: RecallQuery,
        recipient: Option<&'a dyn SearchRecipient>,
    ) -> PortFuture<'a, SearchResult>;
}
pub trait ContentJobPort: Send + Sync {
    fn create_job(
        &self,
        ctx: SpaceContext,
        request: Mutation<ContentJobKind>,
    ) -> PortFuture<'_, Committed<ContentJob>>;
    fn get_job(&self, ctx: SpaceContext, job: JobId) -> PortFuture<'_, ContentJob>;
    fn list_jobs(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<JobQuery, JobId>,
    ) -> PortFuture<'_, CursorPage<ContentJob, JobId>>;
    fn cancel_job(
        &self,
        ctx: SpaceContext,
        request: Mutation<CancelJob>,
    ) -> PortFuture<'_, Committed<ContentJob>>;
}
pub trait EnginePort:
    NoteReadPort + NoteWritePort + ChatPort + ViewGraphPort + SearchPort + ContentJobPort
{
}
impl<T: NoteReadPort + NoteWritePort + ChatPort + ViewGraphPort + SearchPort + ContentJobPort>
    EnginePort for T
{
}
