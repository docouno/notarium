use notarium_control::store::{ControlStore, PostgresConfig, TargetRecord, TargetTable};
use notarium_core::epoch::DataRoot;
use notarium_core::{ids::*, ports::*};
use sqlx::{Connection, Row};
use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn maintenance(purpose: ServicePurpose) -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(purpose),
        budget: CallBudget {
            request: RequestId::from_bytes([1; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(10),
        },
    }
}
fn user(number: u8, username: &str) -> TargetRecord {
    TargetRecord::Users {
        user_id: PrincipalId::from_bytes([number; 16]).to_string(),
        username: username.into(),
        email: None,
        display_name: username.into(),
        password_hash: None,
        is_admin: 0,
        disabled_at: None,
        personal_space_id: None,
        revision: 0,
        metadata_revision: 0,
        auth_version: 0,
        created_at: 0,
    }
}

fn scratch() -> PathBuf {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .expect("run tests through the pinned development environment");
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = PathBuf::from(target).join(format!(
        "control-tests/schema-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(path.join("v1")).unwrap();
    path
}

#[tokio::test]
async fn both_dialects_have_the_same_schema_and_constraints() {
    let root = scratch();
    let sqlite = ControlStore::sqlite(&DataRoot::new(&root)).await.unwrap();
    assert!(sqlite.installation().await.unwrap().is_none());
    sqlite.close().await;
    // Repeated migrations must preserve existing state.
    ControlStore::sqlite(&DataRoot::new(&root))
        .await
        .unwrap()
        .close()
        .await;
    let mut local = sqlx::SqliteConnection::connect(&format!(
        "sqlite:{}",
        root.join("v1/control.sqlite").display()
    ))
    .await
    .unwrap();
    sqlx::query("PRAGMA foreign_keys=ON")
        .execute(&mut local)
        .await
        .unwrap();
    let local_names: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE '\\_%' ESCAPE '\\' ORDER BY name")
        .fetch_all(&mut local).await.unwrap();

    let descriptor = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../.artifacts/control-db-fixture/active.json");
    let descriptor: serde_json::Value = serde_json::from_slice(
        &std::fs::read(descriptor).expect("PostgreSQL fixture is required; run make test"),
    )
    .unwrap();
    let socket = PathBuf::from(descriptor["socket"].as_str().unwrap());
    let options = sqlx::postgres::PgConnectOptions::new()
        .socket(&socket)
        .username("postgres")
        .database("postgres");
    let mut cloud = sqlx::PgConnection::connect_with(&options).await.unwrap();
    let version: String = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(&mut cloud)
        .await
        .unwrap();
    assert!(version.starts_with("16"));
    let store = ControlStore::postgres(PostgresConfig::unix_socket(
        socket.clone(),
        "postgres",
        "postgres",
    ))
    .await
    .unwrap();
    assert!(store.installation().await.unwrap().is_none());
    store.close().await;
    ControlStore::postgres(PostgresConfig::unix_socket(
        socket.clone(),
        "postgres",
        "postgres",
    ))
    .await
    .unwrap()
    .close()
    .await;
    let cloud_names: Vec<String> = sqlx::query_scalar("SELECT table_name FROM information_schema.tables WHERE table_schema='v1_control' AND table_name NOT LIKE '\\_%' ESCAPE '\\' ORDER BY table_name")
        .fetch_all(&mut cloud).await.unwrap();
    assert_eq!(local_names, cloud_names);
    let mut target_tables: Vec<_> = TargetTable::ALL.iter().map(|table| table.name()).collect();
    target_tables.sort_unstable();
    assert_eq!(
        local_names, target_tables,
        "every table has a target row contract"
    );
    for table in &local_names {
        let local_cols: Vec<(String, bool)> = sqlx::query(
            "SELECT name, (\"notnull\" <> 0 OR pk <> 0) AS required FROM pragma_table_info($1) ORDER BY name",
        )
        .bind(table)
        .fetch_all(&mut local)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.get::<String, _>(0), row.get::<bool, _>(1)))
        .collect();
        let cloud_cols: Vec<(String, bool)> = sqlx::query(
            "SELECT column_name, (is_nullable = 'NO') AS required FROM information_schema.columns WHERE table_schema='v1_control' AND table_name=$1 ORDER BY column_name",
        )
        .bind(table)
        .fetch_all(&mut cloud)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.get::<String, _>(0), row.get::<bool, _>(1)))
        .collect();
        assert_eq!(
            local_cols, cloud_cols,
            "column nullability mismatch on {table}"
        );
    }
    let non_c_text_cols: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.columns WHERE table_schema='v1_control' AND table_name NOT LIKE '\\_%' ESCAPE '\\' AND data_type='text' AND coalesce(collation_name, '') <> 'C'",
    )
    .fetch_one(&mut cloud)
    .await
    .unwrap();
    assert_eq!(
        non_c_text_cols, 0,
        "all PostgreSQL TEXT columns must use COLLATE \"C\""
    );

    for (sql, valid) in [
        (
            "INSERT INTO users(user_id,username,display_name,created_at) VALUES ('principal_A','Example','Example',0)",
            true,
        ),
        (
            "INSERT INTO users(user_id,username,display_name,created_at) VALUES ('principal_B','Example','Duplicate',0)",
            false,
        ),
        (
            "INSERT INTO space_admission(space_id,state) VALUES ('space','active')",
            true,
        ),
        (
            "INSERT INTO space_members(space_id,user_id,role,admission,created_at) VALUES ('space','principal_A','owner','active',0)",
            true,
        ),
        (
            "INSERT INTO space_members(space_id,user_id,role,admission,created_at) VALUES ('space','missing','viewer','active',0)",
            false,
        ),
        ("UPDATE space_members SET role='admin'", false),
        ("UPDATE users SET auth_version=-1", false),
        ("UPDATE users SET auth_version='not-a-number'", false),
        (
            "INSERT INTO users(user_id,username,display_name,created_at) VALUES (NULL,'null-key','Null',0)",
            false,
        ),
        (
            "INSERT INTO agent_telemetry_config(singleton,version,updated_at) VALUES(1,0,0)",
            true,
        ),
        (
            "UPDATE agent_telemetry_config SET detailed_retention_days=91",
            false,
        ),
        (
            "INSERT INTO provider_budget_buckets VALUES('space','space',0,60000,1,10,0)",
            true,
        ),
        ("UPDATE provider_budget_buckets SET tpm_reserved=-1", false),
        (
            "INSERT INTO provider_resources(id,owner_id,name,wire,base_url,headers,credential_id,consent_epoch,runtime_epoch,timeouts,revision) VALUES ('res_check','principal_A','r','openai','https://api.openai.com/v1','{}',NULL,1,1,'{}',1)",
            true,
        ),
    ] {
        assert_eq!(
            sqlx::query(sql).execute(&mut local).await.is_ok(),
            valid,
            "SQLite: {sql}"
        );
        sqlx::query("SET search_path TO v1_control,pg_catalog")
            .execute(&mut cloud)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query(sql).execute(&mut cloud).await.is_ok(),
            valid,
            "PostgreSQL: {sql}"
        );
    }
    let long_id = "a".repeat(1500);
    let long_proj = "b".repeat(600);
    let zero_hash = [0u8; 32];
    let att_sql = "INSERT INTO provider_attachments(id,resource_id,target_kind,target_owner,target_space,target_project,resource_epoch,credential_epoch,state,disclosure,expires_at,revision) VALUES ($1,'res_check','project',NULL,'space',$2,1,NULL,'approved','{}',NULL,1)";
    assert!(
        sqlx::query(att_sql)
            .bind(&long_id)
            .bind(&long_proj)
            .execute(&mut local)
            .await
            .is_err(),
        "SQLite must enforce 2048B composite index bound on provider_attachments"
    );
    assert!(
        sqlx::query(att_sql)
            .bind(&long_id)
            .bind(&long_proj)
            .execute(&mut cloud)
            .await
            .is_err(),
        "PostgreSQL must enforce 2048B composite index bound on provider_attachments"
    );
    let call_sql = "INSERT INTO provider_call_log(call_id,owner_id,principal,run_id,scope_id,intent_key,request_hash,resource_id,credential_id,policy_epochs,participating_spaces,model_id,reserved_tokens,bucket_keys,delivery_state,outcome,usage_source,input_tokens,output_tokens,diagnostic,dispatch_owner,created_at,settled_at) VALUES ($1,'principal_A','principal_A',$2,'sc','ik',$3,'res_check',NULL,'{}','[]',NULL,1,'[]','settled','completed','exact',1,1,NULL,NULL,10,20)";
    assert!(
        sqlx::query(call_sql)
            .bind(&long_id)
            .bind(&long_proj)
            .bind(&zero_hash[..])
            .execute(&mut local)
            .await
            .is_err(),
        "SQLite must enforce 2048B composite index bound on provider_call_log(run_id, call_id)"
    );
    assert!(
        sqlx::query(call_sql)
            .bind(&long_id)
            .bind(&long_proj)
            .bind(&zero_hash[..])
            .execute(&mut cloud)
            .await
            .is_err(),
        "PostgreSQL must enforce 2048B composite index bound on provider_call_log(run_id, call_id)"
    );
    let names = sqlx::query("SELECT username FROM v1_control.users")
        .fetch_one(&mut cloud)
        .await
        .unwrap();
    assert_eq!(names.get::<String, _>(0), "Example");

    let local_store = ControlStore::sqlite(&DataRoot::new(&root)).await.unwrap();
    let cloud_store =
        ControlStore::postgres(PostgresConfig::unix_socket(socket, "postgres", "postgres"))
            .await
            .unwrap();
    let epoch = TargetRecord::V1StorageEpoch {
        singleton: 1,
        epoch_version: 1,
        state: "migrating".into(),
        installation_id: InstallationId::from_bytes([3; 16]).to_string(),
        receipt_sha256: None,
        receipt_json: None,
    };
    for store in [&local_store, &cloud_store] {
        assert!(
            store
                .import_target_batch(
                    maintenance(ServicePurpose::Backup),
                    std::slice::from_ref(&epoch)
                )
                .await
                .is_err()
        );
        store
            .import_target_batch(
                maintenance(ServicePurpose::Restore),
                std::slice::from_ref(&epoch),
            )
            .await
            .unwrap();
        // The second row violates a uniqueness constraint; the first must roll back.
        assert!(
            store
                .import_target_batch(
                    maintenance(ServicePurpose::Restore),
                    &[user(4, "Importer"), user(5, "Example")]
                )
                .await
                .is_err()
        );
        store
            .import_target_batch(maintenance(ServicePurpose::Restore), &[user(4, "Importer")])
            .await
            .unwrap();
        // Legacy 0001 deleted schedule exports with non-empty title/init_prompt must be scrubbed on import.
        let deleted_schedule_id = ScheduleId::from_bytes([0x44; 16]).to_string();
        let approved_role = serde_json::to_string(&AbilityRef {
            identity: AbilityIdentity::System {
                name: "legacy-role".into(),
            },
            scope: AbilityScope::System,
            revision: RevisionId::from_bytes([0x46; 16]),
        })
        .unwrap();
        let budgets = serde_json::to_string(&RunLimits::HARD_CEILING).unwrap();
        let deleted_sched = TargetRecord::AgentSchedules {
            schedule_id: deleted_schedule_id.clone(),
            owner_id: PrincipalId::from_bytes([4; 16]).to_string(),
            space_id: SpaceId::from_bytes([0x47; 16]).to_string(),
            project_folder_id: None,
            title: "Sensitive deleted title".into(),
            init_prompt: "Sensitive deleted prompt".into(),
            cron_expr: "0 0 9 * * *".into(),
            timezone: "UTC".into(),
            approved_role,
            approved_skills: "[]".into(),
            paused_reason: None,
            write_class_mask: 1,
            budgets,
            misfire_policy: "coalesce_latest".into(),
            next_slot_utc_ms: None,
            deleted_at: Some(1_000),
            config_revision: 1,
            revision: 1,
            created_at: 100,
            updated_at: 1_000,
        };
        store
            .import_target_batch(
                maintenance(ServicePurpose::Restore),
                std::slice::from_ref(&deleted_sched),
            )
            .await
            .unwrap();
    }
    for (conn_name, (title, prompt)) in [
        (
            "sqlite",
            sqlx::query_as::<_, (String, String)>(
                "SELECT title, init_prompt FROM agent_schedules WHERE schedule_id=$1",
            )
            .bind(ScheduleId::from_bytes([0x44; 16]).to_string())
            .fetch_one(&mut local)
            .await
            .unwrap(),
        ),
        (
            "postgres",
            sqlx::query_as::<_, (String, String)>(
                "SELECT title, init_prompt FROM v1_control.agent_schedules WHERE schedule_id=$1",
            )
            .bind(ScheduleId::from_bytes([0x44; 16]).to_string())
            .fetch_one(&mut cloud)
            .await
            .unwrap(),
        ),
    ] {
        assert!(
            title.is_empty() && prompt.is_empty(),
            "{conn_name} import must scrub deleted schedule title/prompt, got ({title:?}, {prompt:?})"
        );
    }
    sqlx::query("UPDATE v1_storage_epoch SET state='ready'")
        .execute(&mut local)
        .await
        .unwrap();
    sqlx::query("UPDATE v1_control.v1_storage_epoch SET state='ready'")
        .execute(&mut cloud)
        .await
        .unwrap();
    for (store, retention) in [
        (
            &local_store,
            BackupRetentionBudget::SqliteWal {
                max_pinned_bytes: 16 * 1024 * 1024,
            },
        ),
        (
            &cloud_store,
            BackupRetentionBudget::PostgresSnapshot {
                max_age: Duration::from_secs(5),
            },
        ),
    ] {
        assert!(
            store
                .import_target_batch(
                    maintenance(ServicePurpose::Restore),
                    &[user(6, "Forbidden")]
                )
                .await
                .is_err()
        );
        let context = maintenance(ServicePurpose::Backup);
        let cancel = context.budget.cancellation.clone();
        let mut export = store
            .export_target(
                context,
                BackupBudget {
                    deadline: Duration::from_secs(5),
                    max_spool_bytes: 8 * 1024 * 1024,
                    retention,
                },
            )
            .await
            .unwrap();
        sqlx::query("UPDATE users SET display_name='Changed after pin' WHERE username='Importer'")
            .execute(&mut local)
            .await
            .unwrap();
        sqlx::query("UPDATE v1_control.users SET display_name='Changed after pin' WHERE username='Importer'").execute(&mut cloud).await.unwrap();
        let first = export.page(TargetTable::Users, None, 1).await.unwrap();
        assert_eq!(first.records.len(), 1);
        let second = export
            .page(TargetTable::Users, first.continuation, 1)
            .await
            .unwrap();
        assert_eq!(second.records.len(), 1);
        assert!(second.continuation.is_none());
        let mut saw_importer = false;
        for row in first.records.into_iter().chain(second.records) {
            let TargetRecord::Users {
                username,
                display_name,
                ..
            } = row
            else {
                panic!("wrong target table")
            };
            if username == "Importer" {
                assert_eq!(display_name, "Importer");
                saw_importer = true;
            }
        }
        assert!(saw_importer);
        cancel.cancel();
        assert!(export.page(TargetTable::Users, None, 1).await.is_err());
        export.close().await.unwrap();
        sqlx::query("UPDATE users SET display_name='Importer' WHERE username='Importer'")
            .execute(&mut local)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE v1_control.users SET display_name='Importer' WHERE username='Importer'",
        )
        .execute(&mut cloud)
        .await
        .unwrap();
    }
    local_store.close().await;
    cloud_store.close().await;
    local.close().await.unwrap();
    cloud.close().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn upgrade_from_0001_to_0002_preserves_populated_rows_both_dialects() {
    let root = scratch();
    let sqlite_db = root.join("v1/control.sqlite");
    let sqlite_mig_dir = root.join("mig-sqlite-0001");
    let pg_mig_dir = root.join("mig-pg-0001");
    std::fs::create_dir_all(&sqlite_mig_dir).unwrap();
    std::fs::create_dir_all(&pg_mig_dir).unwrap();
    std::fs::write(
        sqlite_mig_dir.join("0001_control.sql"),
        include_str!("../migrations/sqlite/0001_control.sql"),
    )
    .unwrap();
    std::fs::write(
        pg_mig_dir.join("0001_control.sql"),
        include_str!("../migrations/postgres/0001_control.sql"),
    )
    .unwrap();

    let hash32 = [0xAB_u8; 32];
    let claim_hash = [0xCD_u8; 32];
    let user_id = PrincipalId::from_bytes([11; 16]).to_string();
    let space_id = SpaceId::from_bytes([12; 16]).to_string();
    let folder_id = FolderId::from_bytes([0x1A; 16]).to_string();
    let grant_id = OAuthGrantId::from_bytes([13; 16]).to_string();
    let schedule_id = ScheduleId::from_bytes([14; 16]).to_string();
    let run_id = AgentRunId::from_bytes([15; 16]).to_string();
    let ep_old = EpisodeId::from_bytes([0x21; 16]).to_string();
    let ep_new = EpisodeId::from_bytes([0x22; 16]).to_string();
    let call_old = RequestId::from_bytes([0x23; 16]).to_string();
    let call_new = RequestId::from_bytes([0x24; 16]).to_string();
    let retr_id = RequestId::from_bytes([0x25; 16]).to_string();
    let expected_project_json =
        format!("{{\"space_id\":\"{space_id}\",\"folder_id\":\"{folder_id}\"}}");

    // 1. SQLite: bootstrap 0001-only schema, populate all 5 tables touched by 0002, then open ControlStore::sqlite.
    {
        let opts = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&sqlite_db)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = sqlx::SqlitePool::connect_with(opts).await.unwrap();
        let mig = sqlx::migrate::Migrator::new(sqlite_mig_dir.as_path())
            .await
            .unwrap();
        mig.run(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO users(user_id,username,display_name,created_at) VALUES($1,'mig_owner','Mig Owner',100)",
        )
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO pats(token_id,secret_hash,user_id,name,scope,created_at) VALUES('pat000000001',$1,$2,'legacy-pat','write',100)",
        )
        .bind(hash32.as_slice())
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO oauth_clients(client_id,kind,redirect_uris,client_name,created_at) VALUES('legacy-client','dcr','[\"http://127.0.0.1/cb\"]','Legacy',100)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO oauth_grants(grant_id,user_id,client_id,resource_uri,scope,created_at) VALUES($1,$2,'legacy-client','https://res.example/','read',100)",
        )
        .bind(&grant_id)
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO oauth_access_tokens(token_id,token_hash,grant_id,resource_uri,scope,issued_at,expires_at) VALUES('tok000000001',$1,$2,'https://res.example/','read',100,900)",
        )
        .bind(hash32.as_slice())
        .bind(&grant_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_schedules(schedule_id,owner_id,space_id,project_folder_id,title,init_prompt,cron_expr,timezone,approved_role,paused_reason,write_class_mask,budgets,misfire_policy,next_slot_utc_ms,deleted_at,config_revision,revision,created_at,updated_at) \
             VALUES($1,$2,$3,NULL,'Legacy Keeper','Run checks','0 9 * * *','UTC','{}',NULL,1,'{}','coalesce_latest',2000,NULL,1,2,100,100)",
        )
        .bind(&schedule_id)
        .bind(&user_id)
        .bind(&space_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_schedule_runs(run_id,schedule_id,slot_utc_ms,lease_epoch,claim_request_hash,claimed_schedule_revision,reserved_next_slot,status,started_at,finished_at,safe_result,owner_auth_version,config_revision,admission_epoch,history_scope,expires_at) \
             VALUES($1,$2,2000,1,$3,2,3000,'running',2000,NULL,NULL,0,1,0,'{}',4000)",
        )
        .bind(&run_id)
        .bind(&schedule_id)
        .bind(claim_hash.as_slice())
        .execute(&pool)
        .await
        .unwrap();
        let deleted_schedule_id = ScheduleId::from_bytes([0x18; 16]).to_string();
        sqlx::query(
            "INSERT INTO agent_schedules(schedule_id,owner_id,space_id,project_folder_id,title,init_prompt,cron_expr,timezone,approved_role,paused_reason,write_class_mask,budgets,misfire_policy,next_slot_utc_ms,deleted_at,config_revision,revision,created_at,updated_at) \
             VALUES($1,$2,$3,NULL,'Legacy Deleted Title','Legacy Deleted Prompt','0 0 9 * * *','UTC','{}',NULL,1,'{}','coalesce_latest',2000,900,1,2,100,900)",
        )
        .bind(&deleted_schedule_id)
        .bind(&user_id)
        .bind(&space_id)
        .execute(&pool)
        .await
        .unwrap();
        // A valid 0001 provider_call_log row with a 2020-byte call_id and 36-byte run_id
        // has run_id + call_id = 2056 bytes (>2048); 0002 must preserve it on upgrade.
        let legacy_call_id = "c".repeat(2020);
        sqlx::query(
            "INSERT INTO provider_call_log(call_id,owner_id,principal,run_id,scope_id,intent_key,request_hash,resource_id,credential_id,policy_epochs,participating_spaces,model_id,reserved_tokens,bucket_keys,delivery_state,outcome,usage_source,input_tokens,output_tokens,diagnostic,dispatch_owner,created_at,settled_at) \
             VALUES($1,'u1',$2,$3,'sc','ik',$4,'res_legacy',NULL,'{}','[]',NULL,1,'[]','settled','completed','exact',1,1,NULL,NULL,100,200)",
        )
        .bind(&legacy_call_id)
        .bind(&user_id)
        .bind(&run_id)
        .bind(hash32.as_slice())
        .execute(&pool)
        .await
        .unwrap();
        // Seed duplicate-named 0001 agent_episodes + cursor tables + child agent_calls/details/retrievals.
        sqlx::query(
            "INSERT INTO agent_episodes(episode_id,owner_id,name,parent_id,active_role,project_space,project_folder,lifecycle,revision,created_at,last_seen_at,closed_at,calls) \
             VALUES($1,$2,'sprint',NULL,NULL,NULL,NULL,'closed',1,100,150,150,1), \
                   ($3,$2,'sprint',$1,'{\"id\":\"ab_legacy\",\"placement\":\"space\"}',$4,$5,'active',2,200,250,NULL,2)",
        )
        .bind(&ep_old)
        .bind(&user_id)
        .bind(&ep_new)
        .bind(&space_id)
        .bind(&folder_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mcp_delta_owner_cursors(owner_id,space_id,history_incarnation,acked_space_seq,updated_at) VALUES($1,$2,$3,5,100)",
        )
        .bind(&user_id)
        .bind(&space_id)
        .bind([1u8; 16].as_slice())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mcp_delta_session_cursors(episode_id,space_id,history_incarnation,acked_space_seq,updated_at) VALUES($1,$2,$3,5,100)",
        )
        .bind(&ep_new)
        .bind(&space_id)
        .bind([1u8; 16].as_slice())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_calls(call_id,owner_id,principal,agent,transport,request_id,episode_id,tool,effect,domain,started_at,finished_at,duration_ms,outcome,reason,input_bytes,output_bytes,summaries,fingerprint,projection_version,redacted,truncated,detail_capture_failed) \
             VALUES($1,$2,$2,NULL,'mcp',$1,$3,'search','read','control',100,110,10,'succeeded',NULL,8,8,'null',$4,1,1,0,0), \
                   ($5,$2,$2,NULL,'mcp',$5,$6,'search','read','control',200,210,10,'succeeded',NULL,8,8,'null',$4,1,1,0,0)",
        )
        .bind(&call_old)
        .bind(&user_id)
        .bind(&ep_old)
        .bind(hash32.as_slice())
        .bind(&call_new)
        .bind(&ep_new)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_call_details(call_id,payload,created_at,expires_at) VALUES($1,'{}',200,900)",
        )
        .bind(&call_new)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO agent_retrievals(retrieval_id,owner_id,principal,agent,call_id,tool,query_summary,filters,hit_refs,result_count,top_score,created_at) \
             VALUES($1,$2,$2,NULL,$3,'search','q','{}','[]',0,NULL,200)",
        )
        .bind(&retr_id)
        .bind(&user_id)
        .bind(&call_new)
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }
    let upgraded_sqlite = ControlStore::sqlite(&DataRoot::new(&root)).await.unwrap();
    upgraded_sqlite.close().await;
    {
        let mut conn = sqlx::SqliteConnection::connect(&format!("sqlite:{}", sqlite_db.display()))
            .await
            .unwrap();
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&mut conn)
            .await
            .unwrap();
        let fk_violations: Vec<(String,)> =
            sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert!(
            fk_violations.is_empty(),
            "SQLite FK violations after 0002: {fk_violations:?}"
        );
        let pat_aw: i64 =
            sqlx::query_scalar("SELECT ability_write FROM pats WHERE token_id='pat000000001'")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        let grant_aw: i64 =
            sqlx::query_scalar("SELECT ability_write FROM oauth_grants WHERE grant_id=$1")
                .bind(&grant_id)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        let tok_aw: i64 = sqlx::query_scalar(
            "SELECT ability_write FROM oauth_access_tokens WHERE token_id='tok000000001'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!((pat_aw, grant_aw, tok_aw), (0, 0, 0));
        let (title, skills, next_slot, role_json, paused_reason): (
            String,
            String,
            Option<i64>,
            String,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT title, approved_skills, next_slot_utc_ms, approved_role, paused_reason FROM agent_schedules WHERE schedule_id=$1",
        )
        .bind(&schedule_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(title, "Legacy Keeper");
        assert_eq!(skills, "[]");
        assert_eq!(next_slot, Some(2000));
        let parsed_role: AbilityRef = serde_json::from_str(&role_json)
            .expect("0002 must rewrite legacy approved_role into valid AbilityRef JSON");
        assert_eq!(
            parsed_role.identity,
            AbilityIdentity::System {
                name: "legacy-migration".into(),
            }
        );
        assert_eq!(paused_reason.as_deref(), Some("role_changed"));
        let (run_skills, keeper_log, keeper_proj): (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT approved_skills, keeper_log_id, keeper_project_folder_id FROM agent_schedule_runs WHERE run_id=$1",
        )
        .bind(&run_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(run_skills, "[]");
        assert!(keeper_log.is_none() && keeper_proj.is_none());
        let preserved_call_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM provider_call_log WHERE run_id=$1 AND length(CAST(call_id AS BLOB))=2020",
        )
        .bind(&run_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(preserved_call_rows, 1);
        let (del_title, del_prompt): (String, String) =
            sqlx::query_as("SELECT title, init_prompt FROM agent_schedules WHERE schedule_id=$1")
                .bind(ScheduleId::from_bytes([0x18; 16]).to_string())
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert!(
            del_title.is_empty() && del_prompt.is_empty(),
            "SQLite 0002 upgrade must scrub both title and init_prompt on deleted schedules, got ({del_title:?}, {del_prompt:?})"
        );
        // Verify schedule_due partial index and nullable terminal next_slot_utc_ms work after 0002.
        sqlx::query("UPDATE agent_schedules SET next_slot_utc_ms=NULL WHERE schedule_id=$1")
            .bind(&schedule_id)
            .execute(&mut conn)
            .await
            .unwrap();
        // Verify agent_episodes -> agent_sessions migration and preserved agent_calls FK chain.
        let (old_name, old_proj, old_ts): (Option<String>, Option<String>, i64) = sqlx::query_as(
            "SELECT name, project_id, updated_at FROM agent_sessions WHERE session_id=$1",
        )
        .bind(&ep_old)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!((old_name, old_proj, old_ts), (None, None, 150));
        let (new_name, new_proj, new_ts, new_role): (
            Option<String>,
            Option<String>,
            i64,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT name, project_id, updated_at, active_role_id FROM agent_sessions WHERE session_id=$1",
        )
        .bind(&ep_new)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            (
                new_name.as_deref(),
                new_proj.as_deref(),
                new_ts,
                new_role.as_deref(),
            ),
            (
                Some("sprint"),
                Some(expected_project_json.as_str()),
                250,
                None,
            )
        );
        let calls_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_calls")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let details_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_call_details")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let retr_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_retrievals")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!((calls_cnt, details_cnt, retr_cnt), (2, 1, 1));
        conn.close().await.unwrap();
    }

    // 2. PostgreSQL: create isolated database, run 0001-only, populate all 5 tables, then open ControlStore::postgres.
    let descriptor = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../.artifacts/control-db-fixture/active.json");
    let descriptor: serde_json::Value = serde_json::from_slice(
        &std::fs::read(descriptor).expect("PostgreSQL fixture is required; run make test"),
    )
    .unwrap();
    let socket = PathBuf::from(descriptor["socket"].as_str().unwrap());
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_name = format!(
        "control_mig_{}_{}",
        std::process::id(),
        unique % 1_000_000_000
    );
    let admin_opts = sqlx::postgres::PgConnectOptions::new()
        .socket(&socket)
        .username("postgres")
        .database("postgres");
    let mut admin = sqlx::PgConnection::connect_with(&admin_opts).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db_name}")))
        .execute(&mut admin)
        .await
        .unwrap();
    {
        let db_opts = sqlx::postgres::PgConnectOptions::new()
            .socket(&socket)
            .username("postgres")
            .database(&db_name);
        let pool = sqlx::PgPool::connect_with(db_opts).await.unwrap();
        sqlx::query("CREATE SCHEMA IF NOT EXISTS v1_control")
            .execute(&pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("SET search_path TO v1_control, pg_catalog")
            .execute(&mut *conn)
            .await
            .unwrap();
        let mig = sqlx::migrate::Migrator::new(pg_mig_dir.as_path())
            .await
            .unwrap();
        mig.run(&mut *conn).await.unwrap();
        sqlx::query(
            "INSERT INTO v1_control.users(user_id,username,display_name,created_at) VALUES($1,'mig_owner','Mig Owner',100)",
        )
        .bind(&user_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.pats(token_id,secret_hash,user_id,name,scope,created_at) VALUES('pat000000001',$1,$2,'legacy-pat','write',100)",
        )
        .bind(hash32.as_slice())
        .bind(&user_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.oauth_clients(client_id,kind,redirect_uris,client_name,created_at) VALUES('legacy-client','dcr','[\"http://127.0.0.1/cb\"]','Legacy',100)",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.oauth_grants(grant_id,user_id,client_id,resource_uri,scope,created_at) VALUES($1,$2,'legacy-client','https://res.example/','read',100)",
        )
        .bind(&grant_id)
        .bind(&user_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.oauth_access_tokens(token_id,token_hash,grant_id,resource_uri,scope,issued_at,expires_at) VALUES('tok000000001',$1,$2,'https://res.example/','read',100,900)",
        )
        .bind(hash32.as_slice())
        .bind(&grant_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.agent_schedules(schedule_id,owner_id,space_id,project_folder_id,title,init_prompt,cron_expr,timezone,approved_role,paused_reason,write_class_mask,budgets,misfire_policy,next_slot_utc_ms,deleted_at,config_revision,revision,created_at,updated_at) \
             VALUES($1,$2,$3,NULL,'Legacy Keeper','Run checks','0 9 * * *','UTC','{}',NULL,1,'{}','coalesce_latest',2000,NULL,1,2,100,100)",
        )
        .bind(&schedule_id)
        .bind(&user_id)
        .bind(&space_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.agent_schedule_runs(run_id,schedule_id,slot_utc_ms,lease_epoch,claim_request_hash,claimed_schedule_revision,reserved_next_slot,status,started_at,finished_at,safe_result,owner_auth_version,config_revision,admission_epoch,history_scope,expires_at) \
             VALUES($1,$2,2000,1,$3,2,3000,'running',2000,NULL,NULL,0,1,0,'{}',4000)",
        )
        .bind(&run_id)
        .bind(&schedule_id)
        .bind(claim_hash.as_slice())
        .execute(&mut *conn)
        .await
        .unwrap();
        let deleted_schedule_id = ScheduleId::from_bytes([0x18; 16]).to_string();
        sqlx::query(
            "INSERT INTO v1_control.agent_schedules(schedule_id,owner_id,space_id,project_folder_id,title,init_prompt,cron_expr,timezone,approved_role,paused_reason,write_class_mask,budgets,misfire_policy,next_slot_utc_ms,deleted_at,config_revision,revision,created_at,updated_at) \
             VALUES($1,$2,$3,NULL,'Legacy Deleted Title','Legacy Deleted Prompt','0 0 9 * * *','UTC','{}',NULL,1,'{}','coalesce_latest',2000,900,1,2,100,900)",
        )
        .bind(&deleted_schedule_id)
        .bind(&user_id)
        .bind(&space_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        let legacy_call_id = "c".repeat(2020);
        sqlx::query(
            "INSERT INTO v1_control.provider_call_log(call_id,owner_id,principal,run_id,scope_id,intent_key,request_hash,resource_id,credential_id,policy_epochs,participating_spaces,model_id,reserved_tokens,bucket_keys,delivery_state,outcome,usage_source,input_tokens,output_tokens,diagnostic,dispatch_owner,created_at,settled_at) \
             VALUES($1,'u1',$2,$3,'sc','ik',$4,'res_legacy',NULL,'{}','[]',NULL,1,'[]','settled','completed','exact',1,1,NULL,NULL,100,200)",
        )
        .bind(&legacy_call_id)
        .bind(&user_id)
        .bind(&run_id)
        .bind(hash32.as_slice())
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.agent_episodes(episode_id,owner_id,name,parent_id,active_role,project_space,project_folder,lifecycle,revision,created_at,last_seen_at,closed_at,calls) \
             VALUES($1,$2,'sprint',NULL,NULL,NULL,NULL,'closed',1,100,150,150,1), \
                   ($3,$2,'sprint',$1,'{\"id\":\"ab_legacy\",\"placement\":\"space\"}',$4,$5,'active',2,200,250,NULL,2)",
        )
        .bind(&ep_old)
        .bind(&user_id)
        .bind(&ep_new)
        .bind(&space_id)
        .bind(&folder_id)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.mcp_delta_owner_cursors(owner_id,space_id,history_incarnation,acked_space_seq,updated_at) VALUES($1,$2,$3,5,100)",
        )
        .bind(&user_id)
        .bind(&space_id)
        .bind([1u8; 16].as_slice())
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.mcp_delta_session_cursors(episode_id,space_id,history_incarnation,acked_space_seq,updated_at) VALUES($1,$2,$3,5,100)",
        )
        .bind(&ep_new)
        .bind(&space_id)
        .bind([1u8; 16].as_slice())
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.agent_calls(call_id,owner_id,principal,agent,transport,request_id,episode_id,tool,effect,domain,started_at,finished_at,duration_ms,outcome,reason,input_bytes,output_bytes,summaries,fingerprint,projection_version,redacted,truncated,detail_capture_failed) \
             VALUES($1,$2,$2,NULL,'mcp',$1,$3,'search','read','control',100,110,10,'succeeded',NULL,8,8,'null',$4,1,1,0,0), \
                   ($5,$2,$2,NULL,'mcp',$5,$6,'search','read','control',200,210,10,'succeeded',NULL,8,8,'null',$4,1,1,0,0)",
        )
        .bind(&call_old)
        .bind(&user_id)
        .bind(&ep_old)
        .bind(hash32.as_slice())
        .bind(&call_new)
        .bind(&ep_new)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.agent_call_details(call_id,payload,created_at,expires_at) VALUES($1,'{}',200,900)",
        )
        .bind(&call_new)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v1_control.agent_retrievals(retrieval_id,owner_id,principal,agent,call_id,tool,query_summary,filters,hit_refs,result_count,top_score,created_at) \
             VALUES($1,$2,$2,NULL,$3,'search','q','{}','[]',0,NULL,200)",
        )
        .bind(&retr_id)
        .bind(&user_id)
        .bind(&call_new)
        .execute(&mut *conn)
        .await
        .unwrap();
        drop(conn);
        pool.close().await;
    }
    let upgraded_pg = ControlStore::postgres(PostgresConfig::unix_socket(
        socket.clone(),
        &db_name,
        "postgres",
    ))
    .await
    .unwrap();
    upgraded_pg.close().await;
    {
        let db_opts = sqlx::postgres::PgConnectOptions::new()
            .socket(&socket)
            .username("postgres")
            .database(&db_name);
        let mut conn = sqlx::PgConnection::connect_with(&db_opts).await.unwrap();
        let pat_aw: i64 = sqlx::query_scalar(
            "SELECT ability_write FROM v1_control.pats WHERE token_id='pat000000001'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        let grant_aw: i64 = sqlx::query_scalar(
            "SELECT ability_write FROM v1_control.oauth_grants WHERE grant_id=$1",
        )
        .bind(&grant_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        let tok_aw: i64 = sqlx::query_scalar(
            "SELECT ability_write FROM v1_control.oauth_access_tokens WHERE token_id='tok000000001'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!((pat_aw, grant_aw, tok_aw), (0, 0, 0));
        let (title, skills, next_slot, role_json, paused_reason): (
            String,
            String,
            Option<i64>,
            String,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT title, approved_skills, next_slot_utc_ms, approved_role, paused_reason FROM v1_control.agent_schedules WHERE schedule_id=$1",
        )
        .bind(&schedule_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(title, "Legacy Keeper");
        assert_eq!(skills, "[]");
        assert_eq!(next_slot, Some(2000));
        let parsed_role: AbilityRef = serde_json::from_str(&role_json)
            .expect("PG 0002 must rewrite legacy approved_role into valid AbilityRef JSON");
        assert_eq!(
            parsed_role.identity,
            AbilityIdentity::System {
                name: "legacy-migration".into(),
            }
        );
        assert_eq!(paused_reason.as_deref(), Some("role_changed"));
        let (run_skills, keeper_log, keeper_proj): (String, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT approved_skills, keeper_log_id, keeper_project_folder_id FROM v1_control.agent_schedule_runs WHERE run_id=$1",
            )
            .bind(&run_id)
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(run_skills, "[]");
        assert!(keeper_log.is_none() && keeper_proj.is_none());
        let preserved_call_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM v1_control.provider_call_log WHERE run_id=$1 AND octet_length(call_id)=2020",
        )
        .bind(&run_id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(preserved_call_rows, 1);
        let (del_title, del_prompt): (String, String) = sqlx::query_as(
            "SELECT title, init_prompt FROM v1_control.agent_schedules WHERE schedule_id=$1",
        )
        .bind(ScheduleId::from_bytes([0x18; 16]).to_string())
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert!(
            del_title.is_empty() && del_prompt.is_empty(),
            "PostgreSQL 0002 upgrade must scrub both title and init_prompt on deleted schedules, got ({del_title:?}, {del_prompt:?})"
        );
        let due_idx: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_indexes WHERE schemaname='v1_control' AND tablename='agent_schedules' AND indexname='schedule_due'",
        )
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(due_idx, 1);
        sqlx::query(
            "UPDATE v1_control.agent_schedules SET next_slot_utc_ms=NULL WHERE schedule_id=$1",
        )
        .bind(&schedule_id)
        .execute(&mut conn)
        .await
        .unwrap();
        let (old_name, old_proj, old_ts): (Option<String>, Option<String>, i64) = sqlx::query_as(
            "SELECT name, project_id, updated_at FROM v1_control.agent_sessions WHERE session_id=$1",
        )
        .bind(&ep_old)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!((old_name, old_proj, old_ts), (None, None, 150));
        let (new_name, new_proj, new_ts, new_role): (
            Option<String>,
            Option<String>,
            i64,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT name, project_id, updated_at, active_role_id FROM v1_control.agent_sessions WHERE session_id=$1",
        )
        .bind(&ep_new)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            (
                new_name.as_deref(),
                new_proj.as_deref(),
                new_ts,
                new_role.as_deref(),
            ),
            (
                Some("sprint"),
                Some(expected_project_json.as_str()),
                250,
                None,
            )
        );
        let calls_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v1_control.agent_calls")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let details_cnt: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM v1_control.agent_call_details")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        let retr_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v1_control.agent_retrievals")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!((calls_cnt, details_cnt, retr_cnt), (2, 1, 1));
        conn.close().await.unwrap();
    }
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {db_name}")))
        .execute(&mut admin)
        .await
        .unwrap();
    admin.close().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
