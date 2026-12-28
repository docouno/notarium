use super::*;
use crate::{
    runtime::{SpaceRecord, taint::BoundaryTaint},
    writer::CommandIdentitySpec,
};

const COMMAND: &str = "submit_user_chat_input";

#[derive(Clone, Copy)]
pub(super) enum UserInputReceipt {
    Standalone,
    Submission,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub(super) enum StoredUserChatSubmissionV1 {
    Appended(StoredCommittedChatEntryV1),
    Queued(StoredQueuedChatMetadataV1),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredQueuedChatMetadataV1 {
    pub(super) receipt: MutationReceiptToken,
    pub(super) thread: ChatThreadId,
    pub(super) id: PendingInputId,
    pub(super) sender: PrincipalId,
    pub(super) queued_base_leaf: ThreadEntrySeq,
    pub(super) in_flight_run: AgentRunId,
    pub(super) mentions_agent: bool,
}

impl StoredUserChatSubmissionV1 {
    fn into_outcome_with_replay(
        self,
        auth: &EngineAuthContext,
        replayed: bool,
    ) -> SubmitUserChatOutcome {
        match self {
            Self::Appended(entry) => {
                if entry.value.tainted && !auth.taint().is_tainted() {
                    auth.taint().mark_external_read();
                }
                SubmitUserChatOutcome::Appended(entry.into_committed_with_replay(replayed))
            }
            Self::Queued(input) => SubmitUserChatOutcome::Queued(QueuedChatInput {
                id: input.id,
                sender: input.sender,
                queued_base_leaf: input.queued_base_leaf,
                in_flight_run: input.in_flight_run,
                mentions_agent: input.mentions_agent,
            }),
        }
    }
}

impl crate::writer::replay::VerifyReplayedOutcome for StoredUserChatSubmissionV1 {
    fn verify_replayed(
        &self,
        scope: &HistoryScope,
        canonical_seq: SpaceSeq,
        idemp: &crate::writer::CommandIdentitySpec,
    ) -> Result<(), PortError> {
        match self {
            Self::Appended(entry) => entry.verify_replayed(scope, canonical_seq, idemp),
            Self::Queued(input) => {
                crate::writer::replay::verify_receipt_token(&input.receipt, scope, canonical_seq)?;
                if !idemp.matches_chat_thread(&input.thread)
                    || !idemp.matches_chat_input(&input.id)
                    || !idemp.matches_chat_queued_meta(input.queued_base_leaf, input.mentions_agent)
                    || input.sender != idemp.actor
                {
                    return Err(crate::writer::replay::corrupt_replayed_target(
                        "replayed queued chat receipt does not match thread, input, metadata, or actor",
                    ));
                }
                Ok(())
            }
        }
    }
}

pub(super) fn identity(
    ctx: &SpaceContext,
    request: &SubmitUserChatInput,
    boundary: &BoundaryTaint,
) -> Result<CommandIdentitySpec, PortError> {
    validate_mutation_identity(ctx, &request.identity)?;
    forbid_keeper_chat_mutation(ctx.auth())?;
    if !ctx.auth().is_interactive_direct_human() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if request.body.len() > ChatInputBody::MAX_ENTRY_BYTES || request.body.contains('\0') {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    // The transaction chooses the route. Its observed run and physical upload
    // lease cannot change the fingerprint of a retry.
    let mut fingerprint = blake3::Hasher::new();
    fingerprint.update(request.thread.as_str().as_bytes());
    fingerprint.update(&[0]);
    fingerprint.update(request.id.as_str().as_bytes());
    fingerprint.update(&[0]);
    fingerprint.update(&request.expected_leaf.get().to_be_bytes());
    fingerprint.update(&[u8::from(request.mentions_agent)]);
    fingerprint.update(request.body.as_bytes());
    Ok(derive_command_identity_spec(
        ctx,
        &request.identity,
        COMMAND,
        fingerprint.finalize().as_bytes(),
    )
    .for_chat_input(
        ctx.auth(),
        &request.thread,
        request.id.clone(),
        request.expected_leaf,
        request.mentions_agent,
        boundary,
    ))
}

pub(super) async fn lookup(
    store: &CanonicalStore,
    ctx: SpaceContext,
    idemp: CommandIdentitySpec,
    boundary: BoundaryTaint,
) -> Result<Option<SubmitUserChatOutcome>, PortError> {
    let deadline = CommandDeadline::start(&ctx.budget, "lookup_user_chat_input");
    let value = match deadline
        .prepare_read(&ctx.budget, || {
            try_replay_completed_receipt_staged::<StoredUserChatSubmissionV1>(
                store,
                ctx.scope(),
                &idemp,
                Some(&ctx.budget),
            )
        })
        .await
    {
        Ok(value) => value,
        Err(err) => {
            return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
        }
    };
    Ok(value.map(|(stored, taint)| {
        taint.commit(ctx.auth());
        stored.into_outcome_with_replay(ctx.auth(), true)
    }))
}

pub(super) async fn submit(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: SubmitUserChatInput,
) -> Result<SubmitUserChatOutcome, PortError> {
    let deadline = CommandDeadline::start(&ctx.budget, COMMAND);
    let boundary = BoundaryTaint::new();
    let idemp = identity(&ctx, &request, &boundary)?;
    let (space, receipt) = match deadline
        .prepare_read(&ctx.budget, || {
            read_space_and_receipt_staged::<StoredUserChatSubmissionV1>(
                store,
                ctx.scope(),
                &idemp,
                Some(&ctx.budget),
            )
        })
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
        }
    };
    if let Some((receipt, taint)) = receipt {
        taint.commit(ctx.auth());
        return Ok(receipt.into_outcome_with_replay(ctx.auth(), true));
    }
    content::require_human_text(&request.body)?;
    authorize_chat_write_on_space(ctx.auth(), &space.space)?;
    let staged = if request.body.len() as u64 > ChatInputBody::INLINE_MAX_BYTES {
        // An unauthorized, stale, or full-queue request must not publish even a
        // provisional CAS blob; `submit_tx` re-verifies atomically under writer locks.
        let reader = ctx.auth().clone();
        let thread = request.thread.clone();
        let leaf = request.expected_leaf;
        let input_id = request.id.clone();
        let scope = space.scope.clone();
        let store_check = store.clone();
        let precheck_boundary = boundary.clone();
        let precheck = deadline
            .prepare(&ctx.budget, || {
                store.with_read_tx_budget(Some(&ctx.budget), move |tx| {
                    Box::pin(async move {
                        let live = load_space_record(tx, &scope.space_id).await?;
                        live.scope.check(&scope)?;
                        let (head, leaf_taint) = authorize_input_thread_tx(
                            tx,
                            &live,
                            &reader,
                            &thread,
                            leaf,
                            &precheck_boundary,
                        )
                        .await?;
                        if head.head_leaf_seq != leaf {
                            return Ok(Some((SubmitUserChatOutcome::Changed, leaf_taint)));
                        }
                        if let Some(run) = &head.active_run_id {
                            if queue::authorize_run_claim(&store_check, &live, &head, run).is_err()
                            {
                                return Ok(Some((SubmitUserChatOutcome::Changed, leaf_taint)));
                            }
                            let count =
                                queue_admission_count_tx(tx, &scope.space_id, &thread, &input_id)
                                    .await?;
                            if count >= i64::from(PENDING_CHAT_QUEUE_LIMIT) {
                                return Ok(Some((
                                    SubmitUserChatOutcome::Full {
                                        limit: PENDING_CHAT_QUEUE_LIMIT,
                                    },
                                    leaf_taint,
                                )));
                            }
                        }
                        leaf_taint.discard();
                        Ok(None)
                    })
                })
            })
            .await;
        // A concurrent retry with the same command key can commit between the
        // initial receipt check and this admission read. Resolve any completed
        // receipt before returning Changed, Full, or DuplicateKey.
        let check_replay = matches!(&precheck, Ok(Some(_)))
            || matches!(
                &precheck,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::DuplicateKey
            );
        if check_replay {
            let replayed = match deadline
                .prepare(&ctx.budget, || {
                    try_replay_completed_receipt_staged::<StoredUserChatSubmissionV1>(
                        store,
                        &space.scope,
                        &idemp,
                        Some(&ctx.budget),
                    )
                })
                .await
            {
                Ok(replayed) => replayed,
                Err(err) => {
                    if let Ok(Some((_, precheck_taint))) = precheck {
                        precheck_taint.discard();
                    }
                    return boundary.finish_err_with_deadline(
                        ctx.auth(),
                        &deadline,
                        &ctx.budget,
                        err,
                    );
                }
            };
            if let Some((replayed, taint)) = replayed {
                if let Ok(Some((_, precheck_taint))) = precheck {
                    precheck_taint.discard();
                }
                taint.commit(ctx.auth());
                return Ok(replayed.into_outcome_with_replay(ctx.auth(), true));
            }
        }
        let precheck_outcome = match precheck {
            Ok(outcome) => outcome,
            Err(err) => {
                return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
            }
        };
        if let Some((outcome, leaf_taint)) = precheck_outcome {
            leaf_taint.commit(ctx.auth());
            return Ok(outcome);
        }
        let prepared = match deadline
            .prepare(&ctx.budget, || {
                PreparedBlobSource::prepare_async(request.body.as_bytes(), store.blob_codec())
            })
            .await
        {
            Ok(prepared) => prepared,
            Err(err) => {
                return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
            }
        };
        let ticket = match deadline
            .prepare(&ctx.budget, || {
                store.stage_blob_for_batch(
                    &space.scope,
                    space.active_epoch,
                    &prepared,
                    ctx.canonical_effect(),
                )
            })
            .await
        {
            Ok(ticket) => ticket,
            Err(err) => {
                return boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, err);
            }
        };
        Some(ticket)
    } else {
        None
    };

    let owned = store.clone();
    let auth = ctx.auth().clone();
    let tx_boundary = boundary.clone();
    let intent = PreparedWriteIntent {
        scope: space.scope,
        active_epoch: space.active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: staged.as_ref().map_or(0, |ticket| ticket.compressed_size),
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                submit_tx(&owned, tx, item_ctx, auth, request, staged, tx_boundary).await
            })
        }),
    };
    let result = deadline
        .submit_with_replay::<StoredUserChatSubmissionV1>(store, &ctx.budget, intent)
        .await;
    match result {
        Ok((stored, replayed)) => Ok(stored.into_outcome_with_replay(ctx.auth(), replayed)),
        Err(PortError::Domain(DomainError::RevisionConflict { .. })) => {
            ctx.auth().taint().mark_bits(boundary.bits());
            Ok(SubmitUserChatOutcome::Changed)
        }
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidLimit =>
        {
            ctx.auth().taint().mark_bits(boundary.bits());
            Ok(SubmitUserChatOutcome::Full {
                limit: PENDING_CHAT_QUEUE_LIMIT,
            })
        }
        Err(other) => boundary.finish_err_with_deadline(ctx.auth(), &deadline, &ctx.budget, other),
    }
}

async fn authorize_input_thread_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceRecord,
    auth: &EngineAuthContext,
    thread: &ChatThreadId,
    leaf: ThreadEntrySeq,
    boundary: &BoundaryTaint,
) -> Result<(ThreadHeadRow, notarium_core::auth::PendingTaint), PortError> {
    authorize_chat_write_on_space(auth, &space.space)?;
    forbid_project_agent_run(auth, &space.space)?;
    let head = load_thread_head_tx(tx, &space.scope.space_id, thread).await?;
    let thread_taint = admit_thread(auth, &space.space, &head, ThreadAccessMode::Mutate)?;
    boundary.stage_bits(thread_taint.bits());
    if head.kind == ChatThreadKind::KeeperLog {
        thread_taint.discard();
        return Err(DomainError::SpaceReadOnly.into());
    }
    if let Err(err) = require_leaf_exists_tx(tx, &space.scope.space_id, thread, leaf).await {
        thread_taint.discard();
        return Err(err);
    }
    Ok((head, thread_taint))
}

async fn submit_tx(
    store: &CanonicalStore,
    tx: &mut BackendConn<'_>,
    item_ctx: &mut ItemExecCtx,
    auth: EngineAuthContext,
    request: SubmitUserChatInput,
    staged: Option<StagedBlobTicket>,
    boundary: BoundaryTaint,
) -> Result<ItemCommitArtifacts, PortError> {
    let scope = &item_ctx.scope;
    let space = load_space_record(tx, &scope.space_id).await?;
    let (head, leaf_taint) = authorize_input_thread_tx(
        tx,
        &space,
        &auth,
        &request.thread,
        request.expected_leaf,
        &boundary,
    )
    .await?;
    let changed = || DomainError::RevisionConflict {
        current: head.head_rev_id.clone(),
        lineage: None,
    };
    if head.head_leaf_seq != request.expected_leaf {
        leaf_taint.discard();
        return Err(changed().into());
    }
    if let Some(run) = &head.active_run_id {
        if queue::authorize_run_claim(store, &space, &head, run).is_err() {
            leaf_taint.discard();
            return Err(changed().into());
        }
        let count =
            queue_admission_count_tx(tx, &scope.space_id, &request.thread, &request.id).await?;
        if count >= i64::from(PENDING_CHAT_QUEUE_LIMIT) {
            leaf_taint.discard();
            return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
        }
        let shared_or_group =
            head.kind == ChatThreadKind::SpaceGroup || space.space.kind == SpaceKind::Shared;
        let caller_taint_bits = auth.taint().bits();
        let new_taint_bits = head.taint_mask() | caller_taint_bits | leaf_taint.bits();
        leaf_taint.discard();
        if new_taint_bits != 0 && shared_or_group {
            return Err(DomainError::CrossSpaceTainted.into());
        }
        let input = PendingChatInput {
            id: request.id,
            thread: request.thread,
            sender: auth.principal().clone(),
            body: request.body,
            queued_base_leaf: request.expected_leaf,
            in_flight_run: run.clone(),
            mentions_agent: request.mentions_agent,
        };
        let artifacts = enqueue_chat_tx(tx, item_ctx, input, &head, new_taint_bits, staged).await?;
        item_ctx.record_delivery_taint(
            auth,
            notarium_core::auth::PendingTaint::from_bits(new_taint_bits),
        );
        return Ok(artifacts);
    }

    item_ctx.record_delivery_taint(auth.clone(), leaf_taint);

    append_chat_tx(
        store,
        tx,
        item_ctx,
        AppendChatWrite {
            auth,
            preconditions: Preconditions::default(),
            input: AppendChat {
                thread: request.thread,
                parent: request.expected_leaf,
                kind: ChatEntryKind::Human,
                body: ChatInputBody::Text(request.body),
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                referenced_notes: Vec::new(),
                tainted: false,
            },
            format: content::BodyFormat::Plain,
            proposal: None,
            verified_model_blob: None,
            staged,
            receipt_kind: UserInputReceipt::Submission,
            boundary,
        },
    )
    .await
}
