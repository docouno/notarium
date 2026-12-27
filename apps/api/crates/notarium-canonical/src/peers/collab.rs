use super::*;

/// Persistent collaborative room state stored in `collab_sessions`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CollabRoomState {
    Closed,
    Active,
    Fenced,
}

impl CollabRoomState {
    pub(super) fn from_db(raw: &str) -> Result<Self, PortError> {
        match raw {
            "closed" => Ok(Self::Closed),
            "active" => Ok(Self::Active),
            "fenced" => Ok(Self::Fenced),
            other => Err(internal_not_committed(
                "corrupt_collab_room_state",
                format!("unknown collab room_state '{other}'"),
            )),
        }
    }

    fn as_db(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Active => "active",
            Self::Fenced => "fenced",
        }
    }
}

/// Canonical `collab_sessions` row summary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollabSessionRecord {
    pub note: NoteId,
    pub lease_epoch: LeaseEpoch,
    pub lineage_epoch: LineageEpoch,
    pub carrier_rev_id: RevisionId,
    pub yrs_snapshot_blob: Option<Vec<u8>>,
    pub yrs_snapshot_digest: Option<ContentDigest>,
    /// Inclusive (lease, update sequence) already represented by the snapshot.
    pub snapshot_coverage: Option<(LeaseEpoch, u64)>,
    /// The canonical carrier still requires reconciliation with collaborative state.
    pub carrier_dirty: bool,
    pub room_state: CollabRoomState,
    pub owner_id: Option<String>,
    pub updated_seq: SpaceSeq,
}

/// Single ordered entry in `collab_update_log`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollabUpdateEntry {
    pub lease_epoch: LeaseEpoch,
    pub update_seq: u64,
    pub update_bytes: Vec<u8>,
    pub created_at_ms: i64,
}

/// Full persisted snapshot of a note's collaborative session and uncompacted update log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollabSessionSnapshot {
    pub session: CollabSessionRecord,
    pub updates: Vec<CollabUpdateEntry>,
}

/// Input specification for opening or recovering a live collaborative session.
#[derive(Clone, Debug)]
pub struct OpenCollabSession {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_carrier_rev: RevisionId,
    pub expected_lease: Option<LeaseEpoch>,
    pub expected_lineage: Option<LineageEpoch>,
    pub initial_yrs_snapshot: Option<Vec<u8>>,
    pub allow_fenced_recovery: bool,
}

/// Input specification for appending an incremental Yrs update under an active room lease (test-only seam).
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Debug)]
pub struct AppendCollabUpdate {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
    pub update_seq: u64,
    pub update_bytes: Vec<u8>,
}

/// A peer's newly accepted edit. The authorization context is used in the writer
/// transaction and is never persisted with the WAL row.
#[derive(Clone, Debug)]
pub struct RoomWalEntry {
    pub update_seq: u64,
    pub update_bytes: Vec<u8>,
    pub auth: EngineAuthContext,
}

/// Ordered updates from one room. An exact retry resolves ambiguous commits.
#[derive(Clone, Debug)]
pub struct AppendCollabUpdates {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
    pub updates: Vec<RoomWalEntry>,
}

/// Revocable writer credentials and service-only recovery of a durable room
/// have separate authority. Recovery is limited to settling accepted edits.
#[derive(Clone, Debug)]
pub enum CollabSettlementActor {
    Writer(Box<EngineAuthContext>),
    Recovery { authority: ServiceAuthority },
}

impl CollabSettlementActor {
    pub fn writer(auth: EngineAuthContext) -> Self {
        Self::Writer(Box::new(auth))
    }
}

/// Optional canonical carrier settlement written during collaborative checkpoint or room close.
#[derive(Clone, Debug)]
pub struct CollabCarrierSettlement {
    pub actor: CollabSettlementActor,
    pub carrier: String,
}

/// Input specification for checkpointing an active collaborative session.
#[derive(Clone, Debug)]
pub struct CheckpointCollabSession {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
    pub yrs_snapshot: Vec<u8>,
    pub compacted_through_update_seq: Option<u64>,
    pub carrier_settlement: Option<CollabCarrierSettlement>,
    pub unchanged_carrier_digest: Option<ContentDigest>,
}

/// Input specification for closing an active or fenced collaborative session cleanly.
#[derive(Clone, Debug)]
pub struct CloseCollabSession {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: Option<String>,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
    pub final_yrs_snapshot: Option<Vec<u8>>,
    /// Inclusive prefix covered by the supplied final snapshot in this room lease.
    pub compacted_through_update_seq: Option<u64>,
    pub carrier_settlement: Option<CollabCarrierSettlement>,
    pub unchanged_carrier_digest: Option<ContentDigest>,
}

/// Detaches an active owner without changing the durable snapshot or WAL.
#[derive(Clone, Debug)]
pub struct FenceCollabSession {
    pub scope: HistoryScope,
    pub note: NoteId,
    pub owner_id: String,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
}

/// Fence active rooms when a Space writer changes. Snapshots and uncompacted
/// updates remain available to the new owner for explicit recovery.
pub(crate) async fn fence_rooms_on_takeover_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
) -> Result<(), PortError> {
    match tx {
        BackendConn::Postgres(conn) => sqlx::query(FENCE_ROOMS_ON_TAKEOVER_SQL)
            .bind(scope.space_id.as_str())
            .execute(&mut **conn)
            .await
            .map(|_| ()),
        BackendConn::Sqlite(conn) => sqlx::query(FENCE_ROOMS_ON_TAKEOVER_SQL)
            .bind(scope.space_id.as_str())
            .execute(&mut **conn)
            .await
            .map(|_| ()),
    }
    .map_err(|err| internal_not_committed("fence_takeover_rooms", err.to_string()))
}

/// Startup fenced recovery: on single-writer SQLite, transitions any leftover `'active'`
/// `collab_sessions` from an uncleanly terminated process to `'fenced'` (`lease_epoch += 1`),
/// then seeds `RoomFenceTable` from persisted `collab_sessions` before direct serving begins.
pub(crate) async fn reconcile_collab_fences_on_startup(
    store: &CanonicalStore,
) -> Result<(), PortError> {
    if matches!(
        store.inner.config.sql,
        crate::config::SqlBackendConfig::Sqlite { .. }
    ) {
        store
            .with_write_tx(|tx| {
                Box::pin(async move {
                    if let BackendConn::Sqlite(conn) = tx {
                        sqlx::query(RECONCILE_SQLITE_ACTIVE_COLLAB_SQL)
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed(
                                    "sqlite_fence_active_collab",
                                    err.to_string(),
                                )
                            })?;
                    }
                    Ok(())
                })
            })
            .await?;
    }

    let persisted_rows: Vec<(String, Vec<u8>, String, i64, String)> = store
        .with_read_tx(|tx| {
            Box::pin(async move {
                match tx {
                    BackendConn::Sqlite(conn) => {
                        let rows = sqlx::query(
                            "SELECT c.space_id, s.history_incarnation, c.note_id, c.lease_epoch, c.room_state
                             FROM collab_sessions c
                             JOIN spaces s ON s.space_id = c.space_id
                             WHERE c.room_state <> 'closed'",
                        )
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_scan_collab_startup", err.to_string())
                        })?;
                        Ok(rows
                            .into_iter()
                            .map(|r| {
                                (
                                    r.get("space_id"),
                                    r.get("history_incarnation"),
                                    r.get("note_id"),
                                    r.get("lease_epoch"),
                                    r.get("room_state"),
                                )
                            })
                            .collect())
                    }
                    BackendConn::Postgres(conn) => {
                        let rows = sqlx::query(
                            "SELECT c.space_id, s.history_incarnation, c.note_id, c.lease_epoch, c.room_state
                             FROM collab_sessions c
                             JOIN spaces s ON s.space_id = c.space_id
                             WHERE c.room_state <> 'closed'",
                        )
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            crate::runtime::pg_read_error("pg_scan_collab_startup", err)
                        })?;
                        Ok(rows
                            .into_iter()
                            .map(|r| {
                                (
                                    r.get("space_id"),
                                    r.get("history_incarnation"),
                                    r.get("note_id"),
                                    r.get("lease_epoch"),
                                    r.get("room_state"),
                                )
                            })
                            .collect())
                    }
                }
            })
        })
        .await?;

    for (space_raw, inc_bytes, note_raw, lease_raw, state_raw) in persisted_rows {
        let space_id = SpaceId::parse(&space_raw)
            .map_err(|_| internal_not_committed("corrupt_collab_space", "invalid SpaceId"))?;
        let inc_arr: [u8; 16] = inc_bytes.try_into().map_err(|_| {
            internal_not_committed("corrupt_collab_inc", "history_incarnation != 16B")
        })?;
        let note_id = NoteId::parse(&note_raw)
            .map_err(|_| internal_not_committed("corrupt_collab_note", "invalid NoteId"))?;
        let epoch = LeaseEpoch::new(u64::try_from(lease_raw).map_err(|_| {
            internal_not_committed("corrupt_collab_lease", "negative lease_epoch")
        })?)?;
        let scope = HistoryScope {
            space_id,
            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes(inc_arr),
        };
        let state = CollabRoomState::from_db(&state_raw)?;
        store
            .inner
            .room_fences
            .seed_persisted_room(&scope, &note_id, epoch, state == CollabRoomState::Active)
            .await?;
        store.inner.room_fences.set_room_fenced(
            &scope.space_id,
            &note_id,
            state == CollabRoomState::Fenced,
        );
    }

    Ok(())
}

async fn load_collab_session_opt_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
) -> Result<Option<CollabSessionRecord>, PortError> {
    load_collab_session_opt_tx_inner(tx, space_id, note_id, true).await
}

async fn load_collab_session_meta_opt_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
) -> Result<Option<CollabSessionRecord>, PortError> {
    load_collab_session_opt_tx_inner(tx, space_id, note_id, false).await
}

async fn load_collab_session_opt_tx_inner(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
    include_blob: bool,
) -> Result<Option<CollabSessionRecord>, PortError> {
    #[allow(clippy::type_complexity)]
    let raw: Option<(
        i64,
        i64,
        String,
        Option<Vec<u8>>,
        Option<Vec<u8>>,
        String,
        Option<String>,
        i64,
        i64,
        i64,
        i64,
    )> = match tx {
        BackendConn::Sqlite(conn) => {
            let query = if include_blob {
                "SELECT lease_epoch, lineage_epoch, carrier_rev_id, yrs_snapshot_blob,
                        yrs_snapshot_blake3, room_state, owner_id, updated_seq,
                        COALESCE(snapshot_lease_epoch, 0) AS snapshot_lease_epoch,
                        COALESCE(snapshot_update_seq, 0) AS snapshot_update_seq,
                        COALESCE(carrier_dirty, 0) AS carrier_dirty
                 FROM collab_sessions LEFT JOIN collab_checkpoints USING (space_id, note_id)
                 WHERE space_id = ? AND note_id = ?"
            } else {
                "SELECT lease_epoch, lineage_epoch, carrier_rev_id,
                        CASE WHEN yrs_snapshot_blob IS NULL THEN NULL ELSE X'' END AS yrs_snapshot_blob,
                        yrs_snapshot_blake3, room_state, owner_id, updated_seq,
                        COALESCE(snapshot_lease_epoch, 0) AS snapshot_lease_epoch,
                        COALESCE(snapshot_update_seq, 0) AS snapshot_update_seq,
                        COALESCE(carrier_dirty, 0) AS carrier_dirty
                 FROM collab_sessions LEFT JOIN collab_checkpoints USING (space_id, note_id)
                 WHERE space_id = ? AND note_id = ?"
            };
            let r = sqlx::query(query)
                .bind(space_id.as_str())
                .bind(note_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_load_collab_sess", err.to_string())
                })?;
            r.map(|row| {
                (
                    row.get("lease_epoch"),
                    row.get("lineage_epoch"),
                    row.get("carrier_rev_id"),
                    row.get("yrs_snapshot_blob"),
                    row.get("yrs_snapshot_blake3"),
                    row.get("room_state"),
                    row.get("owner_id"),
                    row.get("updated_seq"),
                    row.get("snapshot_lease_epoch"),
                    row.get("snapshot_update_seq"),
                    row.get("carrier_dirty"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let query = if include_blob {
                "SELECT lease_epoch, lineage_epoch, carrier_rev_id, yrs_snapshot_blob,
                        yrs_snapshot_blake3, room_state, owner_id, updated_seq,
                        COALESCE(snapshot_lease_epoch, 0) AS snapshot_lease_epoch,
                        COALESCE(snapshot_update_seq, 0) AS snapshot_update_seq,
                        COALESCE(carrier_dirty, 0) AS carrier_dirty
                 FROM collab_sessions LEFT JOIN collab_checkpoints USING (space_id, note_id)
                 WHERE space_id = $1 AND note_id = $2"
            } else {
                "SELECT lease_epoch, lineage_epoch, carrier_rev_id,
                        CASE WHEN yrs_snapshot_blob IS NULL THEN NULL ELSE ''::bytea END AS yrs_snapshot_blob,
                        yrs_snapshot_blake3, room_state, owner_id, updated_seq,
                        COALESCE(snapshot_lease_epoch, 0) AS snapshot_lease_epoch,
                        COALESCE(snapshot_update_seq, 0) AS snapshot_update_seq,
                        COALESCE(carrier_dirty, 0) AS carrier_dirty
                 FROM collab_sessions LEFT JOIN collab_checkpoints USING (space_id, note_id)
                 WHERE space_id = $1 AND note_id = $2"
            };
            let r = sqlx::query(query)
                .bind(space_id.as_str())
                .bind(note_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_load_collab_sess", err))?;
            r.map(|row| {
                (
                    row.get("lease_epoch"),
                    row.get("lineage_epoch"),
                    row.get("carrier_rev_id"),
                    row.get("yrs_snapshot_blob"),
                    row.get("yrs_snapshot_blake3"),
                    row.get("room_state"),
                    row.get("owner_id"),
                    row.get("updated_seq"),
                    row.get("snapshot_lease_epoch"),
                    row.get("snapshot_update_seq"),
                    row.get("carrier_dirty"),
                )
            })
        }
    };

    let Some((
        le_raw,
        li_raw,
        crev_raw,
        yrs_blob,
        yrs_hash,
        rstate_raw,
        owner_opt,
        useq_raw,
        covered_lease,
        covered_seq,
        dirty,
    )) = raw
    else {
        return Ok(None);
    };
    let lease_epoch = LeaseEpoch::new(
        u64::try_from(le_raw)
            .map_err(|_| internal_not_committed("corrupt_collab_le", "negative lease_epoch"))?,
    )?;
    let lineage_epoch = LineageEpoch::new(
        u64::try_from(li_raw)
            .map_err(|_| internal_not_committed("corrupt_collab_li", "negative lineage_epoch"))?,
    )?;
    let carrier_rev_id = RevisionId::parse(&crev_raw)
        .map_err(|_| internal_not_committed("corrupt_collab_crev", "invalid carrier_rev_id"))?;
    let yrs_snapshot_digest = match yrs_hash {
        Some(b) => {
            let arr: [u8; 32] = b.try_into().map_err(|_| {
                internal_not_committed("corrupt_collab_digest", "yrs_snapshot_blake3 != 32B")
            })?;
            Some(ContentDigest::from_bytes(arr))
        }
        None => None,
    };
    let room_state = CollabRoomState::from_db(&rstate_raw)?;
    let updated_seq = i64_to_space_seq(useq_raw)?;

    let snapshot_coverage = if covered_lease == 0 {
        None
    } else {
        Some((LeaseEpoch::new(covered_lease as u64)?, covered_seq as u64))
    };

    Ok(Some(CollabSessionRecord {
        note: note_id.clone(),
        lease_epoch,
        lineage_epoch,
        carrier_rev_id,
        yrs_snapshot_blob: yrs_blob,
        yrs_snapshot_digest,
        snapshot_coverage,
        carrier_dirty: dirty != 0,
        room_state,
        owner_id: owner_opt,
        updated_seq,
    }))
}

pub(super) async fn read_collab_session_impl(
    store: &CanonicalStore,
    budget: Option<&CallBudget>,
    scope: &HistoryScope,
    note: &NoteId,
) -> Result<Option<CollabSessionSnapshot>, PortError> {
    let scope_cl = scope.clone();
    let nid = note.clone();

    store
        .with_read_tx_budget(budget, |tx| {
            Box::pin(async move {
                let srec = load_space_record(tx, &scope_cl.space_id).await?;
                srec.scope.check(&scope_cl)?;
                if is_note_purge_fenced_tx(tx, &scope_cl.space_id, nid.as_str()).await? {
                    return Ok(None);
                }
                load_collab_snapshot_tx(tx, &scope_cl, &nid).await
            })
        })
        .await
}

pub(super) async fn load_collab_snapshot_tx(
    tx: &mut BackendConn<'_>,
    scope_cl: &HistoryScope,
    nid: &NoteId,
) -> Result<Option<CollabSessionSnapshot>, PortError> {
    let Some(session) = load_collab_session_opt_tx(tx, &scope_cl.space_id, nid).await? else {
        return Ok(None);
    };
    let raw_updates: Vec<(i64, i64, Vec<u8>, i64)> = match tx {
        BackendConn::Sqlite(conn) => {
            let rows = sqlx::query(
                "SELECT lease_epoch, update_seq, update_bytes, created_at_ms
                             FROM collab_update_log
                             WHERE space_id = ? AND note_id = ?
                             ORDER BY lease_epoch ASC, update_seq ASC",
            )
            .bind(scope_cl.space_id.as_str())
            .bind(nid.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_collab_updates", err.to_string()))?;
            rows.into_iter()
                .map(|r| {
                    (
                        r.get("lease_epoch"),
                        r.get("update_seq"),
                        r.get("update_bytes"),
                        r.get("created_at_ms"),
                    )
                })
                .collect()
        }
        BackendConn::Postgres(conn) => {
            let rows = sqlx::query(
                "SELECT lease_epoch, update_seq, update_bytes, created_at_ms
                             FROM collab_update_log
                             WHERE space_id = $1 AND note_id = $2
                             ORDER BY lease_epoch ASC, update_seq ASC",
            )
            .bind(scope_cl.space_id.as_str())
            .bind(nid.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_collab_updates", err))?;
            rows.into_iter()
                .map(|r| {
                    (
                        r.get("lease_epoch"),
                        r.get("update_seq"),
                        r.get("update_bytes"),
                        r.get("created_at_ms"),
                    )
                })
                .collect()
        }
    };

    let mut updates = Vec::with_capacity(raw_updates.len());
    for (le, useq, bytes, ts_ms) in raw_updates {
        let lease_epoch =
            LeaseEpoch::new(u64::try_from(le).map_err(|_| {
                internal_not_committed("corrupt_upd_lease", "negative lease_epoch")
            })?)?;
        let update_seq = u64::try_from(useq)
            .map_err(|_| internal_not_committed("corrupt_upd_seq", "negative update_seq"))?;
        updates.push(CollabUpdateEntry {
            lease_epoch,
            update_seq,
            update_bytes: bytes,
            created_at_ms: ts_ms,
        });
    }

    Ok(Some(CollabSessionSnapshot { session, updates }))
}

/// Serialize auxiliary writes with the batch writer and with other database clients.
pub(super) async fn lock_peer_space(
    tx: &mut BackendConn<'_>,
    inner: &CanonicalInner,
    scope: &HistoryScope,
) -> Result<SpaceRecord, PortError> {
    let space = load_space_record_for_update_opt(tx, &scope.space_id)
        .await?
        .ok_or(DomainError::ResourceNotFound)?;
    space.scope.check(scope)?;
    inner.check_writer_epoch(&scope.space_id, space.active_epoch)?;
    Ok(space)
}

pub(super) async fn open_collab_session_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    spec: OpenCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "open_collab_session");
    if spec.owner_id.trim().is_empty() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }

    let inner = std::sync::Arc::clone(&store.inner);
    let room_store = store.clone();
    let timing = Some((budget, deadline));
    let space = spec.scope.space_id.clone();
    #[cfg(feature = "test-support")]
    let faults = store.writer_faults()?;
    store
        .with_standalone_command(space, timing, move |transition| {
            #[cfg(feature = "test-support")]
            if faults.drop_room_open_response_once.swap(false, std::sync::atomic::Ordering::SeqCst) {
                // COMMIT succeeded. Dropping the unpublished transition keeps
                // its fence held until the durable outcome has been resolved.
                drop(transition);
                return Err(crate::codec::unknown_commit_non_idempotent(
                    "room_open_response_lost", "injected loss of a room open response",
                ));
            }
            RoomTransition::confirmed(transition)
        }, move |tx| {
            let spec_cl = spec;
            Box::pin(async move {
                let srec = lock_peer_space(tx, &inner, &spec_cl.scope).await?;
                let fence_guard = inner.room_fences.lock_for_write(&spec_cl.scope, &spec_cl.note)?;
                if srec.space.lifecycle != SpaceLifecycle::Active
                    || is_note_purge_fenced_tx(tx, &srec.scope.space_id, spec_cl.note.as_str()).await?
                {
                    return Err(DomainError::ResourceNotFound.into());
                }

                let head = load_note_head_row_tx(tx, &srec.scope.space_id, &spec_cl.note).await?;
                if head.lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let existing =
                    load_collab_session_opt_tx(tx, &srec.scope.space_id, &spec_cl.note).await?;
                let is_fenced_recovery = spec_cl.allow_fenced_recovery
                    && matches!(
                        existing,
                        Some(ref cur) if cur.room_state == CollabRoomState::Fenced
                    );
                crate::domain::common::load_folder_ancestry_tx(
                    tx,
                    &srec.scope.space_id,
                    &head.parent_folder_id,
                    !is_fenced_recovery,
                )
                .await?;
                if head.doc_class == DocClass::EncryptedNote {
                    return Err(DomainError::UnsafePlaintextOutsideAgeFence.into());
                }
                if head.doc_class != DocClass::UserDoc {
                    return Err(DomainError::validation(ValidationReason::ClassMismatch).into());
                }
                if head.head_rev_id != spec_cl.expected_carrier_rev {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                let (base_lease, lineage, preserved_snapshot, preserved_digest, coverage, dirty) = match existing {
                    None => {
                        if let Some(exp_le) = spec_cl.expected_lease
                            && exp_le != LeaseEpoch::ZERO
                        {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidAuthority).into()
                            );
                        }
                        if let Some(exp_li) = spec_cl.expected_lineage
                            && exp_li != LineageEpoch::ZERO
                        {
                            return Err(
                                DomainError::validation(ValidationReason::SourceMismatch).into()
                            );
                        }
                        (LeaseEpoch::ZERO, LineageEpoch::ZERO, None, None, None, false)
                    }
                    Some(cur) => {
                        match cur.room_state {
                            CollabRoomState::Active => {
                                return Err(DomainError::validation(
                                    ValidationReason::InvalidState,
                                )
                                .into());
                            }
                            CollabRoomState::Fenced if !spec_cl.allow_fenced_recovery => {
                                return Err(unavailable_retryable(
                                    "collab_session_fenced",
                                    "collab session is fenced awaiting explicit recovery",
                                    Duration::from_millis(50),
                                ));
                            }
                            CollabRoomState::Closed | CollabRoomState::Fenced => {}
                        }
                        if let Some(exp_le) = spec_cl.expected_lease
                            && exp_le != cur.lease_epoch
                        {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidAuthority).into()
                            );
                        }
                        if let Some(exp_li) = spec_cl.expected_lineage
                            && exp_li != cur.lineage_epoch
                        {
                            return Err(
                                DomainError::validation(ValidationReason::SourceMismatch).into()
                            );
                        }
                        (
                            cur.lease_epoch,
                            cur.lineage_epoch,
                            cur.yrs_snapshot_blob,
                            cur.yrs_snapshot_digest,
                            cur.snapshot_coverage,
                            cur.carrier_dirty,
                        )
                    }
                };

                let new_lease = base_lease.max(fence_guard.epoch()).checked_next()?;
                let installs_snapshot = spec_cl.initial_yrs_snapshot.is_some() && preserved_snapshot.is_none();
                if let (Some(current), Some(initial)) = (&preserved_snapshot, &spec_cl.initial_yrs_snapshot)
                    && current != initial
                {
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }
                let (yrs_blob, yrs_digest) = match spec_cl.initial_yrs_snapshot {
                    Some(bytes) => {
                        let d = ContentDigest::from_bytes(*blake3::hash(&bytes).as_bytes());
                        (Some(bytes), Some(d))
                    }
                    None => (preserved_snapshot, preserved_digest),
                };
                let updated_seq = if srec.last_seq == SpaceSeq::ZERO {
                    SpaceSeq::new(1)?
                } else {
                    srec.last_seq
                };
                let useq_i64 = updated_seq.get() as i64;
                let digest_slice = yrs_digest.as_ref().map(|d| d.as_bytes().as_slice());

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "INSERT INTO collab_sessions (
                                space_id, note_id, lease_epoch, lineage_epoch, carrier_rev_id,
                                yrs_snapshot_blob, yrs_snapshot_blake3, room_state, owner_id, updated_seq
                             ) VALUES (?, ?, ?, ?, ?, ?, ?, 'active', ?, ?)
                             ON CONFLICT (space_id, note_id) DO UPDATE SET
                                lease_epoch = excluded.lease_epoch,
                                lineage_epoch = excluded.lineage_epoch,
                                carrier_rev_id = excluded.carrier_rev_id,
                                yrs_snapshot_blob = excluded.yrs_snapshot_blob,
                                yrs_snapshot_blake3 = excluded.yrs_snapshot_blake3,
                                room_state = 'active',
                                owner_id = excluded.owner_id,
                                updated_seq = excluded.updated_seq",
                        )
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .bind(new_lease.get() as i64)
                        .bind(lineage.get() as i64)
                        .bind(head.head_rev_id.as_str())
                        .bind(yrs_blob.as_deref())
                        .bind(digest_slice)
                        .bind(&spec_cl.owner_id)
                        .bind(useq_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_open_collab", err.to_string()))?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "INSERT INTO collab_sessions (
                                space_id, note_id, lease_epoch, lineage_epoch, carrier_rev_id,
                                yrs_snapshot_blob, yrs_snapshot_blake3, room_state, owner_id, updated_seq
                             ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'active', $8, $9)
                             ON CONFLICT (space_id, note_id) DO UPDATE SET
                                lease_epoch = EXCLUDED.lease_epoch,
                                lineage_epoch = EXCLUDED.lineage_epoch,
                                carrier_rev_id = EXCLUDED.carrier_rev_id,
                                yrs_snapshot_blob = EXCLUDED.yrs_snapshot_blob,
                                yrs_snapshot_blake3 = EXCLUDED.yrs_snapshot_blake3,
                                room_state = 'active',
                                owner_id = EXCLUDED.owner_id,
                                updated_seq = EXCLUDED.updated_seq",
                        )
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .bind(new_lease.get() as i64)
                        .bind(lineage.get() as i64)
                        .bind(head.head_rev_id.as_str())
                        .bind(yrs_blob.as_deref())
                        .bind(digest_slice)
                        .bind(&spec_cl.owner_id)
                        .bind(useq_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_open_collab", err.to_string()))?;
                    }
                }

                if installs_snapshot {
                    write_collab_checkpoint_state_tx(tx, &spec_cl.scope.space_id, &spec_cl.note, coverage, true).await?;
                }
                let record = CollabSessionRecord {
                    note: spec_cl.note,
                    lease_epoch: new_lease,
                    lineage_epoch: lineage,
                    carrier_rev_id: head.head_rev_id,
                    yrs_snapshot_blob: yrs_blob,
                    yrs_snapshot_digest: yrs_digest,
                    snapshot_coverage: coverage,
                    carrier_dirty: dirty || installs_snapshot,
                    room_state: CollabRoomState::Active,
                    owner_id: Some(spec_cl.owner_id),
                    updated_seq,
                };
                RoomTransition::prepare(room_store, &spec_cl.scope, fence_guard, record)
            })
        })
        .await
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCollabSessionV1 {
    note: NoteId,
    lease_epoch: LeaseEpoch,
    lineage_epoch: LineageEpoch,
    carrier_rev_id: RevisionId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    yrs_snapshot_digest: Option<ContentDigest>,
    room_state: String,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    owner_id: Option<String>,
    updated_seq: SpaceSeq,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    snapshot_coverage: Option<(LeaseEpoch, u64)>,
    carrier_dirty: bool,
}

impl From<&CollabSessionRecord> for StoredCollabSessionV1 {
    fn from(r: &CollabSessionRecord) -> Self {
        Self {
            note: r.note.clone(),
            lease_epoch: r.lease_epoch,
            lineage_epoch: r.lineage_epoch,
            carrier_rev_id: r.carrier_rev_id.clone(),
            yrs_snapshot_digest: r.yrs_snapshot_digest,
            room_state: r.room_state.as_db().to_owned(),
            owner_id: r.owner_id.clone(),
            updated_seq: r.updated_seq,
            snapshot_coverage: r.snapshot_coverage,
            carrier_dirty: r.carrier_dirty,
        }
    }
}

impl StoredCollabSessionV1 {
    fn into_record(
        self,
        yrs_snapshot_blob: Option<Vec<u8>>,
    ) -> Result<CollabSessionRecord, PortError> {
        Ok(CollabSessionRecord {
            note: self.note,
            lease_epoch: self.lease_epoch,
            lineage_epoch: self.lineage_epoch,
            carrier_rev_id: self.carrier_rev_id,
            yrs_snapshot_blob,
            yrs_snapshot_digest: self.yrs_snapshot_digest,
            room_state: CollabRoomState::from_db(&self.room_state)?,
            owner_id: self.owner_id,
            updated_seq: self.updated_seq,
            snapshot_coverage: self.snapshot_coverage,
            carrier_dirty: self.carrier_dirty,
        })
    }
}

impl crate::writer::replay::VerifyReplayedOutcome for StoredCollabSessionV1 {
    fn verify_replayed(
        &self,
        _scope: &HistoryScope,
        _canonical_seq: SpaceSeq,
        _idemp: &crate::writer::CommandIdentitySpec,
    ) -> Result<(), PortError> {
        Err(internal_not_committed(
            "unexpected_replayed_receipt",
            "non-idempotent collab settlement cannot replay a stored receipt",
        ))
    }
}

async fn write_collab_checkpoint_state_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    note: &NoteId,
    coverage: Option<(LeaseEpoch, u64)>,
    dirty: bool,
) -> Result<(), PortError> {
    let (lease, seq) = coverage.unwrap_or((LeaseEpoch::ZERO, 0));
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query(
            "INSERT INTO collab_checkpoints (space_id, note_id, snapshot_lease_epoch, snapshot_update_seq, carrier_dirty)
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(space_id, note_id) DO UPDATE SET
             snapshot_lease_epoch = excluded.snapshot_lease_epoch, snapshot_update_seq = excluded.snapshot_update_seq,
             carrier_dirty = excluded.carrier_dirty",
        )
            .bind(space.as_str())
            .bind(note.as_str())
            .bind(lease.get() as i64)
            .bind(seq as i64)
            .bind(i64::from(dirty))
            .execute(&mut **conn)
            .await
            .map(|_| ()),
        BackendConn::Postgres(conn) => sqlx::query(
            "INSERT INTO collab_checkpoints (space_id, note_id, snapshot_lease_epoch, snapshot_update_seq, carrier_dirty)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT(space_id, note_id) DO UPDATE SET
             snapshot_lease_epoch = excluded.snapshot_lease_epoch, snapshot_update_seq = excluded.snapshot_update_seq,
             carrier_dirty = excluded.carrier_dirty",
        )
            .bind(space.as_str())
            .bind(note.as_str())
            .bind(lease.get() as i64)
            .bind(seq as i64)
            .bind(i64::from(dirty))
            .execute(&mut **conn)
            .await
            .map(|_| ()),
    }
        .map_err(|err| internal_not_committed("write_collab_checkpoint", err.to_string()))
}

async fn advance_collab_snapshot_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cur: &mut CollabSessionRecord,
    snapshot: Option<&[u8]>,
    through: Option<u64>,
    settling: bool,
    replace_at_same_prefix: bool,
) -> Result<(), PortError> {
    let changed = snapshot.is_some_and(|s| cur.yrs_snapshot_blob.as_deref() != Some(s));
    let mut coverage = cur.snapshot_coverage;
    if let Some(through) = through {
        let next = (cur.lease_epoch, through);
        if coverage
            .is_some_and(|old| next < old || (next == old && changed && !replace_at_same_prefix))
        {
            return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
        }
        // Only acknowledged updates in this lease can advance its watermark. Zero
        // covers prior leases after recovery, before the first update of this lease.
        let acknowledged: i64 = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_scalar(
                "SELECT COALESCE(MAX(update_seq), 0) FROM collab_update_log WHERE space_id = ? AND note_id = ? AND lease_epoch = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(cur.note.as_str())
            .bind(cur.lease_epoch.get() as i64)
            .fetch_one(&mut **conn)
            .await,
            BackendConn::Postgres(conn) => sqlx::query_scalar(
                "SELECT COALESCE(MAX(update_seq), 0) FROM collab_update_log WHERE space_id = $1 AND note_id = $2 AND lease_epoch = $3",
            )
            .bind(scope.space_id.as_str())
            .bind(cur.note.as_str())
            .bind(cur.lease_epoch.get() as i64)
            .fetch_one(&mut **conn)
            .await,
        }
        .map_err(|err| internal_not_committed("collab_accepted_prefix", err.to_string()))?;
        let already_covered = coverage
            .filter(|(lease, _)| *lease == cur.lease_epoch)
            .map_or(0, |(_, seq)| seq);
        if through > already_covered.max(acknowledged as u64) {
            return Err(DomainError::validation(ValidationReason::InvalidRange).into());
        }
        if Some(next) != coverage {
            compact_collab_prefix(tx, scope, &cur.note, cur.lease_epoch, through).await?;
        }
        coverage = Some(next);
    } else if changed && cur.yrs_snapshot_blob.is_some() && !replace_at_same_prefix {
        return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
    }
    let mut dirty = cur.carrier_dirty || changed;
    if settling && snapshot.is_some() {
        dirty = has_uncompacted_updates_tx(tx, scope, &cur.note).await?;
    }
    if dirty != cur.carrier_dirty || coverage != cur.snapshot_coverage {
        write_collab_checkpoint_state_tx(tx, &scope.space_id, &cur.note, coverage, dirty).await?;
    }
    cur.carrier_dirty = dirty;
    cur.snapshot_coverage = coverage;
    Ok(())
}

async fn has_uncompacted_updates_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    note: &NoteId,
) -> Result<bool, PortError> {
    const SQL: &str =
        "SELECT EXISTS(SELECT 1 FROM collab_update_log WHERE space_id = $1 AND note_id = $2)";
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar(SQL)
                .bind(scope.space_id.as_str())
                .bind(note.as_str())
                .fetch_one(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar(SQL)
                .bind(scope.space_id.as_str())
                .bind(note.as_str())
                .fetch_one(&mut **conn)
                .await
        }
    }
    .map_err(|err| internal_not_committed("collab_pending_updates", err.to_string()))
}

async fn verify_unchanged_carrier_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    session: &CollabSessionRecord,
    digest: Option<ContentDigest>,
) -> Result<bool, PortError> {
    let Some(digest) = digest else {
        return Ok(false);
    };
    let head = load_note_head_row_tx(tx, &scope.space_id, &session.note).await?;
    if head.lifecycle != Lifecycle::Active
        || head.doc_class != DocClass::UserDoc
        || head.head_rev_id != session.carrier_rev_id
        || head.content_digest != Some(digest)
    {
        return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
    }
    Ok(true)
}

async fn compact_collab_prefix(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    note: &NoteId,
    lease: LeaseEpoch,
    through: u64,
) -> Result<(), PortError> {
    let through = i64::try_from(through)
        .map_err(|_| DomainError::validation(ValidationReason::InvalidRange))?;
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query(
            "DELETE FROM collab_update_log WHERE space_id = ? AND note_id = ?
             AND (lease_epoch < ? OR (lease_epoch = ? AND update_seq <= ?))",
        )
        .bind(scope.space_id.as_str())
        .bind(note.as_str())
        .bind(lease.get() as i64)
        .bind(lease.get() as i64)
        .bind(through)
        .execute(&mut **conn)
        .await
        .map(|_| ()),
        BackendConn::Postgres(conn) => sqlx::query(
            "DELETE FROM collab_update_log WHERE space_id = $1 AND note_id = $2
             AND (lease_epoch < $3 OR (lease_epoch = $3 AND update_seq <= $4))",
        )
        .bind(scope.space_id.as_str())
        .bind(note.as_str())
        .bind(lease.get() as i64)
        .bind(through)
        .execute(&mut **conn)
        .await
        .map(|_| ()),
    }
    .map_err(|err| internal_not_committed("compact_collab_log", err.to_string()))
}

pub(super) async fn checkpoint_collab_session_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    mut spec: CheckpointCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let deadline =
        crate::domain::common::CommandDeadline::start(budget, "checkpoint_collab_session");
    if let Some(settlement) = spec.carrier_settlement.take() {
        if spec.unchanged_carrier_digest.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        return settle_and_update_collab_session(
            store,
            budget,
            deadline,
            spec.scope,
            spec.note,
            Some(spec.owner_id),
            spec.expected_lease,
            spec.expected_lineage,
            Some(spec.yrs_snapshot),
            spec.compacted_through_update_seq,
            settlement,
            false,
        )
        .await;
    }
    checkpoint_collab_snapshot_impl(store, budget, deadline, spec).await
}

async fn checkpoint_collab_snapshot_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    deadline: crate::domain::common::CommandDeadline,
    spec: CheckpointCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let inner = std::sync::Arc::clone(&store.inner);
    let space = spec.scope.space_id.clone();
    let timing = Some((budget, deadline));
    store
        .with_standalone_command(space, timing, Ok, move |tx| {
            Box::pin(async move {
                let srec = lock_peer_space(tx, &inner, &spec.scope).await?;
                if srec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if is_note_purge_fenced_tx(tx, &srec.scope.space_id, spec.note.as_str()).await? {
                    return Err(DomainError::ResourceNotFound.into());
                }

                let Some(mut cur) =
                    load_collab_session_opt_tx(tx, &srec.scope.space_id, &spec.note).await?
                else {
                    return Err(DomainError::ResourceNotFound.into());
                };
                if cur.room_state != CollabRoomState::Active {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                if cur.lease_epoch != spec.expected_lease
                    || cur.owner_id.as_deref() != Some(spec.owner_id.as_str())
                {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                if cur.lineage_epoch != spec.expected_lineage {
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }

                let yrs_digest =
                    ContentDigest::from_bytes(*blake3::hash(&spec.yrs_snapshot).as_bytes());
                let settling = verify_unchanged_carrier_tx(
                    tx,
                    &spec.scope,
                    &cur,
                    spec.unchanged_carrier_digest,
                )
                .await?;
                advance_collab_snapshot_tx(
                    tx,
                    &spec.scope,
                    &mut cur,
                    Some(&spec.yrs_snapshot),
                    spec.compacted_through_update_seq,
                    settling,
                    false,
                )
                .await?;

                let snapshot_changed = cur.yrs_snapshot_digest != Some(yrs_digest);
                if snapshot_changed {
                    match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query(
                                "UPDATE collab_sessions
                                 SET yrs_snapshot_blob = ?, yrs_snapshot_blake3 = ?
                                 WHERE space_id = ? AND note_id = ? AND lease_epoch = ?",
                            )
                            .bind(&spec.yrs_snapshot)
                            .bind(yrs_digest.as_bytes().as_slice())
                            .bind(srec.scope.space_id.as_str())
                            .bind(spec.note.as_str())
                            .bind(spec.expected_lease.get() as i64)
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_ckpt_collab", err.to_string())
                            })?;
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query(
                                "UPDATE collab_sessions
                                 SET yrs_snapshot_blob = $1, yrs_snapshot_blake3 = $2
                                 WHERE space_id = $3 AND note_id = $4 AND lease_epoch = $5",
                            )
                            .bind(&spec.yrs_snapshot)
                            .bind(yrs_digest.as_bytes().as_slice())
                            .bind(srec.scope.space_id.as_str())
                            .bind(spec.note.as_str())
                            .bind(spec.expected_lease.get() as i64)
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_ckpt_collab", err.to_string())
                            })?;
                        }
                    }

                    cur.yrs_snapshot_blob = Some(spec.yrs_snapshot);
                    cur.yrs_snapshot_digest = Some(yrs_digest);
                }
                Ok(cur)
            })
        })
        .await
}

pub(super) async fn close_collab_session_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    mut spec: CloseCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "close_collab_session");
    if spec.final_yrs_snapshot.is_none()
        && (spec.compacted_through_update_seq.is_some() || spec.unchanged_carrier_digest.is_some())
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if let Some(settlement) = spec.carrier_settlement.take() {
        if spec.unchanged_carrier_digest.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        return settle_and_update_collab_session(
            store,
            budget,
            deadline,
            spec.scope,
            spec.note,
            spec.owner_id,
            spec.expected_lease,
            spec.expected_lineage,
            spec.final_yrs_snapshot,
            spec.compacted_through_update_seq,
            settlement,
            true,
        )
        .await;
    }
    close_collab_snapshot_impl(store, budget, deadline, spec).await
}

async fn close_collab_snapshot_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    deadline: crate::domain::common::CommandDeadline,
    spec: CloseCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let inner = std::sync::Arc::clone(&store.inner);
    let room_store = store.clone();
    let timing = Some((budget, deadline));
    let space = spec.scope.space_id.clone();
    store
        .with_standalone_command(space, timing, RoomTransition::confirmed, move |tx| {
            let spec_cl = spec;
            Box::pin(async move {
                let srec = lock_peer_space(tx, &inner, &spec_cl.scope).await?;
                if srec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                if is_note_purge_fenced_tx(tx, &srec.scope.space_id, spec_cl.note.as_str()).await? {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let fence_guard = inner
                    .room_fences
                    .lock_for_write(&spec_cl.scope, &spec_cl.note)?;

                let Some(mut cur) =
                    load_collab_session_opt_tx(tx, &srec.scope.space_id, &spec_cl.note).await?
                else {
                    return Err(DomainError::ResourceNotFound.into());
                };
                if cur.room_state == CollabRoomState::Closed {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }
                if cur.lease_epoch != spec_cl.expected_lease {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                if cur.room_state == CollabRoomState::Active && cur.owner_id != spec_cl.owner_id {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                if cur.lineage_epoch != spec_cl.expected_lineage {
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }

                let settling = verify_unchanged_carrier_tx(
                    tx,
                    &spec_cl.scope,
                    &cur,
                    spec_cl.unchanged_carrier_digest,
                )
                .await?;
                advance_collab_snapshot_tx(
                    tx,
                    &spec_cl.scope,
                    &mut cur,
                    spec_cl.final_yrs_snapshot.as_deref(),
                    spec_cl.compacted_through_update_seq,
                    settling,
                    false,
                )
                .await?;
                let new_lease = cur.lease_epoch.max(fence_guard.epoch()).checked_next()?;
                let (yrs_blob, yrs_digest, snapshot_changed) = match spec_cl.final_yrs_snapshot {
                    Some(bytes) => {
                        let d = ContentDigest::from_bytes(*blake3::hash(&bytes).as_bytes());
                        let changed = cur.yrs_snapshot_digest != Some(d);
                        (Some(bytes), Some(d), changed)
                    }
                    None => (cur.yrs_snapshot_blob, cur.yrs_snapshot_digest, false),
                };
                let digest_slice = yrs_digest.as_ref().map(|d| d.as_bytes().as_slice());

                match (tx, snapshot_changed) {
                    (BackendConn::Sqlite(conn), true) => {
                        sqlx::query(
                            "UPDATE collab_sessions
                             SET room_state = 'closed',
                                 owner_id = NULL,
                                 lease_epoch = ?,
                                 yrs_snapshot_blob = ?,
                                 yrs_snapshot_blake3 = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(new_lease.get() as i64)
                        .bind(yrs_blob.as_deref())
                        .bind(digest_slice)
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_close_collab", err.to_string())
                        })?;
                    }
                    (BackendConn::Sqlite(conn), false) => {
                        sqlx::query(
                            "UPDATE collab_sessions
                             SET room_state = 'closed',
                                 owner_id = NULL,
                                 lease_epoch = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(new_lease.get() as i64)
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_close_collab", err.to_string())
                        })?;
                    }
                    (BackendConn::Postgres(conn), true) => {
                        sqlx::query(
                            "UPDATE collab_sessions
                             SET room_state = 'closed',
                                 owner_id = NULL,
                                 lease_epoch = $1,
                                 yrs_snapshot_blob = $2,
                                 yrs_snapshot_blake3 = $3
                             WHERE space_id = $4 AND note_id = $5",
                        )
                        .bind(new_lease.get() as i64)
                        .bind(yrs_blob.as_deref())
                        .bind(digest_slice)
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_close_collab", err.to_string())
                        })?;
                    }
                    (BackendConn::Postgres(conn), false) => {
                        sqlx::query(
                            "UPDATE collab_sessions
                             SET room_state = 'closed',
                                 owner_id = NULL,
                                 lease_epoch = $1
                             WHERE space_id = $2 AND note_id = $3",
                        )
                        .bind(new_lease.get() as i64)
                        .bind(srec.scope.space_id.as_str())
                        .bind(spec_cl.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_close_collab", err.to_string())
                        })?;
                    }
                }

                cur.room_state = CollabRoomState::Closed;
                cur.owner_id = None;
                cur.lease_epoch = new_lease;
                cur.yrs_snapshot_blob = yrs_blob;
                cur.yrs_snapshot_digest = yrs_digest;
                RoomTransition::prepare(room_store, &spec_cl.scope, fence_guard, cur)
            })
        })
        .await
}

pub(super) async fn fence_collab_session_impl(
    store: &CanonicalStore,
    budget: &CallBudget,
    spec: FenceCollabSession,
) -> Result<CollabSessionRecord, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(budget, "fence_collab_session");
    let room_store = store.clone();
    store
        .with_standalone_command(
            spec.scope.space_id.clone(),
            Some((budget, deadline)),
            RoomTransition::confirmed,
            move |tx| {
                Box::pin(async move {
                    let space = lock_peer_space(tx, &room_store.inner, &spec.scope).await?;
                    if space.space.lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    if is_note_purge_fenced_tx(tx, &space.scope.space_id, spec.note.as_str())
                        .await?
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let guard = room_store
                        .inner
                        .room_fences
                        .lock_for_write(&spec.scope, &spec.note)?;
                    let mut room =
                        load_collab_session_opt_tx(tx, &space.scope.space_id, &spec.note)
                            .await?
                            .ok_or(DomainError::ResourceNotFound)?;
                    validate_settlement_room(
                        &room,
                        &room.carrier_rev_id,
                        Some(&spec.owner_id),
                        spec.expected_lease,
                        spec.expected_lineage,
                        false,
                    )?;
                    let new_lease = room.lease_epoch.max(guard.epoch()).checked_next()?;
                    const SQL: &str = "UPDATE collab_sessions
                    SET room_state = 'fenced', owner_id = NULL, lease_epoch = $1
                    WHERE space_id = $2 AND note_id = $3 AND lease_epoch = $4
                        AND lineage_epoch = $5 AND room_state = 'active' AND owner_id = $6
                    RETURNING lease_epoch";
                    let lease: Option<i64> = match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query_scalar(SQL)
                                .bind(new_lease.get() as i64)
                                .bind(spec.scope.space_id.as_str())
                                .bind(spec.note.as_str())
                                .bind(spec.expected_lease.get() as i64)
                                .bind(spec.expected_lineage.get() as i64)
                                .bind(&spec.owner_id)
                                .fetch_optional(&mut **conn)
                                .await
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query_scalar(SQL)
                                .bind(new_lease.get() as i64)
                                .bind(spec.scope.space_id.as_str())
                                .bind(spec.note.as_str())
                                .bind(spec.expected_lease.get() as i64)
                                .bind(spec.expected_lineage.get() as i64)
                                .bind(&spec.owner_id)
                                .fetch_optional(&mut **conn)
                                .await
                        }
                    }
                    .map_err(|error| {
                        internal_not_committed("fence_collab_room", error.to_string())
                    })?;
                    if lease.is_none() {
                        return Err(
                            DomainError::validation(ValidationReason::InvalidAuthority).into()
                        );
                    }
                    room.lease_epoch = new_lease;
                    room.room_state = CollabRoomState::Fenced;
                    room.owner_id = None;
                    RoomTransition::prepare(room_store, &spec.scope, guard, room)
                })
            },
        )
        .await
}

fn validate_settlement_room(
    room: &CollabSessionRecord,
    carrier: &RevisionId,
    owner: Option<&str>,
    lease: LeaseEpoch,
    lineage: LineageEpoch,
    closing: bool,
) -> Result<(), PortError> {
    match room.room_state {
        CollabRoomState::Active if room.owner_id.as_deref() != owner => {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        CollabRoomState::Active => {}
        CollabRoomState::Fenced if closing => {}
        _ => return Err(DomainError::validation(ValidationReason::InvalidState).into()),
    }
    if room.lease_epoch != lease {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if room.lineage_epoch != lineage || &room.carrier_rev_id != carrier {
        return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
    }
    Ok(())
}

impl CollabSettlementActor {
    fn authorize_space(&self, space: &Space) -> Result<(), PortError> {
        match self {
            Self::Writer(auth) => {
                auth.authorize_space_write(space)?;
            }
            Self::Recovery { authority } => {
                authority.require(ServicePurpose::CollabRecovery)?;
                if space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
        }
        Ok(())
    }

    fn authorize_resource(&self, facts: &ResourceFacts) -> Result<(), PortError> {
        match self {
            Self::Writer(auth) => {
                auth.authorize_direct_write(facts, facts)?;
            }
            Self::Recovery { authority } => {
                authority.require(ServicePurpose::CollabRecovery)?;
                if facts.class != DocClass::UserDoc
                    || facts.space.lifecycle != SpaceLifecycle::Active
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
        }
        Ok(())
    }

    async fn authorize_pending(
        &self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        room: &CollabSessionRecord,
    ) -> Result<(), PortError> {
        if matches!(self, Self::Recovery { .. })
            && !room.carrier_dirty
            && !has_uncompacted_updates_tx(tx, scope, &room.note).await?
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        Ok(())
    }

    fn principal<'a>(&'a self, head: &'a NoteHeadRow) -> &'a PrincipalId {
        match self {
            Self::Writer(auth) => auth.principal(),
            Self::Recovery { .. } => &head.last_actor_id,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn settle_and_update_collab_session(
    store: &CanonicalStore,
    budget: &CallBudget,
    deadline: crate::domain::common::CommandDeadline,
    scope: HistoryScope,
    note: NoteId,
    expected_owner: Option<String>,
    expected_lease: LeaseEpoch,
    expected_lineage: LineageEpoch,
    yrs_snapshot: Option<Vec<u8>>,
    compacted_through: Option<u64>,
    settlement: CollabCarrierSettlement,
    close_room: bool,
) -> Result<CollabSessionRecord, PortError> {
    deadline
        .prepare(budget, || store.ensure_blob_backend_ready())
        .await?;
    let transition = RoomCarrierTransition {
        expected_owner,
        expected_lease,
        expected_lineage,
        yrs_snapshot,
        compacted_through,
        close_room,
        client_command: false,
        replace_at_same_prefix: false,
    };
    let (space_rec, base_head) = deadline
        .prepare(budget, || {
            transition.check_before_staging_for_actor(
                store,
                budget,
                &scope,
                &note,
                settlement.actor.clone(),
                None,
            )
        })
        .await?;

    if base_head.doc_class == DocClass::EncryptedNote {
        return Err(DomainError::UnsafePlaintextOutsideAgeFence.into());
    }
    let digest = base_head.content_digest.ok_or_else(|| {
        internal_not_committed(
            "settlement_missing_digest",
            "active note lacks content_blake3",
        )
    })?;
    let bytes = deadline
        .prepare(budget, || {
            store.read_verified_blob(&space_rec.scope, digest)
        })
        .await?;
    let previous = std::str::from_utf8(&bytes).map_err(|_| {
        internal_not_committed(
            "corrupt_note_utf8",
            "canonical note carrier is not valid UTF-8",
        )
    })?;
    if previous == settlement.carrier {
        if close_room {
            return close_collab_snapshot_impl(
                store,
                budget,
                deadline,
                CloseCollabSession {
                    scope,
                    note,
                    owner_id: transition.expected_owner,
                    expected_lease,
                    expected_lineage,
                    final_yrs_snapshot: transition.yrs_snapshot,
                    compacted_through_update_seq: compacted_through,
                    carrier_settlement: None,
                    unchanged_carrier_digest: Some(digest),
                },
            )
            .await;
        }
        let owner_id = transition
            .expected_owner
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidAuthority))?;
        let yrs_snapshot = transition
            .yrs_snapshot
            .ok_or_else(|| DomainError::validation(ValidationReason::InvalidState))?;
        return checkpoint_collab_snapshot_impl(
            store,
            budget,
            deadline,
            CheckpointCollabSession {
                scope,
                note,
                owner_id,
                expected_lease,
                expected_lineage,
                yrs_snapshot,
                compacted_through_update_seq: compacted_through,
                carrier_settlement: None,
                unchanged_carrier_digest: Some(digest),
            },
        )
        .await;
    }
    let header = enforce_room_frontmatter_unchanged_with_header(
        previous,
        &settlement.carrier,
        base_head.doc_class,
    )?;
    let info = analyze_and_prepare_carrier_async(
        deadline,
        budget,
        &settlement.carrier,
        base_head.doc_class,
        &base_head.slug,
        store.blob_codec(),
        header,
    )
    .await?;
    let ticket = deadline
        .prepare(budget, || {
            store.stage_blob_for_batch(
                &space_rec.scope,
                space_rec.active_epoch,
                &info.prepared_blob,
                None,
            )
        })
        .await?;
    let staged_bytes = ticket.compressed_size;
    let room_store = store.clone();
    let scope_cl = space_rec.scope.clone();
    let snapshot_slot: std::sync::Arc<std::sync::Mutex<Option<Vec<u8>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let snapshot_slot_tx = std::sync::Arc::clone(&snapshot_slot);

    let intent = PreparedWriteIntent {
        scope: space_rec.scope.clone(),
        active_epoch: space_rec.active_epoch,
        idempotency: None,
        source_note_ids: vec![note.clone()],
        staged_bytes,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                settlement.actor.authorize_space(&item_ctx.space)?;
                let head = load_note_head_row_tx(tx, &scope_cl.space_id, &note).await?;
                if head.lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }

                let require_active_folders =
                    !matches!(settlement.actor, CollabSettlementActor::Recovery { .. });
                let (facts, anc) = head
                    .resource_facts_tx(
                        tx,
                        &item_ctx.space,
                        &item_ctx.root_folder_id,
                        require_active_folders,
                    )
                    .await?;
                settlement.actor.authorize_resource(&facts)?;
                if head.head_rev_id != base_head.head_rev_id {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                let room = load_collab_session_opt_tx(tx, &scope_cl.space_id, &note)
                    .await?
                    .ok_or(DomainError::ResourceNotFound)?;
                validate_settlement_room(
                    &room,
                    &base_head.head_rev_id,
                    transition.expected_owner.as_deref(),
                    transition.expected_lease,
                    transition.expected_lineage,
                    transition.close_room,
                )?;
                settlement
                    .actor
                    .authorize_pending(tx, &scope_cl, &room)
                    .await?;
                let actor_id = settlement.actor.principal(&head).clone();

                let seq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let digest = info.prepared_blob.digest;

                item_ctx.record_staged_ticket(ticket.clone());
                activate_and_bind_blob_ref_tx(
                    tx,
                    &item_ctx.scope,
                    item_ctx.active_epoch,
                    &BlobReferenceClaim {
                        ticket,
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: note.as_str().to_owned(),
                        owner_rev_id: new_rev.as_str().to_owned(),
                        resource_key: "carrier".to_owned(),
                    },
                    seq,
                )
                .await?;

                let class_str = doc_class_to_db(head.doc_class);
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = ?, title_fold = ?, doc_class = ?, head_rev_id = ?,
                                 content_blake3 = ?, byte_size = ?, updated_seq = ?,
                                 updated_at_sec = ?, updated_at_nsec = ?, last_actor_id = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(class_str)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(actor_id.as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_settle_collab_head", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = $1, title_fold = $2, doc_class = $3, head_rev_id = $4,
                                 content_blake3 = $5, byte_size = $6, updated_seq = $7,
                                 updated_at_sec = $8, updated_at_nsec = $9, last_actor_id = $10
                             WHERE space_id = $11 AND note_id = $12",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(class_str)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(actor_id.as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_settle_collab_head", err.to_string())
                        })?;
                    }
                }

                if info.title_fold != head.title_fold {
                    crate::domain::common::insert_note_alias_tx(
                        tx,
                        &scope_cl.space_id,
                        &head.parent_folder_id,
                        &head.slug_fold,
                        &head.title_fold,
                        &note,
                        seq,
                    )
                    .await?;
                }

                let current_schema = load_current_space_schema_tx(tx, &scope_cl.space_id).await?;
                let eval_fields = evaluate_fields_with_schema(
                    info.raw_fields.as_ref(),
                    info.diagnostics.first(),
                    current_schema.as_ref().map(|s| &s.fields),
                );
                let changed_fields =
                    changed_revision_fields_tx(tx, &scope_cl, &head.head_rev_id, &eval_fields)
                        .await?;
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        folder_page: anc.cover_note.as_ref() == Some(&note),
                        note_id: note.clone(),
                        parent_folder_id: head.parent_folder_id.clone(),
                        is_root_child: anc.is_root_child,
                        slug: head.slug,
                        slug_fold: head.slug_fold,
                        title: info.title,
                        doc_class: head.doc_class,
                        memory_slot: head.memory_slot,
                        lifecycle: Lifecycle::Active,
                        visibility_mask: head.visibility_mask,
                        byte_size: info.byte_size,
                        content_digest: Some(digest),
                        schema_revision: current_schema.map(|s| s.schema_revision),
                        raw_fields: info.raw_fields,
                        evaluated_fields: eval_fields,
                        diagnostics: info.diagnostics,
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &new_rev,
                    "note",
                    note.as_str(),
                    seq,
                    seq,
                    Some(&head.head_rev_id),
                    None,
                    Some(digest),
                    &meta,
                    &actor_id,
                    None,
                    now_ts,
                )
                .await?;

                let out_rec = transition
                    .commit_revision(
                        tx,
                        item_ctx,
                        &room_store,
                        &note,
                        &base_head.head_rev_id,
                        &new_rev,
                        seq,
                        Some(room),
                    )
                    .await?;
                let stored_wire = StoredCollabSessionV1::from(&out_rec);
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_wire)?;
                *snapshot_slot_tx.lock().expect("collab snapshot slot") = out_rec.yrs_snapshot_blob;

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl,
                    range,
                    "collab_settlement",
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: note.clone(),
                            revision: new_rev.clone(),
                            rank_version: note_rank_version_digest(&new_rev, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: head.doc_class,
                            changed_fields,
                        }],
                    },
                    vec![note.clone()],
                )?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "collab_settlement".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "note".to_owned(),
                        entity_id: note.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id: new_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: Some(head.doc_class),
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: vec![note],
                    response_bytes: resp_bytes,
                })
            })
        }),
    };

    let stored: StoredCollabSessionV1 = deadline.submit(store, budget, intent).await?;
    let snapshot = snapshot_slot.lock().expect("collab snapshot slot").take();
    stored.into_record(snapshot)
}

/// Updates the collaborative state in the transaction that owns the carrier revision.
/// Lightweight preflight descriptor extracted from `RoomCarrierTransition` so
/// read-transaction prechecks never clone the potentially multi-megabyte
/// `yrs_snapshot` buffer.
#[derive(Clone)]
pub(crate) struct RoomPreflightCheck {
    expected_owner: Option<String>,
    expected_lease: LeaseEpoch,
    expected_lineage: LineageEpoch,
    has_snapshot: bool,
    has_compacted_through: bool,
    close_room: bool,
    client_command: bool,
}

impl RoomPreflightCheck {
    pub(crate) async fn check_before_staging_writer_tx(
        &self,
        tx: &mut BackendConn<'_>,
        srec: SpaceRecord,
        scope: &HistoryScope,
        note: &NoteId,
        auth: &EngineAuthContext,
        base: Option<&RevisionId>,
    ) -> Result<(SpaceRecord, NoteHeadRow), PortError> {
        let actor = CollabSettlementActor::writer(auth.clone());
        self.check_before_staging_tx(tx, srec, scope, note, &actor, base)
            .await
    }

    async fn check_before_staging_tx(
        &self,
        tx: &mut BackendConn<'_>,
        srec: SpaceRecord,
        scope: &HistoryScope,
        note: &NoteId,
        actor: &CollabSettlementActor,
        base: Option<&RevisionId>,
    ) -> Result<(SpaceRecord, NoteHeadRow), PortError> {
        if !self.has_snapshot && self.has_compacted_through {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let allow_fenced = self.close_room && !self.client_command;
        let needs_empty_snapshot = self.client_command && !self.has_snapshot;
        srec.scope.check(scope)?;
        actor.authorize_space(&srec.space)?;
        let head = load_note_head_row_tx(tx, &scope.space_id, note).await?;
        if head.lifecycle != Lifecycle::Active
            || is_note_purge_fenced_tx(tx, &scope.space_id, note.as_str()).await?
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        let require_active_folders = !matches!(actor, CollabSettlementActor::Recovery { .. });
        let (facts, _) = head
            .resource_facts_tx(
                tx,
                &srec.space,
                &srec.root_folder_id,
                require_active_folders,
            )
            .await?;
        actor.authorize_resource(&facts)?;
        if base.is_some_and(|expected| head.head_rev_id != *expected) {
            return Err(DomainError::RevisionConflict {
                current: head.head_rev_id,
                lineage: None,
            }
            .into());
        }
        let room = load_collab_session_meta_opt_tx(tx, &scope.space_id, note)
            .await?
            .ok_or(DomainError::ResourceNotFound)?;
        validate_settlement_room(
            &room,
            &head.head_rev_id,
            self.expected_owner.as_deref(),
            self.expected_lease,
            self.expected_lineage,
            allow_fenced,
        )?;
        actor.authorize_pending(tx, scope, &room).await?;
        if needs_empty_snapshot && (room.yrs_snapshot_blob.is_some() || room.carrier_dirty) {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        Ok((srec, head))
    }
}

/// Updates the collaborative state in the transaction that owns the carrier revision.
pub(crate) struct RoomCarrierTransition {
    expected_owner: Option<String>,
    expected_lease: LeaseEpoch,
    expected_lineage: LineageEpoch,
    yrs_snapshot: Option<Vec<u8>>,
    compacted_through: Option<u64>,
    close_room: bool,
    client_command: bool,
    replace_at_same_prefix: bool,
}

impl RoomCarrierTransition {
    /// A room-owned command can add CRDT changes in the same transaction as
    /// its canonical revision while preserving the accepted peer WAL prefix.
    pub(crate) fn for_room_command(
        owner_id: String,
        expected_lease: LeaseEpoch,
        expected_lineage: LineageEpoch,
        yrs_snapshot: Vec<u8>,
        compacted_through: Option<u64>,
    ) -> Self {
        Self {
            expected_owner: Some(owner_id),
            expected_lease,
            expected_lineage,
            yrs_snapshot: Some(yrs_snapshot),
            compacted_through,
            close_room: false,
            client_command: true,
            replace_at_same_prefix: true,
        }
    }

    pub(crate) fn preflight_check(&self) -> RoomPreflightCheck {
        RoomPreflightCheck {
            expected_owner: self.expected_owner.clone(),
            expected_lease: self.expected_lease,
            expected_lineage: self.expected_lineage,
            has_snapshot: self.yrs_snapshot.is_some(),
            has_compacted_through: self.compacted_through.is_some(),
            close_room: self.close_room,
            client_command: self.client_command,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn check_before_staging_for_actor(
        &self,
        store: &CanonicalStore,
        budget: &CallBudget,
        scope: &HistoryScope,
        note: &NoteId,
        actor: CollabSettlementActor,
        base: Option<&RevisionId>,
    ) -> Result<(SpaceRecord, NoteHeadRow), PortError> {
        let preflight = self.preflight_check();
        let inner = store.inner.clone();
        let scope = scope.clone();
        let note = note.clone();
        let base = base.cloned();
        store
            .with_read_tx_budget(Some(budget), move |tx| {
                Box::pin(async move {
                    let actor = actor;
                    let srec = load_space_record(tx, &scope.space_id).await?;
                    srec.scope.check(&scope)?;
                    inner.check_writer_epoch(&scope.space_id, srec.active_epoch)?;
                    preflight
                        .check_before_staging_tx(tx, srec, &scope, &note, &actor, base.as_ref())
                        .await
                })
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn commit_revision(
        self,
        tx: &mut BackendConn<'_>,
        item_ctx: &mut crate::writer::ItemExecCtx,
        store: &CanonicalStore,
        note: &NoteId,
        base_revision: &RevisionId,
        new_rev: &RevisionId,
        seq: SpaceSeq,
        loaded_room: Option<CollabSessionRecord>,
    ) -> Result<CollabSessionRecord, PortError> {
        let Self {
            expected_owner,
            expected_lease,
            expected_lineage,
            yrs_snapshot,
            compacted_through,
            close_room,
            client_command,
            replace_at_same_prefix,
        } = self;
        if yrs_snapshot.is_none() && compacted_through.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let scope_cl = item_ctx.scope.clone();
        let seq_i64 = seq.get() as i64;
        let fence_guard = if close_room {
            Some(store.inner.room_fences.lock_for_write(&scope_cl, note)?)
        } else {
            None
        };

        let mut cur = match loaded_room {
            Some(room) => room,
            None => load_collab_session_opt_tx(tx, &scope_cl.space_id, note)
                .await?
                .ok_or(DomainError::ResourceNotFound)?,
        };
        validate_settlement_room(
            &cur,
            base_revision,
            expected_owner.as_deref(),
            expected_lease,
            expected_lineage,
            close_room && !client_command,
        )?;

        if client_command && yrs_snapshot.is_none() && cur.yrs_snapshot_blob.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let recovering_fenced = cur.room_state == CollabRoomState::Fenced;
        advance_collab_snapshot_tx(
            tx,
            &scope_cl,
            &mut cur,
            yrs_snapshot.as_deref(),
            compacted_through,
            true,
            replace_at_same_prefix,
        )
        .await?;
        if client_command && cur.carrier_dirty {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        let new_lease = if let Some(guard) = &fence_guard {
            cur.lease_epoch.max(guard.epoch()).checked_next()?
        } else {
            cur.lease_epoch
        };
        let new_state = if close_room {
            CollabRoomState::Closed
        } else {
            CollabRoomState::Active
        };
        let new_owner = if close_room { None } else { cur.owner_id };
        let (final_yrs, final_yrs_digest) = match yrs_snapshot {
            Some(b) => {
                let d = ContentDigest::from_bytes(*blake3::hash(&b).as_bytes());
                (Some(b), Some(d))
            }
            None => (cur.yrs_snapshot_blob, cur.yrs_snapshot_digest),
        };
        let digest_slice = final_yrs_digest.as_ref().map(|d| d.as_bytes().as_slice());

        match tx {
            BackendConn::Sqlite(conn) => {
                sqlx::query(
                    "UPDATE collab_sessions
                     SET lease_epoch = ?,
                         carrier_rev_id = ?,
                         yrs_snapshot_blob = ?,
                         yrs_snapshot_blake3 = ?,
                         room_state = ?,
                         owner_id = ?,
                         updated_seq = ?
                     WHERE space_id = ? AND note_id = ?",
                )
                .bind(new_lease.get() as i64)
                .bind(new_rev.as_str())
                .bind(final_yrs.as_deref())
                .bind(digest_slice)
                .bind(new_state.as_db())
                .bind(new_owner.as_deref())
                .bind(seq_i64)
                .bind(scope_cl.space_id.as_str())
                .bind(note.as_str())
                .execute(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_settle_collab_sess", err.to_string())
                })?;
            }
            BackendConn::Postgres(conn) => {
                sqlx::query(
                    "UPDATE collab_sessions
                     SET lease_epoch = $1,
                         carrier_rev_id = $2,
                         yrs_snapshot_blob = $3,
                         yrs_snapshot_blake3 = $4,
                         room_state = $5,
                         owner_id = $6,
                         updated_seq = $7
                     WHERE space_id = $8 AND note_id = $9",
                )
                .bind(new_lease.get() as i64)
                .bind(new_rev.as_str())
                .bind(final_yrs.as_deref())
                .bind(digest_slice)
                .bind(new_state.as_db())
                .bind(new_owner.as_deref())
                .bind(seq_i64)
                .bind(scope_cl.space_id.as_str())
                .bind(note.as_str())
                .execute(&mut **conn)
                .await
                .map_err(|err| internal_not_committed("pg_settle_collab_sess", err.to_string()))?;
            }
        }

        let out_rec = CollabSessionRecord {
            note: note.clone(),
            lease_epoch: new_lease,
            lineage_epoch: cur.lineage_epoch,
            carrier_rev_id: new_rev.clone(),
            yrs_snapshot_blob: final_yrs,
            yrs_snapshot_digest: final_yrs_digest,
            snapshot_coverage: cur.snapshot_coverage,
            carrier_dirty: cur.carrier_dirty,
            room_state: new_state,
            owner_id: new_owner,
            updated_seq: seq,
        };
        if let Some(guard) = fence_guard {
            let mut transition = RoomTransition::new(store.clone(), &scope_cl, guard, &out_rec)?;
            if recovering_fenced && base_revision != new_rev {
                transition.record_recovery(base_revision.clone(), new_rev.clone());
            }
            item_ctx.on_commit(move || transition.publish());
        }
        Ok(out_rec)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FENCE_ROOMS_ON_TAKEOVER_SQL, RECONCILE_SQLITE_ACTIVE_COLLAB_SQL,
        admission::{LIST_FENCED_COLLAB_LEASES_SQL, LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL},
    };
    use crate::config::CanonicalConfig;
    use crate::runtime::{CanonicalRuntime, CreateSpaceSpec};
    use notarium_core::{
        auth::SpaceKind,
        epoch::DataRoot,
        ids::{
            FolderId, HistoryIncarnation, InstallationId, LeaseEpoch, PrincipalId, SpaceId,
            SpaceSeq,
        },
    };
    use sqlx::{Connection, Row};

    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            let mut rnd = [0u8; 8];
            let _ = getrandom::fill(&mut rnd);
            let path = std::env::temp_dir()
                .join(format!("notarium-{tag}-{:016x}", u64::from_le_bytes(rnd)));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn sqlite_collab_unclosed_partial_index_used_by_production_queries() {
        let dir = TestDir::new("collab-unclosed-plan");
        let data_root = DataRoot::new(&dir.0);
        let db_path = data_root.canonical();
        let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
            InstallationId::from_bytes([0x61; 16]),
            data_root,
        ))
        .await
        .unwrap();
        let space = SpaceId::from_bytes([0x62; 16]);
        let root = FolderId::from_bytes([0x63; 16]);
        store
            .create_space(CreateSpaceSpec {
                space_id: space.clone(),
                incarnation: HistoryIncarnation::from_bytes([0x64; 16]),
                slug: "plan-test".into(),
                root_folder_id: root.clone(),
                kind: SpaceKind::Shared,
                owner: PrincipalId::from_bytes([0x65; 16]),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        runtime.shutdown().await.unwrap();

        let mut raw = sqlx::SqliteConnection::connect(&format!("sqlite://{}", db_path.display()))
            .await
            .unwrap();
        for i in 0..200_u32 {
            let note_id = format!("note_{i:032x}");
            let state = match i {
                0 => "active",
                1 => "fenced",
                _ => "closed",
            };
            let owner = (state == "active").then_some("owner-1");
            sqlx::query(
                "INSERT INTO note_heads(
                    space_id, note_id, parent_folder_id, slug, slug_fold, title, title_fold,
                    doc_class, head_rev_id, content_blake3, byte_size, lifecycle_state,
                    visibility_mask, settlement_successor_id, created_seq, updated_seq,
                    created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id
                 ) VALUES (?, ?, ?, ?, ?, 'T', 't', 'user-doc', 'rev1', zeroblob(32), 1, 'active', 1, NULL, 1, 1, 0, 0, 0, 0, 'owner')",
            )
            .bind(space.as_str())
            .bind(&note_id)
            .bind(root.as_str())
            .bind(format!("n-{i}"))
            .bind(format!("n-{i}"))
            .execute(&mut raw)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO collab_sessions(
                    space_id, note_id, lease_epoch, lineage_epoch, carrier_rev_id,
                    yrs_snapshot_blake3, room_state, owner_id, updated_seq, yrs_snapshot_blob
                 ) VALUES (?, ?, 1, 1, 'rev1', NULL, ?, ?, 1, NULL)",
            )
            .bind(space.as_str())
            .bind(&note_id)
            .bind(state)
            .bind(owner)
            .execute(&mut raw)
            .await
            .unwrap();
        }
        sqlx::raw_sql("ANALYZE").execute(&mut raw).await.unwrap();

        let plan_fenced = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_FENCED_COLLAB_LEASES_SQL}"
        )))
        .bind(space.as_str())
        .bind(64i64)
        .fetch_all(&mut raw)
        .await
        .unwrap();
        let plan_owned = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL}"
        )))
        .bind(space.as_str())
        .bind("owner-1")
        .bind(64i64)
        .fetch_all(&mut raw)
        .await
        .unwrap();
        let plan_takeover = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {FENCE_ROOMS_ON_TAKEOVER_SQL}"
        )))
        .bind(space.as_str())
        .fetch_all(&mut raw)
        .await
        .unwrap();
        let plan_startup = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {RECONCILE_SQLITE_ACTIVE_COLLAB_SQL}"
        )))
        .fetch_all(&mut raw)
        .await
        .unwrap();

        for (label, rows) in [
            ("LIST_FENCED_COLLAB_LEASES_SQL", plan_fenced),
            ("LIST_OWNED_ACTIVE_COLLAB_SESSIONS_SQL", plan_owned),
            ("FENCE_ROOMS_ON_TAKEOVER_SQL", plan_takeover),
            ("RECONCILE_SQLITE_ACTIVE_COLLAB_SQL", plan_startup),
        ] {
            let joined = rows
                .into_iter()
                .map(|r| r.get::<String, _>("detail"))
                .collect::<Vec<_>>()
                .join(" | ");
            assert!(
                joined.contains("idx_collab_sessions_unclosed"),
                "{label} must use idx_collab_sessions_unclosed on SQLite, got plan: {joined}"
            );
            assert!(
                !joined.contains("USE TEMP B-TREE"),
                "{label} must not build a temp B-tree, got plan: {joined}"
            );
        }
        let _ = raw.close().await;
    }
}
