mod checkpoint;

use std::collections::{BTreeSet, HashMap};

use notarium_core::{
    classes::{CanonicalChatContent, ProviderCurrentContent, ProviderOrigin},
    ports::{
        CallBudget, ChatProposalEntryWitness, ChatProposalWitness, ChatProvenance,
        CompletionFinish, ConfirmedChatStep, ConfirmedEffectKind, ProviderToolCall,
    },
};

use super::*;
use crate::{domain::common::CommandDeadline, runtime::SpaceRecord};
use checkpoint::PageReader;
pub(crate) use checkpoint::ProofFoldCache;

pub(super) const MAX_TURN_BYTES: usize = ChatInputBody::MAX_ENTRY_BYTES;
const MAX_TURN_CALLS: usize = 64;

pub(super) fn require_human_text(text: &str) -> Result<(), PortError> {
    if text.is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum BodyFormat {
    Plain = 0,
    Model = 1,
}

impl BodyFormat {
    pub(super) fn db(self) -> i32 {
        self as i32
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct ModelTurn {
    pub(super) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interruption: Option<CompletionFinish>,
    tool_calls: Vec<ProviderToolCall>,
}

pub(super) struct PreparedProposal {
    pub(super) envelope: String,
    pub(super) effect_kind: ConfirmedEffectKind,
    pub(super) envelope_digest: ContentDigest,
}

pub(super) fn prepare(
    input: &mut AppendChat,
) -> Result<(BodyFormat, Option<PreparedProposal>), PortError> {
    if let Some(proof) = &input.provenance {
        if proof.origins.len() > ChatProvenance::MAX_ORIGINS
            || proof.projects.len() > notarium_core::ports::MAX_PROVIDER_SECONDARY_PROJECTS
        {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        if !matches!(
            input.kind,
            ChatEntryKind::Model | ChatEntryKind::Tool { .. } | ChatEntryKind::Compaction
        ) || (proof.compacts_through.is_some() && input.kind != ChatEntryKind::Compaction)
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
    }
    if input.interruption.is_some_and(|reason| {
        reason.interruption().is_none()
            || input.kind != ChatEntryKind::Model
            || !input.tool_calls.is_empty()
    }) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if !input.tool_calls.is_empty() && input.kind != ChatEntryKind::Model {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if let Some(envelope) = input.proposed_diff.take() {
        let Some(effect_kind) = input.proposed_effect.take() else {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        };
        if !matches!(input.kind, ChatEntryKind::Tool { .. })
            || !input.tainted
            || input.provenance.is_none()
            || envelope.is_empty()
            || envelope.len() > MAX_TURN_BYTES
            || envelope.contains('\0')
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let ChatInputBody::Text(text) = &input.body;
        if text.contains('\0') {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        if text.len() > MAX_TURN_BYTES {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let envelope_digest =
            ContentDigest::from_bytes(*blake3::hash(envelope.as_bytes()).as_bytes());
        return Ok((
            BodyFormat::Plain,
            Some(PreparedProposal {
                envelope,
                effect_kind,
                envelope_digest,
            }),
        ));
    }
    if input.proposed_effect.is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let ChatInputBody::Text(text) = &input.body;
    if input.kind == ChatEntryKind::Model
        && (input.interruption.is_some() || !input.tool_calls.is_empty() || text.contains('\0'))
    {
        let mut ids = BTreeSet::new();
        if input.tool_calls.len() > MAX_TURN_CALLS
            || input.tool_calls.iter().any(|call| {
                CommandKey::parse(call.id.as_str()).is_err() || !ids.insert(call.id.as_str())
            })
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        if text.len() > MAX_TURN_BYTES {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let turn = ModelTurn {
            text: text.clone(),
            interruption: input.interruption,
            tool_calls: std::mem::take(&mut input.tool_calls),
        };
        let format = encode_bounded(input, &turn, BodyFormat::Model, "encode_chat_model_turn")?;
        return Ok((format, None));
    }
    if text.contains('\0') {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok((BodyFormat::Plain, None))
}

struct BoundedByteWriter {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl std::io::Write for BoundedByteWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "structured chat turn exceeded byte limit",
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encode_bounded<T: Serialize>(
    input: &mut AppendChat,
    payload: &T,
    format: BodyFormat,
    error_code: &'static str,
) -> Result<BodyFormat, PortError> {
    let mut writer = BoundedByteWriter {
        buf: Vec::with_capacity(256.min(MAX_TURN_BYTES)),
        limit: MAX_TURN_BYTES,
        exceeded: false,
    };
    if let Err(error) = serde_json::to_writer(&mut writer, payload) {
        if writer.exceeded {
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        return Err(internal_not_committed(error_code, error.to_string()));
    }
    let body = String::from_utf8(writer.buf)
        .map_err(|error| internal_not_committed(error_code, error.to_string()))?;
    input.body = ChatInputBody::Text(body);
    Ok(format)
}

pub(super) fn proof_json(proof: Option<&ChatProvenance>) -> Result<Option<String>, PortError> {
    proof
        .map(|proof| {
            let value = serde_json::to_string(proof)
                .map_err(|error| internal_not_committed("encode_chat_proof", error.to_string()))?;
            if value.len() > ChatProvenance::MAX_BYTES {
                return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
            }
            Ok(value)
        })
        .transpose()
}

pub(super) fn authorize_recorded_sources(
    thread: &ChatThreadId,
    parent: ThreadEntrySeq,
    space: &SpaceId,
    auth: &EngineAuthContext,
    proof: &ChatProvenance,
) -> Result<(), PortError> {
    for source in &proof.origins {
        if let ProviderOrigin::Chat {
            space: source_space,
            thread: source_thread,
            entry,
            ..
        } = source
            && (source_space != space || source_thread != thread || *entry > parent)
        {
            return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
        }
    }
    for source_space in proof
        .origins
        .iter()
        .filter_map(ProviderOrigin::space_id)
        .chain(proof.projects.iter().map(|folder| &folder.space_id))
    {
        if auth
            .spaces()
            .get(source_space)
            .is_none_or(|g| g.read_classes.is_empty())
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        if source_space != space && !auth.is_instance_space(source_space) {
            auth.taint().mark_external_read();
        }
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
pub(super) struct PayloadRow {
    pub(super) entry_seq: i64,
    pub(super) parent_seq: Option<i64>,
    pub(super) revision_id: String,
    pub(super) kind: String,
    pub(super) author_id: String,
    pub(super) agent_run_id: Option<String>,
    pub(super) tool_call_id: Option<String>,
    pub(super) inline_text: Option<String>,
    pub(super) payload_blake3: Option<Vec<u8>>,
    pub(super) ext_space_tainted: i32,
    pub(super) body_format: i32,
    pub(super) provenance_json: Option<String>,
}

impl PayloadRow {
    fn seq(&self) -> Result<ThreadEntrySeq, PortError> {
        queue::seq_from_db(self.entry_seq)
    }

    fn digest(&self) -> Result<ContentDigest, PortError> {
        if let Some(bytes) = &self.payload_blake3 {
            return Ok(ContentDigest::from_bytes(
                bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| internal_not_committed("chat_body_digest", "digest length"))?,
            ));
        }
        let text = self
            .inline_text
            .as_ref()
            .ok_or(DomainError::ResourceNotFound)?;
        Ok(ContentDigest::from_bytes(
            *blake3::hash(text.as_bytes()).as_bytes(),
        ))
    }

    fn provenance(&self, redaction_epoch: i64) -> Result<Option<ChatProvenance>, PortError> {
        decode_proof(self.provenance_json.as_deref(), redaction_epoch)
    }

    fn group_author(
        &self,
        auth: &EngineAuthContext,
        thread: &ThreadHeadRow,
    ) -> Result<Option<PrincipalId>, PortError> {
        if thread.kind != ChatThreadKind::SpaceGroup
            || self.kind != "human"
            || self.author_id == auth.principal().as_str()
        {
            return Ok(None);
        }
        Ok(Some(PrincipalId::parse(&self.author_id)?))
    }

    fn is_redacted(&self) -> bool {
        self.kind == "redacted"
    }
}

// Keep direct fields at the top level for existing readers. Deserializing
// serde(flatten) buffers every origin and digest even for a plain legacy row.
#[derive(Serialize, Deserialize)]
struct StoredProvenance {
    origins: Vec<ProviderOrigin>,
    projects: Vec<notarium_core::model::FolderRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compacts_through: Option<ThreadEntrySeq>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folded: Option<ChatProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    folded_epoch: Option<i64>,
}

pub(super) fn decode_proof(
    raw: Option<&str>,
    thread_redaction_epoch: i64,
) -> Result<Option<ChatProvenance>, PortError> {
    raw.map(|raw| {
        let value: StoredProvenance = serde_json::from_str(raw)
            .map_err(|e| internal_not_committed("decode_chat_proof", e.to_string()))?;
        let folded = value
            .folded
            .filter(|_| value.folded_epoch.unwrap_or(0) == thread_redaction_epoch);
        Ok(folded.unwrap_or(ChatProvenance {
            origins: value.origins,
            projects: value.projects,
            compacts_through: value.compacts_through,
        }))
    })
    .transpose()
}

/// The revision CAS makes the read cut valid through insertion. Requests without
/// this precondition keep their direct proof. Their reader can still fold it.
pub(super) async fn prepare_proof(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    request: &Mutation<AppendChat>,
    direct_json: Option<String>,
) -> Result<Option<String>, PortError> {
    let (Some(proof), Some(expected)) =
        (&request.input.provenance, &request.preconditions.revision)
    else {
        return Ok(direct_json);
    };
    if !proof
        .origins
        .iter()
        .any(|origin| matches!(origin, ProviderOrigin::Chat { .. }))
    {
        return Ok(direct_json);
    }
    let deadline = CommandDeadline::start(&ctx.budget, "prepare_chat_proof");
    let expected = expected.clone();
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let id = request.input.thread.clone();
    let parent = request.input.parent;
    let cut = store
        .with_read_tx_budget(Some(&ctx.budget), move |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                scope.check(&space.scope)?;
                let thread = load_thread_head_tx(tx, &scope.space_id, &id).await?;
                authorize_thread_mutation(&auth, &space.space, &thread, false)?;
                if thread.head_rev_id != expected {
                    // The writer owns CAS and replay, including concurrent duplicate appends.
                    return Ok(None);
                }
                let tainted = read_leaf_taint(tx, &scope.space_id, &id, parent).await?
                    || auth.taint().is_tainted();
                authorize_thread_mutation(&auth, &space.space, &thread, tainted)?;
                Ok(Some((thread, tainted)))
            })
        })
        .await?;
    let Some((thread, tainted)) = cut else {
        return Ok(direct_json);
    };
    #[cfg(feature = "test-support")]
    super::preparation_test::pause().await;
    let reader = PageReader::PrepareAppend(store, &ctx.budget, deadline);
    let Some(folded) = checkpoint::fold(
        reader,
        ctx.scope(),
        &thread,
        None,
        parent,
        tainted,
        proof,
        None,
    )
    .await?
    else {
        return Ok(direct_json);
    };
    let proof = proof.clone();
    serde_json::to_string(&StoredProvenance {
        origins: proof.origins,
        projects: proof.projects,
        compacts_through: proof.compacts_through,
        folded: Some(folded),
        folded_epoch: Some(thread.redaction_epoch),
    })
    .map(Some)
    .map_err(|e| internal_not_committed("encode_folded_chat_proof", e.to_string()))
}

/// Direct proofs from earlier versions or a redaction are resolved at the read
/// cut. This only changes the in-memory row returned to the caller.
async fn fold_stored_proof(
    reader: PageReader<'_, '_>,
    scope: &HistoryScope,
    thread: &ThreadHeadRow,
    row: &mut PayloadRow,
    memo: Option<&mut ProofFoldCache>,
) -> Result<(), PortError> {
    if let Some(parent) = row.parent_seq
        && let Some(proof) = row.provenance(thread.redaction_epoch)?
        && let Some(folded) = checkpoint::fold(
            reader,
            scope,
            thread,
            Some((row.seq()?, row.digest()?)),
            queue::seq_from_db(parent)?,
            row.ext_space_tainted != 0,
            &proof,
            memo,
        )
        .await?
    {
        row.provenance_json = proof_json(Some(&folded))?;
    }
    Ok(())
}

pub(super) async fn checkpoint_boundary(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    thread: &ChatThread,
    checkpoint: ThreadEntrySeq,
) -> Result<Option<ThreadEntrySeq>, PortError> {
    let budget = ctx.budget.clone();
    let ctx = ctx.clone();
    let thread = thread.clone();
    store
        .with_read_tx_budget(Some(&budget), move |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                ctx.check_current(&space.scope)?;
                let head = load_thread_head_tx(tx, &space.scope.space_id, &thread.id).await?;
                if head.head_rev_id != thread.revision {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                let row = load_payload(tx, &space.scope.space_id, &thread.id, checkpoint).await?;
                if row.kind != "compaction" {
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }
                ctx.auth().authorize_chat_thread_read(
                    &space.space,
                    &thread.id,
                    head.kind,
                    &head.owner,
                    head.project_folder.as_ref(),
                    row.ext_space_tainted != 0,
                )?;
                Ok(row
                    .provenance(head.redaction_epoch)?
                    .and_then(|proof| proof.compacts_through))
            })
        })
        .await
}

fn transcript(
    auth: &EngineAuthContext,
    space: &Space,
    thread: &ThreadHeadRow,
    row: &PayloadRow,
    text: String,
) -> Result<CanonicalChatContent, PortError> {
    let mut content = CanonicalChatContent::from_canonical(
        space.clone(),
        thread.thread_id.clone(),
        row.seq()?,
        row.ext_space_tainted != 0,
        text,
        row.digest()?,
        thread.project_folder.clone(),
    );
    content = content.with_provenance(row.provenance(thread.redaction_epoch)?);
    if let Some(author) = row.group_author(auth, thread)? {
        content = content.with_group_author(author);
    }
    Ok(content)
}

pub(crate) struct ChatSource {
    space: SpaceRecord,
    thread: ThreadHeadRow,
    row: PayloadRow,
}

/// Load the source and its authorization facts at a single cut. Legacy proof
/// traversal can then use short snapshots tied to that exact thread revision.
pub(crate) async fn chat_source_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    thread_id: &ChatThreadId,
    entry: ThreadEntrySeq,
) -> Result<ChatSource, PortError> {
    let thread = load_thread_head_tx(tx, &space.scope.space_id, thread_id).await?;
    auth.can_view_chat_thread(
        &space.space,
        thread_id,
        thread.kind,
        &thread.owner,
        thread.project_folder.as_ref(),
        false,
    )?;
    let row = load_payload(tx, &space.scope.space_id, thread_id, entry).await?;
    if row.is_redacted() {
        return Err(DomainError::ResourceNotFound.into());
    }
    auth.authorize_chat_thread_read(
        &space.space,
        thread_id,
        thread.kind,
        &thread.owner,
        thread.project_folder.as_ref(),
        row.ext_space_tainted != 0,
    )?;
    Ok(ChatSource {
        space: space.clone(),
        thread,
        row,
    })
}

impl ChatSource {
    pub(crate) async fn discover(
        self,
        store: &CanonicalStore,
        auth: &EngineAuthContext,
        budget: &CallBudget,
        deadline: CommandDeadline,
        memo: &mut ProofFoldCache,
    ) -> Result<ProviderCurrentContent, PortError> {
        self.current(
            PageReader::Snapshots(store, budget, deadline),
            auth,
            Some(memo),
        )
        .await
    }

    async fn current(
        mut self,
        reader: PageReader<'_, '_>,
        auth: &EngineAuthContext,
        memo: Option<&mut ProofFoldCache>,
    ) -> Result<ProviderCurrentContent, PortError> {
        let Self { space, thread, row } = &mut self;
        fold_stored_proof(reader, &space.scope, thread, row, memo).await?;
        let provenance = row.provenance(thread.redaction_epoch)?;
        if row.kind != "human" && provenance.is_none() {
            return Err(DomainError::validation(ValidationReason::ClassEgressForbidden).into());
        }
        Ok(ProviderCurrentContent::Chat {
            space: space.space.clone(),
            thread: thread.thread_id.clone(),
            entry: row.seq()?,
            digest: row.digest()?,
            project: thread.project_folder.clone(),
            lifecycle: Lifecycle::Active,
            tainted: row.ext_space_tainted != 0,
            group_author: row.group_author(auth, thread)?,
            provenance,
        })
    }
}

pub(crate) async fn load_current_chat_for_egress_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    thread_id: &ChatThreadId,
    entry: ThreadEntrySeq,
    memo: &mut ProofFoldCache,
) -> Result<ProviderCurrentContent, PortError> {
    let source = chat_source_tx(tx, auth, space, thread_id, entry).await?;
    source
        .current(PageReader::Pinned(tx), auth, Some(memo))
        .await
}

const MAX_CHAT_READ_HYDRATE_BYTES: usize = 16 * 1024 * 1024;

pub(super) async fn hydrate_body(
    store: &CanonicalStore,
    scope: &HistoryScope,
    inline: Option<String>,
    digest: Option<Vec<u8>>,
    budget: &CallBudget,
    started: tokio::time::Instant,
    max_bytes: u64,
) -> Result<String, PortError> {
    if let Some(inline) = inline {
        if inline.len() as u64 > max_bytes {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        return Ok(inline);
    }
    let digest: [u8; 32] = digest
        .ok_or(DomainError::ResourceNotFound)?
        .try_into()
        .map_err(|_| internal_not_committed("chat_body_digest", "digest length"))?;
    let mut remaining = budget.clone();
    remaining.remaining = remaining.remaining.saturating_sub(started.elapsed());
    let deadline = crate::domain::common::CommandDeadline::start(&remaining, "hydrate_chat_body");
    let raw = deadline
        .prepare_read(&remaining, || {
            store.read_verified_blob_bounded(
                scope,
                ContentDigest::from_bytes(digest),
                Some(&remaining),
                max_bytes,
            )
        })
        .await?;
    String::from_utf8(raw).map_err(|_| internal_not_committed("chat_body_utf8", "invalid UTF-8"))
}

fn decode_model(text: &str) -> Result<ModelTurn, PortError> {
    serde_json::from_str(text)
        .map_err(|error| internal_not_committed("decode_chat_model", error.to_string()))
}

/// Decode the durable body before exposing transcript or search text.
pub(super) fn decode_turn(format: i32, kind: &str, body: String) -> Result<ModelTurn, PortError> {
    let text = match (format, kind) {
        (0, _) => body,
        (1, "model") => return decode_model(&body),
        _ => {
            return Err(internal_not_committed(
                "chat_body_format",
                "wrong chat payload format",
            ));
        }
    };
    Ok(ModelTurn {
        text,
        tool_calls: Vec::new(),
        interruption: None,
    })
}

pub(super) async fn read_chat_contents(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: ChatContentRead,
) -> Result<Vec<HydratedChatEntry>, PortError> {
    if request.entries.len() > 200 {
        return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
    }
    let budget = ctx.budget.clone();
    let started = tokio::time::Instant::now();
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let deadline = CommandDeadline::start(&budget, "hydrate_chat_proof");
    let (space, thread, payloads) = store
        .with_read_tx_budget(Some(&budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                let thread = load_thread_head_tx(tx, &scope.space_id, &request.thread).await?;
                auth.can_view_chat_thread(
                    &space.space,
                    &request.thread,
                    thread.kind,
                    &thread.owner,
                    thread.project_folder.as_ref(),
                    false,
                )?;
                let tainted =
                    read_leaf_taint(tx, &scope.space_id, &request.thread, request.leaf).await?;
                auth.authorize_chat_thread_read(
                    &space.space,
                    &request.thread,
                    thread.kind,
                    &thread.owner,
                    thread.project_folder.as_ref(),
                    tainted,
                )?;
                let payloads = load_branch_payloads(tx, &scope.space_id, &request).await?;
                Ok((space, thread, payloads))
            })
        })
        .await?;
    hydrate_payloads(
        store,
        ctx.auth(),
        &space,
        &thread,
        payloads,
        &budget,
        started,
        deadline,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn hydrate_payloads(
    store: &CanonicalStore,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    thread: &ThreadHeadRow,
    payloads: Vec<PayloadRow>,
    budget: &CallBudget,
    started: tokio::time::Instant,
    deadline: CommandDeadline,
) -> Result<Vec<HydratedChatEntry>, PortError> {
    let (results, _) = hydrate_payloads_bounded(
        store, auth, space, thread, payloads, budget, started, deadline, None,
    )
    .await?;
    Ok(results)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn hydrate_payloads_bounded(
    store: &CanonicalStore,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    thread: &ThreadHeadRow,
    payloads: Vec<PayloadRow>,
    budget: &CallBudget,
    started: tokio::time::Instant,
    deadline: CommandDeadline,
    max_bytes: Option<usize>,
) -> Result<(Vec<HydratedChatEntry>, Option<usize>), PortError> {
    let mut results = Vec::with_capacity(payloads.len().min(64));
    let mut memo = ProofFoldCache::new();
    let mut hydrated_bytes = 0usize;
    let mut prev_group_non_cp = false;
    let mut has_valid_cut = false;
    let mut in_model_group = false;
    let mut truncated_len: Option<usize> = None;
    for (idx, mut row) in payloads.into_iter().enumerate() {
        if let Some(limit) = max_bytes
            && hydrated_bytes >= limit
            && results.len() >= 2
        {
            let next_starts_non_tool_group =
                matches!(row.kind.as_str(), "human" | "model" | "compaction");
            let hard_cap = limit.saturating_add(2 * 1024 * 1024);
            let can_cut_here = (has_valid_cut && next_starts_non_tool_group)
                || (hydrated_bytes >= hard_cap && (next_starts_non_tool_group || !in_model_group));
            if can_cut_here {
                truncated_len = Some(idx);
                break;
            }
        }
        let seq = row.seq()?;
        let kind_str = row.kind.clone();
        if row.kind == "redacted" {
            continue;
        }
        let reader = PageReader::Snapshots(store, budget, deadline);
        fold_stored_proof(reader, &space.scope, thread, &mut row, Some(&mut memo)).await?;
        let decode_cap = match max_bytes {
            Some(limit) => limit.saturating_add(2 * 1024 * 1024),
            None => MAX_CHAT_READ_HYDRATE_BYTES,
        }
        .saturating_sub(hydrated_bytes) as u64;
        let body = match hydrate_body(
            store,
            &space.scope,
            row.inline_text.clone(),
            row.payload_blake3.clone(),
            budget,
            started,
            decode_cap,
        )
        .await
        {
            Ok(body) => body,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
                    && max_bytes.is_some()
                    && results.len() >= 2 =>
            {
                let next_starts_non_tool_group =
                    matches!(row.kind.as_str(), "human" | "model" | "compaction");
                if next_starts_non_tool_group || !in_model_group {
                    truncated_len = Some(idx);
                    break;
                }
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
            Err(err) => return Err(err),
        };
        hydrated_bytes = hydrated_bytes.saturating_add(body.len());
        let ModelTurn {
            text,
            tool_calls,
            interruption,
        } = decode_turn(row.body_format, &row.kind, body)?;
        let content = transcript(auth, &space.space, thread, &row, text)?;
        results.push(HydratedChatEntry {
            seq,
            content,
            interruption,
            tool_calls,
        });
        match kind_str.as_str() {
            "human" => {
                if prev_group_non_cp {
                    has_valid_cut = true;
                }
                prev_group_non_cp = true;
                in_model_group = false;
            }
            "model" => {
                if prev_group_non_cp {
                    has_valid_cut = true;
                }
                prev_group_non_cp = true;
                in_model_group = true;
            }
            "compaction" => {
                if prev_group_non_cp {
                    has_valid_cut = true;
                }
                prev_group_non_cp = false;
                in_model_group = false;
            }
            "tool" if !in_model_group => {
                prev_group_non_cp = true;
            }
            _ => {}
        }
    }
    deadline.remaining(budget)?;
    Ok((results, truncated_len))
}

struct StoredProposalMeta {
    model_entry_seq: ThreadEntrySeq,
    call_id: CommandKey,
    effect_kind: ConfirmedEffectKind,
    envelope_digest: ContentDigest,
}

struct StoredProposalRow {
    meta: StoredProposalMeta,
    envelope_json: String,
}

fn parse_proposal_meta(
    model_entry_seq: i64,
    call_id: &str,
    effect_kind: &str,
    envelope_blake3: Vec<u8>,
) -> Result<StoredProposalMeta, PortError> {
    let model_entry_seq = queue::seq_from_db(model_entry_seq)?;
    let call_id = CommandKey::parse(call_id)
        .map_err(|_| internal_not_committed("corrupt_proposal_call_id", "invalid call_id"))?;
    let effect_kind = ConfirmedEffectKind::from_db_str(effect_kind)
        .ok_or_else(|| internal_not_committed("corrupt_proposal_effect", "invalid effect_kind"))?;
    let digest: [u8; 32] = envelope_blake3
        .try_into()
        .map_err(|_| internal_not_committed("corrupt_proposal_digest", "digest != 32B"))?;
    Ok(StoredProposalMeta {
        model_entry_seq,
        call_id,
        effect_kind,
        envelope_digest: ContentDigest::from_bytes(digest),
    })
}

pub(super) async fn find_proposal_model_entry_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    parent_opt: Option<ThreadEntrySeq>,
    author: &PrincipalId,
    run_opt: Option<&AgentRunId>,
) -> Result<ThreadEntrySeq, PortError> {
    let Some(expected_run) = run_opt.map(AgentRunId::as_str) else {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    };
    type ProposalParentRow = (Option<i64>, String, i32, String, Option<String>);
    let mut cursor = parent_opt;
    for _ in 0..MAX_TURN_CALLS {
        let Some(seq) = cursor else {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        };
        let row: Option<ProposalParentRow> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(
                "SELECT parent_seq,
                        CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                        body_format, author_id, agent_run_id
                 FROM chat_entries
                 WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(seq.get() as i64)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_proposal_model", err.to_string()))?,
            BackendConn::Postgres(conn) => sqlx::query_as(
                "SELECT parent_seq,
                        CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                        body_format, author_id, agent_run_id
                 FROM chat_entries
                 WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(seq.get() as i64)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_proposal_model", err))?,
        };
        let Some((next_parent, kind, body_format, row_author, row_run)) = row else {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        };
        if row_author != author.as_str() || row_run.as_deref() != Some(expected_run) {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        if kind == "model" && body_format == BodyFormat::Model.db() {
            return Ok(seq);
        }
        if kind != "tool" {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        cursor = next_parent.map(queue::seq_from_db).transpose()?;
    }
    Err(DomainError::validation(ValidationReason::InvalidState).into())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn insert_chat_proposal_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    entry_seq: ThreadEntrySeq,
    model_entry_seq: ThreadEntrySeq,
    call_id: &str,
    proposal: &PreparedProposal,
    created_space_seq: SpaceSeq,
) -> Result<(), PortError> {
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO chat_proposals (
                     space_id, thread_id, entry_seq, model_entry_seq, call_id,
                     effect_kind, envelope_json, envelope_blake3, created_space_seq
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(entry_seq.get() as i64)
            .bind(model_entry_seq.get() as i64)
            .bind(call_id)
            .bind(proposal.effect_kind.as_db_str())
            .bind(proposal.envelope.as_str())
            .bind(proposal.envelope_digest.as_bytes().as_slice())
            .bind(created_space_seq.get() as i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_proposal", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO chat_proposals (
                     space_id, thread_id, entry_seq, model_entry_seq, call_id,
                     effect_kind, envelope_json, envelope_blake3, created_space_seq
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(entry_seq.get() as i64)
            .bind(model_entry_seq.get() as i64)
            .bind(call_id)
            .bind(proposal.effect_kind.as_db_str())
            .bind(proposal.envelope.as_str())
            .bind(proposal.envelope_digest.as_bytes().as_slice())
            .bind(created_space_seq.get() as i64)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_proposal", err.to_string()))?;
        }
    }
    Ok(())
}

pub(super) async fn clear_chat_proposals_for_redaction_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    redacted_seq: i64,
    redacted_kind: &str,
) -> Result<(), PortError> {
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "DELETE FROM chat_proposals
                 WHERE space_id = ? AND thread_id = ?
                   AND (entry_seq = ? OR model_entry_seq = ?)",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(redacted_seq)
            .bind(redacted_seq)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_delete_proposals", err.to_string()))?;
            if redacted_kind == "tool" {
                sqlx::query(
                    "WITH RECURSIVE desc_tools(entry_seq, depth) AS (
                         SELECT entry_seq, 1
                         FROM chat_entries
                         WHERE space_id = ? AND thread_id = ? AND parent_seq = ? AND kind = 'tool'
                         UNION ALL
                         SELECT e.entry_seq, d.depth + 1
                         FROM desc_tools d
                         JOIN chat_entries e
                           ON e.space_id = ? AND e.thread_id = ? AND e.parent_seq = d.entry_seq
                         WHERE e.kind = 'tool' AND d.depth < 64
                     )
                     DELETE FROM chat_proposals
                     WHERE space_id = ? AND thread_id = ?
                       AND model_entry_seq < ?
                       AND entry_seq IN (SELECT entry_seq FROM desc_tools)",
                )
                .bind(space.as_str())
                .bind(thread.as_str())
                .bind(redacted_seq)
                .bind(space.as_str())
                .bind(thread.as_str())
                .bind(space.as_str())
                .bind(thread.as_str())
                .bind(redacted_seq)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_delete_desc_proposals", err.to_string())
                })?;
            }
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "DELETE FROM chat_proposals
                 WHERE space_id = $1 AND thread_id = $2
                   AND (entry_seq = $3 OR model_entry_seq = $3)",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(redacted_seq)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_delete_proposals", err.to_string()))?;
            if redacted_kind == "tool" {
                sqlx::query(
                    "WITH RECURSIVE desc_tools(entry_seq, depth) AS (
                         SELECT entry_seq, 1
                         FROM chat_entries
                         WHERE space_id = $1 AND thread_id = $2 AND parent_seq = $3 AND kind = 'tool'
                         UNION ALL
                         SELECT e.entry_seq, d.depth + 1
                         FROM desc_tools d
                         JOIN chat_entries e
                           ON e.space_id = $1 AND e.thread_id = $2 AND e.parent_seq = d.entry_seq
                         WHERE e.kind = 'tool' AND d.depth < 64
                     )
                     DELETE FROM chat_proposals
                     WHERE space_id = $1 AND thread_id = $2
                       AND model_entry_seq < $3
                       AND entry_seq IN (SELECT entry_seq FROM desc_tools)",
                )
                .bind(space.as_str())
                .bind(thread.as_str())
                .bind(redacted_seq)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_delete_desc_proposals", err.to_string())
                })?;
            }
        }
    }
    Ok(())
}

async fn load_proposal_row_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    entry: ThreadEntrySeq,
) -> Result<StoredProposalRow, PortError> {
    let row: Option<(i64, String, String, String, Vec<u8>)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT model_entry_seq, call_id, effect_kind, envelope_json, envelope_blake3
             FROM chat_proposals
             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
        )
        .bind(space.as_str())
        .bind(thread.as_str())
        .bind(entry.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_load_proposal", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT model_entry_seq, call_id, effect_kind, envelope_json, envelope_blake3
             FROM chat_proposals
             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
        )
        .bind(space.as_str())
        .bind(thread.as_str())
        .bind(entry.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_load_proposal", err))?,
    };
    let Some((model_entry_seq, call_id, effect_kind, envelope_json, envelope_blake3)) = row else {
        return Err(DomainError::ResourceNotFound.into());
    };
    let meta = parse_proposal_meta(model_entry_seq, &call_id, &effect_kind, envelope_blake3)?;
    Ok(StoredProposalRow {
        meta,
        envelope_json,
    })
}

async fn load_proposal_meta_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    entry: ThreadEntrySeq,
) -> Result<StoredProposalMeta, PortError> {
    let row: Option<(i64, String, String, Vec<u8>)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT model_entry_seq, call_id, effect_kind, envelope_blake3
             FROM chat_proposals
             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
        )
        .bind(space.as_str())
        .bind(thread.as_str())
        .bind(entry.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_load_proposal_meta", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT model_entry_seq, call_id, effect_kind, envelope_blake3
             FROM chat_proposals
             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
        )
        .bind(space.as_str())
        .bind(thread.as_str())
        .bind(entry.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_load_proposal_meta", err))?,
    };
    let Some((model_entry_seq, call_id, effect_kind, envelope_blake3)) = row else {
        return Err(DomainError::ResourceNotFound.into());
    };
    parse_proposal_meta(model_entry_seq, &call_id, &effect_kind, envelope_blake3)
}

/// Exact read for human approval. This method returns an attestation for the
/// action that existed at the read cut. A writer must validate it at commit.
pub(super) async fn read_chat_proposal(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: ChatProposalRead,
) -> Result<CanonicalChatProposal, PortError> {
    let auth = ctx.auth();
    auth.authorize_proposal_read()?;
    let budget = ctx.budget.clone();
    let started = tokio::time::Instant::now();
    let scope = ctx.scope().clone();
    let writer_auth = auth.clone();
    let (space, thread, proposal, tool, model) = store
        .with_read_tx_budget(Some(&budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                let thread = load_thread_head_tx(tx, &scope.space_id, &request.thread).await?;
                if thread.kind != ChatThreadKind::Personal
                    || space.space.kind != SpaceKind::Personal
                    || space.owner != *writer_auth.principal()
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                writer_auth.authorize_chat_thread_read(
                    &space.space,
                    &request.thread,
                    thread.kind,
                    &thread.owner,
                    thread.project_folder.as_ref(),
                    true,
                )?;
                let proposal =
                    load_proposal_row_tx(tx, &scope.space_id, &request.thread, request.entry)
                        .await?;
                let tool =
                    load_payload(tx, &scope.space_id, &request.thread, request.entry).await?;
                let model = load_payload(
                    tx,
                    &scope.space_id,
                    &request.thread,
                    proposal.meta.model_entry_seq,
                )
                .await?;
                if tool.kind != "tool"
                    || tool.body_format != BodyFormat::Plain.db()
                    || tool.tool_call_id.as_deref() != Some(proposal.meta.call_id.as_str())
                    || tool.ext_space_tainted == 0
                    || tool.agent_run_id.is_none()
                    || tool.author_id != thread.owner.as_str()
                    || tool.provenance_json.is_none()
                    || model.kind != "model"
                    || model.body_format != BodyFormat::Model.db()
                    || model.author_id != tool.author_id
                    || model.agent_run_id != tool.agent_run_id
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                Ok((space, thread, proposal, tool, model))
            })
        })
        .await?;

    let computed_digest =
        ContentDigest::from_bytes(*blake3::hash(proposal.envelope_json.as_bytes()).as_bytes());
    if computed_digest != proposal.meta.envelope_digest {
        return Err(internal_not_committed(
            "corrupt_proposal_digest",
            "proposal envelope digest mismatch",
        ));
    }

    let raw_model = hydrate_body(
        store,
        &space.scope,
        model.inline_text.clone(),
        model.payload_blake3.clone(),
        &budget,
        started,
        MAX_TURN_BYTES as u64,
    )
    .await?;
    let call_id = proposal.meta.call_id;
    let turn = decode_model(&raw_model)?;
    let tool_name = turn
        .tool_calls
        .into_iter()
        .find(|call| call.id.as_str() == call_id.as_str())
        .ok_or(DomainError::ResourceNotFound)?
        .name;
    let text = hydrate_body(
        store,
        &space.scope,
        tool.inline_text.clone(),
        tool.payload_blake3.clone(),
        &budget,
        started,
        MAX_TURN_BYTES as u64,
    )
    .await?;
    let content = transcript(ctx.auth(), &space.space, &thread, &tool, text)?;
    let witness = ChatProposalWitness::attest_canonical(
        space.scope.clone(),
        ctx.auth(),
        thread.thread_id,
        call_id,
        tool_name,
        proposal.meta.effect_kind,
        proposal.meta.envelope_digest,
        proposal_entry(&model)?,
        proposal_entry(&tool)?,
    )?;
    Ok(CanonicalChatProposal::from_canonical(
        content,
        proposal.envelope_json,
        witness,
    ))
}

fn proposal_entry(row: &PayloadRow) -> Result<ChatProposalEntryWitness, PortError> {
    Ok(ChatProposalEntryWitness {
        seq: row.seq()?,
        revision: RevisionId::parse(&row.revision_id)?,
        digest: row.digest()?,
    })
}

/// Validate only the exact committed authority, without reopening the tainted
/// transcript, consulting a provider, or staging any content.
pub(crate) async fn verify_confirmed_chat_step_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    target: &HistoryScope,
    step: &ConfirmedChatStep,
    kind: &str,
    committing: bool,
) -> Result<(), PortError> {
    let witness = step.witness();
    target.check(&step.identity().scope)?;
    witness.authorize_writer(auth)?;
    if !witness.effect_kind().allows_canonical_command(kind) {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }

    let source = witness.source();
    if committing
        && source.space_id != target.space_id
        && let BackendConn::Postgres(conn) = tx
    {
        // Same-Space writes already hold the canonical writer's row lock.
        // Source locking conflicts with redaction/archival but never waits
        // behind an unrelated batch that may itself need our target Space.
        let locked = sqlx::query_scalar::<_, i32>(
            "SELECT 1 FROM spaces WHERE space_id = $1 FOR SHARE NOWAIT",
        )
        .bind(source.space_id.as_str())
        .fetch_optional(&mut **conn)
        .await
        .map_err(|error| {
            if error
                .as_database_error()
                .and_then(|db| db.code())
                .as_deref()
                == Some("55P03")
            {
                return crate::codec::unavailable_retryable(
                    "chat_proposal_source_busy",
                    "proposal source is being changed",
                    std::time::Duration::from_millis(25),
                );
            }
            crate::runtime::pg_read_error("chat_proposal_source_lock", error)
        })?;
        if locked.is_none() {
            return Err(DomainError::ResourceNotFound.into());
        }
    }

    let space = load_space_record(tx, &source.space_id).await?;
    space.scope.check(source)?;
    let thread = load_thread_head_tx(tx, &source.space_id, witness.thread()).await?;
    if space.space.lifecycle != SpaceLifecycle::Active
        || space.space.kind != SpaceKind::Personal
        || &space.owner != witness.owner()
        || thread.kind != ChatThreadKind::Personal
        || &thread.owner != witness.owner()
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let meta =
        load_proposal_meta_tx(tx, &source.space_id, witness.thread(), witness.tool().seq).await?;
    let tool = load_payload(tx, &source.space_id, witness.thread(), witness.tool().seq).await?;
    let model = load_payload(tx, &source.space_id, witness.thread(), witness.model().seq).await?;
    if meta.model_entry_seq != witness.model().seq
        || meta.call_id != *witness.call_id()
        || meta.effect_kind != witness.effect_kind()
        || meta.envelope_digest != witness.envelope_digest()
        || tool.kind != "tool"
        || tool.body_format != BodyFormat::Plain.db()
        || tool.tool_call_id.as_deref() != Some(witness.call_id().as_str())
        || tool.provenance_json.is_none()
        || tool.ext_space_tainted == 0
        || tool.author_id != witness.owner().as_str()
        || tool.agent_run_id.is_none()
        || model.kind != "model"
        || model.body_format != BodyFormat::Model.db()
        || model.author_id != tool.author_id
        || model.agent_run_id != tool.agent_run_id
        || tool.revision_id != witness.tool().revision.as_str()
        || model.revision_id != witness.model().revision.as_str()
        || tool.digest()? != witness.tool().digest
        || model.digest()? != witness.model().digest
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

const COLUMNS: &str = "entry_seq, parent_seq, revision_id,
    CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END AS kind,
    author_id, agent_run_id, tool_call_id, inline_text, payload_blake3,
    CAST(ext_space_tainted AS INTEGER) AS ext_space_tainted, body_format, provenance_json";

async fn load_payload(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    entry: ThreadEntrySeq,
) -> Result<PayloadRow, PortError> {
    let query = format!(
        "SELECT {COLUMNS} FROM chat_entries
        WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3"
    );
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_as(sqlx::AssertSqlSafe(query))
                .bind(space.as_str())
                .bind(thread.as_str())
                .bind(entry.get() as i64)
                .fetch_optional(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as(sqlx::AssertSqlSafe(query))
                .bind(space.as_str())
                .bind(thread.as_str())
                .bind(entry.get() as i64)
                .fetch_optional(&mut **conn)
                .await
        }
    }
    .map_err(|error| crate::runtime::pg_read_error("chat_body_header", error))?
    .ok_or_else(|| DomainError::ResourceNotFound.into())
}

async fn load_branch_payloads(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    request: &ChatContentRead,
) -> Result<Vec<PayloadRow>, PortError> {
    let mut keys = BTreeSet::new();
    if request
        .entries
        .iter()
        .any(|seq| !keys.insert(seq.get() as i64))
    {
        return Err(DomainError::validation(ValidationReason::DuplicateKey).into());
    }
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let query = format!(
        "WITH RECURSIVE path(entry_seq, parent_seq, depth) AS (
            SELECT entry_seq, parent_seq, 1 FROM chat_entries
            WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3
            UNION ALL
            SELECT e.entry_seq, e.parent_seq, p.depth + 1 FROM path p
            CROSS JOIN chat_entries e
            WHERE e.space_id = $1 AND e.thread_id = $2 AND e.entry_seq = p.parent_seq
              AND p.depth < 200
        )
        SELECT {COLUMNS} FROM chat_entries
        WHERE space_id = $1 AND thread_id = $2 AND entry_seq IN
            (SELECT entry_seq FROM path WHERE entry_seq IN ({{keys}}))"
    );
    let rows: Vec<PayloadRow> = match tx {
        BackendConn::Sqlite(conn) => {
            let values = serde_json::to_string(&keys).map_err(|error| {
                internal_not_committed("encode_chat_sequences", error.to_string())
            })?;
            let query = query.replace("{keys}", "SELECT value FROM json_each($4)");
            sqlx::query_as(sqlx::AssertSqlSafe(query))
                .bind(space.as_str())
                .bind(request.thread.as_str())
                .bind(request.leaf.get() as i64)
                .bind(values)
                .fetch_all(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            let values = Vec::from_iter(keys);
            let query = query.replace("{keys}", "SELECT unnest($4::BIGINT[])");
            sqlx::query_as(sqlx::AssertSqlSafe(query))
                .bind(space.as_str())
                .bind(request.thread.as_str())
                .bind(request.leaf.get() as i64)
                .bind(values)
                .fetch_all(&mut **conn)
                .await
        }
    }
    .map_err(|error| crate::runtime::pg_read_error("chat_branch_payloads", error))?;
    let mut by_seq: HashMap<i64, PayloadRow> =
        HashMap::from_iter(rows.into_iter().map(|row| (row.entry_seq, row)));
    let mut result = Vec::new();
    for seq in &request.entries {
        let row = by_seq
            .remove(&(seq.get() as i64))
            .ok_or(DomainError::ResourceNotFound)?;
        if !row.is_redacted() {
            result.push(row);
        }
    }
    Ok(result)
}
