//! Only a direct append to a Keeper log can reset the inherited scope.
//! Consuming a queued message always copies the parent's anchor.

use super::*;
use notarium_canonical::chats::verify_chat_egress_scope;
use notarium_core::ids::SpaceId;

fn bad_anchor() -> PortError {
    invalid(ValidationReason::InvalidArchive)
}

pub(super) fn scope(
    space: &str,
    seq: i64,
    json: Option<&str>,
    anchor: Option<i64>,
    consume: bool,
) -> Result<(), PortError> {
    if json.is_some() != (anchor == Some(seq)) || (consume && json.is_some()) {
        return Err(bad_anchor());
    }
    if let Some(raw) = json {
        let space = SpaceId::parse(space).map_err(|_| bad_anchor())?;
        verify_chat_egress_scope(&space, raw).map_err(|_| bad_anchor())?;
    }
    Ok(())
}

pub(super) fn inherited(
    anchor: Option<i64>,
    parent: Option<i64>,
    reset: bool,
) -> Result<(), PortError> {
    let expected = if reset { None } else { parent };
    if anchor != expected {
        return Err(bad_anchor());
    }
    Ok(())
}

// The spool keeps only the anchor and a fixed-size witness of the run.
// A check may outlive the window if the child forks from an old entry.
#[derive(Clone, Copy, Default)]
pub(super) struct Anchor {
    run: Option<[u8; 32]>,
    pub(super) seq: Option<i64>,
}

impl Anchor {
    pub(super) fn new(run: Option<&str>, seq: Option<i64>) -> Self {
        Self {
            run: run.map(|id| revisions::key(&[id])),
            seq,
        }
    }

    pub(super) fn check(self, parent: Self, keeper_append: bool) -> Result<(), PortError> {
        inherited(
            self.seq,
            parent.seq,
            keeper_append && self.run != parent.run,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_integrity::tests::check_chat_spool;
    use notarium_canonical::codec::{ThreadRevisionMetadata, chat_thread_kind_to_db};
    use notarium_core::{
        ids::{ChatThreadId, ThreadEntrySeq},
        ports::{BranchEgressScope, ChatThreadKind, MAX_PROVIDER_SOURCE_SPACES},
    };

    fn chat_log(kind: ChatThreadKind) -> Connection {
        let db = trusted(true).unwrap();
        // A Keeper run change resets the anchor at 2. Two children establish new
        // scopes. The selected branch 3 -> 5 -> 6 retains 3 after redaction.
        let sys_scope = BranchEgressScope {
            system_ability: true,
            ..Default::default()
        };
        let sys_json = serde_json::to_string(&sys_scope).unwrap();
        let mut meta_scope = BranchEgressScope::default();
        meta_scope
            .space_metadata
            .insert(SpaceId::parse("legacySpace1").unwrap());
        let meta_json = serde_json::to_string(&meta_scope).unwrap();
        db.execute_batch(
            &format!(
                r#"INSERT INTO spaces VALUES
                 ('legacySpace1',zeroblob(16),'root','space','space','personal','legacyActor1','active',1,8,0,'{{}}',0,0);
               INSERT INTO chat_threads VALUES
                 ('legacySpace1',zeroblob(16),'legacyThread','keeper_log','legacyActor1',NULL,'Chat',
                  6,'legacyRev008',7,NULL,0,1,8,0,0,0,0,NULL,NULL);
               WITH entries(seq,parent,depth,kind,scope,anchor) AS (VALUES
                 (1,NULL,0,'model','{sys_json}',1),
                 (2,1,1,'model',NULL,NULL),
                 (3,2,2,'redacted','{meta_json}',3),
                 (4,2,2,'model','{sys_json}',4),
                 (5,3,3,'model',NULL,3),
                 (6,5,4,'model',NULL,3))
               INSERT INTO chat_entries
                 (space_id,thread_id,entry_seq,parent_seq,revision_id,kind,author_id,agent_run_id,
                  inline_text,referenced_notes_json,ext_space_tainted,is_chain_node,branch_depth,
                  created_space_seq,redacted_at_seq,branch_egress_json,egress_anchor_seq,human_origin)
               SELECT 'legacySpace1','legacyThread',seq,parent,'legacyEntry'||seq,kind,'legacyActor1',
                      CASE seq WHEN 1 THEN 'legacyRun001' ELSE 'legacyRun002' END,
                      CASE WHEN seq<>3 THEN 'message' END,'[]',0,1,depth,seq+1,
                      CASE WHEN seq=3 THEN 8 END,scope,anchor,0 FROM entries;"#
            ),
        )
        .unwrap();
        db.execute(
            "UPDATE chat_threads SET kind=?1",
            [chat_thread_kind_to_db(kind)],
        )
        .unwrap();
        for seq in 1_u32..=8 {
            let metadata = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(
                ThreadRevisionMetadata {
                    thread_id: ChatThreadId::parse("legacyThread").unwrap(),
                    kind,
                    owner_id: PrincipalId::parse("legacyActor1").unwrap(),
                    project_folder_id: None,
                    title: "Chat".into(),
                    head_leaf_seq: ThreadEntrySeq::new(u64::from((seq - 1).min(6))).unwrap(),
                    taint_mask: 0,
                },
            ))
            .encode()
            .unwrap();
            let parent = (seq > 1).then(|| format!("legacyRev00{}", seq - 1));
            db.execute(
                "INSERT INTO revisions
                   (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                    parent_rev_id,metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
                 VALUES ('legacySpace1',zeroblob(16),'legacyRev00'||?1,'thread','legacyThread',?1,?1,?2,?3,'legacyActor1',0,0)",
                params![seq, parent, metadata],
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
        let db = chat_log(ChatThreadKind::KeeperLog);
        let cancellation = Cancellation::default();
        let check = |valid, case: &str| {
            let local = check_sqlite_chat_entries(&db, &cancellation);
            assert_eq!(local.is_ok(), valid, "SQLite {case}: {local:?}");
            let spool = check_chat_spool(&db, &cancellation);
            assert_eq!(spool.is_ok(), valid, "PostgreSQL {case}: {spool:?}");
        };
        check(true, "inherited, redacted and reset anchors");
        let mut encrypted_scope = BranchEgressScope::default();
        encrypted_scope
            .notes
            .insert(notarium_core::ports::NoteEgressWitness {
                reference: notarium_core::model::NoteRef {
                    space_id: SpaceId::parse("legacySpace1").unwrap(),
                    note_id: notarium_core::ids::NoteId::parse("legacyNote01").unwrap(),
                },
                class: notarium_core::classes::DocClass::EncryptedNote,
                project: None,
            });
        let encrypted_sql = format!(
            "branch_egress_json='{}' WHERE entry_seq=3",
            serde_json::to_string(&encrypted_scope).unwrap()
        );
        let bad_space_sql = format!(
            "branch_egress_json='{}' WHERE entry_seq=4",
            serde_json::to_string(&BranchEgressScope::default())
                .unwrap()
                .replacen(r#""space_metadata":[]"#, r#""space_metadata":["bad"]"#, 1)
        );
        for change in [
            "branch_egress_json='{' WHERE entry_seq=3",
            bad_space_sql.as_str(),
            encrypted_sql.as_str(),
            "branch_egress_json=NULL WHERE entry_seq=4",
            "egress_anchor_seq=NULL WHERE entry_seq=4",
            "egress_anchor_seq=NULL WHERE entry_seq=6",
            "egress_anchor_seq=1 WHERE entry_seq=2",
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
        let empty_scope = serde_json::to_string(&BranchEgressScope::default()).unwrap();
        let mut raw = " ".repeat(BranchEgressScope::MAX_BYTES);
        raw.replace_range(..empty_scope.len(), &empty_scope);
        replace(&raw);
        check(true, "at the byte limit");
        raw.push(' ');
        replace(&raw);
        check(false, "one excess byte in otherwise valid JSON");
        replace("{}");
        check(false, "missing required fields in BranchEgressScope");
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
        db.execute(
            "UPDATE chat_entries SET branch_egress_json=CAST(x'ff' AS TEXT) WHERE entry_seq=3",
            [],
        )
        .unwrap();
        assert!(check_sqlite_chat_entries(&db, &cancellation).is_err());
        db.execute(
            "UPDATE chat_entries SET branch_egress_json=?1 WHERE entry_seq=3",
            [empty_scope.as_bytes()],
        )
        .unwrap();
        assert!(check_sqlite_chat_entries(&db, &cancellation).is_err());
    }

    #[test]
    fn only_a_direct_keeper_append_resets_the_scope_on_a_run_change() {
        for kind in [ChatThreadKind::Personal, ChatThreadKind::KeeperLog] {
            let db = chat_log(kind);
            let cancellation = Cancellation::default();
            let check = |valid, case: &str| {
                let local = revisions::sqlite(&db, &cancellation)
                    .and_then(|_| check_sqlite_chat_entries(&db, &cancellation));
                assert_eq!(local.is_ok(), valid, "SQLite {kind:?} {case}: {local:?}");
                let spool = check_chat_spool(&db, &cancellation);
                assert_eq!(
                    spool.is_ok(),
                    valid,
                    "PostgreSQL {kind:?} {case}: {spool:?}"
                );
            };
            check(kind == ChatThreadKind::KeeperLog, "direct reset");
            db.execute(
                "UPDATE chat_entries SET egress_anchor_seq=1 WHERE entry_seq=2",
                [],
            )
            .unwrap();
            check(kind == ChatThreadKind::Personal, "direct inheritance");
            db.execute_batch(
                "UPDATE change_commands SET command_kind='consume_chat_input' WHERE first_seq=3;
                 UPDATE chat_entries SET kind='human',human_origin=1 WHERE entry_seq=2;
                 INSERT INTO chat_pending_inputs VALUES
                   ('legacySpace1','legacyThread','legacyInput1',1,'legacyActor1','',NULL,1,
                    'legacyRun001',0,'consumed',2,2,NULL);",
            )
            .unwrap();
            check(true, "handoff across runs");
            db.execute(
                "UPDATE chat_entries SET egress_anchor_seq=NULL WHERE entry_seq=2",
                [],
            )
            .unwrap();
            check(false, "lost handoff anchor");
            let empty_scope = serde_json::to_string(&BranchEgressScope::default()).unwrap();
            db.execute(
                "UPDATE chat_entries SET egress_anchor_seq=2,branch_egress_json=?1 WHERE entry_seq=2",
                [empty_scope],
            )
            .unwrap();
            check(false, "handoff cannot introduce a new scope");
        }
    }
}
