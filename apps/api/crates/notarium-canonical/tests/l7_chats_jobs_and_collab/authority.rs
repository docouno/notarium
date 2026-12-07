use super::*;
use notarium_core::{auth::AuthenticatedCredential, ids::ScheduleId};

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
        .create_job(admitted.clone(), hidden_export())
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
    store
        .create_job(admitted.clone(), hidden_export())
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
    store
        .create_job(admitted.clone(), hidden_export())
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
        .create_job(
            admitted.clone(),
            next_mutation(
                &scope,
                &owner,
                ContentJobKind::Export {
                    notes: vec![enc_note],
                    encrypted: false,
                },
            ),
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
    // both first-page and continuation queries must use `idx_content_jobs_created_seq`
    // without `TEMP B-TREE` (SQLite) or `Sort` (PostgreSQL).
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
    let digest_plan = store
        .explain_job_progress_digest_plan_for_test(&scope.space_id, 31)
        .await
        .unwrap();
    assert!(
        digest_plan.contains("idx_content_jobs_claim"),
        "job_progress_digest plan must seek idx_content_jobs_claim (not scan PK), got:\n{digest_plan}"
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
        claim_plan.contains("idx_content_jobs_claim"),
        "claim_next_job plan must seek idx_content_jobs_claim, got:\n{claim_plan}"
    );
    assert!(
        !claim_plan.contains("idx_content_jobs_created_seq"),
        "claim_next_job plan must not scan full history via idx_content_jobs_created_seq, got:\n{claim_plan}"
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
}
