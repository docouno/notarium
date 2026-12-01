use std::collections::{BTreeMap, btree_map::Entry};

use notarium_core::{
    error::PortError,
    ids::{AgentRunId, NoteId, PrincipalId, RevisionId, SpaceId, SpaceSeq, ViewKey},
    model::{HistoryScope, Lifecycle},
    value::Timestamp,
};

use super::CandidateAction;
use crate::{
    codec::{
        MAX_MSGPACK_DECODE_BYTES, RankRevisionMetadata, RevisionMetadataEnvelope,
        RevisionMetadataPayload, decode_msgpack_bounded, internal_not_committed, lifecycle_from_db,
    },
    domain::board::rank_entity_key,
    runtime::{RevisionInsertItem, insert_revision_rows_batch_tx},
    sql_exec::BackendConn,
    writer::BatchEventDraft,
};

macro_rules! rank_rows {
    () => {
        "SELECT o.view_note_id, o.view_key, o.target_note_id, o.group_key_msgpack,
                o.sort_rank_lexo, o.rank_rev_id, o.placement_revision,
                o.placement_actor_id, o.placement_run_id, h.lifecycle_state
         FROM view_rank_overlays o CROSS JOIN note_heads h
         WHERE o.space_id = $1 AND h.space_id = o.space_id AND h.note_id = o.target_note_id AND "
    };
}
const RANKS_BY_ENDPOINTS_SQLITE: &str = concat!(
    rank_rows!(),
    "o.target_note_id IN (SELECT value FROM json_each($2)) UNION ALL ",
    rank_rows!(),
    "o.view_note_id IN (SELECT value FROM json_each($2)) AND o.target_note_id NOT IN (SELECT value FROM json_each($2))"
);
const RANKS_BY_ENDPOINTS_PG: &str = concat!(
    rank_rows!(),
    "o.target_note_id = ANY($2::text[]) UNION ALL ",
    rank_rows!(),
    "o.view_note_id = ANY($2::text[]) AND NOT (o.target_note_id = ANY($2::text[]))"
);

type RawRank = (
    String,
    String,
    String,
    Vec<u8>,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
);
type RemovalsByKey = BTreeMap<(NoteId, ViewKey, NoteId), RankRemoval>;

pub(crate) struct RankRemoval {
    metadata: RankRevisionMetadata,
    pub(crate) previous: RevisionId,
    lifecycle: Lifecycle,
}

fn add_removal(
    out: &mut RemovalsByKey,
    eligible: &BTreeMap<NoteId, CandidateAction>,
    raw: RawRank,
) -> Result<(), PortError> {
    let (view, key, target, group, rank, previous, placement, actor, run, lifecycle) = raw;
    let view = NoteId::parse(&view)?;
    let key = ViewKey::parse(&key)?;
    let target = NoteId::parse(&target)?;
    let tuple = (view.clone(), key.clone(), target.clone());
    let Entry::Vacant(entry) = out.entry(tuple) else {
        return Ok(());
    };
    let lifecycle = match eligible.get(&target) {
        Some(CandidateAction::TrashCreated { .. }) => Lifecycle::Trashed,
        Some(CandidateAction::RestorePreExisting {
            pre_meta,
            needs_note_mutation: true,
            ..
        }) => pre_meta.lifecycle,
        _ => lifecycle_from_db(&lifecycle)?,
    };
    entry.insert(RankRemoval {
        metadata: RankRevisionMetadata {
            view_note_id: view,
            view_key: key,
            target_note_id: target,
            group_key: decode_msgpack_bounded(&group, MAX_MSGPACK_DECODE_BYTES)?,
            sort_rank_lexo: rank,
            placement_revision: RevisionId::parse(&placement)?,
            placement_actor_id: PrincipalId::parse(&actor)?,
            placement_run_id: run.as_deref().map(AgentRunId::parse).transpose()?,
            is_pma_normalization: false,
            removed: true,
        },
        previous: RevisionId::parse(&previous)?,
        lifecycle,
    });
    Ok(())
}

pub(super) fn removes_ranks(action: Option<&CandidateAction>) -> bool {
    match action {
        Some(CandidateAction::TrashCreated { .. }) => true,
        Some(CandidateAction::RestorePreExisting {
            pre_meta,
            needs_note_mutation: true,
            ..
        }) => pre_meta.lifecycle != Lifecycle::Active,
        _ => false,
    }
}

fn select_endpoints(eligible: &BTreeMap<NoteId, CandidateAction>) -> impl Iterator<Item = &NoteId> {
    eligible
        .iter()
        .filter_map(|(note, action)| removes_ranks(Some(action)).then_some(note))
}

pub(super) async fn plan_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    eligible: &BTreeMap<NoteId, CandidateAction>,
) -> Result<Vec<RankRemoval>, PortError> {
    let endpoints: Vec<&str> = select_endpoints(eligible).map(NoteId::as_str).collect();
    if endpoints.is_empty() {
        return Ok(Vec::new());
    }
    let err = |e: sqlx::Error| internal_not_committed("rollback_rank_read", e.to_string());
    let mut removals = BTreeMap::new();
    for chunk in endpoints.chunks(200) {
        let rows: Vec<RawRank> = match tx {
            BackendConn::Sqlite(conn) => {
                let json = serde_json::to_string(chunk)
                    .map_err(|e| internal_not_committed("rollback_rank_encode", e.to_string()))?;
                sqlx::query_as(RANKS_BY_ENDPOINTS_SQLITE)
                    .bind(space.as_str())
                    .bind(json)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(err)?
            }
            BackendConn::Postgres(conn) => {
                let ids: Vec<String> = chunk.iter().map(|s| (*s).to_owned()).collect();
                sqlx::query_as(RANKS_BY_ENDPOINTS_PG)
                    .bind(space.as_str())
                    .bind(&ids)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(err)?
            }
        };
        for row in rows {
            add_removal(&mut removals, eligible, row)?;
        }
    }
    Ok(removals.into_values().collect())
}

pub(crate) fn sqlite_rank_removal_delete_sql(count: usize) -> String {
    let mut sql = String::from("WITH v(vn, vk, tn, rv) AS (VALUES ");
    for idx in 0..count {
        if idx > 0 {
            sql.push_str(", ");
        }
        let base = 2 + idx * 4;
        use std::fmt::Write as _;
        let _ = write!(
            sql,
            "(?{}, ?{}, ?{}, ?{})",
            base,
            base + 1,
            base + 2,
            base + 3
        );
    }
    sql.push_str(
        ") DELETE FROM view_rank_overlays WHERE rowid IN (SELECT o.rowid FROM v CROSS JOIN view_rank_overlays o WHERE o.space_id = ?1 AND o.view_note_id = v.vn AND o.view_key = v.vk AND o.target_note_id = v.tn AND o.rank_rev_id = v.rv)",
    );
    sql
}

impl RankRemoval {
    pub(crate) fn entity_key(&self) -> String {
        let rank = &self.metadata;
        rank_entity_key(&rank.view_note_id, &rank.view_key, &rank.target_note_id)
    }

    pub(crate) fn revision_metadata(&self) -> Result<Vec<u8>, PortError> {
        RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Rank(self.metadata.clone())).encode()
    }

    pub(crate) fn event(&self, seq: SpaceSeq, revision: RevisionId) -> BatchEventDraft {
        BatchEventDraft {
            space_seq: seq,
            entity_type: "note".to_owned(),
            entity_id: self.metadata.target_note_id.as_str().to_owned(),
            op_kind: "move".to_owned(),
            rev_id: revision,
            lifecycle: self.lifecycle,
            doc_class: None,
        }
    }

    fn check_deleted_batch(affected: u64, expected: usize) -> Result<(), PortError> {
        if affected == expected as u64 {
            return Ok(());
        }
        Err(internal_not_committed(
            "rollback_rank_delete",
            "planned rank row is missing or changed within the rollback",
        ))
    }

    pub(super) async fn write_batch_tx(
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        cut: SpaceSeq,
        entries: &[(RankRemoval, SpaceSeq, RevisionId)],
        actor: &PrincipalId,
        now: Timestamp,
    ) -> Result<(), PortError> {
        if entries.is_empty() {
            return Ok(());
        }
        match tx {
            BackendConn::Sqlite(conn) => {
                for chunk in entries.chunks(50) {
                    let sql = sqlite_rank_removal_delete_sql(chunk.len());
                    let mut query =
                        sqlx::query(sqlx::AssertSqlSafe(sql)).bind(scope.space_id.as_str());
                    for (removal, _, _) in chunk {
                        let rank = &removal.metadata;
                        query = query
                            .bind(rank.view_note_id.as_str())
                            .bind(rank.view_key.as_str())
                            .bind(rank.target_note_id.as_str())
                            .bind(removal.previous.as_str());
                    }
                    let affected = query
                        .execute(&mut **conn)
                        .await
                        .map_err(|e| internal_not_committed("rollback_rank_delete", e.to_string()))?
                        .rows_affected();
                    Self::check_deleted_batch(affected, chunk.len())?;
                }
            }
            BackendConn::Postgres(conn) => {
                for chunk in entries.chunks(200) {
                    let view_ids: Vec<&str> = chunk
                        .iter()
                        .map(|(r, _, _)| r.metadata.view_note_id.as_str())
                        .collect();
                    let view_keys: Vec<&str> = chunk
                        .iter()
                        .map(|(r, _, _)| r.metadata.view_key.as_str())
                        .collect();
                    let target_ids: Vec<&str> = chunk
                        .iter()
                        .map(|(r, _, _)| r.metadata.target_note_id.as_str())
                        .collect();
                    let prev_revs: Vec<&str> =
                        chunk.iter().map(|(r, _, _)| r.previous.as_str()).collect();
                    let affected = sqlx::query(
                        "DELETE FROM view_rank_overlays o
                         USING UNNEST($2::text[], $3::text[], $4::text[], $5::text[])
                               AS t(view_note_id, view_key, target_note_id, rank_rev_id)
                         WHERE o.space_id = $1
                           AND o.view_note_id = t.view_note_id
                           AND o.view_key = t.view_key
                           AND o.target_note_id = t.target_note_id
                           AND o.rank_rev_id = t.rank_rev_id",
                    )
                    .bind(scope.space_id.as_str())
                    .bind(&view_ids)
                    .bind(&view_keys)
                    .bind(&target_ids)
                    .bind(&prev_revs)
                    .execute(&mut **conn)
                    .await
                    .map_err(|e| internal_not_committed("rollback_rank_delete", e.to_string()))?
                    .rows_affected();
                    Self::check_deleted_batch(affected, chunk.len())?;
                }
            }
        }
        let mut prepared = Vec::with_capacity(entries.len());
        for (removal, seq, revision) in entries {
            prepared.push((
                removal.entity_key(),
                removal.revision_metadata()?,
                *seq,
                revision,
                &removal.previous,
            ));
        }
        let items: Vec<RevisionInsertItem<'_>> = prepared
            .iter()
            .map(|(entity_key, meta, seq, rev, prev)| RevisionInsertItem {
                rev_id: rev,
                entity_type: "rank",
                entity_key: entity_key.as_str(),
                space_seq: *seq,
                visibility_seq: cut,
                parent_rev_id: Some(prev),
                restored_from_rev_id: None,
                content_blake3: None,
                metadata_msgpack: meta.as_slice(),
                actor_id: actor,
                agent_run_id: None,
                created_at: now,
            })
            .collect();
        insert_revision_rows_batch_tx(tx, scope, &items).await
    }

    pub(crate) fn owners(&self) -> [&NoteId; 2] {
        [&self.metadata.view_note_id, &self.metadata.target_note_id]
    }
}

#[cfg(test)]
#[test]
fn legacy_rank_metadata_defaults_to_present() {
    use notarium_core::ports::GroupKey;

    let rank = RankRevisionMetadata {
        view_note_id: NoteId::from_bytes([1; 16]),
        view_key: ViewKey::from_bytes([2; 16]),
        target_note_id: NoteId::from_bytes([3; 16]),
        group_key: GroupKey::Absent,
        sort_rank_lexo: "000000000007".to_owned(),
        placement_revision: RevisionId::from_bytes([4; 16]),
        placement_actor_id: PrincipalId::from_bytes([5; 16]),
        placement_run_id: None,
        is_pma_normalization: false,
        removed: false,
    };
    let mut previous_wire = serde_json::to_value(&rank).unwrap();
    previous_wire.as_object_mut().unwrap().remove("removed");
    let previous_bytes = crate::codec::encode_msgpack(&previous_wire).unwrap();
    let restored: RankRevisionMetadata =
        decode_msgpack_bounded(&previous_bytes, MAX_MSGPACK_DECODE_BYTES).unwrap();
    assert_eq!(restored, rank);
}
