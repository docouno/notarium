//! Every command occupies its whole range in the journal and owns at most one effect.
use super::*;
use notarium_canonical::{
    EFFECT_CODEC_V1, EffectBodyV1, EffectEnvelopeV1,
    changes::decode_change_event,
    peers::{MAX_JOB_WIRE_BYTES, verify_retained_job_payload},
};
use notarium_core::ids::JobId;

pub(super) struct EffectSource {
    first: i64,
    last: i64,
    kind: Key,
}

impl EffectSource {
    fn required_owners(
        &self,
        space: &str,
        body: &[u8],
    ) -> Result<impl Iterator<Item = NoteId>, PortError> {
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
        // A board can also own the effect through its view note.
        let notes = match effect.body {
            EffectBodyV1::Notes { notes } => notes,
            _ => Vec::new(),
        };
        Ok(notes.into_iter().map(|note| note.note_id))
    }
}

fn sqlite_text<'r>(row: &'r rusqlite::Row<'_>, column: usize) -> Result<&'r str, PortError> {
    row.get_ref(column)
        .map_err(sql_error)?
        .as_str()
        .map_err(|_| invalid_history())
}

// Job visibility resolves the retained input even for terminal jobs. Restore
// clears artifact pointers, results and claim ownership before publication.
fn check_job(
    id: &str,
    kind: &str,
    erased: bool,
    mask: i64,
    wire: Option<&[u8]>,
) -> Result<Vec<NoteId>, PortError> {
    JobId::parse(id).map_err(|_| invalid_history())?;
    verify_retained_job_payload(kind, erased, mask, wire, |body| {
        shape::check("content_job", body)
    })
}

fn sqlite_jobs(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    let mut owner = db
        .prepare(
            "SELECT 1 FROM payload_owners WHERE space_id=?1 AND payload_kind='content_job'
             AND payload_id=?2 AND note_id=?3",
        )
        .map_err(sql_error)?;
    // typeof reads only the record header, even for an oversized export.
    // Check erasure before the size projection can hide a non-NULL payload.
    let mut jobs = db
        .prepare(
            "SELECT space_id,job_id,job_kind,
           CASE WHEN payload_erased_by_purge=0 AND typeof(payload_msgpack)='blob'
             AND length(payload_msgpack)<=?1 THEN payload_msgpack END,
           payload_erased_by_purge,required_classes_mask,
           typeof(payload_msgpack)<>CASE payload_erased_by_purge WHEN 0 THEN 'blob' ELSE 'null' END
           OR typeof(lease_epoch)<>'integer' OR typeof(attempts)<>'integer'
           OR typeof(completed_units)<>'integer' OR typeof(total_units) NOT IN ('integer','null')
           OR typeof(created_seq)<>'integer'
         FROM content_jobs",
        )
        .map_err(sql_error)?;
    let mut rows = jobs.query([MAX_JOB_WIRE_BYTES as i64]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        if row.get::<_, bool>(6).map_err(sql_error)? {
            return Err(invalid_history());
        }
        let wire = match row.get_ref(3).map_err(sql_error)? {
            ValueRef::Null => None,
            ValueRef::Blob(bytes) => Some(bytes),
            _ => return Err(invalid_history()),
        };
        let space = sqlite_text(row, 0)?;
        let id = sqlite_text(row, 1)?;
        let mut notes = check_job(
            id,
            sqlite_text(row, 2)?,
            row.get::<_, i64>(4).map_err(sql_error)? != 0,
            row.get(5).map_err(sql_error)?,
            wire,
        )?;
        // The writer stores one owner per distinct selection. Reuse the
        // decoder's bounded vector for ordered point lookups.
        notes.sort_unstable();
        notes.dedup();
        for note in notes {
            check_cancelled(cancellation)?;
            if !owner
                .exists([space, id, note.as_str()])
                .map_err(sql_error)?
            {
                return Err(invalid_history());
            }
        }
    }
    Ok(())
}

pub(super) fn sqlite(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    sqlite_jobs(db, cancellation)?;
    // Walk back from every nonzero Space tip. The predecessor is either in
    // this command or exactly the end of the preceding one. Both lookups
    // use unique keys, even for large or overlapping command ranges.
    let mut missing_tip = db
        .prepare(
            "SELECT 1 FROM spaces s WHERE s.last_seq>0 AND NOT EXISTS (
             SELECT 1 FROM change_log l WHERE l.space_id=s.space_id AND l.space_seq=s.last_seq)",
        )
        .map_err(sql_error)?;
    if missing_tip.exists([]).map_err(sql_error)? {
        return Err(invalid_history());
    }

    let mut events = db.prepare(
        "SELECT l.entity_type,l.entity_id,l.op_kind,l.rev_id,l.lifecycle_state,l.doc_class,
            typeof(l.space_seq)<>'integer' OR typeof(l.command_first_seq)<>'integer'
            OR typeof(l.command_last_seq)<>'integer' OR c.command_id IS NOT l.command_id
            OR c.first_seq IS NOT l.command_first_seq OR c.payload_id IS NOT l.payload_id
            OR (l.space_seq>1 AND p.command_last_seq IS NOT
                CASE WHEN l.space_seq=l.command_first_seq THEN l.space_seq-1 ELSE l.command_last_seq END)
         FROM change_log l
         LEFT JOIN change_commands c INDEXED BY uq_change_commands_last_seq
           ON c.space_id=l.space_id AND c.history_incarnation=l.history_incarnation
             AND c.last_seq=l.command_last_seq
         LEFT JOIN change_log p ON p.space_id=l.space_id AND p.space_seq=l.space_seq-1",
    ).map_err(sql_error)?;
    let mut rows = events.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        if row.get::<_, bool>(6).map_err(sql_error)? {
            return Err(invalid_history());
        }
        decode_change_event(
            sqlite_text(row, 0)?,
            sqlite_text(row, 1)?,
            sqlite_text(row, 2)?,
            sqlite_text(row, 3)?,
            sqlite_text(row, 4)?,
            sqlite_optional_text(row.get_ref(5).map_err(sql_error)?)?,
        )
        .map_err(|_| invalid_history())?;
    }

    // Check the reverse link and decode each referenced effect once per
    // command. An erased effect still has its original row and sequence.
    let mut owner = db
        .prepare(
            "SELECT 1 FROM payload_owners WHERE space_id=?1 AND note_id=?2
            AND payload_kind='change_payload' AND payload_id=?3",
        )
        .map_err(sql_error)?;
    let mut referenced = 0_i64;
    let mut commands = db
        .prepare(
            "SELECT s.space_id,c.first_seq,c.last_seq,c.command_kind,c.payload_id,
                l.space_seq IS NOT NULL,p.codec,p.created_seq,p.erased_by_purge,p.effect_msgpack,c.command_id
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
        let int = |i: usize| row.get::<_, i64>(i).map_err(sql_error);
        let space = sqlite_text(row, 0)?;
        let first = int(1)?;
        let last = int(2)?;
        let kind = sqlite_text(row, 3)?;
        sqlite_text(row, 10)?;
        if !row.get::<_, bool>(5).map_err(sql_error)? {
            return Err(invalid_history());
        }
        if let Some(payload) = sqlite_optional_text(row.get_ref(4).map_err(sql_error)?)? {
            if sqlite_text(row, 6)? != EFFECT_CODEC_V1 || int(7)? != last {
                return Err(invalid_history());
            }
            referenced += 1;
            if int(8)? == 0 {
                let body = row
                    .get_ref(9)
                    .map_err(sql_error)?
                    .as_blob()
                    .map_err(|_| invalid_history())?;
                let source = EffectSource {
                    first,
                    last,
                    kind: key(&[kind]),
                };
                for note in source.required_owners(space, body)? {
                    if !owner
                        .exists([space, note.as_str(), payload])
                        .map_err(sql_error)?
                    {
                        return Err(invalid_history());
                    }
                }
            }
        }
    }
    // The Space and creation sequence fix exactly one command. A larger
    // count means an effect lost its command link and escaped owner checks.
    let stored: i64 = db
        .query_row(
            "SELECT count(*) FROM change_payloads WHERE codec=?1",
            [EFFECT_CODEC_V1],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if stored != referenced {
        return Err(invalid_history());
    }
    Ok(())
}

pub(super) fn check_event(row: &[PostgresSpoolValue]) -> Result<(), PortError> {
    decode_change_event(
        string(&row[6])?,
        string(&row[7])?,
        string(&row[8])?,
        string(&row[9])?,
        string(&row[10])?,
        optional(&row[11])?,
    )
    .map_err(|_| invalid_history())?;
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
            "content_jobs" => {
                let id = string(&row[1])?;
                let job = key(&[string(&row[0])?, id]);
                let kind = string(&row[2])?;
                let erased = int(&row[4])? != 0;
                // Owners precede jobs in the spool. Partition by individual
                // links because one selection can exceed the key budget.
                if self.includes(&job) || (kind == "export" && !erased) {
                    let wire = match &row[3] {
                        PostgresSpoolValue::Null if erased => None,
                        value => Some(bytes(value)?),
                    };
                    for note in check_job(id, kind, erased, int(&row[5])?, wire)? {
                        self.domain_key("job_owner", &[note.as_str()], &job, REQUIRED);
                        if self.full {
                            break;
                        }
                    }
                }
                return Ok(());
            }
            "change_payloads" => {
                let space = string(&row[0])?;
                let id = key(&[space, string(&row[1])?]);
                if !self.includes(&id) {
                    return Ok(());
                }
                if let Some(source) = self.history.effects.remove(&id) {
                    if string(&row[2])? != EFFECT_CODEC_V1 || int(&row[5])? != source.last {
                        return Err(invalid_history());
                    }
                    if int(&row[3])? == 0 {
                        for note in source.required_owners(space, bytes(&row[4])?)? {
                            self.history
                                .effect_owners
                                .insert((id, key(&[note.as_str()])));
                            if self.key_count() > MAX_KEYS_PER_PARTITION {
                                self.full = true;
                                break;
                            }
                        }
                    }
                } else if string(&row[2])? == EFFECT_CODEC_V1 {
                    return Err(invalid_history());
                }
                return Ok(());
            }
            "payload_owners" => {
                let kind = string(&row[1])?;
                if kind == "content_job" {
                    let job = key(&[string(&row[0])?, string(&row[2])?]);
                    self.domain_key("job_owner", &[string(&row[3])?], &job, PRESENT);
                }
                // Owners follow payloads in the spool. Keep requirements in
                // the payload partition even if the note hashes elsewhere.
                if !self.history.effect_owners.is_empty() && kind == "change_payload" {
                    let id = key(&[string(&row[0])?, string(&row[2])?]);
                    if self.includes(&id) {
                        self.history
                            .effect_owners
                            .remove(&(id, key(&[string(&row[3])?])));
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
    use notarium_canonical::{
        ChangedNoteSummaryV1, build_effect_payload_draft, writer::ChangePayloadDraft,
    };
    use notarium_core::{
        ids::{ContentDigest, HistoryIncarnation, SpaceId, SpaceSeq},
        model::HistoryScope,
        ports::CommandSeqRange,
    };

    fn board_effect(space: &SpaceId) -> ChangePayloadDraft {
        let notes = [3, 4]
            .into_iter()
            .map(|seed| ChangedNoteSummaryV1 {
                note_id: NoteId::from_bytes([seed; 16]),
                revision: RevisionId::from_bytes([seed; 16]),
                rank_version: ContentDigest::from_bytes([seed; 32]),
                lifecycle: Lifecycle::Active,
                doc_class: DocClass::UserDoc,
                changed_fields: BTreeMap::new(),
            })
            .collect();
        build_effect_payload_draft(
            "p".into(),
            HistoryScope {
                space_id: space.clone(),
                incarnation: HistoryIncarnation::from_bytes([2; 16]),
            },
            CommandSeqRange::new(SpaceSeq::new(1).unwrap(), SpaceSeq::new(2).unwrap()).unwrap(),
            "move_board_card",
            EffectBodyV1::Notes { notes },
            vec![NoteId::from_bytes([5; 16])],
        )
        .unwrap()
    }

    #[test]
    fn sqlite_complete_ranges_survive_rotation_and_effect_erasure() {
        let db = trusted(true).unwrap();
        let space = SpaceId::from_bytes([1; 16]);
        let payload = board_effect(&space);
        db.execute(
            "INSERT INTO spaces VALUES (?1,zeroblob(16),'root','s','s','shared','owner','active',1,4,0,'{}',0,0)",
            [space.as_str()],
        ).unwrap();
        db.execute(
            "INSERT INTO change_payloads VALUES (?1,'p','effect_v1',0,?2,2)",
            params![space.as_str(), payload.effect_msgpack],
        )
        .unwrap();
        for id in &payload.owner_note_ids {
            db.execute(
                "INSERT INTO payload_owners VALUES (?1,'change_payload','p',?2)",
                [space.as_str(), id.as_str()],
            )
            .unwrap();
        }
        db.execute_batch(
            "INSERT INTO change_commands SELECT space_id,history_incarnation,'a',1,2,'move_board_card','p',0 FROM spaces;
             INSERT INTO change_commands SELECT space_id,history_incarnation,'b',3,4,'bulk',NULL,0 FROM spaces;
             WITH seq(i) AS (VALUES(1),(2),(3),(4))
             INSERT INTO change_log SELECT space_id,i,history_incarnation,command_id,first_seq,last_seq,
                CASE i WHEN 3 THEN 'folder' WHEN 4 THEN 'job' ELSE 'note' END,
                'legacyItem01','edit','legacyRev001','active',NULL,payload_id,0 FROM change_commands
                JOIN seq ON i BETWEEN first_seq AND last_seq;",
        ).unwrap();
        let check = || sqlite(&db, &Cancellation::default());
        check().unwrap();
        for change in [
            "UPDATE change_commands SET first_seq=2 WHERE command_id='b';
             UPDATE change_log SET command_first_seq=2 WHERE command_id='b'",
            "INSERT INTO change_commands SELECT space_id,history_incarnation,'extra',1,1,'bulk',NULL,0 FROM spaces",
            "UPDATE change_log SET entity_id='' WHERE space_seq=1",
            "UPDATE change_log SET rev_id='' WHERE space_seq=4",
            "UPDATE change_log SET entity_id=CAST(entity_id AS BLOB) WHERE space_seq=3",
            "UPDATE change_log SET rev_id=CAST(x'FF' AS TEXT) WHERE space_seq=2",
            "UPDATE change_log SET payload_id=NULL WHERE space_seq=1",
            "UPDATE change_log SET payload_id=NULL; UPDATE change_commands SET payload_id=NULL",
            "UPDATE change_commands SET command_kind='different' WHERE command_id='a'",
            "UPDATE change_payloads SET codec='receipt_detail_v1'",
            "UPDATE change_payloads SET created_seq=1",
            "UPDATE change_payloads SET effect_msgpack=x'C1'",
            "UPDATE payload_owners SET payload_kind='command_receipt'
             WHERE note_id=(SELECT min(note_id) FROM payload_owners)",
            "DELETE FROM payload_owners WHERE note_id=(SELECT min(note_id) FROM payload_owners)",
        ] {
            db.execute_batch("SAVEPOINT change").unwrap();
            db.execute_batch(change).unwrap();
            assert!(check().is_err(), "{change}");
            db.execute_batch("ROLLBACK TO change; RELEASE change")
                .unwrap();
        }
        db.execute_batch(
            "UPDATE change_payloads SET erased_by_purge=1,effect_msgpack=NULL;
            DELETE FROM payload_owners",
        )
        .unwrap();
        check().unwrap();
    }

    #[test]
    fn sqlite_and_spool_check_retained_job_inputs_before_restore() {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};
        use notarium_canonical::codec::{MAX_MSGPACK_DECODE_BYTES, encode_msgpack};
        use serde_json::json;

        let db = trusted(true).unwrap();
        db.execute_batch(
            "INSERT INTO spaces VALUES ('legacySp0001',zeroblob(16),'root','s','s','shared','owner','active',1,1,0,'{}',0,0);
             INSERT INTO change_commands SELECT space_id,history_incarnation,'a',1,1,'create_job',NULL,0 FROM spaces;
             INSERT INTO change_log SELECT space_id,1,history_incarnation,'a',1,1,'job','legacyItem01',
               'create','legacyRev001','active',NULL,NULL,0 FROM spaces;",
        ).unwrap();
        const USER: i64 = 1;
        const ENCRYPTED: i64 = 2;
        const ALL: i64 = 31;
        let verify = |kind: &str,
                      erased: bool,
                      mask: i64,
                      wire: Option<&[u8]>,
                      owners: &[[&str; 4]],
                      valid: bool| {
            db.execute("DELETE FROM payload_owners", []).unwrap();
            for &owner in owners {
                db.execute("INSERT INTO payload_owners VALUES (?1,?2,?3,?4)", owner)
                    .unwrap();
            }
            // Neither invalid result bytes nor stale artifact pointers survive restore.
            db.execute(
                    "INSERT OR REPLACE INTO content_jobs
                 (space_id,job_id,job_kind,payload_msgpack,payload_erased_by_purge,required_classes_mask,state,
                  lease_epoch,artifacts_json,result_msgpack,created_seq,updated_seq)
                 VALUES ('legacySp0001','legacyItem01',?1,?2,?3,?4,'succeeded',1,'stale',x'C1',1,1)",
                    params![kind, wire, erased, mask],
                )
                .unwrap();
            let cancellation = Cancellation::default();
            db.pragma_update(None, "query_only", true).unwrap();
            assert_eq!(
                sqlite(&db, &cancellation).is_ok(),
                valid,
                "SQLite {kind} {erased} {mask}"
            );
            db.pragma_update(None, "query_only", false).unwrap();
            let row = [
                Text("legacySp0001".into()),
                Text("legacyItem01".into()),
                Text(kind.into()),
                wire.map_or(Null, |v| Bytes(v.to_vec())),
                Int(i64::from(erased)),
                Int(mask),
                Text("succeeded".into()),
                Null,
                Int(1),
                Null,
                Int(1),
                Int(0),
                Null,
                Text("stale".into()),
                Bytes(vec![0xc1]),
                Null,
                Int(1),
                Int(1),
                Null,
            ];
            let checked = Relations(BTreeMap::new()).verify(&cancellation, |keys| {
                if owners.len() > 1 && keys.bits < 2 {
                    keys.full = true;
                    return Ok(());
                }
                for &owner in owners {
                    keys.check_change("payload_owners", &owner.map(|s| Text(s.into())))?;
                }
                keys.check_change("content_jobs", &row)
            });
            assert_eq!(checked.is_ok(), valid, "spool {kind} {erased} {mask}");
        };
        let input = json!({"kind":"import","data":{"artifact":"legacyUpload"}});
        let plain = encode_msgpack(&input).unwrap();
        let invalid_id = encode_msgpack(&json!({"kind":"import","data":{"artifact":"?"}})).unwrap();
        verify("import", false, 0, Some(&plain), &[], true);
        verify("import", false, 0, None, &[], false);
        verify("import", false, 0, Some(&[0xc1]), &[], false);
        verify("import", false, 0, Some(&invalid_id), &[], false);
        verify("import", true, 0, None, &[], false);
        verify("backup", true, 0, None, &[], true);
        verify("reindex", true, 0, None, &[], true);
        verify("export", false, ALL, Some(&plain), &[], false);
        verify("export", false, ALL, None, &[], false);
        verify("export", true, 0, None, &[], false);
        verify("export", true, USER, None, &[], false);
        verify("export", true, ENCRYPTED, None, &[], true);
        db.execute("UPDATE content_jobs SET required_classes_mask=2.5", [])
            .unwrap();
        assert!(sqlite(&db, &Cancellation::default()).is_err());
        db.execute(
            "UPDATE content_jobs SET required_classes_mask=?1,payload_msgpack=0.1",
            [ENCRYPTED],
        )
        .unwrap();
        assert!(sqlite(&db, &Cancellation::default()).is_err());
        verify("export", true, ENCRYPTED, Some(&[]), &[], false);

        let delegate = |input: serde_json::Value| {
            let mut delegated = b"NJ2\0".to_vec();
            delegated.extend(encode_msgpack(&json!({
                "input": input,
                "delegation": {
                    "scope": {"space_id":"legacySp0001","incarnation":HistoryIncarnation::from_bytes([0;16])},
                    "principal":"legacyUser01","grant":"legacyGrnt01","role":"Owner",
                    "credential":{"kind":"trusted_none"},"read_classes":DocClass::all(),"write_classes":[]
                }
            })).unwrap());
            delegated
        };
        let mut delegated = delegate(input);
        verify("import", false, 0, Some(&delegated), &[], true);
        delegated.pop();
        verify("import", false, 0, Some(&delegated), &[], false);

        for encrypted in [false, true] {
            let whole = json!({"kind":"export_space","data":{"encrypted":encrypted}});
            for wire in [encode_msgpack(&whole).unwrap(), delegate(whole)] {
                verify("export", false, ALL, Some(&wire), &[], true);
                verify("export", false, 0, Some(&wire), &[], false);
                verify("export", false, ALL ^ USER, Some(&wire), &[], false);
            }
            let empty = encode_msgpack(
                &json!({"kind":"export","data":{"notes":[], "encrypted":encrypted}}),
            )
            .unwrap();
            verify("export", false, 0, Some(&empty), &[], !encrypted);
            verify("export", false, USER, Some(&empty), &[], !encrypted);
            verify("export", false, ENCRYPTED, Some(&empty), &[], true);
        }
        let selected = json!({"kind":"export","data":{
            "notes":["legacyNote01","legacyNote02","legacyNote01"], "encrypted":false
        }});
        let plain = encode_msgpack(&selected).unwrap();
        let delegated = delegate(selected.clone());
        let first = [
            "legacySp0001",
            "content_job",
            "legacyItem01",
            "legacyNote01",
        ];
        let second = [
            "legacySp0001",
            "content_job",
            "legacyItem01",
            "legacyNote02",
        ];
        for wire in [&plain, &delegated] {
            verify("export", false, USER, Some(wire), &[first, second], true);
            verify("export", false, 0, Some(wire), &[first, second], false);
            verify("export", false, USER, Some(wire), &[first], false);
            for (index, wrong) in [
                (0, "legacySp0002"),
                (1, "change_payload"),
                (2, "legacyItem02"),
            ] {
                let mut other = second;
                other[index] = wrong;
                verify("export", false, USER, Some(wire), &[first, other], false);
            }
        }
        let mut encrypted = selected;
        encrypted["data"]["encrypted"] = json!(true);
        for wire in [encode_msgpack(&encrypted).unwrap(), delegate(encrypted)] {
            verify("export", false, USER, Some(&wire), &[first, second], false);
            verify(
                "export",
                false,
                USER | ENCRYPTED,
                Some(&wire),
                &[first, second],
                true,
            );
        }
        // A purge removes the triggering owner. Other links can remain.
        verify("export", true, USER | ENCRYPTED, None, &[first], true);

        // A valid historical selection can contain more nodes than a revision.
        #[derive(serde::Serialize)]
        #[serde(tag = "kind", content = "data", rename_all = "snake_case")]
        enum LegacyJob {
            Export {
                notes: Vec<&'static str>,
                encrypted: bool,
            },
        }
        let selection = |len| {
            encode_msgpack(&LegacyJob::Export {
                notes: vec!["legacyNote01"; len],
                encrypted: false,
            })
            .unwrap()
        };
        let count = MAX_MSGPACK_DECODE_BYTES / 13;
        let large = selection(count - 10);
        assert!(large.len() <= MAX_MSGPACK_DECODE_BYTES);
        verify("export", false, USER, Some(&large), &[first], true);
        let oversized = selection(count);
        assert!(oversized.len() > MAX_JOB_WIRE_BYTES);
        verify("export", false, 0, Some(&oversized), &[], true);
        verify("export", true, ENCRYPTED, Some(&oversized), &[], false);
        verify("import", false, 0, Some(&oversized), &[], false);
    }

    #[test]
    fn spool_events_decode_the_page_fields_without_a_retained_revision() {
        use PostgresSpoolValue::{Bytes, Null, Text};

        let mut row = vec![Null; 12];
        row[6] = Text("job".into());
        row[7] = Text(JobId::from_bytes([1; 16]).into());
        row[8] = Text("edit".into());
        row[9] = Text(RevisionId::from_bytes([2; 16]).into());
        row[10] = Text("active".into());
        check_event(&row).unwrap();
        for (index, bad) in [
            (6, Text("note".into())),
            (7, Text(String::new())),
            (8, Text("complete_job".into())),
            (9, Text(JobId::from_bytes([1; 16]).into())),
            (10, Null),
            (11, Bytes(b"user-doc".to_vec())),
        ] {
            let mut changed = row.clone();
            changed[index] = bad;
            assert!(check_event(&changed).is_err(), "column {index}");
        }
    }

    #[test]
    fn spool_owners_are_required_in_the_effect_partition_only_until_erasure() {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};

        let space = SpaceId::from_bytes([1; 16]);
        let payload = board_effect(&space);
        let space = Text(space.into());
        let id = Text("p".into());
        let verify = |erased, owner_payload: &str| {
            Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                // Force the normal partition retry with a small fixture.
                if keys.bits < 2 {
                    keys.full = true;
                    return Ok(());
                }
                keys.check_change(
                    "change_commands",
                    &[
                        space.clone(),
                        Bytes(vec![0; 16]),
                        Text("cmd".into()),
                        Int(1),
                        Int(2),
                        Text("move_board_card".into()),
                        id.clone(),
                        Int(0),
                    ],
                )?;
                for seq in 1..=2 {
                    keys.check_change(
                        "change_log",
                        &[
                            space.clone(),
                            Int(seq),
                            Bytes(vec![0; 16]),
                            Text("cmd".into()),
                            Int(1),
                            Int(2),
                            Text("note".into()),
                            Text("legacyNote01".into()),
                            Text("move".into()),
                            Text("legacyRev001".into()),
                            Text("active".into()),
                            Null,
                            id.clone(),
                            Int(0),
                        ],
                    )?;
                }
                keys.check_change(
                    "change_payloads",
                    &[
                        space.clone(),
                        id.clone(),
                        Text(EFFECT_CODEC_V1.into()),
                        Int(i64::from(erased)),
                        if erased {
                            Null
                        } else {
                            Bytes(payload.effect_msgpack.clone())
                        },
                        Int(2),
                    ],
                )?;
                for note in &payload.owner_note_ids {
                    let owner = if *note == NoteId::from_bytes([4; 16]) {
                        Text(owner_payload.into())
                    } else {
                        id.clone()
                    };
                    keys.check_change(
                        "payload_owners",
                        &[
                            space.clone(),
                            Text("change_payload".into()),
                            owner,
                            Text(note.to_string()),
                        ],
                    )?;
                }
                Ok(())
            })
        };
        verify(false, "p").unwrap();
        assert!(verify(false, "other").is_err());
        verify(true, "other").unwrap();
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
