use notarium_core::{
    DomainError,
    auth::EngineAuthContext,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{FolderId, RevisionId},
    model::{HistoryScope, Lifecycle},
    patch::CarrierEditOrigin,
    ports::{
        AppendMemory, Committed, CreateNote, MemoryAppendOutcome, MemoryAppendResult,
        MemoryWriteMode, Mutation, NoteRevision, Preconditions, ResolvedMemoryTarget, SpaceContext,
    },
    receipt::MutationReceiptToken,
    span::ByteSpan,
    value::YamlValue,
};
use notarium_syntax::{frontmatter, patch};
use serde::{Deserialize, Serialize};

use crate::{
    CanonicalStore, SpaceRecord,
    catalog::memory::{authorized_slot, initial_carrier, initial_slug},
    codec::{
        MAX_MSGPACK_DECODE_BYTES, decode_msgpack_bounded, encode_msgpack, internal_not_committed,
    },
    runtime::load_space_record,
    writer::{PreparedWriteIntent, replay::ReplayPolicy},
};

use super::{
    common::{
        CommandDeadline, NoteHeadRow, StoredCommittedNoteRevV1, derive_command_identity_spec,
    },
    notes::{
        CarrierReplacement, analyze_and_prepare_carrier_async, build_carrier_replacement_intent,
        build_create_note_intent, try_replay_completed_receipt,
    },
};

const MAX_CONFLICT_RETRIES: usize = 3;

#[derive(Serialize, Deserialize)]
struct StoredMemoryAppend {
    value: NoteRevision,
    receipt: MutationReceiptToken,
    created: bool,
    summary_updated: bool,
}

impl StoredMemoryAppend {
    fn into_committed(self, replayed: bool) -> Committed<MemoryAppendResult> {
        let outcome = match (replayed, self.created) {
            (true, _) => MemoryAppendOutcome::Skipped,
            (false, true) => MemoryAppendOutcome::Created,
            (false, false) => MemoryAppendOutcome::Appended,
        };
        Committed {
            value: MemoryAppendResult {
                revision: self.value,
                outcome,
                summary_updated: self.summary_updated,
            },
            receipt: self.receipt,
            replayed,
        }
    }
}

pub(super) async fn append(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<AppendMemory>,
) -> Result<Committed<MemoryAppendResult>, PortError> {
    let budget = ctx.budget.clone();
    let deadline = CommandDeadline::start(&budget, "append_memory");
    super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    let input = &request.input;
    let target = &input.target;
    let note = &target.note.note_id;
    let text = input.text.trim();
    super::common::require_note_room_preconditions(&request.preconditions)?;
    if text.is_empty()
        || (input.mode == MemoryWriteMode::RequireAbsent
            && request.preconditions != Preconditions::default())
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }

    let fingerprint = encode_msgpack(&(
        "memory-write-v1",
        &target.target,
        note,
        &target.category,
        text,
        &input.summary,
        input.mode,
    ))?;
    let conditional = input.mode != MemoryWriteMode::CreateIfMissing
        || request.preconditions != Preconditions::default();
    let idempotency =
        derive_command_identity_spec(&ctx, &request.identity, "append_memory", &fingerprint)
            .with_preconditions(&request.preconditions)
            .with_confirmed_chat_step(&ctx, "append_memory")
            .with_policy(
                ctx.auth(),
                ReplayPolicy::Memory {
                    target: target.clone(),
                    conditional,
                },
            );
    if let Some(replayed) = deadline
        .prepare(&budget, || {
            try_replay_completed_receipt::<StoredMemoryAppend>(
                store,
                ctx.scope(),
                &idempotency,
                Some(&budget),
            )
        })
        .await?
    {
        return Ok(replayed.into_committed(true));
    }
    if conditional && !crate::catalog::memory::can_read_memory(ctx.auth(), &ctx.scope().space_id) {
        return Err(DomainError::ResourceNotFound.into());
    }
    let can_retry = !conditional;
    let mut conflicts = 0;
    loop {
        ctx.budget.remaining = deadline.remaining(&budget)?;
        let (space, parent, head) = read_slot(store, &ctx, target.clone()).await?;
        let active = head
            .as_ref()
            .filter(|head| head.lifecycle == Lifecycle::Active);
        if let Err(error) = check_requested_state(active, input.mode, &request.preconditions) {
            // An identical command may have committed after the first lookup
            // and advanced the head to the revision that failed this predicate.
            if let Some(replayed) = deadline
                .prepare(&budget, || {
                    try_replay_completed_receipt::<StoredMemoryAppend>(
                        store,
                        ctx.scope(),
                        &idempotency,
                        Some(&budget),
                    )
                })
                .await?
            {
                return Ok(replayed.into_committed(true));
            }
            return Err(error);
        }
        let base = match active {
            Some(head) => {
                let digest = head.content_digest.ok_or_else(|| {
                    internal_not_committed("memory_missing_digest", "AgentMemory note lacks digest")
                })?;
                let raw = deadline
                    .prepare(&budget, || store.read_verified_blob(&space.scope, digest))
                    .await?;
                String::from_utf8(raw).map_err(|_| {
                    internal_not_committed(
                        "memory_corrupt_utf8",
                        "AgentMemory carrier is not UTF-8",
                    )
                })?
            }
            None => initial_carrier(&target.category),
        };
        let carrier = prepare_carrier(base, &target.category, text, input.summary.as_deref())?;
        let slug = head.as_ref().map_or_else(
            || initial_slug(target, &space.root_folder_id),
            |head| head.slug.clone(),
        );
        let info = analyze_and_prepare_carrier_async(
            deadline,
            &budget,
            &carrier,
            DocClass::AgentMemory,
            &slug,
            store.blob_codec(),
            None,
        )
        .await?;
        let ticket = deadline
            .prepare(&budget, || {
                store.stage_blob_for_batch(&space.scope, space.active_epoch, &info.prepared_blob)
            })
            .await?;

        let prepared_revision = head.as_ref().map(|head| head.head_rev_id.clone());
        let intent = match head {
            Some(head) => build_carrier_replacement_intent(
                store,
                &space.scope,
                space.active_epoch,
                Some(idempotency.clone()),
                "append_memory",
                ctx.auth().clone(),
                request.identity.clone(),
                request.preconditions.clone(),
                note.clone(),
                head.head_rev_id,
                if head.lifecycle == Lifecycle::Trashed {
                    CarrierReplacement::RestartMemory
                } else {
                    CarrierReplacement::Edit
                },
                info,
                ticket,
                None,
            ),
            None => {
                let folded = crate::codec::normalize_slug_key(&slug)?;
                build_create_note_intent(
                    &space.scope,
                    space.active_epoch,
                    Some(idempotency.clone()),
                    ctx.auth().clone(),
                    CreateNote {
                        note: note.clone(),
                        parent: Some(parent),
                        slug,
                        class: DocClass::AgentMemory,
                        carrier,
                        folder_page: false,
                    },
                    Some(target.clone()),
                    folded,
                    info,
                    ticket,
                )
            }
        };
        let intent = bind_intent(
            intent,
            ctx.auth().clone(),
            target.clone(),
            prepared_revision,
            input.summary.is_some(),
        );
        ctx.budget.remaining = deadline.remaining(&budget)?;
        match deadline
            .submit_with_replay::<StoredMemoryAppend>(store, &ctx.budget, intent)
            .await
        {
            Ok((stored, replayed)) => return Ok(stored.into_committed(replayed)),
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
                if can_retry && conflicts < MAX_CONFLICT_RETRIES =>
            {
                conflicts += 1;
            }
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
                if can_retry
                    && !crate::catalog::memory::can_read_memory(
                        ctx.auth(),
                        &ctx.scope().space_id,
                    ) =>
            {
                return Err(crate::codec::unavailable_retryable(
                    "memory_write_contention",
                    "memory slot update contended; retry",
                    std::time::Duration::from_millis(25),
                ));
            }
            Err(error) => return Err(error),
        }
    }
}

async fn read_slot(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    target: ResolvedMemoryTarget,
) -> Result<(SpaceRecord, FolderId, Option<NoteHeadRow>), PortError> {
    let auth = ctx.auth().clone();
    let scope = ctx.scope().clone();
    store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                let (parent, head) = authorized_slot(tx, &auth, &space, &target).await?;
                Ok((space, parent, head))
            })
        })
        .await
}

fn check_requested_state(
    head: Option<&NoteHeadRow>,
    mode: MemoryWriteMode,
    preconditions: &Preconditions,
) -> Result<(), PortError> {
    if let Some(head) = head {
        if mode == MemoryWriteMode::RequireAbsent
            || preconditions
                .revision
                .as_ref()
                .is_some_and(|expected| expected != &head.head_rev_id)
        {
            return Err(conflict(head.head_rev_id.clone()));
        }
    } else if mode == MemoryWriteMode::RequireExisting || preconditions != &Preconditions::default()
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}

fn conflict(current: RevisionId) -> PortError {
    DomainError::RevisionConflict {
        current,
        lineage: None,
    }
    .into()
}

fn prepare_carrier(
    mut carrier: String,
    category: &str,
    observation: &str,
    summary: Option<&str>,
) -> Result<String, PortError> {
    if let Some(summary) = summary {
        let plan = frontmatter::set_field(
            &carrier,
            DocClass::AgentMemory,
            "summary",
            YamlValue::String(summary.to_owned()),
        )?;
        carrier = patch::apply(&carrier, &plan)?;
    }
    let header = frontmatter::analyze(&carrier, DocClass::AgentMemory)?;
    let eol = header.carrier.eol;
    let leading = if carrier.is_empty() || notarium_syntax::lines::ends_with_eol(&carrier) {
        ""
    } else {
        eol
    };
    let end = carrier.len();
    let plan = patch::plan(
        &carrier,
        header.carrier.body,
        vec![(
            CarrierEditOrigin::Body,
            ByteSpan::new(end, end)?,
            format!("{leading}- [{category}] {observation}{eol}"),
        )],
    )?;
    Ok(patch::apply(&carrier, &plan)?)
}

fn bind_intent(
    mut intent: PreparedWriteIntent,
    auth: EngineAuthContext,
    target: ResolvedMemoryTarget,
    prepared_revision: Option<RevisionId>,
    summary_updated: bool,
) -> PreparedWriteIntent {
    let scope: HistoryScope = intent.scope.clone();
    let write_note = intent.execute;
    intent.execute = Box::new(move |tx, item| {
        Box::pin(async move {
            // Creation validates the binding inside the note writer. On edit
            // the slot must still be the same revision we read for appending.
            let created = if let Some(expected) = &prepared_revision {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                let (_, head) = authorized_slot(tx, &auth, &space, &target).await?;
                let head = head.ok_or(DomainError::ResourceNotFound)?;
                if head.head_rev_id != *expected {
                    return Err(conflict(head.head_rev_id));
                }
                head.lifecycle == Lifecycle::Trashed
            } else {
                true
            };
            let mut artifacts = write_note(tx, item).await?;
            let stored: StoredCommittedNoteRevV1 =
                decode_msgpack_bounded(&artifacts.response_bytes, MAX_MSGPACK_DECODE_BYTES)?;
            let stored = StoredMemoryAppend {
                value: stored.value,
                receipt: stored.receipt,
                created,
                summary_updated,
            };
            let bytes = CanonicalStore::encode_command_outcome(&stored)?;
            artifacts.receipt_sanitized_blob = bytes.clone();
            artifacts.response_bytes = bytes;
            Ok(artifacts)
        })
    });
    intent
}

#[cfg(test)]
mod tests {
    use notarium_core::ids::{HistoryIncarnation, NoteId, SpaceId, SpaceSeq};

    use super::*;

    #[test]
    fn replay_preserves_the_committed_slot_and_summary() {
        let append = StoredMemoryAppend {
            created: true,
            summary_updated: true,
            value: NoteRevision {
                note: NoteId::from_bytes([1; 16]),
                revision: RevisionId::from_bytes([2; 16]),
            },
            receipt: MutationReceiptToken::new(
                HistoryScope {
                    space_id: SpaceId::from_bytes([3; 16]),
                    incarnation: HistoryIncarnation::from_bytes([4; 16]),
                },
                SpaceSeq::new(5).unwrap(),
            )
            .unwrap(),
        };
        let bytes = CanonicalStore::encode_command_outcome(&append).unwrap();
        let decoded: StoredMemoryAppend =
            decode_msgpack_bounded(&bytes, MAX_MSGPACK_DECODE_BYTES).unwrap();
        assert_eq!(
            CanonicalStore::encode_command_outcome(&decoded).unwrap(),
            bytes
        );
        let replayed = decoded.into_committed(true);
        assert!(replayed.replayed);
        assert_eq!(replayed.value.revision, append.value);
        assert_eq!(replayed.receipt, append.receipt);
        assert_eq!(replayed.value.outcome, MemoryAppendOutcome::Skipped);
        assert!(replayed.value.summary_updated);
    }
}
