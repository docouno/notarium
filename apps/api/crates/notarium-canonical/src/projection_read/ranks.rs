use std::collections::{BTreeSet, HashMap};

use notarium_core::{
    error::PortError,
    ids::{NoteId, RevisionId, SpaceSeq, ViewKey},
    model::HistoryScope,
    ports::{MaintenanceContext, PageLimit},
};

use crate::{
    CanonicalStore,
    codec::{
        RankRevisionMetadata, RevisionMetadataEnvelope, RevisionMetadataPayload, i64_to_space_seq,
        internal_not_committed,
    },
    runtime::{pg_read_error, purge_fenced_note_ids_tx},
    sql_exec::BackendConn,
};

use super::{ProjectionPage, checked_cut, corrupt, page_next, truncate_page};

pub type ProjectionRankKey = (NoteId, ViewKey, NoteId);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectionRank {
    pub metadata: RankRevisionMetadata,
    pub revision_id: RevisionId,
    pub visibility_seq: SpaceSeq,
}

impl ProjectionRank {
    pub fn key(&self) -> ProjectionRankKey {
        (
            self.metadata.view_note_id.clone(),
            self.metadata.view_key.clone(),
            self.metadata.target_note_id.clone(),
        )
    }
}

impl CanonicalStore {
    /// Lists live ranks as of the verified cutoff revision.
    pub async fn read_projection_overlays_page(
        &self,
        ctx: &MaintenanceContext,
        scope: &HistoryScope,
        cutoff: SpaceSeq,
        after: Option<ProjectionRankKey>,
        limit: PageLimit,
    ) -> Result<ProjectionPage<ProjectionRank, ProjectionRankKey>, PortError> {
        let scope = scope.clone();
        self.with_projection_read(ctx, |tx| {
            Box::pin(async move {
                checked_cut(tx, &scope, cutoff).await?;
                let mut keys = rank_keys(tx, &scope, cutoff, after.as_ref(), None, limit).await?;
                let more = truncate_page(&mut keys, limit);
                let next = page_next(&keys, more, Clone::clone);
                let rows = ranks_at_batch(tx, &scope, cutoff, keys).await?;
                Ok(ProjectionPage { rows, next })
            })
        })
        .await
    }
}

pub(super) async fn target_ranks(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    target: &NoteId,
) -> Result<Option<Vec<ProjectionRank>>, PortError> {
    let limit = PageLimit::new(200)?;
    let keys = rank_keys(tx, scope, cutoff, None, Some(target), limit).await?;
    if keys.len() > usize::from(limit.get()) {
        return Ok(None);
    }
    let rows = ranks_at_batch(tx, scope, cutoff, keys).await?;
    Ok(Some(rows))
}

// The delimiter sorts before every valid branded identifier byte. Replacing
// colons allows a single index range seek in the same order as the rank tuple,
// even when one ID is a prefix of a longer ID.
const KEY_SEPARATOR: char = '\x1f';

macro_rules! sqlite_rank_key {
    () => {
        "replace(entity_key, ':', char(31))"
    };
}

macro_rules! postgres_rank_key {
    () => {
        "replace(entity_key, ':', chr(31)) COLLATE \"C\""
    };
}

macro_rules! revision_keys_query {
    ($key:ident, $index:literal, $predicate:expr $(,)?) => {
        concat!(
            "SELECT ",
            $key!(),
            " AS folded_key FROM revisions",
            $index,
            " WHERE space_id = $1 AND history_incarnation = $2 AND entity_type = 'rank'
                AND visibility_seq > 0 AND visibility_seq <= $3 AND ",
            $predicate,
            " GROUP BY folded_key ORDER BY folded_key LIMIT $5",
        )
    };
}

async fn rank_keys(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    after: Option<&ProjectionRankKey>,
    by_target: Option<&NoteId>,
    limit: PageLimit,
) -> Result<Vec<ProjectionRankKey>, PortError> {
    if cutoff == SpaceSeq::ZERO {
        return Ok(Vec::new());
    }
    let maximum = i64::from(limit.get()) + 1;
    let after = after.map_or(("", "", ""), |(view, key, target)| {
        (view.as_str(), key.as_str(), target.as_str())
    });

    let mut keys = BTreeSet::new();
    let revisions = revision_key_page(tx, scope, cutoff, after, by_target, maximum).await?;
    for (key,) in revisions {
        let mut parts = key.split(KEY_SEPARATOR);
        let (Some(view), Some(key), Some(target), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(corrupt("invalid rank revision key"));
        };
        keys.insert(decode_rank_key(view, key, target)?);
    }
    Ok(keys.into_iter().take(maximum as usize).collect())
}

async fn revision_key_page(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    after: (&str, &str, &str),
    by_target: Option<&NoteId>,
    maximum: i64,
) -> Result<Vec<(String,)>, PortError> {
    const SQLITE_PAGE: &str = revision_keys_query!(
        sqlite_rank_key,
        " INDEXED BY idx_revisions_projection_rank_key",
        concat!(sqlite_rank_key!(), " > $4"),
    );
    const PG_PAGE: &str = revision_keys_query!(
        postgres_rank_key,
        "",
        concat!(postgres_rank_key!(), " > $4"),
    );
    const SQLITE_TARGET: &str = revision_keys_query!(
        sqlite_rank_key,
        " INDEXED BY idx_revisions_projection_rank_target",
        "substr(entity_key, instr(entity_key, ':') + instr(substr(entity_key, instr(entity_key, ':') + 1), ':') + 1) = $4",
    );
    const PG_TARGET: &str = revision_keys_query!(
        postgres_rank_key,
        "",
        "split_part(entity_key, ':', 3) COLLATE \"C\" = $4",
    );

    let (key, sqlite_sql, pg_sql) = if let Some(target) = by_target {
        (target.as_str().to_owned(), SQLITE_TARGET, PG_TARGET)
    } else {
        (
            format!(
                "{}{KEY_SEPARATOR}{}{KEY_SEPARATOR}{}",
                after.0, after.1, after.2
            ),
            SQLITE_PAGE,
            PG_PAGE,
        )
    };
    let incarnation = scope.incarnation.as_bytes().as_slice();
    let end = cutoff.get() as i64;
    let space = scope.space_id.as_str();
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as::<_, (String,)>(sqlite_sql)
            .bind(space)
            .bind(incarnation)
            .bind(end)
            .bind(key)
            .bind(maximum)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_projection_rank_keys", err.to_string())),
        BackendConn::Postgres(conn) => sqlx::query_as::<_, (String,)>(pg_sql)
            .bind(space)
            .bind(incarnation)
            .bind(end)
            .bind(key)
            .bind(maximum)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| pg_read_error("pg_projection_rank_keys", err)),
    }
}

fn decode_rank_key(view: &str, key: &str, target: &str) -> Result<ProjectionRankKey, PortError> {
    Ok((
        NoteId::parse(view)?,
        ViewKey::parse(key)?,
        NoteId::parse(target)?,
    ))
}

pub const PROJECTION_RANKS_BATCH_PG_SQL: &str =
    "SELECT r.entity_key, r.rev_id, r.visibility_seq, r.metadata_msgpack
 FROM unnest($3::text[]) AS k(folded_key)
 CROSS JOIN LATERAL (
     SELECT entity_key, rev_id, visibility_seq, metadata_msgpack
     FROM revisions
     WHERE space_id = $1
       AND history_incarnation = $2
       AND entity_type = 'rank'
       AND replace(entity_key, ':', chr(31)) COLLATE \"C\" = k.folded_key COLLATE \"C\"
       AND visibility_seq > 0 AND visibility_seq <= $4
     ORDER BY visibility_seq DESC, space_seq DESC
     LIMIT 1
 ) r";

pub const PROJECTION_RANKS_BATCH_SQLITE_SQL: &str = "WITH picked(rev_id) AS MATERIALIZED (
     SELECT (
         SELECT rev_id
         FROM revisions INDEXED BY idx_revisions_projection_rank_key
         WHERE space_id = ?1
           AND history_incarnation = ?2
           AND entity_type = 'rank'
           AND replace(entity_key, ':', char(31)) = j.value
           AND visibility_seq > 0 AND visibility_seq <= ?4
         ORDER BY visibility_seq DESC, space_seq DESC
         LIMIT 1
     )
     FROM json_each(?3) j
 )
 SELECT r.entity_key, r.rev_id, r.visibility_seq, r.metadata_msgpack
 FROM picked p
 CROSS JOIN revisions r
 WHERE p.rev_id IS NOT NULL AND r.space_id = ?1 AND r.rev_id = p.rev_id";

async fn ranks_at_batch(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    cutoff: SpaceSeq,
    keys: Vec<ProjectionRankKey>,
) -> Result<Vec<ProjectionRank>, PortError> {
    if keys.is_empty() || cutoff == SpaceSeq::ZERO {
        return Ok(Vec::new());
    }
    // 1. Batch purge-fence check across every view and target note in one query.
    let mut check_notes = BTreeSet::new();
    for (view, _, target) in &keys {
        check_notes.insert(view.clone());
        check_notes.insert(target.clone());
    }
    let check_vec: Vec<NoteId> = check_notes.into_iter().collect();
    let fenced = purge_fenced_note_ids_tx(tx, &scope.space_id, &check_vec).await?;
    let live_keys: Vec<(ProjectionRankKey, String, String)> = keys
        .into_iter()
        .filter(|(view, _, target)| !fenced.contains(view) && !fenced.contains(target))
        .map(|key| {
            let entity = format!("{}:{}:{}", key.0, key.1, key.2);
            let folded = format!("{}{KEY_SEPARATOR}{}{KEY_SEPARATOR}{}", key.0, key.1, key.2);
            (key, entity, folded)
        })
        .collect();
    if live_keys.is_empty() {
        return Ok(Vec::new());
    }

    // 2. Batch latest rank revision per entity_key up to cutoff via O(K log N)
    //    per-key top-1 index seeks on `idx_revisions_projection_rank_key`.
    let mut latest_revs: HashMap<String, ProjectionRank> = HashMap::new();
    let space = scope.space_id.as_str();
    let incarnation = scope.incarnation.as_bytes().as_slice();
    let end = cutoff.get() as i64;
    let rev_rows: Vec<(String, String, i64, Vec<u8>)> = match tx {
        BackendConn::Postgres(conn) => {
            let folded_keys: Vec<&str> = live_keys.iter().map(|(_, _, f)| f.as_str()).collect();
            sqlx::query_as(PROJECTION_RANKS_BATCH_PG_SQL)
                .bind(space)
                .bind(incarnation)
                .bind(&folded_keys)
                .bind(end)
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| pg_read_error("pg_projection_ranks_batch", err))?
        }
        BackendConn::Sqlite(conn) => {
            let mut acc = Vec::new();
            for chunk in live_keys.chunks(200) {
                let folded_chunk: Vec<&str> = chunk.iter().map(|(_, _, f)| f.as_str()).collect();
                let encoded = serde_json::to_string(&folded_chunk).map_err(|err| {
                    internal_not_committed("encode_projection_ranks_batch", err.to_string())
                })?;
                let part: Vec<(String, String, i64, Vec<u8>)> =
                    sqlx::query_as(PROJECTION_RANKS_BATCH_SQLITE_SQL)
                        .bind(space)
                        .bind(incarnation)
                        .bind(&encoded)
                        .bind(end)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_projection_ranks_batch", err.to_string())
                        })?;
                acc.extend(part);
            }
            acc
        }
    };
    for (entity_key, rev, visible, meta) in rev_rows {
        let row = decode_rank(rev, visible, &meta)?;
        latest_revs.insert(entity_key, row);
    }

    // 3. Reassemble in exact original key order.
    let mut rows = Vec::with_capacity(live_keys.len());
    for (key, entity, _) in live_keys {
        if let Some(row) = latest_revs.remove(&entity) {
            if row.key() != key {
                return Err(corrupt("rank revision identity does not match its key"));
            }
            if !row.metadata.removed {
                rows.push(row);
            }
        }
    }
    Ok(rows)
}

pub(super) fn decode_rank(
    rev: String,
    visible: i64,
    bytes: &[u8],
) -> Result<ProjectionRank, PortError> {
    let RevisionMetadataPayload::Rank(metadata) = RevisionMetadataEnvelope::decode(bytes)?.payload
    else {
        return Err(corrupt("expected a rank revision"));
    };
    Ok(ProjectionRank {
        metadata,
        revision_id: RevisionId::parse(&rev)?,
        visibility_seq: i64_to_space_seq(visible)?,
    })
}
