use super::*;
use notarium_core::{
    auth::{AuthenticatedCredential, SpaceLifecycle},
    ids::{ScheduleId, SpaceId},
    ports::{AcceptBatch, BranchEgressScope, EnsureFolderPath, LinkBatch, MoveFolder, MoveNote},
    receipt::AccountCommandIdentity,
};

pub(super) async fn check(store: &CanonicalStore) {
    let owner = sample_principal_id(224);
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(224),
            incarnation: sample_incarnation(224),
            root_folder_id: sample_folder_id(224),
            slug: "export-and-consume-authority".into(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let admitted = owner_ctx(&scope, owner.clone());
    keeper_log_visibility(store, &admitted).await;
    let note = sample_note_id(225);
    store
        .create_note(
            admitted.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: note.clone(),
                    parent: None,
                    slug: "export-source".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Export document\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let hidden_export = || {
        next_mutation(
            &scope,
            &owner,
            ContentJobKind::Export {
                notes: vec![note.clone()],
                encrypted: false,
            },
        )
    };
    let hidden = store
        .create_archive_job(
            with_archive_credential(admitted.clone()),
            hidden_export(),
            Box::new(OkArchiveLease),
        )
        .await
        .unwrap()
        .value;
    let claimed = store
        .claim_next_job(
            &make_budget(),
            &scope,
            "export-worker",
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed.job.id, hidden.id);
    let artifact = ArtifactId::from_bytes([224; 16]);
    store
        .complete_job(
            &make_budget(),
            &scope,
            &hidden.id,
            "export-worker",
            claimed.job.lease,
            JobCompletionOutcome::Succeeded {
                completed_units: 1,
                total_units: Some(1),
                artifacts: vec![artifact.clone()],
                result_msgpack: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .get_job(admitted.clone(), hidden.id.clone())
            .await
            .unwrap()
            .artifacts,
        vec![artifact]
    );
    let visible_old = store
        .create_job(
            admitted.clone(),
            next_mutation(&scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .unwrap()
        .value
        .id;
    Box::pin(store.create_archive_job(
        with_archive_credential(admitted.clone()),
        hidden_export(),
        Box::new(OkArchiveLease),
    ))
    .await
    .unwrap();
    let visible_new = store
        .create_job(
            admitted.clone(),
            next_mutation(&scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .unwrap()
        .value
        .id;
    Box::pin(store.create_archive_job(
        with_archive_credential(admitted.clone()),
        hidden_export(),
        Box::new(OkArchiveLease),
    ))
    .await
    .unwrap();

    let mut grants = admitted.auth().spaces().clone();
    let grant = grants.get_mut(&scope.space_id).unwrap();
    grant.read_classes = [DocClass::AgentMemory].into_iter().collect();
    grant.write_classes.clear();
    grant.role = SpaceRole::Viewer;
    let restricted = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([225; 16]),
            grants,
            false,
        )),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let all_changes = ChangeRead::Log {
        after: ChangeCursor {
            scope: scope.clone(),
            after: SpaceSeq::ZERO,
        },
        through: store.read_space(&scope.space_id).await.unwrap().last_seq,
        limit: PageLimit::new(200).unwrap(),
    };
    for reader in [&admitted, &restricted] {
        let ChangeReadResult::Log(page) = store
            .recent_activity(reader.clone(), all_changes.clone())
            .await
            .unwrap()
        else {
            panic!("expected log")
        };
        assert_eq!(
            page.changes
                .iter()
                .any(|ch| ch.entity == EntityId::Job(hidden.id.clone())),
            reader.auth().spaces()[&scope.space_id]
                .read_classes
                .contains(&DocClass::UserDoc)
        );
        assert!(
            page.changes
                .iter()
                .any(|ch| ch.entity == EntityId::Job(visible_new.clone()))
        );
        assert!(page.complete);
    }
    assert!(matches!(
        store.get_job(restricted.clone(), hidden.id).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let page = store
        .list_jobs(
            restricted.clone(),
            ReadRequest::Open {
                query: JobQuery {
                    states: vec![],
                    limit: PageLimit::new(1).unwrap(),
                },
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, visible_new);
    let cursor = page.next.unwrap();
    assert_eq!(cursor.last.entity_id, visible_new);
    let page = store
        .list_jobs(
            restricted.clone(),
            ReadRequest::Continue {
                cursor: cursor.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, visible_old);
    assert!(page.next.is_none());

    // Phase-0 cursor validation must reject `cursor.version != 1` with `CursorScopeMismatch`
    // and mismatched `cursor.scope.incarnation` with `HistoryIncarnationMismatch` cleanly
    // BEFORE `job_reads.get` (verified with unregistered `EffectiveReadId` values so a
    // premature retained-read lookup would fail `CursorStale` instead).
    let mut bad_ver_cursor = cursor.clone();
    bad_ver_cursor.version = 2;
    bad_ver_cursor.effective_read = notarium_core::ids::EffectiveReadId::from_bytes([0xee; 16]);
    let bad_ver_err = store
        .list_jobs(
            restricted.clone(),
            ReadRequest::Continue {
                cursor: bad_ver_cursor,
            },
        )
        .await;
    assert_validation_err(&bad_ver_err, ValidationReason::CursorScopeMismatch);
    let mut bad_scope_cursor = cursor;
    bad_scope_cursor.scope.incarnation = sample_incarnation(229);
    bad_scope_cursor.effective_read = notarium_core::ids::EffectiveReadId::from_bytes([0xef; 16]);
    let bad_scope_err = store
        .list_jobs(
            restricted.clone(),
            ReadRequest::Continue {
                cursor: bad_scope_cursor,
            },
        )
        .await;
    assert_validation_err(&bad_scope_err, ValidationReason::HistoryIncarnationMismatch);

    // `content_jobs` class-mask visibility: `Export { notes: [encrypted_note], encrypted: false }`
    // MUST compute `required_classes_mask` with the `EncryptedNote` bit so a caller lacking
    // `DocClass::EncryptedNote` cannot observe, progress-probe, or cancel the job, while
    // `list_jobs(Continue)` fails `CursorStale` if caller `read_classes` changes between
    // `Open` and `Continue`, and both SQLite & PG use `idx_content_jobs_created_seq` cleanly.
    const AGE_ARMOR: &str = "-----BEGIN AGE ENCRYPTED FILE-----\n\
YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBURWlGMHlwcXIrYnB2Y3FY\n\
TnlDVkpwTDdPdXdQZFZ3UEw3S1FFYkZET0NjCmhqYWJHWHdTTFE5YzNTNkx3Mmkr\n\
UzJUdTJmaXdRSEhzbGJCTjZCNDFGTEUKLS0tIFd5SnA5Ri85Rk9aaDdnSmRoZXEy\n\
V0lKY3dIZ1ljOE5JVmgzZGR3aHJjTmcK7s9ix86RtDMnTmjU8vkTTLdMW/73vqpS\n\
yPC8DpksHoMx+2Y=\n\
-----END AGE ENCRYPTED FILE-----\n";
    let enc_note = sample_note_id(230);
    store
        .create_note(
            admitted.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: enc_note.clone(),
                    parent: None,
                    slug: "enc-export-target".into(),
                    class: DocClass::EncryptedNote,
                    carrier: format!(
                        "---\nclass: encrypted-note\ntitle: Encrypted\n---\n# Encrypted\n\n```age\n{AGE_ARMOR}```\n"
                    ),
                },
            ),
        )
        .await
        .unwrap();
    let enc_export_job = store
        .create_archive_job(
            with_archive_credential(admitted.clone()),
            next_mutation(
                &scope,
                &owner,
                ContentJobKind::Export {
                    notes: vec![enc_note],
                    encrypted: false,
                },
            ),
            Box::new(OkArchiveLease),
        )
        .await
        .unwrap()
        .value;

    let mut no_enc_grants = admitted.auth().spaces().clone();
    let no_enc_grant = no_enc_grants.get_mut(&scope.space_id).unwrap();
    no_enc_grant.read_classes.remove(&DocClass::EncryptedNote);
    let no_enc_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([230; 16]),
            no_enc_grants,
            false,
        )),
        scope.clone(),
        make_budget(),
    )
    .unwrap();

    assert!(
        matches!(
            store
                .get_job(no_enc_ctx.clone(), enc_export_job.id.clone())
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "no_enc_ctx must get ResourceNotFound from get_job on Export containing EncryptedNote"
    );
    let no_enc_list = store
        .list_jobs(
            no_enc_ctx.clone(),
            ReadRequest::Open {
                query: JobQuery {
                    states: vec![],
                    limit: PageLimit::new(200).unwrap(),
                },
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    assert!(
        !no_enc_list.items.iter().any(|j| j.id == enc_export_job.id),
        "no_enc_ctx list_jobs must omit Export containing EncryptedNote even when encrypted=false"
    );
    assert!(
        matches!(
            store
                .cancel_job(
                    no_enc_ctx.clone(),
                    next_mutation(
                        &scope,
                        &owner,
                        CancelJob {
                            job: enc_export_job.id.clone(),
                            expected_lease: enc_export_job.lease,
                        },
                    ),
                )
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "no_enc_ctx must get ResourceNotFound from cancel_job on Export containing EncryptedNote"
    );

    // Claim `enc_export_job` BEFORE opening `no_enc_cursor` (claiming advances SpaceSeq),
    // then heartbeat the hidden running encrypted export and verify `job_progress_digest`
    // ignores it so `no_enc_ctx`'s `list_jobs(Continue)` succeeds!
    let mut claimed_enc = None;
    for _ in 0..8 {
        let Some(c) = store
            .claim_next_job(
                &make_budget(),
                &scope,
                "enc-hb-worker",
                Duration::from_secs(30),
            )
            .await
            .unwrap()
        else {
            break;
        };
        if c.job.id == enc_export_job.id {
            claimed_enc = Some(c);
            break;
        }
    }
    let claimed_enc = claimed_enc.expect("must claim enc_export_job");
    let no_enc_page1 = store
        .list_jobs(
            no_enc_ctx.clone(),
            ReadRequest::Open {
                query: JobQuery {
                    states: vec![],
                    limit: PageLimit::new(1).unwrap(),
                },
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    let no_enc_cursor = no_enc_page1
        .next
        .expect("no_enc_ctx has multiple visible jobs");
    store
        .heartbeat_job_lease(
            &make_budget(),
            &scope,
            &claimed_enc.job.id,
            "enc-hb-worker",
            claimed_enc.job.lease,
            Duration::from_secs(30),
            4,
            Some(10),
        )
        .await
        .unwrap();
    store
        .list_jobs(
            no_enc_ctx,
            ReadRequest::Continue {
                cursor: no_enc_cursor.clone(),
            },
        )
        .await
        .expect("heartbeating hidden encrypted export must not stale no_enc_ctx cursor");

    // Changing `read_classes` between Open (`no_enc_ctx`) and Continue (`restricted`)
    // MUST fail closed with `CursorStale`.
    let mask_changed_err = store
        .list_jobs(
            restricted,
            ReadRequest::Continue {
                cursor: no_enc_cursor,
            },
        )
        .await;
    assert_validation_err(&mask_changed_err, ValidationReason::CursorStale);

    // Dual-DB EXPLAIN plan verification for production `list_jobs` SQL:
    // - unfiltered (`states = []`) uses `idx_content_jobs_created_seq` without sort;
    // - single-state (`states = [Running]`) uses `idx_content_jobs_state_created_seq` without sort;
    // - multi-state (`states = [Queued, Running]`) seeks `idx_content_jobs_state_created_seq`
    //   per arm (never scanning full history via `idx_content_jobs_created_seq`).
    let head_seq = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let first_plan = store
        .explain_list_jobs_plan_for_test(&scope.space_id, head_seq, 31, &[], None, 20)
        .await
        .unwrap();
    let cont_plan = store
        .explain_list_jobs_plan_for_test(
            &scope.space_id,
            head_seq,
            31,
            &[],
            Some((head_seq, enc_export_job.id.clone())),
            20,
        )
        .await
        .unwrap();
    for (label, plan) in [("first-page", &first_plan), ("continuation", &cont_plan)] {
        assert!(
            plan.contains("idx_content_jobs_created_seq"),
            "list_jobs {label} plan must use idx_content_jobs_created_seq, got:\n{plan}"
        );
        assert!(
            !plan.contains("TEMP B-TREE"),
            "SQLite list_jobs {label} plan must not build a TEMP B-TREE, got:\n{plan}"
        );
        assert!(
            !plan.contains("Sort"),
            "PostgreSQL list_jobs {label} plan must not add a Sort node, got:\n{plan}"
        );
    }
    let single_state_plan = store
        .explain_list_jobs_plan_for_test(
            &scope.space_id,
            head_seq,
            31,
            &[JobState::Running],
            None,
            20,
        )
        .await
        .unwrap();
    assert!(
        single_state_plan.contains("idx_content_jobs_state_created_seq"),
        "single-state list_jobs must use idx_content_jobs_state_created_seq, got:\n{single_state_plan}"
    );
    assert!(
        !single_state_plan.contains("TEMP B-TREE") && !single_state_plan.contains("Sort"),
        "single-state list_jobs must not sort, got:\n{single_state_plan}"
    );
    let multi_state_plan = store
        .explain_list_jobs_plan_for_test(
            &scope.space_id,
            head_seq,
            31,
            &[JobState::Queued, JobState::Running],
            None,
            20,
        )
        .await
        .unwrap();
    assert!(
        multi_state_plan.contains("idx_content_jobs_state_created_seq"),
        "multi-state list_jobs must seek idx_content_jobs_state_created_seq per arm, got:\n{multi_state_plan}"
    );
    assert!(
        !multi_state_plan.contains("idx_content_jobs_created_seq"),
        "multi-state list_jobs must not fall back to full-space idx_content_jobs_created_seq scan, got:\n{multi_state_plan}"
    );
    // Create a fresh `Queued` job so both `Queued` and `Running` arms return rows,
    // and verify duplicate `states` entries deduplicate cleanly with zero duplicates.
    let queued_job = store
        .create_job(
            admitted.clone(),
            next_mutation(&scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .unwrap()
        .value;
    assert_eq!(queued_job.state, JobState::Queued);
    let dedup_page = store
        .list_jobs(
            admitted.clone(),
            ReadRequest::Open {
                query: JobQuery {
                    states: vec![
                        JobState::Queued,
                        JobState::Queued,
                        JobState::Running,
                        JobState::Running,
                    ],
                    limit: PageLimit::new(20).unwrap(),
                },
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    let unique_ids: BTreeSet<JobId> = dedup_page.items.iter().map(|j| j.id.clone()).collect();
    assert_eq!(
        unique_ids.len(),
        dedup_page.items.len(),
        "duplicate JobQuery.states entries must not produce duplicate rows"
    );
    assert!(
        dedup_page.items.iter().any(|j| j.state == JobState::Queued)
            && dedup_page
                .items
                .iter()
                .any(|j| j.state == JobState::Running),
        "dedup query must observe live rows from both Queued and Running states, got {:?}",
        dedup_page.items
    );

    let digest_plan = store
        .explain_job_progress_digest_plan_for_test(&scope.space_id, 31)
        .await
        .unwrap();
    assert!(
        digest_plan.contains("space_job_progress_versions"),
        "job_progress_digest plan must seek O(1) space_job_progress_versions table, got:\n{digest_plan}"
    );
    assert!(
        !digest_plan.contains("content_jobs"),
        "job_progress_digest plan must not scan content_jobs, got:\n{digest_plan}"
    );
    assert!(
        !digest_plan.contains("TEMP B-TREE") && !digest_plan.contains("Sort"),
        "job_progress_digest plan must not perform SQL sort, got:\n{digest_plan}"
    );
    let claim_plan = store
        .explain_claim_next_job_plan_for_test(&scope.space_id, 1_700_000_000_000)
        .await
        .unwrap();
    assert!(
        claim_plan.contains("idx_content_jobs_queued")
            && claim_plan.contains("idx_content_jobs_running_lease")
            && claim_plan.contains("idx_content_jobs_running_created"),
        "claim_next_job plan must seek idx_content_jobs_queued, idx_content_jobs_running_lease, and idx_content_jobs_running_created, got:\n{claim_plan}"
    );
    assert!(
        !claim_plan.contains("TEMP B-TREE") && !claim_plan.contains("Sort"),
        "claim_next_job adaptive queries must not perform SQL sort, got:\n{claim_plan}"
    );
    assert!(
        !claim_plan.contains("idx_content_jobs_created_seq"),
        "claim_next_job plan must not scan full history via idx_content_jobs_created_seq, got:\n{claim_plan}"
    );
    assert!(
        claim_plan.contains("lease_until_ms<?")
            || claim_plan.contains("lease_until_ms<=")
            || claim_plan.contains("lease_until_ms <="),
        "claim_next_job plan must range-seek expired leases on lease_until_ms <= now, got:\n{claim_plan}"
    );
    assert!(
        claim_plan.contains("created_seq<?")
            || claim_plan.contains("created_seq<=")
            || claim_plan.contains("created_seq <="),
        "claim_next_job fallback plan must range-bound idx_content_jobs_running_created on created_seq <= max_seq, got:\n{claim_plan}"
    );

    // Restricted-mask `list_jobs` EXPLAIN verification (lacking EncryptedNote, mask = 15):
    // every arm must seek `idx_content_jobs_mask_created_seq` (unfiltered) or
    // `idx_content_jobs_state_mask_created_seq` (state-filtered) without falling back to
    // mask-free indexes or residual bitmask scans.
    let masked_unfiltered_plan = store
        .explain_list_jobs_plan_for_test(&scope.space_id, head_seq, 15, &[], None, 20)
        .await
        .unwrap();
    assert!(
        masked_unfiltered_plan.contains("idx_content_jobs_mask_created_seq")
            && !masked_unfiltered_plan.contains("idx_content_jobs_created_seq"),
        "restricted-mask unfiltered list_jobs must use idx_content_jobs_mask_created_seq, got:\n{masked_unfiltered_plan}"
    );
    let masked_state_plan = store
        .explain_list_jobs_plan_for_test(
            &scope.space_id,
            head_seq,
            15,
            &[JobState::Queued, JobState::Running],
            None,
            20,
        )
        .await
        .unwrap();
    assert!(
        masked_state_plan.contains("idx_content_jobs_state_mask_created_seq")
            && !masked_state_plan.contains("idx_content_jobs_state_created_seq")
            && !masked_state_plan.contains("idx_content_jobs_created_seq"),
        "restricted-mask state-filtered list_jobs must use idx_content_jobs_state_mask_created_seq, got:\n{masked_state_plan}"
    );

    // `claim_next_job` expired-running priority parity with `v1`:
    // expired A (created_seq=earliest, later lease) vs queued C (middle) vs expired B
    // (latest created_seq, earlier lease) MUST claim A by `(created_seq, job_id)`.
    let claim_order_scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(251),
            incarnation: sample_incarnation(251),
            root_folder_id: sample_folder_id(251),
            slug: "job-claim-order".into(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let claim_order_ctx = owner_ctx(&claim_order_scope, owner.clone());
    let job_a = store
        .create_job(
            claim_order_ctx.clone(),
            next_mutation(&claim_order_scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .unwrap()
        .value;
    let job_c = store
        .create_job(
            claim_order_ctx.clone(),
            next_mutation(&claim_order_scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .unwrap()
        .value;
    let job_b = store
        .create_job(
            claim_order_ctx.clone(),
            next_mutation(&claim_order_scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .unwrap()
        .value;
    // Mark A and B as running with B's lease expiring BEFORE A's lease, both in the past,
    // while C remains queued.
    store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE content_jobs SET state='running', lease_owner='w1', lease_epoch=1, lease_until_ms=1000, claim_space_epoch=1 \
             WHERE space_id='{}' AND job_id='{}'",
            claim_order_scope.space_id.as_str(),
            job_a.id.as_str()
        ))
        .await
        .unwrap();
    store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE content_jobs SET state='running', lease_owner='w2', lease_epoch=1, lease_until_ms=500, claim_space_epoch=1 \
             WHERE space_id='{}' AND job_id='{}'",
            claim_order_scope.space_id.as_str(),
            job_b.id.as_str()
        ))
        .await
        .unwrap();
    let claimed = store
        .claim_next_job(
            &make_budget(),
            &claim_order_scope,
            "worker-reclaim",
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .expect("expired job A must be claimed");
    assert_eq!(
        claimed.job.id, job_a.id,
        "claim_next_job must prioritize earliest created_seq expired job A over queued C ({}) and earlier-expired B ({})",
        job_c.id, job_b.id
    );

    // 2. Fallback path when >= 65 expired running jobs exist:
    //    `select_claim_next_job_tx` falls back from the `LIMIT 65` lease-ordered
    //    probe to `idx_content_jobs_running_created`, and an earlier queued job
    //    beats all >= 65 expired running jobs via the `max_seq` bound.
    Box::pin(async {
    let fallback_scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(253),
            incarnation: sample_incarnation(253),
            root_folder_id: sample_folder_id(253),
            slug: "job-claim-fallback".into(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let fallback_ctx = owner_ctx(&fallback_scope, owner.clone());
    let earliest_queued = store
        .create_job(
            fallback_ctx.clone(),
            next_mutation(&fallback_scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .unwrap()
        .value;
    let earliest_expired = store
        .create_job(
            fallback_ctx.clone(),
            next_mutation(&fallback_scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .unwrap()
        .value;
    let mut later_expired = Vec::with_capacity(65);
    for _ in 0..65 {
        later_expired.push(
            store
                .create_job(
                    fallback_ctx.clone(),
                    next_mutation(&fallback_scope, &owner, ContentJobKind::Reindex),
                )
                .await
                .unwrap()
                .value,
        );
    }
    // Give the earliest expired job a LATER lease_until_ms than all 65 newer
    // expired jobs so it falls outside the `LIMIT 65` lease-ordered probe.
    store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE content_jobs SET state='running', lease_owner='w-old', lease_epoch=1, lease_until_ms=5000, claim_space_epoch=1 \
             WHERE space_id='{}' AND job_id='{}'",
            fallback_scope.space_id.as_str(),
            earliest_expired.id.as_str()
        ))
        .await
        .unwrap();
    for (idx, job) in later_expired.iter().enumerate() {
        store
            .execute_diagnostic_write_sql_for_test(&format!(
                "UPDATE content_jobs SET state='running', lease_owner='w-new', lease_epoch=1, lease_until_ms={}, claim_space_epoch=1 \
                 WHERE space_id='{}' AND job_id='{}'",
                100 + idx as i64,
                fallback_scope.space_id.as_str(),
                job.id.as_str()
            ))
            .await
            .unwrap();
    }
    let first_claim = store
        .claim_next_job(
            &make_budget(),
            &fallback_scope,
            "worker-fallback",
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .expect("earliest queued job must beat >= 65 later expired jobs");
    assert_eq!(first_claim.job.id, earliest_queued.id);

    let second_claim = store
        .claim_next_job(
            &make_budget(),
            &fallback_scope,
            "worker-fallback",
            Duration::from_secs(30),
        )
        .await
        .unwrap()
        .expect("fallback scan must claim earliest created_seq among 66 expired jobs");
    assert_eq!(
        second_claim.job.id, earliest_expired.id,
        "when >= 65 expired running jobs exist, fallback must pick earliest created_seq"
    );

    // 3. Archiving a Space must reject active or fenced collab sessions with
    //    `InvalidState` without advancing `spaces.last_seq`. Once closed and
    //    archived, worker job RPCs and stale collab checkpoint/close/fence RPCs
    //    must reject Archived Spaces with `ResourceNotFound` without advancing
    //    `spaces.last_seq`, and resume once reactivated.
    use notarium_core::ports::{ControlCatalogPort, NoteWritePort};
    let collab_note_id = sample_note_id(254);
    let collab_carrier = "---\ntitle: Archived Snapshot Check\n---\n# Archived Snapshot Check\n";
    let collab_created = store
        .create_note(
            fallback_ctx.clone(),
            next_mutation(
                &fallback_scope,
                &owner,
                notarium_core::ports::CreateNote {
                    note: collab_note_id.clone(),
                    class: DocClass::UserDoc,
                    parent: Some(sample_folder_id(253)),
                    slug: "archived-snapshot-check".into(),
                    carrier: collab_carrier.to_owned(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    let collab_session = store
        .open_collab_session(
            &make_budget(),
            notarium_canonical::OpenCollabSession {
                scope: fallback_scope.clone(),
                note: collab_note_id.clone(),
                owner_id: "collab-archived-check".to_owned(),
                expected_carrier_rev: collab_created.value.revision.clone(),
                expected_lease: None,
                expected_lineage: None,
                initial_yrs_snapshot: Some(vec![1, 2, 3]),
                allow_fenced_recovery: false,
            },
        )
        .await
        .unwrap();
    store
        .append_collab_update(
            &make_budget(),
            notarium_canonical::AppendCollabUpdate {
                scope: fallback_scope.clone(),
                note: collab_note_id.clone(),
                owner_id: "collab-archived-check".to_owned(),
                expected_lease: collab_session.lease_epoch,
                expected_lineage: collab_session.lineage_epoch,
                update_seq: 1,
                update_bytes: vec![7, 8],
            },
        )
        .await
        .unwrap();
    let seq_before_archive = store
        .read_space(&fallback_scope.space_id)
        .await
        .unwrap()
        .last_seq;
    assert!(
        matches!(
            store
                .change_lifecycle(
                    make_budget(),
                    AccountCommandIdentity {
                        owner: owner.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes([
                            0xEC, 0x25, 0x30, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10,
                        ]),
                        hash: ContentDigest::from_bytes([0xE4; 32]),
                        expected: notarium_core::ids::ControlRevision::ZERO,
                    },
                    fallback_scope.clone(),
                    SpaceLifecycle::Archived,
                )
                .await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "archiving a Space with an active collab session must fail InvalidState"
    );
    let fenced_before_archive = store
        .fence_collab_session(
            &make_budget(),
            notarium_canonical::FenceCollabSession {
                scope: fallback_scope.clone(),
                note: collab_note_id.clone(),
                owner_id: "collab-archived-check".to_owned(),
                expected_lease: collab_session.lease_epoch,
                expected_lineage: collab_session.lineage_epoch,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(
            store
                .change_lifecycle(
                    make_budget(),
                    AccountCommandIdentity {
                        owner: owner.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes([
                            0xEC, 0x25, 0x30, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 11,
                        ]),
                        hash: ContentDigest::from_bytes([0xE5; 32]),
                        expected: notarium_core::ids::ControlRevision::ZERO,
                    },
                    fallback_scope.clone(),
                    SpaceLifecycle::Archived,
                )
                .await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "archiving a Space with a fenced collab session must fail InvalidState"
    );
    let closed_before_archive = store
        .close_collab_session(
            &make_budget(),
            notarium_canonical::CloseCollabSession {
                scope: fallback_scope.clone(),
                note: collab_note_id.clone(),
                owner_id: None,
                expected_lease: fenced_before_archive.lease_epoch,
                expected_lineage: fenced_before_archive.lineage_epoch,
                final_yrs_snapshot: Some(vec![4, 5, 6]),
                compacted_through_update_seq: Some(0),
                carrier_settlement: None,
                unchanged_carrier_digest: Some(ContentDigest::from_bytes(
                    *blake3::hash(collab_carrier.as_bytes()).as_bytes(),
                )),
            },
        )
        .await
        .unwrap();
    store
        .change_lifecycle(
            make_budget(),
            AccountCommandIdentity {
                owner: owner.clone(),
                actor: owner.clone(),
                key: CommandKey::from_bytes([
                    0xEC, 0x25, 0x30, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
                hash: ContentDigest::from_bytes([0xE1; 32]),
                expected: notarium_core::ids::ControlRevision::ZERO,
            },
            fallback_scope.clone(),
            SpaceLifecycle::Archived,
        )
        .await
        .unwrap();
    assert!(matches!(
        store
            .claim_next_job(
                &make_budget(),
                &fallback_scope,
                "worker-archived",
                Duration::from_secs(30),
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store
            .heartbeat_job_lease(
                &make_budget(),
                &fallback_scope,
                &second_claim.job.id,
                "worker-fallback",
                second_claim.job.lease,
                Duration::from_secs(30),
                1,
                Some(2),
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store
            .complete_job(
                &make_budget(),
                &fallback_scope,
                &second_claim.job.id,
                "worker-fallback",
                second_claim.job.lease,
                JobCompletionOutcome::Succeeded {
                    completed_units: 2,
                    total_units: Some(2),
                    artifacts: Vec::new(),
                    result_msgpack: None,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store
            .checkpoint_collab_session(
                &make_budget(),
                notarium_canonical::CheckpointCollabSession {
                    scope: fallback_scope.clone(),
                    note: collab_note_id.clone(),
                    owner_id: "collab-archived-check".to_owned(),
                    expected_lease: closed_before_archive.lease_epoch,
                    expected_lineage: closed_before_archive.lineage_epoch,
                    yrs_snapshot: vec![4, 5, 6],
                    compacted_through_update_seq: Some(1),
                    carrier_settlement: None,
                    unchanged_carrier_digest: None,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store
            .close_collab_session(
                &make_budget(),
                notarium_canonical::CloseCollabSession {
                    scope: fallback_scope.clone(),
                    note: collab_note_id.clone(),
                    owner_id: Some("collab-archived-check".to_owned()),
                    expected_lease: closed_before_archive.lease_epoch,
                    expected_lineage: closed_before_archive.lineage_epoch,
                    final_yrs_snapshot: Some(vec![4, 5, 6]),
                    compacted_through_update_seq: Some(1),
                    carrier_settlement: None,
                    unchanged_carrier_digest: None,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store
            .close_collab_session(
                &make_budget(),
                notarium_canonical::CloseCollabSession {
                    scope: fallback_scope.clone(),
                    note: collab_note_id.clone(),
                    owner_id: Some("collab-archived-check".to_owned()),
                    expected_lease: closed_before_archive.lease_epoch,
                    expected_lineage: closed_before_archive.lineage_epoch,
                    final_yrs_snapshot: None,
                    compacted_through_update_seq: None,
                    carrier_settlement: None,
                    unchanged_carrier_digest: None,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        store
            .fence_collab_session(
                &make_budget(),
                notarium_canonical::FenceCollabSession {
                    scope: fallback_scope.clone(),
                    note: collab_note_id.clone(),
                    owner_id: "collab-archived-check".to_owned(),
                    expected_lease: closed_before_archive.lease_epoch,
                    expected_lineage: closed_before_archive.lineage_epoch,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(
        store
            .list_fenced_collab_sessions(Some(&make_budget()), &fallback_scope, 16)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .list_owned_active_collab_sessions(
                Some(&make_budget()),
                &fallback_scope,
                "collab-archived-check",
                16,
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .read_space(&fallback_scope.space_id)
            .await
            .unwrap()
            .last_seq,
        seq_before_archive,
        "rejected worker RPCs on Archived Space must not advance spaces.last_seq"
    );
    // Input validation checks on heartbeat_job_lease / complete_job.
    store
        .change_lifecycle(
            make_budget(),
            AccountCommandIdentity {
                owner: owner.clone(),
                actor: owner.clone(),
                key: CommandKey::from_bytes([
                    0xEC, 0x25, 0x30, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                ]),
                hash: ContentDigest::from_bytes([0xE2; 32]),
                expected: notarium_core::ids::ControlRevision::new(1).unwrap(),
            },
            fallback_scope.clone(),
            SpaceLifecycle::Active,
        )
        .await
        .unwrap();
    assert!(matches!(
        store
            .claim_next_job(
                &make_budget(),
                &fallback_scope,
                "worker-fallback",
                Duration::MAX,
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidRange
    ));
    assert!(matches!(
        store
            .heartbeat_job_lease(
                &make_budget(),
                &fallback_scope,
                &second_claim.job.id,
                "worker-fallback",
                second_claim.job.lease,
                Duration::ZERO,
                1,
                Some(2),
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidRange
    ));
    assert!(matches!(
        store
            .heartbeat_job_lease(
                &make_budget(),
                &fallback_scope,
                &second_claim.job.id,
                "worker-fallback",
                second_claim.job.lease,
                Duration::MAX,
                1,
                Some(2),
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidRange
    ));
    assert!(matches!(
        store
            .heartbeat_job_lease(
                &make_budget(),
                &fallback_scope,
                &second_claim.job.id,
                "worker-fallback",
                second_claim.job.lease,
                Duration::from_secs(30),
                3,
                Some(2),
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidRange
    ));
    assert!(matches!(
        store
            .heartbeat_job_lease(
                &make_budget(),
                &fallback_scope,
                &second_claim.job.id,
                "worker-fallback",
                second_claim.job.lease,
                Duration::from_secs(30),
                u64::MAX,
                None,
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidRange
    ));
    assert!(matches!(
        store
            .complete_job(
                &make_budget(),
                &fallback_scope,
                &second_claim.job.id,
                "worker-fallback",
                second_claim.job.lease,
                JobCompletionOutcome::Succeeded {
                    completed_units: 3,
                    total_units: Some(2),
                    artifacts: Vec::new(),
                    result_msgpack: None,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidRange
    ));
    assert!(matches!(
        store
            .complete_job(
                &make_budget(),
                &fallback_scope,
                &second_claim.job.id,
                "worker-fallback",
                second_claim.job.lease,
                JobCompletionOutcome::Succeeded {
                    completed_units: u64::MAX,
                    total_units: None,
                    artifacts: Vec::new(),
                    result_msgpack: None,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidRange
    ));
    let reopened = store
        .open_collab_session(
            &make_budget(),
            notarium_canonical::OpenCollabSession {
                scope: fallback_scope.clone(),
                note: collab_note_id.clone(),
                owner_id: "collab-archived-check".to_owned(),
                expected_carrier_rev: collab_created.value.revision.clone(),
                expected_lease: None,
                expected_lineage: None,
                initial_yrs_snapshot: None,
                allow_fenced_recovery: false,
            },
        )
        .await
        .expect("open_collab_session must succeed after Space reactivation");
    let checkpointed = store
        .checkpoint_collab_session(
            &make_budget(),
            notarium_canonical::CheckpointCollabSession {
                scope: fallback_scope.clone(),
                note: collab_note_id.clone(),
                owner_id: "collab-archived-check".to_owned(),
                expected_lease: reopened.lease_epoch,
                expected_lineage: reopened.lineage_epoch,
                yrs_snapshot: vec![7, 8, 9],
                compacted_through_update_seq: Some(0),
                carrier_settlement: None,
                unchanged_carrier_digest: None,
            },
        )
        .await
        .expect("snapshot-only checkpoint_collab_session must succeed after Space reactivation");
    store
        .close_collab_session(
            &make_budget(),
            notarium_canonical::CloseCollabSession {
                scope: fallback_scope.clone(),
                note: collab_note_id.clone(),
                owner_id: Some("collab-archived-check".to_owned()),
                expected_lease: checkpointed.lease_epoch,
                expected_lineage: checkpointed.lineage_epoch,
                final_yrs_snapshot: None,
                compacted_through_update_seq: None,
                carrier_settlement: None,
                unchanged_carrier_digest: None,
            },
        )
        .await
        .expect("close_collab_session must succeed after Space reactivation");
    store
        .heartbeat_job_lease(
            &make_budget(),
            &fallback_scope,
            &second_claim.job.id,
            "worker-fallback",
            second_claim.job.lease,
            Duration::from_secs(30),
            1,
            Some(2),
        )
        .await
        .expect("heartbeat_job_lease must succeed after Space reactivation");
    store
        .complete_job(
            &make_budget(),
            &fallback_scope,
            &second_claim.job.id,
            "worker-fallback",
            second_claim.job.lease,
            JobCompletionOutcome::Succeeded {
                completed_units: 2,
                total_units: Some(2),
                artifacts: Vec::new(),
                result_msgpack: None,
            },
        )
        .await
        .expect("complete_job must succeed after Space reactivation");
    })
    .await;

    // Tainted caller probing an existing private thread owned by another principal via
    // `create_chat` must fail `CrossSpaceTainted` before inspecting `chat_threads`.
    let other_owner = sample_principal_id(252);
    let private_other_thread = sample_thread_id(252);
    let other_owner_ctx = {
        let mut grants = BTreeMap::new();
        grants.insert(
            scope.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Editor,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        );
        let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            other_owner.clone(),
            GrantId::from_bytes([252; 16]),
            grants,
            false,
        ));
        SpaceContext::new(auth, scope.clone(), make_budget()).unwrap()
    };
    store
        .create_chat(
            other_owner_ctx,
            next_mutation(
                &scope,
                &other_owner,
                CreateChat {
                    thread: private_other_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: other_owner.clone(),
                    title: "Other User Private Thread".into(),
                    project_folder: None,
                },
            ),
        )
        .await
        .unwrap();
    let tainted_probe_ctx = owner_ctx(&scope, owner.clone());
    tainted_probe_ctx.auth().taint().mark_external_read();
    let tainted_create_err = store
        .create_chat(
            tainted_probe_ctx,
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: private_other_thread,
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    title: "Tainted Probe".into(),
                    project_folder: None,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            tainted_create_err,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ),
        "tainted create_chat on foreign private thread must fail CrossSpaceTainted before thread lookup, got {tainted_create_err:?}"
    );

    let thread = sample_thread_id(226);
    store
        .create_chat(
            admitted.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::SpaceGroup,
                    owner: owner.clone(),
                    title: "Consume authority".into(),
                    project_folder: None,
                },
            ),
        )
        .await
        .unwrap();
    let message = |text: &str| {
        next_mutation(
            &scope,
            &owner,
            AppendChat {
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                thread: thread.clone(),
                parent: ThreadEntrySeq::ZERO,
                kind: ChatEntryKind::Human,
                body: ChatInputBody::Text(text.into()),
                referenced_notes: vec![],
                tainted: false,
            },
        )
    };
    let a = store
        .append_chat(admitted.clone(), message("A"))
        .await
        .unwrap()
        .value
        .seq;
    let b = store
        .append_chat(admitted.clone(), message("B"))
        .await
        .unwrap()
        .value
        .seq;
    let run = sample_run_id(226);
    let agent = claim_run(
        store,
        admitted.clone(),
        ChatAudience::Shared,
        &thread,
        &run,
        b,
    )
    .await;
    assert!(matches!(
        store
            .submit_user_chat_input(
                admitted.clone(),
                SubmitUserChatInput {
                    identity: next_mutation(&scope, &owner, ()).identity,
                    id: PendingInputId::from_bytes([225; 16]),
                    thread: thread.clone(),
                    expected_leaf: a,
                    body: "stale sibling branch".into(),
                    mentions_agent: false,
                },
            )
            .await
            .unwrap(),
        SubmitUserChatOutcome::Changed
    ));
    let pending_a = PendingInputId::from_bytes([226; 16]);
    let pending_b = PendingInputId::from_bytes([227; 16]);
    let pending_c = PendingInputId::from_bytes([228; 16]);
    for pending in [&pending_a, &pending_b, &pending_c] {
        assert!(matches!(
            store
                .submit_user_chat_input(
                    admitted.clone(),
                    SubmitUserChatInput {
                        identity: next_mutation(&scope, &owner, ()).identity,
                        id: pending.clone(),
                        thread: thread.clone(),
                        expected_leaf: b,
                        body: "pending".into(),
                        mentions_agent: false,
                    },
                )
                .await
                .unwrap(),
            SubmitUserChatOutcome::Queued(_)
        ));
    }
    let consume = |pending: &PendingInputId, leaf| {
        next_mutation(
            &scope,
            &owner,
            ConsumePending {
                thread: thread.clone(),
                input: pending.clone(),
                expected_active_run: run.clone(),
                expected_run: run.clone(),
                current_leaf: leaf,
            },
        )
    };
    let tainted = owner_ctx(&scope, owner.clone());
    tainted.auth().taint().mark_external_read();
    let mut current_leaf = b;
    for (pending, already_consumed) in [(pending_a, false), (pending_b, true)] {
        if already_consumed {
            let appended = store
                .consume_chat_input(admitted.clone(), consume(&pending, current_leaf))
                .await
                .unwrap()
                .value;
            let ConsumedPending::Appended { entry, .. } = appended else {
                panic!("expected a human post on the current branch");
            };
            current_leaf = entry.seq;
        }
        let request = consume(&pending, current_leaf);
        let before = store.read_space(&scope.space_id).await.unwrap().last_seq;
        assert!(matches!(
            store
                .consume_chat_input(tainted.clone(), request.clone())
                .await,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ));
        assert_eq!(
            store.read_space(&scope.space_id).await.unwrap().last_seq,
            before
        );
        let clean = store
            .consume_chat_input(admitted.clone(), request.clone())
            .await
            .unwrap();
        if already_consumed {
            assert!(matches!(clean.value, ConsumedPending::AlreadyConsumed));
        } else {
            let ConsumedPending::Appended { entry, .. } = &clean.value else {
                panic!(
                    "expected Appended on live pending input, got {:?}",
                    clean.value
                );
            };
            current_leaf = entry.seq;
        }
        assert_eq!(
            store
                .consume_chat_input(admitted.clone(), request.clone())
                .await
                .unwrap()
                .receipt,
            clean.receipt
        );
        assert!(matches!(
            store.consume_chat_input(tainted.clone(), request).await,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ));
    }
    // Restore `ConsumedPending::BranchChanged { queued, current }` defensive-path
    // coverage (e.g., restored/pre-existing row whose `queued_base_leaf_seq` sits
    // on sibling branch `a` while `head_leaf_seq == current_leaf`) and verify
    // `CrossSpaceTainted` takes precedence BEFORE `BranchChanged` (both pre-commit
    // and on idempotent replay).
    let updated = store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_pending_inputs SET queued_base_leaf_seq = {} WHERE space_id = '{}' AND thread_id = '{}' AND input_id = '{}'",
            a.get(),
            scope.space_id.as_str(),
            thread.as_str(),
            pending_c.as_str(),
        ))
        .await
        .unwrap();
    assert_eq!(updated, 1);
    let branch_changed_req = consume(&pending_c, current_leaf);
    let before_bc = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert!(matches!(
        store
            .consume_chat_input(tainted.clone(), branch_changed_req.clone())
            .await,
        Err(PortError::Domain(DomainError::CrossSpaceTainted))
    ));
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        before_bc
    );
    let bc_committed = store
        .consume_chat_input(admitted.clone(), branch_changed_req.clone())
        .await
        .unwrap();
    assert!(matches!(
        bc_committed.value,
        ConsumedPending::BranchChanged { queued, current } if queued == a && current == current_leaf
    ));
    let bc_replay = store
        .consume_chat_input(admitted.clone(), branch_changed_req.clone())
        .await
        .unwrap();
    assert_eq!(bc_replay.receipt, bc_committed.receipt);
    assert!(matches!(
        bc_replay.value,
        ConsumedPending::BranchChanged { queued, current } if queued == a && current == current_leaf
    ));
    assert!(matches!(
        store
            .consume_chat_input(tainted.clone(), branch_changed_req)
            .await,
        Err(PortError::Domain(DomainError::CrossSpaceTainted))
    ));
    assert!(
        store
            .dismiss_chat_input(
                agent,
                DismissPending {
                    thread: thread.clone(),
                    input: pending_c,
                },
            )
            .await
            .unwrap()
    );
}

async fn keeper_log_visibility(store: &CanonicalStore, owner: &SpaceContext) {
    let scope = owner.scope();
    let principal = owner.auth().principal();
    let log = sample_thread_id(228);
    let keeper = |tag, log| {
        let run = sample_run_id(tag);
        let auth = EngineAuthContext::for_human(
            VerifiedHuman::attest(
                principal.clone(),
                GrantId::from_bytes([tag; 16]),
                owner.auth().spaces().clone(),
                false,
            )
            .with_credential(AuthenticatedCredential::ScheduledRun {
                schedule: ScheduleId::from_bytes([tag; 16]),
                run: run.clone(),
                lease: LeaseEpoch::new(1).unwrap(),
            }),
        )
        .for_keeper(run, scope.space_id.clone(), None, BTreeSet::new())
        .unwrap()
        .with_verified_keeper_log(log)
        .unwrap();
        SpaceContext::new(auth, scope.clone(), make_budget()).unwrap()
    };
    let assigned = keeper(226, log.clone());
    store
        .create_chat(
            assigned.clone(),
            next_mutation(
                scope,
                principal,
                CreateChat {
                    thread: log.clone(),
                    kind: ChatThreadKind::KeeperLog,
                    owner: principal.clone(),
                    project_folder: None,
                    title: "Keeper log".into(),
                },
            ),
        )
        .await
        .unwrap();
    let other_keeper = keeper(227, sample_thread_id(227));
    let mut grants = owner.auth().spaces().clone();
    let member_grant = grants.get_mut(&scope.space_id).unwrap();
    member_grant.role = SpaceRole::Viewer;
    member_grant.write_classes.clear();
    let member = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            sample_principal_id(226),
            GrantId::from_bytes([228; 16]),
            grants,
            false,
        )),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let cutoff = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let limit = PageLimit::new(200).unwrap();
    for (reader, allowed) in [
        (owner.clone(), true),
        (assigned, true),
        (member, false),
        (other_keeper, false),
    ] {
        let direct = store
            .read_chat(
                reader.clone(),
                ChatRead {
                    thread: log.clone(),
                    leaf: ThreadEntrySeq::ZERO,
                    before: None,
                    after: None,
                    max_entries: limit,
                },
            )
            .await;
        if allowed {
            assert_eq!(direct.unwrap().thread.id, log);
        } else {
            assert!(matches!(
                direct,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ));
        }
        let ChangeReadResult::Log(changes) = store
            .read_changes(
                reader.clone(),
                ChangeRead::Log {
                    after: ChangeCursor {
                        scope: scope.clone(),
                        after: SpaceSeq::ZERO,
                    },
                    through: cutoff,
                    limit,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected change log");
        };
        assert_eq!(
            changes
                .changes
                .iter()
                .any(|row| row.entity == EntityId::Thread(log.clone())),
            allowed
        );
        let ChangeReadResult::Seed(seed) = store
            .read_changes(
                reader,
                ChangeRead::Seed {
                    scope: scope.clone(),
                    cutoff: Some(cutoff),
                    limit,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected change seed");
        };
        assert_eq!(seed.threads.iter().any(|thread| thread.id == log), allowed);
    }

    // Dual-DB regression: `acquire_egress` on redacted or absent entries of a
    // secret-tainted Personal chat thread must preserve `TAINT_SECRET_CONTENT`
    // on post-boundary `ResourceNotFound` without fabricating `TAINT_EXTERNAL_SPACE`.
    use notarium_core::ports::{
        AbilityIdentity, AbilityRef, AbilityScope, AccountContext, ApprovedAbilitiesPin,
        ControlCatalogPort, CreateNoteAt, NoteDestination, ProviderEgressCatalogPort,
        ProviderEgressRequest, ScheduleAbilityPin,
    };
    let admitted = owner.clone();
    let owner = principal.clone();
    let epoch = LeaseEpoch::new(1).unwrap();

    let personal_scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(229),
            incarnation: sample_incarnation(229),
            root_folder_id: sample_folder_id(229),
            slug: "secret-egress-personal".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let personal_admitted = owner_ctx(&personal_scope, owner.clone());
    let secret_thread = sample_thread_id(229);
    let secret_creator = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([0xE7; 16]),
        personal_admitted.auth().spaces().clone(),
        false,
    ));
    secret_creator
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    let secret_ctx =
        SpaceContext::new(secret_creator, personal_scope.clone(), make_budget()).unwrap();
    store
        .create_chat(
            secret_ctx.clone(),
            next_mutation(
                &personal_scope,
                &owner,
                CreateChat {
                    thread: secret_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    title: "Secret egress probe".into(),
                    project_folder: None,
                },
            ),
        )
        .await
        .unwrap();
    let e1 = store
        .append_chat(
            secret_ctx.clone(),
            next_mutation(
                &personal_scope,
                &owner,
                AppendChat {
                    thread: secret_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("active secret".into()),
                    referenced_notes: Vec::new(),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let e2 = store
        .append_chat(
            secret_ctx.clone(),
            next_mutation(
                &personal_scope,
                &owner,
                AppendChat {
                    thread: secret_thread.clone(),
                    parent: e1,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("redacted secret".into()),
                    referenced_notes: Vec::new(),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let before_redact = store
        .read_chat(
            personal_admitted.clone(),
            ChatRead {
                thread: secret_thread.clone(),
                leaf: e2,
                after: None,
                before: None,
                max_entries: PageLimit::new(4).unwrap(),
            },
        )
        .await
        .unwrap();
    store
        .redact_chat_entry(
            personal_admitted.clone(),
            next_mutation(
                &personal_scope,
                &owner,
                RedactChatEntry {
                    thread: secret_thread.clone(),
                    entry: e2,
                    expected_thread_revision: before_redact.thread.revision,
                },
            ),
        )
        .await
        .unwrap();
    for (label, probe_seq) in [
        ("redacted", e2),
        ("absent", ThreadEntrySeq::new(e2.get() + 5).unwrap()),
    ] {
        let probe_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([0xE9; 16]),
            personal_admitted.auth().spaces().clone(),
            false,
        ));
        let err = store
            .acquire_egress(
                AccountContext::new(probe_auth.clone(), make_budget()),
                ProviderEgressRequest {
                    origins: vec![notarium_core::classes::ProviderOrigin::Chat {
                        space: personal_scope.space_id.clone(),
                        thread: secret_thread.clone(),
                        entry: probe_seq,
                        digest: ContentDigest::from_bytes([0; 32]),
                        project: None,
                    }],
                    primary: personal_scope.clone(),
                    project: None,
                    extra_spaces: BTreeSet::new(),
                    project_folders: BTreeSet::new(),
                    approved_abilities: None,
                },
                Cancellation::default(),
            )
            .await;
        assert!(
            matches!(err, Err(PortError::Domain(DomainError::ResourceNotFound))),
            "acquire_egress on {label} entry of secret thread must return ResourceNotFound, got {:?}",
            err.err()
        );
        assert_eq!(
            probe_auth.taint().bits(),
            notarium_core::auth::TAINT_SECRET_CONTENT,
            "acquire_egress on {label} entry of secret thread must preserve TAINT_SECRET_CONTENT without fabricating TAINT_EXTERNAL_SPACE"
        );
    }

    // Dual-DB regression: pinned AgentRun referencing foreign non-Instance Space
    // from a SpaceGroup thread must return CrossSpaceTainted regardless of whether
    // the foreign Space is Active or Archived (zero foreign lifecycle oracle).
    let foreign_space_id = sample_space_id(230);
    let foreign_scope = HistoryScope {
        space_id: foreign_space_id.clone(),
        incarnation: sample_incarnation(230),
    };
    store
        .create_space(CreateSpaceSpec {
            space_id: foreign_space_id.clone(),
            incarnation: foreign_scope.incarnation,
            root_folder_id: sample_folder_id(230),
            slug: "foreign-oracle".into(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let mut two_space_grants = admitted.auth().spaces().clone();
    two_space_grants.insert(
        foreign_space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
    );
    let run_id = AgentRunId::from_bytes([0xEA; 16]);
    let base_two_space = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([0xEB; 16]),
        two_space_grants.clone(),
        false,
    ));
    let pinned_run_auth = base_two_space
        .for_agent_run(
            run_id.clone(),
            scope.space_id.clone(),
            ChatAudience::Personal,
            two_space_grants,
        )
        .unwrap();
    assert!(
        pinned_run_auth.spaces().contains_key(&foreign_space_id),
        "test setup must retain foreign read grant on pinned run so append_chat reaches the shared_or_group gate"
    );
    let pinned_run_ctx =
        SpaceContext::new(pinned_run_auth.clone(), scope.clone(), make_budget()).unwrap();
    let oracle_thread = sample_thread_id(231);
    store
        .create_chat(
            admitted.clone(),
            next_mutation(
                scope,
                &owner,
                CreateChat {
                    thread: oracle_thread.clone(),
                    kind: ChatThreadKind::SpaceGroup,
                    owner: owner.clone(),
                    title: "Oracle guard".into(),
                    project_folder: None,
                },
            ),
        )
        .await
        .unwrap();
    store
        .claim_active_run(
            pinned_run_ctx.clone(),
            ClaimChatRun {
                thread: oracle_thread.clone(),
                run: run_id,
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let active_probe = store
        .append_chat(
            pinned_run_ctx.clone(),
            next_mutation(
                scope,
                &owner,
                AppendChat {
                    thread: oracle_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("probe active".into()),
                    referenced_notes: vec![NoteRef {
                        space_id: foreign_space_id.clone(),
                        note_id: sample_note_id(230),
                    }],
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    tainted: false,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            active_probe,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ),
        "SpaceGroup foreign ref to Active Space must fail CrossSpaceTainted, got {active_probe:?}"
    );
    store
        .change_lifecycle(
            make_budget(),
            notarium_core::receipt::AccountCommandIdentity {
                owner: owner.clone(),
                actor: owner.clone(),
                key: CommandKey::from_bytes([0xE8; 16]),
                hash: ContentDigest::from_bytes([0xE8; 32]),
                expected: notarium_core::ids::ControlRevision::ZERO,
            },
            foreign_scope,
            notarium_core::auth::SpaceLifecycle::Archived,
        )
        .await
        .unwrap();
    let archived_probe = store
        .append_chat(
            pinned_run_ctx,
            next_mutation(
                scope,
                &owner,
                AppendChat {
                    thread: oracle_thread,
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("probe archived".into()),
                    referenced_notes: vec![NoteRef {
                        space_id: foreign_space_id,
                        note_id: sample_note_id(230),
                    }],
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    tainted: false,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            archived_probe,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ),
        "SpaceGroup foreign ref to Archived Space must fail identically with CrossSpaceTainted (zero lifecycle oracle), got {archived_probe:?}"
    );

    // Dual-DB regression: narrowed auth keeping `instance_space == Some(inst)`
    // while dropping `inst` from `spaces()` must fail closed in both
    // `pin_schedule_abilities_checked` (Mismatched) and `acquire_egress`
    // under `ApprovedAbilitiesPin { shadow_check_mutes: Some(_) }` (AccessDenied).
    let shadow_inst_id = sample_space_id(232);
    let shadow_inst_scope = HistoryScope {
        space_id: shadow_inst_id.clone(),
        incarnation: sample_incarnation(232),
    };
    store
        .create_space(CreateSpaceSpec {
            space_id: shadow_inst_id.clone(),
            incarnation: shadow_inst_scope.incarnation,
            root_folder_id: sample_folder_id(232),
            slug: "shadow-inst".into(),
            kind: SpaceKind::Instance,
            owner: owner.clone(),
            active_epoch: epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let role_note_id = sample_note_id(233);
    let ability_writer = SpaceContext::new(
        EngineAuthContext::for_human(
            VerifiedHuman::attest(
                owner.clone(),
                GrantId::from_bytes([0xE6; 16]),
                BTreeMap::from([(
                    scope.space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                )]),
                true,
            )
            .with_human_management(true),
        ),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let role_created = store
        .create_note_at(
            ability_writer,
            next_mutation(
                scope,
                &owner,
                CreateNoteAt {
                    note: role_note_id.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "ops-role".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: role\nname: ops-role\ndescription: Ops\nskills:\n  - research-evidence\n---\nBody\n"
                        .into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    let role_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: scope.space_id.clone(),
                note_id: role_note_id,
            },
        },
        scope: AbilityScope::Space(scope.space_id.clone()),
        revision: role_created.value.revision,
    };
    let mut inst_grants = admitted.auth().spaces().clone();
    inst_grants.insert(
        shadow_inst_id.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: BTreeSet::from([DocClass::Skill]),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
    );
    let full_inst_human = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([0xEC; 16]),
            inst_grants,
            false,
        )
        .with_instance_space(Some(shadow_inst_id.clone())),
    );
    let narrowed_missing_inst =
        full_inst_human.restrict_to_spaces(&BTreeSet::from([scope.space_id.clone()]));
    assert_eq!(
        narrowed_missing_inst.instance_space(),
        Some(&shadow_inst_id)
    );
    assert!(!narrowed_missing_inst.spaces().contains_key(&shadow_inst_id));
    let pin_outcome = store
        .pin_schedule_abilities_checked(
            AccountContext::new(narrowed_missing_inst.clone(), make_budget()),
            vec![role_ref.clone()],
            BTreeSet::new(),
        )
        .await
        .unwrap();
    match pin_outcome {
        ScheduleAbilityPin::Mismatched(mut lease) => {
            lease.close().await.unwrap();
        }
        ScheduleAbilityPin::Ready(mut lease) => {
            lease.close().await.unwrap();
            panic!(
                "pin_schedule_abilities_checked must fail closed (Mismatched) when slug role checks shadowing without Instance Space Skill grant"
            );
        }
        ScheduleAbilityPin::ProjectUnavailable(mut lease) => {
            lease.close().await.unwrap();
            panic!("unexpected ProjectUnavailable");
        }
    }
    let keeper_narrowed = narrowed_missing_inst
        .for_keeper_with_abilities(
            AgentRunId::from_bytes([0xED; 16]),
            scope.space_id.clone(),
            None,
            BTreeSet::from([role_ref.note_ref().unwrap().clone()]),
            BTreeSet::from(["research-evidence".to_owned()]),
        )
        .unwrap();
    let egress_shadow_err = store
        .acquire_egress(
            AccountContext::new(keeper_narrowed, make_budget()),
            ProviderEgressRequest {
                origins: Vec::new(),
                primary: scope.clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(ApprovedAbilitiesPin {
                    abilities: vec![role_ref],
                    auth: None,
                    shadow_check_mutes: Some(BTreeSet::new()),
                }),
            },
            Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            egress_shadow_err,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "acquire_egress with shadow_check_mutes must reject AccessDenied when instance_space lacks Skill grant, got {:?}",
        egress_shadow_err.err()
    );

    // 1. `get_note_metadata_batch` enforces `MAX_CATALOG_BATCH` (2048) -> `InvalidLimit`.
    let oversized_batch: Vec<GetNote> = (0..2049)
        .map(|i| GetNote {
            note: NoteId::from_bytes({
                let mut b = [0u8; 16];
                b[0..2].copy_from_slice(&(i as u16).to_be_bytes());
                b
            }),
            revision: None,
            causal: CausalBasis::Exact(ReceiptSet::default()),
        })
        .collect();
    let batch_cap_err = store
        .get_note_metadata_batch(admitted.clone(), oversized_batch)
        .await;
    assert_validation_err(&batch_cap_err, ValidationReason::InvalidLimit);

    // 2. Canonical zero-taint foreign Space lifecycle/entity oracles:
    //    Compare Active vs Archived foreign Shared Space for a pinned run whose
    //    `write_space` is a different Space. Every probe must fail identically
    //    across Active and Archived (and existing vs missing entity) with zero taint.
    let probe_primary = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(235),
            incarnation: sample_incarnation(235),
            root_folder_id: sample_folder_id(235),
            slug: "oracle-primary".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let probe_foreign = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(236),
            incarnation: sample_incarnation(236),
            root_folder_id: sample_folder_id(236),
            slug: "oracle-foreign".into(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let probe_foreign_owner = owner_ctx(&probe_foreign, owner.clone());
    let existing_note_id = sample_note_id(236);
    let missing_note_id = sample_note_id(237);
    let created_probe_note = store
        .create_note(
            probe_foreign_owner.clone(),
            next_mutation(
                &probe_foreign,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: existing_note_id.clone(),
                    parent: None,
                    slug: "oracle-note".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Oracle note\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let probe_folder_id = sample_folder_id(237);
    store
        .create_folder(CreateFolderSpec {
            scope: probe_foreign.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: probe_folder_id.clone(),
            parent: None,
            slug: "oracle-dir".into(),
            display_name: "Oracle Dir".into(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let make_foreign_run_ctx = |scope_target: &HistoryScope| {
        let grants = BTreeMap::from([
            (
                probe_primary.space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            ),
            (
                probe_foreign.space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            ),
        ]);
        let run_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([0xE9; 16]),
            grants.clone(),
            true,
        ))
        .for_agent_run(
            sample_run_id(236),
            probe_primary.space_id.clone(),
            ChatAudience::Personal,
            grants,
        )
        .unwrap();
        SpaceContext::new(run_auth, scope_target.clone(), make_budget()).unwrap()
    };
    let check_oracles_at_state = |label: &'static str| {
        let store = store.clone();
        let probe_foreign = probe_foreign.clone();
        let owner = owner.clone();
        let existing_note_id = existing_note_id.clone();
        let missing_note_id = missing_note_id.clone();
        let probe_folder_id = probe_folder_id.clone();
        let existing_rev = created_probe_note.value.revision.clone();
        async move {
            // (a) `read_changes(Log)` with `through < after` -> `InvalidRange`, zero taint.
            let c = make_foreign_run_ctx(&probe_foreign);
            let err = store
                .read_changes(
                    c.clone(),
                    ChangeRead::Log {
                        after: ChangeCursor {
                            scope: probe_foreign.clone(),
                            after: SpaceSeq::new(5).unwrap(),
                        },
                        through: SpaceSeq::new(2).unwrap(),
                        limit: PageLimit::new(10).unwrap(),
                    },
                )
                .await;
            assert_validation_err(&err, ValidationReason::InvalidRange);
            assert_eq!(
                c.auth().taint().bits(),
                0,
                "{label}: read_changes InvalidRange must not taint"
            );

            // (b) `acquire_egress` with stale primary incarnation -> `HistoryIncarnationMismatch`, zero taint.
            let c = make_foreign_run_ctx(&probe_foreign);
            let stale_primary = HistoryScope {
                space_id: probe_foreign.space_id.clone(),
                incarnation: sample_incarnation(239),
            };
            let err = store
                .acquire_egress(
                    AccountContext::new(c.auth().clone(), make_budget()),
                    ProviderEgressRequest {
                        origins: Vec::new(),
                        primary: stale_primary,
                        project: None,
                        extra_spaces: BTreeSet::new(),
                        project_folders: BTreeSet::new(),
                        approved_abilities: None,
                    },
                    Cancellation::default(),
                )
                .await;
            assert_validation_err(
                &err.map(|_| ()),
                ValidationReason::HistoryIncarnationMismatch,
            );
            assert_eq!(
                c.auth().taint().bits(),
                0,
                "{label}: acquire_egress stale incarnation must not taint"
            );

            // (c) `create_chat` -> `SpaceReadOnly`, zero taint.
            let c = make_foreign_run_ctx(&probe_foreign);
            let err = store
                .create_chat(
                    c.clone(),
                    next_mutation(
                        &probe_foreign,
                        &owner,
                        CreateChat {
                            thread: sample_thread_id(236),
                            kind: ChatThreadKind::SpaceGroup,
                            owner: owner.clone(),
                            title: "Probe".into(),
                            project_folder: None,
                        },
                    ),
                )
                .await;
            assert!(
                matches!(err, Err(PortError::Domain(DomainError::SpaceReadOnly))),
                "{label}: create_chat must fail SpaceReadOnly, got {err:?}"
            );
            assert_eq!(c.auth().taint().bits(), 0);

            // (d) Direct writes across existing AND missing entities -> uniform `SpaceReadOnly`, zero taint.
            for (tag, target_note) in [
                ("existing", &existing_note_id),
                ("missing", &missing_note_id),
            ] {
                let c = make_foreign_run_ctx(&probe_foreign);
                let del_err = store
                    .delete_note(
                        c.clone(),
                        next_mutation(
                            &probe_foreign,
                            &owner,
                            DeleteNote {
                                note: target_note.clone(),
                                disposition: DeleteDisposition::Trash,
                            },
                        ),
                    )
                    .await;
                assert!(
                    matches!(del_err, Err(PortError::Domain(DomainError::SpaceReadOnly))),
                    "{label}/{tag}: delete_note must fail SpaceReadOnly, got {del_err:?}"
                );
                assert_eq!(c.auth().taint().bits(), 0);

                let c = make_foreign_run_ctx(&probe_foreign);
                let mv_err = store
                    .move_note(
                        c.clone(),
                        next_mutation(
                            &probe_foreign,
                            &owner,
                            MoveNote {
                                note: target_note.clone(),
                                parent: None,
                                slug: "renamed".into(),
                            },
                        ),
                    )
                    .await;
                assert!(
                    matches!(mv_err, Err(PortError::Domain(DomainError::SpaceReadOnly))),
                    "{label}/{tag}: move_note must fail SpaceReadOnly, got {mv_err:?}"
                );
                assert_eq!(c.auth().taint().bits(), 0);
            }
            let c = make_foreign_run_ctx(&probe_foreign);
            let create_err = store
                .create_note(
                    c.clone(),
                    next_mutation(
                        &probe_foreign,
                        &owner,
                        CreateNote {
                            folder_page: false,
                            note: sample_note_id(238),
                            parent: Some(probe_folder_id.clone()),
                            slug: "probe-new".into(),
                            class: DocClass::UserDoc,
                            carrier: "# New\n".into(),
                        },
                    ),
                )
                .await;
            assert!(
                matches!(
                    create_err,
                    Err(PortError::Domain(DomainError::SpaceReadOnly))
                ),
                "{label}: create_note must fail SpaceReadOnly, got {create_err:?}"
            );
            assert_eq!(c.auth().taint().bits(), 0);

            let c = make_foreign_run_ctx(&probe_foreign);
            let batch_err = store
                .accept_batch(c.clone(), AcceptBatch { items: Vec::new() })
                .await;
            assert!(
                matches!(
                    batch_err,
                    Err(PortError::Domain(DomainError::SpaceReadOnly))
                ),
                "{label}: empty accept_batch must fail SpaceReadOnly, got {batch_err:?}"
            );
            assert_eq!(c.auth().taint().bits(), 0);

            let c = make_foreign_run_ctx(&probe_foreign);
            let lm_err = store
                .link_many(c.clone(), LinkBatch { items: Vec::new() })
                .await;
            assert!(
                matches!(lm_err, Err(PortError::Domain(DomainError::SpaceReadOnly))),
                "{label}: empty link_many must fail SpaceReadOnly, got {lm_err:?}"
            );
            assert_eq!(c.auth().taint().bits(), 0);

            let c = make_foreign_run_ctx(&probe_foreign);
            let ensure_err = store
                .ensure_folder_path(
                    c.clone(),
                    next_mutation(
                        &probe_foreign,
                        &owner,
                        EnsureFolderPath {
                            base: None,
                            path: "oracle-dir/child".into(),
                        },
                    ),
                )
                .await;
            assert!(
                matches!(
                    ensure_err,
                    Err(PortError::Domain(DomainError::SpaceReadOnly))
                ),
                "{label}: ensure_folder_path must fail SpaceReadOnly, got {ensure_err:?}"
            );
            assert_eq!(c.auth().taint().bits(), 0);

            let c = make_foreign_run_ctx(&probe_foreign);
            let mv_folder_err = store
                .move_folder(
                    c.clone(),
                    next_mutation(
                        &probe_foreign,
                        &owner,
                        MoveFolder {
                            folder: probe_folder_id.clone(),
                            new_parent: None,
                        },
                    ),
                )
                .await;
            assert!(
                matches!(
                    mv_folder_err,
                    Err(PortError::Domain(DomainError::SpaceReadOnly))
                ),
                "{label}: move_folder must fail SpaceReadOnly, got {mv_folder_err:?}"
            );
            assert_eq!(c.auth().taint().bits(), 0);

            const AGE_FIXTURE: &str = "-----BEGIN AGE ENCRYPTED FILE-----\n\
YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBURWlGMHlwcXIrYnB2Y3FY\n\
TnlDVkpwTDdPdXdQZFZ3UEw3S1FFYkZET0NjCmhqYWJHWHdTTFE5YzNTNkx3Mmkr\n\
UzJUdTJmaXdRSEhzbGJCTjZCNDFGTEUKLS0tIFd5SnA5Ri85Rk9aaDdnSmRoZXEy\n\
V0lKY3dIZ1ljOE5JVmgzZGR3aHJjTmcK7s9ix86RtDMnTmjU8vkTTLdMW/73vqpS\n\
yPC8DpksHoMx+2Y=\n\
-----END AGE ENCRYPTED FILE-----\n";
            let enc_carrier = format!(
                "---\nclass: encrypted-note\ntitle: Mint Probe\n---\n# Mint Probe\n\n```age\n{AGE_FIXTURE}```\n"
            );
            let dummy_plan = notarium_syntax::patch::plan(
                "# Probe\n",
                notarium_core::span::ByteSpan::new(0, 8).unwrap(),
                vec![(
                    notarium_core::patch::CarrierEditOrigin::Body,
                    notarium_core::span::ByteSpan::new(0, 7).unwrap(),
                    "# Replaced".into(),
                )],
            )
            .unwrap();
            for (tag, target_note) in [
                ("existing", existing_note_id.clone()),
                ("missing", missing_note_id.clone()),
            ] {
                let c = make_foreign_run_ctx(&probe_foreign);
                let mint_err = store
                    .mint_and_purge(
                        c.clone(),
                        next_mutation(
                            &probe_foreign,
                            &owner,
                            notarium_core::ports::MintAndPurge {
                                old_note: target_note.clone(),
                                expected_revision: existing_rev.clone(),
                                new_note: sample_note_id(249),
                                new_slug: Some("minted-probe".into()),
                                encrypted_carrier: enc_carrier.clone(),
                            },
                        ),
                    )
                    .await;
                assert!(
                    matches!(mint_err, Err(PortError::Domain(DomainError::SpaceReadOnly))),
                    "{label}/{tag}: mint_and_purge must fail SpaceReadOnly before note lookup, got {mint_err:?}"
                );
                assert_eq!(c.auth().taint().bits(), 0);

                let c = make_foreign_run_ctx(&probe_foreign);
                let intercept_mut = next_mutation(
                    &probe_foreign,
                    &owner,
                    EditNote {
                        note: target_note,
                        plan: dummy_plan.clone(),
                    },
                );
                let intercept_err = store
                    .commit_intercepted_edit_note(
                        c.clone(),
                        intercept_mut.identity,
                        intercept_mut.preconditions,
                        intercept_mut.input,
                        notarium_canonical::RoomCommandSettlement {
                            owner_id: "collab-probe".into(),
                            expected_lease: LeaseEpoch::new(1).unwrap(),
                            expected_lineage: notarium_core::ids::LineageEpoch::new(1).unwrap(),
                            expected_base_rev: existing_rev.clone(),
                            final_carrier: "# Replaced\n".into(),
                            yrs_snapshot: Vec::new(),
                            compacted_through_update_seq: None,
                        },
                    )
                    .await;
                assert!(
                    matches!(
                        intercept_err,
                        Err(PortError::Domain(DomainError::SpaceReadOnly))
                    ),
                    "{label}/{tag}: commit_intercepted_edit_note must fail SpaceReadOnly before note lookup, got {intercept_err:?}"
                );
                assert_eq!(c.auth().taint().bits(), 0);
            }

            let _ = existing_rev;
        }
    };
    check_oracles_at_state("active").await;
    store
        .change_lifecycle(
            make_budget(),
            AccountCommandIdentity {
                owner: owner.clone(),
                actor: owner.clone(),
                key: CommandKey::from_bytes([
                    0xEC, 0x23, 0x60, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
                hash: ContentDigest::from_bytes([0xEC; 32]),
                expected: notarium_core::ids::ControlRevision::ZERO,
            },
            probe_foreign.clone(),
            SpaceLifecycle::Archived,
        )
        .await
        .unwrap();
    check_oracles_at_state("archived").await;

    // 3. `append_chat` / `compute_entry_egress_tx` counts primary `space_id` alongside
    //    `BranchEgressScope::spaces()` so 64 foreign Spaces + primary (65 > 64) fails
    //    `InvalidLimit`, while 63 foreign Spaces + primary (64 <= 64) succeeds.
    let cap_thread = sample_thread_id(238);
    let primary_owner_ctx = owner_ctx(&probe_primary, owner.clone());
    store
        .create_chat(
            primary_owner_ctx.clone(),
            next_mutation(
                &probe_primary,
                &owner,
                CreateChat {
                    thread: cap_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    title: "Egress Space Cap".into(),
                    project_folder: None,
                },
            ),
        )
        .await
        .unwrap();
    let mut cap_grants = BTreeMap::from([(
        probe_primary.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
    )]);
    let mut foreign_64 = BTreeSet::new();
    for idx in 0..64u8 {
        let mut bytes = [0x91u8; 16];
        bytes[15] = idx;
        let sp = SpaceId::from_bytes(bytes);
        foreign_64.insert(sp.clone());
        cap_grants.insert(
            sp,
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: DocClass::all(),
                write_classes: BTreeSet::new(),
                project_root: None,
            },
        );
    }
    let cap_owner_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([0xEA; 16]),
            cap_grants,
            true,
        )),
        probe_primary.clone(),
        make_budget(),
    )
    .unwrap();
    let cap_run_ctx = claim_run(
        store,
        cap_owner_ctx,
        ChatAudience::Personal,
        &cap_thread,
        &sample_run_id(238),
        ThreadEntrySeq::ZERO,
    )
    .await;
    let over_cap_delta = BranchEgressScope {
        folder_scopes: foreign_64
            .iter()
            .map(|space_id| notarium_core::ports::FolderEgressScope {
                space_id: space_id.clone(),
                project: None,
            })
            .collect(),
        ..BranchEgressScope::default()
    };
    let over_cap_err = store
        .append_chat(
            cap_run_ctx.clone(),
            next_mutation(
                &probe_primary,
                &owner,
                AppendChat {
                    thread: cap_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("over cap".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(over_cap_delta),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            ),
        )
        .await;
    assert_validation_err(&over_cap_err, ValidationReason::InvalidLimit);

    let foreign_63: BTreeSet<SpaceId> = foreign_64.iter().take(63).cloned().collect();
    let foreign_64th = foreign_64
        .iter()
        .nth(63)
        .expect("64th distinct foreign Space")
        .clone();
    let exact_cap_delta = BranchEgressScope {
        folder_scopes: foreign_63
            .into_iter()
            .map(|space_id| notarium_core::ports::FolderEgressScope {
                space_id,
                project: None,
            })
            .collect(),
        ..BranchEgressScope::default()
    };
    let exact_cap_committed = store
        .append_chat(
            cap_run_ctx.clone(),
            next_mutation(
                &probe_primary,
                &owner,
                AppendChat {
                    thread: cap_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("exact cap".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(exact_cap_delta),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            ),
        )
        .await
        .expect("63 foreign Spaces + 1 primary Space (64 total) must succeed");

    // Cumulative merged cap check (`compute_entry_egress_tx`): appending a child
    // entry with a single 64th distinct foreign Space passes single-delta validation
    // (2 <= 64) and must fail merged validation (65 > 64) with `InvalidLimit`.
    let child_64th_delta = BranchEgressScope {
        folder_scopes: BTreeSet::from([notarium_core::ports::FolderEgressScope {
            space_id: foreign_64th,
            project: None,
        }]),
        ..BranchEgressScope::default()
    };
    let merged_over_cap_err = store
        .append_chat(
            cap_run_ctx,
            next_mutation(
                &probe_primary,
                &owner,
                AppendChat {
                    thread: cap_thread,
                    parent: exact_cap_committed.value.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("merged over cap".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(child_64th_delta),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            ),
        )
        .await;
    assert_validation_err(&merged_over_cap_err, ValidationReason::InvalidLimit);

    // 4. Hidden-class direct-write isolation: an untainted `Shared`-audience
    //    `AgentRun` (whose grant excludes `DocClass::Profile` from both read and
    //    write) targeting an existing `Profile` note on an Active Space must
    //    receive `ResourceNotFound` (matching non-existent notes, not `SpaceReadOnly`).
    let profile_note_id = sample_note_id(250);
    store
        .create_note(
            primary_owner_ctx.clone(),
            next_mutation(
                &probe_primary,
                &owner,
                CreateNote {
                    note: profile_note_id.clone(),
                    parent: None,
                    slug: "hidden-profile-note".into(),
                    class: DocClass::Profile,
                    carrier: "# User Profile\n".into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    let shared_run_auth = primary_owner_ctx
        .auth()
        .for_agent_run(
            sample_run_id(250),
            probe_primary.space_id.clone(),
            ChatAudience::Shared,
            primary_owner_ctx.auth().spaces().clone(),
        )
        .unwrap();
    let shared_run_ctx =
        SpaceContext::new(shared_run_auth, probe_primary.clone(), make_budget()).unwrap();
    let hidden_delete_err = store
        .delete_note(
            shared_run_ctx,
            next_mutation(
                &probe_primary,
                &owner,
                DeleteNote {
                    note: profile_note_id,
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            hidden_delete_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "Shared AgentRun deleting hidden Profile note must fail ResourceNotFound, got {hidden_delete_err:?}"
    );
}
