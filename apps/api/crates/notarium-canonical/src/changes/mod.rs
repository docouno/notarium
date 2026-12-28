use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
};

use notarium_core::{
    DomainError, DomainResult,
    auth::{EngineAuthContext, ResourceFacts, SpaceLifecycle},
    classes::{ClassifiedDocument, DocClass},
    error::{PortError, ValidationReason},
    ids::{
        ChatThreadId, ContentDigest, FolderId, HistoryIncarnation, JobId, NoteId, RevisionId,
        SpaceId, SpaceSeq,
    },
    model::{HistoryScope, Lifecycle, NoteRef},
    ports::{
        Change, ChangeBroadcast, ChangeKind, ChangeNotice, ChangePage, ChangeRead,
        ChangeReadResult, ChangeSeed, ChangeSubscription, ChatThread, CommandSeqRange, EntityId,
        MaintenanceContext, MemorySlotBinding, NoteSnapshot, PageLimit, PortFuture, SeedCursor,
        SeedPosition, ServiceAuthority, ServicePurpose, SpaceContext,
    },
    query::{FieldObservation, FieldValue},
    receipt::{
        AcknowledgedCursor, AwaitReason, ChangeCursor, MutationEffect, MutationReceiptToken,
        OverlayRowVersion, ReceiptSet, TrustedMutationEffect,
    },
};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use tokio::sync::broadcast;

use crate::{
    codec::{
        EFFECT_MAX_NOTES, EFFECT_PAYLOAD_BUDGET_BYTES, MAX_MSGPACK_DECODE_BYTES,
        NoteRevisionMetadata, RevisionMetadataPayload, ThreadRevisionMetadata,
        decode_msgpack_bounded, doc_class_from_db, encode_msgpack, encode_msgpack_bounded,
        i64_to_space_seq, internal_not_committed, lifecycle_from_db,
    },
    domain::common::{
        FolderAncestryCache, FolderAncestryFacts, HistoricalFolderCache, LiveNoteFacts,
        RevisionAccess, combine_lifecycle,
    },
    runtime::{CanonicalStore, SpaceRecord, load_space_record, validate_snapshot_cutoff_tx},
    sql_exec::BackendConn,
    writer::ChangePayloadDraft,
};

pub mod search;

pub const EFFECT_CODEC_V1: &str = "effect_v1";
pub const DEFAULT_BROADCAST_CAPACITY: usize = 1024;
const PG_CHANGE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(feature = "test-support")]
mod test_support;
#[cfg(feature = "test-support")]
pub use test_support::SyntheticNoteSpec;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangedNoteSummaryV1 {
    pub note_id: NoteId,
    pub revision: RevisionId,
    pub rank_version: ContentDigest,
    pub lifecycle: Lifecycle,
    pub doc_class: DocClass,
    pub changed_fields: BTreeMap<String, FieldObservation<FieldValue>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredAwaitReasonV1 {
    Bulk,
    Structural,
    UnknownEffect,
    UnavailableVersion,
    TooManyNotes,
    PayloadBudget,
}

impl StoredAwaitReasonV1 {
    pub fn to_core(self) -> AwaitReason {
        match self {
            Self::Bulk => AwaitReason::Bulk,
            Self::Structural => AwaitReason::Structural,
            Self::UnknownEffect => AwaitReason::UnknownEffect,
            Self::UnavailableVersion => AwaitReason::UnavailableVersion,
            Self::TooManyNotes => AwaitReason::TooManyNotes,
            Self::PayloadBudget => AwaitReason::PayloadBudget,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "mode",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum EffectBodyV1 {
    NoRelevantEffect,
    Notes { notes: Vec<ChangedNoteSummaryV1> },
    AwaitProjection { reason: StoredAwaitReasonV1 },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectEnvelopeV1 {
    pub version: u8,
    pub scope: HistoryScope,
    pub command_range: CommandSeqRange,
    pub command_kind: String,
    pub body: EffectBodyV1,
}

impl EffectEnvelopeV1 {
    pub const VERSION: u8 = 1;

    pub fn decode(bytes: &[u8]) -> Result<Self, PortError> {
        let env: Self = decode_msgpack_bounded(bytes, MAX_MSGPACK_DECODE_BYTES)?;
        if env.version != Self::VERSION {
            return Err(internal_not_committed(
                "unsupported_effect_version",
                format!("unsupported EffectEnvelopeV1 version {}", env.version),
            ));
        }
        Ok(env)
    }

    pub fn to_mutation_effect(&self, encoded_len: usize) -> MutationEffect {
        match &self.body {
            EffectBodyV1::NoRelevantEffect => MutationEffect::NoRelevantEffect,
            EffectBodyV1::AwaitProjection { reason } => MutationEffect::AwaitProjection {
                reason: reason.to_core(),
            },
            EffectBodyV1::Notes { notes } => {
                if notes.is_empty() {
                    return MutationEffect::NoRelevantEffect;
                }
                if notes.len() > EFFECT_MAX_NOTES {
                    return MutationEffect::AwaitProjection {
                        reason: AwaitReason::TooManyNotes,
                    };
                }
                if encoded_len > EFFECT_PAYLOAD_BUDGET_BYTES {
                    return MutationEffect::AwaitProjection {
                        reason: AwaitReason::PayloadBudget,
                    };
                }
                let versions = notes
                    .iter()
                    .map(|n| OverlayRowVersion {
                        note_id: n.note_id.clone(),
                        revision: n.revision.clone(),
                        rank_version: n.rank_version,
                    })
                    .collect();
                MutationEffect::Notes {
                    versions,
                    payload_bytes: encoded_len,
                }
            }
        }
    }
}

/// Builds a bounded `ChangePayloadDraft` (`<= 64 KiB`, `<= 8` distinct notes), degrading oversized
/// or >8-note summaries into `AwaitProjection` while preserving all `owner_note_ids` for purge erasure.
pub fn build_effect_payload_draft(
    payload_id: String,
    scope: HistoryScope,
    command_range: CommandSeqRange,
    command_kind: impl Into<String>,
    candidate_body: EffectBodyV1,
    mut owner_note_ids: Vec<NoteId>,
) -> Result<ChangePayloadDraft, PortError> {
    let command_kind = command_kind.into();

    if let EffectBodyV1::Notes { notes } = &candidate_body {
        for n in notes {
            if !owner_note_ids.contains(&n.note_id) {
                owner_note_ids.push(n.note_id.clone());
            }
        }
    }

    let normalized_body = match candidate_body {
        EffectBodyV1::Notes { notes } => {
            // Deduplicate by note_id keeping the final revision in command order.
            let mut dedup: BTreeMap<NoteId, ChangedNoteSummaryV1> = BTreeMap::new();
            for n in notes {
                dedup.insert(n.note_id.clone(), n);
            }
            if dedup.is_empty() {
                EffectBodyV1::NoRelevantEffect
            } else if dedup.len() > EFFECT_MAX_NOTES {
                EffectBodyV1::AwaitProjection {
                    reason: StoredAwaitReasonV1::TooManyNotes,
                }
            } else {
                EffectBodyV1::Notes {
                    notes: dedup.into_values().collect(),
                }
            }
        }
        other => other,
    };

    let mut env = EffectEnvelopeV1 {
        version: EffectEnvelopeV1::VERSION,
        scope,
        command_range,
        command_kind,
        body: normalized_body,
    };

    let encoded =
        match encode_msgpack_bounded::<EFFECT_PAYLOAD_BUDGET_BYTES>(&env, "msgpack_encode_effect")?
        {
            Some(bytes) => bytes,
            None => {
                env.body = EffectBodyV1::AwaitProjection {
                    reason: StoredAwaitReasonV1::PayloadBudget,
                };
                encode_msgpack(&env)?
            }
        };

    Ok(ChangePayloadDraft {
        payload_id,
        codec: EFFECT_CODEC_V1.to_owned(),
        effect_msgpack: encoded,
        owner_note_ids,
    })
}

/// Scope of note-level visibility affected by a committed batch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommittedTargets {
    /// Only the listed notes changed, with no folder, Space, or ACL changes.
    Notes(Arc<[NoteId]>),
    /// Folder hierarchy, Space lifecycle, or a large batch changed.
    All,
}

impl CommittedTargets {
    pub fn affects(&self, note: &NoteId) -> bool {
        match self {
            Self::All => true,
            Self::Notes(notes) => notes.iter().any(|n| n == note),
        }
    }
}

/// Accumulates note-only targets for one Space within a write batch, upgrading
/// conservatively to `CommittedTargets::All` on any hierarchy/ACL/Space event
/// or >16 notes. Chat threads, jobs, and agent runs do not affect note room
/// visibility or ancestry and leave note targets unchanged.
#[derive(Clone, Debug, Default)]
pub(crate) enum CommittedTargetAcc {
    #[default]
    Unrecorded,
    Notes(Vec<NoteId>),
    All,
}

impl CommittedTargetAcc {
    pub(crate) fn record_events(&mut self, events: &[crate::writer::BatchEventDraft]) {
        const MAX_INLINE_NOTES: usize = 16;
        for event in events {
            if matches!(self, Self::All) {
                return;
            }
            if matches!(event.entity_type.as_str(), "thread" | "job" | "agent_run") {
                if matches!(self, Self::Unrecorded) {
                    *self = Self::Notes(Vec::new());
                }
                continue;
            }
            if event.entity_type != "note" {
                *self = Self::All;
                return;
            }
            let Ok(note_id) = NoteId::parse(&event.entity_id) else {
                *self = Self::All;
                return;
            };
            if matches!(self, Self::Unrecorded) {
                *self = Self::Notes(Vec::new());
            }
            let Self::Notes(notes) = self else { return };
            if !notes.contains(&note_id) {
                if notes.len() >= MAX_INLINE_NOTES {
                    *self = Self::All;
                    return;
                }
                notes.push(note_id);
            }
        }
    }

    pub(crate) fn to_targets(&self) -> CommittedTargets {
        match self {
            Self::Unrecorded | Self::All => CommittedTargets::All,
            Self::Notes(notes) => CommittedTargets::Notes(Arc::from(notes.as_slice())),
        }
    }
}

/// In-process notification to refresh canonical Space state. Consumers read
/// current authority and metadata from the store after receiving a signal.
#[derive(Clone, Debug)]
pub enum BroadcastSignal {
    CatalogChanged {
        scope: HistoryScope,
        lifecycle: SpaceLifecycle,
    },
    Committed {
        scope: HistoryScope,
        new_last_seq: SpaceSeq,
        targets: CommittedTargets,
    },
    Purged {
        scope: HistoryScope,
        purged_through_seq: SpaceSeq,
        current_safe_cut: SpaceSeq,
    },
    IncarnationChanged {
        new_scope: HistoryScope,
        ceiling: SpaceSeq,
    },
    WriterLeaseChanged {
        scope: HistoryScope,
    },
}

impl CanonicalStore {
    /// Observes canonical Space changes without registering a change-feed cursor.
    pub fn subscribe_space_signals(&self) -> broadcast::Receiver<BroadcastSignal> {
        self.inner.broadcast_hub.subscribe_raw()
    }
}

/// Wakeups for projection-space discovery. The catalog remains authoritative
/// after a lagged notification or an incarnation change.
pub struct ProjectionCatalogSubscription {
    receiver: broadcast::Receiver<BroadcastSignal>,
}

impl ProjectionCatalogSubscription {
    pub async fn next(&mut self) -> Option<Option<HistoryScope>> {
        loop {
            match self.receiver.recv().await {
                Ok(BroadcastSignal::CatalogChanged { scope, .. }) => return Some(Some(scope)),
                Ok(BroadcastSignal::IncarnationChanged { new_scope, .. }) => {
                    return Some(Some(new_scope));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => return Some(None),
                Err(broadcast::error::RecvError::Closed) => return None,
                Ok(
                    BroadcastSignal::Committed { .. }
                    | BroadcastSignal::Purged { .. }
                    | BroadcastSignal::WriterLeaseChanged { .. },
                ) => {}
            }
        }
    }
}

pub(crate) struct BroadcastHub {
    sender: StdMutex<broadcast::Sender<BroadcastSignal>>,
    next_sub_id: AtomicU64,
    watermarks: StdMutex<HashMap<u64, AcknowledgedCursor>>,
}

impl BroadcastHub {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(1));
        Self {
            sender: StdMutex::new(tx),
            next_sub_id: AtomicU64::new(1),
            watermarks: StdMutex::new(HashMap::new()),
        }
    }

    pub fn publish(&self, signal: BroadcastSignal) {
        let tx = self.sender.lock().expect("broadcast hub mutex").clone();
        let _ = tx.send(signal);
    }

    pub fn subscribe_raw(&self) -> broadcast::Receiver<BroadcastSignal> {
        self.sender.lock().expect("broadcast hub mutex").subscribe()
    }

    #[cfg(feature = "test-support")]
    pub fn reconfigure_capacity(&self, capacity: usize) {
        let (tx, _) = broadcast::channel(capacity.max(1));
        *self.sender.lock().expect("broadcast hub mutex") = tx;
    }

    pub fn register_subscriber(&self, initial: AcknowledgedCursor) -> u64 {
        let id = self.next_sub_id.fetch_add(1, Ordering::Relaxed);
        self.watermarks
            .lock()
            .expect("watermarks mutex")
            .insert(id, initial);
        id
    }

    pub fn update_subscriber(&self, id: u64, ack: AcknowledgedCursor) {
        self.watermarks
            .lock()
            .expect("watermarks mutex")
            .insert(id, ack);
    }

    pub fn unregister_subscriber(&self, id: u64) {
        self.watermarks
            .lock()
            .expect("watermarks mutex")
            .remove(&id);
    }

    pub fn min_acknowledged_watermark(
        &self,
        space_id: &SpaceId,
        incarnation: &HistoryIncarnation,
    ) -> Option<SpaceSeq> {
        let map = self.watermarks.lock().expect("watermarks mutex");
        map.values()
            .filter(|c| &c.scope.space_id == space_id && &c.scope.incarnation == incarnation)
            .map(|c| c.seq)
            .min()
    }

    pub fn rebind_and_clamp_watermarks(&self, new_scope: &HistoryScope, ceiling: SpaceSeq) {
        let mut map = self.watermarks.lock().expect("watermarks mutex");
        for cursor in map.values_mut() {
            if cursor.scope.space_id == new_scope.space_id
                && let Ok(restored) = cursor.restore(new_scope.clone(), ceiling)
            {
                *cursor = restored;
            }
        }
    }
}

pub(crate) fn check_change_consumer_authority(auth: &ServiceAuthority) -> DomainResult<()> {
    if auth.require(ServicePurpose::Projection).is_ok()
        || auth.require(ServicePurpose::Search).is_ok()
        || auth.require(ServicePurpose::EventPublication).is_ok()
    {
        Ok(())
    } else {
        Err(DomainError::validation(ValidationReason::InvalidAuthority))
    }
}

struct CanonicalChangeSubscription {
    store: CanonicalStore,
    needs_active_space: bool,
    sub_id: u64,
    processed: ChangeCursor,
    delivered_complete_command_end: SpaceSeq,
    pending_initial: Option<ChangeNotice>,
    pending_lagged: bool,
    rx: broadcast::Receiver<BroadcastSignal>,
    next_durable_poll: tokio::time::Instant,
    durable_checked_through: SpaceSeq,
}

impl CanonicalChangeSubscription {
    async fn durable_notice(&mut self, lagged: bool) -> Result<Option<ChangeNotice>, PortError> {
        let processed = self.processed.clone();
        let delivered = self.delivered_complete_command_end;
        // A local broadcast can announce a later head without having seen a remote purge.
        // Only a database read can advance this watermark.
        let checked = self.durable_checked_through;
        let (head, lifecycle, must_reseed) = self.store.with_read_tx(|tx| {
            Box::pin(async move {
                let rec = load_space_record(tx, &processed.scope.space_id).await?;
                let start = if lagged { processed.after } else { processed.after.max(checked) };
                let must_reseed = if rec.scope == processed.scope && rec.last_seq > start {
                    let has_purge = match tx {
                        BackendConn::Postgres(conn) => sqlx::query_scalar::<_, bool>(
                            "SELECT EXISTS (SELECT 1 FROM change_log WHERE space_id=$1
                             AND history_incarnation=$2 AND space_seq>$3 AND space_seq<=$4 AND op_kind='purge')",
                        )
                        .bind(rec.scope.space_id.as_str())
                        .bind(rec.scope.incarnation.as_bytes().as_slice())
                        .bind(start.get() as i64)
                        .bind(rec.last_seq.get() as i64)
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|e| crate::runtime::pg_read_error("pg_poll_purge_notice", e))?,
                        BackendConn::Sqlite(conn) => {
                            sqlx::query_scalar::<_, i64>(
                                "SELECT EXISTS (SELECT 1 FROM change_log WHERE space_id=?
                                 AND history_incarnation=? AND space_seq>? AND space_seq<=? AND op_kind='purge')",
                            )
                            .bind(rec.scope.space_id.as_str())
                            .bind(rec.scope.incarnation.as_bytes().as_slice())
                            .bind(start.get() as i64)
                            .bind(rec.last_seq.get() as i64)
                            .fetch_one(&mut **conn)
                            .await
                            .map_err(|e| {
                                internal_not_committed("sqlite_poll_purge_notice", e.to_string())
                            })?
                                != 0
                        }
                    };
                    let erased_payload =
                        has_erased_change_payload_in_range_tx(tx, &rec.scope, start, rec.last_seq)
                            .await?;
                    has_purge || erased_payload
                } else {
                    false
                };
                Ok((ChangeCursor {scope: rec.scope, after: rec.last_seq}, rec.space.lifecycle, must_reseed))
            })
        }).await?;

        if lagged {
            self.pending_lagged = false;
        }
        if head.scope != self.processed.scope
            || (self.needs_active_space && lifecycle != SpaceLifecycle::Active)
        {
            return Ok(Some(ChangeNotice::Resync { scope: head.scope }));
        }
        self.delivered_complete_command_end = delivered.max(head.after);
        self.durable_checked_through = head.after;
        if must_reseed {
            return Ok(Some(ChangeNotice::PurgeResync { cutoff: head }));
        }
        if lagged {
            return Ok(Some(ChangeNotice::Lagged {
                resume: self.processed.clone(),
            }));
        }
        Ok((head.after > delivered).then_some(ChangeNotice::Advanced(head)))
    }
}

impl Drop for CanonicalChangeSubscription {
    fn drop(&mut self) {
        self.store
            .inner
            .broadcast_hub
            .unregister_subscriber(self.sub_id);
    }
}

impl ChangeSubscription for CanonicalChangeSubscription {
    fn processed(&self) -> &ChangeCursor {
        &self.processed
    }

    fn next(&mut self) -> PortFuture<'_, Option<ChangeNotice>> {
        Box::pin(async move {
            if let Some(initial) = self.pending_initial.take() {
                return Ok(Some(initial));
            }
            if self.pending_lagged {
                return self.durable_notice(true).await;
            }

            // The broadcast ring is process-local. Check durable PostgreSQL state while
            // a consumer waits, even when other Spaces keep the local ring busy.
            loop {
                let signal = if self.store.is_postgres() {
                    tokio::select! {
                        biased;
                        () = tokio::time::sleep_until(self.next_durable_poll) => {
                            let notice = self.durable_notice(false).await?;
                            self.next_durable_poll = tokio::time::Instant::now() + PG_CHANGE_POLL_INTERVAL;
                            if notice.is_some() {
                                return Ok(notice);
                            }
                            continue;
                        }
                        signal = self.rx.recv() => signal,
                    }
                } else {
                    self.rx.recv().await
                };
                match signal {
                    Ok(BroadcastSignal::CatalogChanged { scope, lifecycle }) => {
                        if self.needs_active_space
                            && scope.space_id == self.processed.scope.space_id
                            && lifecycle != SpaceLifecycle::Active
                        {
                            return Ok(Some(ChangeNotice::Resync { scope }));
                        }
                    }
                    Ok(BroadcastSignal::IncarnationChanged { new_scope, ceiling }) => {
                        if new_scope.space_id == self.processed.scope.space_id {
                            self.delivered_complete_command_end = ceiling;
                            return Ok(Some(ChangeNotice::Resync { scope: new_scope }));
                        }
                    }
                    Ok(BroadcastSignal::Purged {
                        scope,
                        purged_through_seq,
                        current_safe_cut,
                    }) => {
                        if scope.space_id != self.processed.scope.space_id {
                            continue;
                        }
                        if scope.incarnation != self.processed.scope.incarnation {
                            return Ok(Some(ChangeNotice::Resync { scope }));
                        }
                        if self.processed.after < purged_through_seq {
                            self.delivered_complete_command_end =
                                self.delivered_complete_command_end.max(current_safe_cut);
                            return Ok(Some(ChangeNotice::PurgeResync {
                                cutoff: ChangeCursor {
                                    scope,
                                    after: current_safe_cut,
                                },
                            }));
                        }
                    }
                    Ok(BroadcastSignal::Committed {
                        scope,
                        new_last_seq,
                        ..
                    }) => {
                        if scope.space_id != self.processed.scope.space_id {
                            continue;
                        }
                        if scope.incarnation != self.processed.scope.incarnation {
                            return Ok(Some(ChangeNotice::Resync { scope }));
                        }
                        if new_last_seq > self.delivered_complete_command_end {
                            self.delivered_complete_command_end = new_last_seq;
                            return Ok(Some(ChangeNotice::Advanced(ChangeCursor {
                                scope,
                                after: new_last_seq,
                            })));
                        }
                    }
                    Ok(BroadcastSignal::WriterLeaseChanged { .. }) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        self.pending_lagged = true;
                        return self.durable_notice(true).await;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return Ok(None);
                    }
                }
            }
        })
    }

    fn acknowledge(&mut self, processed: ChangeCursor) -> PortFuture<'_, ()> {
        Box::pin(async move {
            // 1. Must match subscription HistoryScope (Space + HistoryIncarnation).
            self.processed.scope.check(&processed.scope)?;

            // 2. Monotonicity: cannot move backwards.
            if processed.after < self.processed.after {
                return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
            }

            // 3. Cannot acknowledge beyond `delivered_complete_command_end`.
            if processed.after > self.delivered_complete_command_end {
                return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
            }

            // 4. Verify `processed.after` is `0` or an exact complete command-end (`change_commands.last_seq`).
            let scope_cl = processed.scope.clone();
            let target_seq = processed.after;
            self.store
                .with_read_tx(|tx| {
                    Box::pin(async move {
                        let _ =
                            validate_snapshot_cutoff_tx(tx, &scope_cl, Some(target_seq)).await?;
                        Ok(())
                    })
                })
                .await?;

            self.processed = processed.clone();
            self.store.inner.broadcast_hub.update_subscriber(
                self.sub_id,
                AcknowledgedCursor {
                    scope: processed.scope,
                    seq: processed.after,
                },
            );
            Ok(())
        })
    }
}

impl ChangeBroadcast for CanonicalStore {
    fn subscribe(
        &self,
        ctx: MaintenanceContext,
        after: ChangeCursor,
    ) -> PortFuture<'_, Box<dyn ChangeSubscription>> {
        let store = self.clone();
        Box::pin(async move {
            check_change_consumer_authority(&ctx.authority)?;
            let needs_active_space = ctx.authority.require(ServicePurpose::Search).is_ok();

            // Subscribe to broadcast channel BEFORE reading DB state so zero post-read commits are missed!
            let rx = store.inner.broadcast_hub.subscribe_raw();
            let after_cl = after.clone();

            let (space_rec, must_resync, has_erased) = store
                .with_read_tx_budget(Some(&ctx.budget), |tx| {
                    Box::pin(async move {
                        let rec = load_space_record(tx, &after_cl.scope.space_id).await?;
                        // Retire a search subscriber on archive even if the catalog change
                        // did not advance last_seq. Never compare sequences across histories.
                        if rec.scope.incarnation != after_cl.scope.incarnation
                            || (needs_active_space && rec.space.lifecycle != SpaceLifecycle::Active)
                        {
                            return Ok((rec, true, false));
                        }
                        if after_cl.after > SpaceSeq::ZERO {
                            let _ =
                                validate_snapshot_cutoff_tx(tx, &rec.scope, Some(after_cl.after))
                                    .await?;
                        }
                        let erased =
                            if after_cl.after > SpaceSeq::ZERO && rec.last_seq > after_cl.after {
                                has_erased_change_payload_in_range_tx(
                                    tx,
                                    &rec.scope,
                                    after_cl.after,
                                    rec.last_seq,
                                )
                                .await?
                            } else {
                                false
                            };
                        Ok((rec, false, erased))
                    })
                })
                .await?;

            let (pending_initial, delivered_end) = if must_resync {
                (
                    Some(ChangeNotice::Resync {
                        scope: space_rec.scope.clone(),
                    }),
                    SpaceSeq::ZERO,
                )
            } else if after.after == SpaceSeq::ZERO {
                (
                    Some(ChangeNotice::SeedRequired {
                        cutoff: ChangeCursor {
                            scope: space_rec.scope.clone(),
                            after: space_rec.last_seq,
                        },
                    }),
                    space_rec.last_seq,
                )
            } else if has_erased {
                (
                    Some(ChangeNotice::PurgeResync {
                        cutoff: ChangeCursor {
                            scope: space_rec.scope.clone(),
                            after: space_rec.last_seq,
                        },
                    }),
                    space_rec.last_seq,
                )
            } else if space_rec.last_seq > after.after {
                (
                    Some(ChangeNotice::Advanced(ChangeCursor {
                        scope: space_rec.scope.clone(),
                        after: space_rec.last_seq,
                    })),
                    space_rec.last_seq,
                )
            } else {
                (None, after.after)
            };

            let sub_id = store
                .inner
                .broadcast_hub
                .register_subscriber(AcknowledgedCursor {
                    scope: after.scope.clone(),
                    seq: after.after,
                });

            Ok(Box::new(CanonicalChangeSubscription {
                store,
                needs_active_space,
                sub_id,
                processed: after,
                delivered_complete_command_end: delivered_end,
                pending_initial,
                pending_lagged: false,
                rx,
                next_durable_poll: tokio::time::Instant::now() + PG_CHANGE_POLL_INTERVAL,
                durable_checked_through: space_rec.last_seq,
            }) as Box<dyn ChangeSubscription>)
        })
    }

    fn catch_up(
        &self,
        ctx: MaintenanceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult> {
        let store = self.clone();
        Box::pin(async move {
            check_change_consumer_authority(&ctx.authority)?;
            store
                .execute_change_read(ChangeCaller::Maintenance(&ctx), request)
                .await
        })
    }
}

#[allow(dead_code)]
pub(crate) enum ChangeCaller<'a> {
    Maintenance(&'a MaintenanceContext),
    Space(&'a SpaceContext),
    Activity(&'a SpaceContext),
}

impl<'a> ChangeCaller<'a> {
    fn budget(&self) -> &'a notarium_core::ports::CallBudget {
        match self {
            Self::Maintenance(ctx) => &ctx.budget,
            Self::Space(ctx) | Self::Activity(ctx) => &ctx.budget,
        }
    }

    fn enforce_space_scope(&self, target_scope: &HistoryScope) -> DomainResult<()> {
        if let Self::Space(sctx) | Self::Activity(sctx) = self {
            if sctx.scope().space_id != target_scope.space_id {
                return Err(DomainError::ResourceNotFound);
            }
            sctx.scope().check(target_scope)?;
            if sctx
                .auth()
                .spaces()
                .get(&target_scope.space_id)
                .is_none_or(|grant| grant.read_classes.is_empty())
            {
                return Err(DomainError::ResourceNotFound);
            }
        }
        Ok(())
    }
}

impl CanonicalStore {
    pub fn subscribe_projection_catalog(
        &self,
        ctx: &MaintenanceContext,
    ) -> Result<ProjectionCatalogSubscription, PortError> {
        ctx.authority.require(ServicePurpose::Projection)?;
        Ok(ProjectionCatalogSubscription {
            receiver: self.inner.broadcast_hub.subscribe_raw(),
        })
    }

    #[cfg(feature = "test-support")]
    pub fn reconfigure_broadcast_capacity_for_test(&self, capacity: usize) {
        self.inner.broadcast_hub.reconfigure_capacity(capacity);
    }

    pub fn min_consumer_watermark(
        &self,
        space_id: &SpaceId,
        incarnation: &HistoryIncarnation,
    ) -> Option<SpaceSeq> {
        self.inner
            .broadcast_hub
            .min_acknowledged_watermark(space_id, incarnation)
    }

    /// Resolves `TrustedMutationEffect` facts from durable canonical `change_commands` and `change_payloads`
    /// for causal overlay planning (`notarium_core::receipt::plan_overlay`).
    pub async fn resolve_receipt_effects(
        &self,
        scope: &HistoryScope,
        receipts: &ReceiptSet,
    ) -> Result<Vec<TrustedMutationEffect>, PortError> {
        let relevant: Vec<MutationReceiptToken> =
            receipts.for_scope(scope)?.into_iter().cloned().collect();
        let scope_cl = scope.clone();

        self.with_read_tx(|tx| {
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope_cl.space_id).await?;
                space_rec.scope.check(&scope_cl)?;

                let mut out = Vec::with_capacity(relevant.len());
                for token in relevant {
                    let (_, effect) = resolve_receipt_effect_tx(tx, &scope_cl, token.seq()).await?;
                    out.push(TrustedMutationEffect {
                        receipt: token,
                        effect,
                    });
                }
                Ok(out)
            })
        })
        .await
    }

    pub(crate) async fn execute_change_read(
        &self,
        caller: ChangeCaller<'_>,
        request: ChangeRead,
    ) -> Result<ChangeReadResult, PortError> {
        let budget = caller.budget().clone();
        let deadline = crate::domain::common::CommandDeadline::start(&budget, "read_changes");
        let (result, taint) = deadline
            .prepare(&budget, || {
                self.read_change_page(&caller, request, &deadline)
            })
            .await?;
        if let ChangeCaller::Space(ctx) | ChangeCaller::Activity(ctx) = caller {
            taint.commit(ctx.auth());
        } else {
            taint.discard();
        }
        Ok(result)
    }

    async fn read_change_page(
        &self,
        caller: &ChangeCaller<'_>,
        request: ChangeRead,
        deadline: &crate::domain::common::CommandDeadline,
    ) -> Result<(ChangeReadResult, notarium_core::auth::PendingTaint), PortError> {
        use notarium_core::document::MAX_BATCH_METADATA_BYTES;

        match request {
            ChangeRead::Log {
                after,
                through,
                limit,
            } => {
                caller.enforce_space_scope(&after.scope)?;
                let mut page_size = limit.get();
                let (page, taint) = loop {
                    let result = self
                        .read_change_log_page(
                            caller,
                            after.clone(),
                            through,
                            PageLimit::new(page_size)?,
                            deadline,
                        )
                        .await;
                    match result {
                        // A log page is an upper bound. Retry the same cursor
                        // and cutoff under the original caller deadline.
                        Err(PortError::DeadlineExceeded(_)) if page_size > 1 => {
                            deadline.remaining(caller.budget())?;
                            page_size = (page_size / 4).max(1);
                        }
                        result => break result?,
                    }
                };
                Ok((ChangeReadResult::Log(page), taint))
            }
            ChangeRead::Seed {
                scope,
                cutoff,
                limit,
            } => {
                caller.enforce_space_scope(&scope)?;
                let (seed, taint) = self
                    .read_seed_page::<MAX_BATCH_METADATA_BYTES>(
                        caller, scope, cutoff, None, limit, deadline,
                    )
                    .await?;
                Ok((ChangeReadResult::Seed(seed), taint))
            }
            ChangeRead::ContinueSeed { cursor } => {
                caller.enforce_space_scope(&cursor.cutoff.scope)?;
                let (seed, taint) = self
                    .read_seed_page::<MAX_BATCH_METADATA_BYTES>(
                        caller,
                        cursor.cutoff.scope,
                        Some(cursor.cutoff.after),
                        Some(cursor.after),
                        cursor.limit,
                        deadline,
                    )
                    .await?;
                Ok((ChangeReadResult::Seed(seed), taint))
            }
        }
    }

    async fn read_change_log_page(
        &self,
        caller: &ChangeCaller<'_>,
        after: ChangeCursor,
        through: SpaceSeq,
        limit: PageLimit,
        deadline: &crate::domain::common::CommandDeadline,
    ) -> Result<(ChangePage, notarium_core::auth::PendingTaint), PortError> {
        let mut budget = caller.budget().clone();
        budget.remaining = deadline.remaining(&budget)?;
        let with_provenance = matches!(caller, ChangeCaller::Activity(_));
        let space_auth = match caller {
            ChangeCaller::Space(ctx) | ChangeCaller::Activity(ctx) => Some(ctx.auth().clone()),
            ChangeCaller::Maintenance(_) => None,
        };
        let space_auth_in = space_auth.clone();

        let (tx_result, boundary) = self
            .with_read_tx_budget(Some(&budget), |tx| {
                Box::pin(async move {
                    let space_rec = load_space_record(tx, &after.scope.space_id).await?;
                    // History check BEFORE comparing any SpaceSeq!
                    space_rec.scope.check(&after.scope)?;
                    if through < after.after {
                        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
                    }
                    if space_auth_in.is_some()
                        && space_rec.space.lifecycle != notarium_core::auth::SpaceLifecycle::Active
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let mut boundary = match &space_auth_in {
                        Some(auth) => auth.check_space_boundary(&space_rec.space)?,
                        None => notarium_core::auth::PendingTaint::CLEAN,
                    };

                    let inner = async {
                        if after.after > space_rec.last_seq {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidCutoff).into()
                            );
                        }
                        // `Log.through` MUST be `0` or an exact complete command-end (`change_commands.last_seq`), never mid-range!
                        let validated_through =
                            validate_snapshot_cutoff_tx(tx, &after.scope, Some(through)).await?;
                        if validated_through < after.after {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidRange).into()
                            );
                        }

                        if after.after == validated_through {
                            let safe_ack = last_complete_command_end_at_or_below_tx(
                                tx,
                                &after.scope,
                                after.after,
                            )
                            .await?;
                            return Ok(ChangePage {
                                changes: Vec::new(),
                                next: after,
                                safe_ack_end: safe_ack,
                                cutoff: validated_through,
                                complete: true,
                            });
                        }

                        let space_auth = space_auth_in;
                        let vis_opt = space_auth.as_ref().map(|auth| {
                            crate::domain::change_visibility::ChangeVisibility::new(
                                &space_rec, auth,
                            )
                        });
                        let need_rev_preload = vis_opt
                            .as_ref()
                            .is_some_and(|vis| !vis.all_notes_visible() || with_provenance);
                        let (rows, mut has_more) = load_log_rows(
                            tx,
                            &after,
                            validated_through,
                            limit,
                            need_rev_preload,
                            with_provenance,
                        )
                        .await?;
                        let page_rows = rows.as_slice();

                        let mut access = if let Some(vis) = vis_opt {
                            let all_notes_visible = vis.all_notes_visible();
                            let mut preloaded_notes = std::collections::HashSet::new();
                            let mut note_id_list = Vec::new();
                            let mut live_folder_seeds = Vec::new();
                            for row in page_rows {
                                if row.entity_type == "note"
                                    && let Ok(nid) = NoteId::parse(&row.entity_id)
                                    && preloaded_notes.insert(nid.clone())
                                {
                                    note_id_list.push(nid);
                                } else if !all_notes_visible
                                    && row.entity_type == "folder"
                                    && let Ok(fid) = FolderId::parse(&row.entity_id)
                                {
                                    live_folder_seeds.push(fid);
                                }
                                if need_rev_preload
                                    && let Some(Ok(rev)) = &row.preloaded_rev
                                    && let Some((parent, _)) = &rev.note
                                {
                                    live_folder_seeds.push(parent.clone());
                                }
                            }
                            let fenced_notes = crate::runtime::purge_fenced_note_ids_tx(
                                tx,
                                &after.scope.space_id,
                                &note_id_list,
                            )
                            .await?;
                            let note_heads = if !all_notes_visible && !note_id_list.is_empty() {
                                let heads = crate::domain::common::load_note_heads_batch_tx(
                                    tx,
                                    &after.scope.space_id,
                                    &note_id_list,
                                )
                                .await?;
                                for head in heads.values() {
                                    if head.lifecycle != Lifecycle::Purged {
                                        live_folder_seeds.push(head.parent_folder_id.clone());
                                    }
                                }
                                Some(heads)
                            } else {
                                None
                            };
                            let mut vis = vis.with_preload(
                                crate::domain::change_visibility::ChangePagePreload {
                                    preloaded_notes,
                                    fenced_notes,
                                    note_heads,
                                },
                            );
                            if !live_folder_seeds.is_empty() {
                                vis.preload_live_folders_tx(tx, &live_folder_seeds).await?;
                            }
                            Some(vis)
                        } else {
                            None
                        };
                        type PayloadCacheKey = (String, u64, u64, Option<String>);
                        let mut payload_cache: HashMap<PayloadCacheKey, MutationEffect> =
                            HashMap::new();
                        let mut changes = Vec::with_capacity(page_rows.len());
                        let mut activity_remaining =
                            notarium_core::document::MAX_BATCH_METADATA_BYTES;
                        let mut latest_complete_in_page: Option<SpaceSeq> = None;
                        let mut page_taint = notarium_core::auth::PendingTaint::CLEAN;

                        // Stop at the last processed event when independent
                        // ancestry reads consume half a snapshot. The cursor
                        // advances even over events filtered out by policy.
                        let mut processed = after.after;
                        let started = tokio::time::Instant::now();
                        for row in page_rows {
                            if access.is_some()
                                && processed != after.after
                                && started.elapsed() >= crate::runtime::PG_READ_SNAPSHOT_LIMIT / 2
                            {
                                has_more = true;
                                break;
                            }
                            let seq = i64_to_space_seq(row.space_seq)?;
                            processed = seq;
                            let first_seq = i64_to_space_seq(row.command_first_seq)?;
                            let last_seq = i64_to_space_seq(row.command_last_seq)?;
                            let command_range = CommandSeqRange::new(first_seq, last_seq)?;

                            if seq == last_seq {
                                latest_complete_in_page = Some(seq);
                            }

                            let (entity, kind, revision, lifecycle, class) = decode_change_event(
                                &row.entity_type,
                                &row.entity_id,
                                &row.op_kind,
                                &row.rev_id,
                                &row.lifecycle_state,
                                row.doc_class.as_deref(),
                            )?;
                            let folder_effects =
                                decode_folder_effects(&row.entity_type, row.folder_effects)?;
                            if matches!(entity, EntityId::Folder(_)) && row.folder_command.is_none()
                            {
                                return Err(internal_not_committed(
                                    "missing_folder_command",
                                    "missing change_commands row for folder event",
                                ));
                            }

                            let effect = match &row.payload_id {
                                None => default_effect_for_op(
                                    &row.entity_type,
                                    &row.op_kind,
                                    row.folder_command.as_deref(),
                                ),
                                Some(pid) => {
                                    let cache_key = (
                                        pid.clone(),
                                        first_seq.get(),
                                        last_seq.get(),
                                        row.folder_command.clone(),
                                    );
                                    if let Some(cached) = payload_cache.get(&cache_key) {
                                        cached.clone()
                                    } else {
                                        let loaded = match decode_change_payload_row(
                                            &after.scope,
                                            pid,
                                            row.payload.as_ref().map(|p| {
                                                (
                                                    p.codec.as_str(),
                                                    p.erased_by_purge,
                                                    p.effect_msgpack.as_deref(),
                                                )
                                            }),
                                            command_range,
                                            row.folder_command.as_deref(),
                                        ) {
                                            // Activity can still show independently authorized revision metadata
                                            // from this command, including siblings of a purged note.
                                            Err(PortError::Domain(
                                                DomainError::ValidationFailed { diagnostic },
                                            )) if with_provenance
                                                && diagnostic.reason
                                                    == ValidationReason::PurgeResync =>
                                            {
                                                MutationEffect::AwaitProjection {
                                                    reason: AwaitReason::UnavailableVersion,
                                                }
                                            }
                                            result => result?,
                                        };
                                        payload_cache.insert(cache_key, loaded.clone());
                                        loaded
                                    }
                                }
                            };

                            let mut change = Change {
                                cursor: ChangeCursor {
                                    scope: after.scope.clone(),
                                    after: seq,
                                },
                                command_range,
                                entity,
                                kind,
                                folder_effects,
                                revision,
                                lifecycle,
                                class,
                                effect,
                                provenance: None,
                            };
                            // Preserve row and payload error precedence even though the
                            // full revision bytes were released while reading the page.
                            let preloaded_rev = row
                                .preloaded_rev
                                .as_ref()
                                .map(Result::as_ref)
                                .transpose()
                                .map_err(Clone::clone)?;
                            if let Some(access) = &mut access {
                                let Some(change_taint) = access
                                    .filter_page_change(
                                        tx,
                                        &mut change,
                                        preloaded_rev,
                                        with_provenance,
                                    )
                                    .await?
                                else {
                                    continue;
                                };
                                page_taint.merge(change_taint);
                            }
                            // Count only admitted results, including revisions read
                            // individually when they were absent from the preload.
                            if let Some(details) = &change.provenance {
                                notarium_core::document::charge_metadata(
                                    &mut activity_remaining,
                                    details.title.len() + details.path.len(),
                                )?;
                            }
                            changes.push(change);
                        }

                        let complete = !has_more;
                        let next_seq = if complete {
                            validated_through
                        } else {
                            processed
                        };

                        let safe_ack_end = match latest_complete_in_page {
                            Some(end_seq) => end_seq,
                            None => {
                                last_complete_command_end_at_or_below_tx(tx, &after.scope, next_seq)
                                    .await?
                            }
                        };

                        boundary.merge(page_taint);
                        Ok(ChangePage {
                            changes,
                            next: ChangeCursor {
                                scope: after.scope,
                                after: next_seq,
                            },
                            safe_ack_end,
                            cutoff: validated_through,
                            complete,
                        })
                    }
                    .await;
                    Ok((inner, boundary))
                })
            })
            .await?;
        let page = match tx_result {
            Ok(page) => page,
            Err(err) => {
                if let Some(auth) = &space_auth {
                    if let Err(deadline_err) = deadline.remaining(&budget) {
                        boundary.discard();
                        return Err(deadline_err);
                    }
                    return boundary.finish_boundary(auth, Err(err));
                }
                boundary.discard();
                return Err(err);
            }
        };
        Ok((page, boundary))
    }

    async fn read_seed_page<const MAX_METADATA_BYTES: usize>(
        &self,
        caller: &ChangeCaller<'_>,
        scope: HistoryScope,
        requested_cutoff: Option<SpaceSeq>,
        resume_after: Option<SeedPosition>,
        limit: PageLimit,
        deadline: &crate::domain::common::CommandDeadline,
    ) -> Result<(ChangeSeed, notarium_core::auth::PendingTaint), PortError> {
        let mut budget = caller.budget().clone();
        budget.remaining = deadline.remaining(&budget)?;
        let space_auth = match caller {
            ChangeCaller::Space(sctx) | ChangeCaller::Activity(sctx) => Some(sctx.auth().clone()),
            ChangeCaller::Maintenance(_) => None,
        };
        let store_cl = self.clone();

        let (notes_phase, after) = match resume_after {
            None => (true, None),
            Some(SeedPosition::NotesAfter(id)) => (true, Some(id.to_string())),
            Some(SeedPosition::ThreadsAfter(id)) => (false, Some(id.to_string())),
        };
        let mut scan = SeedScan {
            cutoff: requested_cutoff,
            notes_phase,
            after,
            remaining: MAX_METADATA_BYTES,
            notes: Vec::new(),
            threads: Vec::new(),
            witness: None,
            skipped: None,
        };
        let boundary = crate::runtime::taint::BoundaryTaint::new();
        loop {
            budget.remaining = deadline.remaining(&budget)?;
            let read = self
                .with_read_tx_budget(Some(&budget), |tx| {
                    let scope_in = scope.clone();
                    let auth_in = space_auth.clone();
                    let staged = boundary.clone();
                    Box::pin(async move {
                        let space_rec = load_space_record(tx, &scope_in.space_id).await?;
                        space_rec.scope.check(&scope_in)?;
                        if let Some(auth) = &auth_in {
                            if space_rec.space.lifecycle != SpaceLifecycle::Active {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            staged.stage(auth.check_space_boundary(&space_rec.space)?);
                        }
                        let done = scan
                            .advance(tx, &space_rec, auth_in.as_ref(), usize::from(limit.get()))
                            .await?;
                        Ok((done, scan))
                    })
                })
                .await;
            match read {
                Ok((done, state)) => {
                    scan = state;
                    if done {
                        break;
                    }
                    #[cfg(feature = "test-support")]
                    crate::test_pause::pause().await;
                }
                Err(err) => {
                    return match &space_auth {
                        Some(auth) => {
                            boundary.finish_err_with_deadline(auth, deadline, &budget, err)
                        }
                        None => Err(err),
                    };
                }
            }
        }
        let pinned_cutoff = ChangeCursor {
            scope,
            after: scan.cutoff.expect("validated seed cutoff"),
        };
        #[cfg(feature = "test-support")]
        if scan.witness.is_some() {
            crate::test_pause::pause().await;
        }
        let next_cursor = scan.witness.as_ref().map(|_| {
            let after = if let Some(last) = scan.threads.last() {
                SeedPosition::ThreadsAfter(last.thread.id.clone())
            } else {
                SeedPosition::NotesAfter(
                    scan.notes
                        .last()
                        .expect("nonempty seed page")
                        .note_id
                        .clone(),
                )
            };
            SeedCursor {
                cutoff: pinned_cutoff.clone(),
                after,
                limit,
            }
        });
        let note_items = scan.notes;
        let thread_items = scan.threads;

        let post_res: Result<(ChangeSeed, notarium_core::auth::PendingTaint), PortError> = async {
            // Hydrate verified CAS carriers outside the SQL read transaction!
            let mut hydrated_notes = Vec::with_capacity(note_items.len());
            let mut placements = Vec::with_capacity(note_items.len());
            for pending in note_items {
                budget.remaining = deadline.remaining(&budget)?;
                let raw_bytes = match store_cl
                    .read_verified_blob_with_budget(
                        &pinned_cutoff.scope,
                        pending.digest,
                        Some(&budget),
                    )
                    .await
                {
                    Ok(b) => b,
                    Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                        return Err(DomainError::validation(ValidationReason::CursorStale).into());
                    }
                    Err(other) => return Err(other),
                };
                let carrier = String::from_utf8(raw_bytes).map_err(|_| {
                    internal_not_committed("corrupt_utf8_note_blob", "note CAS blob is not UTF-8")
                })?;

                let mut doc = ClassifiedDocument::from_canonical(
                    NoteRef {
                        space_id: pinned_cutoff.scope.space_id.clone(),
                        note_id: pending.note_id,
                    },
                    pending.revision_id,
                    pending.facts,
                    pending.recorded_lifecycle,
                    carrier,
                    pending.digest,
                )?;

                if let Some(original) = pending.access.original {
                    let (facts, lifecycle) = *original;
                    doc.bind_original(facts, lifecycle)?;
                }
                placements.push(SeedPlacement {
                    at: pending.current.0,
                    live: pending.current.1,
                    requires_head: pending.access.deferred_origin.is_some(),
                });
                hydrated_notes.push(NoteSnapshot {
                    current_ability_scope: None,
                    document: doc,
                    parent: pending.parent,
                    byte_size: pending.byte_size,
                    fields: pending.fields,
                    diagnostics: pending.diagnostics,
                    provenance: Some(pending.provenance),
                });
            }

            let mut thread_items = thread_items;
            let (notes, threads, extra_taint) = loop {
                let space_auth = space_auth.clone();
                let cutoff = pinned_cutoff.clone();
                let witness = scan.witness.clone();
                let skipped = scan.skipped.clone();
                budget.remaining = deadline.remaining(&budget)?;
                let delivery = self
                    .with_read_tx_budget(Some(&budget), |tx| {
                        Box::pin(async move {
                            let space = load_space_record(tx, &cutoff.scope.space_id).await?;
                            space.scope.check(&cutoff.scope)?;
                            if space_auth.is_some()
                                && space.space.lifecycle
                                    != notarium_core::auth::SpaceLifecycle::Active
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            if has_post_cutoff_purge_of_prior_note_tx(
                                tx,
                                &cutoff.scope,
                                cutoff.after,
                                space.last_seq,
                            )
                            .await?
                            {
                                return Err(
                                    DomainError::validation(ValidationReason::CursorStale).into()
                                );
                            }
                            let SeedRefresh::Ready { skipped_changed } = refresh_seed_placements(
                                tx,
                                &space,
                                &mut placements,
                                skipped.as_ref(),
                            )
                            .await?
                            else {
                                return Ok(Err((hydrated_notes, placements, thread_items)));
                            };
                            let mut extra_taint = notarium_core::auth::PendingTaint::CLEAN;
                            let mut head_advanced = false;
                            for (
                                note,
                                SeedPlacement {
                                    live,
                                    requires_head,
                                    ..
                                },
                            ) in hydrated_notes.iter_mut().zip(placements)
                            {
                                // Withdrawal of a returned note takes precedence over
                                // staleness checks on head advancement, witnesses, or skipped rows.
                                if let Some(auth) = &space_auth {
                                    extra_taint.merge(auth.check_read(&live.facts)?);
                                }
                                if requires_head && note.document.revision() != &live.revision {
                                    head_advanced = true;
                                }
                                note.current_ability_scope = live.ability_scope;
                                note.document.bind_current(live.facts, live.lifecycle)?;
                            }
                            let mut resolved_threads = Vec::with_capacity(thread_items.len());
                            if !thread_items.is_empty() {
                                let thread_ids: Vec<ChatThreadId> = thread_items
                                    .iter()
                                    .map(|item| item.thread.id.clone())
                                    .collect();
                                let live_heads = crate::chats::load_thread_heads_batch_tx(
                                    tx,
                                    &cutoff.scope.space_id,
                                    &thread_ids,
                                )
                                .await?;
                                for mut item in thread_items {
                                    if let Some(auth) = &space_auth {
                                        let live_head = live_heads
                                            .get(&item.thread.id)
                                            .ok_or(DomainError::ResourceNotFound)?;
                                        let live_mask = live_head.taint_mask();
                                        auth.can_view_chat_thread(
                                            &space.space,
                                            &live_head.thread_id,
                                            live_head.kind,
                                            &live_head.owner,
                                            live_head.project_folder.as_ref(),
                                            live_mask != 0,
                                        )?;
                                        let effective_mask = crate::chats::merge_thread_taint_mask(
                                            live_mask,
                                            item.rev_explicit_mask,
                                        );
                                        item.thread.taint_mask = effective_mask;
                                        item.thread.tainted = effective_mask != 0;
                                        extra_taint.merge(auth.check_chat_thread_read_mask(
                                            &space.space,
                                            &item.thread.id,
                                            item.thread.kind,
                                            &item.thread.owner,
                                            item.thread.project_folder.as_ref(),
                                            effective_mask,
                                        )?);
                                    } else {
                                        let live_mask = live_heads
                                            .get(&item.thread.id)
                                            .map_or(0, |head| head.taint_mask());
                                        let effective_mask = crate::chats::merge_thread_taint_mask(
                                            live_mask,
                                            item.rev_explicit_mask,
                                        );
                                        item.thread.taint_mask = effective_mask;
                                        item.thread.tainted = effective_mask != 0;
                                    }
                                    resolved_threads.push(item.thread);
                                }
                            }
                            // A head can become historical while its bytes are read outside SQL.
                            if head_advanced {
                                return Err(
                                    DomainError::validation(ValidationReason::CursorStale).into()
                                );
                            }
                            if let Some(witness) = witness {
                                witness.check(tx, &space, space_auth.as_ref()).await?;
                            }
                            if skipped_changed {
                                return Err(
                                    DomainError::validation(ValidationReason::CursorStale).into()
                                );
                            }
                            Ok(Ok((hydrated_notes, resolved_threads, extra_taint)))
                        })
                    })
                    .await?;
                match delivery {
                    Ok(page) => break page,
                    Err(pending) => (hydrated_notes, placements, thread_items) = pending,
                }
            };
            Ok((
                ChangeSeed {
                    notes,
                    threads,
                    cutoff: pinned_cutoff,
                    next: next_cursor,
                },
                extra_taint,
            ))
        }
        .await;
        match post_res {
            Ok((seed, extra_taint)) => {
                let mut seed_taint = boundary.to_pending();
                seed_taint.merge(extra_taint);
                Ok((seed, seed_taint))
            }
            Err(err) => match &space_auth {
                Some(auth) => boundary.finish_err_with_deadline(auth, deadline, &budget, err),
                None => Err(err),
            },
        }
    }
}

const SEED_PATHS_PER_READ: usize = 8;

struct SeedPlacement {
    at: SpaceSeq,
    live: LiveNoteFacts,
    requires_head: bool,
}

// A concurrent edit can invalidate placement proofs while we read CAS.
// Recheck only affected notes in bounded snapshots. A busy Space must
// still make progress when other notes keep changing between snapshots.
#[derive(Debug, PartialEq, Eq)]
enum SeedRefresh {
    Pending,
    Ready { skipped_changed: bool },
}

async fn refresh_seed_placements(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    placements: &mut [SeedPlacement],
    skipped: Option<&SkippedNotes>,
) -> Result<SeedRefresh, PortError> {
    let head = space.last_seq;
    let Some(oldest) = placements
        .iter()
        .map(|p| p.at)
        .chain(skipped.map(|s| s.at))
        .min()
    else {
        return Ok(SeedRefresh::Ready {
            skipped_changed: false,
        });
    };
    // Bound the journal span independently of the duration of the CAS
    // reads. Anything older is recomputed without relying on the log.
    let after = oldest.get().max(head.get().saturating_sub(1024));
    let mut skipped_changed = skipped.is_some_and(|s| s.at.get() < after);
    let mut changed = HashMap::new();
    if after < head.get() {
        let rows: Vec<(String, i64, String)> =
            crate::sql_exec::on_backend!(tx, |conn| sqlx::query_as(
                "SELECT entity_id, space_seq, entity_type FROM change_log
             WHERE space_id=$1 AND history_incarnation=$2 AND space_seq>$3
               AND entity_type IN ('note','folder') ORDER BY space_seq"
            )
            .bind(space.space.id.as_str())
            .bind(space.scope.incarnation.as_bytes().as_slice())
            .bind(after as i64)
            .fetch_all(&mut **conn)
            .await)
            .map_err(|err| {
                if tx.is_postgres() {
                    crate::runtime::pg_read_error("pg_seed_changes", err)
                } else {
                    internal_not_committed("sqlite_seed_changes", err.to_string())
                }
            })?;
        for (id, seq, kind) in rows {
            // A skipped row can become visible without any returned row
            // changing. Do not advance a public cursor across such a gap.
            if let Some(s) = skipped
                && seq > s.at.get() as i64
                && (kind == "folder" || (s.first <= id && id <= s.last))
            {
                skipped_changed = true;
            }
            changed.insert(id, seq);
        }
    }
    let mut current = FolderAncestryCache::default();
    let mut refreshed = 0;
    for SeedPlacement { at, live, .. } in placements {
        if *at == head && live.facts.space == space.space {
            continue;
        }
        let note = live
            .facts
            .note
            .as_ref()
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
        let modified = |id: &str| changed.get(id).is_some_and(|seq| *seq > at.get() as i64);
        if live.facts.space != space.space
            || at.get() < after
            || modified(note.as_str())
            || live
                .facts
                .ancestor_folders
                .iter()
                .any(|id| modified(id.as_str()))
        {
            if refreshed == SEED_PATHS_PER_READ {
                return Ok(SeedRefresh::Pending);
            }
            *live = current
                .live_note_facts(tx, &space.space, note, false)
                .await?
                .ok_or_else(|| DomainError::validation(ValidationReason::CursorStale))?;
            refreshed += 1;
        }
        *at = head;
    }
    Ok(SeedRefresh::Ready { skipped_changed })
}

// Only authorized rows can produce a public cursor. The private position
// also advances over rejected candidates, within one caller deadline.
struct SeedScan {
    cutoff: Option<SpaceSeq>,
    notes_phase: bool,
    after: Option<String>,
    remaining: usize,
    notes: Vec<PendingSeedNote>,
    threads: Vec<PendingSeedThread>,
    witness: Option<SeedWitness>,
    skipped: Option<SkippedNotes>,
}

// Bound memory for long runs of hidden rows, including a completely empty page.
#[derive(Clone)]
struct SkippedNotes {
    at: SpaceSeq,
    first: String,
    last: String,
}

// A cursor discloses a further eligible row, but not its body or taint.
#[derive(Clone)]
enum SeedWitness {
    Note {
        note: NoteId,
        required_head: Option<RevisionId>,
    },
    Thread(ChatThreadId),
}

impl SeedWitness {
    async fn check(
        self,
        tx: &mut BackendConn<'_>,
        space: &SpaceRecord,
        auth: Option<&EngineAuthContext>,
    ) -> Result<(), PortError> {
        let stale = || DomainError::validation(ValidationReason::CursorStale);
        match self {
            Self::Note {
                note,
                required_head,
            } => {
                let live = FolderAncestryCache::default()
                    .live_note_facts(tx, &space.space, &note, false)
                    .await?
                    .ok_or_else(stale)?;
                if required_head
                    .as_ref()
                    .is_some_and(|id| id != &live.revision)
                    || auth.is_some_and(|auth| auth.can_view_resource(&live.facts).is_err())
                {
                    return Err(stale().into());
                }
            }
            Self::Thread(id) => {
                let heads = crate::chats::load_thread_heads_batch_tx(
                    tx,
                    &space.space.id,
                    std::slice::from_ref(&id),
                )
                .await?;
                let head = heads.get(&id).ok_or_else(stale)?;
                if let Some(auth) = auth {
                    auth.can_view_chat_thread(
                        &space.space,
                        &id,
                        head.kind,
                        &head.owner,
                        head.project_folder.as_ref(),
                        head.taint_mask() != 0,
                    )
                    .map_err(|_| stale())?;
                }
            }
        }
        Ok(())
    }
}

struct PendingSeedThread {
    thread: ChatThread,
    rev_explicit_mask: u32,
}

#[derive(sqlx::FromRow)]
struct SeedNoteKey {
    note_id: String,
    parent_folder_id: String,
    doc_class: String,
    head_rev_id: String,
    project_memory: bool,
    lifecycle_state: String,
}

impl SeedScan {
    async fn advance(
        &mut self,
        tx: &mut BackendConn<'_>,
        space_rec: &SpaceRecord,
        auth: Option<&EngineAuthContext>,
        max_items: usize,
    ) -> Result<bool, PortError> {
        use crate::runtime::read_immutable_revision_with_size_tx;
        use notarium_core::document::charge_metadata;
        let scope_in = &space_rec.scope;
        let valid_cutoff = validate_snapshot_cutoff_tx(tx, scope_in, self.cutoff).await?;
        self.cutoff = Some(valid_cutoff);
        if valid_cutoff == SpaceSeq::ZERO {
            return Ok(true);
        }
        if has_post_cutoff_purge_of_prior_note_tx(tx, scope_in, valid_cutoff, space_rec.last_seq)
            .await?
        {
            return Err(DomainError::validation(ValidationReason::CursorStale).into());
        }

        if self.notes_phase {
            let mut visibility = SeedNoteVisibility {
                cutoff: valid_cutoff,
                live: FolderAncestryCache::default(),
                recorded: HistoricalFolderCache::default(),
            };
            // A long hidden run in a single folder only needs its live
            // assignment once. Bound independent deep paths and historical
            // revision lookups separately from the cheap key scan.
            let batch_size =
                if auth.is_some_and(|auth| !auth.can_access_space_wide(&space_rec.space.id)) {
                    512
                } else {
                    (max_items + 16) as i64
                };
            let candidates = seed_note_candidates_tx(
                tx,
                scope_in,
                valid_cutoff,
                self.after.as_deref(),
                batch_size,
            )
            .await?;
            let mut parents = BTreeMap::new();
            let mut revisions = 0;
            for key in &candidates {
                // One historical placement can need two distinct revisions
                // of every ancestor. Leave the next key for a fresh snapshot.
                if revisions == SEED_PATHS_PER_READ || visibility.recorded.read_historical_rows() {
                    return Ok(false);
                }
                let parent = FolderId::parse(&key.parent_folder_id)?;
                let class = doc_class_from_db(&key.doc_class)?;
                let count = parents.len();
                let (live, folder) =
                    match parents.entry((parent.clone(), class, key.project_memory)) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            if count == SEED_PATHS_PER_READ {
                                return Ok(false);
                            }
                            let ancestry = visibility
                                .live
                                .load_ancestry_tx(tx, &space_rec.space.id, &parent, false)
                                .await?;
                            entry.insert(ancestry.for_resource_scope(
                                &space_rec.space,
                                class,
                                key.project_memory,
                                None,
                            ))
                        }
                    };
                self.after = Some(key.note_id.clone());
                // A pinned ability can grant access to one particular note.
                live.note = Some(NoteId::parse(&key.note_id)?);
                if auth.is_some_and(|auth| auth.can_view_resource(live).is_err()) {
                    let skipped = self.skipped.get_or_insert_with(|| SkippedNotes {
                        at: space_rec.last_seq,
                        first: key.note_id.clone(),
                        last: String::new(),
                    });
                    skipped.last.clone_from(&key.note_id);
                    continue;
                }
                revisions += 1;

                let Some((rev_rec, bytes)) = read_immutable_revision_with_size_tx(
                    tx,
                    scope_in,
                    "note",
                    &key.note_id,
                    valid_cutoff,
                )
                .await?
                else {
                    return Err(DomainError::validation(ValidationReason::CursorStale).into());
                };

                let RevisionMetadataPayload::Note(note_meta) = rev_rec.metadata.payload else {
                    return Err(internal_not_committed(
                        "corrupt_seed_note_meta",
                        "non-note metadata on note revision",
                    ));
                };

                if live.note.as_ref() != Some(&note_meta.note_id) {
                    return Err(internal_not_committed(
                        "corrupt_seed_note_meta",
                        "revision owner mismatch",
                    ));
                }
                if note_meta.lifecycle == Lifecycle::Purged {
                    continue;
                }

                let Some(VisibleSeedNote {
                    facts: snap_facts,
                    ancestry,
                    lifecycle: recorded_lifecycle,
                    access,
                }) = visibility
                    .resolve_tx(
                        tx,
                        space_rec,
                        auth,
                        &note_meta,
                        rev_rec.revision_id.as_str() == key.head_rev_id,
                        rev_rec.visibility_seq,
                    )
                    .await?
                else {
                    continue;
                };

                if self.notes.len() == max_items {
                    self.witness = Some(SeedWitness::Note {
                        note: note_meta.note_id,
                        required_head: access
                            .deferred_origin
                            .is_some()
                            .then_some(rev_rec.revision_id),
                    });
                    return Ok(true);
                }
                charge_metadata(&mut self.remaining, bytes)?;
                let digest = note_meta
                    .content_digest
                    .or(rev_rec.content_digest)
                    .ok_or_else(|| DomainError::validation(ValidationReason::CursorStale))?;

                let NoteRevisionMetadata {
                    title,
                    byte_size,
                    evaluated_fields,
                    diagnostics,
                    ..
                } = note_meta;
                let mut provenance = ancestry.note_provenance(
                    &note_meta.note_id,
                    &note_meta.slug,
                    title,
                    rev_rec.actor_id,
                    note_meta.logical_updated_at.unwrap_or(rev_rec.created_at),
                );
                if let Some(auth) = auth
                    && !auth.can_access_space_wide(&space_rec.space.id)
                {
                    provenance.path = auth.visible_note_path(&snap_facts, &provenance.path)?;
                }
                let current = LiveNoteFacts {
                    facts: live.clone(),
                    lifecycle: combine_lifecycle(
                        lifecycle_from_db(&key.lifecycle_state)?,
                        folder.folder_lifecycle,
                    ),
                    revision: RevisionId::parse(&key.head_rev_id)?,
                    ability_scope: if class == DocClass::Skill {
                        folder.ability_scope(&space_rec.space)
                    } else {
                        None
                    },
                };
                if current.lifecycle == Lifecycle::Purged {
                    return Err(DomainError::validation(ValidationReason::CursorStale).into());
                }
                self.notes.push(PendingSeedNote {
                    current: (space_rec.last_seq, current),
                    note_id: note_meta.note_id,
                    revision_id: rev_rec.revision_id,
                    parent: crate::domain::common::note_parent(
                        auth,
                        &snap_facts,
                        note_meta.parent_folder_id,
                        &space_rec.root_folder_id,
                    ),
                    facts: snap_facts,
                    recorded_lifecycle,
                    access,
                    byte_size,
                    fields: evaluated_fields,
                    diagnostics,
                    digest,
                    provenance,
                });
            }

            if candidates.len() as i64 == batch_size {
                return Ok(false);
            }
            self.notes_phase = false;
            self.after = None;
            if !candidates.is_empty() {
                return Ok(false);
            }
        }

        let candidates = list_thread_keys_at_or_below_cutoff_tx(
            tx,
            scope_in,
            valid_cutoff,
            self.after.as_deref(),
            64,
        )
        .await?;
        for thread_key in &candidates {
            self.after = Some(thread_key.clone());
            let Some((rev_rec, bytes)) = read_immutable_revision_with_size_tx(
                tx,
                scope_in,
                "thread",
                thread_key,
                valid_cutoff,
            )
            .await?
            else {
                return Err(DomainError::validation(ValidationReason::CursorStale).into());
            };

            let RevisionMetadataPayload::Thread(ThreadRevisionMetadata {
                thread_id,
                kind,
                owner_id,
                project_folder_id,
                title,
                head_leaf_seq,
                taint_mask: rev_explicit_mask,
            }) = rev_rec.metadata.payload
            else {
                return Err(internal_not_committed(
                    "corrupt_seed_thread_meta",
                    "non-thread metadata on thread revision",
                ));
            };
            let rev_tainted = rev_explicit_mask != 0;

            if let Some(auth) = auth
                && auth
                    .can_view_chat_thread(
                        &space_rec.space,
                        &thread_id,
                        kind,
                        &owner_id,
                        project_folder_id.as_ref(),
                        rev_tainted,
                    )
                    .is_err()
            {
                continue;
            }

            if self.threads.len() + self.notes.len() == max_items {
                self.witness = Some(SeedWitness::Thread(thread_id));
                return Ok(true);
            }
            charge_metadata(&mut self.remaining, bytes)?;
            self.threads.push(PendingSeedThread {
                thread: ChatThread {
                    id: thread_id,
                    space: scope_in.space_id.clone(),
                    kind,
                    owner: owner_id,
                    project_folder: project_folder_id,
                    title: title.into(),
                    active_run: None,
                    head: head_leaf_seq,
                    revision: rev_rec.revision_id,
                    updated_seq: rev_rec.visibility_seq,
                    tainted: rev_tainted,
                    taint_mask: rev_explicit_mask,
                },
                rev_explicit_mask,
            });
        }

        Ok(candidates.len() < 64)
    }
}

struct SeedNoteVisibility {
    cutoff: SpaceSeq,
    live: FolderAncestryCache,
    recorded: HistoricalFolderCache,
}

struct VisibleSeedNote {
    facts: ResourceFacts,
    ancestry: FolderAncestryFacts,
    lifecycle: Lifecycle,
    access: RevisionAccess,
}

impl SeedNoteVisibility {
    async fn resolve_tx(
        &mut self,
        tx: &mut BackendConn<'_>,
        space: &SpaceRecord,
        auth: Option<&EngineAuthContext>,
        note: &NoteRevisionMetadata,
        is_head: bool,
        recorded_at: SpaceSeq,
    ) -> Result<Option<VisibleSeedNote>, PortError> {
        let (facts, ancestry) = self
            .recorded
            .build_resource_facts_at_cut_tx(
                tx,
                &space.scope,
                &space.space,
                self.cutoff,
                &self.live,
                &note.parent_folder_id,
                note.doc_class,
                note.memory_slot.as_ref(),
                Some(note.note_id.clone()),
                false,
            )
            .await?;
        let lifecycle = combine_lifecycle(note.lifecycle, ancestry.folder_lifecycle);
        if lifecycle == Lifecycle::Purged {
            return Ok(None);
        }
        if let Some(auth) = auth
            && auth.can_view_resource(&facts).is_err()
        {
            return Ok(None);
        }
        let access = self
            .recorded
            .revision_access_tx(
                tx,
                space,
                &self.live,
                self.cutoff,
                recorded_at,
                is_head,
                &facts,
                note.memory_slot.as_ref(),
                note.lifecycle,
            )
            .await?;
        if auth.is_some_and(|auth| !access.visible_to(auth)) {
            return Ok(None);
        }
        Ok(Some(VisibleSeedNote {
            facts,
            ancestry,
            lifecycle,
            access,
        }))
    }
}

struct PendingSeedNote {
    current: (SpaceSeq, LiveNoteFacts),
    access: RevisionAccess,
    parent: Option<FolderId>,
    note_id: NoteId,
    revision_id: RevisionId,
    facts: ResourceFacts,
    recorded_lifecycle: Lifecycle,
    byte_size: u64,
    fields: BTreeMap<String, FieldObservation<FieldValue>>,
    diagnostics: Vec<notarium_core::error::Diagnostic>,
    digest: ContentDigest,
    provenance: notarium_core::ports::NoteProvenance,
}

struct RawChangePayload {
    codec: String,
    erased_by_purge: Option<i64>,
    effect_msgpack: Option<Vec<u8>>,
}

/// Only activity responses need the title and path components. The ordinary
/// change feed uses the revision identity, class and placement for authorization.
pub(crate) struct LogRevision {
    pub(crate) revision_id: RevisionId,
    pub(crate) space_seq: SpaceSeq,
    pub(crate) visibility_seq: SpaceSeq,
    pub(crate) note: Option<(FolderId, DocClass)>,
    pub(crate) memory_slot: Option<MemorySlotBinding>,
    attribution: Option<LogAttribution>,
}

struct LogAttribution {
    slug: String,
    title: String,
    actor: notarium_core::ids::PrincipalId,
    updated_at: notarium_core::value::Timestamp,
}

impl LogRevision {
    pub(crate) fn project(
        record: crate::runtime::StoredRevisionRecord,
        with_provenance: bool,
    ) -> Self {
        let (note, memory_slot, attribution) = match record.metadata.payload {
            RevisionMetadataPayload::Note(meta) => (
                Some((meta.parent_folder_id, meta.doc_class)),
                meta.memory_slot,
                with_provenance.then(|| LogAttribution {
                    slug: meta.slug,
                    title: meta.title,
                    actor: record.actor_id,
                    updated_at: meta.logical_updated_at.unwrap_or(record.created_at),
                }),
            ),
            _ => (None, None, None),
        };
        Self {
            revision_id: record.revision_id,
            space_seq: record.space_seq,
            visibility_seq: record.visibility_seq,
            note,
            memory_slot,
            attribution,
        }
    }

    pub(crate) fn provenance(
        &self,
        ancestry: &crate::domain::common::FolderAncestryFacts,
        note: &NoteId,
    ) -> Option<notarium_core::ports::NoteProvenance> {
        let details = self.attribution.as_ref()?;
        Some(ancestry.note_provenance(
            note,
            &details.slug,
            details.title.clone(),
            details.actor.clone(),
            details.updated_at,
        ))
    }
}

struct RawChangeLogRow {
    space_seq: i64,
    command_first_seq: i64,
    command_last_seq: i64,
    entity_type: String,
    entity_id: String,
    op_kind: String,
    folder_command: Option<String>,
    folder_effects: i64,
    rev_id: String,
    lifecycle_state: String,
    doc_class: Option<String>,
    payload_id: Option<String>,
    payload: Option<RawChangePayload>,
    preloaded_rev: Option<Result<LogRevision, PortError>>,
}

async fn load_log_rows(
    tx: &mut BackendConn<'_>,
    after: &ChangeCursor,
    through: SpaceSeq,
    limit: PageLimit,
    preload_revisions: bool,
    with_provenance: bool,
) -> Result<(Vec<RawChangeLogRow>, bool), PortError> {
    load_log_rows_with_budget(
        tx,
        after,
        through,
        limit,
        preload_revisions,
        with_provenance,
        notarium_core::document::MAX_BATCH_METADATA_BYTES,
    )
    .await
}

async fn load_log_rows_with_budget(
    tx: &mut BackendConn<'_>,
    after: &ChangeCursor,
    through: SpaceSeq,
    limit: PageLimit,
    preload_revisions: bool,
    with_provenance: bool,
    mut title_remaining: usize,
) -> Result<(Vec<RawChangeLogRow>, bool), PortError> {
    use futures_util::TryStreamExt;

    // Put the folder guard in the command key. With a separate ON predicate,
    // SQLite probes the command index for every note in the log.
    let sql = if preload_revisions {
        "SELECT cl.space_seq, cl.command_first_seq, cl.command_last_seq,
                cl.entity_type, cl.entity_id, cl.op_kind, cl.rev_id,
                cl.lifecycle_state, cl.doc_class, cl.payload_id, cl.folder_effects,
                cc.command_kind AS folder_command,
                cp.codec AS cp_codec, cp.erased_by_purge AS cp_erased,
                cp.effect_msgpack AS cp_msgpack,
                r.rev_id AS rev_hit_id, r.space_seq AS rev_space_seq,
                r.visibility_seq AS rev_vis_seq, r.content_blake3 AS rev_blake3,
                r.metadata_msgpack AS rev_meta, r.actor_id AS rev_actor,
                r.agent_run_id AS rev_run_id, r.restored_from_rev_id AS rev_restored,
                r.created_at_sec AS rev_sec, r.created_at_nsec AS rev_nsec
         FROM change_log cl
         LEFT JOIN change_commands cc
           ON cc.space_id = cl.space_id AND cc.history_incarnation = cl.history_incarnation
          AND cc.command_id = CASE WHEN cl.entity_type = 'folder' THEN cl.command_id END
         LEFT JOIN change_payloads cp
           ON cp.space_id = cl.space_id AND cp.payload_id = cl.payload_id
         LEFT JOIN revisions r
           ON r.space_id = cl.space_id AND r.rev_id = cl.rev_id
          AND cl.entity_type = 'note'
          AND r.entity_type = 'note' AND r.entity_key = cl.entity_id
          AND r.visibility_seq = cl.command_last_seq
          AND r.space_seq = cl.command_last_seq
         WHERE cl.space_id = $1 AND cl.history_incarnation = $2
           AND cl.space_seq > $3 AND cl.space_seq <= $4
         ORDER BY cl.space_seq ASC
         LIMIT $5"
    } else {
        "SELECT cl.space_seq, cl.command_first_seq, cl.command_last_seq,
                cl.entity_type, cl.entity_id, cl.op_kind, cl.rev_id,
                cl.lifecycle_state, cl.doc_class, cl.payload_id, cl.folder_effects,
                cc.command_kind AS folder_command,
                cp.codec AS cp_codec, cp.erased_by_purge AS cp_erased,
                cp.effect_msgpack AS cp_msgpack
         FROM change_log cl
         LEFT JOIN change_commands cc
           ON cc.space_id = cl.space_id AND cc.history_incarnation = cl.history_incarnation
          AND cc.command_id = CASE WHEN cl.entity_type = 'folder' THEN cl.command_id END
         LEFT JOIN change_payloads cp
           ON cp.space_id = cl.space_id AND cp.payload_id = cl.payload_id
         WHERE cl.space_id = $1 AND cl.history_incarnation = $2
           AND cl.space_seq > $3 AND cl.space_seq <= $4
         ORDER BY cl.space_seq ASC
         LIMIT $5"
    };
    let size = usize::from(limit.get());
    let mut rows = Vec::with_capacity(size);
    let mut has_more = false;
    macro_rules! read_rows {
        ($conn:expr, $int:ty, $error:expr) => {{
            let mut stream = sqlx::query(sql)
                .bind(after.scope.space_id.as_str())
                .bind(after.scope.incarnation.as_bytes().as_slice())
                .bind(after.after.get() as i64)
                .bind(through.get() as i64)
                .bind(i64::from(limit.get()) + 1)
                .fetch($conn);
            while let Some(row) = stream.try_next().await.map_err($error)? {
                if rows.len() == size {
                    // The lookahead only indicates whether there is another page.
                    has_more = true;
                    continue;
                }
                // Effects are writer-bounded to 64 KiB. Keep their original decode
                // order, but never retain whole immutable snapshots across rows.
                let payload =
                    row.get::<Option<String>, _>("cp_codec")
                        .map(|codec| RawChangePayload {
                            codec,
                            erased_by_purge: row.get::<Option<$int>, _>("cp_erased").map(i64::from),
                            effect_msgpack: row.get("cp_msgpack"),
                        });
                let preloaded_rev = if preload_revisions {
                    row.get::<Option<&str>, _>("rev_hit_id")
                        .map(|rev_id| {
                            crate::runtime::decode_stored_revision_row(
                                rev_id,
                                row.get("rev_space_seq"),
                                row.get("rev_vis_seq"),
                                row.get("rev_blake3"),
                                row.get("rev_meta"),
                                row.get("rev_actor"),
                                row.get("rev_run_id"),
                                row.get("rev_restored"),
                                row.get("rev_sec"),
                                row.get::<$int, _>("rev_nsec") as i32,
                            )
                            .map(|record| LogRevision::project(record, with_provenance))
                        })
                        .filter(|hit| {
                            // This cache precedes visibility checks. Fall back to a
                            // single revision read on overflow so hidden titles cannot
                            // reject an otherwise valid page. Keep errors in row order.
                            let Ok(LogRevision {
                                attribution: Some(details),
                                ..
                            }) = hit
                            else {
                                return true;
                            };
                            notarium_core::document::charge_metadata(
                                &mut title_remaining,
                                details.title.len(),
                            )
                            .is_ok()
                        })
                } else {
                    None
                };
                rows.push(RawChangeLogRow {
                    space_seq: row.get("space_seq"),
                    command_first_seq: row.get("command_first_seq"),
                    command_last_seq: row.get("command_last_seq"),
                    entity_type: row.get("entity_type"),
                    entity_id: row.get("entity_id"),
                    op_kind: row.get("op_kind"),
                    folder_command: row.get("folder_command"),
                    folder_effects: i64::from(row.get::<$int, _>("folder_effects")),
                    rev_id: row.get("rev_id"),
                    lifecycle_state: row.get("lifecycle_state"),
                    doc_class: row.get("doc_class"),
                    payload_id: row.get("payload_id"),
                    payload,
                    preloaded_rev,
                });
            }
        }};
    }
    match tx {
        BackendConn::Sqlite(conn) => read_rows!(&mut **conn, i64, |err| {
            internal_not_committed("sqlite_read_change_log", err.to_string())
        }),
        BackendConn::Postgres(conn) => read_rows!(&mut **conn, i32, |err| {
            crate::runtime::pg_read_error("pg_read_change_log", err)
        }),
    }
    Ok((rows, has_more))
}

/// Validate and decode persisted `change_log.folder_effects` bits.
pub fn decode_folder_effects(
    entity_type: &str,
    bits: i64,
) -> Result<notarium_core::ports::FolderChangeEffects, PortError> {
    let effects = u8::try_from(bits)
        .ok()
        .and_then(notarium_core::ports::FolderChangeEffects::from_bits)
        .ok_or_else(|| {
            internal_not_committed(
                "corrupt_folder_effects",
                format!("invalid folder_effects bitmask {bits}"),
            )
        })?;
    if entity_type != "folder" && !effects.is_empty() {
        return Err(internal_not_committed(
            "corrupt_folder_effects",
            "non-folder change_log row cannot carry folder_effects",
        ));
    }
    Ok(effects)
}

/// Decode the event fields shared by change pages and offline verification.
/// A job or purge can publish a revision ID without a retained revision row.
pub fn decode_change_event(
    entity_type: &str,
    entity_id: &str,
    op_kind: &str,
    rev_id: &str,
    lifecycle_state: &str,
    doc_class: Option<&str>,
) -> Result<
    (
        EntityId,
        ChangeKind,
        RevisionId,
        Lifecycle,
        Option<DocClass>,
    ),
    PortError,
> {
    let entity = parse_change_entity(entity_type, entity_id)?;
    let kind = parse_change_kind(op_kind)?;
    let revision = RevisionId::parse(rev_id).map_err(|_| {
        internal_not_committed("corrupt_change_rev", "invalid rev_id in change_log")
    })?;
    let lifecycle = lifecycle_from_db(lifecycle_state)?;
    let class = doc_class.map(doc_class_from_db).transpose()?;
    Ok((entity, kind, revision, lifecycle, class))
}

fn parse_change_entity(entity_type: &str, entity_id: &str) -> Result<EntityId, PortError> {
    match entity_type {
        "note" => Ok(EntityId::Note(NoteId::parse(entity_id).map_err(|_| {
            internal_not_committed("corrupt_change_note_id", "invalid NoteId in change_log")
        })?)),
        "folder" => Ok(EntityId::Folder(FolderId::parse(entity_id).map_err(
            |_| internal_not_committed("corrupt_change_folder_id", "invalid FolderId"),
        )?)),
        "thread" => Ok(EntityId::Thread(ChatThreadId::parse(entity_id).map_err(
            |_| internal_not_committed("corrupt_change_thread_id", "invalid ChatThreadId"),
        )?)),
        "job" => Ok(EntityId::Job(JobId::parse(entity_id).map_err(|_| {
            internal_not_committed("corrupt_change_job_id", "invalid JobId")
        })?)),
        other => Err(internal_not_committed(
            "corrupt_change_entity_type",
            format!("unexpected entity_type '{other}'"),
        )),
    }
}

fn parse_change_kind(op_kind: &str) -> Result<ChangeKind, PortError> {
    match op_kind {
        "create" => Ok(ChangeKind::Create),
        "edit" => Ok(ChangeKind::Edit),
        "move" => Ok(ChangeKind::Move),
        "rename" => Ok(ChangeKind::Rename),
        "trash" => Ok(ChangeKind::Trash),
        "restore" => Ok(ChangeKind::Restore),
        "purge" => Ok(ChangeKind::Purge),
        "redact" => Ok(ChangeKind::Redact),
        other => Err(internal_not_committed(
            "corrupt_change_op_kind",
            format!("unexpected op_kind '{other}'"),
        )),
    }
}

fn default_effect_for_op(
    entity_type: &str,
    op_kind: &str,
    folder_command: Option<&str>,
) -> MutationEffect {
    match (entity_type, op_kind) {
        (_, "purge" | "move" | "rename") | ("folder", "create" | "trash" | "restore") => {
            MutationEffect::AwaitProjection {
                reason: AwaitReason::Structural,
            }
        }
        _ => folder_command.map_or(
            MutationEffect::NoRelevantEffect,
            default_effect_without_payload,
        ),
    }
}

fn default_effect_without_payload(command_kind: &str) -> MutationEffect {
    match command_kind {
        "create_folder"
        | "set_folder_lifecycle"
        | "move_folder"
        | "rename_folder"
        | "rename_project"
        | "mark_project"
        | "set_project_archived"
        | "purge_note"
        | "mint_and_purge" => MutationEffect::AwaitProjection {
            reason: AwaitReason::Structural,
        },
        "rollback_agent_run" => MutationEffect::AwaitProjection {
            reason: AwaitReason::Bulk,
        },
        _ => MutationEffect::NoRelevantEffect,
    }
}

async fn load_decoded_effect_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    payload_id: &str,
    command_range: CommandSeqRange,
    command_kind: Option<&str>,
) -> Result<MutationEffect, PortError> {
    let space_id = &scope.space_id;
    let raw: Option<(String, i64, Option<Vec<u8>>)> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT codec, erased_by_purge, effect_msgpack FROM change_payloads
                 WHERE space_id = ? AND payload_id = ?",
            )
            .bind(space_id.as_str())
            .bind(payload_id)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_change_pay", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("codec"),
                    row.get::<i64, _>("erased_by_purge"),
                    row.get("effect_msgpack"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT codec, erased_by_purge, effect_msgpack FROM change_payloads
                 WHERE space_id = $1 AND payload_id = $2",
            )
            .bind(space_id.as_str())
            .bind(payload_id)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_change_pay", err))?;
            r.map(|row| {
                (
                    row.get("codec"),
                    i64::from(row.get::<i32, _>("erased_by_purge")),
                    row.get("effect_msgpack"),
                )
            })
        }
    };

    decode_change_payload_row(
        scope,
        payload_id,
        raw.as_ref()
            .map(|(codec, erased, bytes)| (codec.as_str(), Some(*erased), bytes.as_deref())),
        command_range,
        command_kind,
    )
}

type RawChangePayloadRef<'a> = (&'a str, Option<i64>, Option<&'a [u8]>);

fn decode_change_payload_row(
    scope: &HistoryScope,
    payload_id: &str,
    raw: Option<RawChangePayloadRef<'_>>,
    command_range: CommandSeqRange,
    command_kind: Option<&str>,
) -> Result<MutationEffect, PortError> {
    let Some((codec, erased, bytes_opt)) = raw else {
        return Err(internal_not_committed(
            "missing_change_payload",
            format!("change_payload '{payload_id}' missing"),
        ));
    };

    if codec != EFFECT_CODEC_V1 {
        return Err(internal_not_committed(
            "unexpected_change_payload_codec",
            format!("expected {EFFECT_CODEC_V1}, got {codec}"),
        ));
    }

    let bytes = match (erased, bytes_opt) {
        (Some(0), Some(bytes)) => bytes,
        (Some(1), None) => {
            // Erased payload => mandatory `PurgeResync` with zero sequence holes in `change_log`!
            return Err(DomainError::validation(ValidationReason::PurgeResync).into());
        }
        (erased_val, has_bytes) => {
            return Err(internal_not_committed(
                "corrupt_change_payload",
                format!(
                    "inconsistent change_payloads row '{payload_id}': erased_by_purge={erased_val:?}, has_effect_msgpack={}",
                    has_bytes.is_some()
                ),
            ));
        }
    };

    let env = EffectEnvelopeV1::decode(bytes)?;
    // Restores rebind the enclosing journal to a new history without rewriting
    // preserved immutable payloads. The command lookup already checks that history.
    if env.scope.space_id != scope.space_id
        || env.command_range != command_range
        || command_kind.is_some_and(|kind| kind != env.command_kind)
    {
        return Err(internal_not_committed(
            "corrupt_change_payload_scope",
            "change effect does not match its command",
        ));
    }
    Ok(env.to_mutation_effect(bytes.len()))
}

pub(crate) async fn resolve_receipt_effect_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    command_end: SpaceSeq,
) -> Result<(Option<String>, MutationEffect), PortError> {
    let seq_i64 = command_end.get() as i64;
    let cmd_row: Option<(String, i64, Option<String>)> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT command_kind, first_seq, payload_id FROM change_commands
                 WHERE space_id = ? AND history_incarnation = ? AND last_seq = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(seq_i64)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_resolve_rcpt_cmd", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("command_kind"),
                    row.get("first_seq"),
                    row.get("payload_id"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT command_kind, first_seq, payload_id FROM change_commands
                 WHERE space_id = $1 AND history_incarnation = $2 AND last_seq = $3",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(seq_i64)
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_resolve_rcpt_cmd", err))?;
            r.map(|row| {
                (
                    row.get("command_kind"),
                    row.get("first_seq"),
                    row.get("payload_id"),
                )
            })
        }
    };

    let Some((command_kind, first_seq, payload_id_opt)) = cmd_row else {
        return Ok((
            None,
            MutationEffect::AwaitProjection {
                reason: AwaitReason::UnknownEffect,
            },
        ));
    };

    let range = CommandSeqRange::new(i64_to_space_seq(first_seq)?, command_end)?;
    let effect = match payload_id_opt {
        None => default_effect_without_payload(&command_kind),
        Some(pid) => {
            match load_decoded_effect_tx(tx, scope, &pid, range, Some(&command_kind)).await {
                Ok(eff) => {
                    verify_overlay_versions_retained_tx(tx, scope, command_end, &command_kind, eff)
                        .await?
                }
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::PurgeResync =>
                {
                    MutationEffect::AwaitProjection {
                        reason: AwaitReason::UnavailableVersion,
                    }
                }
                Err(other) => return Err(other),
            }
        }
    };

    Ok((Some(command_kind), effect))
}

async fn verify_overlay_versions_retained_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    command_end_seq: SpaceSeq,
    command_kind: &str,
    effect: MutationEffect,
) -> Result<MutationEffect, PortError> {
    let MutationEffect::Notes {
        versions,
        payload_bytes,
    } = effect
    else {
        return Ok(effect);
    };

    if command_kind == "move_board_card" {
        // Each affected card has one rank event. An overlay requires every exact rank
        // revision retained at this cut, including materialized and rebalanced neighbors.
        let count: i64 = match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query_scalar(
                    "SELECT count(*) FROM change_commands c JOIN change_log e
                 ON e.space_id=c.space_id AND e.space_seq BETWEEN c.first_seq AND c.last_seq
                 JOIN revisions r ON r.space_id=e.space_id AND r.rev_id=e.rev_id
                 WHERE c.space_id=? AND c.history_incarnation=? AND c.last_seq=?
                   AND e.op_kind='move' AND r.entity_type='rank' AND r.visibility_seq=c.last_seq",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(command_end_seq.get() as i64)
                .fetch_one(&mut **conn)
                .await
            }
            BackendConn::Postgres(conn) => {
                sqlx::query_scalar(
                    "SELECT count(*) FROM change_commands c JOIN change_log e
                 ON e.space_id=c.space_id AND e.space_seq BETWEEN c.first_seq AND c.last_seq
                 JOIN revisions r ON r.space_id=e.space_id AND r.rev_id=e.rev_id
                 WHERE c.space_id=$1 AND c.history_incarnation=$2 AND c.last_seq=$3
                   AND e.op_kind='move' AND r.entity_type='rank' AND r.visibility_seq=c.last_seq",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(command_end_seq.get() as i64)
                .fetch_one(&mut **conn)
                .await
            }
        }
        .map_err(|err| crate::runtime::pg_read_error("read_retained_board_ranks", err))?;
        if count != versions.len() as i64 {
            return Ok(MutationEffect::AwaitProjection {
                reason: AwaitReason::UnavailableVersion,
            });
        }
    }
    for ver in &versions {
        if crate::runtime::is_note_purge_fenced_tx(tx, &scope.space_id, ver.note_id.as_str())
            .await?
        {
            return Ok(MutationEffect::AwaitProjection {
                reason: AwaitReason::UnavailableVersion,
            });
        }
        let exists: Option<i64> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_scalar(
                "SELECT 1 FROM revisions
                 WHERE space_id = ? AND history_incarnation = ?
                   AND entity_type = 'note' AND entity_key = ? AND rev_id = ?
                 LIMIT 1",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(ver.note_id.as_str())
            .bind(ver.revision.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_check_overlay_rev", err.to_string()))?,
            BackendConn::Postgres(conn) => sqlx::query_scalar(
                "SELECT 1::BIGINT FROM revisions
                 WHERE space_id = $1 AND history_incarnation = $2
                   AND entity_type = 'note' AND entity_key = $3 AND rev_id = $4
                 LIMIT 1",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(ver.note_id.as_str())
            .bind(ver.revision.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_check_overlay_rev", err))?,
        };
        if exists.is_none() {
            return Ok(MutationEffect::AwaitProjection {
                reason: AwaitReason::UnavailableVersion,
            });
        }
    }

    Ok(MutationEffect::Notes {
        versions,
        payload_bytes,
    })
}

async fn last_complete_command_end_at_or_below_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    at_or_below: SpaceSeq,
) -> Result<SpaceSeq, PortError> {
    if at_or_below == SpaceSeq::ZERO {
        return Ok(SpaceSeq::ZERO);
    }
    let bound_i64 = at_or_below.get() as i64;
    let raw_max: i64 = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT COALESCE(MAX(last_seq), 0) FROM change_commands
             WHERE space_id = ? AND history_incarnation = ? AND last_seq <= ?",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(bound_i64)
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_max_complete_cmd", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT COALESCE(MAX(last_seq), 0)::BIGINT FROM change_commands
             WHERE space_id = $1 AND history_incarnation = $2 AND last_seq <= $3",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(bound_i64)
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_max_complete_cmd", err))?,
    };
    Ok(i64_to_space_seq(raw_max)?)
}

async fn has_erased_change_payload_in_range_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    after_seq: SpaceSeq,
    through_seq: SpaceSeq,
) -> Result<bool, PortError> {
    let after_i64 = after_seq.get() as i64;
    let through_i64 = through_seq.get() as i64;
    type PayloadRangeRow = (Option<String>, Option<i64>, i64);
    let rows: Vec<PayloadRangeRow> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT DISTINCT cp.codec, cp.erased_by_purge,
                    CASE WHEN cp.effect_msgpack IS NOT NULL THEN 1 ELSE 0 END
             FROM change_commands cc
             LEFT JOIN change_payloads cp
               ON cp.space_id = cc.space_id AND cp.payload_id = cc.payload_id
             WHERE cc.space_id = ? AND cc.history_incarnation = ?
               AND cc.last_seq > ? AND cc.first_seq <= ?
               AND cc.payload_id IS NOT NULL
               AND (cp.payload_id IS NULL OR cp.erased_by_purge <> 0 OR cp.codec <> ? OR cp.effect_msgpack IS NULL)",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(after_i64)
        .bind(through_i64)
        .bind(EFFECT_CODEC_V1)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_check_erased_range", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT DISTINCT cp.codec, cp.erased_by_purge::BIGINT,
                    CASE WHEN cp.effect_msgpack IS NOT NULL THEN 1::BIGINT ELSE 0::BIGINT END
             FROM change_commands cc
             LEFT JOIN change_payloads cp
               ON cp.space_id = cc.space_id AND cp.payload_id = cc.payload_id
             WHERE cc.space_id = $1 AND cc.history_incarnation = $2
               AND cc.last_seq > $3 AND cc.first_seq <= $4
               AND cc.payload_id IS NOT NULL
               AND (cp.payload_id IS NULL OR cp.erased_by_purge <> 0 OR cp.codec <> $5 OR cp.effect_msgpack IS NULL)",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(after_i64)
        .bind(through_i64)
        .bind(EFFECT_CODEC_V1)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_check_erased_range", err))?,
    };
    let mut erased = false;
    for (codec_opt, erased_flag_opt, has_msgpack) in rows {
        let Some(codec) = codec_opt else {
            return Err(internal_not_committed(
                "missing_change_payload",
                "change command references missing change_payloads row",
            ));
        };
        if codec != EFFECT_CODEC_V1 {
            return Err(internal_not_committed(
                "corrupt_change_payload",
                format!("unexpected change payload codec {codec}"),
            ));
        }
        match (erased_flag_opt, has_msgpack != 0) {
            (Some(1), false) => erased = true,
            (Some(0), true) => {}
            _ => {
                return Err(internal_not_committed(
                    "corrupt_change_payload",
                    format!(
                        "inconsistent change payload erasure state (erased_by_purge={erased_flag_opt:?}, has_msgpack={})",
                        has_msgpack != 0
                    ),
                ));
            }
        }
    }
    Ok(erased)
}

pub(crate) async fn has_post_cutoff_purge_of_prior_note_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    valid_cutoff: SpaceSeq,
    snapshot_head: SpaceSeq,
) -> Result<bool, PortError> {
    if valid_cutoff == snapshot_head {
        return Ok(false);
    }
    // Even a purged identity retains its head and original creation sequence.
    const STALE: &str = "SELECT EXISTS (
        SELECT 1 FROM revision_purge_fences f
        WHERE f.space_id = $1 AND f.history_incarnation = $2 AND f.purge_seq > $3
          AND (SELECT n.created_seq FROM note_heads n
               WHERE n.space_id = f.space_id AND n.note_id = f.note_id) <= $3
    )";
    let cut = valid_cutoff.get() as i64;
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(STALE)
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(cut)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_check_post_cutoff_purge", err.to_string())
            }),
        BackendConn::Postgres(conn) => sqlx::query_scalar(STALE)
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(cut)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_check_post_cutoff_purge", err)),
    }
}

async fn seed_note_candidates_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    after_key: Option<&str>,
    limit: i64,
) -> Result<Vec<SeedNoteKey>, PortError> {
    // The enclosing snapshot has checked the space incarnation. Head identity and
    // creation sequence survive edits, trash and purge; revisions supply the state at the cut.
    const PAGE_SQLITE: &str =
        "SELECT note_id, parent_folder_id, doc_class, head_rev_id, lifecycle_state,
        COALESCE(memory_slot_kind='project',FALSE) AS project_memory FROM note_heads
        WHERE space_id = $1 AND note_id > $2 AND created_seq <= $3 AND lifecycle_state<>'purged'
          AND NOT EXISTS (SELECT 1 FROM revision_purge_fences p
                          WHERE p.space_id=$1 AND p.note_id=note_heads.note_id)
        ORDER BY note_id LIMIT $4";
    const PAGE_PG: &str = "SELECT note_id, parent_folder_id, doc_class, head_rev_id, lifecycle_state,
        COALESCE(memory_slot_kind='project',FALSE) AS project_memory FROM note_heads
        WHERE space_id = $1 AND note_id COLLATE \"C\" > $2 AND created_seq <= $3 AND lifecycle_state<>'purged'
          AND NOT EXISTS (SELECT 1 FROM revision_purge_fences p
                          WHERE p.space_id=$1 AND p.note_id=note_heads.note_id)
        ORDER BY note_id COLLATE \"C\" LIMIT $4";
    let after = after_key.unwrap_or(""); // All NoteIds are nonempty.
    let cut = cutoff.get() as i64;
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(PAGE_SQLITE)
            .bind(scope.space_id.as_str())
            .bind(after)
            .bind(cut)
            .bind(limit)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_seed_note_keys", err.to_string())),
        BackendConn::Postgres(conn) => sqlx::query_as(PAGE_PG)
            .bind(scope.space_id.as_str())
            .bind(after)
            .bind(cut)
            .bind(limit)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_seed_note_keys", err)),
    }
}

pub(crate) async fn list_thread_keys_at_or_below_cutoff_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    after_key: Option<&str>,
    limit: i64,
) -> Result<Vec<String>, PortError> {
    const PAGE_SQLITE: &str = "SELECT thread_id FROM chat_threads
        WHERE space_id = $1 AND thread_id > $2 AND created_seq <= $3 AND history_incarnation = $4
        ORDER BY thread_id LIMIT $5";
    const PAGE_PG: &str = "SELECT thread_id FROM chat_threads
        WHERE space_id = $1 AND thread_id COLLATE \"C\" > $2 AND created_seq <= $3 AND history_incarnation = $4
        ORDER BY thread_id COLLATE \"C\" LIMIT $5";
    let after = after_key.unwrap_or(""); // All ChatThreadIds are nonempty.
    let cut = cutoff.get() as i64;
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(PAGE_SQLITE)
            .bind(scope.space_id.as_str())
            .bind(after)
            .bind(cut)
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(limit)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_seed_thread_keys", err.to_string())),
        BackendConn::Postgres(conn) => sqlx::query_scalar(PAGE_PG)
            .bind(scope.space_id.as_str())
            .bind(after)
            .bind(cut)
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(limit)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_seed_thread_keys", err)),
    }
}

#[test]
fn folder_edits_without_payload_preserve_structural_receipts() {
    for command in ["mark_project", "set_project_archived"] {
        assert!(matches!(
            default_effect_for_op("folder", "edit", Some(command)),
            MutationEffect::AwaitProjection {
                reason: AwaitReason::Structural
            },
        ));
    }
    assert!(matches!(
        default_effect_for_op("folder", "edit", Some("set_folder_write_lock")),
        MutationEffect::NoRelevantEffect
    ));
}

#[tokio::test]
async fn change_log_projects_receipts_and_defers_revision_errors() {
    use crate::codec::RevisionMetadataEnvelope;
    use notarium_core::ids::PrincipalId;
    use sqlx::Connection;

    let after = ChangeCursor {
        scope: HistoryScope {
            space_id: SpaceId::from_bytes([1; 16]),
            incarnation: HistoryIncarnation::from_bytes([2; 16]),
        },
        after: SpaceSeq::ZERO,
    };
    let note = NoteId::from_bytes([3; 16]);
    let folder = FolderId::from_bytes([4; 16]);
    let mut metadata =
        RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(NoteRevisionMetadata {
            folder_page: false,
            memory_slot: None,
            note_id: note.clone(),
            parent_folder_id: folder.clone(),
            is_root_child: true,
            slug: "note".into(),
            slug_fold: "note".into(),
            title: "Short".into(),
            doc_class: DocClass::UserDoc,
            lifecycle: Lifecycle::Active,
            visibility_mask: 0,
            byte_size: 10,
            content_digest: Some(ContentDigest::from_bytes([5; 32])),
            schema_revision: None,
            raw_fields: Some(BTreeMap::new()),
            evaluated_fields: BTreeMap::from([("k".repeat(4096), FieldObservation::Absent)]),
            diagnostics: Vec::new(),
            logical_updated_at: None,
        }));
    let mut conn = sqlx::SqliteConnection::connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE change_log AS
         SELECT ?1 AS space_id, ?2 AS history_incarnation, n AS space_seq, n AS command_first_seq,
                n AS command_last_seq, 'note' AS entity_type, ?3 AS entity_id, 'edit' AS op_kind,
                CASE n WHEN 1 THEN ?4 ELSE ?5 END AS rev_id, 'active' AS lifecycle_state,
                'user-doc' AS doc_class, NULL AS payload_id, n AS command_id,
                0 AS folder_effects
         FROM (SELECT 1 AS n UNION ALL SELECT 2)",
    )
    .bind(after.scope.space_id.as_str())
    .bind(after.scope.incarnation.as_bytes().as_slice())
    .bind(note.as_str())
    .bind(RevisionId::from_bytes([6; 16]).as_str())
    .bind(RevisionId::from_bytes([7; 16]).as_str())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("CREATE TABLE snapshot AS SELECT ?1 AS actor_id, ?2 AS metadata_msgpack")
        .bind(PrincipalId::from_bytes([8; 16]).as_str())
        .bind(metadata.encode().unwrap())
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query(
        "CREATE VIEW revisions AS
         SELECT space_id, rev_id, space_seq, space_seq AS visibility_seq, entity_type,
                entity_id AS entity_key, NULL AS content_blake3, actor_id,
                CASE space_seq WHEN 2 THEN X'ff' ELSE snapshot.metadata_msgpack END AS metadata_msgpack,
                NULL AS agent_run_id, NULL AS restored_from_rev_id, 0 AS created_at_sec,
                0 AS created_at_nsec FROM change_log CROSS JOIN snapshot",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("CREATE TABLE change_payloads(space_id, payload_id, codec, erased_by_purge, effect_msgpack)")
        .execute(&mut conn).await.unwrap();
    sqlx::query(
        "CREATE TABLE change_commands(space_id, history_incarnation, command_id, command_kind)",
    )
    .execute(&mut conn)
    .await
    .unwrap();

    let mut tx = BackendConn::Sqlite(&mut conn);
    let through = SpaceSeq::new(2).unwrap();
    // Row two is only a lookahead on the first read. When included, its error
    // must reach the consumer in order without dropping the first revision.
    for activity in [false, true] {
        let limit = PageLimit::new(if activity { 2 } else { 1 }).unwrap();
        let (rows, more) = load_log_rows(&mut tx, &after, through, limit, true, activity)
            .await
            .unwrap();
        assert_eq!(more, !activity);
        assert_eq!(rows.len(), usize::from(limit.get()));
        let hit = rows[0].preloaded_rev.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(
            hit.note.as_ref(),
            Some(&(folder.clone(), DocClass::UserDoc))
        );
        assert_eq!(
            hit.attribution.as_ref().map(|a| a.title.as_str()),
            activity.then_some("Short")
        );
        if activity {
            assert!(matches!(
                rows[1].preloaded_rev.as_ref(),
                Some(Err(PortError::Internal(_)))
            ));
        }
    }

    // Reuse a single snapshot to model 65 moves at MAX_NOTE_TITLE_BYTES against
    // a 64-title preload budget. The last revision must use the per-row fallback.
    let RevisionMetadataPayload::Note(fields) = &mut metadata.payload else {
        unreachable!()
    };
    let max_title = notarium_core::document::MAX_NOTE_TITLE_BYTES;
    fields.title = "x".repeat(max_title);
    fields.raw_fields = Some(BTreeMap::new());
    fields.byte_size = max_title as u64 + 3;
    sqlx::query("UPDATE snapshot SET metadata_msgpack = ?1")
        .bind(metadata.encode().unwrap())
        .execute(&mut conn)
        .await
        .unwrap();
    for seq in 3..=67_u8 {
        sqlx::query(
            "INSERT INTO change_log
             SELECT space_id, history_incarnation, ?1, ?1, ?1, entity_type, entity_id, 'move',
                    ?2, lifecycle_state, doc_class, payload_id, ?1, folder_effects FROM change_log WHERE space_seq = 1",
        )
        .bind(i64::from(seq))
        .bind(RevisionId::from_bytes([seq + 8; 16]).as_str())
        .execute(&mut conn)
        .await
        .unwrap();
    }
    let after = ChangeCursor {
        after: through,
        ..after
    };
    let through = SpaceSeq::new(67).unwrap();
    let mut tx = BackendConn::Sqlite(&mut conn);
    let (rows, more) = load_log_rows_with_budget(
        &mut tx,
        &after,
        through,
        PageLimit::new(65).unwrap(),
        true,
        true,
        64 * max_title,
    )
    .await
    .unwrap();
    assert!(!more);
    assert_eq!(rows.len(), 65);
    assert!(
        rows[..64]
            .iter()
            .all(|row| matches!(row.preloaded_rev, Some(Ok(_))))
    );
    assert!(rows[64].preloaded_rev.is_none());
}
