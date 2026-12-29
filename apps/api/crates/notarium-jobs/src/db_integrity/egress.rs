//! Only a direct append to a Keeper log can reset the inherited scope.
//! Consuming a queued message always copies the parent's anchor.

use super::*;
use notarium_canonical::chats::verify_chat_egress_scope;
use notarium_core::{ids::SpaceId, ports::BranchEgressScope};

fn bad_anchor() -> PortError {
    invalid(ValidationReason::InvalidArchive)
}

pub(super) fn scope(
    space: &str,
    seq: i64,
    json: Option<&str>,
    anchor: Option<i64>,
    consume: bool,
    human_origin: i64,
    keeper: bool,
) -> Result<Option<BranchEgressScope>, PortError> {
    if json.is_some() != (anchor == Some(seq))
        || (consume && json.is_some())
        || (human_origin != 0 && json.is_some())
    {
        return Err(bad_anchor());
    }
    let Some(raw) = json else {
        return Ok(None);
    };
    let space = SpaceId::parse(space).map_err(|_| bad_anchor())?;
    let parsed = verify_chat_egress_scope(&space, raw).map_err(|_| bad_anchor())?;
    if keeper
        && parsed
            .class_scopes
            .iter()
            .any(|scope| scope.class == notarium_core::classes::DocClass::Skill)
    {
        return Err(bad_anchor());
    }
    Ok(Some(parsed))
}

pub(super) fn check_monotone(
    child: &BranchEgressScope,
    parent: &BranchEgressScope,
) -> Result<(), PortError> {
    if !child.covers(parent) {
        return Err(bad_anchor());
    }
    Ok(())
}

pub(super) fn decode_anchor_scope(space: &str, raw: &str) -> Result<BranchEgressScope, PortError> {
    let space = SpaceId::parse(space).map_err(|_| bad_anchor())?;
    verify_chat_egress_scope(&space, raw).map_err(|_| bad_anchor())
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

    pub(super) fn is_keeper_reset(self, parent: Self, keeper_append: bool) -> bool {
        keeper_append && self.run != parent.run
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_integrity::tests::check_chat_spool;
    use notarium_canonical::codec::{ThreadRevisionMetadata, chat_thread_kind_to_db};
    use notarium_core::{
        ids::{ChatThreadId, ThreadEntrySeq},
        ports::{
            BranchEgressScope, ChatThreadKind, ClassEgressScope, FolderEgressScope,
            MAX_PROVIDER_SOURCE_SPACES,
        },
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
        meta_scope.insert_folder_scope(FolderEgressScope {
            space_id: SpaceId::parse("sp_00000000000000000000000000000001").unwrap(),
            project: None,
        });
        let meta_json = serde_json::to_string(&meta_scope).unwrap();
        db.execute_batch(
            &format!(
                r#"INSERT INTO spaces VALUES
                 ('sp_00000000000000000000000000000001',zeroblob(16),'root','space','space','personal','principal_00000000000000000000000000000001','active',1,8,0,'{{}}',0,0);
               INSERT INTO chat_threads VALUES
                 ('sp_00000000000000000000000000000001',zeroblob(16),'thr_00000000000000000000000000000001','keeper_log','principal_00000000000000000000000000000001',NULL,'Chat',
                  6,'rev_00000000000000000000000000000008',7,NULL,0,1,8,0,0,0,0,NULL,NULL);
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
               SELECT 'sp_00000000000000000000000000000001','thr_00000000000000000000000000000001',seq,parent,printf('rev_%032x', 100 + seq),kind,'principal_00000000000000000000000000000001',
                      CASE seq WHEN 1 THEN 'run_00000000000000000000000000000001' ELSE 'run_00000000000000000000000000000002' END,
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
                    thread_id: ChatThreadId::parse("thr_00000000000000000000000000000001").unwrap(),
                    kind,
                    owner_id: PrincipalId::parse("principal_00000000000000000000000000000001")
                        .unwrap(),
                    project_folder_id: None,
                    title: "Chat".into(),
                    head_leaf_seq: ThreadEntrySeq::new(u64::from((seq - 1).min(6))).unwrap(),
                    taint_mask: 0,
                },
            ))
            .encode()
            .unwrap();
            let parent =
                (seq > 1).then(|| format!("rev_0000000000000000000000000000000{}", seq - 1));
            let rev_run = match seq {
                2 => Some("run_00000000000000000000000000000001"),
                3..=7 => Some("run_00000000000000000000000000000002"),
                _ => None,
            };
            db.execute(
                "INSERT INTO revisions
                   (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                    parent_rev_id,metadata_msgpack,actor_id,agent_run_id,created_at_sec,created_at_nsec)
                 VALUES ('sp_00000000000000000000000000000001',zeroblob(16),'rev_0000000000000000000000000000000'||?1,'thread','thr_00000000000000000000000000000001',?1,?1,?2,?3,'principal_00000000000000000000000000000001',?4,0,0)",
                params![seq, parent, metadata, rev_run],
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
                         ELSE 'edit' END,rev_id,'active',NULL,NULL,0,0 FROM revisions;",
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
        encrypted_scope.insert_class_scope(ClassEgressScope {
            space_id: SpaceId::parse("sp_00000000000000000000000000000001").unwrap(),
            project: None,
            class: notarium_core::classes::DocClass::EncryptedNote,
        });
        let encrypted_sql = format!(
            "branch_egress_json='{}' WHERE entry_seq=3",
            serde_json::to_string(&encrypted_scope).unwrap()
        );
        let bad_space_sql = format!(
            "branch_egress_json='{}' WHERE entry_seq=4",
            serde_json::to_string(&BranchEgressScope::default())
                .unwrap()
                .replacen(
                    r#""folder_scopes":[]"#,
                    r#""folder_scopes":[{"space_id":"bad","project":null}]"#,
                    1
                )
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
            scope.insert_folder_scope(FolderEgressScope {
                space_id: SpaceId::from_bytes([i as u8; 16]),
                project: None,
            });
        }
        replace(&serde_json::to_string(&scope).unwrap());
        check(true, "historical sources need no live records");
        scope.insert_folder_scope(FolderEgressScope {
            space_id: SpaceId::from_bytes([0; 16]),
            project: None,
        });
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
            let mut inherited_meta = BranchEgressScope {
                system_ability: true,
                ..Default::default()
            };
            inherited_meta.insert_folder_scope(FolderEgressScope {
                space_id: SpaceId::parse("sp_00000000000000000000000000000001").unwrap(),
                project: None,
            });
            let inherited_meta_json = serde_json::to_string(&inherited_meta).unwrap();
            db.execute(
                "UPDATE chat_entries SET egress_anchor_seq=1 WHERE entry_seq=2",
                [],
            )
            .unwrap();
            db.execute(
                "UPDATE chat_entries SET branch_egress_json=?1 WHERE entry_seq=3",
                [&inherited_meta_json],
            )
            .unwrap();
            check(kind == ChatThreadKind::Personal, "direct inheritance");
            db.execute_batch(
                "UPDATE change_commands SET command_kind='consume_chat_input' WHERE first_seq=3;
                 UPDATE chat_entries SET kind='human',human_origin=1 WHERE entry_seq=2;
                 INSERT INTO chat_pending_inputs VALUES
                   ('sp_00000000000000000000000000000001','thr_00000000000000000000000000000001','pending_00000000000000000000000000000001',1,'principal_00000000000000000000000000000001','',NULL,1,
                    'run_00000000000000000000000000000001',0,'consumed',2,2,NULL);",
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

    #[test]
    fn sqlite_and_spool_reject_human_origin_anchors_and_non_monotonic_scopes() {
        let db = chat_log(ChatThreadKind::Personal);
        let cancellation = Cancellation::default();
        // Make Personal thread valid first: entry 2 inherits entry 1's sys_scope,
        // entries 3 and 4 carry supersets of sys_scope.
        let mut superset_meta = BranchEgressScope {
            system_ability: true,
            ..Default::default()
        };
        superset_meta.insert_folder_scope(FolderEgressScope {
            space_id: SpaceId::parse("sp_00000000000000000000000000000001").unwrap(),
            project: None,
        });
        let superset_json = serde_json::to_string(&superset_meta).unwrap();
        let mut dropped_sys = BranchEgressScope::default();
        dropped_sys.insert_class_scope(ClassEgressScope {
            space_id: SpaceId::parse("sp_00000000000000000000000000000001").unwrap(),
            project: None,
            class: notarium_core::classes::DocClass::UserDoc,
        });
        let dropped_json = serde_json::to_string(&dropped_sys).unwrap();
        db.execute(
            "UPDATE chat_entries SET egress_anchor_seq=1 WHERE entry_seq=2",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE chat_entries SET branch_egress_json=?1 WHERE entry_seq=3",
            [&superset_json],
        )
        .unwrap();

        let check = |valid, case: &str| {
            let local = check_sqlite_chat_entries(&db, &cancellation);
            assert_eq!(local.is_ok(), valid, "SQLite {case}: {local:?}");
            let spool = check_chat_spool(&db, &cancellation);
            assert_eq!(spool.is_ok(), valid, "PostgreSQL {case}: {spool:?}");
        };
        check(true, "monotonic personal branch with superset own anchor");

        // 1. Tampering `human_origin = 1` on a redacted entry carrying `branch_egress_json`
        //    must fail closed in both SQLite and PG spool.
        db.execute_batch("SAVEPOINT sp_human").unwrap();
        db.execute(
            "UPDATE chat_entries SET human_origin=1 WHERE entry_seq=3",
            [],
        )
        .unwrap();
        check(false, "redacted anchor with human_origin=1");
        db.execute_batch("ROLLBACK TO sp_human; RELEASE sp_human")
            .unwrap();

        // 2. Child own anchor dropping parent's `system_ability` (indirectly inherited
        //    through entry 2 -> anchor 1) must fail closed in both SQLite and PG spool.
        db.execute_batch("SAVEPOINT sp_drop_indirect").unwrap();
        db.execute(
            "UPDATE chat_entries SET branch_egress_json=?1 WHERE entry_seq=3",
            [&dropped_json],
        )
        .unwrap();
        check(
            false,
            "child anchor dropping indirectly inherited parent scope",
        );
        db.execute_batch("ROLLBACK TO sp_drop_indirect; RELEASE sp_drop_indirect")
            .unwrap();

        // 3. Child own anchor at entry 5 dropping direct parent anchor 3's `space_metadata`
        //    must fail closed in both SQLite and PG spool.
        db.execute_batch("SAVEPOINT sp_drop_direct").unwrap();
        db.execute(
            "UPDATE chat_entries SET branch_egress_json=?1, egress_anchor_seq=5 WHERE entry_seq=5",
            [&dropped_json],
        )
        .unwrap();
        db.execute(
            "UPDATE chat_entries SET egress_anchor_seq=5 WHERE entry_seq=6",
            [],
        )
        .unwrap();
        check(false, "child anchor dropping direct parent scope");
        db.execute_batch("ROLLBACK TO sp_drop_direct; RELEASE sp_drop_direct")
            .unwrap();

        // 4. Positive control: child own anchor at entry 5 extending parent anchor 3
        //    with `class_scopes` succeeds in both SQLite and PG spool.
        let mut extended = superset_meta.clone();
        extended.insert_class_scope(ClassEgressScope {
            space_id: SpaceId::parse("sp_00000000000000000000000000000001").unwrap(),
            project: None,
            class: notarium_core::classes::DocClass::UserDoc,
        });
        let extended_json = serde_json::to_string(&extended).unwrap();
        db.execute(
            "UPDATE chat_entries SET branch_egress_json=?1, egress_anchor_seq=5 WHERE entry_seq=5",
            [&extended_json],
        )
        .unwrap();
        db.execute(
            "UPDATE chat_entries SET egress_anchor_seq=5 WHERE entry_seq=6",
            [],
        )
        .unwrap();
        check(true, "monotonic extension of direct parent scope");
    }

    #[test]
    fn sqlite_and_spool_reject_forged_keeper_run_reset_and_keeper_skill_scope() {
        let db = chat_log(ChatThreadKind::KeeperLog);
        let cancellation = Cancellation::default();
        let check = |valid, case: &str| {
            let local = revisions::sqlite(&db, &cancellation)
                .and_then(|_| check_sqlite_chat_entries(&db, &cancellation));
            assert_eq!(local.is_ok(), valid, "SQLite {case}: {local:?}");
            let spool = check_chat_spool(&db, &cancellation);
            assert_eq!(spool.is_ok(), valid, "PostgreSQL {case}: {spool:?}");
        };
        check(
            true,
            "baseline keeper log with legitimate run change at entry 2",
        );

        let stripped_json = serde_json::to_string(&BranchEgressScope::default()).unwrap();

        // 1. Forging `chat_entries.agent_run_id = NULL` on entry 5 (whose parent 3
        //    has run_...02 and whose thread revision keeps run_...02) to claim a
        //    Keeper reset and strip parent disclosures must fail on both backends.
        db.execute_batch("SAVEPOINT sp_null_run").unwrap();
        db.execute(
            "UPDATE chat_entries SET agent_run_id=NULL, branch_egress_json=?1, egress_anchor_seq=5 WHERE entry_seq=5",
            [&stripped_json],
        )
        .unwrap();
        db.execute(
            "UPDATE chat_entries SET egress_anchor_seq=5 WHERE entry_seq=6",
            [],
        )
        .unwrap();
        check(
            false,
            "keeper entry agent_run_id=NULL mismatched with revision",
        );
        db.execute_batch("ROLLBACK TO sp_null_run; RELEASE sp_null_run")
            .unwrap();

        // 2. Forging a distinct `agent_run_id = R3` on entry 5 while the thread
        //    revision still records `run_...02` must also fail on both backends.
        db.execute_batch("SAVEPOINT sp_forged_run").unwrap();
        db.execute(
            "UPDATE chat_entries SET agent_run_id='run_00000000000000000000000000000003', branch_egress_json=?1, egress_anchor_seq=5 WHERE entry_seq=5",
            [&stripped_json],
        )
        .unwrap();
        db.execute(
            "UPDATE chat_entries SET egress_anchor_seq=5 WHERE entry_seq=6",
            [],
        )
        .unwrap();
        check(
            false,
            "keeper entry forged agent_run_id mismatched with revision",
        );
        db.execute_batch("ROLLBACK TO sp_forged_run; RELEASE sp_forged_run")
            .unwrap();

        // 3. Clearing `agent_run_id = NULL` on BOTH `chat_entries` and `revisions`
        //    for a direct Keeper append must still fail (Keeper appends require a run).
        db.execute_batch("SAVEPOINT sp_both_null").unwrap();
        db.execute(
            "UPDATE chat_entries SET agent_run_id=NULL, branch_egress_json=?1, egress_anchor_seq=5 WHERE entry_seq=5",
            [&stripped_json],
        )
        .unwrap();
        db.execute(
            "UPDATE revisions SET agent_run_id=NULL WHERE space_seq=6",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE chat_entries SET egress_anchor_seq=5 WHERE entry_seq=6",
            [],
        )
        .unwrap();
        check(
            false,
            "direct keeper append with NULL run on both entry and revision",
        );
        db.execute_batch("ROLLBACK TO sp_both_null; RELEASE sp_both_null")
            .unwrap();

        // 4. Positive control: matching run change on BOTH `chat_entries` and
        //    `revisions` legitimately resets Keeper scope (updating child entry 6
        //    to the same new run so it inherits anchor 5).
        db.execute_batch("SAVEPOINT sp_legit_reset").unwrap();
        db.execute(
            "UPDATE chat_entries SET agent_run_id='run_00000000000000000000000000000003', branch_egress_json=?1, egress_anchor_seq=5 WHERE entry_seq=5",
            [&stripped_json],
        )
        .unwrap();
        db.execute(
            "UPDATE revisions SET agent_run_id='run_00000000000000000000000000000003' WHERE space_seq IN (6, 7)",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE chat_entries SET agent_run_id='run_00000000000000000000000000000003', egress_anchor_seq=5 WHERE entry_seq=6",
            [],
        )
        .unwrap();
        check(
            true,
            "legitimate keeper run change matching thread revision",
        );
        db.execute_batch("ROLLBACK TO sp_legit_reset; RELEASE sp_legit_reset")
            .unwrap();

        // 5. Keeper thread carrying coarse `class_scopes(Skill)` must fail closed.
        let mut skill_scope = BranchEgressScope::default();
        skill_scope.insert_class_scope(ClassEgressScope {
            space_id: SpaceId::parse("sp_00000000000000000000000000000001").unwrap(),
            project: None,
            class: notarium_core::classes::DocClass::Skill,
        });
        let skill_json = serde_json::to_string(&skill_scope).unwrap();
        db.execute_batch("SAVEPOINT sp_keeper_skill").unwrap();
        db.execute(
            "UPDATE chat_entries SET branch_egress_json=?1 WHERE entry_seq=3",
            [&skill_json],
        )
        .unwrap();
        check(false, "keeper thread with coarse class_scopes(Skill)");
        db.execute_batch("ROLLBACK TO sp_keeper_skill; RELEASE sp_keeper_skill")
            .unwrap();
    }
}
