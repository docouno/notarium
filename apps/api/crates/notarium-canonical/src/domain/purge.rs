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
    changes::{
        ChangedNoteSummaryV1, EffectBodyV1, StoredAwaitReasonV1, build_effect_payload_draft,
    },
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
    sql_exec::{BackendConn, on_backend},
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

type RawLookupPendingPurgeRow = (
    String,
    Vec<u8>,
    String,
    Option<String>,
    Option<String>,
    String,
    Vec<u8>,
    i64,
);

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
        let inner = std::sync::Arc::clone(&self.inner);
        let (through, has_purges) = self
            .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
                Box::pin(async move {
                    let space =
                        crate::blobs::lock_and_check_space_tx(&inner, tx, &current, epoch).await?;
                    let out_of_bounds: bool = match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query_scalar::<_, i64>(
                                "SELECT EXISTS (SELECT 1 FROM pending_purges
                                 WHERE space_id = ? AND phase <> 'completed'
                                   AND (history_incarnation <> ? OR canonical_seq > ?))",
                            )
                            .bind(current.space_id.as_str())
                            .bind(current.incarnation.as_bytes().as_slice())
                            .bind(space.last_seq.get() as i64)
                            .fetch_one(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed(
                                    "sqlite_check_pending_purge_bounds",
                                    err.to_string(),
                                )
                            })? != 0
                        }
                        BackendConn::Postgres(conn) => sqlx::query_scalar::<_, bool>(
                            "SELECT EXISTS (SELECT 1 FROM pending_purges
                             WHERE space_id = $1 AND phase <> 'completed'
                               AND (history_incarnation <> $2 OR canonical_seq > $3))",
                        )
                        .bind(current.space_id.as_str())
                        .bind(current.incarnation.as_bytes().as_slice())
                        .bind(space.last_seq.get() as i64)
                        .fetch_one(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_check_pending_purge_bounds", err)
                        })?,
                    };
                    if out_of_bounds {
                        return Err(crate::writer::replay::corrupt_replayed_target(
                            "incomplete pending purge outside current history scope or sequence head",
                        ));
                    }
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
                    "SELECT purge_id, actor_id, idempotency_key, command_hash, old_note_id,
                            new_note_id, new_note_rev_id, retirement_ids_json,
                            sanitized_response_msgpack, canonical_seq
                     FROM pending_purges WHERE space_id=$1 AND phase ",
                    $range,
                    " 'completed' AND history_incarnation=$2 AND canonical_seq<=$3
                     ORDER BY phase LIMIT 32"
                )
            };
        }
        type PurgeRow = (
            String,
            String,
            String,
            Vec<u8>,
            String,
            Option<String>,
            Option<String>,
            String,
            Vec<u8>,
            i64,
        );
        // Each half can seek past completed rows on both PostgreSQL and SQLite.
        for query in [page!(">"), page!("<")] {
            loop {
                self.inner.check_writer_epoch(&scope.space_id, epoch)?;
                let current = scope.clone();
                let execs: Vec<PendingPurgeExecution> = self
                    .with_read_tx(|tx| {
                        Box::pin(async move {
                            let id = current.space_id.as_str();
                            let incarnation = current.incarnation.as_bytes().as_slice();
                            let head = through.get() as i64;
                            let rows: Vec<PurgeRow> = match tx {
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
                            })?;
                            let mut verified = Vec::with_capacity(rows.len());
                            for (
                                purge_id,
                                actor_id,
                                idempotency_key,
                                cmd_hash,
                                old_note,
                                new_note,
                                new_note_rev_id,
                                retirements,
                                pending_response,
                                seq,
                            ) in rows
                            {
                                let canonical_seq = crate::codec::i64_to_space_seq(seq)?;
                                let old_note_id = NoteId::parse(&old_note).map_err(|_| {
                                    internal_not_committed(
                                        "corrupt_pending_purge_note",
                                        "invalid old_note_id",
                                    )
                                })?;
                                let new_note_id =
                                    new_note.as_deref().map(NoteId::parse).transpose().map_err(
                                        |_| {
                                            internal_not_committed(
                                                "corrupt_pending_purge_note",
                                                "invalid new_note_id",
                                            )
                                        },
                                    )?;
                                let retirement_ids: Vec<String> =
                                    serde_json::from_str(&retirements).map_err(|err| {
                                        internal_not_committed(
                                            "corrupt_purge_ret_ids",
                                            err.to_string(),
                                        )
                                    })?;
                                verify_purge_retirement_ids_tx(
                                    tx,
                                    &current.space_id,
                                    &purge_id,
                                    &retirement_ids,
                                )
                                .await?;
                                verify_recovery_pending_purge_receipt_tx(
                                    tx,
                                    &current,
                                    &actor_id,
                                    &idempotency_key,
                                    &cmd_hash,
                                    &old_note_id,
                                    new_note_id.as_ref(),
                                    new_note_rev_id.as_deref(),
                                    canonical_seq,
                                    &pending_response,
                                )
                                .await?;
                                verified.push(PendingPurgeExecution {
                                    purge_id,
                                    actor_id,
                                    idempotency_key,
                                    old_note_id,
                                    canonical_seq,
                                    scope: current.clone(),
                                    active_epoch: epoch,
                                    retirement_ids,
                                });
                            }
                            Ok(verified)
                        })
                    })
                    .await?;
                if execs.is_empty() {
                    break;
                }
                for exec in execs {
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
                // Lease takeover must still await the first attempt for private
                // uploads left by an earlier owner, even when queued for retry.
                if scheduled_gc && (gc_only || !id.starts_with("pub_")) {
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
    super::common::reject_schema_precondition(&request.preconditions)?;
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
                let (old_facts, old_ancestry) = old_head
                    .resource_facts_tx(tx, &live_space.space, &live_space.root_folder_id, false)
                    .await?;
                auth.authorize_direct_write(&old_facts, &old_facts)?;
                crate::catalog::abilities::check_ability_scope(
                    &old_facts,
                    &old_ancestry,
                    preconditions.ability_scope.as_ref(),
                )?;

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
                    originating_grant: None,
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

    match store
        .submit_purge_intent::<StoredCommittedNoteRevV1>(&ctx.budget, deadline.at, intent)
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
            if let Some((pending, pending_response, receipt_response, pending_taint)) = deadline
                .prepare(&ctx.budget, || {
                    load_pending_purge_for_idempotency(store, &space_rec.scope, &idemp, &ctx.budget)
                })
                .await?
            {
                let stored: StoredCommittedNoteRevV1 = match verify_and_decode_pending_purge_pair(
                    &pending_response,
                    &receipt_response,
                    &pending.scope,
                    pending.canonical_seq,
                    &idemp,
                ) {
                    Ok(val) => val,
                    Err(err) => {
                        pending_taint.discard();
                        return Err(err);
                    }
                };
                store.record_replayed_erasure(
                    &pending.scope,
                    pending.active_epoch,
                    pending.canonical_seq,
                    true,
                );
                finish_committed_purge(store, &pending, &ctx.budget, &deadline).await?;
                pending_taint.commit(ctx.auth());
                return Ok(stored.into_committed(true));
            }
            if let Some((receipt, completed_epoch)) = deadline
                .prepare(&ctx.budget, || {
                    load_completed_receipt_for_idempotency(
                        store,
                        &space_rec.scope,
                        &idemp,
                        &ctx.budget,
                    )
                })
                .await?
            {
                let stored: StoredCommittedNoteRevV1 =
                    match decode_and_verify_replayed_purge_receipt(
                        &receipt.response_blob,
                        &space_rec.scope,
                        receipt.canonical_seq,
                        &idemp,
                    ) {
                        Ok(val) => val,
                        Err(err) => {
                            receipt.pending_taint.discard();
                            return Err(err);
                        }
                    };
                let committed = stored.into_committed(true);
                store.record_replayed_erasure(
                    &space_rec.scope,
                    completed_epoch,
                    receipt.canonical_seq,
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
    let (old_facts, _) = old_head
        .resource_facts_tx(tx, &space.space, &space.root_folder_id, true)
        .await?;
    let (new_facts, new_anc) = build_resource_facts_tx(
        tx,
        &space.space,
        &old_head.parent_folder_id,
        DocClass::EncryptedNote,
        None,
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

struct PreparedMintPlan {
    old_head: crate::domain::common::NoteHeadRow,
    new_anc: crate::domain::common::FolderAncestryFacts,
    succ_slug: String,
    succ_slug_fold: String,
}

async fn prepare_mint_and_purge_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    room_fences: &super::RoomFenceTable,
    input: &MintAndPurge,
    preconditions: &notarium_core::ports::Preconditions,
) -> Result<PreparedMintPlan, PortError> {
    auth.authorize_space_write(&space.space)?;
    if is_note_purge_fenced_tx(tx, &space.scope.space_id, input.old_note.as_str()).await? {
        return Err(DomainError::ResourceNotFound.into());
    }
    let old_head = load_note_head_row_tx(tx, &space.scope.space_id, &input.old_note).await?;
    if old_head.lifecycle == Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }
    let new_anc = authorize_mint_placement_tx(tx, space, &old_head, auth).await?;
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
    check_collab_preconditions_tx(tx, &space.scope.space_id, &input.old_note, preconditions)
        .await?;
    if is_note_room_active_tx(tx, room_fences, &space.scope, &input.old_note).await? {
        return Err(unavailable_retryable(
            "mint_and_purge_blocked_by_active_room",
            "cannot mint-and-purge note while live collaborative room is active",
            Duration::from_millis(50),
        ));
    }
    let succ_slug = input
        .new_slug
        .clone()
        .unwrap_or_else(|| old_head.slug.clone());
    let succ_slug_fold = super::folder_cover::validate_new_slug(&succ_slug, false)?;
    if active_note_sibling_exists_tx(
        tx,
        &space.scope.space_id,
        &old_head.parent_folder_id,
        &succ_slug_fold,
        Some(&input.old_note),
    )
    .await?
    {
        let report_parent = (old_head.parent_folder_id != space.root_folder_id)
            .then_some(old_head.parent_folder_id.clone());
        return Err(DomainError::PathConflict {
            target: PathTarget {
                space_id: space.scope.space_id.clone(),
                parent: report_parent,
                component: succ_slug,
            },
        }
        .into());
    }
    ensure_no_active_backup_holds_for_purge_tx(tx, &space.scope.space_id).await?;
    super::common::check_new_note_id_available_tx(tx, &space.space, auth, &input.new_note).await?;
    Ok(PreparedMintPlan {
        old_head,
        new_anc,
        succ_slug,
        succ_slug_fold,
    })
}

pub(crate) async fn mint_and_purge_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<MintAndPurge>,
) -> Result<Committed<MintAndPurgeResult>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "mint_and_purge");
    validate_mutation_identity(&ctx, &request.identity)?;
    super::common::require_note_room_preconditions(&request.preconditions)?;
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
    let mut idemp = derive_command_identity_spec(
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
            crate::writer::replay::ReplayResource::WriteUnpurgedClass(
                request.input.new_note.clone(),
                DocClass::EncryptedNote,
            ),
        ]),
    );
    idemp.require_receipt_detail = true;

    store
        .inner
        .check_writer_epoch(&space_rec.scope.space_id, space_rec.active_epoch)?;
    let preflight = ctx.clone();
    let preflight_input = request.input.clone();
    let preflight_prec = request.preconditions.clone();
    let check_id = idemp.clone();
    let read_existing = || {
        let inner = std::sync::Arc::clone(&store.inner);
        store.with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &preflight.scope().space_id).await?;
                space.scope.check(preflight.scope())?;
                inner.check_writer_epoch(&space.scope.space_id, space.active_epoch)?;
                if let Some(receipt) =
                    crate::writer::lookup_command_receipt_tx(&inner, tx, &space.scope, &check_id)
                        .await?
                {
                    return Ok(Some((receipt, space.active_epoch)));
                }
                prepare_mint_and_purge_tx(
                    tx,
                    &space,
                    preflight.auth(),
                    &inner.room_fences,
                    &preflight_input,
                    &preflight_prec,
                )
                .await?;
                Ok(None)
            })
        })
    };
    let existing = deadline.prepare(&ctx.budget, read_existing).await?;
    if let Some((mut receipt, mut receipt_epoch)) = existing {
        if receipt.status != "completed" {
            let mut delivery_taint = receipt.pending_taint;
            let pending_res = deadline
                .prepare(&ctx.budget, || {
                    load_pending_purge_for_idempotency(store, &space_rec.scope, &idemp, &ctx.budget)
                })
                .await;
            let pending_opt = match pending_res {
                Ok(val) => val,
                Err(err) => {
                    delivery_taint.discard();
                    return Err(match err {
                        err @ (PortError::Domain(_) | PortError::Internal(_)) => err,
                        err => unknown_commit_outcome("lookup_pending_mint_purge", err.to_string()),
                    });
                }
            };
            if let Some((pending, pending_response, receipt_response, resume_taint)) = pending_opt {
                delivery_taint.merge(resume_taint);
                if pending.canonical_seq != receipt.canonical_seq
                    || pending.scope != space_rec.scope
                {
                    delivery_taint.discard();
                    return Err(crate::writer::replay::corrupt_replayed_target(
                        "pending purge sequence or scope does not match command receipt",
                    ));
                }
                let receipt_stored: StoredCommittedMintAndPurgeV1 =
                    match verify_and_decode_pending_purge_pair(
                        &pending_response,
                        &receipt_response,
                        &pending.scope,
                        pending.canonical_seq,
                        &idemp,
                    ) {
                        Ok(val) => val,
                        Err(err) => {
                            delivery_taint.discard();
                            return Err(err);
                        }
                    };
                store.record_replayed_erasure(
                    &pending.scope,
                    pending.active_epoch,
                    pending.canonical_seq,
                    true,
                );
                if let Err(err) =
                    finish_committed_purge(store, &pending, &ctx.budget, &deadline).await
                {
                    delivery_taint.discard();
                    return Err(err);
                }
                delivery_taint.commit(ctx.auth());
                return Ok(receipt_stored.into_committed(true));
            } else {
                let completed_res = deadline
                    .prepare(&ctx.budget, || {
                        load_completed_receipt_for_idempotency(
                            store,
                            &space_rec.scope,
                            &idemp,
                            &ctx.budget,
                        )
                    })
                    .await;
                let completed_opt = match completed_res {
                    Ok(val) => val,
                    Err(err) => {
                        delivery_taint.discard();
                        return Err(match err {
                            err @ (PortError::Domain(_) | PortError::Internal(_)) => err,
                            err => unknown_commit_outcome(
                                "lookup_completed_mint_purge",
                                err.to_string(),
                            ),
                        });
                    }
                };
                if let Some((completed, completed_epoch)) = completed_opt {
                    delivery_taint.discard();
                    receipt = completed;
                    receipt_epoch = completed_epoch;
                } else {
                    delivery_taint.discard();
                    return Err(unknown_commit_outcome(
                        "missing_pending_purge",
                        "unfinished receipt missing purge state",
                    ));
                }
            }
        }
        let stored: StoredCommittedMintAndPurgeV1 = match decode_and_verify_replayed_purge_receipt(
            &receipt.response_blob,
            &space_rec.scope,
            receipt.canonical_seq,
            &idemp,
        ) {
            Ok(val) => val,
            Err(err) => {
                receipt.pending_taint.discard();
                return Err(err);
            }
        };
        let committed = stored.into_committed(true);
        store.record_replayed_erasure(&space_rec.scope, receipt_epoch, receipt.canonical_seq, true);
        receipt.pending_taint.commit(ctx.auth());
        return Ok(committed);
    }
    let staged_ticket = deadline
        .prepare(&ctx.budget, || {
            store.stage_blob_for_batch(
                &space_rec.scope,
                space_rec.active_epoch,
                &prepared_blob,
                ctx.canonical_effect(),
            )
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
                let PreparedMintPlan {
                    old_head,
                    new_anc,
                    succ_slug,
                    succ_slug_fold,
                } = prepare_mint_and_purge_tx(
                    tx,
                    &live_space,
                    &auth,
                    &room_fences,
                    &input,
                    &preconditions,
                )
                .await?;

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
                    Some((&input.new_note, &new_note_rev)),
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
                        memory_slot: None,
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
                // Clearing a folder cover mutates folder metadata, so readers must
                // wait for the structural projection cut instead of applying a note overlay.
                let effect_body = if !cover_events.is_empty() {
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::Structural,
                    }
                } else {
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: input.new_note.clone(),
                            revision: new_note_rev.clone(),
                            rank_version: note_rank_version_digest(&new_note_rev, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: DocClass::EncryptedNote,
                            changed_fields: Default::default(),
                        }],
                    }
                };
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope.clone(),
                    range,
                    "mint_and_purge",
                    effect_body,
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

    match store
        .submit_purge_intent::<StoredCommittedMintAndPurgeV1>(&ctx.budget, deadline.at, intent)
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
            if let Some((pending, pending_response, receipt_response, pending_taint)) = deadline
                .prepare(&ctx.budget, || {
                    load_pending_purge_for_idempotency(store, &space_rec.scope, &idemp, &ctx.budget)
                })
                .await?
            {
                let stored: StoredCommittedMintAndPurgeV1 =
                    match verify_and_decode_pending_purge_pair(
                        &pending_response,
                        &receipt_response,
                        &pending.scope,
                        pending.canonical_seq,
                        &idemp,
                    ) {
                        Ok(val) => val,
                        Err(err) => {
                            pending_taint.discard();
                            return Err(err);
                        }
                    };
                store.record_replayed_erasure(
                    &pending.scope,
                    pending.active_epoch,
                    pending.canonical_seq,
                    true,
                );
                finish_committed_purge(store, &pending, &ctx.budget, &deadline).await?;
                pending_taint.commit(ctx.auth());
                return Ok(stored.into_committed(true));
            }
            if let Some((receipt, completed_epoch)) = deadline
                .prepare(&ctx.budget, || {
                    load_completed_receipt_for_idempotency(
                        store,
                        &space_rec.scope,
                        &idemp,
                        &ctx.budget,
                    )
                })
                .await?
            {
                let stored: StoredCommittedMintAndPurgeV1 =
                    match decode_and_verify_replayed_purge_receipt(
                        &receipt.response_blob,
                        &space_rec.scope,
                        receipt.canonical_seq,
                        &idemp,
                    ) {
                        Ok(val) => val,
                        Err(err) => {
                            receipt.pending_taint.discard();
                            return Err(err);
                        }
                    };
                let committed = stored.into_committed(true);
                store.record_replayed_erasure(
                    &space_rec.scope,
                    completed_epoch,
                    receipt.canonical_seq,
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

fn decode_and_verify_replayed_purge_receipt<T: crate::writer::replay::VerifyReplayedOutcome>(
    response_blob: &[u8],
    scope: &HistoryScope,
    canonical_seq: SpaceSeq,
    idemp: &crate::writer::CommandIdentitySpec,
) -> Result<T, PortError> {
    let stored: T = crate::codec::decode_msgpack_bounded(
        response_blob,
        crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
    )
    .map_err(|err| internal_not_committed("decode_replayed_receipt", err.to_string()))?;
    stored.verify_replayed(scope, canonical_seq, idemp)?;
    Ok(stored)
}

fn verify_and_decode_pending_purge_pair<
    T: crate::writer::replay::VerifyReplayedOutcome + PartialEq,
>(
    pending_response: &[u8],
    receipt_response: &[u8],
    scope: &HistoryScope,
    canonical_seq: SpaceSeq,
    idemp: &crate::writer::CommandIdentitySpec,
) -> Result<T, PortError> {
    let pending_stored: T =
        decode_and_verify_replayed_purge_receipt(pending_response, scope, canonical_seq, idemp)?;
    let receipt_stored: T =
        decode_and_verify_replayed_purge_receipt(receipt_response, scope, canonical_seq, idemp)?;
    if pending_stored != receipt_stored {
        return Err(crate::writer::replay::corrupt_replayed_target(
            "pending purge response does not match command receipt",
        ));
    }
    Ok(receipt_stored)
}

async fn verify_purge_retirement_ids_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    purge_id: &str,
    listed_ids: &[String],
) -> Result<(), PortError> {
    let durable_ids: Vec<String> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT retirement_id FROM blob_retirements
             WHERE space_id = ? AND purge_id = ?",
        )
        .bind(space_id.as_str())
        .bind(purge_id)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_purge_retirements", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT retirement_id FROM blob_retirements
             WHERE space_id = $1 AND purge_id = $2",
        )
        .bind(space_id.as_str())
        .bind(purge_id)
        .fetch_all(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_purge_retirements", err))?,
    };
    let listed: std::collections::BTreeSet<&str> = listed_ids.iter().map(String::as_str).collect();
    if durable_ids.iter().any(|id| !listed.contains(id.as_str())) {
        return Err(internal_not_committed(
            "corrupt_pending_purge_ret",
            "pending purge retirement_ids_json is missing durable blob_retirements rows",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn verify_recovery_pending_purge_receipt_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    actor_id: &str,
    idempotency_key: &str,
    command_hash: &[u8],
    old_note_id: &NoteId,
    new_note_id: Option<&NoteId>,
    new_note_rev_id: Option<&str>,
    canonical_seq: SpaceSeq,
    pending_response: &[u8],
) -> Result<(), PortError> {
    notarium_core::ids::CommandKey::parse_v1(idempotency_key).map_err(|_| {
        crate::writer::replay::corrupt_replayed_target(
            "pending purge command key must be a v1 CommandKey",
        )
    })?;
    type RecoveryReceiptRow = (i64, Vec<u8>, String, i64, Vec<u8>, Option<String>);
    let row: Option<RecoveryReceiptRow> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT canonical_seq, command_hash, status, envelope_version, sanitized_envelope_msgpack, response_payload_id
             FROM command_receipts
             WHERE space_id = ? AND history_incarnation = ? AND actor_id = ? AND idempotency_key = ?",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(actor_id)
        .bind(idempotency_key)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_recovery_purge_receipt", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT canonical_seq, command_hash, status, envelope_version::bigint, sanitized_envelope_msgpack, response_payload_id
             FROM command_receipts
             WHERE space_id = $1 AND history_incarnation = $2 AND actor_id = $3 AND idempotency_key = $4",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(actor_id)
        .bind(idempotency_key)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_recovery_purge_receipt", err))?,
    };
    let Some((
        receipt_seq_raw,
        receipt_hash,
        status,
        envelope_version,
        receipt_sanitized,
        response_payload_id,
    )) = row
    else {
        return Err(crate::writer::replay::corrupt_replayed_target(
            "pending purge missing matching command receipt",
        ));
    };
    if envelope_version != 1 {
        return Err(internal_not_committed(
            "unsupported_receipt_envelope",
            format!("unsupported command_receipts.envelope_version {envelope_version}"),
        ));
    }
    let receipt_seq = crate::codec::i64_to_space_seq(receipt_seq_raw)?;
    if receipt_seq != canonical_seq || receipt_hash.as_slice() != command_hash {
        return Err(crate::writer::replay::corrupt_replayed_target(
            "pending purge sequence or hash does not match command receipt",
        ));
    }
    if status == "completed" {
        return Err(crate::writer::replay::corrupt_replayed_target(
            "incomplete pending purge references already completed command receipt",
        ));
    }
    if let Some(expected_new_note) = new_note_id {
        let sanitized: StoredCommittedMintAndPurgeV1 = crate::codec::decode_msgpack_bounded(
            &receipt_sanitized,
            crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
        )
        .map_err(|err| internal_not_committed("decode_recovery_purge_receipt", err.to_string()))?;
        crate::writer::replay::verify_receipt_token(&sanitized.receipt, scope, canonical_seq)?;
        if sanitized.old_note != *old_note_id
            || sanitized.new_note.note != *expected_new_note
            || sanitized.new_note.revision != RevisionId::from_bytes([0u8; 16])
        {
            return Err(crate::writer::replay::corrupt_replayed_target(
                "recovery sanitized mint-and-purge receipt mismatch",
            ));
        }
        let detail_row: Option<(String, i64, i32, Option<Vec<u8>>)> = match response_payload_id
            .as_deref()
        {
            Some(payload_id) => match tx {
                BackendConn::Sqlite(conn) => sqlx::query_as(
                    "SELECT codec, created_seq, CAST(erased_by_purge AS INTEGER), effect_msgpack
                     FROM change_payloads
                     WHERE space_id = ? AND payload_id = ?",
                )
                .bind(scope.space_id.as_str())
                .bind(payload_id)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_recovery_purge_detail", err.to_string())
                })?,
                BackendConn::Postgres(conn) => sqlx::query_as(
                    "SELECT codec, created_seq, CAST(erased_by_purge AS INTEGER), effect_msgpack
                     FROM change_payloads
                     WHERE space_id = $1 AND payload_id = $2",
                )
                .bind(scope.space_id.as_str())
                .bind(payload_id)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_recovery_purge_detail", err))?,
            },
            None => None,
        };
        match (response_payload_id.as_deref(), detail_row) {
            (Some(_), Some((codec, created_seq_raw, 0, Some(detail_bytes)))) => {
                if codec != "receipt_detail_v1"
                    || crate::codec::i64_to_space_seq(created_seq_raw)? != canonical_seq
                    || pending_response != detail_bytes.as_slice()
                {
                    return Err(crate::writer::replay::corrupt_replayed_target(
                        "pending mint-and-purge response does not match receipt detail",
                    ));
                }
                let stored: StoredCommittedMintAndPurgeV1 = crate::codec::decode_msgpack_bounded(
                    pending_response,
                    crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
                )
                .map_err(|err| {
                    internal_not_committed("decode_recovery_purge_receipt", err.to_string())
                })?;
                crate::writer::replay::verify_receipt_token(&stored.receipt, scope, canonical_seq)?;
                if stored.old_note != *old_note_id
                    || stored.new_note.note != *expected_new_note
                    || new_note_rev_id != Some(stored.new_note.revision.as_str())
                {
                    return Err(crate::writer::replay::corrupt_replayed_target(
                        "recovery pending mint-and-purge detail mismatch",
                    ));
                }
            }
            (Some(_), Some((codec, created_seq_raw, 1, None))) => {
                if codec != "receipt_detail_v1"
                    || crate::codec::i64_to_space_seq(created_seq_raw)? != canonical_seq
                    || !pending_response.is_empty()
                    || new_note_rev_id.is_some()
                    || !is_note_purge_fenced_tx(tx, &scope.space_id, expected_new_note.as_str())
                        .await?
                {
                    return Err(crate::writer::replay::corrupt_replayed_target(
                        "recovery scrubbed mint-and-purge detail inconsistent with purge fence",
                    ));
                }
            }
            (None, None) => {
                if !pending_response.is_empty()
                    || new_note_rev_id.is_some()
                    || !is_note_purge_fenced_tx(tx, &scope.space_id, expected_new_note.as_str())
                        .await?
                {
                    return Err(crate::writer::replay::corrupt_replayed_target(
                        "recovery pending mint-and-purge missing receipt detail for live successor",
                    ));
                }
            }
            _ => {
                return Err(crate::writer::replay::corrupt_replayed_target(
                    "recovery pending mint-and-purge receipt detail row is corrupt or missing",
                ));
            }
        }
    } else {
        if new_note_rev_id.is_some()
            || response_payload_id.is_some()
            || pending_response != receipt_sanitized.as_slice()
        {
            return Err(crate::writer::replay::corrupt_replayed_target(
                "pending purge response does not match command receipt",
            ));
        }
        let stored: StoredCommittedNoteRevV1 = crate::codec::decode_msgpack_bounded(
            pending_response,
            crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
        )
        .map_err(|err| internal_not_committed("decode_recovery_purge_receipt", err.to_string()))?;
        crate::writer::replay::verify_receipt_token(&stored.receipt, scope, canonical_seq)?;
        if stored.value.note != *old_note_id {
            return Err(crate::writer::replay::corrupt_replayed_target(
                "recovery pending purge response note mismatch",
            ));
        }
    }
    Ok(())
}

async fn finish_committed_purge(
    store: &CanonicalStore,
    pending: &PendingPurgeExecution,
    budget: &notarium_core::ports::CallBudget,
    deadline: &super::common::CommandDeadline,
) -> Result<(), PortError> {
    let outcome = deadline
        .wait(budget, || drive_pending_purge_steps_2_and_3(store, pending))
        .await
        .map_err(|err| unknown_commit_outcome("purge_completion_interrupted", err.to_string()))?;
    outcome.map_err(|err| {
        unknown_commit_outcome(
            "purge_completion_incomplete",
            format!("Step 1 SQL fence committed; follow-up incomplete: {err}"),
        )
    })
}

async fn drive_pending_purge_steps_2_and_3(
    store: &CanonicalStore,
    exec: &PendingPurgeExecution,
) -> Result<(), PortError> {
    store
        .inner
        .check_writer_epoch(&exec.scope.space_id, exec.active_epoch)?;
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
            if !matches!(
                err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidAuthority
            ) {
                let _ = record_pending_purge_safe_error(
                    store,
                    &exec.scope,
                    exec.active_epoch,
                    &exec.purge_id,
                    "cas_retirement_step_failed",
                )
                .await;
            }
            return Err(err);
        }
    }

    mark_pending_purge_cas_retired(store, &exec.scope, exec.active_epoch, &exec.purge_id).await?;

    // Step 3: Mark `pending_purges` and `command_receipts` completed!
    mark_pending_purge_completed_tx(
        store,
        &exec.scope,
        exec.active_epoch,
        &exec.purge_id,
        &exec.actor_id,
        &exec.idempotency_key,
    )
    .await?;

    Ok(())
}

pub(crate) async fn was_project_memory_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    note: &NoteId,
) -> Result<bool, PortError> {
    let flag: Option<i32> = on_backend!(tx, |conn| sqlx::query_scalar(
        "SELECT was_project_memory FROM revision_purge_fences WHERE space_id=$1 AND note_id=$2",
    )
    .bind(space.as_str())
    .bind(note.as_str())
    .fetch_optional(&mut **conn)
    .await)
    .map_err(|err| crate::codec::sql_not_committed("read_purge_memory_scope", err))?;
    match flag {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(DomainError::ResourceNotFound.into()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_sql_erasure_for_old_note_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    active_epoch: LeaseEpoch,
    old_head: &crate::domain::common::NoteHeadRow,
    successor: Option<(&NoteId, &RevisionId)>,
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
    let succ_str = successor.map(|(note, _)| note.as_str());

    crate::vault::handoff_purged_note_tx(tx, scope, &old_head.note_id, successor, purge_seq)
        .await?;

    // A replay still needs to distinguish project memory from account memory
    // at the root. The fence never retains the slot owner or category.
    let was_project_memory = old_head
        .memory_slot
        .as_ref()
        .is_some_and(|s| s.is_project());
    on_backend!(tx, |conn| sqlx::query(
        "INSERT INTO revision_purge_fences (
            space_id, history_incarnation, note_id, purge_seq,
            old_identity_state, successor_note_id, created_at_sec, created_at_nsec, was_project_memory
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(scope.space_id.as_str())
    .bind(scope.incarnation.as_bytes().as_slice())
    .bind(old_id_str)
    .bind(pseq_i64)
    .bind(old_lc_str)
    .bind(succ_str)
    .bind(sec)
    .bind(nsec)
    .bind(i32::from(was_project_memory))
    .execute(&mut **conn)
    .await
    .map(|_| ()))
    .map_err(|err| crate::codec::sql_not_committed("insert_purge_fence", err))?;

    // 2. Clear overlays, rank revisions, note aliases, collab sessions/logs, and note revisions!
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
                             SET payload_msgpack = NULL, delegation_msgpack = NULL,
                                 result_msgpack = NULL,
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
                             SET payload_msgpack = NULL, delegation_msgpack = NULL,
                                 result_msgpack = NULL,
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
    on_backend!(tx, |conn| sqlx::query(
        "UPDATE note_heads
         SET slug = $1, slug_fold = $1, title = '', title_fold = '',
             head_rev_id = $2, content_blake3 = NULL,
             byte_size = 0, lifecycle_state = 'purged',
             memory_slot_kind = NULL, memory_slot_owner = NULL, memory_slot_category = NULL,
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
    .map(|_| ()))
    .map_err(|err| crate::codec::sql_not_committed("tombstone_note_head", err))?;

    // 5c. Scrub any prior MintAndPurge pending_purges rows where this purged note was
    //     recorded as the encrypted successor so neither its RevisionId nor un-scrubbed
    //     receipt detail survives hard purge or leaks into subsequent backups.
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
    budget: &notarium_core::ports::CallBudget,
) -> Result<
    Option<(
        PendingPurgeExecution,
        Vec<u8>,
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
    let inner = std::sync::Arc::clone(&store.inner);

    let loaded = store
        .with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let srec = idemp_cl
                    .authorize_pre_lookup_tx(tx, &scope_cl, false)
                    .await?;
                inner.check_writer_epoch(&srec.scope.space_id, srec.active_epoch)?;
                let raw: Option<RawLookupPendingPurgeRow> = match tx {
                    BackendConn::Sqlite(conn) => {
                        let row = sqlx::query(
                            "SELECT purge_id, command_hash, old_note_id, new_note_id, new_note_rev_id, retirement_ids_json, sanitized_response_msgpack, canonical_seq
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
                                r.get("new_note_id"),
                                r.get("new_note_rev_id"),
                                r.get("retirement_ids_json"),
                                r.get("sanitized_response_msgpack"),
                                r.get("canonical_seq"),
                            )
                        })
                    }
                    BackendConn::Postgres(conn) => {
                        let row = sqlx::query(
                            "SELECT purge_id, command_hash, old_note_id, new_note_id, new_note_rev_id, retirement_ids_json, sanitized_response_msgpack, canonical_seq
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
                                r.get("new_note_id"),
                                r.get("new_note_rev_id"),
                                r.get("retirement_ids_json"),
                                r.get("sanitized_response_msgpack"),
                                r.get("canonical_seq"),
                            )
                        })
                    }
                };

                let Some((
                    purge_id,
                    hash_bytes,
                    old_note_raw,
                    new_note_raw,
                    new_note_rev_id,
                    ret_json,
                    resp_msgpack,
                    seq,
                )) = raw
                else {
                    return Ok(None);
                };
                if idemp_cl.command_hash.as_bytes() != hash_bytes.as_slice() {
                    return Err(DomainError::IdempotencyKeyReused.into());
                }
                let pending_taint = idemp_cl.authorize_replay_match_tx(tx, &srec).await?;
                let old_note_id = match NoteId::parse(&old_note_raw) {
                    Ok(id) => id,
                    Err(_) => {
                        pending_taint.discard();
                        return Err(internal_not_committed(
                            "corrupt_pending_purge_note",
                            "invalid old_note_id",
                        ));
                    }
                };
                let new_note_id = match new_note_raw.as_deref().map(NoteId::parse).transpose() {
                    Ok(id) => id,
                    Err(_) => {
                        pending_taint.discard();
                        return Err(internal_not_committed(
                            "corrupt_pending_purge_note",
                            "invalid new_note_id",
                        ));
                    }
                };
                if !idemp_cl.matches_note_target(&old_note_id)
                    || new_note_id
                        .as_ref()
                        .is_some_and(|new_id| !idemp_cl.matches_mint_new_note(new_id))
                {
                    pending_taint.discard();
                    return Err(crate::writer::replay::corrupt_replayed_target(
                        "pending purge note target does not match command target",
                    ));
                }
                let retirement_ids: Vec<String> = match serde_json::from_str(&ret_json) {
                    Ok(ids) => ids,
                    Err(err) => {
                        pending_taint.discard();
                        return Err(internal_not_committed(
                            "corrupt_pending_purge_ret",
                            err.to_string(),
                        ));
                    }
                };
                if let Err(err) =
                    verify_purge_retirement_ids_tx(tx, &scope_cl.space_id, &purge_id, &retirement_ids)
                        .await
                {
                    pending_taint.discard();
                    return Err(err);
                }
                let canonical_seq = match crate::codec::i64_to_space_seq(seq) {
                    Ok(seq) => seq,
                    Err(err) => {
                        pending_taint.discard();
                        return Err(err.into());
                    }
                };
                if let Err(err) = verify_recovery_pending_purge_receipt_tx(
                    tx,
                    &scope_cl,
                    idemp_cl.actor.as_str(),
                    idemp_cl.command_key.as_str(),
                    &hash_bytes,
                    &old_note_id,
                    new_note_id.as_ref(),
                    new_note_rev_id.as_deref(),
                    canonical_seq,
                    &resp_msgpack,
                )
                .await
                {
                    pending_taint.discard();
                    return Err(err);
                }
                let receipt = match crate::writer::lookup_command_receipt_tx(
                    &inner,
                    tx,
                    &scope_cl,
                    &idemp_cl,
                )
                .await
                {
                    Ok(Some(receipt)) => receipt,
                    Ok(None) => {
                        pending_taint.discard();
                        return Err(crate::writer::replay::corrupt_replayed_target(
                            "pending purge missing matching command receipt",
                        ));
                    }
                    Err(err) => {
                        pending_taint.discard();
                        return Err(err);
                    }
                };
                if receipt.status == "completed" {
                    pending_taint.discard();
                    receipt.pending_taint.discard();
                    return Err(crate::writer::replay::corrupt_replayed_target(
                        "incomplete pending purge references already completed command receipt",
                    ));
                }
                if receipt.canonical_seq != canonical_seq {
                    pending_taint.discard();
                    receipt.pending_taint.discard();
                    return Err(crate::writer::replay::corrupt_replayed_target(
                        "pending purge sequence or scope does not match command receipt",
                    ));
                }
                let mut combined_taint = pending_taint;
                combined_taint.merge(receipt.pending_taint);

                Ok(Some((
                    PendingPurgeExecution {
                        purge_id,
                        scope: scope_cl,
                        active_epoch: srec.active_epoch,
                        actor_id: idemp_cl.actor.as_str().to_owned(),
                        idempotency_key: idemp_cl.command_key.as_str().to_owned(),
                        old_note_id,
                        canonical_seq,
                        retirement_ids,
                    },
                    resp_msgpack,
                    receipt.response_blob,
                    combined_taint,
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
    budget: &notarium_core::ports::CallBudget,
) -> Result<Option<(crate::writer::StoredReceiptRow, LeaseEpoch)>, PortError> {
    let scope_cl = scope.clone();
    let idemp_cl = idemp.clone();
    let inner = std::sync::Arc::clone(&store.inner);
    store
        .with_read_tx_budget(Some(budget), |tx| {
            Box::pin(async move {
                let srec = load_space_record(tx, &scope_cl.space_id).await?;
                srec.scope.check(&scope_cl)?;
                inner.check_writer_epoch(&srec.scope.space_id, srec.active_epoch)?;
                let Some(receipt) =
                    crate::writer::lookup_command_receipt_tx(&inner, tx, &scope_cl, &idemp_cl)
                        .await?
                else {
                    return Ok(None);
                };
                if receipt.status == "completed" {
                    Ok(Some((receipt, srec.active_epoch)))
                } else {
                    receipt.pending_taint.discard();
                    Ok(None)
                }
            })
        })
        .await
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

async fn require_retirements_completed_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    purge_id: &str,
) -> Result<(), PortError> {
    let has_incomplete_retirements: bool = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS (SELECT 1 FROM blob_retirements
                 WHERE space_id = ? AND purge_id = ? AND status <> 'completed')",
            )
            .bind(space_id.as_str())
            .bind(purge_id)
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| crate::codec::sql_not_committed("sqlite_check_purge_retirements", err))?
                != 0
        }
        BackendConn::Postgres(conn) => sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM blob_retirements
             WHERE space_id = $1 AND purge_id = $2 AND status <> 'completed')",
        )
        .bind(space_id.as_str())
        .bind(purge_id)
        .fetch_one(&mut **conn)
        .await
        .map_err(|err| crate::codec::sql_not_committed("pg_check_purge_retirements", err))?,
    };
    if has_incomplete_retirements {
        return Err(internal_not_committed(
            "incomplete_purge_retirements",
            "cannot complete pending purge while blob retirements remain pending",
        ));
    }
    Ok(())
}

async fn mark_pending_purge_cas_retired(
    store: &CanonicalStore,
    scope: &HistoryScope,
    epoch: LeaseEpoch,
    purge_id: &str,
) -> Result<(), PortError> {
    store.inner.check_writer_epoch(&scope.space_id, epoch)?;
    let scope_cl = scope.clone();
    let purge_cl = purge_id.to_owned();
    let inner = std::sync::Arc::clone(&store.inner);
    let now_ms = now_unix_ms()?;
    store
        .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
            Box::pin(async move {
                crate::blobs::lock_and_check_space_tx(&inner, tx, &scope_cl, epoch).await?;
                require_retirements_completed_tx(tx, &scope_cl.space_id, &purge_cl).await?;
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
                            crate::codec::sql_not_committed("sqlite_mark_cas_retired", err)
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
                            crate::codec::sql_not_committed("pg_mark_cas_retired", err)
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
    store.inner.check_writer_epoch(&scope.space_id, epoch)?;
    let scope_cl = scope.clone();
    let purge_cl = purge_id.to_owned();
    let actor_cl = actor_id.to_owned();
    let key_cl = idempotency_key.to_owned();
    let inner = std::sync::Arc::clone(&store.inner);
    let now_ms = now_unix_ms()?;

    store
        .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
            Box::pin(async move {
                crate::blobs::lock_and_check_space_tx(&inner, tx, &scope_cl, epoch).await?;
                require_retirements_completed_tx(tx, &scope_cl.space_id, &purge_cl).await?;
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
                            crate::codec::sql_not_committed("sqlite_complete_pending_purge", err)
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
                            crate::codec::sql_not_committed("sqlite_complete_purge_receipt", err)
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
                            crate::codec::sql_not_committed("pg_complete_pending_purge", err)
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
                            crate::codec::sql_not_committed("pg_complete_purge_receipt", err)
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
    store.inner.check_writer_epoch(&scope.space_id, epoch)?;
    let scope_cl = scope.clone();
    let purge_cl = purge_id.to_owned();
    let err_cl = safe_error_code.to_owned();
    let inner = std::sync::Arc::clone(&store.inner);
    let now_ms = now_unix_ms()?;

    store
        .with_write_tx_for_space(Some(scope.space_id.clone()), |tx| {
            Box::pin(async move {
                crate::blobs::lock_and_check_space_tx(&inner, tx, &scope_cl, epoch).await?;
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE pending_purges
                             SET last_safe_error = ?, updated_at_ms = ?
                             WHERE space_id = ? AND purge_id = ? AND phase <> 'completed'",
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
                             WHERE space_id = $3 AND purge_id = $4 AND phase <> 'completed'",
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
            .map_err(|err| crate::codec::sql_not_committed("sqlite_check_incomplete_purges", err)),
        BackendConn::Postgres(conn) => sqlx::query_scalar(PENDING)
            .bind(space_id.as_str())
            .fetch_one(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_check_incomplete_purges", err)),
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
