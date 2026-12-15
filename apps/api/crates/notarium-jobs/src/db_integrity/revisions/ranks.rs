//! Projection reads use rank history, while card moves use the current overlays.
use super::*;
use notarium_canonical::codec::{RankRevisionMetadata, group_key_hex};

fn witness(
    group: &[u8],
    group_hex: &str,
    sort_rank: &str,
    revision: &str,
    (placement, actor, run): (&str, &str, Option<&str>),
    updated: i64,
) -> Key {
    let mut hash = blake3::Hasher::new();
    scalar(&mut hash, b'b', group);
    for field in [group_hex, sort_rank, revision, placement, actor] {
        scalar(&mut hash, b't', field.as_bytes());
    }
    if let Some(run) = run {
        scalar(&mut hash, b't', run.as_bytes());
    }
    scalar(&mut hash, b'i', &updated.to_be_bytes());
    *hash.finalize().as_bytes()
}

pub(super) fn expected(
    rev: &str,
    visibility: i64,
    rank: &RankRevisionMetadata,
) -> Result<Option<Key>, PortError> {
    if rank.removed {
        return Ok(None);
    }
    // The writer canonicalizes numeric group keys. PMA rebalancing can
    // preserve a placement made by a different actor in an earlier command.
    let (group, group_hex) = group_key_hex(&rank.group_key).map_err(|_| invalid_history())?;
    Ok(Some(witness(
        &group,
        &group_hex,
        &rank.sort_rank_lexo,
        rev,
        (
            rank.placement_revision.as_str(),
            rank.placement_actor_id.as_str(),
            rank.placement_run_id.as_ref().map(AgentRunId::as_str),
        ),
        visibility,
    )))
}

pub(super) fn postgres(row: &[PostgresSpoolValue]) -> Result<Key, PortError> {
    let row = SpoolRow(row);
    Ok(witness(
        row.bytes(const { col("view_rank_overlays", "group_key_msgpack") })?,
        row.text(const { col("view_rank_overlays", "group_key_hex") })?,
        row.text(const { col("view_rank_overlays", "sort_rank_lexo") })?,
        row.text(const { col("view_rank_overlays", "rank_rev_id") })?,
        (
            row.text(const { col("view_rank_overlays", "placement_revision") })?,
            row.text(const { col("view_rank_overlays", "placement_actor_id") })?,
            row.opt_text(const { col("view_rank_overlays", "placement_run_id") })?,
        ),
        row.int(const { col("view_rank_overlays", "updated_seq") })?,
    ))
}

pub(super) fn sqlite(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    // The projection index uses a separator below every ID byte, so its
    // keys follow overlay PK order even when an ID prefixes another ID.
    // The revision scan already checked one incarnation per Space.
    let mut history = db
        .prepare(
            "SELECT space_id,entity_key,visibility_seq,space_seq,rev_id,metadata_msgpack
         FROM revisions INDEXED BY idx_revisions_projection_rank_key WHERE entity_type='rank'
         ORDER BY space_id,history_incarnation,replace(entity_key,':',char(31)),
                  visibility_seq DESC,space_seq DESC",
        )
        .map_err(sql_error)?;
    let mut overlays = db.prepare(
        "SELECT space_id,view_note_id,view_key,target_note_id,group_key_msgpack,group_key_hex,
                sort_rank_lexo,rank_rev_id,placement_revision,placement_actor_id,placement_run_id,updated_seq
         FROM view_rank_overlays ORDER BY space_id,view_note_id,view_key,target_note_id",
    ).map_err(sql_error)?;
    let mut endpoint = db.prepare(
        "SELECT 1 FROM note_heads WHERE space_id=?1 AND note_id=?2 AND lifecycle_state<>'purged'",
    ).map_err(sql_error)?;
    let mut versions = history.query([]).map_err(sql_error)?;
    let mut heads = overlays.query([]).map_err(sql_error)?;
    let mut latest = None;
    while let Some(row) = versions.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let text = |index: usize| {
            row.get_ref(index)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid_history())
        };
        let space = text(0)?;
        let owner = text(1)?;
        let id = key(&[space, owner]);
        let order = (
            row.get::<_, i64>(2).map_err(sql_error)?,
            row.get::<_, i64>(3).map_err(sql_error)?,
        );
        if let Some((previous, first)) = latest
            && previous == id
        {
            if first == order {
                return Err(invalid_history());
            }
            continue;
        }
        latest = Some((id, order));
        let raw = row
            .get_ref(5)
            .map_err(sql_error)?
            .as_blob()
            .map_err(|_| invalid_history())?;
        let RevisionMetadataPayload::Rank(rank) = metadata("rank", owner, raw)? else {
            return Err(invalid_history());
        };
        for note in [&rank.view_note_id, &rank.target_note_id] {
            if !endpoint.exists([space, note.as_str()]).map_err(sql_error)? {
                return Err(invalid_history());
            }
        }
        let Some(expected) = expected(text(4)?, order.0, &rank)? else {
            continue;
        };
        let head = heads
            .next()
            .map_err(sql_error)?
            .ok_or_else(invalid_history)?;
        let value = |index: usize| head.get_ref(index).map_err(sql_error);
        let text = |index: usize| value(index)?.as_str().map_err(|_| invalid_history());
        let actual = witness(
            value(4)?.as_blob().map_err(|_| invalid_history())?,
            text(5)?,
            text(6)?,
            text(7)?,
            (text(8)?, text(9)?, sqlite_optional_text(value(10)?)?),
            head.get(11).map_err(sql_error)?,
        );
        if text(0)? != space
            || text(1)? != rank.view_note_id.as_str()
            || text(2)? != rank.view_key.as_str()
            || text(3)? != rank.target_note_id.as_str()
            || actual != expected
        {
            return Err(invalid_history());
        }
    }
    if heads.next().map_err(sql_error)?.is_some() {
        return Err(invalid_history());
    }
    Ok(())
}

#[test]
fn pma_preserves_placement_and_uses_the_canonical_numeric_group() {
    use PostgresSpoolValue::{Bytes, Int, Null, Text};
    use notarium_core::{
        ids::ViewKey,
        ports::GroupKey,
        value::{ExactNumber, ScalarValue},
    };

    let number = |n| GroupKey::Value(ScalarValue::Number(n));
    let rank = RankRevisionMetadata {
        view_note_id: NoteId::from_bytes([1; 16]),
        view_key: ViewKey::from_bytes([2; 16]),
        target_note_id: NoteId::from_bytes([3; 16]),
        group_key: number(ExactNumber::from_f64(1.0).unwrap()),
        sort_rank_lexo: "000000000007".into(),
        placement_revision: RevisionId::from_bytes([4; 16]),
        placement_actor_id: PrincipalId::from_bytes([5; 16]),
        placement_run_id: None,
        is_pma_normalization: true,
        removed: false,
    };
    let revision = RevisionId::from_bytes([6; 16]).to_string();
    let expected = expected(&revision, 9, &rank).unwrap().unwrap();
    let (group, hex) = group_key_hex(&number(1u64.into())).unwrap();
    let row = [
        Text("s".into()),
        Text(rank.view_note_id.to_string()),
        Text(rank.view_key.to_string()),
        Text(rank.target_note_id.to_string()),
        Bytes(group),
        Text(hex),
        Text(rank.sort_rank_lexo),
        Text(revision.clone()),
        Text(rank.placement_revision.to_string()),
        Text(rank.placement_actor_id.to_string()),
        Null,
        Int(9),
    ];
    assert_eq!(postgres(&row).unwrap(), expected);
    for (column, wrong) in [
        (4, Bytes(vec![0])),
        (5, Text("0".repeat(64))),
        (6, Text("000000000008".into())),
        (8, Text(revision)),
        (10, Text(AgentRunId::from_bytes([7; 16]).to_string())),
        (11, Int(8)),
    ] {
        let mut changed = row.clone();
        changed[column] = wrong;
        assert_ne!(postgres(&changed).unwrap(), expected, "column {column}");
    }
}
