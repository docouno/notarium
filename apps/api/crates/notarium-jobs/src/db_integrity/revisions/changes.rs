//! Every command occupies its whole range in the journal and owns at most one effect.
use super::*;
use notarium_canonical::{EFFECT_CODEC_V1, EffectEnvelopeV1};

pub(super) struct EffectSource {
    first: i64,
    last: i64,
    kind: Key,
}

impl EffectSource {
    fn check(&self, space: &str, body: &[u8]) -> Result<(), PortError> {
        shape::check(EFFECT_CODEC_V1, body)?;
        let effect = EffectEnvelopeV1::decode(body).map_err(|_| invalid_history())?;
        // Rotation rebinds commands and events but preserves the original
        // incarnation inside the immutable effect, just as on change reads.
        if effect.scope.space_id.as_str() != space
            || effect.command_range.first_seq.get() != self.first as u64
            || effect.command_range.last_seq.get() != self.last as u64
            || key(&[&effect.command_kind]) != self.kind
        {
            return Err(invalid_history());
        }
        Ok(())
    }
}

pub(super) fn sqlite(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    // Walk back from every nonzero Space tip. The predecessor is either in
    // this command or exactly the end of the preceding one. Both lookups
    // use unique keys, even for large or overlapping command ranges.
    let mut broken = db.prepare(
        "SELECT 1 FROM spaces s WHERE s.last_seq>0 AND NOT EXISTS (
             SELECT 1 FROM change_log l WHERE l.space_id=s.space_id AND l.space_seq=s.last_seq)
         UNION ALL
         SELECT 1 FROM change_log l
         LEFT JOIN change_commands c INDEXED BY uq_change_commands_last_seq
           ON c.space_id=l.space_id AND c.history_incarnation=l.history_incarnation
             AND c.last_seq=l.command_last_seq
         LEFT JOIN change_log p ON p.space_id=l.space_id AND p.space_seq=l.space_seq-1
         WHERE typeof(l.space_seq)<>'integer' OR c.command_id IS NOT l.command_id
            OR c.first_seq IS NOT l.command_first_seq OR c.payload_id IS NOT l.payload_id
            OR (l.space_seq>1 AND p.command_last_seq IS NOT
                CASE WHEN l.space_seq=l.command_first_seq THEN l.space_seq-1 ELSE l.command_last_seq END)
         LIMIT 1",
    ).map_err(sql_error)?;
    if broken.exists([]).map_err(sql_error)? {
        return Err(invalid_history());
    }

    // Check the reverse link and decode each referenced effect once per
    // command. An erased effect still has its original row and sequence.
    let mut commands = db
        .prepare(
            "SELECT s.space_id,c.first_seq,c.last_seq,c.command_kind,c.payload_id,
                l.space_seq IS NOT NULL,p.codec,p.created_seq,p.erased_by_purge,p.effect_msgpack
         FROM change_commands c
         LEFT JOIN spaces s ON s.space_id=c.space_id AND s.history_incarnation=c.history_incarnation
             AND c.last_seq<=s.last_seq
         LEFT JOIN change_log l ON l.space_id=c.space_id AND l.space_seq=c.last_seq
             AND l.command_last_seq=c.last_seq AND l.history_incarnation=c.history_incarnation
             AND l.command_id=c.command_id
         LEFT JOIN change_payloads p ON p.space_id=c.space_id AND p.payload_id=c.payload_id",
        )
        .map_err(sql_error)?;
    let mut rows = commands.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let text = |i: usize| {
            row.get_ref(i)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid_history())
        };
        let int = |i: usize| row.get::<_, i64>(i).map_err(sql_error);
        let space = text(0)?;
        let first = int(1)?;
        let last = int(2)?;
        if !row.get::<_, bool>(5).map_err(sql_error)? {
            return Err(invalid_history());
        }
        if sqlite_optional_text(row.get_ref(4).map_err(sql_error)?)?.is_some() {
            if text(6)? != EFFECT_CODEC_V1 || int(7)? != last {
                return Err(invalid_history());
            }
            if int(8)? == 0 {
                let body = row
                    .get_ref(9)
                    .map_err(sql_error)?
                    .as_blob()
                    .map_err(|_| invalid_history())?;
                EffectSource {
                    first,
                    last,
                    kind: key(&[text(3)?]),
                }
                .check(space, body)?;
            }
        }
    }
    Ok(())
}

impl SpaceCut {
    // The spool orders events by Space and sequence. A unique command
    // end fixes its start and identity for all events within the range.
    pub(super) fn event(&mut self, seq: i64, first: i64, last: i64) -> Result<(), PortError> {
        if self.logged.checked_add(1) != Some(seq)
            || (self.logged == self.command_end && first != seq)
            || (self.logged != self.command_end && self.command_end != last)
        {
            return Err(invalid_history());
        }
        self.logged = seq;
        self.command_end = last;
        Ok(())
    }
}

impl Partition<'_> {
    pub(super) fn check_change(
        &mut self,
        table: &str,
        row: &[PostgresSpoolValue],
    ) -> Result<(), PortError> {
        let (command, first, last, payload, flags) = match table {
            "change_commands" => (2, 3, 4, 6, PRESENT | EXACT),
            "change_log" => (3, 4, 5, 12, REQUIRED),
            "change_payloads" => {
                let space = string(&row[0])?;
                let id = key(&[space, string(&row[1])?]);
                if let Some(source) = self.history.effects.remove(&id) {
                    if string(&row[2])? != EFFECT_CODEC_V1 || int(&row[5])? != source.last {
                        return Err(invalid_history());
                    }
                    if int(&row[3])? == 0 {
                        source.check(space, bytes(&row[4])?)?;
                    }
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        let space = string(&row[0])?;
        let first = int(&row[first])?;
        let last = int(&row[last])?;
        let payload = optional(&row[payload])?;
        // History was checked against the Space in check_cut. Keep one
        // relation key for the command and all its events, including NULL.
        self.domain_key(
            "change_command",
            &[
                space,
                string(&row[command])?,
                &first.to_string(),
                &last.to_string(),
            ],
            &key(payload.as_slice()),
            flags,
        );
        if table == "change_commands"
            && let Some(payload) = payload
        {
            let id = key(&[space, payload]);
            if self.includes(&id) {
                let source = EffectSource {
                    first,
                    last,
                    kind: key(&[string(&row[5])?]),
                };
                if self.history.effects.insert(id, source).is_some() {
                    return Err(invalid_history());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_canonical::{EffectBodyV1, build_effect_payload_draft};
    use notarium_core::{
        ids::{HistoryIncarnation, SpaceId, SpaceSeq},
        model::HistoryScope,
        ports::CommandSeqRange,
    };

    #[test]
    fn sqlite_complete_ranges_survive_rotation_and_effect_erasure() {
        let db = trusted(true).unwrap();
        let space = SpaceId::from_bytes([1; 16]);
        let payload = build_effect_payload_draft(
            "p".into(),
            HistoryScope {
                space_id: space.clone(),
                incarnation: HistoryIncarnation::from_bytes([2; 16]),
            },
            CommandSeqRange::new(SpaceSeq::new(1).unwrap(), SpaceSeq::new(2).unwrap()).unwrap(),
            "bulk",
            EffectBodyV1::NoRelevantEffect,
            vec![],
        )
        .unwrap();
        db.execute(
            "INSERT INTO spaces VALUES (?1,zeroblob(16),'root','s','s','shared','owner','active',1,4,0,'{}',0,0)",
            [space.as_str()],
        ).unwrap();
        db.execute(
            "INSERT INTO change_payloads VALUES (?1,'p','effect_v1',0,?2,2)",
            params![space.as_str(), payload.effect_msgpack],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO change_commands SELECT space_id,history_incarnation,'a',1,2,'bulk','p',0 FROM spaces;
             INSERT INTO change_commands SELECT space_id,history_incarnation,'b',3,4,'bulk',NULL,0 FROM spaces;
             WITH seq(i) AS (VALUES(1),(2),(3),(4))
             INSERT INTO change_log SELECT space_id,i,history_incarnation,command_id,first_seq,last_seq,
                'folder','f','edit','r','active',NULL,payload_id,0 FROM change_commands
                JOIN seq ON i BETWEEN first_seq AND last_seq;",
        ).unwrap();
        let check = || sqlite(&db, &Cancellation::default());
        check().unwrap();
        for change in [
            "UPDATE change_commands SET first_seq=2 WHERE command_id='b';
             UPDATE change_log SET command_first_seq=2 WHERE command_id='b'",
            "INSERT INTO change_commands SELECT space_id,history_incarnation,'extra',1,1,'bulk',NULL,0 FROM spaces",
            "UPDATE change_log SET payload_id=NULL WHERE space_seq=1",
            "UPDATE change_commands SET command_kind='different' WHERE command_id='a'",
            "UPDATE change_payloads SET codec='receipt_detail_v1'",
            "UPDATE change_payloads SET created_seq=1",
            "UPDATE change_payloads SET effect_msgpack=x'C1'",
        ] {
            db.execute_batch("SAVEPOINT change").unwrap();
            db.execute_batch(change).unwrap();
            assert!(check().is_err(), "{change}");
            db.execute_batch("ROLLBACK TO change; RELEASE change")
                .unwrap();
        }
        db.execute_batch("UPDATE change_payloads SET erased_by_purge=1,effect_msgpack=NULL")
            .unwrap();
        check().unwrap();
    }

    #[test]
    fn spool_commands_cannot_overlap_or_skip_events() {
        let mut cut = SpaceCut {
            last_seq: 4,
            ..SpaceCut::default()
        };
        cut.event(1, 1, 2).unwrap();
        assert!(cut.event(2, 2, 4).is_err());
        assert!(cut.event(3, 3, 4).is_err());
        cut.event(2, 1, 2).unwrap();
        assert!(cut.event(3, 2, 4).is_err());
        cut.event(3, 3, 4).unwrap();
        assert!(!cut.valid());
        cut.event(4, 3, 4).unwrap();
        assert!(cut.valid());
    }
}
