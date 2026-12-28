use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use notarium_core::{
    classes::{CanonicalChatContent, DocClass, ProviderCurrentContent},
    ports::{
        BranchEgressScope, CallBudget, ChatProposalEntryWitness, ChatProposalWitness,
        CompletionFinish, ConfirmedChatStep, ConfirmedEffectKind, ProviderToolCall,
    },
};

use super::*;
use crate::{domain::common::CommandDeadline, runtime::SpaceRecord};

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

    fn from_db(format: i32, kind: &str) -> Result<Self, PortError> {
        match (format, kind) {
            (0, _) => Ok(Self::Plain),
            (1, "model") => Ok(Self::Model),
            _ => Err(internal_not_committed(
                "chat_body_format",
                "wrong chat payload format",
            )),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelTurn {
    pub text: String,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    pub interruption: Option<CompletionFinish>,
    pub tool_calls: Vec<ProviderToolCall>,
}

pub(super) struct PreparedProposal {
    pub(super) envelope: String,
    pub(super) effect_kind: ConfirmedEffectKind,
    pub(super) envelope_digest: ContentDigest,
}

pub(super) fn prepare(
    input: &mut AppendChat,
) -> Result<(BodyFormat, Option<PreparedProposal>), PortError> {
    if input.compacts_through.is_some() != (input.kind == ChatEntryKind::Compaction) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if let Some(delta) = &input.egress_delta {
        if !matches!(
            input.kind,
            ChatEntryKind::Model | ChatEntryKind::Tool { .. } | ChatEntryKind::Compaction
        ) {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        delta.validate(BranchEgressScope::MAX_WITNESSES)?;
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
    if let ChatEntryKind::Tool { call_id } = &input.kind
        && CommandKey::parse_v1(call_id.as_str()).is_err()
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if let Some(envelope) = input.proposed_diff.take() {
        let Some(effect_kind) = input.proposed_effect.take() else {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        };
        if !matches!(input.kind, ChatEntryKind::Tool { .. })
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
                CommandKey::parse_v1(call.id.as_str()).is_err() || !ids.insert(call.id.as_str())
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

pub(super) fn encode_egress_scope(scope: &BranchEgressScope) -> Result<String, PortError> {
    scope.validate(BranchEgressScope::MAX_WITNESSES)?;
    let value = serde_json::to_string(scope)
        .map_err(|error| internal_not_committed("encode_branch_egress", error.to_string()))?;
    if value.len() > BranchEgressScope::MAX_BYTES {
        return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
    }
    Ok(value)
}

pub(super) fn decode_egress_scope(
    space: &SpaceId,
    raw: &str,
) -> Result<BranchEgressScope, PortError> {
    if raw.len() > BranchEgressScope::MAX_BYTES {
        return Err(internal_not_committed(
            "corrupt_egress_anchor",
            format!(
                "persisted branch_egress_json ({} bytes) exceeds limit ({})",
                raw.len(),
                BranchEgressScope::MAX_BYTES
            ),
        ));
    }
    let scope: BranchEgressScope = serde_json::from_str(raw)
        .map_err(|error| internal_not_committed("decode_branch_egress", error.to_string()))?;
    scope
        .validate(BranchEgressScope::MAX_WITNESSES)
        .map_err(|_| {
            internal_not_committed("corrupt_egress_anchor", "invalid branch_egress_json scope")
        })?;
    check_egress_spaces(space, &scope).map_err(|_| {
        internal_not_committed(
            "corrupt_egress_anchor",
            "branch_egress_json exceeds provider source space limit",
        )
    })?;
    Ok(scope)
}

pub(super) fn check_egress_spaces(
    space: &SpaceId,
    scope: &BranchEgressScope,
) -> Result<(), PortError> {
    let mut total_spaces = scope.spaces();
    total_spaces.insert(space.clone());
    if total_spaces.len() > notarium_core::ports::MAX_PROVIDER_SOURCE_SPACES {
        return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
    }
    Ok(())
}

/// Check a persisted anchor with the transcript decoder and storage limits.
/// The referenced resources and grants may have changed since the append.
pub fn verify_chat_egress_scope(space: &SpaceId, raw: &str) -> Result<(), PortError> {
    decode_egress_scope(space, raw).map(|_| ())
}

pub(super) fn authorize_recorded_egress_delta(
    space: &SpaceId,
    auth: &EngineAuthContext,
    delta: &BranchEgressScope,
) -> Result<notarium_core::auth::PendingTaint, PortError> {
    if !delta.note_buckets.is_empty() || !delta.folder_buckets.is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidQuery).into());
    }
    delta.validate(BranchEgressScope::MAX_WITNESSES)?;
    check_egress_spaces(space, delta)?;
    for note in &delta.notes {
        if auth.is_instance_space(&note.reference.space_id) && note.class != DocClass::Skill {
            return Err(DomainError::AccessDenied.into());
        }
    }
    let mut pending = notarium_core::auth::PendingTaint::CLEAN;
    for source_space in delta.spaces() {
        if auth
            .spaces()
            .get(&source_space)
            .is_none_or(|g| g.read_classes.is_empty())
        {
            pending.discard();
            return Err(DomainError::ResourceNotFound.into());
        }
        if &source_space != space && !auth.is_instance_space(&source_space) {
            pending.merge(notarium_core::auth::PendingTaint::external());
        }
    }
    Ok(pending)
}

#[derive(sqlx::FromRow)]
pub(super) struct PayloadRow {
    pub(super) entry_seq: i64,
    pub(super) parent_seq: Option<i64>,
    pub(super) revision_id: String,
    pub(super) kind: String,
    pub(super) human_origin: i32,
    pub(super) author_id: String,
    pub(super) agent_run_id: Option<String>,
    pub(super) tool_call_id: Option<String>,
    pub(super) inline_text: Option<String>,
    pub(super) payload_blake3: Option<Vec<u8>>,
    pub(super) ext_space_tainted: i32,
    pub(super) body_format: i32,
    pub(super) created_space_seq: i64,
    pub(super) branch_depth: i32,
    pub(super) has_branch_egress_json: i32,
    pub(super) egress_anchor_seq: Option<i64>,
}

#[derive(Clone, Copy)]
pub(super) struct AnchorCheckRow<'a> {
    pub(super) entry_seq: i64,
    pub(super) parent_seq: Option<i64>,
    pub(super) kind: &'a str,
    pub(super) human_origin: i32,
    pub(super) agent_run_id: Option<&'a str>,
    pub(super) branch_depth: i32,
    pub(super) has_branch_egress_json: i32,
    pub(super) egress_anchor_seq: Option<i64>,
}

impl AnchorCheckRow<'_> {
    fn check_invariant(&self) -> Result<(), PortError> {
        if self.human_origin != 0 && self.human_origin != 1 {
            return Err(internal_not_committed(
                "corrupt_human_origin",
                format!(
                    "chat entry {} has invalid human_origin {}",
                    self.entry_seq, self.human_origin
                ),
            ));
        }
        if self.kind != "redacted" && (self.kind == "human") != (self.human_origin == 1) {
            return Err(internal_not_committed(
                "corrupt_human_origin",
                format!(
                    "chat entry {} kind '{}' disagrees with human_origin {}",
                    self.entry_seq, self.kind, self.human_origin
                ),
            ));
        }
        if self.has_branch_egress_json != 0 {
            if self.egress_anchor_seq != Some(self.entry_seq) || self.human_origin != 0 {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!(
                        "chat entry {} has invalid own branch_egress_json (anchor={:?}, human_origin={})",
                        self.entry_seq, self.egress_anchor_seq, self.human_origin
                    ),
                ));
            }
        } else if self.parent_seq.is_none() && self.egress_anchor_seq.is_some() {
            return Err(internal_not_committed(
                "corrupt_egress_anchor",
                format!(
                    "root chat entry {} has egress_anchor_seq ({:?}) without branch_egress_json",
                    self.entry_seq, self.egress_anchor_seq
                ),
            ));
        }
        Ok(())
    }

    fn seq(&self) -> Result<ThreadEntrySeq, PortError> {
        queue::seq_from_db(self.entry_seq)
    }
}

impl PayloadRow {
    fn as_anchor_check(&self) -> AnchorCheckRow<'_> {
        AnchorCheckRow {
            entry_seq: self.entry_seq,
            parent_seq: self.parent_seq,
            kind: &self.kind,
            human_origin: self.human_origin,
            agent_run_id: self.agent_run_id.as_deref(),
            branch_depth: self.branch_depth,
            has_branch_egress_json: self.has_branch_egress_json,
            egress_anchor_seq: self.egress_anchor_seq,
        }
    }

    fn check_egress_anchor_invariant(&self) -> Result<(), PortError> {
        self.as_anchor_check().check_invariant()
    }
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

    fn resolve_egress_scope(
        &self,
        anchors: &HashMap<i64, Arc<BranchEgressScope>>,
        empty: &Arc<BranchEgressScope>,
    ) -> Result<Option<Arc<BranchEgressScope>>, PortError> {
        self.check_egress_anchor_invariant()?;
        if self.kind == "human" {
            return Ok(None);
        }
        match self.egress_anchor_seq {
            None => Ok(Some(Arc::clone(empty))),
            Some(seq) => anchors.get(&seq).map(Arc::clone).map(Some).ok_or_else(|| {
                internal_not_committed(
                    "missing_branch_egress_anchor",
                    format!("missing branch_egress_json for anchor {seq}"),
                )
            }),
        }
    }

    fn group_author(
        &self,
        auth: &EngineAuthContext,
        kind: ChatThreadKind,
    ) -> Result<Option<PrincipalId>, PortError> {
        if kind != ChatThreadKind::SpaceGroup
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

struct DecodedEgressAnchor {
    branch_depth: i32,
    scope: Arc<BranchEgressScope>,
}

pub(super) async fn load_egress_scopes_for_rows_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    thread_kind: ChatThreadKind,
    rows: &[PayloadRow],
    total_bytes: &mut usize,
) -> Result<HashMap<i64, Arc<BranchEgressScope>>, PortError> {
    let mut distinct_anchors = BTreeSet::new();
    for row in rows {
        row.check_egress_anchor_invariant()?;
        if let Some(anchor) = row.egress_anchor_seq {
            distinct_anchors.insert(anchor);
        }
    }
    let decoded =
        load_egress_anchors_by_seq_tx(tx, space_id, thread_id, &distinct_anchors, total_bytes)
            .await?;
    let refs: Vec<(&ChatThreadId, ChatThreadKind, AnchorCheckRow<'_>)> = rows
        .iter()
        .map(|row| (thread_id, thread_kind, row.as_anchor_check()))
        .collect();
    verify_egress_anchor_inheritance_batch_tx(tx, space_id, &refs, total_bytes, |_, seq| {
        decoded.get(&seq)
    })
    .await?;
    Ok(decoded
        .into_iter()
        .map(|(seq, anchor)| (seq, anchor.scope))
        .collect())
}

pub(super) async fn verify_single_entry_egress_anchor_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    thread_kind: ChatThreadKind,
    entry: AnchorCheckRow<'_>,
) -> Result<Option<Arc<BranchEgressScope>>, PortError> {
    entry.check_invariant()?;
    let mut distinct_anchors = BTreeSet::new();
    if let Some(anchor) = entry.egress_anchor_seq {
        distinct_anchors.insert(anchor);
    }
    let mut total_bytes = 0usize;
    let decoded =
        load_egress_anchors_by_seq_tx(tx, space_id, thread_id, &distinct_anchors, &mut total_bytes)
            .await?;
    let refs = [(thread_id, thread_kind, entry)];
    verify_egress_anchor_inheritance_batch_tx(tx, space_id, &refs, &mut total_bytes, |_, seq| {
        decoded.get(&seq)
    })
    .await?;
    match refs[0].2.egress_anchor_seq {
        None => Ok(None),
        Some(anchor) => decoded
            .get(&anchor)
            .map(|a| Some(Arc::clone(&a.scope)))
            .ok_or_else(|| {
                internal_not_committed(
                    "corrupt_egress_anchor",
                    format!("inherited branch egress anchor {anchor} missing or null"),
                )
            }),
    }
}

const MAX_AGGREGATE_EGRESS_ANCHOR_BYTES: usize = 8 * 1024 * 1024;

type ParentAnchorInfo = (Option<i64>, i32, i32, Option<String>);

async fn load_parent_anchor_info_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    parents: &BTreeSet<(ChatThreadId, i64)>,
) -> Result<HashMap<(ChatThreadId, i64), ParentAnchorInfo>, PortError> {
    if parents.is_empty() {
        return Ok(HashMap::new());
    }
    let all: Vec<(ChatThreadId, i64)> = parents.iter().cloned().collect();
    let mut out = HashMap::with_capacity(all.len());
    type ParentQueryRow = (String, i64, Option<i64>, i32, i32, Option<String>);
    for chunk in all.chunks(200) {
        let part: Vec<ParentQueryRow> = match tx {
            BackendConn::Sqlite(conn) => {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "WITH pairs(thread_id, entry_seq) AS (VALUES ",
                );
                let mut sep = qb.separated(", ");
                for (thread, seq) in chunk {
                    sep.push("(");
                    sep.push_bind_unseparated(thread.as_str());
                    sep.push_unseparated(", ");
                    sep.push_bind_unseparated(*seq);
                    sep.push_unseparated(")");
                }
                qb.push(
                    ") SELECT e.thread_id, e.entry_seq, e.egress_anchor_seq,
                             CASE WHEN e.branch_egress_json IS NOT NULL THEN 1 ELSE 0 END,
                             CAST(e.human_origin AS INTEGER),
                             e.agent_run_id
                      FROM pairs p
                      JOIN chat_entries e
                        ON e.space_id = ",
                );
                qb.push_bind(space_id.as_str());
                qb.push(" AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq");
                qb.build_query_as::<ParentQueryRow>()
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|error| {
                        internal_not_committed("sqlite_parent_egress_info", error.to_string())
                    })?
            }
            BackendConn::Postgres(conn) => {
                let threads: Vec<&str> = chunk.iter().map(|(t, _)| t.as_str()).collect();
                let seqs: Vec<i64> = chunk.iter().map(|(_, s)| *s).collect();
                sqlx::query_as(
                    "SELECT e.thread_id, e.entry_seq, e.egress_anchor_seq,
                            CASE WHEN e.branch_egress_json IS NOT NULL THEN 1 ELSE 0 END,
                            CAST(e.human_origin AS INTEGER),
                            e.agent_run_id
                     FROM UNNEST($2::TEXT[], $3::BIGINT[]) AS p(thread_id, entry_seq)
                     JOIN chat_entries e
                       ON e.space_id = $1 AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq",
                )
                .bind(space_id.as_str())
                .bind(&threads)
                .bind(&seqs)
                .fetch_all(&mut **conn)
                .await
                .map_err(|error| crate::runtime::pg_read_error("pg_parent_egress_info", error))?
            }
        };
        for (thread_raw, seq, anchor, has_json, human_origin, run_id) in part {
            let thread_id = ChatThreadId::parse(&thread_raw).map_err(|_| {
                internal_not_committed("corrupt_parent_thread_id", "invalid ChatThreadId")
            })?;
            if human_origin != 0 && human_origin != 1 {
                return Err(internal_not_committed(
                    "corrupt_human_origin",
                    format!("parent chat entry {seq} has invalid human_origin {human_origin}"),
                ));
            }
            out.insert((thread_id, seq), (anchor, has_json, human_origin, run_id));
        }
    }
    Ok(out)
}

struct OwnedAnchorRow {
    thread_id: ChatThreadId,
    thread_kind: ChatThreadKind,
    entry_seq: i64,
    parent_seq: Option<i64>,
    kind: String,
    human_origin: i32,
    agent_run_id: Option<String>,
    branch_depth: i32,
    has_branch_egress_json: i32,
    egress_anchor_seq: Option<i64>,
}

impl OwnedAnchorRow {
    fn as_anchor_check(&self) -> AnchorCheckRow<'_> {
        AnchorCheckRow {
            entry_seq: self.entry_seq,
            parent_seq: self.parent_seq,
            kind: &self.kind,
            human_origin: self.human_origin,
            agent_run_id: self.agent_run_id.as_deref(),
            branch_depth: self.branch_depth,
            has_branch_egress_json: self.has_branch_egress_json,
            egress_anchor_seq: self.egress_anchor_seq,
        }
    }
}

async fn load_inherited_anchor_rows_batch_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    anchors: &BTreeMap<(ChatThreadId, i64), ChatThreadKind>,
) -> Result<Vec<OwnedAnchorRow>, PortError> {
    if anchors.is_empty() {
        return Ok(Vec::new());
    }
    let all: Vec<((ChatThreadId, i64), ChatThreadKind)> =
        anchors.iter().map(|(k, v)| (k.clone(), *v)).collect();
    let mut out = Vec::with_capacity(all.len());
    type RawRow = (
        String,
        i64,
        Option<i64>,
        String,
        i32,
        Option<String>,
        i32,
        i32,
        Option<i64>,
    );
    for chunk in all.chunks(200) {
        let part: Vec<RawRow> = match tx {
            BackendConn::Sqlite(conn) => {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "WITH pairs(thread_id, entry_seq) AS (VALUES ",
                );
                let mut sep = qb.separated(", ");
                for ((thread, seq), _) in chunk {
                    sep.push("(");
                    sep.push_bind_unseparated(thread.as_str());
                    sep.push_unseparated(", ");
                    sep.push_bind_unseparated(*seq);
                    sep.push_unseparated(")");
                }
                qb.push(
                    ") SELECT e.thread_id, e.entry_seq, e.parent_seq,
                             CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END,
                             CAST(e.human_origin AS INTEGER),
                             e.agent_run_id,
                             CAST(e.branch_depth AS INTEGER),
                             CASE WHEN e.branch_egress_json IS NOT NULL THEN 1 ELSE 0 END,
                             e.egress_anchor_seq
                      FROM pairs p
                      JOIN chat_entries e
                        ON e.space_id = ",
                );
                qb.push_bind(space_id.as_str());
                qb.push(" AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq");
                qb.build_query_as::<RawRow>()
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|error| {
                        internal_not_committed("sqlite_inherited_anchor_rows", error.to_string())
                    })?
            }
            BackendConn::Postgres(conn) => {
                let threads: Vec<&str> = chunk.iter().map(|((t, _), _)| t.as_str()).collect();
                let seqs: Vec<i64> = chunk.iter().map(|((_, s), _)| *s).collect();
                sqlx::query_as(
                    "SELECT e.thread_id, e.entry_seq, e.parent_seq,
                            CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END,
                            CAST(e.human_origin AS INTEGER),
                            e.agent_run_id,
                            CAST(e.branch_depth AS INTEGER),
                            CASE WHEN e.branch_egress_json IS NOT NULL THEN 1 ELSE 0 END,
                            e.egress_anchor_seq
                     FROM UNNEST($2::TEXT[], $3::BIGINT[]) AS p(thread_id, entry_seq)
                     JOIN chat_entries e
                       ON e.space_id = $1 AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq",
                )
                .bind(space_id.as_str())
                .bind(&threads)
                .bind(&seqs)
                .fetch_all(&mut **conn)
                .await
                .map_err(|error| {
                    crate::runtime::pg_read_error("pg_inherited_anchor_rows", error)
                })?
            }
        };
        for (
            thread_raw,
            entry_seq,
            parent_seq,
            kind,
            human_origin,
            agent_run_id,
            branch_depth,
            has_branch_egress_json,
            egress_anchor_seq,
        ) in part
        {
            let thread_id = ChatThreadId::parse(&thread_raw).map_err(|_| {
                internal_not_committed("corrupt_anchor_thread_id", "invalid ChatThreadId")
            })?;
            let Some(&thread_kind) = anchors.get(&(thread_id.clone(), entry_seq)) else {
                continue;
            };
            let row = OwnedAnchorRow {
                thread_id,
                thread_kind,
                entry_seq,
                parent_seq,
                kind,
                human_origin,
                agent_run_id,
                branch_depth,
                has_branch_egress_json,
                egress_anchor_seq,
            };
            row.as_anchor_check().check_invariant()?;
            if row.has_branch_egress_json == 0 || row.egress_anchor_seq != Some(row.entry_seq) {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!(
                        "resolved inherited anchor {} is missing own branch_egress_json",
                        row.entry_seq
                    ),
                ));
            }
            out.push(row);
        }
    }
    if out.len() != anchors.len() {
        return Err(internal_not_committed(
            "missing_branch_egress_anchor",
            "inherited branch egress anchor row is missing",
        ));
    }
    Ok(out)
}

async fn verify_egress_anchor_inheritance_batch_tx<'a>(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    entries: &[(&ChatThreadId, ChatThreadKind, AnchorCheckRow<'_>)],
    total_bytes: &mut usize,
    anchor_lookup: impl Fn(&ChatThreadId, i64) -> Option<&'a DecodedEgressAnchor>,
) -> Result<(), PortError> {
    let mut own_anchor_present: BTreeSet<(ChatThreadId, i64)> = BTreeSet::new();
    for (thread_id, _, row) in entries {
        row.check_invariant()?;
        if row.has_branch_egress_json != 0 {
            own_anchor_present.insert(((*thread_id).clone(), row.entry_seq));
        }
    }
    // Also verify monotonicity of any distinct anchor indirectly inherited by
    // the requested entries so tampered own-anchor rows cannot evade detection
    // when read through a descendant that only inherited `egress_anchor_seq`.
    let mut inherited_anchors: BTreeMap<(ChatThreadId, i64), ChatThreadKind> = BTreeMap::new();
    for (thread_id, thread_kind, row) in entries {
        if row.has_branch_egress_json == 0
            && let Some(anchor_seq) = row.egress_anchor_seq
        {
            let key = ((*thread_id).clone(), anchor_seq);
            if !own_anchor_present.contains(&key) {
                inherited_anchors.insert(key, *thread_kind);
            }
        }
    }
    let extra_anchor_rows =
        load_inherited_anchor_rows_batch_tx(tx, space_id, &inherited_anchors).await?;
    let mut all_entries: Vec<(&ChatThreadId, ChatThreadKind, AnchorCheckRow<'_>)> =
        Vec::with_capacity(entries.len() + extra_anchor_rows.len());
    all_entries.extend(entries.iter().copied());
    for extra in &extra_anchor_rows {
        all_entries.push((&extra.thread_id, extra.thread_kind, extra.as_anchor_check()));
    }

    let mut needed_parents: BTreeSet<(ChatThreadId, i64)> = BTreeSet::new();
    for (thread_id, _, row) in &all_entries {
        if let Some(parent_seq) = row.parent_seq {
            needed_parents.insert(((*thread_id).clone(), parent_seq));
        }
    }
    let parents = load_parent_anchor_info_batch_tx(tx, space_id, &needed_parents).await?;

    // Collect any parent anchors needed for monotonicity checks on entries that
    // wrote their own `branch_egress_json` when those parent anchors are not
    // already present in `anchor_lookup`.
    let mut missing_parent_anchors: BTreeSet<(ChatThreadId, i64)> = BTreeSet::new();
    for (thread_id, thread_kind, row) in &all_entries {
        if row.has_branch_egress_json == 0 {
            continue;
        }
        let Some(parent_seq) = row.parent_seq else {
            continue;
        };
        if let Some((Some(parent_anchor), _, _, parent_run_id)) =
            parents.get(&((*thread_id).clone(), parent_seq))
        {
            let keeper_reset = *thread_kind == ChatThreadKind::KeeperLog
                && row.human_origin == 0
                && row.agent_run_id != parent_run_id.as_deref();
            if !keeper_reset && anchor_lookup(thread_id, *parent_anchor).is_none() {
                missing_parent_anchors.insert(((*thread_id).clone(), *parent_anchor));
            }
        }
    }
    let extra_parent_anchors =
        load_egress_anchors_for_space_tx(tx, space_id, &missing_parent_anchors, total_bytes)
            .await?;

    let mut jump_checks: Vec<(ChatThreadId, ThreadEntrySeq, u32, ThreadEntrySeq)> = Vec::new();
    for (thread_id, thread_kind, row) in &all_entries {
        let Some(parent_seq) = row.parent_seq else {
            continue;
        };
        let Some((parent_anchor, parent_has_json, parent_human_origin, parent_run_id)) =
            parents.get(&((*thread_id).clone(), parent_seq))
        else {
            return Err(internal_not_committed(
                "corrupt_egress_anchor",
                format!(
                    "chat entry {} references missing parent {}",
                    row.entry_seq, parent_seq
                ),
            ));
        };
        if *parent_has_json != 0
            && (*parent_anchor != Some(parent_seq) || *parent_human_origin != 0)
        {
            return Err(internal_not_committed(
                "corrupt_egress_anchor",
                format!(
                    "parent chat entry {} has invalid own branch_egress_json (anchor={parent_anchor:?}, human_origin={parent_human_origin})",
                    parent_seq
                ),
            ));
        }
        let keeper_reset = *thread_kind == ChatThreadKind::KeeperLog
            && row.human_origin == 0
            && row.agent_run_id != parent_run_id.as_deref();
        if row.has_branch_egress_json != 0 {
            if !keeper_reset && let Some(parent_anchor_seq) = *parent_anchor {
                let Some(child_anchor) = anchor_lookup(thread_id, row.entry_seq) else {
                    return Err(internal_not_committed(
                        "missing_branch_egress_anchor",
                        format!("missing branch_egress_json for anchor {}", row.entry_seq),
                    ));
                };
                let Some(parent_decoded) =
                    anchor_lookup(thread_id, parent_anchor_seq).or_else(|| {
                        extra_parent_anchors.get(&((*thread_id).clone(), parent_anchor_seq))
                    })
                else {
                    return Err(internal_not_committed(
                        "missing_branch_egress_anchor",
                        format!("missing branch_egress_json for parent anchor {parent_anchor_seq}"),
                    ));
                };
                if parent_decoded.branch_depth < 0
                    || parent_decoded.branch_depth >= row.branch_depth
                {
                    return Err(internal_not_committed(
                        "corrupt_egress_anchor",
                        format!(
                            "chat entry {} (depth {}) has invalid parent anchor {} (depth {})",
                            row.entry_seq,
                            row.branch_depth,
                            parent_anchor_seq,
                            parent_decoded.branch_depth
                        ),
                    ));
                }
                if !child_anchor.scope.contains_all(&parent_decoded.scope) {
                    return Err(internal_not_committed(
                        "corrupt_egress_anchor",
                        format!(
                            "chat entry {} own branch_egress_json dropped witnesses from parent anchor {parent_anchor_seq}",
                            row.entry_seq
                        ),
                    ));
                }
                jump_checks.push((
                    (*thread_id).clone(),
                    row.seq()?,
                    parent_decoded.branch_depth as u32,
                    queue::seq_from_db(parent_anchor_seq)?,
                ));
            }
            continue;
        }
        let expected_anchor = if keeper_reset { None } else { *parent_anchor };
        if row.egress_anchor_seq != expected_anchor {
            return Err(internal_not_committed(
                "corrupt_egress_anchor",
                format!(
                    "chat entry {} egress_anchor_seq ({:?}) does not match inherited anchor ({:?})",
                    row.entry_seq, row.egress_anchor_seq, expected_anchor
                ),
            ));
        }
        if let Some(anchor_seq) = row.egress_anchor_seq {
            let Some(anchor) = anchor_lookup(thread_id, anchor_seq) else {
                return Err(internal_not_committed(
                    "missing_branch_egress_anchor",
                    format!("missing branch_egress_json for anchor {anchor_seq}"),
                ));
            };
            if anchor.branch_depth < 0 || anchor.branch_depth >= row.branch_depth {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!(
                        "chat entry {} (depth {}) has invalid anchor {} (depth {})",
                        row.entry_seq, row.branch_depth, anchor_seq, anchor.branch_depth
                    ),
                ));
            }
            jump_checks.push((
                (*thread_id).clone(),
                row.seq()?,
                anchor.branch_depth as u32,
                queue::seq_from_db(anchor_seq)?,
            ));
        }
    }
    if !jump_checks.is_empty() {
        let reqs: Vec<(ChatThreadId, ThreadEntrySeq, u32)> = jump_checks
            .iter()
            .map(|(tid, start, depth, _)| (tid.clone(), *start, *depth))
            .collect();
        let landed =
            super::search::jump_to_ancestors_at_depth_batch_tx(tx, space_id, &reqs).await?;
        for (tid, start, depth, expected_anchor) in jump_checks {
            if landed.get(&(tid, start, depth)) != Some(&expected_anchor) {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!(
                        "chat entry {} egress anchor {} is not on its branch ancestry",
                        start.get(),
                        expected_anchor.get()
                    ),
                ));
            }
        }
    }
    Ok(())
}

async fn load_egress_anchors_by_seq_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    thread_id: &ChatThreadId,
    anchors: &BTreeSet<i64>,
    total_bytes: &mut usize,
) -> Result<HashMap<i64, DecodedEgressAnchor>, PortError> {
    if anchors.is_empty() {
        return Ok(HashMap::new());
    }
    let all: Vec<i64> = anchors.iter().copied().collect();
    let mut decoded = HashMap::with_capacity(anchors.len());
    type ThreadAnchorRow = (i64, Option<i64>, i32, i32, Option<String>);
    for chunk in all.chunks(32) {
        let chunk_bytes: i64 = match tx {
            BackendConn::Sqlite(conn) => {
                let encoded = serde_json::to_string(chunk).map_err(|error| {
                    internal_not_committed("encode_egress_anchor_seqs", error.to_string())
                })?;
                sqlx::query_scalar(
                    "SELECT COALESCE(SUM(COALESCE(LENGTH(CAST(branch_egress_json AS BLOB)), 0)), 0)
                     FROM chat_entries
                     WHERE space_id = ?1 AND thread_id = ?2
                       AND entry_seq IN (SELECT value FROM json_each(?3))",
                )
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(encoded)
                .fetch_one(&mut **conn)
                .await
                .map_err(|error| {
                    internal_not_committed("sqlite_egress_anchors_size", error.to_string())
                })?
            }
            BackendConn::Postgres(conn) => sqlx::query_scalar(
                "SELECT COALESCE(SUM(COALESCE(OCTET_LENGTH(branch_egress_json), 0)), 0)::BIGINT
                 FROM chat_entries
                 WHERE space_id = $1 AND thread_id = $2
                   AND entry_seq = ANY($3::BIGINT[])",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(chunk)
            .fetch_one(&mut **conn)
            .await
            .map_err(|error| crate::runtime::pg_read_error("pg_egress_anchors_size", error))?,
        };
        let chunk_bytes_usize = usize::try_from(chunk_bytes).unwrap_or(usize::MAX);
        if total_bytes.saturating_add(chunk_bytes_usize) > MAX_AGGREGATE_EGRESS_ANCHOR_BYTES {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let part: Vec<ThreadAnchorRow> = match tx {
            BackendConn::Sqlite(conn) => {
                let encoded = serde_json::to_string(chunk).map_err(|error| {
                    internal_not_committed("encode_egress_anchor_seqs", error.to_string())
                })?;
                sqlx::query_as(
                    "SELECT entry_seq, egress_anchor_seq, CAST(branch_depth AS INTEGER),
                            CAST(human_origin AS INTEGER), branch_egress_json
                     FROM chat_entries
                     WHERE space_id = ?1 AND thread_id = ?2
                       AND entry_seq IN (SELECT value FROM json_each(?3))",
                )
                .bind(space_id.as_str())
                .bind(thread_id.as_str())
                .bind(encoded)
                .fetch_all(&mut **conn)
                .await
                .map_err(|error| {
                    internal_not_committed("sqlite_egress_anchors_batch", error.to_string())
                })?
            }
            BackendConn::Postgres(conn) => sqlx::query_as(
                "SELECT entry_seq, egress_anchor_seq, CAST(branch_depth AS INTEGER),
                        CAST(human_origin AS INTEGER), branch_egress_json
                 FROM chat_entries
                 WHERE space_id = $1 AND thread_id = $2
                   AND entry_seq = ANY($3::BIGINT[])",
            )
            .bind(space_id.as_str())
            .bind(thread_id.as_str())
            .bind(chunk)
            .fetch_all(&mut **conn)
            .await
            .map_err(|error| crate::runtime::pg_read_error("pg_egress_anchors_batch", error))?,
        };
        for (_, _, _, _, raw) in &part {
            if let Some(json) = raw.as_deref() {
                *total_bytes = total_bytes.saturating_add(json.len());
                if *total_bytes > MAX_AGGREGATE_EGRESS_ANCHOR_BYTES {
                    return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
                }
            }
        }
        for (seq, anchor_seq, branch_depth, human_origin, raw) in part {
            if anchor_seq != Some(seq) || human_origin != 0 {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!(
                        "branch egress anchor {seq} invalid (anchor={anchor_seq:?}, human_origin={human_origin})"
                    ),
                ));
            }
            let Some(raw) = raw else {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!("branch egress anchor {seq} has null branch_egress_json"),
                ));
            };
            decoded.insert(
                seq,
                DecodedEgressAnchor {
                    branch_depth,
                    scope: Arc::new(decode_egress_scope(space_id, &raw)?),
                },
            );
        }
    }
    Ok(decoded)
}

async fn load_egress_anchors_for_space_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    anchors: &BTreeSet<(ChatThreadId, i64)>,
    total_bytes: &mut usize,
) -> Result<HashMap<(ChatThreadId, i64), DecodedEgressAnchor>, PortError> {
    if anchors.is_empty() {
        return Ok(HashMap::new());
    }
    let all: Vec<(ChatThreadId, i64)> = anchors.iter().cloned().collect();
    let mut decoded = HashMap::with_capacity(all.len());
    type SpaceAnchorRow = (String, i64, Option<i64>, i32, i32, Option<String>);
    for chunk in all.chunks(32) {
        let chunk_bytes: i64 = match tx {
            BackendConn::Sqlite(conn) => {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "WITH pairs(thread_id, entry_seq) AS (VALUES ",
                );
                let mut sep = qb.separated(", ");
                for (thread, seq) in chunk {
                    sep.push("(");
                    sep.push_bind_unseparated(thread.as_str());
                    sep.push_unseparated(", ");
                    sep.push_bind_unseparated(*seq);
                    sep.push_unseparated(")");
                }
                qb.push(
                    ") SELECT COALESCE(SUM(COALESCE(LENGTH(CAST(e.branch_egress_json AS BLOB)), 0)), 0)
                     FROM pairs p
                     JOIN chat_entries e
                       ON e.space_id = ",
                );
                qb.push_bind(space_id.as_str());
                qb.push(" AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq");
                qb.build_query_scalar::<i64>()
                    .fetch_one(&mut **conn)
                    .await
                    .map_err(|error| {
                        internal_not_committed(
                            "sqlite_space_egress_anchors_size",
                            error.to_string(),
                        )
                    })?
            }
            BackendConn::Postgres(conn) => {
                let threads: Vec<&str> = chunk.iter().map(|(t, _)| t.as_str()).collect();
                let seqs: Vec<i64> = chunk.iter().map(|(_, s)| *s).collect();
                sqlx::query_scalar(
                    "SELECT COALESCE(SUM(COALESCE(OCTET_LENGTH(e.branch_egress_json), 0)), 0)::BIGINT
                     FROM UNNEST($2::TEXT[], $3::BIGINT[]) AS p(thread_id, entry_seq)
                     JOIN chat_entries e
                       ON e.space_id = $1 AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq",
                )
                .bind(space_id.as_str())
                .bind(&threads)
                .bind(&seqs)
                .fetch_one(&mut **conn)
                .await
                .map_err(|error| {
                    crate::runtime::pg_read_error("pg_space_egress_anchors_size", error)
                })?
            }
        };
        let chunk_bytes_usize = usize::try_from(chunk_bytes).unwrap_or(usize::MAX);
        if total_bytes.saturating_add(chunk_bytes_usize) > MAX_AGGREGATE_EGRESS_ANCHOR_BYTES {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
        }
        let part: Vec<SpaceAnchorRow> = match tx {
            BackendConn::Sqlite(conn) => {
                let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                    "WITH pairs(thread_id, entry_seq) AS (VALUES ",
                );
                let mut sep = qb.separated(", ");
                for (thread, seq) in chunk {
                    sep.push("(");
                    sep.push_bind_unseparated(thread.as_str());
                    sep.push_unseparated(", ");
                    sep.push_bind_unseparated(*seq);
                    sep.push_unseparated(")");
                }
                qb.push(
                    ") SELECT e.thread_id, e.entry_seq, e.egress_anchor_seq,
                             CAST(e.branch_depth AS INTEGER), CAST(e.human_origin AS INTEGER),
                             e.branch_egress_json
                     FROM pairs p
                     JOIN chat_entries e
                       ON e.space_id = ",
                );
                qb.push_bind(space_id.as_str());
                qb.push(" AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq");
                qb.build_query_as::<SpaceAnchorRow>()
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|error| {
                        internal_not_committed(
                            "sqlite_space_egress_anchors_batch",
                            error.to_string(),
                        )
                    })?
            }
            BackendConn::Postgres(conn) => {
                let threads: Vec<&str> = chunk.iter().map(|(t, _)| t.as_str()).collect();
                let seqs: Vec<i64> = chunk.iter().map(|(_, s)| *s).collect();
                sqlx::query_as(
                    "SELECT e.thread_id, e.entry_seq, e.egress_anchor_seq,
                            CAST(e.branch_depth AS INTEGER), CAST(e.human_origin AS INTEGER),
                            e.branch_egress_json
                     FROM UNNEST($2::TEXT[], $3::BIGINT[]) AS p(thread_id, entry_seq)
                     JOIN chat_entries e
                       ON e.space_id = $1 AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq",
                )
                .bind(space_id.as_str())
                .bind(&threads)
                .bind(&seqs)
                .fetch_all(&mut **conn)
                .await
                .map_err(|error| {
                    crate::runtime::pg_read_error("pg_space_egress_anchors_batch", error)
                })?
            }
        };
        for (_, _, _, _, _, raw) in &part {
            if let Some(json) = raw.as_deref() {
                *total_bytes = total_bytes.saturating_add(json.len());
                if *total_bytes > MAX_AGGREGATE_EGRESS_ANCHOR_BYTES {
                    return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
                }
            }
        }
        for (thread_raw, seq, anchor_seq, branch_depth, human_origin, raw) in part {
            let thread_id = ChatThreadId::parse(&thread_raw).map_err(|_| {
                internal_not_committed("corrupt_anchor_thread_id", "invalid ChatThreadId")
            })?;
            if anchor_seq != Some(seq) || human_origin != 0 {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!(
                        "branch egress anchor ({}, {seq}) invalid (anchor={anchor_seq:?}, human_origin={human_origin})",
                        thread_id.as_str()
                    ),
                ));
            }
            let Some(raw) = raw else {
                return Err(internal_not_committed(
                    "corrupt_egress_anchor",
                    format!(
                        "branch egress anchor ({}, {seq}) has null branch_egress_json",
                        thread_id.as_str()
                    ),
                ));
            };
            decoded.insert(
                (thread_id, seq),
                DecodedEgressAnchor {
                    branch_depth,
                    scope: Arc::new(decode_egress_scope(space_id, &raw)?),
                },
            );
        }
    }
    Ok(decoded)
}

fn transcript(
    auth: &EngineAuthContext,
    space: &Space,
    thread: &ThreadHeadRow,
    row: &PayloadRow,
    text: String,
    anchors: &HashMap<i64, Arc<BranchEgressScope>>,
    empty_scope: &Arc<BranchEgressScope>,
) -> Result<CanonicalChatContent, PortError> {
    let taint_mask = thread.taint_mask();
    let mut content = CanonicalChatContent::from_canonical_mask(
        space.clone(),
        thread.thread_id.clone(),
        row.seq()?,
        taint_mask,
        text,
        row.digest()?,
        thread.project_folder.clone(),
    );
    content = content.with_egress_scope(row.resolve_egress_scope(anchors, empty_scope)?);
    if let Some(author) = row.group_author(auth, thread.kind)? {
        content = content.with_group_author(author);
    }
    Ok(content)
}

/// Causal metadata of a derived chat entry (`model`, `tool`, `compaction`)
/// used by `acquire_egress` to reject entries whose ancestors were redacted
/// after this entry was created.
pub(crate) struct DerivedChatEntryMeta {
    pub space_id: SpaceId,
    pub thread_id: ChatThreadId,
    pub entry_seq: ThreadEntrySeq,
    pub created_space_seq: i64,
    pub branch_depth: i32,
}

/// Space-batched loader for current chat entries inside `acquire_egress`:
/// batch-loads thread heads (chunks of 200), processes entry payloads in chunks
/// of 200 (dropping `inline_text` immediately after hashing digests), and decodes
/// distinct `(thread_id, egress_anchor_seq)` anchors in chunks of 32 under one
/// shared cross-Space `aggregate_anchor_bytes` budget.
pub(crate) async fn load_current_chats_for_egress_space_batch_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    entries_by_thread: &std::collections::BTreeMap<ChatThreadId, Vec<ThreadEntrySeq>>,
    taint: &mut notarium_core::auth::TaintScope<'_>,
    boundary: &crate::runtime::taint::BoundaryTaint,
    aggregate_anchor_bytes: &mut usize,
) -> Result<
    HashMap<(ChatThreadId, ThreadEntrySeq), (ProviderCurrentContent, Option<DerivedChatEntryMeta>)>,
    PortError,
> {
    if entries_by_thread.is_empty() {
        return Ok(HashMap::new());
    }
    let thread_ids: Vec<ChatThreadId> = entries_by_thread.keys().cloned().collect();
    let heads = load_thread_heads_batch_tx(tx, &space.scope.space_id, &thread_ids).await?;
    for thread_id in &thread_ids {
        let Some(thread) = heads.get(thread_id) else {
            return Err(DomainError::ResourceNotFound.into());
        };
        auth.can_view_chat_thread(
            &space.space,
            thread_id,
            thread.kind,
            &thread.owner,
            thread.project_folder.as_ref(),
            false,
        )?;
        let thread_taint = auth.check_chat_thread_read_mask(
            &space.space,
            thread_id,
            thread.kind,
            &thread.owner,
            thread.project_folder.as_ref(),
            thread.taint_mask(),
        )?;
        boundary.stage_bits(thread_taint.bits());
        taint.stage(thread_taint);
    }
    let mut distinct_pairs = BTreeSet::new();
    for (thread_id, seqs) in entries_by_thread {
        for seq in seqs {
            distinct_pairs.insert((thread_id.clone(), seq.get() as i64));
        }
    }
    let pair_vec: Vec<(ChatThreadId, i64)> = distinct_pairs.into_iter().collect();
    struct PreparedChatRow {
        thread_id: ChatThreadId,
        thread_kind: ChatThreadKind,
        seq: ThreadEntrySeq,
        is_human: bool,
        anchor_seq: Option<i64>,
        digest: ContentDigest,
        entry_taint_mask: u32,
        group_author: Option<PrincipalId>,
        derived: Option<DerivedChatEntryMeta>,
        row_for_anchor_check: PayloadRow,
    }
    let mut prepared = Vec::with_capacity(pair_vec.len());
    let mut distinct_anchors: BTreeSet<(ChatThreadId, i64)> = BTreeSet::new();
    for chunk in pair_vec.chunks(200) {
        let rows = load_space_payloads_chunk_tx(tx, &space.scope.space_id, chunk).await?;
        for (thread_id, mut row) in rows {
            let thread = heads.get(&thread_id).ok_or(DomainError::ResourceNotFound)?;
            let entry_taint_mask = thread.taint_mask();
            let read_taint = auth.check_chat_thread_read_mask(
                &space.space,
                &thread_id,
                thread.kind,
                &thread.owner,
                thread.project_folder.as_ref(),
                entry_taint_mask,
            )?;
            boundary.stage_bits(read_taint.bits());
            taint.stage(read_taint);
            if row.is_redacted() {
                return Err(DomainError::ResourceNotFound.into());
            }
            let seq = row.seq()?;
            row.check_egress_anchor_invariant()?;
            let is_human = row.kind == "human";
            if let Some(anchor) = row.egress_anchor_seq {
                distinct_anchors.insert((thread_id.clone(), anchor));
            }
            let digest = row.digest()?;
            let group_author = row.group_author(auth, thread.kind)?;
            // Drop inline body immediately after hashing so batch RAM stays bounded.
            row.inline_text = None;
            row.payload_blake3 = None;
            let derived = (!is_human).then(|| DerivedChatEntryMeta {
                space_id: space.space.id.clone(),
                thread_id: thread_id.clone(),
                entry_seq: seq,
                created_space_seq: row.created_space_seq,
                branch_depth: row.branch_depth,
            });
            prepared.push(PreparedChatRow {
                thread_id: thread_id.clone(),
                thread_kind: thread.kind,
                seq,
                is_human,
                anchor_seq: row.egress_anchor_seq,
                digest,
                entry_taint_mask,
                group_author,
                derived,
                row_for_anchor_check: row,
            });
        }
    }
    let anchors = load_egress_anchors_for_space_tx(
        tx,
        &space.scope.space_id,
        &distinct_anchors,
        aggregate_anchor_bytes,
    )
    .await?;
    let check_refs: Vec<(&ChatThreadId, ChatThreadKind, AnchorCheckRow<'_>)> = prepared
        .iter()
        .map(|item| {
            (
                &item.thread_id,
                item.thread_kind,
                item.row_for_anchor_check.as_anchor_check(),
            )
        })
        .collect();
    verify_egress_anchor_inheritance_batch_tx(
        tx,
        &space.scope.space_id,
        &check_refs,
        aggregate_anchor_bytes,
        |tid, seq| anchors.get(&(tid.clone(), seq)),
    )
    .await?;
    let empty_scope = Arc::new(BranchEgressScope::default());
    let mut out = HashMap::with_capacity(prepared.len());
    for item in prepared {
        let thread = heads
            .get(&item.thread_id)
            .ok_or(DomainError::ResourceNotFound)?;
        let egress_scope = if item.is_human {
            None
        } else {
            match item.anchor_seq {
                None => Some(Arc::clone(&empty_scope)),
                Some(anchor) => anchors
                    .get(&(item.thread_id.clone(), anchor))
                    .map(|decoded| Arc::clone(&decoded.scope))
                    .map(Some)
                    .ok_or_else(|| {
                        internal_not_committed(
                            "missing_branch_egress_anchor",
                            format!("missing branch_egress_json for anchor {anchor}"),
                        )
                    })?,
            }
        };
        let current = ProviderCurrentContent::Chat {
            space: space.space.clone(),
            thread: item.thread_id.clone(),
            entry: item.seq,
            digest: item.digest,
            project: thread.project_folder.clone(),
            lifecycle: Lifecycle::Active,
            taint_mask: item.entry_taint_mask,
            group_author: item.group_author,
            egress_scope,
        };
        out.insert((item.thread_id, item.seq), (current, item.derived));
    }
    for (thread_id, seqs) in entries_by_thread {
        for seq in seqs {
            if !out.contains_key(&(thread_id.clone(), *seq)) {
                return Err(DomainError::ResourceNotFound.into());
            }
        }
    }
    Ok(out)
}

async fn load_space_payloads_chunk_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    chunk: &[(ChatThreadId, i64)],
) -> Result<Vec<(ChatThreadId, PayloadRow)>, PortError> {
    #[derive(sqlx::FromRow)]
    struct ThreadPayloadRow {
        thread_id: String,
        #[sqlx(flatten)]
        payload: PayloadRow,
    }
    let rows: Vec<ThreadPayloadRow> = match tx {
        BackendConn::Sqlite(conn) => {
            let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "WITH pairs(thread_id, entry_seq) AS (VALUES ",
            );
            let mut sep = qb.separated(", ");
            for (thread, seq) in chunk {
                sep.push("(");
                sep.push_bind_unseparated(thread.as_str());
                sep.push_unseparated(", ");
                sep.push_bind_unseparated(*seq);
                sep.push_unseparated(")");
            }
            qb.push(format!(
                ") SELECT e.thread_id, {COLUMNS}
                 FROM pairs p
                 JOIN chat_entries e
                   ON e.space_id = "
            ));
            qb.push_bind(space.as_str());
            qb.push(" AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq");
            qb.build_query_as::<ThreadPayloadRow>()
                .fetch_all(&mut **conn)
                .await
                .map_err(|error| {
                    internal_not_committed("sqlite_space_chat_payloads_batch", error.to_string())
                })?
        }
        BackendConn::Postgres(conn) => {
            let threads: Vec<&str> = chunk.iter().map(|(t, _)| t.as_str()).collect();
            let seqs: Vec<i64> = chunk.iter().map(|(_, s)| *s).collect();
            let query = format!(
                "SELECT e.thread_id, {COLUMNS}
                 FROM UNNEST($2::TEXT[], $3::BIGINT[]) AS p(thread_id, entry_seq)
                 JOIN chat_entries e
                   ON e.space_id = $1 AND e.thread_id = p.thread_id AND e.entry_seq = p.entry_seq"
            );
            sqlx::query_as(sqlx::AssertSqlSafe(query))
                .bind(space.as_str())
                .bind(&threads)
                .bind(&seqs)
                .fetch_all(&mut **conn)
                .await
                .map_err(|error| {
                    crate::runtime::pg_read_error("pg_space_chat_payloads_batch", error)
                })?
        }
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let thread_id = ChatThreadId::parse(&row.thread_id).map_err(|_| {
            internal_not_committed("corrupt_payload_thread_id", "invalid ChatThreadId")
        })?;
        out.push((thread_id, row.payload));
    }
    Ok(out)
}

pub(super) const MAX_CHAT_READ_HYDRATE_BYTES: usize = 16 * 1024 * 1024;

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

fn validate_model_turn(turn: &ModelTurn) -> Result<(), PortError> {
    if turn
        .interruption
        .is_some_and(|reason| reason.interruption().is_none() || !turn.tool_calls.is_empty())
    {
        return Err(internal_not_committed(
            "decode_chat_model",
            "invalid model turn interruption state",
        ));
    }
    let mut ids = BTreeSet::new();
    if turn.tool_calls.len() > MAX_TURN_CALLS
        || turn.tool_calls.iter().any(|call| {
            CommandKey::parse_v1(call.id.as_str()).is_err() || !ids.insert(call.id.as_str())
        })
    {
        return Err(internal_not_committed(
            "decode_chat_model",
            "invalid or duplicate model turn tool calls",
        ));
    }
    if turn.text.len() > MAX_TURN_BYTES {
        return Err(internal_not_committed(
            "decode_chat_model",
            "model turn text exceeds byte limit",
        ));
    }
    Ok(())
}

fn decode_model(text: &str) -> Result<ModelTurn, PortError> {
    if text.len() > MAX_TURN_BYTES {
        return Err(internal_not_committed(
            "decode_chat_model",
            "serialized model turn exceeds byte limit",
        ));
    }
    let turn: ModelTurn = serde_json::from_str(text)
        .map_err(|error| internal_not_committed("decode_chat_model", error.to_string()))?;
    validate_model_turn(&turn)?;
    Ok(turn)
}

/// Verify the stored format and decode any supplied structured body.
/// A caller checking CAS references can supply the body once per digest.
pub fn verify_chat_body(format: i32, kind: &str, body: Option<&str>) -> Result<(), PortError> {
    if BodyFormat::from_db(format, kind)? == BodyFormat::Model
        && let Some(text) = body
    {
        decode_model(text)?;
    }
    Ok(())
}

/// Decode the durable body before exposing transcript or search text.
pub(crate) fn decode_turn(format: i32, kind: &str, body: String) -> Result<ModelTurn, PortError> {
    if BodyFormat::from_db(format, kind)? == BodyFormat::Model {
        return decode_model(&body);
    }
    Ok(ModelTurn {
        text: body,
        tool_calls: Vec::new(),
        interruption: None,
    })
}

pub(super) fn collect_payload_digests(
    payloads: &[PayloadRow],
) -> Result<Vec<ContentDigest>, PortError> {
    let mut digests = Vec::new();
    for row in payloads {
        if row.kind == "redacted" || row.inline_text.is_some() {
            continue;
        }
        if let Some(raw) = &row.payload_blake3 {
            let arr: [u8; 32] = raw
                .as_slice()
                .try_into()
                .map_err(|_| internal_not_committed("chat_body_digest", "digest length"))?;
            digests.push(ContentDigest::from_bytes(arr));
        }
    }
    Ok(digests)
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
    let uses_s3 = store.uses_s3_blobs();
    let deadline = CommandDeadline::start(&budget, "hydrate_chat_proof");
    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if auth.is_search_indexing() || space.space.kind == SpaceKind::Instance {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut boundary = auth.check_space_boundary(&space.space)?;
                let inner = async {
                    let thread = load_thread_head_tx(tx, &scope.space_id, &request.thread).await?;
                    auth.can_view_chat_thread(
                        &space.space,
                        &request.thread,
                        thread.kind,
                        &thread.owner,
                        thread.project_folder.as_ref(),
                        false,
                    )?;
                    let taint_mask = thread.taint_mask();
                    boundary.merge(auth.check_chat_thread_read_mask(
                        &space.space,
                        &request.thread,
                        thread.kind,
                        &thread.owner,
                        thread.project_folder.as_ref(),
                        taint_mask,
                    )?);
                    require_leaf_exists_tx(tx, &scope.space_id, &request.thread, request.leaf)
                        .await?;
                    let payloads = load_branch_payloads(tx, &scope.space_id, &request).await?;
                    let mut anchor_bytes = 0usize;
                    let egress_scopes = load_egress_scopes_for_rows_tx(
                        tx,
                        &scope.space_id,
                        &request.thread,
                        thread.kind,
                        &payloads,
                        &mut anchor_bytes,
                    )
                    .await?;
                    let digests = collect_payload_digests(&payloads)?;
                    let blob_reads = crate::blobs::load_active_blob_reads_batch_tx(
                        tx,
                        &scope.space_id,
                        &digests,
                        uses_s3,
                    )
                    .await?;
                    Ok((space, thread, payloads, egress_scopes, blob_reads))
                }
                .await;
                Ok((inner, boundary))
            })
        })
        .await?;
    let (space, thread, payloads, egress_scopes, blob_reads) = match tx_result {
        Ok(found) => found,
        Err(err) => {
            if let Err(deadline_err) = deadline.remaining(&budget) {
                boundary.discard();
                return Err(deadline_err);
            }
            return boundary.finish_boundary(ctx.auth(), Err(err));
        }
    };
    let read_taint = boundary;
    let hydrated = hydrate_payloads(
        store,
        ctx.auth(),
        &space,
        &thread,
        payloads,
        &egress_scopes,
        &blob_reads,
        &budget,
        started,
        deadline,
    )
    .await;
    match hydrated {
        Ok(entries) => {
            read_taint.commit(ctx.auth());
            Ok(entries)
        }
        Err(err) => {
            if let Err(deadline_err) = deadline.remaining(&budget) {
                read_taint.discard();
                return Err(deadline_err);
            }
            read_taint.finish_boundary(ctx.auth(), Err(err))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn hydrate_payloads(
    store: &CanonicalStore,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    thread: &ThreadHeadRow,
    payloads: Vec<PayloadRow>,
    egress_scopes: &HashMap<i64, Arc<BranchEgressScope>>,
    blob_reads: &HashMap<ContentDigest, crate::blobs::PreparedBlobRead>,
    budget: &CallBudget,
    started: tokio::time::Instant,
    deadline: CommandDeadline,
) -> Result<Vec<HydratedChatEntry>, PortError> {
    let (results, _) = hydrate_payloads_bounded(
        store,
        auth,
        space,
        thread,
        payloads,
        egress_scopes,
        blob_reads,
        budget,
        started,
        deadline,
        None,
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
    egress_scopes: &HashMap<i64, Arc<BranchEgressScope>>,
    blob_reads: &HashMap<ContentDigest, crate::blobs::PreparedBlobRead>,
    budget: &CallBudget,
    started: tokio::time::Instant,
    deadline: CommandDeadline,
    max_bytes: Option<usize>,
) -> Result<(Vec<HydratedChatEntry>, Option<usize>), PortError> {
    enum PlannedBody {
        Inline(String),
        Blob {
            plan: crate::blobs::PreparedBlobRead,
            decode_cap: u64,
        },
    }

    let empty_scope = Arc::new(BranchEgressScope::default());
    let mut planned: Vec<(PayloadRow, ThreadEntrySeq, PlannedBody)> =
        Vec::with_capacity(payloads.len().min(64));
    let mut hydrated_bytes = 0usize;
    let mut prev_group_non_cp = false;
    let mut has_valid_cut = false;
    let mut in_model_group = false;
    let mut truncated_len: Option<usize> = None;

    for (idx, row) in payloads.into_iter().enumerate() {
        if let Some(limit) = max_bytes
            && hydrated_bytes >= limit
            && planned.len() >= 2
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
        let decode_cap = match max_bytes {
            Some(limit) => limit.saturating_add(2 * 1024 * 1024),
            None => MAX_CHAT_READ_HYDRATE_BYTES,
        }
        .saturating_sub(hydrated_bytes) as u64;

        let is_model_turn = row.body_format == BodyFormat::Model.db();
        let (planned_body, body_len) = if let Some(inline) = row.inline_text.clone() {
            let len = inline.len();
            if is_model_turn && len > MAX_TURN_BYTES {
                return Err(internal_not_committed(
                    "decode_chat_model",
                    "serialized model turn exceeds byte limit",
                ));
            }
            if len as u64 > decode_cap {
                if max_bytes.is_some() && planned.len() >= 2 {
                    let next_starts_non_tool_group =
                        matches!(row.kind.as_str(), "human" | "model" | "compaction");
                    if next_starts_non_tool_group || !in_model_group {
                        truncated_len = Some(idx);
                        break;
                    }
                }
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
            (PlannedBody::Inline(inline), len)
        } else {
            let arr: [u8; 32] = row
                .payload_blake3
                .as_deref()
                .ok_or(DomainError::ResourceNotFound)?
                .try_into()
                .map_err(|_| internal_not_committed("chat_body_digest", "digest length"))?;
            let digest = ContentDigest::from_bytes(arr);
            let plan = blob_reads
                .get(&digest)
                .ok_or(DomainError::ResourceNotFound)?
                .clone();
            if is_model_turn && plan.raw_size > MAX_TURN_BYTES as u64 {
                return Err(internal_not_committed(
                    "decode_chat_model",
                    "serialized model turn exceeds byte limit",
                ));
            }
            if plan.raw_size > decode_cap {
                if max_bytes.is_some() && planned.len() >= 2 {
                    let next_starts_non_tool_group =
                        matches!(row.kind.as_str(), "human" | "model" | "compaction");
                    if next_starts_non_tool_group || !in_model_group {
                        truncated_len = Some(idx);
                        break;
                    }
                }
                return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
            }
            let len = usize::try_from(plan.raw_size)
                .map_err(|_| DomainError::validation(ValidationReason::BudgetExceeded))?;
            let blob_cap = if is_model_turn {
                decode_cap.min(MAX_TURN_BYTES as u64)
            } else {
                decode_cap
            };
            (
                PlannedBody::Blob {
                    plan,
                    decode_cap: blob_cap,
                },
                len,
            )
        };

        hydrated_bytes = hydrated_bytes.saturating_add(body_len);
        planned.push((row, seq, planned_body));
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

    use futures_util::stream::{self, StreamExt};
    const CHAT_BLOB_FETCH_CONCURRENCY: usize = 8;
    const MAX_INFLIGHT_CHAT_BLOB_KIB: u32 = 16 * 1024;
    let byte_limiter = Arc::new(tokio::sync::Semaphore::new(
        MAX_INFLIGHT_CHAT_BLOB_KIB as usize,
    ));
    let space_id = space.scope.space_id.clone();
    let mut fetched = stream::iter(planned.into_iter().map(|(row, seq, planned_body)| {
        let space_id_cl = space_id.clone();
        let budget_cl = budget.clone();
        let limiter_cl = Arc::clone(&byte_limiter);
        async move {
            let body = match planned_body {
                PlannedBody::Inline(text) => text,
                PlannedBody::Blob { plan, decode_cap } => {
                    let permits =
                        (plan.raw_size.div_ceil(1024) as u32).clamp(1, MAX_INFLIGHT_CHAT_BLOB_KIB);
                    let _permit = limiter_cl
                        .acquire_many_owned(permits)
                        .await
                        .map_err(|err| {
                            internal_not_committed("chat_blob_byte_sem", err.to_string())
                        })?;
                    let mut remaining = budget_cl;
                    remaining.remaining = remaining.remaining.saturating_sub(started.elapsed());
                    let fetch_deadline = CommandDeadline::start(&remaining, "hydrate_chat_body");
                    let raw = fetch_deadline
                        .prepare_read(&remaining, || {
                            store.read_prepared_blob_bounded(
                                &space_id_cl,
                                &plan,
                                Some(&remaining),
                                decode_cap,
                            )
                        })
                        .await?;
                    String::from_utf8(raw)
                        .map_err(|_| internal_not_committed("chat_body_utf8", "invalid UTF-8"))?
                }
            };
            Ok::<_, PortError>((row, seq, body))
        }
    }))
    .buffered(CHAT_BLOB_FETCH_CONCURRENCY);

    let mut results = Vec::new();
    while let Some(item) = fetched.next().await {
        let (row, seq, body) = item?;
        let ModelTurn {
            text,
            tool_calls,
            interruption,
        } = decode_turn(row.body_format, &row.kind, body)?;
        let content = transcript(
            auth,
            &space.space,
            thread,
            &row,
            text,
            egress_scopes,
            &empty_scope,
        )?;
        results.push(HydratedChatEntry {
            seq,
            content,
            interruption,
            tool_calls,
        });
    }
    drop(fetched);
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
    let call_id = CommandKey::parse_v1(call_id)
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn verify_cas_proposal_model_before_tx(
    store: &CanonicalStore,
    scope: &HistoryScope,
    budget: Option<&CallBudget>,
    thread: &ChatThreadId,
    parent_opt: Option<ThreadEntrySeq>,
    author: &PrincipalId,
    run_opt: Option<&AgentRunId>,
    call_id: &str,
) -> Result<Option<(ThreadEntrySeq, ContentDigest)>, PortError> {
    let Some(expected_run) = run_opt.map(AgentRunId::as_str) else {
        return Ok(None);
    };
    type ProposalParentPreRow = (
        Option<i64>,
        String,
        i32,
        String,
        Option<String>,
        Option<String>,
        Option<Vec<u8>>,
    );
    let space_id = scope.space_id.clone();
    let thread_cl = thread.clone();
    let author_cl = author.as_str().to_owned();
    let run_cl = expected_run.to_owned();
    let cas_target: Option<(ThreadEntrySeq, ContentDigest)> = store
        .with_read_tx_budget(budget, |tx| {
            Box::pin(async move {
                let mut cursor = parent_opt;
                for _ in 0..MAX_TURN_CALLS {
                    let Some(seq) = cursor else {
                        return Ok(None);
                    };
                    let row: Option<ProposalParentPreRow> = match tx {
                        BackendConn::Sqlite(conn) => sqlx::query_as(
                            "SELECT parent_seq,
                                    CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                                    body_format, author_id, agent_run_id, inline_text, payload_blake3
                             FROM chat_entries
                             WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
                        )
                        .bind(space_id.as_str())
                        .bind(thread_cl.as_str())
                        .bind(seq.get() as i64)
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_proposal_model_pre", err.to_string())
                        })?,
                        BackendConn::Postgres(conn) => sqlx::query_as(
                            "SELECT parent_seq,
                                    CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                                    body_format, author_id, agent_run_id, inline_text, payload_blake3
                             FROM chat_entries
                             WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
                        )
                        .bind(space_id.as_str())
                        .bind(thread_cl.as_str())
                        .bind(seq.get() as i64)
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_proposal_model_pre", err)
                        })?,
                    };
                    let Some((
                        next_parent,
                        kind,
                        body_format,
                        row_author,
                        row_run,
                        inline_text,
                        payload_blake3,
                    )) = row
                    else {
                        return Ok(None);
                    };
                    if row_author != author_cl || row_run.as_deref() != Some(run_cl.as_str()) {
                        return Ok(None);
                    }
                    if kind == "model" && body_format == BodyFormat::Model.db() {
                        if inline_text.is_some() {
                            return Ok(None);
                        }
                        let Some(raw_digest) = payload_blake3 else {
                            return Ok(None);
                        };
                        let bytes: [u8; 32] = raw_digest.try_into().map_err(|_| {
                            internal_not_committed(
                                "corrupt_proposal_model_digest",
                                "payload_blake3 != 32B",
                            )
                        })?;
                        return Ok(Some((seq, ContentDigest::from_bytes(bytes))));
                    }
                    if kind != "tool" {
                        return Ok(None);
                    }
                    cursor = next_parent.map(queue::seq_from_db).transpose()?;
                }
                Ok(None)
            })
        })
        .await?;
    let Some((model_seq, digest)) = cas_target else {
        return Ok(None);
    };
    let blob_bytes = store
        .read_verified_blob_bounded(scope, digest, budget, MAX_TURN_BYTES as u64)
        .await?;
    let text = String::from_utf8(blob_bytes).map_err(|_| {
        internal_not_committed("corrupt_proposal_model_utf8", "model blob is not UTF-8")
    })?;
    let turn = decode_model(&text)?;
    if !turn
        .tool_calls
        .iter()
        .any(|call| call.id.as_str() == call_id)
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(Some((model_seq, digest)))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn find_proposal_model_entry_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    parent_opt: Option<ThreadEntrySeq>,
    author: &PrincipalId,
    run_opt: Option<&AgentRunId>,
    call_id: &str,
    verified_model_blob: Option<(ThreadEntrySeq, ContentDigest)>,
) -> Result<ThreadEntrySeq, PortError> {
    let Some(expected_run) = run_opt.map(AgentRunId::as_str) else {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    };
    type ProposalParentRow = (
        Option<i64>,
        String,
        i32,
        String,
        Option<String>,
        Option<String>,
        Option<Vec<u8>>,
    );
    let mut cursor = parent_opt;
    for _ in 0..MAX_TURN_CALLS {
        let Some(seq) = cursor else {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        };
        let row: Option<ProposalParentRow> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(
                "SELECT parent_seq,
                        CASE WHEN checkpoint_stale <> 0 THEN 'redacted' ELSE kind END,
                        body_format, author_id, agent_run_id, inline_text, payload_blake3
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
                        body_format, author_id, agent_run_id, inline_text, payload_blake3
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
        let Some((
            next_parent,
            kind,
            body_format,
            row_author,
            row_run,
            inline_text,
            payload_blake3,
        )) = row
        else {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        };
        if row_author != author.as_str() || row_run.as_deref() != Some(expected_run) {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        if kind == "model" && body_format == BodyFormat::Model.db() {
            if let Some(inline) = inline_text {
                let turn = decode_model(&inline)?;
                if !turn
                    .tool_calls
                    .iter()
                    .any(|call| call.id.as_str() == call_id)
                {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
            } else {
                let Some(raw_digest) = payload_blake3 else {
                    return Err(internal_not_committed(
                        "corrupt_proposal_model_body",
                        "model chat entry missing both inline_text and payload_blake3",
                    ));
                };
                let bytes: [u8; 32] = raw_digest.try_into().map_err(|_| {
                    internal_not_committed("corrupt_proposal_model_digest", "payload_blake3 != 32B")
                })?;
                if verified_model_blob != Some((seq, ContentDigest::from_bytes(bytes))) {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
            }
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
                 WHERE space_id = ? AND thread_id = ? AND entry_seq = ?",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(redacted_seq)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_delete_proposals", err.to_string()))?;
            sqlx::query(
                "DELETE FROM chat_proposals
                 WHERE space_id = ? AND thread_id = ? AND model_entry_seq = ?",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(redacted_seq)
            .execute(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_delete_model_proposals", err.to_string())
            })?;
            if redacted_kind == "tool" {
                sqlx::query(
                    "WITH RECURSIVE desc_tools(entry_seq, depth) AS (
                         SELECT entry_seq, 1
                         FROM chat_entries
                         WHERE space_id = ? AND thread_id = ? AND parent_seq = ? AND kind = 'tool'
                         UNION ALL
                         SELECT e.entry_seq, d.depth + 1
                         FROM desc_tools d
                         CROSS JOIN chat_entries e
                           ON e.space_id = ? AND e.thread_id = ? AND e.parent_seq = d.entry_seq
                         WHERE e.kind = 'tool' AND d.depth < 64
                     )
                     DELETE FROM chat_proposals
                     WHERE rowid IN (
                         SELECT p.rowid
                         FROM desc_tools d
                         CROSS JOIN chat_proposals p
                         WHERE p.space_id = ? AND p.thread_id = ?
                           AND p.entry_seq = d.entry_seq
                           AND p.model_entry_seq < ?
                     )",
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
                 WHERE space_id = $1 AND thread_id = $2 AND entry_seq = $3",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(redacted_seq)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_delete_proposals", err.to_string()))?;
            sqlx::query(
                "DELETE FROM chat_proposals
                 WHERE space_id = $1 AND thread_id = $2 AND model_entry_seq = $3",
            )
            .bind(space.as_str())
            .bind(thread.as_str())
            .bind(redacted_seq)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_delete_model_proposals", err.to_string()))?;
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
    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if space.space.kind != SpaceKind::Personal
                    || space.owner != *writer_auth.principal()
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut boundary = writer_auth.check_space_boundary(&space.space)?;
                let inner = async {
                    let thread = load_thread_head_tx(tx, &scope.space_id, &request.thread).await?;
                    if thread.kind != ChatThreadKind::Personal {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let taint_mask = match thread.taint_mask() {
                        0 => notarium_core::auth::TAINT_EXTERNAL_SPACE,
                        mask => mask,
                    };
                    boundary.merge(writer_auth.check_chat_thread_read_mask(
                        &space.space,
                        &request.thread,
                        thread.kind,
                        &thread.owner,
                        thread.project_folder.as_ref(),
                        taint_mask,
                    )?);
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
                        || model.kind != "model"
                        || model.body_format != BodyFormat::Model.db()
                        || model.author_id != tool.author_id
                        || model.agent_run_id != tool.agent_run_id
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let mut anchor_bytes = 0usize;
                    let anchors = load_egress_scopes_for_rows_tx(
                        tx,
                        &scope.space_id,
                        &request.thread,
                        thread.kind,
                        std::slice::from_ref(&tool),
                        &mut anchor_bytes,
                    )
                    .await?;
                    Ok((space, thread, proposal, tool, model, anchors))
                }
                .await;
                Ok((inner, boundary))
            })
        })
        .await?;
    let (space, thread, proposal, tool, model, anchors) = match tx_result {
        Ok(found) => found,
        Err(err) => return boundary.finish_boundary(ctx.auth(), Err(err)),
    };
    let proposal_taint = boundary;
    let post_res: Result<CanonicalChatProposal, PortError> = async {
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
        let empty_scope = Arc::new(BranchEgressScope::default());
        let content = transcript(
            ctx.auth(),
            &space.space,
            &thread,
            &tool,
            text,
            &anchors,
            &empty_scope,
        )?;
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
    .await;
    proposal_taint.finish_boundary(ctx.auth(), post_res)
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

const COLUMNS: &str = "e.entry_seq, e.parent_seq, e.revision_id,
    CASE WHEN e.checkpoint_stale <> 0 THEN 'redacted' ELSE e.kind END AS kind,
    CAST(e.human_origin AS INTEGER) AS human_origin, e.author_id, e.agent_run_id, e.tool_call_id, e.inline_text, e.payload_blake3,
    CAST(e.ext_space_tainted AS INTEGER) AS ext_space_tainted, e.body_format,
    e.created_space_seq, e.branch_depth,
    CASE WHEN e.branch_egress_json IS NOT NULL THEN 1 ELSE 0 END AS has_branch_egress_json,
    e.egress_anchor_seq";

async fn load_payload(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    thread: &ChatThreadId,
    entry: ThreadEntrySeq,
) -> Result<PayloadRow, PortError> {
    let query = format!(
        "SELECT {COLUMNS} FROM chat_entries e
         WHERE e.space_id = $1 AND e.thread_id = $2 AND e.entry_seq = $3"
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
        SELECT {COLUMNS} FROM chat_entries e
        WHERE e.space_id = $1 AND e.thread_id = $2 AND e.entry_seq IN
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

#[cfg(test)]
mod format_tests {
    use super::{decode_turn, verify_chat_body};

    #[test]
    fn stored_formats_match_transcript_decoding() {
        let valid_id = "cmd_01010101010101010101010101010101";
        let structured = format!(
            r#"{{"text":"answer","interruption":null,"tool_calls":[{{"id":"{valid_id}","name":"read","arguments":{{}}}}]}}"#
        );
        for kind in ["human", "model", "tool", "compaction"] {
            verify_chat_body(0, kind, Some("plain")).unwrap();
            assert_eq!(decode_turn(0, kind, "plain".into()).unwrap().text, "plain");
            verify_chat_body(0, kind, None).unwrap();
            assert_eq!(verify_chat_body(1, kind, None).is_ok(), kind == "model");
            assert_eq!(
                verify_chat_body(1, kind, Some(&structured)).is_ok(),
                kind == "model"
            );
            assert_eq!(
                decode_turn(1, kind, structured.clone()).is_ok(),
                kind == "model"
            );
        }
        verify_chat_body(0, "redacted", None).unwrap();
        assert!(verify_chat_body(1, "redacted", None).is_err());
        assert!(
            verify_chat_body(
                1,
                "model",
                Some(r#"{"text":"missing calls","interruption":null}"#)
            )
            .is_err()
        );
        assert!(
            verify_chat_body(
                1,
                "model",
                Some(r#"{"text":"missing interruption","tool_calls":[]}"#)
            )
            .is_err()
        );
        assert!(
            verify_chat_body(
                1,
                "model",
                Some(&format!(
                    r#"{{"text":"extra call field","interruption":null,"tool_calls":[{{"id":"{valid_id}","name":"read","arguments":{{}},"extra":1}}]}}"#
                ))
            )
            .is_err()
        );
        assert!(
            verify_chat_body(
                1,
                "model",
                Some(r#"{"text":"bad interruption","interruption":"Stop","tool_calls":[]}"#)
            )
            .is_err()
        );
        assert!(
            verify_chat_body(
                1,
                "model",
                Some(
                    r#"{"text":"bad call id","interruption":null,"tool_calls":[{"id":"call","name":"read","arguments":{}}]}"#
                )
            )
            .is_err()
        );
        // Legacy 12-char and 16-hex IDs are rejected for v1 ModelTurn tool calls.
        for legacy_id in ["abcdefghijkl", "0123456789abcdef"] {
            assert!(
                verify_chat_body(
                    1,
                    "model",
                    Some(&format!(
                        r#"{{"text":"legacy id","interruption":null,"tool_calls":[{{"id":"{legacy_id}","name":"read","arguments":{{}}}}]}}"#
                    ))
                )
                .is_err(),
                "legacy tool call id {legacy_id} must be rejected"
            );
        }
        // Serialized ModelTurn exceeding MAX_TURN_BYTES via tool arguments is rejected.
        let huge_arg = "x".repeat(super::MAX_TURN_BYTES);
        let oversized = format!(
            r#"{{"text":"","interruption":null,"tool_calls":[{{"id":"{valid_id}","name":"read","arguments":{{"x":"{huge_arg}"}}}}]}}"#
        );
        assert!(verify_chat_body(1, "model", Some(&oversized)).is_err());
        assert!(decode_turn(1, "model", oversized).is_err());
        assert!(
            verify_chat_body(
                1,
                "model",
                Some(&format!(
                    r#"{{"text":"dup call id","interruption":null,"tool_calls":[{{"id":"{valid_id}","name":"read","arguments":{{}}}},{{"id":"{valid_id}","name":"read","arguments":{{}}}}]}}"#
                ))
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod query_plan_tests {
    #[test]
    fn sqlite_redaction_proposal_cleanup_uses_entry_seq_pk_join() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        let sql = "EXPLAIN QUERY PLAN \
            WITH RECURSIVE desc_tools(entry_seq, depth) AS ( \
                SELECT entry_seq, 1 \
                FROM chat_entries \
                WHERE space_id = ?1 AND thread_id = ?2 AND parent_seq = ?3 AND kind = 'tool' \
                UNION ALL \
                SELECT e.entry_seq, d.depth + 1 \
                FROM desc_tools d \
                CROSS JOIN chat_entries e \
                  ON e.space_id = ?1 AND e.thread_id = ?2 AND e.parent_seq = d.entry_seq \
                WHERE e.kind = 'tool' AND d.depth < 64 \
            ) \
            DELETE FROM chat_proposals \
            WHERE rowid IN ( \
                SELECT p.rowid \
                FROM desc_tools d \
                CROSS JOIN chat_proposals p \
                WHERE p.space_id = ?1 AND p.thread_id = ?2 \
                  AND p.entry_seq = d.entry_seq \
                  AND p.model_entry_seq < ?3 \
            )";
        let mut stmt = db.prepare(sql).unwrap();
        let mut rows = stmt.raw_query();
        let mut details = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            details.push(row.get::<_, String>(3).unwrap());
        }
        let joined = details.join("\n");
        assert!(
            !joined.contains("idx_chat_proposals_model_entry"),
            "SQLite must not scan idx_chat_proposals_model_entry across the whole thread:\n{joined}"
        );
        assert!(
            details
                .iter()
                .any(|line| line.contains("SEARCH p USING") && line.contains("entry_seq=?")),
            "expected PK/index seek on chat_proposals (space_id, thread_id, entry_seq):\n{joined}"
        );
    }
}
