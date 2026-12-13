mod receipt_pointers;

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, LeaseEpoch, NoteId, PrincipalId, RevisionId, SpaceId, SpaceSeq},
    model::{HistoryScope, Lifecycle, PathTarget},
    ports::{
        Committed, DeleteDisposition, DeleteNote, MintAndPurge, MintAndPurgeResult, Mutation,
        NoteRevision, SpaceContext,
    },
    receipt::MutationReceiptToken,
};
use sqlx::Row;

use crate::{
    CanonicalStore,
    blobs::{
        BlobOwnerKind, BlobReferenceClaim, RetirementReason, activate_and_bind_blob_ref_tx,
        initiate_digest_retirement_tx, release_owner_blob_refs_tx,
    },
    changes::{ChangedNoteSummaryV1, EffectBodyV1, build_effect_payload_draft},
    codec::{
        NoteRevisionMetadata, RevisionMetadataEnvelope, RevisionMetadataPayload, doc_class_to_db,
        encode_timestamp_parts, internal_not_committed, new_prefixed_hex_id, new_revision_id,
        normalize_title_key, now_unix_ms, now_utc_timestamp, unavailable_retryable,
        unknown_commit_outcome,
    },
    domain::common::{
        StoredCommittedMintAndPurgeV1, StoredCommittedNoteRevV1, active_note_sibling_exists_tx,
        build_resource_facts_tx, check_collab_preconditions_tx, derive_command_identity_spec,
        extract_agent_run_from_auth, is_note_room_active_tx, load_current_space_schema_tx,
        load_note_head_row_tx, note_rank_version_digest, upsert_agent_run_head_tx,
        validate_mutation_identity,
    },
    runtime::{insert_revision_row, is_note_purge_fenced_tx, load_space_record},
    sql_exec::BackendConn,
    writer::{BatchEventDraft, CommandIdentitySpec, ItemCommitArtifacts, PreparedWriteIntent},
};

macro_rules! sql_plan_const {
    ($($name:ident = $sql:expr;)+) => {
        $(
            #[cfg(feature = "test-support")]
            #[doc(hidden)]
            pub const $name: &str = $sql;
            #[cfg(not(feature = "test-support"))]
            const $name: &str = $sql;
        )+
    };
}

sql_plan_const! {
    PURGE_DEL_OVERLAYS_VIEW_SQLITE_SQL =
        "DELETE FROM view_rank_overlays WHERE space_id = ?1 AND view_note_id = ?2";
    PURGE_DEL_OVERLAYS_TARGET_SQLITE_SQL =
        "DELETE FROM view_rank_overlays WHERE space_id = ?1 AND target_note_id = ?2";
    PURGE_DEL_RANK_REVS_VIEW_SQLITE_SQL = "DELETE FROM revisions
 WHERE space_id = ?1 AND history_incarnation = ?2 AND entity_type = 'rank'
   AND replace(entity_key, ':', char(31)) >= ?3
   AND replace(entity_key, ':', char(31)) < ?4";
    PURGE_DEL_RANK_REVS_TARGET_SQLITE_SQL = "DELETE FROM revisions
 WHERE space_id = ?1 AND history_incarnation = ?2 AND entity_type = 'rank'
   AND substr(entity_key, instr(entity_key, ':') + instr(substr(entity_key, instr(entity_key, ':') + 1), ':') + 1) = ?3";
    PURGE_DEL_OVERLAYS_VIEW_PG_SQL =
        "DELETE FROM view_rank_overlays WHERE space_id = $1 AND view_note_id = $2";
    PURGE_DEL_OVERLAYS_TARGET_PG_SQL =
        "DELETE FROM view_rank_overlays WHERE space_id = $1 AND target_note_id = $2";
    PURGE_DEL_RANK_REVS_VIEW_PG_SQL = "DELETE FROM revisions
 WHERE space_id = $1 AND history_incarnation = $2 AND entity_type = 'rank'
   AND replace(entity_key, ':', chr(31)) COLLATE \"C\" >= $3 COLLATE \"C\"
   AND replace(entity_key, ':', chr(31)) COLLATE \"C\" < $4 COLLATE \"C\"";
    PURGE_DEL_RANK_REVS_TARGET_PG_SQL = "DELETE FROM revisions
 WHERE space_id = $1 AND history_incarnation = $2 AND entity_type = 'rank'
   AND split_part(entity_key, ':', 3) COLLATE \"C\" = $3 COLLATE \"C\"";
}

#[derive(Clone, Debug)]
struct PendingPurgeExecution {
    purge_id: String,
    scope: HistoryScope,
    active_epoch: LeaseEpoch,
    actor_id: String,
    idempotency_key: String,
    old_note_id: NoteId,
    canonical_seq: SpaceSeq,
    retirement_ids: Vec<String>,
}

type RawLookupPendingPurgeRow = (String, Vec<u8>, String, String, Vec<u8>, i64);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetirementRecovery {
    /// The exclusive DataRoot lock was obtained before accepting any requests.
    Startup,
    Online,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetirementSelection {
    All,
    GcOnly,
}

// Pin SQLite to the unfinished work. Without current statistics it can prefer
// the covering phase index or the retirement primary key, including all history.
const SQLITE_RECOVERY_SPACES: &str =
    "SELECT space_id FROM pending_purges INDEXED BY idx_pending_purges_incomplete
     WHERE space_id>$1 AND phase <> 'completed'
     UNION SELECT space_id FROM blob_retirements INDEXED BY idx_blob_retirements_recovery
     WHERE space_id>$1 AND status='pending'
     ORDER BY space_id LIMIT 128";

// The retirement owner can change when a recovery adopts it. The publication's
// creation epoch stays immutable, including across unsuccessful recovery attempts.
macro_rules! retirement_page {
    ($index:literal) => {
        concat!(
            "SELECT r.retirement_id, EXISTS(SELECT 1 FROM blob_gc_retries q
                WHERE q.space_id=r.space_id AND q.retirement_id=r.retirement_id)
             FROM blob_retirements r ", $index,
            " WHERE r.space_id=$1 AND r.history_incarnation=$2 AND r.status='pending' AND r.retirement_id>$3
               AND (NOT $5 OR r.reason='gc')
               AND (CAST($4 AS BIGINT) IS NULL OR NOT EXISTS (
                 SELECT 1 FROM blob_publications p WHERE p.space_id=r.space_id AND p.publication_id=r.retirement_id
                   AND p.owner_epoch >= $4))
             ORDER BY r.retirement_id LIMIT 128"
        )
    };
}

const SQLITE_RETIREMENT_PAGE: &str = retirement_page!("INDEXED BY idx_blob_retirements_recovery");
sql_plan_const! {
    PG_RETIREMENT_PAGE = retirement_page!("");
}

pub(crate) async fn resume_pending_purges_on_startup(
    store: &CanonicalStore,
) -> Result<(), PortError> {
    // PostgreSQL writer authority is granted explicitly on takeover.
    if matches!(
        &store.inner.sql,
        crate::runtime::SqlDriverState::Postgres { .. }
    ) {
        return Ok(());
    }
    let mut after = String::new();
    loop {
        let spaces: Vec<String> = store
            .with_read_tx(move |tx| {
                Box::pin(async move {
                    let BackendConn::Sqlite(conn) = tx else {
                        unreachable!()
                    };
                    sqlx::query_scalar(SQLITE_RECOVERY_SPACES)
                        .bind(after)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("scan_storage_recovery", err.to_string())
                        })
                })
            })
            .await?;
        let Some(last) = spaces.last() else { break };
        after = last.clone();
        for space in spaces {
            let space = store.read_space(&SpaceId::parse(&space)?).await?;
            store
                .resume_pending_storage_for_space(
                    &space.scope,
                    space.active_epoch,
                    RetirementRecovery::Startup,
                )
                .await?;
        }
    }
    Ok(())
}

impl CanonicalStore {
    pub(crate) async fn resume_pending_storage_for_space(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        recovery: RetirementRecovery,
    ) -> Result<(), PortError> {
        self.inner.check_writer_epoch(&scope.space_id, epoch)?;
        let current = scope.clone();
        let (through, has_purges) = self
            .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
                Box::pin(async move {
                    let space = crate::blobs::lock_and_check_space_tx(tx, &current, epoch).await?;
                    let pending = has_incomplete_pending_purges_tx(tx, &current.space_id).await?;
                    Ok((space.last_seq, pending))
                })
            })
            .await?;
        if has_purges {
            self.drain_pending_purges(scope, epoch, through).await?;
        }
        self.resume_blob_retirements(scope, epoch, recovery, RetirementSelection::All)
            .await
    }

    async fn drain_pending_purges(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        through: SpaceSeq,
    ) -> Result<(), PortError> {
        // Completion removes each item from the phase index range. The fixed head
        // keeps concurrent commands from extending this recovery indefinitely.
        macro_rules! page {
            ($range:literal) => {
                concat!(
                    "SELECT purge_id, actor_id, idempotency_key, old_note_id, retirement_ids_json, canonical_seq
                     FROM pending_purges WHERE space_id=$1 AND phase ", $range,
                    " 'completed' AND history_incarnation=$2 AND canonical_seq<=$3
                     ORDER BY phase LIMIT 32"
                )
            };
        }
        type PurgeRow = (String, String, String, String, String, i64);
        // Each half can seek past completed rows on both PostgreSQL and SQLite.
        for query in [page!(">"), page!("<")] {
            loop {
                self.inner.check_writer_epoch(&scope.space_id, epoch)?;
                let current = scope.clone();
                let rows: Vec<PurgeRow> = self
                    .with_read_tx(|tx| {
                        Box::pin(async move {
                            let id = current.space_id.as_str();
                            let incarnation = current.incarnation.as_bytes().as_slice();
                            let head = through.get() as i64;
                            match tx {
                                BackendConn::Sqlite(conn) => {
                                    sqlx::query_as(query)
                                        .bind(id)
                                        .bind(incarnation)
                                        .bind(head)
                                        .fetch_all(&mut **conn)
                                        .await
                                }
                                BackendConn::Postgres(conn) => {
                                    sqlx::query_as(query)
                                        .bind(id)
                                        .bind(incarnation)
                                        .bind(head)
                                        .fetch_all(&mut **conn)
                                        .await
                                }
                            }
                            .map_err(|err| {
                                crate::runtime::pg_read_error("scan_pending_purges", err)
                            })
                        })
                    })
                    .await?;
                if rows.is_empty() {
                    break;
                }
                for (purge_id, actor_id, idempotency_key, old_note, retirements, seq) in rows {
                    let exec = PendingPurgeExecution {
                        purge_id,
                        actor_id,
                        idempotency_key,
                        old_note_id: NoteId::parse(&old_note)?,
                        canonical_seq: crate::codec::i64_to_space_seq(seq)?,
                        scope: scope.clone(),
                        active_epoch: epoch,
                        retirement_ids: serde_json::from_str(&retirements).map_err(|err| {
                            internal_not_committed("corrupt_purge_ret_ids", err.to_string())
                        })?,
                    };
                    self.record_replayed_erasure(scope, epoch, exec.canonical_seq, true);
                    drive_pending_purge_steps_2_and_3(self, &exec).await?;
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn resume_blob_retirements(
        &self,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        recovery: RetirementRecovery,
        selection: RetirementSelection,
    ) -> Result<(), PortError> {
        let mut after = String::new();
        let mut permanent_failure = None;
        let mut sweep_retries_woken = false;
        let gc_only = selection == RetirementSelection::GcOnly;
        let online_epoch = (recovery == RetirementRecovery::Online).then_some(epoch.get() as i64);
        loop {
            self.inner.check_writer_epoch(&scope.space_id, epoch)?;
            let current = scope.clone();
            let page_after = after.clone();
            let ids: Vec<(String, bool)> = self
                .with_read_tx(|tx| {
                    Box::pin(async move {
                        let sid = current.space_id.as_str();
                        let inc = current.incarnation.as_bytes().as_slice();
                        match tx {
                            BackendConn::Sqlite(conn) => {
                                sqlx::query_as(SQLITE_RETIREMENT_PAGE)
                                    .bind(sid)
                                    .bind(inc)
                                    .bind(page_after)
                                    .bind(online_epoch)
                                    .bind(gc_only)
                                    .fetch_all(&mut **conn)
                                    .await
                            }
                            BackendConn::Postgres(conn) => {
                                sqlx::query_as(PG_RETIREMENT_PAGE)
                                    .bind(sid)
                                    .bind(inc)
                                    .bind(page_after)
                                    .bind(online_epoch)
                                    .bind(gc_only)
                                    .fetch_all(&mut **conn)
                                    .await
                            }
                        }
                        .map_err(|err| {
                            crate::runtime::pg_read_error("scan_pending_retirements", err)
                        })
                    })
                })
                .await?;
            if ids.is_empty() {
                return permanent_failure.map_or(Ok(()), Err);
            }
            for (id, scheduled_gc) in ids {
                if scheduled_gc {
                    if !sweep_retries_woken {
                        self.wake_gc_retries();
                        sweep_retries_woken = true;
                    }
                    after = id;
                    continue;
                }
                let mut attempts = self.schedule_retirements(scope, epoch, vec![id.clone()]);
                if let Err(error) = crate::blobs::retirement_worker::outcome(&mut attempts[0]).await
                    && error != crate::blobs::held_retirement()
                {
                    if !gc_only {
                        return Err(error);
                    }
                    // A retryable ID keeps its existing worker. It can wait for the
                    // filesystem or object store while the GC scan continues.
                    if crate::blobs::retirement_worker::retry_after(&error).is_none() {
                        permanent_failure.get_or_insert(error);
                    }
                }
                after = id;
            }
        }
    }

    /// Executes Step 1 (SQL erasure + `pending_purges` + `blob_retirements`) of a `Purge`
    /// mutation and stops right before Step 2/3 CAS retirement, simulating an unclean process
    /// crash immediately after the SQL commit.
    #[cfg(feature = "test-support")]
    pub async fn simulate_interrupted_purge_step1_for_test(
        &self,
        ctx: SpaceContext,
        request: Mutation<DeleteNote>,
    ) -> Result<Committed<NoteRevision>, PortError> {
        purge_note_inner(self, ctx, request, false).await
    }
}

pub(crate) async fn purge_note_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<DeleteNote>,
) -> Result<Committed<NoteRevision>, PortError> {
    purge_note_inner(store, ctx, request, true).await
}

async fn purge_note_inner(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<DeleteNote>,
    run_steps_2_and_3: bool,
) -> Result<Committed<NoteRevision>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "purge_note");
    debug_assert_eq!(request.input.disposition, DeleteDisposition::Purge);
    validate_mutation_identity(&ctx, &request.identity)?;
    deadline
        .prepare(&ctx.budget, || store.ensure_blob_backend_ready())
        .await?;

    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let fp = format!("purge_note={}", request.input.note.as_str());
    let idemp = derive_command_identity_spec(&ctx, &request.identity, "purge_note", fp.as_bytes())
        .with_preconditions(&request.preconditions)
        .for_purge_note(ctx.auth(), &request.input.note);

    let step1_capture: Arc<StdMutex<Option<PendingPurgeExecution>>> = Arc::new(StdMutex::new(None));
    let step1_capture_cl = Arc::clone(&step1_capture);

    let auth = ctx.auth().clone();
    let preconditions = request.preconditions.clone();
    let old_note = request.input.note.clone();
    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let idemp_cl = idemp.clone();
    let room_fences = Arc::clone(&store.inner.room_fences);

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp.clone()),
        // Empty `source_note_ids` so `lookup_command_receipt_tx` runs first on idempotent replay!
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                auth.authorize_space_write(&live_space.space)?;
                if is_note_purge_fenced_tx(tx, &scope.space_id, old_note.as_str()).await? {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let old_head = load_note_head_row_tx(tx, &scope.space_id, &old_note).await?;
                if old_head.lifecycle == Lifecycle::Purged {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let (old_facts, _) = build_resource_facts_tx(
                    tx,
                    &live_space.space,
                    &old_head.parent_folder_id,
                    old_head.doc_class,
                    Some(old_head.note_id.clone()),
                    false,
                )
                .await?;
                auth.authorize_direct_write(&old_facts, &old_facts)?;

                ensure_no_active_backup_holds_for_purge_tx(tx, &scope.space_id).await?;

                if let Some(expected_rev) = &preconditions.revision
                    && *expected_rev != old_head.head_rev_id
                {
                    return Err(DomainError::RevisionConflict {
                        current: old_head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                check_collab_preconditions_tx(tx, &scope.space_id, &old_note, &preconditions)
                    .await?;

                if is_note_room_active_tx(tx, &room_fences, &scope, &old_note).await? {
                    return Err(unavailable_retryable(
                        "purge_blocked_by_active_room",
                        "cannot purge note while live collaborative room is active",
                        Duration::from_millis(50),
                    ));
                }

                let cover_folders =
                    super::folder_cover::find_cover_folders(tx, &scope.space_id, &old_note).await?;
                for cover_folder in &cover_folders {
                    super::folder_cover::authorize_cover_folder_mutation_tx(
                        tx,
                        &live_space.space,
                        &auth,
                        cover_folder,
                        false,
                    )
                    .await?;
                }
                let (_first_seq, visibility_seq) =
                    item_ctx.preview_seq_range(1 + cover_folders.len() as u64)?;
                let purge_seq = item_ctx.alloc_next_seq()?;
                let tombstone_rev = new_revision_id()?;
                let purge_id = new_prefixed_hex_id("prg_")?;
                let now_ts = now_utc_timestamp()?;
                let now_ms = now_unix_ms()?;

                let retirement_ids = execute_sql_erasure_for_old_note_tx(
                    tx,
                    &scope,
                    item_ctx.active_epoch,
                    &old_head,
                    None,
                    &tombstone_rev,
                    purge_seq,
                    &purge_id,
                    auth.principal(),
                    now_ts,
                )
                .await?;

                let run_opt = extract_agent_run_from_auth(&auth);
                let cover_events = super::folder_cover::clear_folders(
                    tx,
                    item_ctx,
                    &scope,
                    &cover_folders,
                    visibility_seq,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;
                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope,
                        run_id,
                        auth.principal(),
                        purge_seq,
                        visibility_seq,
                        now_ts,
                    )
                    .await?;
                }

                let receipt = MutationReceiptToken::new(scope.clone(), visibility_seq)?;
                let stored_resp = StoredCommittedNoteRevV1 {
                    value: NoteRevision {
                        note: old_note.clone(),
                        revision: tombstone_rev.clone(),
                    },
                    receipt,
                };
                let sanitized_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;

                insert_pending_purge_row_tx(
                    tx,
                    &scope,
                    &purge_id,
                    &idemp_cl,
                    &old_note,
                    None,
                    None,
                    visibility_seq,
                    &retirement_ids,
                    &sanitized_bytes,
                    now_ms,
                )
                .await?;

                item_ctx.mark_receipt_pending_purge();
                *step1_capture_cl.lock().expect("step1 capture mutex") =
                    Some(PendingPurgeExecution {
                        purge_id,
                        scope: scope.clone(),
                        active_epoch: item_ctx.active_epoch,
                        actor_id: idemp_cl.actor.as_str().to_owned(),
                        idempotency_key: idemp_cl.command_key.as_str().to_owned(),
                        old_note_id: old_note.clone(),
                        canonical_seq: visibility_seq,
                        retirement_ids,
                    });

                let mut events = Vec::with_capacity(1 + cover_events.len());
                events.push(BatchEventDraft {
                    space_seq: purge_seq,
                    entity_type: "note".to_owned(),
                    entity_id: old_note.as_str().to_owned(),
                    op_kind: "purge".to_owned(),
                    rev_id: tombstone_rev,
                    lifecycle: Lifecycle::Purged,
                    doc_class: Some(old_head.doc_class),
                });
                events.extend(cover_events);

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "purge_note".to_owned(),
                    events,
                    change_payload: None,
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: sanitized_bytes.clone(),
                    receipt_owner_note_ids: Vec::new(),
                    response_bytes: sanitized_bytes,
                })
            })
        }),
    };

    match deadline
        .submit_with_replay::<StoredCommittedNoteRevV1>(store, &ctx.budget, intent)
        .await
    {
        Ok((stored, replayed)) => {
            let captured = step1_capture.lock().expect("step1 capture mutex").take();
            if run_steps_2_and_3 && let Some(exec) = captured {
                finish_committed_purge(store, &exec, &ctx.budget, &deadline).await?;
            }
            let committed = stored.into_committed(replayed);
            if replayed {
                store.record_replayed_erasure(
                    committed.receipt.scope(),
                    space_rec.active_epoch,
                    committed.receipt.seq(),
                    true,
                );
            }
            Ok(committed)
        }
        Err(PortError::Unavailable(failure))
            if failure.effect() == notarium_core::error::CommitEffect::NotCommitted =>
        {
            if let Some((pending, response, pending_taint)) = deadline
                .prepare(&ctx.budget, || {
                    load_pending_purge_for_idempotency(store, &space_rec.scope, &idemp)
                })
                .await?
            {
                store.record_replayed_erasure(
                    &pending.scope,
                    space_rec.active_epoch,
                    pending.canonical_seq,
                    true,
                );
                finish_committed_purge(store, &pending, &ctx.budget, &deadline).await?;
                let stored: StoredCommittedNoteRevV1 =
                    rmp_serde::from_slice(&response).map_err(|err| {
                        unknown_commit_outcome("decode_resumed_purge_resp", err.to_string())
                    })?;
                pending_taint.commit(ctx.auth());
                return Ok(stored.into_committed(true));
            }
            if let Some(receipt) = deadline
                .prepare(&ctx.budget, || {
                    load_completed_receipt_for_idempotency(store, &space_rec.scope, &idemp)
                })
                .await?
            {
                let stored: StoredCommittedNoteRevV1 =
                    rmp_serde::from_slice(&receipt.response_blob).map_err(|err| {
                        unknown_commit_outcome("decode_completed_purge_resp", err.to_string())
                    })?;
                let committed = stored.into_committed(true);
                store.record_replayed_erasure(
                    committed.receipt.scope(),
                    space_rec.active_epoch,
                    committed.receipt.seq(),
                    true,
                );
                receipt.pending_taint.commit(ctx.auth());
                return Ok(committed);
            }
            Err(unavailable_retryable(
                "purge_submit_unavailable",
                "purge temporarily unavailable; retry same command",
                Duration::from_millis(25),
            ))
        }
        Err(other) => Err(other),
    }
}

async fn authorize_mint_placement_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    old_head: &crate::domain::common::NoteHeadRow,
    auth: &notarium_core::auth::EngineAuthContext,
) -> Result<crate::domain::common::FolderAncestryFacts, PortError> {
    let (old_facts, _) = build_resource_facts_tx(
        tx,
        &space.space,
        &old_head.parent_folder_id,
        old_head.doc_class,
        Some(old_head.note_id.clone()),
        true,
    )
    .await?;
    let (new_facts, new_anc) = build_resource_facts_tx(
        tx,
        &space.space,
        &old_head.parent_folder_id,
        DocClass::EncryptedNote,
        None,
        true,
    )
    .await?;
    auth.authorize_direct_write(&old_facts, &new_facts)?;
    let cover_folders =
        super::folder_cover::find_cover_folders(tx, &space.scope.space_id, &old_head.note_id)
            .await?;
    for cover_folder in &cover_folders {
        super::folder_cover::authorize_cover_folder_mutation_tx(
            tx,
            &space.space,
            auth,
            cover_folder,
            false,
        )
        .await?;
    }

    Ok(new_anc)
}

pub(crate) async fn mint_and_purge_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<MintAndPurge>,
) -> Result<Committed<MintAndPurgeResult>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "mint_and_purge");
    validate_mutation_identity(&ctx, &request.identity)?;
    if request.input.old_note == request.input.new_note {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if let Some(explicit_slug) = &request.input.new_slug {
        super::folder_cover::validate_new_slug(explicit_slug, false)?;
    }
    // Validate the age armor and prepare the blob under the same deadline as
    // other note writes. The writer resolves an inherited slug from the old head.
    let info = super::notes::analyze_and_prepare_carrier_async(
        deadline,
        &ctx.budget,
        &request.input.encrypted_carrier,
        DocClass::EncryptedNote,
        request.input.new_slug.as_deref().unwrap_or_default(),
        store.blob_codec(),
        None,
    )
    .await?;

    deadline
        .prepare(&ctx.budget, || store.ensure_blob_backend_ready())
        .await?;
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let prepared_blob = info.prepared_blob;
    let encrypted_byte_size = info.byte_size;
    let encrypted_digest = prepared_blob.digest;

    let mut fp_hasher = blake3::Hasher::new();
    fp_hasher.update(request.input.old_note.as_str().as_bytes());
    fp_hasher.update(&[0]);
    fp_hasher.update(request.input.expected_revision.as_str().as_bytes());
    fp_hasher.update(&[0]);
    fp_hasher.update(request.input.new_note.as_str().as_bytes());
    fp_hasher.update(&[0]);
    if let Some(ns) = &request.input.new_slug {
        fp_hasher.update(ns.as_bytes());
    }
    fp_hasher.update(&[0]);
    fp_hasher.update(encrypted_digest.as_bytes());
    let idemp = derive_command_identity_spec(
        &ctx,
        &request.identity,
        "mint_and_purge",
        fp_hasher.finalize().as_bytes(),
    )
    .with_preconditions(&request.preconditions)
    .with_policy(
        ctx.auth(),
        crate::writer::replay::ReplayPolicy::Documents(vec![
            crate::writer::replay::ReplayResource::Write(request.input.old_note.clone()),
            crate::writer::replay::ReplayResource::WriteUnpurged(request.input.new_note.clone()),
        ]),
    );

    store
        .inner
        .check_writer_epoch(&space_rec.scope.space_id, space_rec.active_epoch)?;
    let preflight = ctx.clone();
    let old_note = request.input.old_note.clone();
    let new_note = request.input.new_note.clone();
    let expected_rev = request.input.expected_revision.clone();
    let check_id = idemp.clone();
    let read_existing = || {
        let inner = std::sync::Arc::clone(&store.inner);
        store.with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &preflight.scope().space_id).await?;
                space.scope.check(preflight.scope())?;
                if let Some(receipt) =
                    crate::writer::lookup_command_receipt_tx(&inner, tx, &space.scope, &check_id)
                        .await?
                {
                    if receipt.command_hash != check_id.command_hash {
                        receipt.pending_taint.discard();
                        return Err(DomainError::IdempotencyKeyReused.into());
                    }
                    return Ok(Some(receipt));
                }
                preflight.auth().authorize_space_write(&space.space)?;
                let head = load_note_head_row_tx(tx, &space.scope.space_id, &old_note).await?;
                if head.lifecycle == Lifecycle::Purged
                    || is_note_purge_fenced_tx(tx, &space.scope.space_id, old_note.as_str()).await?
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                authorize_mint_placement_tx(tx, &space, &head, preflight.auth()).await?;
                let collision = super::common::authorized_collision_revision_tx(
                    tx,
                    &space.space,
                    preflight.auth(),
                    &new_note,
                )
                .await?;
                if head.head_rev_id != expected_rev {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                if let Some(current) = collision {
                    return Err(DomainError::RevisionConflict {
                        current,
                        lineage: None,
                    }
                    .into());
                }
                ensure_no_active_backup_holds_for_purge_tx(tx, &space.scope.space_id).await?;
                Ok(None)
            })
        })
    };
    let existing = deadline.prepare(&ctx.budget, read_existing).await?;
    if let Some(mut receipt) = existing {
        if receipt.status != "completed" {
            let mut delivery_taint = receipt.pending_taint;
            if let Some((pending, _, resume_taint)) = deadline
                .prepare(&ctx.budget, || {
                    load_pending_purge_for_idempotency(store, &space_rec.scope, &idemp)
                })
                .await
                .map_err(|err| match err {
                    err @ PortError::Domain(_) => err,
                    err => unknown_commit_outcome("lookup_pending_mint_purge", err.to_string()),
                })?
            {
                delivery_taint.merge(resume_taint);
                store.record_replayed_erasure(
                    &pending.scope,
                    space_rec.active_epoch,
                    pending.canonical_seq,
                    true,
                );
                finish_committed_purge(store, &pending, &ctx.budget, &deadline).await?;
                receipt.pending_taint = delivery_taint;
            } else if let Some(completed) = deadline
                .prepare(&ctx.budget, || {
                    load_completed_receipt_for_idempotency(store, &space_rec.scope, &idemp)
                })
                .await
                .map_err(|err| match err {
                    err @ PortError::Domain(_) => err,
                    err => unknown_commit_outcome("lookup_completed_mint_purge", err.to_string()),
                })?
            {
                delivery_taint.discard();
                receipt = completed;
            } else {
                delivery_taint.discard();
                return Err(unknown_commit_outcome(
                    "missing_pending_purge",
                    "unfinished receipt missing purge state",
                ));
            }
        }
        let stored: StoredCommittedMintAndPurgeV1 = rmp_serde::from_slice(&receipt.response_blob)
            .map_err(|err| {
            unknown_commit_outcome("decode_replayed_mint_purge", err.to_string())
        })?;
        let committed = stored.into_committed(true);
        if receipt.status == "completed" {
            store.record_replayed_erasure(
                committed.receipt.scope(),
                space_rec.active_epoch,
                committed.receipt.seq(),
                true,
            );
        }
        receipt.pending_taint.commit(ctx.auth());
        return Ok(committed);
    }
    let staged_ticket = deadline
        .prepare(&ctx.budget, || {
            store.stage_blob_for_batch(&space_rec.scope, space_rec.active_epoch, &prepared_blob)
        })
        .await?;
    let staged_bytes = staged_ticket.compressed_size;
    let step1_capture: Arc<StdMutex<Option<PendingPurgeExecution>>> = Arc::new(StdMutex::new(None));
    let step1_capture_cl = Arc::clone(&step1_capture);

    let auth = ctx.auth().clone();
    let preconditions = request.preconditions;
    let input = request.input;
    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let idemp_cl = idemp.clone();
    let room_fences = Arc::clone(&store.inner.room_fences);

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp.clone()),
        source_note_ids: Vec::new(),
        staged_bytes,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                auth.authorize_space_write(&live_space.space)?;
                if is_note_purge_fenced_tx(tx, &scope.space_id, input.old_note.as_str()).await? {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if is_note_purge_fenced_tx(tx, &scope.space_id, input.new_note.as_str()).await? {
                    return Err(DomainError::ResourceNotFound.into());
                }

                let old_head = load_note_head_row_tx(tx, &scope.space_id, &input.old_note).await?;
                if old_head.lifecycle == Lifecycle::Purged {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let new_anc =
                    authorize_mint_placement_tx(tx, &live_space, &old_head, &auth).await?;

                let collision = super::common::authorized_collision_revision_tx(
                    tx,
                    &live_space.space,
                    &auth,
                    &input.new_note,
                )
                .await?;
                ensure_no_active_backup_holds_for_purge_tx(tx, &scope.space_id).await?;

                if old_head.head_rev_id != input.expected_revision {
                    return Err(DomainError::RevisionConflict {
                        current: old_head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                if let Some(prec_rev) = &preconditions.revision
                    && *prec_rev != old_head.head_rev_id
                {
                    return Err(DomainError::RevisionConflict {
                        current: old_head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                check_collab_preconditions_tx(tx, &scope.space_id, &input.old_note, &preconditions)
                    .await?;

                // Active live room check BEFORE creating successor (`NotCommitted` retryable failure)!
                if is_note_room_active_tx(tx, &room_fences, &scope, &input.old_note).await? {
                    return Err(unavailable_retryable(
                        "mint_and_purge_blocked_by_active_room",
                        "cannot mint-and-purge note while live collaborative room is active",
                        Duration::from_millis(50),
                    ));
                }

                if let Some(current) = collision {
                    return Err(DomainError::RevisionConflict {
                        current,
                        lineage: None,
                    }
                    .into());
                }

                let succ_slug = input
                    .new_slug
                    .clone()
                    .unwrap_or_else(|| old_head.slug.clone());
                let succ_slug_fold = super::folder_cover::validate_new_slug(&succ_slug, false)?;

                // Exclude `old_note` since it transitions to `'purged'` in this exact atomic transaction!
                if active_note_sibling_exists_tx(
                    tx,
                    &scope.space_id,
                    &old_head.parent_folder_id,
                    &succ_slug_fold,
                    Some(&input.old_note),
                )
                .await?
                {
                    let report_parent = (old_head.parent_folder_id != item_ctx.root_folder_id)
                        .then_some(old_head.parent_folder_id.clone());
                    return Err(DomainError::PathConflict {
                        target: PathTarget {
                            space_id: scope.space_id.clone(),
                            parent: report_parent,
                            component: succ_slug,
                        },
                    }
                    .into());
                }

                let cover_folders =
                    super::folder_cover::find_cover_folders(tx, &scope.space_id, &input.old_note)
                        .await?;
                // Preview contiguous SpaceSeq allocations (`purge_seq`, `create_seq`, and cleared folder covers).
                let (_first_seq, visibility_seq) =
                    item_ctx.preview_seq_range(2 + cover_folders.len() as u64)?;
                let purge_seq = item_ctx.alloc_next_seq()?;
                let create_seq = item_ctx.alloc_next_seq()?;
                let tombstone_rev = new_revision_id()?;
                let new_note_rev = new_revision_id()?;
                let purge_id = new_prefixed_hex_id("prg_")?;
                let now_ts = now_utc_timestamp()?;
                let now_ms = now_unix_ms()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);

                // 1. Activate and bind successor CAS blob FIRST so ref_count stays >= 1 before old refs release!
                item_ctx.record_staged_ticket(staged_ticket.clone());
                activate_and_bind_blob_ref_tx(
                    tx,
                    &item_ctx.scope,
                    item_ctx.active_epoch,
                    &BlobReferenceClaim {
                        ticket: staged_ticket,
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: input.new_note.as_str().to_owned(),
                        owner_rev_id: new_note_rev.as_str().to_owned(),
                        resource_key: "carrier".to_owned(),
                    },
                    create_seq,
                )
                .await?;

                // 2.Tombstone and erase `old_note` + initiate CAS retirement for resulting zero-ref digests!
                let retirement_ids = execute_sql_erasure_for_old_note_tx(
                    tx,
                    &scope,
                    item_ctx.active_epoch,
                    &old_head,
                    Some(&input.new_note),
                    &tombstone_rev,
                    purge_seq,
                    &purge_id,
                    auth.principal(),
                    now_ts,
                )
                .await?;

                // 3. Insert successor `note_heads` and `revisions` (`EncryptedNote`, zero plaintext metadata!).
                let succ_title = succ_slug.clone();
                let succ_title_fold = normalize_title_key(&succ_title);
                let create_i64 = create_seq.get() as i64;
                let vis_i64 = visibility_seq.get() as i64;
                let enc_class_str = doc_class_to_db(DocClass::EncryptedNote);

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "INSERT INTO note_heads (
                                space_id, note_id, parent_folder_id, slug, slug_fold,
                                title, title_fold, doc_class, head_rev_id,
                                content_blake3, byte_size, lifecycle_state, visibility_mask,
                                settlement_successor_id, created_seq, updated_seq,
                                created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id
                             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'active', 0, NULL, ?, ?, ?, ?, ?, ?, ?)",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(input.new_note.as_str())
                        .bind(old_head.parent_folder_id.as_str())
                        .bind(&succ_slug)
                        .bind(&succ_slug_fold)
                        .bind(&succ_title)
                        .bind(&succ_title_fold)
                        .bind(enc_class_str)
                        .bind(new_note_rev.as_str())
                        .bind(encrypted_digest.as_bytes().as_slice())
                        .bind(encrypted_byte_size as i64)
                        .bind(create_i64)
                        .bind(vis_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_insert_minted_note", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "INSERT INTO note_heads (
                                space_id, note_id, parent_folder_id, slug, slug_fold,
                                title, title_fold, doc_class, head_rev_id,
                                content_blake3, byte_size, lifecycle_state, visibility_mask,
                                settlement_successor_id, created_seq, updated_seq,
                                created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id
                             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'active', 0, NULL, $12, $13, $14, $15, $14, $15, $16)",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(input.new_note.as_str())
                        .bind(old_head.parent_folder_id.as_str())
                        .bind(&succ_slug)
                        .bind(&succ_slug_fold)
                        .bind(&succ_title)
                        .bind(&succ_title_fold)
                        .bind(enc_class_str)
                        .bind(new_note_rev.as_str())
                        .bind(encrypted_digest.as_bytes().as_slice())
                        .bind(encrypted_byte_size as i64)
                        .bind(create_i64)
                        .bind(vis_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_insert_minted_note", err.to_string())
                        })?;
                    }
                }

                let current_schema = load_current_space_schema_tx(tx, &scope.space_id).await?;
                let run_opt = extract_agent_run_from_auth(&auth);
                let new_meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        folder_page: false,
                        note_id: input.new_note.clone(),
                        parent_folder_id: old_head.parent_folder_id.clone(),
                        is_root_child: new_anc.is_root_child,
                        slug: succ_slug,
                        slug_fold: succ_slug_fold,
                        title: succ_title,
                        doc_class: DocClass::EncryptedNote,
                        lifecycle: Lifecycle::Active,
                        visibility_mask: 0,
                        byte_size: encrypted_byte_size,
                        content_digest: Some(encrypted_digest),
                        schema_revision: current_schema.map(|s| s.schema_revision),
                        raw_fields: None,
                        evaluated_fields: Default::default(),
                        diagnostics: Vec::new(),
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope,
                    &new_note_rev,
                    "note",
                    input.new_note.as_str(),
                    create_seq,
                    visibility_seq,
                    None,
                    None,
                    Some(encrypted_digest),
                    &new_meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                let cover_events = super::folder_cover::clear_folders(
                    tx,
                    item_ctx,
                    &scope,
                    &cover_folders,
                    visibility_seq,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;
                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope,
                        run_id,
                        auth.principal(),
                        purge_seq,
                        visibility_seq,
                        now_ts,
                    )
                    .await?;
                }

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(purge_seq, visibility_seq)?;
                // Effect payload references ONLY `new_note`, never `old_note`!
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope.clone(),
                    range,
                    "mint_and_purge",
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: input.new_note.clone(),
                            revision: new_note_rev.clone(),
                            rank_version: note_rank_version_digest(&new_note_rev, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: DocClass::EncryptedNote,
                            changed_fields: Default::default(),
                        }],
                    },
                    vec![input.new_note.clone()],
                )?;

                let receipt = MutationReceiptToken::new(scope.clone(), visibility_seq)?;
                let stored_resp = StoredCommittedMintAndPurgeV1 {
                    old_note: input.old_note.clone(),
                    new_note: NoteRevision {
                        note: input.new_note.clone(),
                        revision: new_note_rev.clone(),
                    },
                    receipt: receipt.clone(),
                };
                let detail_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;
                let scrubbed_resp = StoredCommittedMintAndPurgeV1 {
                    old_note: input.old_note.clone(),
                    new_note: NoteRevision {
                        note: input.new_note.clone(),
                        revision: RevisionId::from_bytes([0u8; 16]),
                    },
                    receipt,
                };
                let sanitized_bytes = CanonicalStore::encode_command_outcome(&scrubbed_resp)?;

                insert_pending_purge_row_tx(
                    tx,
                    &scope,
                    &purge_id,
                    &idemp_cl,
                    &input.old_note,
                    Some(&input.new_note),
                    Some(&new_note_rev),
                    visibility_seq,
                    &retirement_ids,
                    &detail_bytes,
                    now_ms,
                )
                .await?;

                item_ctx.mark_receipt_pending_purge();
                *step1_capture_cl.lock().expect("step1 capture mutex") =
                    Some(PendingPurgeExecution {
                        purge_id,
                        scope: scope.clone(),
                        active_epoch: item_ctx.active_epoch,
                        actor_id: idemp_cl.actor.as_str().to_owned(),
                        idempotency_key: idemp_cl.command_key.as_str().to_owned(),
                        old_note_id: input.old_note.clone(),
                        canonical_seq: visibility_seq,
                        retirement_ids,
                    });

                let mut events = Vec::with_capacity(2 + cover_events.len());
                events.push(BatchEventDraft {
                    space_seq: purge_seq,
                    entity_type: "note".to_owned(),
                    entity_id: input.old_note.as_str().to_owned(),
                    op_kind: "purge".to_owned(),
                    rev_id: tombstone_rev,
                    lifecycle: Lifecycle::Purged,
                    doc_class: Some(old_head.doc_class),
                });
                events.push(BatchEventDraft {
                    space_seq: create_seq,
                    entity_type: "note".to_owned(),
                    entity_id: input.new_note.as_str().to_owned(),
                    op_kind: "create".to_owned(),
                    rev_id: new_note_rev,
                    lifecycle: Lifecycle::Active,
                    doc_class: Some(DocClass::EncryptedNote),
                });
                events.extend(cover_events);

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "mint_and_purge".to_owned(),
                    events,
                    change_payload: Some(cp),
                    receipt_detail_blob: Some(detail_bytes.clone()),
                    receipt_sanitized_blob: sanitized_bytes,
                    receipt_owner_note_ids: vec![input.new_note],
                    response_bytes: detail_bytes,
                })
            })
        }),
    };

    match deadline
        .submit_with_replay::<StoredCommittedMintAndPurgeV1>(store, &ctx.budget, intent)
        .await
    {
        Ok((stored, replayed)) => {
            let captured = step1_capture.lock().expect("step1 capture mutex").take();
            let committed = stored.into_committed(replayed);
            if let Some(exec) = captured {
                finish_committed_purge(store, &exec, &ctx.budget, &deadline).await?;
            } else {
                store.record_replayed_erasure(
                    committed.receipt.scope(),
                    space_rec.active_epoch,
                    committed.receipt.seq(),
                    true,
                );
            }
            Ok(committed)
        }
        Err(PortError::Unavailable(failure))
            if failure.effect() == notarium_core::error::CommitEffect::NotCommitted =>
        {
            if let Some((pending, response, pending_taint)) = deadline
                .prepare(&ctx.budget, || {
                    load_pending_purge_for_idempotency(store, &space_rec.scope, &idemp)
                })
                .await?
            {
                store.record_replayed_erasure(
                    &pending.scope,
                    space_rec.active_epoch,
                    pending.canonical_seq,
                    true,
                );
                finish_committed_purge(store, &pending, &ctx.budget, &deadline).await?;
                let stored: StoredCommittedMintAndPurgeV1 = rmp_serde::from_slice(&response)
                    .map_err(|err| {
                        unknown_commit_outcome("decode_resumed_mint_purge_resp", err.to_string())
                    })?;
                pending_taint.commit(ctx.auth());
                return Ok(stored.into_committed(true));
            }
            if let Some(receipt) = deadline
                .prepare(&ctx.budget, || {
                    load_completed_receipt_for_idempotency(store, &space_rec.scope, &idemp)
                })
                .await?
            {
                let stored: StoredCommittedMintAndPurgeV1 =
                    rmp_serde::from_slice(&receipt.response_blob).map_err(|err| {
                        unknown_commit_outcome("decode_completed_mint_purge_resp", err.to_string())
                    })?;
                let committed = stored.into_committed(true);
                store.record_replayed_erasure(
                    committed.receipt.scope(),
                    space_rec.active_epoch,
                    committed.receipt.seq(),
                    true,
                );
                receipt.pending_taint.commit(ctx.auth());
                return Ok(committed);
            }
            Err(unavailable_retryable(
                "mint_and_purge_unavailable",
                "mint-and-purge temporarily unavailable; retry same command",
                Duration::from_millis(25),
            ))
        }
        Err(other) => Err(other),
    }
}

async fn finish_committed_purge(
    store: &CanonicalStore,
    pending: &PendingPurgeExecution,
    budget: &notarium_core::ports::CallBudget,
    deadline: &super::common::CommandDeadline,
) -> Result<(), PortError> {
    deadline
        .wait(budget, || drive_pending_purge_steps_2_and_3(store, pending))
        .await
        .map_err(|err| unknown_commit_outcome("purge_completion_interrupted", err.to_string()))?
}

async fn drive_pending_purge_steps_2_and_3(
    store: &CanonicalStore,
    exec: &PendingPurgeExecution,
) -> Result<(), PortError> {
    store
        .inner
        .room_fences
        .remove_note(&exec.scope.space_id, &exec.old_note_id);

    // Step 2: Drive physical CAS retirements (local unlink + dir fsync, or S3 terminal marker + versioned DELETE).
    for ret_id in &exec.retirement_ids {
        if let Err(err) = store
            .drive_retirement_to_completion(&exec.scope, exec.active_epoch, ret_id)
            .await
        {
            let _ = record_pending_purge_safe_error(
                store,
                &exec.scope,
                exec.active_epoch,
                &exec.purge_id,
                "cas_retirement_step_failed",
            )
            .await;
            return Err(unknown_commit_outcome(
                "purge_step2_cas_retirement_incomplete",
                format!("Step 1 SQL fence committed; CAS retirement incomplete: {err}"),
            ));
        }
    }

    if let Err(err) =
        mark_pending_purge_cas_retired(store, &exec.scope, exec.active_epoch, &exec.purge_id).await
    {
        return Err(unknown_commit_outcome(
            "purge_step2_mark_cas_retired_failed",
            format!("CAS retired, phase update failed: {err}"),
        ));
    }

    // Step 3: Mark `pending_purges` and `command_receipts` completed!
    if let Err(err) = mark_pending_purge_completed_tx(
        store,
        &exec.scope,
        exec.active_epoch,
        &exec.purge_id,
        &exec.actor_id,
        &exec.idempotency_key,
    )
    .await
    {
        return Err(unknown_commit_outcome(
            "purge_step3_complete_failed",
            format!("CAS retired, final completion update failed: {err}"),
        ));
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_sql_erasure_for_old_note_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    old_head: &crate::domain::common::NoteHeadRow,
    successor_note_id: Option<&NoteId>,
    tombstone_rev_id: &RevisionId,
    purge_seq: SpaceSeq,
    purge_id: &str,
    actor_id: &PrincipalId,
    now_ts: notarium_core::value::Timestamp,
) -> Result<Vec<String>, PortError> {
    let (sec, nsec) = encode_timestamp_parts(now_ts);
    let pseq_i64 = purge_seq.get() as i64;
    let old_lc_str = crate::codec::lifecycle_to_db(old_head.lifecycle);
    let old_id_str = old_head.note_id.as_str();
    let succ_str = successor_note_id.map(NoteId::as_str);

    // 1. Permanent `revision_purge_fences` row!
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO revision_purge_fences (
                    space_id, history_incarnation, note_id, purge_seq,
                    old_identity_state, successor_note_id, created_at_sec, created_at_nsec
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(old_id_str)
            .bind(pseq_i64)
            .bind(old_lc_str)
            .bind(succ_str)
            .bind(sec)
            .bind(nsec)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_insert_purge_fence", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO revision_purge_fences (
                    space_id, history_incarnation, note_id, purge_seq,
                    old_identity_state, successor_note_id, created_at_sec, created_at_nsec
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(old_id_str)
            .bind(pseq_i64)
            .bind(old_lc_str)
            .bind(succ_str)
            .bind(sec)
            .bind(nsec)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_purge_fence", err.to_string()))?;
        }
    }

    // 2. Clear overlays, rank revisions, note aliases, observations, collab sessions/logs, and note revisions!
    //    Use separate indexed DELETEs on PK (`view_rank_overlays`), `idx_view_rank_overlays_target`,
    //    `idx_revisions_projection_rank_key` (`\x1f..\x20` range), and `idx_revisions_projection_rank_target`.
    let rank_view_lo = format!("{old_id_str}\x1f");
    let rank_view_hi = format!("{old_id_str}\x20");
    let rank_incarnations = distinct_rank_incarnations_tx(tx, &scope.space_id).await?;
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(PURGE_DEL_OVERLAYS_VIEW_SQLITE_SQL)
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_purge_del_overlays_view", err.to_string())
                })?;

            sqlx::query(PURGE_DEL_OVERLAYS_TARGET_SQLITE_SQL)
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_purge_del_overlays_target", err.to_string())
                })?;

            for inc in &rank_incarnations {
                sqlx::query(PURGE_DEL_RANK_REVS_VIEW_SQLITE_SQL)
                    .bind(scope.space_id.as_str())
                    .bind(inc.as_slice())
                    .bind(&rank_view_lo)
                    .bind(&rank_view_hi)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_purge_del_rank_revs_view", err.to_string())
                    })?;

                sqlx::query(PURGE_DEL_RANK_REVS_TARGET_SQLITE_SQL)
                    .bind(scope.space_id.as_str())
                    .bind(inc.as_slice())
                    .bind(old_id_str)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("sqlite_purge_del_rank_revs_target", err.to_string())
                    })?;
            }

            sqlx::query("DELETE FROM note_aliases WHERE space_id = ? AND target_note_id = ?")
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_purge_del_aliases", err.to_string())
                })?;

            let purged_current_schema: i64 = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM space_field_schemas
                    WHERE space_id = ? AND schema_note_id = ? AND is_current = 1
                 )",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_purge_check_space_schemas", err.to_string())
            })?;

            sqlx::query(
                "DELETE FROM space_field_schemas WHERE space_id = ? AND schema_note_id = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .execute(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_purge_del_space_schemas", err.to_string())
            })?;

            if purged_current_schema != 0 {
                // Hard-purging the active Space schema removes only the purged note's
                // rows (preserving living historical schema notes) and appends an
                // explicit clear transition at `purge_seq` so cuts at or after the
                // purge never resurrect an earlier schema.
                sqlx::query(
                    "INSERT INTO space_schema_clears (space_id, history_incarnation, clear_seq)
                     VALUES (?, ?, ?)
                     ON CONFLICT DO NOTHING",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(pseq_i64)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_purge_mark_schema_cleared", err.to_string())
                })?;
            }

            sqlx::query("DELETE FROM materialized_observations WHERE space_id = ? AND note_id = ?")
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_purge_del_obs", err.to_string()))?;

            sqlx::query("DELETE FROM collab_update_log WHERE space_id = ? AND note_id = ?")
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_purge_del_collab_log", err.to_string())
                })?;

            sqlx::query("DELETE FROM collab_sessions WHERE space_id = ? AND note_id = ?")
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_purge_del_collab_sess", err.to_string())
                })?;

            sqlx::query(
                "DELETE FROM revisions WHERE space_id = ? AND entity_type = 'note' AND entity_key = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_purge_del_revs", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(PURGE_DEL_OVERLAYS_VIEW_PG_SQL)
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_purge_del_overlays_view", err.to_string())
                })?;

            sqlx::query(PURGE_DEL_OVERLAYS_TARGET_PG_SQL)
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_purge_del_overlays_target", err.to_string())
                })?;

            for inc in &rank_incarnations {
                sqlx::query(PURGE_DEL_RANK_REVS_VIEW_PG_SQL)
                    .bind(scope.space_id.as_str())
                    .bind(inc.as_slice())
                    .bind(&rank_view_lo)
                    .bind(&rank_view_hi)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("pg_purge_del_rank_revs_view", err.to_string())
                    })?;

                sqlx::query(PURGE_DEL_RANK_REVS_TARGET_PG_SQL)
                    .bind(scope.space_id.as_str())
                    .bind(inc.as_slice())
                    .bind(old_id_str)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| {
                        internal_not_committed("pg_purge_del_rank_revs_target", err.to_string())
                    })?;
            }

            sqlx::query("DELETE FROM note_aliases WHERE space_id = $1 AND target_note_id = $2")
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_purge_del_aliases", err.to_string()))?;

            let purged_current_schema: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM space_field_schemas
                    WHERE space_id = $1 AND schema_note_id = $2 AND is_current = 1
                 )",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("pg_purge_check_space_schemas", err.to_string())
            })?;

            sqlx::query(
                "DELETE FROM space_field_schemas WHERE space_id = $1 AND schema_note_id = $2",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_purge_del_space_schemas", err.to_string()))?;

            if purged_current_schema {
                sqlx::query(
                    "INSERT INTO space_schema_clears (space_id, history_incarnation, clear_seq)
                     VALUES ($1, $2, $3)
                     ON CONFLICT DO NOTHING",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(pseq_i64)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_purge_mark_schema_cleared", err.to_string())
                })?;
            }

            sqlx::query(
                "DELETE FROM materialized_observations WHERE space_id = $1 AND note_id = $2",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_purge_del_obs", err.to_string()))?;

            sqlx::query("DELETE FROM collab_update_log WHERE space_id = $1 AND note_id = $2")
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_purge_del_collab_log", err.to_string())
                })?;

            sqlx::query("DELETE FROM collab_sessions WHERE space_id = $1 AND note_id = $2")
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("pg_purge_del_collab_sess", err.to_string())
                })?;

            sqlx::query(
                "DELETE FROM revisions WHERE space_id = $1 AND entity_type = 'note' AND entity_key = $2",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_purge_del_revs", err.to_string()))?;
        }
    }

    let mut zero_ref_digests: BTreeSet<ContentDigest> = BTreeSet::new();

    // 4. Erase owned multi-note payloads via `payload_owners`!
    let owned_payloads: Vec<(String, String)> = match tx {
        BackendConn::Sqlite(conn) => {
            let rows = sqlx::query(
                "SELECT payload_kind, payload_id FROM payload_owners WHERE space_id = ? AND note_id = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_purge_load_owners", err.to_string()))?;
            rows.into_iter()
                .map(|r| (r.get("payload_kind"), r.get("payload_id")))
                .collect()
        }
        BackendConn::Postgres(conn) => {
            let rows = sqlx::query(
                "SELECT payload_kind, payload_id FROM payload_owners WHERE space_id = $1 AND note_id = $2",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_purge_load_owners", err.to_string()))?;
            rows.into_iter()
                .map(|r| (r.get("payload_kind"), r.get("payload_id")))
                .collect()
        }
    };

    let mut erased_detail_ids = Vec::new();
    for (pkind, pid) in owned_payloads {
        match pkind.as_str() {
            "change_payload" => match tx {
                BackendConn::Sqlite(conn) => {
                    sqlx::query(
                        "UPDATE change_payloads
                         SET erased_by_purge = 1, effect_msgpack = NULL
                         WHERE space_id = ? AND payload_id = ?",
                    )
                    .bind(scope.space_id.as_str())
                    .bind(&pid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| internal_not_committed("sqlite_erase_cp", err.to_string()))?;
                }
                BackendConn::Postgres(conn) => {
                    sqlx::query(
                        "UPDATE change_payloads
                         SET erased_by_purge = 1, effect_msgpack = NULL
                         WHERE space_id = $1 AND payload_id = $2",
                    )
                    .bind(scope.space_id.as_str())
                    .bind(&pid)
                    .execute(&mut **conn)
                    .await
                    .map_err(|err| internal_not_committed("pg_erase_cp", err.to_string()))?;
                }
            },
            "command_receipt" => {
                let rcpt_pay_id = format!("rcpt_pay:{pid}");
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE change_payloads
                             SET erased_by_purge = 1, effect_msgpack = NULL
                             WHERE space_id = ? AND payload_id = ?",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(&rcpt_pay_id)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_erase_rcpt_pay", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE change_payloads
                             SET erased_by_purge = 1, effect_msgpack = NULL
                             WHERE space_id = $1 AND payload_id = $2",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(&rcpt_pay_id)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_erase_rcpt_pay", err.to_string())
                        })?;
                    }
                }
                erased_detail_ids.push(rcpt_pay_id);
            }
            "content_job" => {
                let enc_bit = crate::peers::doc_class_mask_bit(DocClass::EncryptedNote);
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET payload_msgpack = NULL, result_msgpack = NULL,
                                 artifacts_json = '[]', payload_erased_by_purge = 1,
                                 required_classes_mask = required_classes_mask | ?
                             WHERE space_id = ? AND job_id = ?",
                        )
                        .bind(enc_bit)
                        .bind(scope.space_id.as_str())
                        .bind(&pid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_erase_job_pay", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET payload_msgpack = NULL, result_msgpack = NULL,
                                 artifacts_json = '[]', payload_erased_by_purge = 1,
                                 required_classes_mask = required_classes_mask | $1
                             WHERE space_id = $2 AND job_id = $3",
                        )
                        .bind(enc_bit)
                        .bind(scope.space_id.as_str())
                        .bind(&pid)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_erase_job_pay", err.to_string())
                        })?;
                    }
                }
            }
            _ => {}
        }
    }

    receipt_pointers::clear(tx, scope, &erased_detail_ids).await?;
    scrub_legacy_mint_and_purge_receipts_tx(tx, scope, &old_head.note_id, &erased_detail_ids)
        .await?;

    // Erase all payload_owners referencing `old_note`!
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query("DELETE FROM payload_owners WHERE space_id = ? AND note_id = ?")
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("sqlite_purge_del_po", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query("DELETE FROM payload_owners WHERE space_id = $1 AND note_id = $2")
                .bind(scope.space_id.as_str())
                .bind(old_id_str)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_purge_del_po", err.to_string()))?;
        }
    }

    // 5. Tombstone `note_heads` row (`content_blake3 = NULL, byte_size = 0, lifecycle_state = 'purged'`, zero plaintext!).
    let purged_slug = format!("purged-{old_id_str}");
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE note_heads
                 SET slug = ?, slug_fold = ?, title = '', title_fold = '',
                     head_rev_id = ?, content_blake3 = NULL,
                     byte_size = 0, lifecycle_state = 'purged',
                     settlement_successor_id = ?, updated_seq = ?,
                     updated_at_sec = ?, updated_at_nsec = ?, last_actor_id = ?
                 WHERE space_id = ? AND note_id = ?",
            )
            .bind(&purged_slug)
            .bind(&purged_slug)
            .bind(tombstone_rev_id.as_str())
            .bind(succ_str)
            .bind(pseq_i64)
            .bind(sec)
            .bind(nsec)
            .bind(actor_id.as_str())
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_tombstone_note_head", err.to_string()))?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE note_heads
                 SET slug = $1, slug_fold = $1, title = '', title_fold = '',
                     head_rev_id = $2, content_blake3 = NULL,
                     byte_size = 0, lifecycle_state = 'purged',
                     settlement_successor_id = $3, updated_seq = $4,
                     updated_at_sec = $5, updated_at_nsec = $6, last_actor_id = $7
                 WHERE space_id = $8 AND note_id = $9",
            )
            .bind(&purged_slug)
            .bind(tombstone_rev_id.as_str())
            .bind(succ_str)
            .bind(pseq_i64)
            .bind(sec)
            .bind(nsec)
            .bind(actor_id.as_str())
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_tombstone_note_head", err.to_string()))?;
        }
    }

    // 5c. Scrub any prior MintAndPurge pending_purges rows where this purged note was
    //     recorded as the encrypted successor so neither its RevisionId nor un-scrubbed
    //     receipt detail survives hard purge or leaks into subsequent backups.
    scrub_pending_purge_successor_receipts_tx(tx, scope, &old_head.note_id).await?;
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "UPDATE pending_purges
                 SET new_note_rev_id = NULL, sanitized_response_msgpack = X''
                 WHERE space_id = ? AND new_note_id IS NOT NULL AND new_note_id = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .execute(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_scrub_successor_pending_purges", err.to_string())
            })?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "UPDATE pending_purges
                 SET new_note_rev_id = NULL, sanitized_response_msgpack = ''::BYTEA
                 WHERE space_id = $1 AND new_note_id IS NOT NULL AND new_note_id COLLATE \"C\" = $2",
            )
            .bind(scope.space_id.as_str())
            .bind(old_id_str)
            .execute(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("pg_scrub_successor_pending_purges", err.to_string())
            })?;
        }
    }

    // 6. Release CAS references for NoteRevision + CollabSnapshot, and seal zero-ref digests into `'retiring'`!
    let note_zero =
        release_owner_blob_refs_tx(tx, &scope.space_id, BlobOwnerKind::NoteRevision, old_id_str)
            .await?;
    zero_ref_digests.extend(note_zero);

    let collab_zero = release_owner_blob_refs_tx(
        tx,
        &scope.space_id,
        BlobOwnerKind::CollabSnapshot,
        old_id_str,
    )
    .await?;
    zero_ref_digests.extend(collab_zero);

    let mut retirement_ids = Vec::new();
    for digest in zero_ref_digests {
        if let Some(ret_id) = initiate_digest_retirement_tx(
            tx,
            scope,
            active_epoch,
            digest,
            RetirementReason::Purge,
            Some(purge_id),
        )
        .await?
        {
            retirement_ids.push(ret_id);
        }
    }

    Ok(retirement_ids)
}

async fn ensure_no_active_backup_holds_for_purge_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
) -> Result<(), PortError> {
    let hold_exists: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT 1 FROM backup_holds WHERE space_id = ? AND scoped_export=0 LIMIT 1",
        )
        .bind(space_id.as_str())
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_purge_check_holds", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT 1::BIGINT FROM backup_holds WHERE space_id = $1 AND scoped_export=0 LIMIT 1",
        )
        .bind(space_id.as_str())
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_purge_check_holds", err))?,
    };
    if hold_exists.is_some() {
        return Err(unavailable_retryable(
            "purge_blocked_by_backup_hold",
            "cannot initiate purge while a paired backup hold is active",
            Duration::from_millis(100),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_pending_purge_row_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    purge_id: &str,
    idemp: &CommandIdentitySpec,
    old_note: &NoteId,
    new_note: Option<&NoteId>,
    new_note_rev: Option<&RevisionId>,
    canonical_seq: SpaceSeq,
    retirement_ids: &[String],
    sanitized_response_msgpack: &[u8],
    now_ms: i64,
) -> Result<(), PortError> {
    let ret_json = serde_json::to_string(retirement_ids)
        .map_err(|err| internal_not_committed("encode_purge_ret_ids", err.to_string()))?;
    let seq_i64 = canonical_seq.get() as i64;

    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query(
                "INSERT INTO pending_purges (
                    space_id, purge_id, history_incarnation, actor_id, idempotency_key,
                    command_hash, old_note_id, new_note_id, new_note_rev_id, canonical_seq,
                    phase, retirement_ids_json, sanitized_response_msgpack, last_safe_error,
                    created_at_ms, updated_at_ms
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'sql_erased', ?, ?, NULL, ?, ?)",
            )
            .bind(scope.space_id.as_str())
            .bind(purge_id)
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(idemp.actor.as_str())
            .bind(idemp.command_key.as_str())
            .bind(idemp.command_hash.as_bytes().as_slice())
            .bind(old_note.as_str())
            .bind(new_note.map(NoteId::as_str))
            .bind(new_note_rev.map(RevisionId::as_str))
            .bind(seq_i64)
            .bind(&ret_json)
            .bind(sanitized_response_msgpack)
            .bind(now_ms)
            .bind(now_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_insert_pending_purge", err.to_string())
            })?;
        }
        BackendConn::Postgres(conn) => {
            sqlx::query(
                "INSERT INTO pending_purges (
                    space_id, purge_id, history_incarnation, actor_id, idempotency_key,
                    command_hash, old_note_id, new_note_id, new_note_rev_id, canonical_seq,
                    phase, retirement_ids_json, sanitized_response_msgpack, last_safe_error,
                    created_at_ms, updated_at_ms
                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'sql_erased', $11, $12, NULL, $13, $13)",
            )
            .bind(scope.space_id.as_str())
            .bind(purge_id)
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(idemp.actor.as_str())
            .bind(idemp.command_key.as_str())
            .bind(idemp.command_hash.as_bytes().as_slice())
            .bind(old_note.as_str())
            .bind(new_note.map(NoteId::as_str))
            .bind(new_note_rev.map(RevisionId::as_str))
            .bind(seq_i64)
            .bind(&ret_json)
            .bind(sanitized_response_msgpack)
            .bind(now_ms)
            .execute(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_insert_pending_purge", err.to_string()))?;
        }
    }
    Ok(())
}

async fn load_pending_purge_for_idempotency(
    store: &CanonicalStore,
    scope: &HistoryScope,
    idemp: &CommandIdentitySpec,
) -> Result<
    Option<(
        PendingPurgeExecution,
        Vec<u8>,
        notarium_core::auth::PendingTaint,
    )>,
    PortError,
> {
    if let Some(guard) = idemp.canonical_effect() {
        guard.check()?;
    }
    let scope_cl = scope.clone();
    let idemp_cl = idemp.clone();
    let space_rec = store.read_space(&scope.space_id).await?;
    space_rec.scope.check(scope)?;

    let loaded = store
        .with_read_tx(|tx| {
            Box::pin(async move {
                let raw: Option<RawLookupPendingPurgeRow> = match tx {
                    BackendConn::Sqlite(conn) => {
                        let row = sqlx::query(
                            "SELECT purge_id, command_hash, old_note_id, retirement_ids_json, sanitized_response_msgpack, canonical_seq
                             FROM pending_purges
                             WHERE space_id = ? AND history_incarnation = ? AND actor_id = ? AND idempotency_key = ?
                               AND phase IN ('sql_erased', 'cas_retired')
                             ORDER BY created_at_ms DESC
                             LIMIT 1",
                        )
                        .bind(scope_cl.space_id.as_str())
                        .bind(scope_cl.incarnation.as_bytes().as_slice())
                        .bind(idemp_cl.actor.as_str())
                        .bind(idemp_cl.command_key.as_str())
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_lookup_pending_purge", err.to_string())
                        })?;
                        row.map(|r| {
                            (
                                r.get("purge_id"),
                                r.get("command_hash"),
                                r.get("old_note_id"),
                                r.get("retirement_ids_json"),
                                r.get("sanitized_response_msgpack"),
                                r.get("canonical_seq"),
                            )
                        })
                    }
                    BackendConn::Postgres(conn) => {
                        let row = sqlx::query(
                            "SELECT purge_id, command_hash, old_note_id, retirement_ids_json, sanitized_response_msgpack, canonical_seq
                             FROM pending_purges
                             WHERE space_id = $1 AND history_incarnation = $2 AND actor_id = $3 AND idempotency_key = $4
                               AND phase IN ('sql_erased', 'cas_retired')
                             ORDER BY created_at_ms DESC
                             LIMIT 1",
                        )
                        .bind(scope_cl.space_id.as_str())
                        .bind(scope_cl.incarnation.as_bytes().as_slice())
                        .bind(idemp_cl.actor.as_str())
                        .bind(idemp_cl.command_key.as_str())
                        .fetch_optional(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_lookup_pending_purge", err)
                        })?;
                        row.map(|r| {
                            (
                                r.get("purge_id"),
                                r.get("command_hash"),
                                r.get("old_note_id"),
                                r.get("retirement_ids_json"),
                                r.get("sanitized_response_msgpack"),
                                r.get("canonical_seq"),
                            )
                        })
                    }
                };

                let Some((purge_id, hash_bytes, old_note_raw, ret_json, resp_msgpack, seq)) = raw else {
                    return Ok(None);
                };
                let hash_matches = idemp_cl.command_hash.as_bytes() == hash_bytes.as_slice();
                let pending_taint = idemp_cl.authorize_replay(tx, &scope_cl, hash_matches).await?;
                if !hash_matches {
                    pending_taint.discard();
                    return Err(DomainError::IdempotencyKeyReused.into());
                }
                let old_note_id = NoteId::parse(&old_note_raw).map_err(|_| {
                    internal_not_committed("corrupt_pending_purge_note", "invalid old_note_id")
                })?;
                let retirement_ids: Vec<String> =
                    serde_json::from_str(&ret_json).map_err(|err| {
                        internal_not_committed("corrupt_pending_purge_ret", err.to_string())
                    })?;

                Ok(Some((
                    PendingPurgeExecution {
                        purge_id,
                        scope: scope_cl,
                        active_epoch: space_rec.active_epoch,
                        actor_id: idemp_cl.actor.as_str().to_owned(),
                        idempotency_key: idemp_cl.command_key.as_str().to_owned(),
                        old_note_id,
                        canonical_seq: crate::codec::i64_to_space_seq(seq)?,
                        retirement_ids,
                    },
                    resp_msgpack,
                    pending_taint,
                )))
            })
        })
        .await?;
    if let Some(guard) = idemp.canonical_effect() {
        guard.check()?;
    }
    Ok(loaded)
}

async fn load_completed_receipt_for_idempotency(
    store: &CanonicalStore,
    scope: &HistoryScope,
    idemp: &CommandIdentitySpec,
) -> Result<Option<crate::writer::StoredReceiptRow>, PortError> {
    let scope_cl = scope.clone();
    let idemp_cl = idemp.clone();
    let space_rec = store.read_space(&scope.space_id).await?;
    space_rec.scope.check(scope)?;
    let inner = std::sync::Arc::clone(&store.inner);
    store
        .with_read_tx(|tx| {
            Box::pin(async move {
                let Some(receipt) =
                    crate::writer::lookup_command_receipt_tx(&inner, tx, &scope_cl, &idemp_cl)
                        .await?
                else {
                    return Ok(None);
                };
                if receipt.command_hash != idemp_cl.command_hash {
                    receipt.pending_taint.discard();
                    return Err(DomainError::IdempotencyKeyReused.into());
                }
                if receipt.status == "completed" {
                    Ok(Some(receipt))
                } else {
                    receipt.pending_taint.discard();
                    Ok(None)
                }
            })
        })
        .await
}

async fn scrub_command_receipt_envelope_for_note_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    incarnation: Option<&[u8]>,
    actor_id: &str,
    idempotency_key: &str,
    purged_note: &NoteId,
) -> Result<(), PortError> {
    let zero_rev = RevisionId::from_bytes([0u8; 16]);
    let rows: Vec<(Vec<u8>, Vec<u8>)> = match (&mut *tx, incarnation) {
        (BackendConn::Sqlite(conn), Some(inc)) => {
            let found = sqlx::query(
                "SELECT history_incarnation, sanitized_envelope_msgpack FROM command_receipts
                 WHERE space_id = ? AND history_incarnation = ? AND actor_id = ? AND idempotency_key = ?",
            )
            .bind(space_id.as_str())
            .bind(inc)
            .bind(actor_id)
            .bind(idempotency_key)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_legacy_rcpt", err.to_string()))?;
            found
                .into_iter()
                .map(|r| {
                    (
                        r.get("history_incarnation"),
                        r.get("sanitized_envelope_msgpack"),
                    )
                })
                .collect()
        }
        (BackendConn::Sqlite(conn), None) => {
            let found = sqlx::query(
                "SELECT history_incarnation, sanitized_envelope_msgpack FROM command_receipts
                 WHERE space_id = ? AND actor_id = ? AND idempotency_key = ?",
            )
            .bind(space_id.as_str())
            .bind(actor_id)
            .bind(idempotency_key)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_legacy_rcpt", err.to_string()))?;
            found
                .into_iter()
                .map(|r| {
                    (
                        r.get("history_incarnation"),
                        r.get("sanitized_envelope_msgpack"),
                    )
                })
                .collect()
        }
        (BackendConn::Postgres(conn), Some(inc)) => {
            let found = sqlx::query(
                "SELECT history_incarnation, sanitized_envelope_msgpack FROM command_receipts
                 WHERE space_id = $1 AND history_incarnation = $2 AND actor_id = $3 AND idempotency_key = $4",
            )
            .bind(space_id.as_str())
            .bind(inc)
            .bind(actor_id)
            .bind(idempotency_key)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_load_legacy_rcpt", err.to_string()))?;
            found
                .into_iter()
                .map(|r| {
                    (
                        r.get("history_incarnation"),
                        r.get("sanitized_envelope_msgpack"),
                    )
                })
                .collect()
        }
        (BackendConn::Postgres(conn), None) => {
            let found = sqlx::query(
                "SELECT history_incarnation, sanitized_envelope_msgpack FROM command_receipts
                 WHERE space_id = $1 AND actor_id = $2 AND idempotency_key = $3",
            )
            .bind(space_id.as_str())
            .bind(actor_id)
            .bind(idempotency_key)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_load_legacy_rcpt", err.to_string()))?;
            found
                .into_iter()
                .map(|r| {
                    (
                        r.get("history_incarnation"),
                        r.get("sanitized_envelope_msgpack"),
                    )
                })
                .collect()
        }
    };
    for (inc_bytes, raw_blob) in rows {
        let Ok(mut stored) = rmp_serde::from_slice::<StoredCommittedMintAndPurgeV1>(&raw_blob)
        else {
            continue;
        };
        if &stored.new_note.note != purged_note || stored.new_note.revision == zero_rev {
            continue;
        }
        stored.new_note.revision = zero_rev.clone();
        let scrubbed = CanonicalStore::encode_command_outcome(&stored)?;
        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(
                    "UPDATE command_receipts SET sanitized_envelope_msgpack = ?
                     WHERE space_id = ? AND history_incarnation = ? AND actor_id = ? AND idempotency_key = ?",
                )
                .bind(scrubbed.as_slice())
                .bind(space_id.as_str())
                .bind(inc_bytes.as_slice())
                .bind(actor_id)
                .bind(idempotency_key)
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_scrub_legacy_rcpt", err.to_string())
                })?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "UPDATE command_receipts SET sanitized_envelope_msgpack = $1
                     WHERE space_id = $2 AND history_incarnation = $3 AND actor_id = $4 AND idempotency_key = $5",
                )
                .bind(scrubbed.as_slice())
                .bind(space_id.as_str())
                .bind(inc_bytes.as_slice())
                .bind(actor_id)
                .bind(idempotency_key)
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_scrub_legacy_rcpt", err.to_string()))?;
            }
        }
    }
    Ok(())
}

async fn distinct_rank_incarnations_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
) -> Result<Vec<Vec<u8>>, PortError> {
    const SQL: &str = "WITH RECURSIVE histories(h) AS (
            SELECT (SELECT history_incarnation FROM revisions
                    WHERE space_id=$1 AND entity_type='rank'
                    ORDER BY history_incarnation LIMIT 1)
            UNION ALL
            SELECT (SELECT r.history_incarnation FROM revisions r
                    WHERE r.space_id=$1 AND r.entity_type='rank' AND r.history_incarnation > histories.h
                    ORDER BY r.history_incarnation LIMIT 1)
            FROM histories WHERE h IS NOT NULL
        )
        SELECT h FROM histories WHERE h IS NOT NULL";
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(SQL)
            .bind(space_id.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_rank_incarnations", err.to_string())),
        BackendConn::Postgres(conn) => sqlx::query_scalar(SQL)
            .bind(space_id.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_rank_incarnations", err.to_string())),
    }
}

async fn distinct_receipt_incarnations_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
) -> Result<Vec<Vec<u8>>, PortError> {
    const SQL: &str = "WITH RECURSIVE histories(h) AS (
            SELECT (SELECT history_incarnation FROM command_receipts WHERE space_id=$1 ORDER BY history_incarnation LIMIT 1)
            UNION ALL
            SELECT (SELECT r.history_incarnation FROM command_receipts r
                    WHERE r.space_id=$1 AND r.history_incarnation > histories.h
                    ORDER BY r.history_incarnation LIMIT 1)
            FROM histories WHERE h IS NOT NULL
        )
        SELECT h FROM histories WHERE h IS NOT NULL";
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(SQL)
            .bind(space_id.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_receipt_incarnations", err.to_string())),
        BackendConn::Postgres(conn) => sqlx::query_scalar(SQL)
            .bind(space_id.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_receipt_incarnations", err.to_string())),
    }
}

async fn scrub_legacy_mint_and_purge_receipts_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    purged_note: &NoteId,
    erased_detail_ids: &[String],
) -> Result<(), PortError> {
    let pairs: Vec<(&str, &str)> = erased_detail_ids
        .iter()
        .filter_map(|detail| detail.strip_prefix("rcpt_pay:")?.split_once(':'))
        .collect();
    if pairs.is_empty() {
        return Ok(());
    }
    let incarnations = distinct_receipt_incarnations_tx(tx, &scope.space_id).await?;
    for (actor, key) in pairs {
        for inc in &incarnations {
            scrub_command_receipt_envelope_for_note_tx(
                tx,
                &scope.space_id,
                Some(inc.as_slice()),
                actor,
                key,
                purged_note,
            )
            .await?;
        }
    }
    Ok(())
}

async fn scrub_pending_purge_successor_receipts_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    purged_note: &NoteId,
) -> Result<(), PortError> {
    let keys: Vec<(Vec<u8>, String, String)> = match tx {
        BackendConn::Sqlite(conn) => {
            let rows = sqlx::query(
                "SELECT history_incarnation, actor_id, idempotency_key
                 FROM pending_purges WHERE space_id = ? AND new_note_id IS NOT NULL AND new_note_id = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(purged_note.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_load_successor_pending_purges", err.to_string())
            })?;
            rows.into_iter()
                .map(|r| {
                    (
                        r.get("history_incarnation"),
                        r.get("actor_id"),
                        r.get("idempotency_key"),
                    )
                })
                .collect()
        }
        BackendConn::Postgres(conn) => {
            let rows = sqlx::query(
                "SELECT history_incarnation, actor_id, idempotency_key
                 FROM pending_purges WHERE space_id = $1 AND new_note_id IS NOT NULL AND new_note_id COLLATE \"C\" = $2",
            )
            .bind(scope.space_id.as_str())
            .bind(purged_note.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("pg_load_successor_pending_purges", err.to_string())
            })?;
            rows.into_iter()
                .map(|r| {
                    (
                        r.get("history_incarnation"),
                        r.get("actor_id"),
                        r.get("idempotency_key"),
                    )
                })
                .collect()
        }
    };
    for (inc, actor, key) in keys {
        scrub_command_receipt_envelope_for_note_tx(
            tx,
            &scope.space_id,
            Some(&inc),
            &actor,
            &key,
            purged_note,
        )
        .await?;
    }
    Ok(())
}

async fn mark_pending_purge_cas_retired(
    store: &CanonicalStore,
    scope: &HistoryScope,
    epoch: LeaseEpoch,
    purge_id: &str,
) -> Result<(), PortError> {
    let scope_cl = scope.clone();
    let purge_cl = purge_id.to_owned();
    let now_ms = now_unix_ms()?;
    store
        .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
            Box::pin(async move {
                crate::blobs::lock_and_check_space_tx(tx, &scope_cl, epoch).await?;
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE pending_purges
                             SET phase = 'cas_retired', last_safe_error = NULL, updated_at_ms = ?
                             WHERE space_id = ? AND purge_id = ? AND phase = 'sql_erased'",
                        )
                        .bind(now_ms)
                        .bind(scope_cl.space_id.as_str())
                        .bind(&purge_cl)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_mark_cas_retired", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE pending_purges
                             SET phase = 'cas_retired', last_safe_error = NULL, updated_at_ms = $1
                             WHERE space_id = $2 AND purge_id = $3 AND phase = 'sql_erased'",
                        )
                        .bind(now_ms)
                        .bind(scope_cl.space_id.as_str())
                        .bind(&purge_cl)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_mark_cas_retired", err.to_string())
                        })?;
                    }
                }
                Ok(())
            })
        })
        .await
}

async fn mark_pending_purge_completed_tx(
    store: &CanonicalStore,
    scope: &HistoryScope,
    epoch: LeaseEpoch,
    purge_id: &str,
    actor_id: &str,
    idempotency_key: &str,
) -> Result<(), PortError> {
    let scope_cl = scope.clone();
    let purge_cl = purge_id.to_owned();
    let actor_cl = actor_id.to_owned();
    let key_cl = idempotency_key.to_owned();
    let now_ms = now_unix_ms()?;

    store
        .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
            Box::pin(async move {
                crate::blobs::lock_and_check_space_tx(tx, &scope_cl, epoch).await?;
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE pending_purges
                             SET phase = 'completed', last_safe_error = NULL,
                                 new_note_rev_id = NULL, sanitized_response_msgpack = X'',
                                 updated_at_ms = ?
                             WHERE space_id = ? AND purge_id = ?",
                        )
                        .bind(now_ms)
                        .bind(scope_cl.space_id.as_str())
                        .bind(&purge_cl)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_complete_pending_purge", err.to_string())
                        })?;

                        sqlx::query(
                            "UPDATE command_receipts
                             SET status = 'completed'
                             WHERE space_id = ? AND history_incarnation = ? AND actor_id = ? AND idempotency_key = ?",
                        )
                        .bind(scope_cl.space_id.as_str())
                        .bind(scope_cl.incarnation.as_bytes().as_slice())
                        .bind(&actor_cl)
                        .bind(&key_cl)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_complete_purge_receipt", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE pending_purges
                             SET phase = 'completed', last_safe_error = NULL,
                                 new_note_rev_id = NULL, sanitized_response_msgpack = ''::BYTEA,
                                 updated_at_ms = $1
                             WHERE space_id = $2 AND purge_id = $3",
                        )
                        .bind(now_ms)
                        .bind(scope_cl.space_id.as_str())
                        .bind(&purge_cl)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_complete_pending_purge", err.to_string())
                        })?;

                        sqlx::query(
                            "UPDATE command_receipts
                             SET status = 'completed'
                             WHERE space_id = $1 AND history_incarnation = $2 AND actor_id = $3 AND idempotency_key = $4",
                        )
                        .bind(scope_cl.space_id.as_str())
                        .bind(scope_cl.incarnation.as_bytes().as_slice())
                        .bind(&actor_cl)
                        .bind(&key_cl)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_complete_purge_receipt", err.to_string())
                        })?;
                    }
                }
                Ok(())
            })
        })
        .await
}

async fn record_pending_purge_safe_error(
    store: &CanonicalStore,
    scope: &HistoryScope,
    epoch: LeaseEpoch,
    purge_id: &str,
    safe_error_code: &str,
) -> Result<(), PortError> {
    let scope_cl = scope.clone();
    let purge_cl = purge_id.to_owned();
    let err_cl = safe_error_code.to_owned();
    let now_ms = now_unix_ms()?;

    store
        .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
            Box::pin(async move {
                crate::blobs::lock_and_check_space_tx(tx, &scope_cl, epoch).await?;
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE pending_purges
                             SET last_safe_error = ?, updated_at_ms = ?
                             WHERE space_id = ? AND purge_id = ?",
                        )
                        .bind(&err_cl)
                        .bind(now_ms)
                        .bind(scope_cl.space_id.as_str())
                        .bind(&purge_cl)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_record_purge_err", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE pending_purges
                             SET last_safe_error = $1, updated_at_ms = $2
                             WHERE space_id = $3 AND purge_id = $4",
                        )
                        .bind(&err_cl)
                        .bind(now_ms)
                        .bind(scope_cl.space_id.as_str())
                        .bind(&purge_cl)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_record_purge_err", err.to_string())
                        })?;
                    }
                }
                Ok(())
            })
        })
        .await
}

pub(crate) async fn has_incomplete_pending_purges_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
) -> Result<bool, PortError> {
    const PENDING: &str = concat!(
        "SELECT ",
        include_str!("purge/has_pending.sql"),
        " FROM (SELECT CAST($1 AS TEXT) AS space_id) s"
    );
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(PENDING)
            .bind(space_id.as_str())
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| {
                internal_not_committed("sqlite_check_incomplete_purges", err.to_string())
            }),
        BackendConn::Postgres(conn) => sqlx::query_scalar(PENDING)
            .bind(space_id.as_str())
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_check_incomplete_purges", err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, StatementStatus, named_params};

    use super::{SQLITE_RECOVERY_SPACES, SQLITE_RETIREMENT_PAGE};

    #[test]
    fn recovery_seeks_sparse_work_past_completed_history() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute_batch(
            "INSERT INTO spaces VALUES
                ('p',zeroblob(16),'root','p','p','shared','owner','active',1,1,0,'{}',0,0),
                ('s',zeroblob(16),'root','s','s','shared','owner','active',1,1,0,'{}',0,0);
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
             INSERT INTO pending_purges SELECT 'p','purge_'||i,zeroblob(16),'owner','key',
                zeroblob(32),'old',NULL,NULL,1,'completed','[]',X'',NULL,0,0 FROM n;
             INSERT INTO blob_retirements SELECT 's','ret_'||purge_id,zeroblob(16),
                1,'gc',NULL,'completed',0,1 FROM pending_purges;
             INSERT INTO pending_purges VALUES ('p','purge_z',zeroblob(16),'owner','key',
                zeroblob(32),'old',NULL,NULL,1,'sql_erased','[]',X'',NULL,0,0);
             INSERT INTO blob_retirements VALUES ('s','ret_z',zeroblob(16),1,'gc',NULL,'pending',0,NULL);",
        ).unwrap();
        for analyzed in [false, true] {
            if analyzed {
                db.execute_batch("ANALYZE").unwrap();
            }
            let mut spaces = db.prepare(SQLITE_RECOVERY_SPACES).unwrap();
            let found = spaces
                .query_map([""], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(found, ["p", "s"]);
            let steps = spaces.get_status(StatementStatus::VmStep);
            assert!(steps < 300, "{steps} steps for Spaces, analyzed={analyzed}");

            for epoch in [None, Some(1_i64)] {
                let mut page = db.prepare(SQLITE_RETIREMENT_PAGE).unwrap();
                let found = page
                    .query_map(
                        named_params! {
                            "$1": "s", "$2": [0_u8; 16].as_slice(), "$3": "",
                            "$4": epoch, "$5": epoch.is_some()
                        },
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap();
                assert_eq!(found, ["ret_z"]);
                assert_eq!(page.get_status(StatementStatus::Sort), 0);
                let steps = page.get_status(StatementStatus::VmStep);
                assert!(
                    steps < 300,
                    "{steps} steps for retirements, analyzed={analyzed}"
                );
            }
        }
    }
}
