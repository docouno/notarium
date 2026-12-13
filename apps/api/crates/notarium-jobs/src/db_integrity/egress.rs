//! A stored scope points to itself. An inherited anchor must match the
//! immediate parent's anchor, so a sibling cannot supply the scope. A new
//! Keeper run can start without an anchor even when its parent had one.

use super::*;
use notarium_canonical::chats::verify_chat_egress_scope;
use notarium_core::ids::SpaceId;

fn bad_anchor() -> PortError {
    invalid(ValidationReason::InvalidArchive)
}

fn scope(space: &str, seq: i64, json: Option<&str>, anchor: Option<i64>) -> Result<(), PortError> {
    if json.is_some() != (anchor == Some(seq)) {
        return Err(bad_anchor());
    }
    if let Some(raw) = json {
        let space = SpaceId::parse(space).map_err(|_| bad_anchor())?;
        verify_chat_egress_scope(&space, raw).map_err(|_| bad_anchor())?;
    }
    Ok(())
}

pub(super) fn sqlite(
    space: &str,
    seq: i64,
    json: Option<&str>,
    anchor: Option<i64>,
    parent_anchor: Option<i64>,
) -> Result<(), PortError> {
    scope(space, seq, json, anchor)?;
    if anchor.is_some() && anchor != Some(seq) && anchor != parent_anchor {
        return Err(bad_anchor());
    }
    Ok(())
}

impl Partition<'_> {
    pub(super) fn chat_egress(
        &mut self,
        (space, thread, seq): (&str, &str, i64),
        row: &[PostgresSpoolValue],
        check_scope: bool,
    ) -> Result<(), PortError> {
        use PostgresSpoolValue::{Int, Null, Text};

        let anchor = match &row[24] {
            Null => None,
            Int(n) => Some(*n),
            _ => return Err(bad_anchor()),
        };
        // Decode the JSON only in the thread's partition. The two sides of
        // each link meet independently in the parent's key partition.
        if check_scope {
            let json = match &row[23] {
                Null => None,
                Text(raw) => Some(raw.as_str()),
                _ => return Err(bad_anchor()),
            };
            scope(space, seq, json, anchor)?;
        }
        if let Some(anchor) = anchor {
            let mut record = |entry: i64, flag| {
                self.domain_key(
                    "chat_egress",
                    &[space, thread, &entry.to_string()],
                    &anchor.to_be_bytes(),
                    flag,
                );
            };
            record(seq, PRESENT);
            if anchor != seq {
                let Int(parent) = &row[3] else {
                    return Err(bad_anchor());
                };
                record(*parent, REQUIRED);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_integrity::tests::check_chat_spool;
    use notarium_canonical::codec::ThreadRevisionMetadata;
    use notarium_core::{
        ids::{ChatThreadId, ThreadEntrySeq},
        ports::{BranchEgressScope, ChatThreadKind, MAX_PROVIDER_SOURCE_SPACES},
    };

    fn keeper_log() -> Connection {
        let db = trusted(true).unwrap();
        // A run change resets the anchor at 2. Two children establish new
        // scopes. The selected branch 3 -> 5 -> 6 retains 3 after redaction.
        db.execute_batch(
            r#"INSERT INTO spaces VALUES
                 ('legacySpace1',zeroblob(16),'root','space','space','personal','legacyActor1','active',1,8,0,'{}',0,0);
               INSERT INTO chat_threads VALUES
                 ('legacySpace1',zeroblob(16),'legacyThread','keeper_log','legacyActor1',NULL,'Chat',
                  6,'legacyRev008',7,NULL,0,1,8,0,0,0,0,NULL,NULL);
               WITH entries(seq,parent,depth,kind,scope,anchor) AS (VALUES
                 (1,NULL,0,'model','{"system_ability":true}',1),
                 (2,1,1,'model',NULL,NULL),
                 (3,2,2,'redacted','{"space_metadata":["legacySpace1"]}',3),
                 (4,2,2,'model','{"system_ability":true}',4),
                 (5,3,3,'model',NULL,3),
                 (6,5,4,'model',NULL,3))
               INSERT INTO chat_entries
                 (space_id,thread_id,entry_seq,parent_seq,revision_id,kind,author_id,agent_run_id,
                  inline_text,referenced_notes_json,ext_space_tainted,is_chain_node,branch_depth,
                  created_space_seq,redacted_at_seq,branch_egress_json,egress_anchor_seq)
               SELECT 'legacySpace1','legacyThread',seq,parent,'legacyEntry'||seq,kind,'legacyActor1',
                      CASE seq WHEN 1 THEN 'legacyRun001' ELSE 'legacyRun002' END,
                      CASE WHEN seq<>3 THEN 'message' END,'[]',0,1,depth,seq+1,
                      CASE WHEN seq=3 THEN 8 END,scope,anchor FROM entries;"#,
        ).unwrap();
        for seq in 1_u32..=8 {
            let metadata = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(
                ThreadRevisionMetadata {
                    thread_id: ChatThreadId::parse("legacyThread").unwrap(),
                    kind: ChatThreadKind::KeeperLog,
                    owner_id: PrincipalId::parse("legacyActor1").unwrap(),
                    project_folder_id: None,
                    title: "Chat".into(),
                    head_leaf_seq: ThreadEntrySeq::new(u64::from((seq - 1).min(6))).unwrap(),
                    tainted: false,
                    taint_mask: 0,
                },
            ))
            .encode()
            .unwrap();
            db.execute(
                "INSERT INTO revisions
                   (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                    metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
                 VALUES ('legacySpace1',zeroblob(16),'legacyRev00'||?1,'thread','legacyThread',?1,?1,?2,'legacyActor1',0,0)",
                params![seq, metadata],
            ).unwrap();
        }
        db.execute_batch(
            "INSERT INTO change_commands
             SELECT space_id,history_incarnation,'c'||space_seq,space_seq,space_seq,
                    CASE space_seq WHEN 1 THEN 'create_chat' WHEN 8 THEN 'redact_chat_entry'
                         ELSE 'append_chat' END,NULL,0 FROM revisions;
             INSERT INTO change_log
             SELECT space_id,space_seq,history_incarnation,'c'||space_seq,space_seq,space_seq,
                    'thread',entity_key,CASE space_seq WHEN 1 THEN 'create' WHEN 8 THEN 'redact'
                         ELSE 'edit' END,rev_id,'active',NULL,NULL,0 FROM revisions;",
        )
        .unwrap();
        db
    }

    #[test]
    fn sqlite_and_spool_require_readable_anchors_on_the_same_branch() {
        let db = keeper_log();
        let cancellation = Cancellation::default();
        let check = |valid, case: &str| {
            let local = check_sqlite_chat_entries(&db, &cancellation);
            assert_eq!(local.is_ok(), valid, "SQLite {case}: {local:?}");
            let spool = check_chat_spool(&db, &cancellation);
            assert_eq!(spool.is_ok(), valid, "PostgreSQL {case}: {spool:?}");
        };
        check(true, "inherited, redacted and reset anchors");
        for change in [
            "branch_egress_json='{' WHERE entry_seq=3",
            r#"branch_egress_json='{"space_metadata":["bad"]}' WHERE entry_seq=4"#,
            r#"branch_egress_json='{"notes":[{"reference":{"space_id":"legacySpace1","note_id":"legacyNote01"},"class":"encrypted-note"}]}' WHERE entry_seq=3"#,
            "branch_egress_json=NULL WHERE entry_seq=4",
            "egress_anchor_seq=NULL WHERE entry_seq=4",
            "egress_anchor_seq=4 WHERE entry_seq=6",
            "egress_anchor_seq=5 WHERE entry_seq=6",
            "egress_anchor_seq=1 WHERE entry_seq=6",
        ] {
            db.execute_batch("SAVEPOINT change_anchor").unwrap();
            assert_eq!(
                db.execute(&format!("UPDATE chat_entries SET {change}"), [])
                    .unwrap(),
                1
            );
            check(false, change);
            db.execute_batch("ROLLBACK TO change_anchor; RELEASE change_anchor")
                .unwrap();
        }
        let replace = |raw: &str| {
            db.execute(
                "UPDATE chat_entries SET branch_egress_json=?1 WHERE entry_seq=3",
                [raw],
            )
            .unwrap();
        };
        let mut raw = " ".repeat(BranchEgressScope::MAX_BYTES);
        raw.replace_range(..2, "{}");
        replace(&raw);
        check(true, "at the byte limit");
        raw.push(' ');
        replace(&raw);
        check(false, "one excess byte in otherwise valid JSON");
        let mut scope = BranchEgressScope::default();
        for i in 1..MAX_PROVIDER_SOURCE_SPACES {
            scope
                .space_metadata
                .insert(SpaceId::from_bytes([i as u8; 16]));
        }
        replace(&serde_json::to_string(&scope).unwrap());
        check(true, "historical sources need no live records");
        scope.space_metadata.insert(SpaceId::from_bytes([0; 16]));
        replace(&serde_json::to_string(&scope).unwrap());
        check(false, "source limit includes the chat Space");
        for raw in ["CAST(x'ff' AS TEXT)", "x'7b7d'"] {
            db.execute(
                &format!("UPDATE chat_entries SET branch_egress_json={raw} WHERE entry_seq=3"),
                [],
            )
            .unwrap();
            assert!(check_sqlite_chat_entries(&db, &cancellation).is_err());
        }
    }
}
