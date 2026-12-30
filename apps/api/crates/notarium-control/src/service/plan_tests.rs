use super::{
    abilities::{ABILITY_MUTES_BY_OWNER_POSTGRES_SQL, ABILITY_MUTES_BY_OWNER_SQLITE_SQL},
    context_state::{
        selection::{
            BOOTSTRAP_FAVORITES_AFTER_POSTGRES_SQL, BOOTSTRAP_FAVORITES_AFTER_SQLITE_SQL,
            BOOTSTRAP_FAVORITES_FIRST_POSTGRES_SQL, BOOTSTRAP_FAVORITES_FIRST_SQLITE_SQL,
            BOOTSTRAP_SCOPE_PINS_POSTGRES_SQL, BOOTSTRAP_SCOPE_PINS_SQLITE_SQL,
            BOOTSTRAP_SCOPE_SETS_POSTGRES_SQL, BOOTSTRAP_SCOPE_SETS_SQLITE_SQL,
        },
        sets::{LIST_CONTEXT_SETS_PROJECT_POSTGRES_SQL, LIST_CONTEXT_SETS_PROJECT_SQLITE_SQL},
    },
    episodes::{SESSION_BY_OWNER_NAME_POSTGRES_SQL, SESSION_BY_OWNER_NAME_SQLITE_SQL},
    provider::{
        admission::{CALL_RUN_EPOCHS_POSTGRES_SQL, CALL_RUN_EPOCHS_SQLITE_SQL},
        inventory::{
            LIST_CREDENTIALS_POSTGRES_SQL, LIST_CREDENTIALS_SQLITE_SQL,
            LIST_RESOURCES_POSTGRES_SQL, LIST_RESOURCES_SQLITE_SQL, RESOURCE_VISIBLE_POSTGRES_SQL,
            RESOURCE_VISIBLE_SQLITE_SQL,
        },
        offers::{
            LIST_OFFERS_PROJECT_PINNED_POSTGRES_SQL, LIST_OFFERS_PROJECT_PINNED_SQLITE_SQL,
            LIST_OFFERS_SPACE_POSTGRES_SQL, LIST_OFFERS_SPACE_SQLITE_SQL,
        },
        selection::{
            NARROW_AUTH_ATTACHMENTS_PG, NARROW_AUTH_ATTACHMENTS_SQLITE,
            SEARCH_DEFAULT_PROJECT_POSTGRES_SQL, SEARCH_DEFAULT_PROJECT_SQLITE_SQL,
        },
    },
    schedules::queries::{
        DUE_SCHEDULES_POSTGRES_SQL, DUE_SCHEDULES_SQLITE_SQL, EXPIRED_SCHEDULE_RUNS_POSTGRES_SQL,
        EXPIRED_SCHEDULE_RUNS_SQLITE_SQL, LIST_SCHEDULES_LIVE_POSTGRES_SQL,
        LIST_SCHEDULES_LIVE_SQLITE_SQL, LIST_SCHEDULES_PROJECT_LIVE_POSTGRES_SQL,
        LIST_SCHEDULES_PROJECT_LIVE_SQLITE_SQL,
    },
    spaces::{WHOAMI_PROVIDER_POSTGRES_SQL, WHOAMI_PROVIDER_SQLITE_SQL},
    telemetry::{
        cleanup::{
            CLEANUP_FINISHED_AGENT_CALLS_POSTGRES_SQL, CLEANUP_FINISHED_AGENT_CALLS_SQLITE_SQL,
            CLEANUP_PENDING_AGENT_CALLS_POSTGRES_SQL, CLEANUP_PENDING_AGENT_CALLS_SQLITE_SQL,
            DELETE_CONTROL_COMMANDS_RETENTION_POSTGRES_SQL,
            DELETE_CONTROL_COMMANDS_RETENTION_SQLITE_SQL,
            DELETE_CONTROL_OPERATIONS_RETENTION_POSTGRES_SQL,
            DELETE_CONTROL_OPERATIONS_RETENTION_SQLITE_SQL,
            DELETE_SCHEDULE_RUNS_RETENTION_POSTGRES_SQL, DELETE_SCHEDULE_RUNS_RETENTION_SQLITE_SQL,
            DELETE_SCHEDULES_RETENTION_POSTGRES_SQL, DELETE_SCHEDULES_RETENTION_SQLITE_SQL,
            OLDEST_PENDING_REVOCATION_POSTGRES_SQL, OLDEST_PENDING_REVOCATION_SQLITE_SQL,
            OLDEST_SCHEDULE_RECEIPT_POSTGRES_SQL, OLDEST_SCHEDULE_RECEIPT_SQLITE_SQL,
        },
        queries::{LIST_AGENT_CALLS_POSTGRES_SQL, LIST_AGENT_CALLS_SQLITE_SQL},
    },
};
use crate::store::ControlStore;
use notarium_core::{
    epoch::DataRoot,
    ids::{
        AgentRunId, CredentialId, EpisodeId, NoteId, PrincipalId, ProviderResourceId, ScheduleId,
        SpaceId,
    },
};
use sqlx::{Connection, Row};
use std::path::PathBuf;

fn scratch() -> PathBuf {
    let base = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!(
        "control-tests/plan-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("v1")).unwrap();
    dir
}

fn check_plan(phase: &str, name: &str, expected_idx: &str, rows: &[sqlx::sqlite::SqliteRow]) {
    let joined = rows
        .iter()
        .map(|r| r.get::<String, _>(3))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains(expected_idx),
        "{phase} {name} must use {expected_idx}, got:\n{joined}"
    );
    assert!(
        !joined.contains("SCAN ") && !joined.contains("TEMP B-TREE") && !joined.contains("ANY("),
        "{phase} {name} must avoid table scans, temp B-trees, and skip-scans, got:\n{joined}"
    );
}

#[tokio::test]
async fn sqlite_hot_control_queries_use_indexes_before_and_after_analyze() {
    let root = scratch();
    let sqlite = ControlStore::sqlite(&DataRoot::new(&root)).await.unwrap();
    sqlite.close().await;
    let mut conn = sqlx::SqliteConnection::connect(&format!(
        "sqlite:{}",
        root.join("v1/control.sqlite").display()
    ))
    .await
    .unwrap();
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut conn)
        .await
        .unwrap();

    let partial: i64 = sqlx::query_scalar(
        "SELECT partial FROM pragma_index_list('control_commands') WHERE name='command_schedule_expiry'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(partial, 1, "only index committed schedule receipts");

    let first_uid = PrincipalId::from_bytes([0x10; 16]).to_string();
    let first_space = SpaceId::from_bytes([0x40; 16]).to_string();
    let first_run = AgentRunId::from_bytes([0x80; 16]).to_string();

    // Seed multi-tenant rows (> 200 schedule/run/call rows) so SQLite's
    // post-ANALYZE planner has realistic cardinality statistics.
    for u in 0..8u8 {
        let uid = PrincipalId::from_bytes([0x10 + u; 16]).to_string();
        sqlx::query(
            "INSERT INTO users(user_id,username,display_name,created_at) VALUES (?1,?2,?2,1)",
        )
        .bind(&uid)
        .bind(format!("user-{u}"))
        .execute(&mut conn)
        .await
        .unwrap();
        let cred_id = CredentialId::from_bytes([0x20 + u; 16]).to_string();
        sqlx::query(
            "INSERT INTO credentials(id,owner_id,name,kind,secret,injection,consent_epoch,runtime_epoch,revision,created_at,updated_at)
             VALUES (?1,?2,'k','provider-header-v1','cipher','header',1,1,1,1,1)",
        )
        .bind(&cred_id)
        .bind(&uid)
        .execute(&mut conn)
        .await
        .unwrap();
        let res_id = ProviderResourceId::from_bytes([0x30 + u; 16]).to_string();
        sqlx::query(
            "INSERT INTO provider_resources(id,owner_id,name,wire,base_url,headers,credential_id,consent_epoch,runtime_epoch,timeouts,revision)
             VALUES (?1,?2,?3,'openai','https://api.openai.com/v1','{}',?4,1,1,'{}',1)",
        )
        .bind(&res_id)
        .bind(&uid)
        .bind(format!("res-{u}"))
        .bind(&cred_id)
        .execute(&mut conn)
        .await
        .unwrap();
        let space_id = SpaceId::from_bytes([0x40 + u; 16]).to_string();
        for m in 0..4u8 {
            let (kind, dim) = if m == 0 {
                ("completion", None)
            } else {
                ("embedding", Some(64i64))
            };
            sqlx::query(
                "INSERT INTO provider_models(resource_id,model_id,wire_model_name,kind,tokenizer_profile,max_input,max_output,dimension,capabilities,revision)
                 VALUES (?1,?2,?3,?4,'conservative_v1',4096,1024,?5,'{}',1)",
            )
            .bind(&res_id)
            .bind(format!("mod_{u:02x}_{m:02x}"))
            .bind(format!("wire-{m}"))
            .bind(kind)
            .bind(dim)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO provider_attachments(id,resource_id,target_kind,target_owner,target_space,target_project,resource_epoch,credential_epoch,state,disclosure,expires_at,revision)
             VALUES (?1,?2,'personal',?3,?4,NULL,1,1,'approved','{}',NULL,1)",
        )
        .bind(format!("att_pers_{u:02x}"))
        .bind(&res_id)
        .bind(&uid)
        .bind(&space_id)
        .execute(&mut conn)
        .await
        .unwrap();
        let res_space_id = ProviderResourceId::from_bytes([0x38 + u; 16]).to_string();
        sqlx::query(
            "INSERT INTO provider_resources(id,owner_id,name,wire,base_url,headers,credential_id,consent_epoch,runtime_epoch,timeouts,revision)
             VALUES (?1,?2,?3,'openai','https://api.openai.com/v1','{}',?4,1,1,'{}',1)",
        )
        .bind(&res_space_id)
        .bind(&uid)
        .bind(format!("res-space-{u}"))
        .bind(&cred_id)
        .execute(&mut conn)
        .await
        .unwrap();
        for a in 0..6u8 {
            let att_id = format!("att_{u:02x}_{a:02x}");
            let state = if a % 2 == 0 { "approved" } else { "pending" };
            let (att_res_id, target_kind, target_project) = if a == 0 {
                (&res_space_id, "space", None)
            } else {
                (&res_id, "project", Some(format!("fld_{u:02x}_{a:02x}")))
            };
            sqlx::query(
                "INSERT INTO provider_attachments(id,resource_id,target_kind,target_owner,target_space,target_project,resource_epoch,credential_epoch,state,disclosure,expires_at,revision)
                 VALUES (?1,?2,?3,NULL,?4,?5,1,1,?6,'{}',NULL,1)",
            )
            .bind(&att_id)
            .bind(att_res_id)
            .bind(target_kind)
            .bind(&space_id)
            .bind(target_project)
            .bind(state)
            .execute(&mut conn)
            .await
            .unwrap();
            if a > 0 {
                sqlx::query(
                    "INSERT INTO provider_preferences(owner_id,scope_kind,scope_id,model_kind,resource_id,model_id,revision)
                     VALUES (?1,'project',?2,'embedding',?3,?4,1)",
                )
                .bind(&uid)
                .bind(format!("{space_id}:fld_{u:02x}_{a:02x}"))
                .bind(&res_id)
                .bind(format!("mod_{u:02x}_01"))
                .execute(&mut conn)
                .await
                .unwrap();
            }
        }
        for e in 0..16u8 {
            let ep_id =
                EpisodeId::from_bytes([0x60 + u, e, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
                    .to_string();
            let name = format!("daily-{e}");
            sqlx::query(
                "INSERT INTO agent_sessions(session_id,owner_id,name,updated_at)
                 VALUES (?1,?2,?3,?4)",
            )
            .bind(&ep_id)
            .bind(&uid)
            .bind(&name)
            .bind(100 + i64::from(e))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for s in 0..32u8 {
            let sched_id =
                ScheduleId::from_bytes([0x70 + u, s, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
                    .to_string();
            let deleted_at = (s >= 16).then_some(500 + i64::from(s));
            let (title, init_prompt) = if deleted_at.is_some() {
                ("", "")
            } else {
                ("k", "p")
            };
            let next_slot = (s < 16).then_some(1000 + i64::from(s));
            let proj_folder = (s < 8).then(|| format!("fld_{u:02x}_01"));
            sqlx::query(
                "INSERT INTO agent_schedules(schedule_id,owner_id,space_id,project_folder_id,title,init_prompt,cron_expr,timezone,approved_role,paused_reason,write_class_mask,budgets,misfire_policy,next_slot_utc_ms,deleted_at,config_revision,revision,created_at,updated_at)
                 VALUES (?1,?2,?3,?8,?4,?5,'0 * * * *','UTC','r',NULL,1,'{}','coalesce_latest',?6,?7,1,1,1,1)",
            )
            .bind(&sched_id)
            .bind(&uid)
            .bind(&space_id)
            .bind(title)
            .bind(init_prompt)
            .bind(next_slot)
            .bind(deleted_at)
            .bind(proj_folder)
            .execute(&mut conn)
            .await
            .unwrap();
            for r in 0..4u8 {
                let run_id =
                    AgentRunId::from_bytes([0x80 + u, s, r, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
                        .to_string();
                let (status, finished_at) = match r {
                    0 => ("claimed", None),
                    1 => ("running", None),
                    2 => ("succeeded", Some(2000 + i64::from(s))),
                    _ => ("failed", Some(2100 + i64::from(s))),
                };
                sqlx::query(
                    "INSERT INTO agent_schedule_runs(run_id,schedule_id,slot_utc_ms,lease_epoch,claim_request_hash,claimed_schedule_revision,reserved_next_slot,keeper_log_id,status,started_at,finished_at,owner_auth_version,config_revision,admission_epoch,history_scope,expires_at)
                     VALUES (?1,?2,?3,1,?4,1,NULL,'thr_plan',?5,10,?6,0,1,0,'scope',5000)",
                )
                .bind(&run_id)
                .bind(&sched_id)
                .bind(100 + i64::from(r))
                .bind(&[0xAAu8; 32][..])
                .bind(status)
                .bind(finished_at)
                .execute(&mut conn)
                .await
                .unwrap();
            }
        }
        for c in 0..32u8 {
            let call_id = format!("call_{u:02x}_{c:02x}");
            let run_id = AgentRunId::from_bytes([0x80 + (c % 4); 16]).to_string();
            sqlx::query(
                "INSERT INTO provider_call_log(call_id,owner_id,principal,run_id,scope_id,intent_key,request_hash,resource_id,credential_id,policy_epochs,participating_spaces,model_id,reserved_tokens,bucket_keys,delivery_state,outcome,usage_source,input_tokens,output_tokens,diagnostic,dispatch_owner,created_at,settled_at)
                 VALUES (?1,?2,?2,?3,'sc',?4,?5,?6,?7,'{}','[]',NULL,1,'[]','settled','completed','exact',1,1,NULL,NULL,10,20)",
            )
            .bind(&call_id)
            .bind(&uid)
            .bind(&run_id)
            .bind(format!("ik_{u:02x}_{c:02x}"))
            .bind(&[0xBBu8; 32][..])
            .bind(&res_id)
            .bind(&cred_id)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for a in 0..16u8 {
            let note_id =
                NoteId::from_bytes([0x90 + u, a, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
                    .to_string();
            let key = format!("note:{space_id}:{note_id}");
            sqlx::query(
                "INSERT OR IGNORE INTO ability_mutes(owner_id,ability_id,muted_at)
                 VALUES (?1,?2,1)",
            )
            .bind(&uid)
            .bind(&key)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for f in 0..32u8 {
            let kind = if f % 2 == 0 { "note" } else { "folder" };
            let eid = format!("ent_{u:02x}_{f:02x}");
            sqlx::query(
                "INSERT INTO favorites(owner_id,space_id,entity_kind,entity_id,rank,created_at)
                 VALUES (?1,?2,?3,?4,?5,1)",
            )
            .bind(&uid)
            .bind(&space_id)
            .bind(kind)
            .bind(&eid)
            .bind(i64::from(f))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for p in 0..16u8 {
            let nid = format!("nt_{u:02x}_{p:02x}");
            sqlx::query(
                "INSERT INTO context_scope_pins(owner_id,target_kind,target_id,target_space,note_space,note_id,revision,created_at)
                 VALUES (?1,'space',?2,?2,?2,?3,1,1)",
            )
            .bind(&uid)
            .bind(&space_id)
            .bind(&nid)
            .execute(&mut conn)
            .await
            .unwrap();
            let set_id = format!("set_{u:02x}_{p:02x}");
            sqlx::query(
                "INSERT INTO context_sets(set_id,owner_id,home_space,name,note_refs,revision,created_at)
                 VALUES (?1,?2,?3,'bundle','[]',1,1)",
            )
            .bind(&set_id)
            .bind(&uid)
            .bind(&space_id)
            .execute(&mut conn)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO context_set_attachments(set_id,target_kind,target_id,target_space,owner_id,revision)
                 VALUES (?1,'space',?2,?2,?3,1)",
            )
            .bind(&set_id)
            .bind(&space_id)
            .bind(&uid)
            .execute(&mut conn)
            .await
            .unwrap();
            let note_ref_json = format!(r#"{{"space_id":"{space_id}","note_id":"{nid}"}}"#);
            sqlx::query(
                "INSERT INTO context_order(owner_id,target_kind,target_id,target_space,entry_kind,entry_ref,rank,revision)
                 VALUES (?1,'space',?2,?2,'note',?3,?4,1)",
            )
            .bind(&uid)
            .bind(&space_id)
            .bind(&note_ref_json)
            .bind(i64::from(p))
            .execute(&mut conn)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO context_order(owner_id,target_kind,target_id,target_space,entry_kind,entry_ref,rank,revision)
                 VALUES (?1,'space',?2,?2,'set',?3,?4,1)",
            )
            .bind(&uid)
            .bind(&space_id)
            .bind(&set_id)
            .bind(i64::from(p) + 100)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT OR IGNORE INTO space_admission(space_id,state,admission_epoch,revision)
             VALUES (?1,'active',1,1)",
        )
        .bind(&space_id)
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT OR IGNORE INTO space_members(space_id,user_id,role,admission,revision,created_at)
             VALUES (?1,?2,'owner','active',1,1)",
        )
        .bind(&space_id)
        .bind(&uid)
        .execute(&mut conn)
        .await
        .unwrap();
        for c in 0..32u8 {
            let ac_id = format!("ac_{u:02x}_{c:02x}");
            let started = 1000 + i64::from(u) * 100 + i64::from(c);
            let finished = (c < 20).then_some(started + 50);
            sqlx::query(
                "INSERT INTO agent_calls(call_id,owner_id,principal,agent,transport,request_id,episode_id,tool,effect,domain,started_at,finished_at,duration_ms,outcome,reason,input_bytes,output_bytes,summaries,fingerprint,projection_version,redacted,truncated,detail_capture_failed)
                 VALUES (?1,?2,?2,NULL,'mcp',?1,NULL,'search','read','notes',?3,?4,50,'succeeded',NULL,10,10,'{}',?5,1,0,0,0)",
            )
            .bind(&ac_id)
            .bind(&uid)
            .bind(started)
            .bind(finished)
            .bind(&[0xCCu8; 32][..])
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for c in 0..32u8 {
            let op_id = format!("request_{u:02x}{c:02x}0000000000000000000000000000");
            let op_state = if u == 0 && c == 0 {
                "pending"
            } else if u == 0 && c == 1 {
                "canonical"
            } else {
                "committed"
            };
            sqlx::query(
                "INSERT INTO control_operations(operation_id,command_key,kind,target_space,state,payload_hash,payload,canonical_receipt,next_action,updated_at)
                 VALUES (?1,?1,'create-space',?2,?3,?4,'{}',NULL,'done',?5)",
            )
            .bind(&op_id)
            .bind(&space_id)
            .bind(op_state)
            .bind(&[0xDDu8; 32][..])
            .bind(1000 + i64::from(u) * 100 + i64::from(c))
            .execute(&mut conn)
            .await
            .unwrap();
            let linked_op = (c < 4).then_some(op_id.as_str());
            let target = if linked_op.is_some() {
                "create-space"
            } else {
                "update-schedule"
            };
            sqlx::query(
                "INSERT INTO control_commands(owner,actor,command_key,request_hash,target,expected,result_revision,state,safe_result,operation_id,expires_at)
                 VALUES (?1,?1,?2,?3,?4,0,1,'committed','{}',?5,?6)",
            )
            .bind(&uid)
            .bind(format!("cmd_{u:02x}{c:02x}0000000000000000000000000000"))
            .bind(&[0xEEu8; 32][..])
            .bind(target)
            .bind(linked_op)
            .bind(1000 + i64::from(u) * 100 + i64::from(c))
            .execute(&mut conn)
            .await
            .unwrap();
            let delivered = (!(u == 0 && c == 0)).then_some(2000 + i64::from(c));
            sqlx::query(
                "INSERT INTO revocation_events(event_id,selector,reason,authority_version,committed_at,delivered_at,attempts)
                 VALUES (?1,'{}','space-closed',1,?2,?3,0)",
            )
            .bind(format!("rev_{u:02x}_{c:02x}"))
            .bind(1000 + i64::from(u) * 100 + i64::from(c))
            .bind(delivered)
            .execute(&mut conn)
            .await
            .unwrap();
        }
    }

    for phase in ["pre-ANALYZE", "post-ANALYZE"] {
        if phase == "post-ANALYZE" {
            sqlx::query("ANALYZE").execute(&mut conn).await.unwrap();
        }
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {DUE_SCHEDULES_SQLITE_SQL}"
        )))
        .bind(9999i64)
        .bind(i64::MIN)
        .bind("")
        .bind(65i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(phase, "schedule_due", "USING INDEX schedule_due", &rows);

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {EXPIRED_SCHEDULE_RUNS_SQLITE_SQL}"
        )))
        .bind(9999i64)
        .bind(i64::MIN)
        .bind("")
        .bind(65i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "schedule_expired_run",
            "USING INDEX schedule_expired_run",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {DELETE_SCHEDULES_RETENTION_SQLITE_SQL}"
        )))
        .bind(9999i64)
        .bind(200i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "schedule_deleted",
            "USING COVERING INDEX schedule_deleted",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {DELETE_SCHEDULE_RUNS_RETENTION_SQLITE_SQL}"
        )))
        .bind(9999i64)
        .bind(200i64)
        .bind(2 * 86_400_000i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "schedule_run_retention",
            "USING INDEX schedule_run_retention",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {SESSION_BY_OWNER_NAME_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .bind("daily-0")
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "session_owner_name",
            "USING INDEX session_owner_name",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_OFFERS_SPACE_SQLITE_SQL}"
        )))
        .bind(&first_space)
        .bind("fld_00_02")
        .bind("")
        .bind(1i64)
        .bind(65i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "list_offers_space",
            "USING INDEX attachment_target_approved_id",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_OFFERS_PROJECT_PINNED_SQLITE_SQL}"
        )))
        .bind(&first_space)
        .bind("fld_00_02")
        .bind("")
        .bind(1i64)
        .bind(65i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "list_offers_project_pinned",
            "USING INDEX attachment_target_project_approved_id",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_CREDENTIALS_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .bind("")
        .bind(65i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "list_credentials",
            "USING INDEX credentials_owner_id",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_RESOURCES_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .bind("")
        .bind(65i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "list_resources",
            "USING INDEX provider_resources_owner_id",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {CALL_RUN_EPOCHS_SQLITE_SQL}"
        )))
        .bind(&first_run)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(phase, "call_run", "USING INDEX call_run", &rows);

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {ABILITY_MUTES_BY_OWNER_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "ability_mutes_by_owner",
            "USING COVERING INDEX sqlite_autoindex_ability_mutes_1",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {BOOTSTRAP_FAVORITES_FIRST_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .bind(32i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "bootstrap_favorites_first",
            "USING COVERING INDEX favorite_note_order",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {BOOTSTRAP_FAVORITES_AFTER_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .bind(4i64)
        .bind(&first_space)
        .bind("ent_00_04")
        .bind(32i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "bootstrap_favorites_after",
            "USING COVERING INDEX favorite_note_order",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {BOOTSTRAP_SCOPE_PINS_SQLITE_SQL}"
        )))
        .bind("space")
        .bind(&first_space)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "bootstrap_scope_pins_pin",
            "USING COVERING INDEX context_pin_target",
            &rows,
        );
        check_plan(
            phase,
            "bootstrap_scope_pins_order",
            "USING COVERING INDEX context_order_lookup",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {BOOTSTRAP_SCOPE_SETS_SQLITE_SQL}"
        )))
        .bind("space")
        .bind(&first_space)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "bootstrap_scope_sets_att",
            "USING INDEX context_attachment_target",
            &rows,
        );
        check_plan(
            phase,
            "bootstrap_scope_sets_order",
            "USING COVERING INDEX context_order_lookup",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {}",
            include_str!("context_state/entries.sqlite.sql")
        )))
        .bind("space")
        .bind(&first_space)
        .bind(0i64)
        .bind("")
        .bind("")
        .bind("")
        .bind(32i64)
        .bind(format!("|{first_space}|"))
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let entry_details: Vec<String> = rows.iter().map(|r| r.get::<String, _>(3)).collect();
        let entry_joined = entry_details.join("\n");
        for expected in [
            "SEARCH a USING INDEX context_attachment_target",
            "SEARCH s USING INDEX sqlite_autoindex_context_sets_1",
            "SEARCH p USING COVERING INDEX context_pin_target",
            "SEARCH o USING COVERING INDEX context_order_lookup",
        ] {
            assert!(
                entry_joined.contains(expected),
                "{phase} context_entries must include `{expected}`, got:\n{entry_joined}"
            );
        }
        assert!(
            !entry_details
                .iter()
                .any(|d| d.starts_with("SCAN ") && !d.starts_with("SCAN entries")
                    || d.contains("ANY(")),
            "{phase} context_entries must avoid base-table scans and skip-scans, got:\n{entry_joined}"
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_SCHEDULES_LIVE_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .bind(&first_space)
        .bind("")
        .bind(32i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "list_schedules_live",
            "USING INDEX schedule_owner_live",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_SCHEDULES_PROJECT_LIVE_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .bind(&first_space)
        .bind("fld_00_01")
        .bind("")
        .bind(32i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "list_schedules_project_live",
            "USING INDEX schedule_owner_project_live",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {WHOAMI_PROVIDER_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .bind(&first_space)
        .bind(1i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "whoami_provider_personal",
            "SEARCH a USING INDEX",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_CONTEXT_SETS_PROJECT_SQLITE_SQL}"
        )))
        .bind(&first_space)
        .bind("")
        .bind("{\"space_id\":\"s\",\"folder_id\":\"f\"}")
        .bind(32i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "list_context_sets_project",
            "SEARCH a USING INDEX context_attachment_target",
            &rows,
        );

        let lower_scope = format!("{first_space}:");
        let upper_scope = format!("{first_space};");
        let suffix_start = i32::try_from(lower_scope.len()).unwrap() + 1;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {SEARCH_DEFAULT_PROJECT_SQLITE_SQL}"
        )))
        .bind(&lower_scope)
        .bind(&upper_scope)
        .bind(&first_space)
        .bind(1i64)
        .bind(1i64)
        .bind(&first_uid)
        .bind(suffix_start)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let joined_pref: String = rows
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined_pref.contains(
                "SEARCH p USING INDEX preference_scope (scope_kind=? AND scope_id>? AND scope_id<?)"
            ),
            "{phase} search_default_project must range-seek scope_id on preference_scope, got:\n{joined_pref}"
        );

        // 20. narrow_auth_attachments (3 UNION ALL exact unique partial-index seeks, no TEMP B-TREE)
        let first_res = ProviderResourceId::from_bytes([0x30; 16]).to_string();
        let spaces_json = serde_json::to_string(&[&first_space]).unwrap();
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {NARROW_AUTH_ATTACHMENTS_SQLITE}"
        )))
        .bind(&first_res)
        .bind(&spaces_json)
        .bind(1i64)
        .bind(Some(1i64))
        .bind(0i64)
        .bind(&first_uid)
        .bind(&first_space)
        .bind(Some("fld_00_01"))
        .bind(64i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let joined_narrow: String = rows
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined_narrow.contains("USING INDEX attachment_personal")
                && joined_narrow.contains("USING INDEX attachment_space")
                && joined_narrow.contains("USING INDEX attachment_project")
                && !joined_narrow.contains("USING INDEX attachment_target")
                && !joined_narrow.contains("SCAN provider_attachments")
                && !joined_narrow.contains("SCAN pa")
                && !joined_narrow.contains("TEMP B-TREE"),
            "{phase} narrow_auth_attachments must seek exact unique partial indexes on all 3 UNION ALL arms with zero scans/temp B-trees, got:\n{joined_narrow}"
        );

        // 21. list_agent_calls (tuple seek on `agent_call_owner`, zero TEMP B-TREE / SCAN)
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {LIST_AGENT_CALLS_SQLITE_SQL}"
        )))
        .bind(&first_uid)
        .bind(1005i64)
        .bind("ac_00_05")
        .bind(21i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(phase, "list_agent_calls", "agent_call_owner", &rows);

        // 22. resource_visible (`attachment_resource` + PK probes, zero TEMP B-TREE FOR DISTINCT)
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {RESOURCE_VISIBLE_SQLITE_SQL}"
        )))
        .bind(&first_res)
        .bind(&first_uid)
        .bind(&spaces_json)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let joined_vis: String = rows
            .iter()
            .map(|r| r.get::<String, _>(3))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined_vis.contains("SEARCH p USING INDEX attachment_resource")
                && !joined_vis.contains("SCAN p")
                && !joined_vis.contains("SCAN m")
                && !joined_vis.contains("SCAN a")
                && !joined_vis.contains("TEMP B-TREE"),
            "{phase} resource_visible must seek attachment_resource without table scans or temp B-trees, got:\n{joined_vis}"
        );

        // 23. agent_calls retention cleanup (two indexed passes: `agent_call_retention` + `agent_call_pending`)
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {CLEANUP_FINISHED_AGENT_CALLS_SQLITE_SQL}"
        )))
        .bind(1100i64)
        .bind(100i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "cleanup_finished_agent_calls",
            "agent_call_retention",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {CLEANUP_PENDING_AGENT_CALLS_SQLITE_SQL}"
        )))
        .bind(1100i64)
        .bind(100i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "cleanup_pending_agent_calls",
            "agent_call_pending",
            &rows,
        );

        // 24. control_operations & control_commands retention cleanup + oldest pending revocation
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {DELETE_CONTROL_OPERATIONS_RETENTION_SQLITE_SQL}"
        )))
        .bind(1200i64)
        .bind(100i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "delete_control_operations_retention",
            "operation_state_time",
            &rows,
        );
        check_plan(
            phase,
            "delete_control_operations_retention_ref",
            "command_operation_ref",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {DELETE_CONTROL_COMMANDS_RETENTION_SQLITE_SQL}"
        )))
        .bind(1200i64)
        .bind(100i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "delete_control_commands_retention",
            "command_pending",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {OLDEST_PENDING_REVOCATION_SQLITE_SQL}"
        )))
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "oldest_pending_revocation",
            "USING COVERING INDEX revocation_",
            &rows,
        );

        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {OLDEST_SCHEDULE_RECEIPT_SQLITE_SQL}"
        )))
        .fetch_all(&mut conn)
        .await
        .unwrap();
        check_plan(
            phase,
            "oldest_schedule_receipt",
            "USING COVERING INDEX command_schedule_expiry",
            &rows,
        );
    }

    conn.close().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn postgres_hot_control_queries_use_indexes_after_analyze() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../.artifacts/control-db-fixture/active.json");
    let descriptor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).expect("run make test with database fixture"))
            .unwrap();
    let socket = PathBuf::from(descriptor["socket"].as_str().unwrap());
    let admin_opts = sqlx::postgres::PgConnectOptions::new()
        .socket(&socket)
        .username("postgres")
        .database("postgres");
    let mut admin = sqlx::PgConnection::connect_with(&admin_opts).await.unwrap();
    let db_name = "control_hot_query_plans";
    let _ = sqlx::query("DROP DATABASE IF EXISTS control_hot_query_plans WITH (FORCE)")
        .execute(&mut admin)
        .await;
    sqlx::query("CREATE DATABASE control_hot_query_plans")
        .execute(&mut admin)
        .await
        .unwrap();
    let pg_store = ControlStore::postgres(crate::store::PostgresConfig::unix_socket(
        socket.clone(),
        db_name,
        "postgres",
    ))
    .await
    .unwrap();
    pg_store.close().await;

    let mut conn = sqlx::PgConnection::connect_with(&admin_opts.database(db_name))
        .await
        .unwrap();

    let first_uid = PrincipalId::from_bytes([0x10; 16]).to_string();
    let first_space = SpaceId::from_bytes([0x40; 16]).to_string();
    let first_run = AgentRunId::from_bytes([0x80; 16]).to_string();

    // Seed 16 tenants (~512+ schedules/runs/calls) so PostgreSQL's post-ANALYZE
    // planner has realistic multi-tenant cardinality statistics.
    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    for u in 0..16u8 {
        let uid = PrincipalId::from_bytes([0x10 + u; 16]).to_string();
        sqlx::query(
            "INSERT INTO v1_control.users(user_id,username,display_name,created_at) VALUES ($1,$2,$2,1)",
        )
        .bind(&uid)
        .bind(format!("user-{u}"))
        .execute(&mut conn)
        .await
        .unwrap();
        let cred_id = CredentialId::from_bytes([0x20 + u; 16]).to_string();
        sqlx::query(
            "INSERT INTO v1_control.credentials(id,owner_id,name,kind,secret,injection,consent_epoch,runtime_epoch,revision,created_at,updated_at)
             VALUES ($1,$2,'k','provider-header-v1','cipher','header',1,1,1,1,1)",
        )
        .bind(&cred_id)
        .bind(&uid)
        .execute(&mut conn)
        .await
        .unwrap();
        let res_id = ProviderResourceId::from_bytes([0x30 + u; 16]).to_string();
        sqlx::query(
            "INSERT INTO v1_control.provider_resources(id,owner_id,name,wire,base_url,headers,credential_id,consent_epoch,runtime_epoch,timeouts,revision)
             VALUES ($1,$2,$3,'openai','https://api.openai.com/v1','{}',$4,1,1,'{}',1)",
        )
        .bind(&res_id)
        .bind(&uid)
        .bind(format!("res-{u}"))
        .bind(&cred_id)
        .execute(&mut conn)
        .await
        .unwrap();
        let space_id = SpaceId::from_bytes([0x40 + u; 16]).to_string();
        for m in 0..4u8 {
            let (kind, dim) = if m == 0 {
                ("completion", None)
            } else {
                ("embedding", Some(64i64))
            };
            sqlx::query(
                "INSERT INTO v1_control.provider_models(resource_id,model_id,wire_model_name,kind,tokenizer_profile,max_input,max_output,dimension,capabilities,revision)
                 VALUES ($1,$2,$3,$4,'conservative_v1',4096,1024,$5,'{}',1)",
            )
            .bind(&res_id)
            .bind(format!("mod_{u:02x}_{m:02x}"))
            .bind(format!("wire-{m}"))
            .bind(kind)
            .bind(dim)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO v1_control.provider_attachments(id,resource_id,target_kind,target_owner,target_space,target_project,resource_epoch,credential_epoch,state,disclosure,expires_at,revision)
             VALUES ($1,$2,'personal',$3,$4,NULL,1,1,'approved','{}',NULL,1)",
        )
        .bind(format!("att_pers_{u:02x}"))
        .bind(&res_id)
        .bind(&uid)
        .bind(&space_id)
        .execute(&mut conn)
        .await
        .unwrap();
        let res_space_id = ProviderResourceId::from_bytes([0x50 + u; 16]).to_string();
        sqlx::query(
            "INSERT INTO v1_control.provider_resources(id,owner_id,name,wire,base_url,headers,credential_id,consent_epoch,runtime_epoch,timeouts,revision)
             VALUES ($1,$2,$3,'openai','https://api.openai.com/v1','{}',$4,1,1,'{}',1)",
        )
        .bind(&res_space_id)
        .bind(&uid)
        .bind(format!("res-space-{u}"))
        .bind(&cred_id)
        .execute(&mut conn)
        .await
        .unwrap();
        for a in 0..6u8 {
            let att_id = format!("att_{u:02x}_{a:02x}");
            let state = if a % 2 == 0 { "approved" } else { "pending" };
            let (att_res_id, target_kind, target_project) = if a == 0 {
                (&res_space_id, "space", None)
            } else {
                (&res_id, "project", Some(format!("fld_{u:02x}_{a:02x}")))
            };
            sqlx::query(
                "INSERT INTO v1_control.provider_attachments(id,resource_id,target_kind,target_owner,target_space,target_project,resource_epoch,credential_epoch,state,disclosure,expires_at,revision)
                 VALUES ($1,$2,$3,NULL,$4,$5,1,1,$6,'{}',NULL,1)",
            )
            .bind(&att_id)
            .bind(att_res_id)
            .bind(target_kind)
            .bind(&space_id)
            .bind(target_project)
            .bind(state)
            .execute(&mut conn)
            .await
            .unwrap();
            if a > 0 {
                sqlx::query(
                    "INSERT INTO v1_control.provider_preferences(owner_id,scope_kind,scope_id,model_kind,resource_id,model_id,revision)
                     VALUES ($1,'project',$2,'embedding',$3,$4,1)",
                )
                .bind(&uid)
                .bind(format!("{space_id}:fld_{u:02x}_{a:02x}"))
                .bind(&res_id)
                .bind(format!("mod_{u:02x}_01"))
                .execute(&mut conn)
                .await
                .unwrap();
            }
        }
        for e in 0..16u8 {
            let ep_id =
                EpisodeId::from_bytes([0x60 + u, e, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
                    .to_string();
            let name = format!("daily-{e}");
            sqlx::query(
                "INSERT INTO v1_control.agent_sessions(session_id,owner_id,name,updated_at)
                 VALUES ($1,$2,$3,$4)",
            )
            .bind(&ep_id)
            .bind(&uid)
            .bind(&name)
            .bind(100 + i64::from(e))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for s in 0..32u8 {
            let sched_id =
                ScheduleId::from_bytes([0x70 + u, s, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
                    .to_string();
            let deleted_at = (s >= 16).then_some(500 + i64::from(u) * 100 + i64::from(s));
            let (title, init_prompt) = if deleted_at.is_some() {
                ("", "")
            } else {
                ("k", "p")
            };
            let next_slot = (s < 16).then_some(1000 + i64::from(u) * 1000 + i64::from(s) * 10);
            let proj_folder = (s < 8).then(|| format!("fld_{u:02x}_01"));
            sqlx::query(
                "INSERT INTO v1_control.agent_schedules(schedule_id,owner_id,space_id,project_folder_id,title,init_prompt,cron_expr,timezone,approved_role,paused_reason,write_class_mask,budgets,misfire_policy,next_slot_utc_ms,deleted_at,config_revision,revision,created_at,updated_at)
                 VALUES ($1,$2,$3,$8,$4,$5,'0 * * * *','UTC','r',NULL,1,'{}','coalesce_latest',$6,$7,1,1,1,1)",
            )
            .bind(&sched_id)
            .bind(&uid)
            .bind(&space_id)
            .bind(title)
            .bind(init_prompt)
            .bind(next_slot)
            .bind(deleted_at)
            .bind(proj_folder)
            .execute(&mut conn)
            .await
            .unwrap();
            for r in 0..4u8 {
                let run_id =
                    AgentRunId::from_bytes([0x80 + u, s, r, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
                        .to_string();
                let (status, finished_at) = match r {
                    0 => ("claimed", None),
                    1 => ("running", None),
                    2 => (
                        "succeeded",
                        Some(2000 + i64::from(u) * 1000 + i64::from(s) * 10),
                    ),
                    _ => (
                        "failed",
                        Some(2100 + i64::from(u) * 1000 + i64::from(s) * 10),
                    ),
                };
                let expires_at = 5000 + i64::from(u) * 1000 + i64::from(s) * 10 + i64::from(r);
                sqlx::query(
                    "INSERT INTO v1_control.agent_schedule_runs(run_id,schedule_id,slot_utc_ms,lease_epoch,claim_request_hash,claimed_schedule_revision,reserved_next_slot,keeper_log_id,status,started_at,finished_at,owner_auth_version,config_revision,admission_epoch,history_scope,expires_at)
                     VALUES ($1,$2,$3,1,$4,1,NULL,'thr_plan',$5,10,$6,0,1,0,'scope',$7)",
                )
                .bind(&run_id)
                .bind(&sched_id)
                .bind(100 + i64::from(r))
                .bind(&[0xAAu8; 32][..])
                .bind(status)
                .bind(finished_at)
                .bind(expires_at)
                .execute(&mut conn)
                .await
                .unwrap();
            }
        }
        for c in 0..32u8 {
            let call_id = format!("call_{u:02x}_{c:02x}");
            let run_id = AgentRunId::from_bytes([0x80 + (c % 8); 16]).to_string();
            sqlx::query(
                "INSERT INTO v1_control.provider_call_log(call_id,owner_id,principal,run_id,scope_id,intent_key,request_hash,resource_id,credential_id,policy_epochs,participating_spaces,model_id,reserved_tokens,bucket_keys,delivery_state,outcome,usage_source,input_tokens,output_tokens,diagnostic,dispatch_owner,created_at,settled_at)
                 VALUES ($1,$2,$2,$3,'sc',$4,$5,$6,$7,'{}','[]',NULL,1,'[]','settled','completed','exact',1,1,NULL,NULL,10,20)",
            )
            .bind(&call_id)
            .bind(&uid)
            .bind(&run_id)
            .bind(format!("ik_{u:02x}_{c:02x}"))
            .bind(&[0xBBu8; 32][..])
            .bind(&res_id)
            .bind(&cred_id)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for a in 0..16u8 {
            let note_id =
                NoteId::from_bytes([0x90 + u, a, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
                    .to_string();
            let key = format!("note:{space_id}:{note_id}");
            sqlx::query(
                "INSERT INTO v1_control.ability_mutes(owner_id,ability_id,muted_at)
                 VALUES ($1,$2,1) ON CONFLICT DO NOTHING",
            )
            .bind(&uid)
            .bind(&key)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for f in 0..32u8 {
            let kind = if f % 2 == 0 { "note" } else { "folder" };
            let eid = format!("ent_{u:02x}_{f:02x}");
            sqlx::query(
                "INSERT INTO v1_control.favorites(owner_id,space_id,entity_kind,entity_id,rank,created_at)
                 VALUES ($1,$2,$3,$4,$5,1)",
            )
            .bind(&uid)
            .bind(&space_id)
            .bind(kind)
            .bind(&eid)
            .bind(i64::from(f))
            .execute(&mut conn)
            .await
            .unwrap();
        }
        for p in 0..16u8 {
            let nid = format!("nt_{u:02x}_{p:02x}");
            sqlx::query(
                "INSERT INTO v1_control.context_scope_pins(owner_id,target_kind,target_id,target_space,note_space,note_id,revision,created_at)
                 VALUES ($1,'space',$2,$2,$2,$3,1,1)",
            )
            .bind(&uid)
            .bind(&space_id)
            .bind(&nid)
            .execute(&mut conn)
            .await
            .unwrap();
            let set_id = format!("set_{u:02x}_{p:02x}");
            sqlx::query(
                "INSERT INTO v1_control.context_sets(set_id,owner_id,home_space,name,note_refs,revision,created_at)
                 VALUES ($1,$2,$3,'bundle','[]',1,1)",
            )
            .bind(&set_id)
            .bind(&uid)
            .bind(&space_id)
            .execute(&mut conn)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO v1_control.context_set_attachments(set_id,target_kind,target_id,target_space,owner_id,revision)
                 VALUES ($1,'space',$2,$2,$3,1)",
            )
            .bind(&set_id)
            .bind(&space_id)
            .bind(&uid)
            .execute(&mut conn)
            .await
            .unwrap();
            let note_ref_json = format!("{{\"space_id\":\"{space_id}\",\"note_id\":\"{nid}\"}}");
            sqlx::query(
                "INSERT INTO v1_control.context_order(owner_id,target_kind,target_id,target_space,entry_kind,entry_ref,rank,revision)
                 VALUES ($1,'space',$2,$2,'note',$3,$4,1)",
            )
            .bind(&uid)
            .bind(&space_id)
            .bind(&note_ref_json)
            .bind(i64::from(p))
            .execute(&mut conn)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO v1_control.context_order(owner_id,target_kind,target_id,target_space,entry_kind,entry_ref,rank,revision)
                 VALUES ($1,'space',$2,$2,'set',$3,$4,1)",
            )
            .bind(&uid)
            .bind(&space_id)
            .bind(&set_id)
            .bind(i64::from(p) + 100)
            .execute(&mut conn)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO v1_control.space_admission(space_id,state,admission_epoch,revision)
             VALUES ($1,'active',1,1) ON CONFLICT DO NOTHING",
        )
        .bind(&space_id)
        .execute(&mut conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.space_members(space_id,user_id,role,admission,revision,created_at)
             VALUES ($1,$2,'owner','active',1,1) ON CONFLICT DO NOTHING",
        )
        .bind(&space_id)
        .bind(&uid)
        .execute(&mut conn)
        .await
        .unwrap();
        for c in 0..32u8 {
            let ac_id = format!("ac_{u:02x}_{c:02x}");
            let started = 1000 + i64::from(u) * 100 + i64::from(c);
            let finished = (c < 20).then_some(started + 50);
            sqlx::query(
                "INSERT INTO v1_control.agent_calls(call_id,owner_id,principal,agent,transport,request_id,episode_id,tool,effect,domain,started_at,finished_at,duration_ms,outcome,reason,input_bytes,output_bytes,summaries,fingerprint,projection_version,redacted,truncated,detail_capture_failed)
                 VALUES ($1,$2,$2,NULL,'mcp',$1,NULL,'search','read','notes',$3,$4,50,'succeeded',NULL,10,10,'{}',$5,1,0,0,0)",
            )
            .bind(&ac_id)
            .bind(&uid)
            .bind(started)
            .bind(finished)
            .bind(&[0xCCu8; 32][..])
            .execute(&mut conn)
            .await
            .unwrap();
        }
    }
    // Add enough bulk filler rows across every queried table so PostgreSQL's
    // real cost-based planner (with enable_seqscan=on) reflects realistic table
    // sizes rather than choosing small-table sequential scans.
    sqlx::query(
        "INSERT INTO v1_control.users(user_id,username,display_name,created_at)
         SELECT 'usr_bulk_' || g, 'bulk-user-' || g, 'Bulk', 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.credentials(id,owner_id,name,kind,secret,injection,consent_epoch,runtime_epoch,revision,created_at,updated_at)
         SELECT 'cred_bulk_' || g, 'usr_bulk_' || g, 'k', 'provider-header-v1', 'cipher', 'header', 1, 1, 1, 1, 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.agent_sessions(session_id,owner_id,name,updated_at)
         SELECT 'ep_bulk_' || g, 'usr_bulk_' || ((g % 2500) + 1), 'sess-' || g, 1000 + g
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.provider_resources(id,owner_id,name,wire,base_url,headers,credential_id,consent_epoch,runtime_epoch,timeouts,revision)
         SELECT 'res_bulk_' || g, 'usr_bulk_' || g, 'res-' || g, 'openai', 'https://api.openai.com/v1', '{}', 'cred_bulk_' || g, 1, 1, '{}', 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.provider_models(resource_id,model_id,wire_model_name,kind,tokenizer_profile,max_input,max_output,dimension,capabilities,revision)
         SELECT 'res_bulk_' || g, 'mod_bulk_' || g, 'wire', 'completion', 'conservative_v1', 4096, 1024, NULL, '{}', 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.provider_models(resource_id,model_id,wire_model_name,kind,tokenizer_profile,max_input,max_output,dimension,capabilities,revision)
         SELECT 'res_bulk_' || g, 'mod_emb_bulk_' || g, 'wire-emb', 'embedding', 'conservative_v1', 4096, 1024, 64, '{}', 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.provider_preferences(owner_id,scope_kind,scope_id,model_kind,resource_id,model_id,revision)
         SELECT 'usr_bulk_' || g, 'project', 'sp_bulk_' || g || ':fld_bulk_' || g, 'embedding', 'res_bulk_' || g, 'mod_emb_bulk_' || g, 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.provider_attachments(id,resource_id,target_kind,target_owner,target_space,target_project,resource_epoch,credential_epoch,state,disclosure,expires_at,revision)
         SELECT 'att_bulk_' || g, 'res_bulk_' || ((g % 2500) + 1),
                CASE WHEN g <= 500 THEN 'space' WHEN g <= 1000 THEN 'personal' ELSE 'project' END,
                CASE WHEN g > 500 AND g <= 1000 THEN 'usr_bulk_' || ((g % 2500) + 1) ELSE NULL END,
                'sp_bulk_' || ((g % 2500) + 1),
                CASE WHEN g <= 1000 THEN NULL ELSE 'fld_bulk_' || g END,
                1, 1, 'approved', '{}', NULL, 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.ability_mutes(owner_id,ability_id,muted_at)
         SELECT 'usr_bulk_' || ((g % 2500) + 1), 'note:sp_bulk_' || g || ':nt_' || g, 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.favorites(owner_id,space_id,entity_kind,entity_id,rank,created_at)
         SELECT 'usr_bulk_' || ((g % 2500) + 1), 'sp_bulk_' || ((g % 2500) + 1),
                CASE WHEN g % 2 = 0 THEN 'note' ELSE 'folder' END,
                'ent_bulk_' || g, g, 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.context_scope_pins(owner_id,target_kind,target_id,target_space,note_space,note_id,revision,created_at)
         SELECT 'usr_bulk_' || ((g % 2500) + 1), 'space', 'sp_bulk_' || ((g % 2500) + 1),
                'sp_bulk_' || ((g % 2500) + 1), 'sp_bulk_' || ((g % 2500) + 1), 'nt_bulk_' || g, 1, 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.context_sets(set_id,owner_id,home_space,name,note_refs,revision,created_at)
         SELECT 'set_bulk_' || g, 'usr_bulk_' || ((g % 2500) + 1), 'sp_bulk_' || ((g % 2500) + 1),
                'bundle', '[]', 1, 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.context_set_attachments(set_id,target_kind,target_id,target_space,owner_id,revision)
         SELECT 'set_bulk_' || g,
                CASE WHEN g % 2 = 0 THEN 'space' ELSE 'project' END,
                CASE WHEN g % 2 = 0 THEN 'sp_bulk_' || ((g % 2500) + 1) ELSE '{\"space_id\":\"sp_bulk_' || ((g % 2500) + 1) || '\",\"folder_id\":\"fld_bulk_' || g || '\"}' END,
                'sp_bulk_' || ((g % 2500) + 1), 'usr_bulk_' || ((g % 2500) + 1), 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.context_set_attachments(set_id,target_kind,target_id,target_space,owner_id,revision)
         VALUES ('set_00_00','project','{\"space_id\":\"s\",\"folder_id\":\"f\"}',$1,$2,1)",
    )
    .bind(&first_space)
    .bind(&first_uid)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.context_order(owner_id,target_kind,target_id,target_space,entry_kind,entry_ref,rank,revision)
         SELECT 'usr_bulk_' || ((g % 2500) + 1), 'space', 'sp_bulk_' || ((g % 2500) + 1),
                'sp_bulk_' || ((g % 2500) + 1),
                CASE WHEN g % 2 = 0 THEN 'note' ELSE 'set' END,
                CASE WHEN g % 2 = 0 THEN '{\"space_id\":\"sp_bulk_' || ((g % 2500) + 1) || '\",\"note_id\":\"nt_bulk_' || g || '\"}' ELSE 'set_bulk_' || g END,
                g, 1
         FROM generate_series(1, 2500) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.space_admission(space_id,state,admission_epoch,revision)
         SELECT 'sp_bulk_' || g, 'active', 1, 1
         FROM generate_series(1, 2500) AS g
         ON CONFLICT DO NOTHING",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.space_members(space_id,user_id,role,admission,revision,created_at)
         SELECT 'sp_bulk_' || g, 'usr_bulk_' || g, 'owner', 'active', 1, 1
         FROM generate_series(1, 2500) AS g
         ON CONFLICT DO NOTHING",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.agent_calls(call_id,owner_id,principal,agent,transport,request_id,episode_id,tool,effect,domain,started_at,finished_at,duration_ms,outcome,reason,input_bytes,output_bytes,summaries,fingerprint,projection_version,redacted,truncated,detail_capture_failed)
         SELECT 'ac_bulk_' || g, 'usr_bulk_' || ((g % 2500) + 1), 'usr_bulk_' || ((g % 2500) + 1),
                NULL, 'mcp', 'ac_bulk_' || g, NULL, 'search', 'read', 'notes',
                5000 + g,
                CASE WHEN g % 2 = 0 THEN 5050 + g ELSE NULL END,
                50, 'succeeded', NULL, 10, 10, '{}', decode(repeat('cc', 32), 'hex'), 1, 0, 0, 0
         FROM generate_series(1, 5000) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    // Seed recent active detail/retrieval children (only ~10% of calls, matching
    // production where `cleanup_telemetry` prunes expired child rows first).
    sqlx::query(
        "INSERT INTO v1_control.agent_call_details(call_id,payload,created_at,expires_at)
         SELECT 'ac_bulk_' || g, repeat('x', 512), 5000 + g, 9000 + g
         FROM generate_series(4501, 5000) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.agent_retrievals(retrieval_id,owner_id,principal,agent,call_id,tool,query_summary,filters,hit_refs,result_count,top_score,created_at)
         SELECT 'ret_bulk_' || g, 'usr_bulk_' || ((g % 2500) + 1), 'usr_bulk_' || ((g % 2500) + 1),
                NULL, 'ac_bulk_' || g, 'search', repeat('q', 256), '{}', '[]', 0, NULL, 5000 + g
         FROM generate_series(4501, 5000) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.control_operations(operation_id,command_key,kind,target_space,state,payload_hash,payload,canonical_receipt,next_action,updated_at)
         SELECT 'op_bulk_' || g, 'op_bulk_' || g, 'create-space', $1,
                CASE WHEN g = 1 THEN 'pending' WHEN g = 2 THEN 'canonical' ELSE 'committed' END,
                $2, repeat('p', 512), NULL, 'done', 5000 + g
         FROM generate_series(1, 5000) AS g",
    )
    .bind(&first_space)
    .bind(&[0xDDu8; 32][..])
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.control_commands(owner,actor,command_key,request_hash,target,expected,result_revision,state,safe_result,operation_id,expires_at)
         SELECT 'usr_bulk_' || ((g % 2500) + 1), 'usr_bulk_' || ((g % 2500) + 1), 'cmd_bulk_' || g,
                $1,
                CASE WHEN g <= 200 THEN 'create-space' ELSE 'update-schedule' END,
                0, 1, 'committed', repeat('r', 512),
                CASE WHEN g <= 200 THEN 'op_bulk_' || g ELSE NULL END,
                5000 + g
         FROM generate_series(1, 5000) AS g",
    )
    .bind(&[0xEEu8; 32][..])
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.revocation_events(event_id,selector,reason,authority_version,committed_at,delivered_at,attempts)
         SELECT 'rev_bulk_' || g, '{}', 'space-closed', 1, 5000 + g,
                CASE WHEN g >= 1900 THEN NULL ELSE 6000 + g END, 0
         FROM generate_series(1, 2000) AS g",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("COMMIT").execute(&mut conn).await.unwrap();
    sqlx::query("ANALYZE").execute(&mut conn).await.unwrap();

    fn check_pg_plan(name: &str, expected_idx: &str, rows: &[String]) {
        let joined = rows.join("\n");
        assert!(
            joined.contains(expected_idx),
            "pg {name} must reference index `{expected_idx}`, got:\n{joined}"
        );
        assert!(
            joined.contains("Index Scan")
                || joined.contains("Index Only Scan")
                || joined.contains("Bitmap Index Scan"),
            "pg {name} must use an index scan, got:\n{joined}"
        );
        assert!(
            !joined.contains("Seq Scan"),
            "pg {name} must avoid sequential scans, got:\n{joined}"
        );
    }

    // 1. schedule_due
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {DUE_SCHEDULES_POSTGRES_SQL}"
    )))
    .bind(1050i64)
    .bind(i64::MIN)
    .bind("")
    .bind(65i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("schedule_due", "schedule_due", &rows);

    // 2. schedule_expired_run
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {EXPIRED_SCHEDULE_RUNS_POSTGRES_SQL}"
    )))
    .bind(5050i64)
    .bind(i64::MIN)
    .bind("")
    .bind(65i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("schedule_expired_run", "schedule_expired_run", &rows);

    // 3. schedule_deleted retention (wrapped in ROLLBACK transaction)
    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {DELETE_SCHEDULES_RETENTION_POSTGRES_SQL}"
    )))
    .bind(550i64)
    .bind(200i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    check_pg_plan("schedule_deleted", "schedule_deleted", &rows);

    // 4. schedule_run_retention (wrapped in ROLLBACK transaction)
    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {DELETE_SCHEDULE_RUNS_RETENTION_POSTGRES_SQL}"
    )))
    .bind(2050i64)
    .bind(200i64)
    .bind(2 * 86_400_000i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    check_pg_plan("schedule_run_retention", "schedule_run_retention", &rows);

    // 5. session_owner_name
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {SESSION_BY_OWNER_NAME_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind("daily-0")
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("session_owner_name", "session_owner_name", &rows);

    // 6. list_offers_space (planner uses attachment_target_approved_id or BitmapOr over attachment_space + attachment_target_project_approved_id)
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {LIST_OFFERS_SPACE_POSTGRES_SQL}"
    )))
    .bind(&first_space)
    .bind("fld_00_02")
    .bind("")
    .bind(1i64)
    .bind(65i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let joined_offers = rows.join("\n");
    assert!(
        joined_offers.contains("attachment_target_approved_id")
            || (joined_offers.contains("attachment_space")
                && joined_offers.contains("attachment_target_project_approved_id")),
        "pg list_offers_space must use provider attachment indexes, got:\n{joined_offers}"
    );
    check_pg_plan("list_offers_space", "attachment_", &rows);

    // 7. list_offers_project_pinned
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {LIST_OFFERS_PROJECT_PINNED_POSTGRES_SQL}"
    )))
    .bind(&first_space)
    .bind("fld_00_02")
    .bind("")
    .bind(1i64)
    .bind(65i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan(
        "list_offers_project_pinned",
        "attachment_target_project_approved_id",
        &rows,
    );

    // 7b. list_credentials
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {LIST_CREDENTIALS_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind("")
    .bind(65i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("list_credentials", "credentials_owner_id", &rows);

    // 7c. list_resources
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {LIST_RESOURCES_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind("")
    .bind(65i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("list_resources", "provider_resources_owner_id", &rows);

    // 8. call_run
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {CALL_RUN_EPOCHS_POSTGRES_SQL}"
    )))
    .bind(&first_run)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("call_run", "call_run", &rows);

    // 9. ability_mutes_by_owner
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {ABILITY_MUTES_BY_OWNER_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("ability_mutes_by_owner", "ability_mutes_pkey", &rows);

    // 10. bootstrap_favorites_first
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {BOOTSTRAP_FAVORITES_FIRST_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind(32i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("bootstrap_favorites_first", "favorite_note_order", &rows);

    // 11. bootstrap_favorites_after
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {BOOTSTRAP_FAVORITES_AFTER_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind(4i64)
    .bind(&first_space)
    .bind("ent_00_04")
    .bind(32i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("bootstrap_favorites_after", "favorite_note_order", &rows);

    // 12. bootstrap_scope_pins (uses context_pin_target or tighter partial unique index context_shared_pin)
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {BOOTSTRAP_SCOPE_PINS_POSTGRES_SQL}"
    )))
    .bind("space")
    .bind(&first_space)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let joined_pins = rows.join("\n");
    assert!(
        joined_pins.contains("context_pin_target") || joined_pins.contains("context_shared_pin"),
        "pg bootstrap_scope_pins must use context_pin_target or context_shared_pin, got:\n{joined_pins}"
    );
    check_pg_plan("bootstrap_scope_pins", "context_", &rows);

    // 13. bootstrap_scope_sets
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {BOOTSTRAP_SCOPE_SETS_POSTGRES_SQL}"
    )))
    .bind("space")
    .bind(&first_space)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("bootstrap_scope_sets", "context_attachment_target", &rows);

    // 14. context_entries (real entries.postgres.sql)
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {}",
        include_str!("context_state/entries.postgres.sql")
    )))
    .bind("space")
    .bind(&first_space)
    .bind(0i64)
    .bind("")
    .bind("")
    .bind("")
    .bind(32i64)
    .bind(vec![first_space.clone()])
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("context_entries", "context_attachment_target", &rows);
    let joined_entries = rows.join("\n");
    assert!(
        joined_entries.contains("context_pin_target")
            || joined_entries.contains("context_shared_pin"),
        "pg context_entries must use context_pin_target or context_shared_pin, got:\n{joined_entries}"
    );
    assert!(
        joined_entries.contains("context_order_lookup")
            && joined_entries.contains("context_sets_pkey"),
        "pg context_entries must use context_order_lookup and context_sets_pkey, got:\n{joined_entries}"
    );

    // 15. list_schedules_live
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {LIST_SCHEDULES_LIVE_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind(&first_space)
    .bind("")
    .bind(32i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("list_schedules_live", "schedule_owner_live", &rows);

    // 16. list_schedules_project_live (seeded folder is fld_00_01)
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {LIST_SCHEDULES_PROJECT_LIVE_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind(&first_space)
    .bind("fld_00_01")
    .bind("")
    .bind(32i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan(
        "list_schedules_project_live",
        "schedule_owner_project_live",
        &rows,
    );

    // 17. whoami_provider_personal
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {WHOAMI_PROVIDER_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind(&first_space)
    .bind(1i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("whoami_provider_personal", "attachment_", &rows);

    // 18. list_context_sets_project
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {LIST_CONTEXT_SETS_PROJECT_POSTGRES_SQL}"
    )))
    .bind(&first_space)
    .bind("")
    .bind("{\"space_id\":\"s\",\"folder_id\":\"f\"}")
    .bind(32i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan(
        "list_context_sets_project",
        "context_attachment_target",
        &rows,
    );

    // 19. search_default_project (sargable scope_id range seek)
    let lower_scope = format!("{first_space}:");
    let upper_scope = format!("{first_space};");
    let suffix_start = i32::try_from(lower_scope.len()).unwrap() + 1;
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {SEARCH_DEFAULT_PROJECT_POSTGRES_SQL}"
    )))
    .bind(&lower_scope)
    .bind(&upper_scope)
    .bind(&first_space)
    .bind(1i64)
    .bind(1i64)
    .bind(&first_uid)
    .bind(suffix_start)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("search_default_project", "preference_scope", &rows);

    // 20. narrow_auth_attachments (3 UNION ALL exact unique partial-index seeks, no Seq Scan or Sort)
    let first_res = ProviderResourceId::from_bytes([0x30; 16]).to_string();
    let spaces_arr = vec![first_space.clone()];
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {NARROW_AUTH_ATTACHMENTS_PG}"
    )))
    .bind(&first_res)
    .bind(&spaces_arr)
    .bind(1i64)
    .bind(Some(1i64))
    .bind(0i64)
    .bind(&first_uid)
    .bind(&first_space)
    .bind(Some("fld_00_01"))
    .bind(64i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let joined_narrow = rows.join("\n");
    assert!(
        joined_narrow.contains("attachment_personal")
            && (joined_narrow.contains("attachment_space")
                || joined_narrow.contains("attachment_target"))
            && (joined_narrow.contains("attachment_project")
                || joined_narrow.contains("attachment_target_project_approved_id"))
            && !joined_narrow.contains("Seq Scan")
            && !joined_narrow.contains("Sort")
            && !joined_narrow.contains("Join Filter"),
        "pg narrow_auth_attachments must seek exact indexes on all 3 UNION ALL arms without Seq Scan/Sort/Join Filter, got:\n{joined_narrow}"
    );

    // 21. list_agent_calls (tuple range-seek in Index Cond; Sort-free Index Scan on `agent_call_owner`)
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {LIST_AGENT_CALLS_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind(1005i64)
    .bind("ac_00_05")
    .bind(21i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let joined_calls = rows.join("\n");
    assert!(
        joined_calls.contains("Index Cond:")
            && joined_calls.contains("ROW(started_at, call_id) >")
            && !joined_calls.contains("Seq Scan")
            && !joined_calls.contains("Filter:"),
        "pg list_agent_calls must push tuple predicate into Index Cond without Seq Scan or post-Filter, got:\n{joined_calls}"
    );
    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    sqlx::query("SET LOCAL enable_bitmapscan = off")
        .execute(&mut conn)
        .await
        .unwrap();
    let ordered_calls: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {LIST_AGENT_CALLS_POSTGRES_SQL}"
    )))
    .bind(&first_uid)
    .bind(1005i64)
    .bind("ac_00_05")
    .bind(21i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    let joined_ordered = ordered_calls.join("\n");
    assert!(
        joined_ordered.contains("Index Scan using agent_call_owner")
            && joined_ordered.contains("ROW(started_at, call_id) >")
            && !joined_ordered.contains("Seq Scan")
            && !joined_ordered.contains("Sort"),
        "pg list_agent_calls must support Sort-free Index Scan using agent_call_owner, got:\n{joined_ordered}"
    );

    // 22. resource_visible (`attachment_*` + PK lookups, zero Seq Scan / Sort / HashAggregate)
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {RESOURCE_VISIBLE_POSTGRES_SQL}"
    )))
    .bind(&first_res)
    .bind(&first_uid)
    .bind(&spaces_arr)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let joined_vis = rows.join("\n");
    assert!(
        joined_vis.contains("attachment_")
            && !joined_vis.contains("Seq Scan")
            && !joined_vis.contains("Sort")
            && !joined_vis.contains("HashAggregate"),
        "pg resource_visible must use attachment_* + PK indexes with LIMIT 1 without Seq Scan/Sort/HashAggregate, got:\n{joined_vis}"
    );
    check_pg_plan("resource_visible", "attachment_", &rows);

    // 23. agent_calls retention cleanup (2 indexed passes: `agent_call_retention` + `agent_call_pending`)
    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {CLEANUP_FINISHED_AGENT_CALLS_POSTGRES_SQL}"
    )))
    .bind(6000i64)
    .bind(20i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    let joined_fin = rows.join("\n");
    assert!(
        joined_fin.contains("agent_call_retention")
            && !joined_fin.contains("Seq Scan")
            && !joined_fin.contains("Sort"),
        "pg cleanup_finished_agent_calls must use agent_call_retention without Seq Scan or Sort, got:\n{joined_fin}"
    );
    check_pg_plan(
        "cleanup_finished_agent_calls",
        "agent_call_retention",
        &rows,
    );

    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {CLEANUP_PENDING_AGENT_CALLS_POSTGRES_SQL}"
    )))
    .bind(6000i64)
    .bind(20i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    let joined_pend = rows.join("\n");
    assert!(
        joined_pend.contains("agent_call_pending")
            && !joined_pend.contains("Seq Scan")
            && !joined_pend.contains("Sort"),
        "pg cleanup_pending_agent_calls must use agent_call_pending without Seq Scan or Sort, got:\n{joined_pend}"
    );
    check_pg_plan("cleanup_pending_agent_calls", "agent_call_pending", &rows);

    // 24. control_operations & control_commands retention cleanup + oldest pending revocation
    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {DELETE_CONTROL_OPERATIONS_RETENTION_POSTGRES_SQL}"
    )))
    .bind(6500i64)
    .bind(20i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    let joined_ops = rows.join("\n");
    assert!(
        joined_ops.contains("operation_state_time")
            && joined_ops.contains("command_operation_ref")
            && !joined_ops.contains("Seq Scan")
            && !joined_ops.contains("Sort"),
        "pg delete_control_operations_retention must use operation_state_time + command_operation_ref without Seq Scan or Sort, got:\n{joined_ops}"
    );
    check_pg_plan(
        "delete_control_operations_retention",
        "command_operation_ref",
        &rows,
    );

    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {DELETE_CONTROL_COMMANDS_RETENTION_POSTGRES_SQL}"
    )))
    .bind(6500i64)
    .bind(20i64)
    .fetch_all(&mut conn)
    .await
    .unwrap();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    let joined_cmds = rows.join("\n");
    assert!(
        joined_cmds.contains("command_pending")
            && (joined_cmds.contains("revocation_undelivered")
                || joined_cmds.contains("revocation_pending"))
            && (joined_cmds.contains("operation_state_time")
                || joined_cmds.contains("control_operations_pkey"))
            && joined_cmds.contains("control_commands_pkey")
            && !joined_cmds.contains("Seq Scan")
            && !joined_cmds.contains("Sort")
            && !joined_cmds.contains("(never executed)"),
        "pg delete_control_commands_retention must execute command_pending + revocation_undelivered/pending + operation index + control_commands_pkey without Seq Scan, Sort, or short-circuit, got:\n{joined_cmds}"
    );
    check_pg_plan(
        "delete_control_commands_retention",
        "command_pending",
        &rows,
    );

    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {OLDEST_PENDING_REVOCATION_POSTGRES_SQL}"
    )))
    .fetch_all(&mut conn)
    .await
    .unwrap();
    let joined_rev = rows.join("\n");
    assert!(
        joined_rev.contains("revocation_undelivered")
            && !joined_rev.contains("Seq Scan")
            && !joined_rev.contains("Sort"),
        "pg oldest_pending_revocation must use revocation_undelivered without Seq Scan or Sort, got:\n{joined_rev}"
    );
    check_pg_plan("oldest_pending_revocation", "revocation_undelivered", &rows);

    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF) {OLDEST_SCHEDULE_RECEIPT_POSTGRES_SQL}"
    )))
    .fetch_all(&mut conn)
    .await
    .unwrap();
    check_pg_plan("oldest_schedule_receipt", "command_schedule_expiry", &rows);
    let joined = rows.join("\n");
    assert!(
        !joined.contains("Sort") && !joined.contains("LockRows"),
        "pg oldest_schedule_receipt must avoid sorting or locking rows, got:\n{joined}"
    );

    conn.close().await.unwrap();
    let _ = sqlx::query("DROP DATABASE IF EXISTS control_hot_query_plans WITH (FORCE)")
        .execute(&mut admin)
        .await;
    admin.close().await.unwrap();
}
