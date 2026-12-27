#[path = "support/ports.rs"]
mod support;
use notarium_core::{
    DomainError,
    auth::*,
    classes::*,
    ids::*,
    model::*,
    ports::{control::*, *},
    query::*,
    receipt::*,
    value::{ScalarValue, YamlValue},
};
use std::{
    collections::BTreeMap,
    future::Future,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};

fn ready<T>(mut future: PortFuture<'_, T>) -> Result<T, notarium_core::error::PortError> {
    match Future::poll(future.as_mut(), &mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("pure test double unexpectedly scheduled runtime work"),
    }
}

/// Small immutable consumer fixture: pagination must represent real identities
/// without synthetic NoteIds or fallback to a different package revision.
#[derive(Default)]
struct ReadFixture {
    notes: Vec<NoteSnapshot>,
    threads: Vec<ChatThread>,
    jobs: Vec<ContentJob>,
}
impl ReadFixture {
    fn seed(&self, ctx: SpaceContext, request: ChangeRead) -> PortFuture<'_, ChangeReadResult> {
        Box::pin(async move {
            ctx.check_current(&scope(1))?;
            let (cutoff, after, limit) = match request {
                ChangeRead::Seed {
                    scope: expected,
                    cutoff,
                    limit,
                } => {
                    expected.check(&scope(1))?;
                    (
                        cursor(cutoff.unwrap_or(SpaceSeq::new(10).unwrap()).get()),
                        None,
                        limit,
                    )
                }
                ChangeRead::ContinueSeed { cursor } => {
                    cursor.cutoff.check(&scope(1))?;
                    (cursor.cutoff, Some(cursor.after), cursor.limit)
                }
                ChangeRead::Log { .. } => {
                    return Err(DomainError::ResourceNotFound.into());
                }
            };
            let mut positions = Vec::new();
            positions.extend(
                self.notes
                    .iter()
                    .map(|n| SeedPosition::NotesAfter(n.document.reference().note_id.clone())),
            );
            positions.extend(
                self.threads
                    .iter()
                    .map(|t| SeedPosition::ThreadsAfter(t.id.clone())),
            );
            let start = after
                .as_ref()
                .map_or(0, |p| positions.iter().position(|v| v == p).unwrap() + 1);
            let end = (start + usize::from(limit.get())).min(positions.len());
            let mut notes = vec![];
            let mut threads = vec![];
            for position in &positions[start..end] {
                match position {
                    SeedPosition::NotesAfter(id) => notes.push(
                        self.notes
                            .iter()
                            .find(|n| &n.document.reference().note_id == id)
                            .unwrap()
                            .clone(),
                    ),
                    SeedPosition::ThreadsAfter(id) => {
                        threads.push(self.threads.iter().find(|t| &t.id == id).unwrap().clone())
                    }
                }
            }
            let next = (end < positions.len()).then(|| SeedCursor {
                cutoff: cutoff.clone(),
                after: positions[end - 1].clone(),
                limit,
            });
            Ok(ChangeReadResult::Seed(ChangeSeed {
                notes,
                threads,
                cutoff,
                next,
            }))
        })
    }
}
fn resource_facts(class: DocClass) -> ResourceFacts {
    ResourceFacts {
        space: Space {
            id: scope(1).space_id,
            lifecycle: SpaceLifecycle::Active,
            kind: SpaceKind::Personal,
        },
        class,
        project: None,
        ancestor_folders: vec![],
        space_ability: false,
        folder_write_locked: false,
        note: None,
    }
}
fn note_snapshot(byte: u8, class: DocClass, lifecycle: Lifecycle) -> NoteSnapshot {
    NoteSnapshot {
        current_ability_scope: None,
        document: ClassifiedDocument::from_canonical(
            NoteRef {
                space_id: scope(1).space_id,
                note_id: NoteId::from_bytes([byte; 16]),
            },
            RevisionId::from_bytes([byte; 16]),
            resource_facts(class),
            lifecycle,
            "authored text".into(),
            ContentDigest::from_bytes([byte; 32]),
        )
        .unwrap(),
        parent: None,
        byte_size: 13,
        fields: BTreeMap::new(),
        diagnostics: vec![],
        provenance: None,
    }
}
impl NoteReadPort for ReadFixture {
    fn resolve_folder_path(
        &self,
        ctx: SpaceContext,
        base: Option<FolderId>,
        path: String,
    ) -> PortFuture<'_, Option<FolderSnapshot>> {
        support::RejectingPorts.resolve_folder_path(ctx, base, path)
    }
    fn list_child_folders(
        &self,
        ctx: SpaceContext,
        request: notarium_core::ports::ChildFoldersRequest,
    ) -> PortFuture<'_, ChildFolders> {
        support::RejectingPorts.list_child_folders(ctx, request)
    }
    fn note_claims_authored_link(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        revision: Option<RevisionId>,
        authored_name: String,
    ) -> PortFuture<'_, bool> {
        support::RejectingPorts.note_claims_authored_link(ctx, note, revision, authored_name)
    }
    fn space_schema_snapshot(
        &self,
        ctx: SpaceContext,
        revision: Option<RevisionId>,
    ) -> PortFuture<'_, SpaceSchemaSnapshot> {
        support::RejectingPorts.space_schema_snapshot(ctx, revision)
    }
    fn project_bootstrap_snapshot(
        &self,
        ctx: SpaceContext,
        project: FolderRef,
        children_limit: PageLimit,
    ) -> PortFuture<'_, ProjectBootstrapSnapshot> {
        support::RejectingPorts.project_bootstrap_snapshot(ctx, project, children_limit)
    }
    fn project_note_counts(
        &self,
        ctx: SpaceContext,
        project: FolderRef,
        causal: CausalBasis,
        expected_folder_cut: Option<SpaceSeq>,
    ) -> PortFuture<'_, ProjectNoteCounts> {
        support::RejectingPorts.project_note_counts(ctx, project, causal, expected_folder_cut)
    }
    fn get_note(&self, ctx: SpaceContext, request: GetNote) -> PortFuture<'_, NoteSnapshot> {
        Box::pin(async move {
            ctx.check_current(&scope(1))?;
            let note = self
                .notes
                .iter()
                .find(|n| n.document.reference().note_id == request.note)
                .ok_or(DomainError::ResourceNotFound)?;
            note.document.explicit_read(ctx.auth())?;
            Ok(note.clone())
        })
    }
    fn get_note_metadata(
        &self,
        ctx: SpaceContext,
        request: GetNote,
    ) -> PortFuture<'_, NoteMetadataSnapshot> {
        Box::pin(async move {
            let snapshot = self.get_note(ctx, request).await?;
            Ok(NoteMetadataSnapshot {
                current_ability_scope: snapshot.current_ability_scope,
                fixed_memory: false,
                metadata: snapshot.document.metadata(),
                parent: snapshot.parent,
                byte_size: snapshot.byte_size,
                provenance: snapshot.provenance,
            })
        })
    }
    fn list_notes(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<NoteQuery>,
    ) -> PortFuture<'_, FolderPage> {
        Box::pin(async move {
            ctx.check_current(&scope(1))?;
            let ReadRequest::Open { query, .. } = request else {
                return Err(DomainError::ResourceNotFound.into());
            };
            let items: Vec<NoteListCard> = self
                .notes
                .iter()
                .filter(|n| {
                    query.lifecycle.includes(n.document.lifecycle())
                        && query.classes.contains(&n.document.class())
                })
                .map(|n| {
                    Ok(NoteListCard {
                        document: n.document.listing(ctx.auth())?,
                        title: "Title".into(),
                        path: "note.md".into(),
                        tags: vec![],
                        view_type: None,
                    })
                })
                .collect::<notarium_core::DomainResult<_>>()?;
            Ok(FolderPage {
                folder: FolderRef {
                    space_id: scope(1).space_id,
                    folder_id: FolderId::from_bytes([1; 16]),
                },
                page: None,
                total: items.len() as u64,
                children: CursorPage {
                    items,
                    next: None,
                    scope: scope(1),
                    canonical_seq: SpaceSeq::new(10).unwrap(),
                    projected_seq: SpaceSeq::new(10).unwrap(),
                    incomplete: false,
                    diagnostics: vec![],
                },
            })
        })
    }
    fn recent_activity(
        &self,
        ctx: SpaceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult> {
        self.seed(ctx, request)
    }
    fn read_changes(
        &self,
        ctx: SpaceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult> {
        self.seed(ctx, request)
    }
}
impl ContentJobPort for ReadFixture {
    fn create_job(
        &self,
        ctx: SpaceContext,
        request: Mutation<ContentJobKind>,
    ) -> PortFuture<'_, Committed<ContentJob>> {
        support::RejectingPorts.create_job(ctx, request)
    }
    fn get_job(&self, ctx: SpaceContext, job: JobId) -> PortFuture<'_, ContentJob> {
        support::RejectingPorts.get_job(ctx, job)
    }
    fn cancel_job(
        &self,
        ctx: SpaceContext,
        request: Mutation<CancelJob>,
    ) -> PortFuture<'_, Committed<ContentJob>> {
        support::RejectingPorts.cancel_job(ctx, request)
    }
    fn list_jobs(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<JobQuery, JobId>,
    ) -> PortFuture<'_, CursorPage<ContentJob, JobId>> {
        Box::pin(async move {
            ctx.check_current(&scope(1))?;
            let (start, limit) = match request {
                ReadRequest::Open { query, .. } => (0, usize::from(query.limit.get())),
                ReadRequest::Continue { cursor } => {
                    cursor.check(&fixture_read())?;
                    (
                        self.jobs
                            .iter()
                            .position(|j| j.id == cursor.last.entity_id)
                            .unwrap()
                            + 1,
                        200,
                    )
                }
            };
            let end = (start + limit).min(self.jobs.len());
            let next = (end < self.jobs.len()).then(|| KeysetCursor {
                version: 1,
                scope: scope(1),
                fingerprint: fixture_read().fingerprint,
                effective_read: fixture_read().id,
                generation: fixture_read().cut.generation,
                base_cut: fixture_read().cut.projected_seq,
                last: SortTuple {
                    cells: vec![],
                    entity_id: self.jobs[end - 1].id.clone(),
                },
            });
            Ok(CursorPage {
                items: self.jobs[start..end].to_vec(),
                next,
                scope: scope(1),
                canonical_seq: SpaceSeq::new(10).unwrap(),
                projected_seq: SpaceSeq::new(10).unwrap(),
                incomplete: false,
                diagnostics: vec![],
            })
        })
    }
}
fn fixture_read() -> EffectiveRead {
    EffectiveRead {
        id: EffectiveReadId::from_bytes([1; 16]),
        cut: SnapshotCut {
            scope: scope(1),
            generation: ProjectionGeneration::new(1).unwrap(),
            canonical_seq: SpaceSeq::new(10).unwrap(),
            projected_seq: SpaceSeq::new(10).unwrap(),
        },
        fingerprint: ContentDigest::from_bytes([1; 32]),
        exact_receipts: ReceiptSet::default(),
        overlay: vec![],
    }
}

#[test]
fn paginated_seed_and_jobs_preserve_their_own_identity_types_and_cut() {
    for (note_count, thread_count) in [(0, 201), (2, 201), (201, 2)] {
        let fixture = ReadFixture {
            notes: (1..=note_count)
                .map(|n| note_snapshot(n, DocClass::UserDoc, Lifecycle::Active))
                .collect(),
            threads: (1..=thread_count)
                .map(|n| ChatThread {
                    id: ChatThreadId::from_bytes([n; 16]),
                    space: scope(1).space_id,
                    kind: ChatThreadKind::Personal,
                    owner: PrincipalId::from_bytes([1; 16]),
                    project_folder: None,
                    title: "".into(),
                    active_run: None,
                    head: ThreadEntrySeq::ZERO,
                    revision: RevisionId::from_bytes([n; 16]),
                    updated_seq: SpaceSeq::new(u64::from(n)).unwrap(),
                    tainted: false,
                    taint_mask: 0,
                })
                .collect(),
            jobs: (1..=201)
                .map(|n| ContentJob {
                    id: JobId::from_bytes([n; 16]),
                    kind: ContentJobKind::Backup,
                    state: JobState::Queued,
                    completed_units: 0,
                    total_units: None,
                    lease: LeaseEpoch::ZERO,
                    import_diagnostic: None,
                    artifacts: vec![],
                })
                .collect(),
        };
        let reader: &dyn NoteReadPort = &fixture;
        let mut request = ChangeRead::Seed {
            scope: scope(1),
            cutoff: Some(SpaceSeq::new(10).unwrap()),
            limit: PageLimit::new(200).unwrap(),
        };
        let mut notes = vec![];
        let mut threads = vec![];
        let mut pages = 0;
        loop {
            let ChangeReadResult::Seed(page) =
                ready(reader.read_changes(context(), request)).unwrap()
            else {
                panic!()
            };
            assert_eq!(page.cutoff, cursor(10));
            assert!(page.notes.len() + page.threads.len() <= 200);
            notes.extend(
                page.notes
                    .into_iter()
                    .map(|n| n.document.reference().note_id.clone()),
            );
            threads.extend(page.threads.into_iter().map(|t| t.id));
            pages += 1;
            match page.next {
                Some(cursor) => request = ChangeRead::ContinueSeed { cursor },
                None => break,
            }
        }
        assert_eq!(pages, 2);
        assert_eq!(
            notes,
            fixture
                .notes
                .iter()
                .map(|n| n.document.reference().note_id.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            threads,
            fixture
                .threads
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>()
        );
        let jobs: &dyn ContentJobPort = &fixture;
        let first = ready(jobs.list_jobs(
            context(),
            ReadRequest::Open {
                query: JobQuery {
                    states: vec![JobState::Queued],
                    limit: PageLimit::new(200).unwrap(),
                },
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        ))
        .unwrap();
        let next = first.next.unwrap();
        let last: JobId = next.last.entity_id.clone();
        assert_eq!(last, fixture.jobs[199].id);
        let second =
            ready(jobs.list_jobs(context(), ReadRequest::Continue { cursor: next })).unwrap();
        assert_eq!(first.items.len(), 200);
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].id, fixture.jobs[200].id);
        assert!(second.next.is_none());
    }
}

#[test]
fn trash_is_readable_and_listable_without_secondary_content_capabilities() {
    let fixture = ReadFixture {
        notes: vec![
            note_snapshot(1, DocClass::UserDoc, Lifecycle::Trashed),
            note_snapshot(2, DocClass::EncryptedNote, Lifecycle::Trashed),
            note_snapshot(3, DocClass::UserDoc, Lifecycle::Purged),
        ],
        ..ReadFixture::default()
    };
    let reader: &dyn NoteReadPort = &fixture;
    let note = ready(reader.get_note(
        context(),
        GetNote {
            note: NoteId::from_bytes([1; 16]),
            revision: None,
            causal: CausalBasis::Exact(ReceiptSet::default()),
        },
    ))
    .unwrap();
    assert_eq!(note.document.lifecycle(), Lifecycle::Trashed);
    assert_eq!(
        note.document.explicit_read(&auth()).unwrap(),
        "authored text"
    );
    let list = ready(reader.list_notes(
        context(),
        ReadRequest::Open {
            query: NoteQuery {
                folder: None,
                recursive: true,
                classes: DocClass::all(),
                lifecycle: LifecycleMask::Trashed,
                tag: None,
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::All(vec![]),
                },
                sort: SortSpec::default(),
                limit: PageLimit::new(200).unwrap(),
            },
            causal: CausalBasis::Exact(ReceiptSet::default()),
        },
    ))
    .unwrap();
    assert_eq!(list.children.items.len(), 2);
    assert!(
        list.children
            .items
            .iter()
            .all(|c| c.document.lifecycle() == Lifecycle::Trashed)
    );
    for note in &fixture.notes {
        assert!(ClassEgressFence::search(note.document.clone(), &auth()).is_err());
        assert!(ClassEgressFence::projection(note.document.clone(), &auth()).is_err());
    }
    assert!(
        ready(reader.get_note(
            context(),
            GetNote {
                note: NoteId::from_bytes([3; 16]),
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default())
            }
        ))
        .is_err()
    );
}

fn scope(history: u8) -> HistoryScope {
    HistoryScope {
        space_id: SpaceId::from_bytes([1; 16]),
        incarnation: HistoryIncarnation::from_bytes([history; 16]),
    }
}
fn budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes([1; 16]),
        cancellation: Cancellation::default(),
        remaining: Duration::from_secs(1),
    }
}
fn auth() -> EngineAuthContext {
    EngineAuthContext::for_human(
        VerifiedHuman::attest(
            PrincipalId::from_bytes([1; 16]),
            GrantId::from_bytes([1; 16]),
            BTreeMap::from([(
                scope(1).space_id,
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
    )
}
fn context() -> SpaceContext {
    SpaceContext::new(auth(), scope(1), budget()).unwrap()
}
fn identity(byte: u8) -> CommandIdentity {
    CommandIdentity {
        scope: scope(1),
        actor: PrincipalId::from_bytes([1; 16]),
        key: CommandKey::from_bytes([byte; 16]),
        hash: ContentDigest::from_bytes([byte; 32]),
    }
}

#[test]
fn all_nine_port_boundaries_are_object_safe_and_use_runtime_free_send_futures() {
    let ports = Arc::new(support::RejectingPorts);
    let _: Arc<dyn EnginePort> = ports.clone();
    let control: Arc<dyn ControlPort> = ports.clone();
    let _: Arc<dyn StructuralReadPort> = ports.clone();
    let _: Arc<dyn ChangeBroadcast> = ports.clone();
    let _: Arc<dyn EmbeddingProviderPort> = ports.clone();
    let _: Arc<dyn LiveCollabInterceptor> = ports.clone();
    let _: Arc<dyn EventBusPort> = ports.clone();
    let _: Arc<dyn SessionRevocationPort> = ports.clone();
    let _: Arc<dyn BackupParticipantPort> = ports.clone();
    let _: Arc<dyn BoardMutationFactsProvider> = ports.clone();
    fn require_send<T: Send>(_: &T) {}
    let call = control.whoami(AccountContext::new(auth(), budget()));
    require_send(&call);
    assert!(matches!(
        ready(call),
        Err(notarium_core::error::PortError::Domain(
            DomainError::ResourceNotFound
        ))
    ));
    let evidence = AuthEvidence::new(
        AuthEvidenceKind::Pat,
        "test-credential-must-not-appear".into(),
    );
    assert!(!format!("{evidence:?}").contains("test-credential"));
    assert!(
        ready(control.resolve_auth(PreAuthContext {
            budget: budget(),
            evidence
        }))
        .is_err()
    );
    assert!(context().check_current(&scope(2)).is_err());
    let cancellation = budget().cancellation;
    let clone = cancellation.clone();
    clone.cancel();
    assert!(cancellation.is_cancelled());
    assert!(
        ServiceAuthority::admit(ServicePurpose::Projection)
            .require(ServicePurpose::Backup)
            .is_err()
    );
}

#[test]
fn room_open_close_and_command_changes_invalidate_linear_reservations() {
    let note = NoteId::from_bytes([1; 16]);
    let mut room = RoomFenceState::new(note.clone(), scope(1), LeaseEpoch::ZERO);
    let RollbackReservation::Closed(stale) = room.reserve(identity(1)).unwrap() else {
        panic!()
    };
    room.open().unwrap();
    assert!(matches!(
        room.reserve(identity(1)).unwrap(),
        RollbackReservation::SkippedRoomActive
    ));
    room.close().unwrap();
    assert!(room.consume(stale, &identity(1)).is_err());
    let RollbackReservation::Closed(wrong_command) = room.reserve(identity(1)).unwrap() else {
        panic!()
    };
    assert!(room.consume(wrong_command, &identity(2)).is_err());
    let RollbackReservation::Closed(valid) = room.reserve(identity(1)).unwrap() else {
        panic!()
    };
    let permit = room.consume(valid, &identity(1)).unwrap();
    assert_eq!(permit.note, note);
    assert_eq!(permit.identity, identity(1));
    let restored = CommandIdentity {
        scope: scope(2),
        ..identity(1)
    };
    assert!(room.reserve(restored).is_err());
}

#[test]
fn board_interception_retains_rank_intent_and_unforgeable_facts() {
    let authority = BoardPlannerAuthority::admit();
    let other_authority = BoardPlannerAuthority::admit();
    let board = MoveBoardCard {
        view: ViewRef {
            note: NoteId::from_bytes([1; 16]),
            key: ViewKey::from_bytes([1; 16]),
        },
        note: NoteId::from_bytes([2; 16]),
        group: GroupKey::Value(ScalarValue::String("done".into())),
        before: None,
        after: Some(RankNeighbor {
            note: NoteId::from_bytes([3; 16]),
            expected_rank: RankExpectation::Absent,
        }),
        fields: BTreeMap::from([("status".into(), Some(YamlValue::String("done".into())))]),
        expected_note: RevisionId::from_bytes([1; 16]),
        expected_view: RevisionId::from_bytes([1; 16]),
        expected_rank: RankExpectation::Absent,
    };
    let facts = BoardMoveFacts::attest(
        &authority,
        BoardMoveFactsSpec {
            scope: scope(1),
            cutoff: SpaceSeq::new(10).unwrap(),
            view: board.view.clone(),
            view_revision: board.expected_view.clone(),
            schema_revision: None,
            descriptor_fingerprint: ContentDigest::from_bytes([7; 32]),
            group_field: "status".into(),
            group_field_kind: BoardGroupFieldKind::String,
            groups: vec![EvaluatedBoardGroup {
                group: board.group.clone(),
                rows: vec![EvaluatedBoardRow {
                    note: NoteId::from_bytes([3; 16]),
                    expected_note: RevisionId::from_bytes([3; 16]),
                    expected_rank: RankExpectation::Absent,
                    base_order_binding: ContentDigest::from_bytes([3; 32]),
                }],
            }],
            before_placement: SemanticPlacement::InGroup {
                group: GroupKey::Value(ScalarValue::String("todo".into())),
                predecessor: None,
                successor: None,
            },
            base_order_binding: ContentDigest::from_bytes([2; 32]),
            after_eligible_in_group: true,
        },
    );
    assert!(facts.verify_authority(&authority).is_ok());
    assert!(facts.verify_authority(&other_authority).is_err());
    let request = InterceptedMutation {
        context: context(),
        identity: identity(1),
        preconditions: Preconditions {
            revision: Some(board.expected_note.clone()),
            ..Preconditions::default()
        },
        payload: InterceptedPayload::MoveBoardCard {
            card: board.clone(),
            facts: Box::new(facts.clone()),
        },
    };
    let InterceptedPayload::MoveBoardCard {
        card: intercepted,
        facts: intercepted_facts,
    } = request.payload
    else {
        panic!()
    };
    assert_eq!(intercepted, board);
    assert_eq!(*intercepted_facts, facts);
    let moved_elsewhere = MoveBoardCard {
        before: board.after.clone(),
        after: None,
        ..board.clone()
    };
    assert_ne!(board, moved_elsewhere);
    assert_eq!(board.fields, moved_elsewhere.fields);
}

#[test]
fn completion_accepts_authorized_chat_provenance_without_inventing_a_note() {
    let space = Space {
        id: scope(1).space_id,
        kind: SpaceKind::Shared,
        lifecycle: SpaceLifecycle::Active,
    };
    let policy = ProviderPolicy {
        provider: ProviderResourceId::from_bytes([1; 16]),
        audience: ProviderAudience::Shared {
            space: space.id.clone(),
            attached: true,
            space_consented: true,
            sender_consented: true,
        },
        allowed_classes: DocClass::all(),
    };
    let entry = CanonicalChatContent::from_canonical(
        space.clone(),
        ChatThreadId::from_bytes([1; 16]),
        ThreadEntrySeq::new(1).unwrap(),
        false,
        "hello-provider".into(),
        ContentDigest::from_bytes([1; 32]),
        None,
    );
    assert!(!format!("{entry:?}").contains("hello-provider"));
    let admitted = ClassEgressFence::chat(entry.clone(), &auth(), &policy).unwrap();
    assert_eq!(admitted.text(), "hello-provider");
    assert_eq!(admitted.provider(), &policy.provider);
    let denied = ProviderPolicy {
        audience: ProviderAudience::Personal { consented: true },
        ..policy.clone()
    };
    assert!(ClassEgressFence::chat(entry, &auth(), &denied).is_err());
    let tainted = CanonicalChatContent::from_canonical(
        space,
        ChatThreadId::from_bytes([1; 16]),
        ThreadEntrySeq::new(2).unwrap(),
        true,
        "external".into(),
        ContentDigest::from_bytes([2; 32]),
        None,
    );
    assert!(ClassEgressFence::chat(tainted, &auth(), &policy).is_err());
}

#[test]
fn mcp_coverage_has_27_named_operations_and_typed_method_witnesses() {
    // Registry orchestration belongs to the agent adapter. These references fail
    // to compile if its required domain operation disappears or becomes generic.
    let tools = [
        "start_session",
        "list_abilities",
        "use_role",
        "use_skill",
        "whoami",
        "get_my_projects",
        "list_notes",
        "search",
        "get_note",
        "recall",
        "get_ability",
        "create_ability",
        "edit_ability",
        "delete_ability",
        "create_note",
        "create_notes",
        "edit_note",
        "remember_about_user",
        "remember_about_project",
        "link",
        "link_many",
        "delete_note",
        "move_note",
        "rename_note",
        "move_folder",
        "rename_folder",
        "rename_project",
    ];
    assert_eq!(
        tools
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        27
    );
    let _ = (
        <dyn ControlPort>::start_or_resume_episode,
        <dyn ControlPort>::get_episode_by_name,
        <dyn ControlPort>::bootstrap_context,
        <dyn ControlPort>::list_ability_mutes,
        <dyn ControlPort>::set_ability_mute,
        <dyn ControlPort>::narrow_auth_for_provider,
        <dyn ControlPort>::update_episode,
        <dyn ControlPort>::whoami,
        <dyn ControlPort>::list_projects,
        <dyn ControlPort>::inspect_memory_target,
    );
    let _ = (
        <dyn EnginePort>::list_notes,
        <dyn EnginePort>::recent_activity,
        <dyn EnginePort>::search,
        <dyn EnginePort>::get_note,
        <dyn EnginePort>::query_view,
        <dyn EnginePort>::recall,
        <dyn EnginePort>::create_note,
        <dyn EnginePort>::create_note_at,
        <dyn EnginePort>::accept_batch,
        <dyn EnginePort>::edit_note,
        <dyn EnginePort>::append_memory,
        <dyn EnginePort>::link,
        <dyn EnginePort>::link_many,
        <dyn EnginePort>::delete_note,
        <dyn EnginePort>::move_note,
        <dyn EnginePort>::move_note_to,
        <dyn EnginePort>::rename_note,
        <dyn EnginePort>::move_folder,
        <dyn EnginePort>::rename_folder,
        <dyn EnginePort>::rename_project,
    );
}

struct ClusterGraphFixture {
    cut: SnapshotCut,
    clusters: BTreeMap<ClusterId, Vec<NoteId>>,
    project: FolderId,
}
impl ViewGraphPort for ClusterGraphFixture {
    fn query_view(
        &self,
        ctx: SpaceContext,
        request: ReadRequest<ViewQuery>,
    ) -> PortFuture<'_, ViewResult> {
        support::RejectingPorts.query_view(ctx, request)
    }
    fn move_board_card(
        &self,
        ctx: SpaceContext,
        request: Mutation<MoveBoardCard>,
    ) -> PortFuture<'_, Committed<BoardMoveResult>> {
        support::RejectingPorts.move_board_card(ctx, request)
    }
    fn query_graph(&self, ctx: SpaceContext, request: GraphQuery) -> PortFuture<'_, GraphResult> {
        Box::pin(async move {
            ctx.check_current(&self.cut.scope)?;
            request.validate()?;
            let mut edges = vec![];
            let nodes: Vec<_> = match request.tier {
                GraphTier::Superclusters => {
                    let nodes: Vec<_> = self
                        .clusters
                        .iter()
                        .map(|(id, members)| GraphNode {
                            id: GraphNodeId::Cluster(id.clone()),
                            card: None,
                            member_count: members.len() as u64,
                        })
                        .collect();
                    if nodes.len() == 2 {
                        edges.push(GraphEdge {
                            source: nodes[0].id.clone(),
                            target: nodes[1].id.clone(),
                            weight: 1.0,
                        });
                    }
                    nodes
                }
                GraphTier::Lens {
                    cluster,
                    project,
                    tags,
                } => {
                    let members: Vec<_> = match cluster {
                        Some(id) => self
                            .clusters
                            .get(&id)
                            .ok_or(DomainError::ResourceNotFound)?
                            .clone(),
                        None => self
                            .clusters
                            .values()
                            .flatten()
                            .cloned()
                            .collect::<std::collections::BTreeSet<_>>()
                            .into_iter()
                            .collect(),
                    };
                    // Every fixture member belongs to this project and tag.
                    let matches = project.is_none_or(|p| p == self.project)
                        && tags.iter().all(|tag| tag == "visible")
                        && request.filter.matches(&BTreeMap::new(), &BTreeMap::new())?;
                    members
                        .into_iter()
                        .filter(|_| matches)
                        .map(|id| GraphNode {
                            id: GraphNodeId::Note(id),
                            card: None,
                            member_count: 1,
                        })
                        .collect()
                }
                GraphTier::Neighborhood { .. } => {
                    return Err(DomainError::ResourceNotFound.into());
                }
            };
            Ok(GraphResult {
                nodes,
                edges,
                hidden_count: 0,
                truncated: false,
                cut: self.cut.clone(),
            })
        })
    }
}

#[test]
fn cluster_identity_survives_membership_changes_and_selects_a_typed_lens() {
    let first = ClusterId::from_bytes([1; 16]);
    let second = ClusterId::from_bytes([2; 16]);
    let note = |value| NoteId::from_bytes([value; 16]);
    let project = FolderId::from_bytes([3; 16]);
    let query = |tier| GraphQuery {
        tier,
        filter: FieldFilterAstV1 {
            version: 1,
            predicate: Predicate::All(vec![]),
        },
        causal: None,
    };
    let old = ClusterGraphFixture {
        cut: fixture_read().cut,
        clusters: BTreeMap::from([
            (first.clone(), vec![note(1), note(2)]),
            (second.clone(), vec![note(3)]),
        ]),
        project: project.clone(),
    };
    let new = ClusterGraphFixture {
        cut: SnapshotCut {
            generation: ProjectionGeneration::new(2).unwrap(),
            projected_seq: SpaceSeq::new(11).unwrap(),
            canonical_seq: SpaceSeq::new(11).unwrap(),
            ..old.cut.clone()
        },
        clusters: BTreeMap::from([
            (first.clone(), vec![note(2), note(4)]),
            (second.clone(), vec![note(3), note(1)]),
        ]),
        project: project.clone(),
    };
    let old_port: &dyn ViewGraphPort = &old;
    let new_port: &dyn ViewGraphPort = &new;
    let before = ready(old_port.query_graph(context(), query(GraphTier::Superclusters))).unwrap();
    let after = ready(new_port.query_graph(context(), query(GraphTier::Superclusters))).unwrap();
    let expected = vec![
        GraphNodeId::Cluster(first.clone()),
        GraphNodeId::Cluster(second.clone()),
    ];
    for result in [&before, &after] {
        assert_eq!(
            result
                .nodes
                .iter()
                .map(|n| n.id.clone())
                .collect::<Vec<_>>(),
            expected
        );
        assert!(result.nodes.iter().all(|n| n.card.is_none()));
        assert_eq!(result.edges[0].source, expected[0]);
        assert_eq!(result.edges[0].target, expected[1]);
    }
    assert_ne!(before.cut.generation, after.cut.generation);
    assert_eq!(before.nodes[1].member_count, 1);
    assert_eq!(after.nodes[1].member_count, 2);
    let GraphNodeId::Cluster(selected) = after.nodes[0].id.clone() else {
        panic!("the supernode must carry a cluster identity");
    };
    let lens = |cluster, project| {
        query(GraphTier::Lens {
            cluster,
            project,
            tags: vec!["visible".into()],
        })
    };
    for (port, members) in [
        (
            old_port,
            vec![GraphNodeId::Note(note(1)), GraphNodeId::Note(note(2))],
        ),
        (
            new_port,
            vec![GraphNodeId::Note(note(2)), GraphNodeId::Note(note(4))],
        ),
    ] {
        let result = ready(port.query_graph(
            context(),
            lens(Some(selected.clone()), Some(project.clone())),
        ))
        .unwrap();
        assert_eq!(
            result.nodes.into_iter().map(|n| n.id).collect::<Vec<_>>(),
            members
        );
    }
    let excluded = ready(new_port.query_graph(
        context(),
        lens(Some(selected), Some(FolderId::from_bytes([9; 16]))),
    ))
    .unwrap();
    assert!(excluded.nodes.is_empty());
    assert!(
        ready(new_port.query_graph(context(), lens(Some(ClusterId::from_bytes([9; 16])), None),))
            .is_err()
    );
    let stale = SpaceContext::new(auth(), scope(2), budget()).unwrap();
    assert!(ready(new_port.query_graph(stale, query(GraphTier::Superclusters))).is_err());
    assert_eq!(query(GraphTier::Superclusters).node_limit(), 500);
    assert_eq!(lens(None, None).node_limit(), 2000);
    assert!(
        query(GraphTier::Neighborhood {
            note: note(1),
            hops: 3
        })
        .validate()
        .is_err()
    );
}

struct GraphFixture {
    cut: SnapshotCut,
    notes: Vec<NoteId>,
    neighbors: Vec<u32>,
}
struct PinnedGraph(Arc<GraphFixture>);
impl StructuralSnapshot for PinnedGraph {
    fn cut(&self) -> &SnapshotCut {
        &self.0.cut
    }
    fn lookup(&self, note: &NoteId) -> notarium_core::DomainResult<Option<DenseNodeId>> {
        Ok(self
            .0
            .notes
            .iter()
            .position(|n| n == note)
            .map(|i| DenseNodeId::new(self.0.cut.generation, i as u32)))
    }
    fn note_id(&self, node: DenseNodeId) -> notarium_core::DomainResult<NoteId> {
        self.0
            .notes
            .get(node.index(self.0.cut.generation)? as usize)
            .cloned()
            .ok_or(DomainError::ResourceNotFound)
    }
    fn doc_class(&self, node: DenseNodeId) -> notarium_core::DomainResult<DocClass> {
        self.note_id(node)?;
        Ok(DocClass::UserDoc)
    }
    fn folder_descendants<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, Vec<FolderId>> {
        Box::pin(async move { Ok(vec![folder.clone()]) })
    }
    fn enclosing_project<'a>(&'a self, _: &'a FolderId) -> PortFuture<'a, Option<FolderId>> {
        Box::pin(async move { Ok(None) })
    }
    fn validate_filter<'a>(&'a self, filter: &'a FieldFilterAstV1) -> PortFuture<'a, ()> {
        Box::pin(async move {
            filter.validate_declared(&std::collections::BTreeMap::new())?;
            Ok(())
        })
    }
    fn filter_notes<'a>(
        &'a self,
        filter: &'a FieldFilterAstV1,
    ) -> PortFuture<'a, Option<DenseNodeIter<'a>>> {
        Box::pin(async move {
            match &filter.predicate {
                Predicate::All(predicates) if predicates.is_empty() => Ok(None),
                _ => Ok(Some(DenseNodeIter::from_slice(self.0.cut.generation, &[]))),
            }
        })
    }
    fn folder_subtree<'a>(&'a self, _: &'a FolderId) -> PortFuture<'a, DenseNodeIter<'a>> {
        Box::pin(async move {
            Ok(DenseNodeIter::from_iter(
                self.0.cut.generation,
                self.0.neighbors.iter().copied(),
            ))
        })
    }
    fn outgoing(&self, node: DenseNodeId) -> notarium_core::DomainResult<DenseNodeIter<'_>> {
        self.note_id(node)?;
        Ok(DenseNodeIter::from_slice(
            self.0.cut.generation,
            &self.0.neighbors,
        ))
    }
    fn incoming(&self, node: DenseNodeId) -> notarium_core::DomainResult<DenseNodeIter<'_>> {
        self.outgoing(node)
    }
}
struct StructuralFixture {
    current: std::sync::Mutex<Arc<GraphFixture>>,
    visible: std::sync::atomic::AtomicBool,
}
impl StructuralReadPort for StructuralFixture {
    fn acquire_snapshot(
        &self,
        ctx: SpaceContext,
        _: CausalBasis,
    ) -> PortFuture<'_, Box<dyn StructuralSnapshot>> {
        Box::pin(async move {
            let current = self.current.lock().unwrap().clone();
            ctx.check_current(&current.cut.scope)?;
            Ok(Box::new(PinnedGraph(current)) as Box<dyn StructuralSnapshot>)
        })
    }
    fn filter_live_visible<'a>(
        &'a self,
        ctx: &'a SpaceContext,
        notes: &'a [NoteId],
        _: notarium_core::ports::NotePlacementFilter<'a>,
    ) -> PortFuture<'a, Vec<bool>> {
        Box::pin(async move {
            ctx.check_current(&self.current.lock().unwrap().cut.scope)?;
            Ok(vec![
                self.visible.load(std::sync::atomic::Ordering::SeqCst);
                notes.len()
            ])
        })
    }
    fn hydrate(
        &self,
        ctx: SpaceContext,
        cut: SnapshotCut,
        notes: Vec<NoteId>,
    ) -> PortFuture<'_, Vec<Option<NoteCard>>> {
        Box::pin(async move {
            ctx.check_current(&cut.scope)?;
            // This adapter owns only compact indices and metadata, no carrier
            // store. Hydration must not manufacture empty canonical content.
            let current = self.current.lock().unwrap().clone();
            let mut cards = Vec::new();
            for note in notes {
                let visible = self
                    .filter_live_visible(
                        &ctx,
                        std::slice::from_ref(&note),
                        NotePlacementFilter::default(),
                    )
                    .await?
                    .into_iter()
                    .next()
                    .unwrap_or(false);
                if !visible || !current.notes.contains(&note) {
                    cards.push(None);
                    continue;
                }
                let metadata = ClassifiedMetadata::from_canonical(
                    NoteRef {
                        space_id: cut.scope.space_id.clone(),
                        note_id: note,
                    },
                    RevisionId::from_bytes([1; 16]),
                    ResourceFacts {
                        space: Space {
                            id: cut.scope.space_id.clone(),
                            lifecycle: SpaceLifecycle::Active,
                            kind: SpaceKind::Personal,
                        },
                        class: DocClass::UserDoc,
                        project: None,
                        ancestor_folders: vec![],
                        space_ability: false,
                        folder_write_locked: false,
                        note: None,
                    },
                    Lifecycle::Active,
                    ContentDigest::from_bytes([1; 32]),
                )?;
                cards.push(Some(NoteCard {
                    document: ClassEgressFence::search_metadata(metadata, ctx.auth())?,
                    title: "Title".into(),
                    path: "Folder/title".into(),
                    preview: "preview".into(),
                }));
            }
            Ok(cards)
        })
    }
}
fn graph(generation: u64) -> Arc<GraphFixture> {
    let generation = ProjectionGeneration::new(generation).unwrap();
    Arc::new(GraphFixture {
        cut: SnapshotCut {
            scope: scope(1),
            generation,
            canonical_seq: SpaceSeq::new(10).unwrap(),
            projected_seq: SpaceSeq::new(10).unwrap(),
        },
        notes: vec![NoteId::from_bytes([1; 16])],
        neighbors: vec![0],
    })
}
#[test]
fn pinned_graph_survives_a_swap_but_visibility_uses_the_current_fence() {
    let port = StructuralFixture {
        current: std::sync::Mutex::new(graph(1)),
        visible: true.into(),
    };
    let old =
        ready(port.acquire_snapshot(context(), CausalBasis::Exact(ReceiptSet::default()))).unwrap();
    let id = NoteId::from_bytes([1; 16]);
    let interface: &dyn StructuralReadPort = &port;
    let page = ready(interface.hydrate(
        context(),
        old.cut().clone(),
        vec![NoteId::from_bytes([9; 16]), id.clone()],
    ))
    .unwrap();
    assert!(page[0].is_none());
    assert_eq!(
        page[1]
            .as_ref()
            .unwrap()
            .document
            .provenance()
            .reference()
            .note_id,
        id
    );
    assert_eq!(page[1].as_ref().unwrap().preview, "preview");
    let node = old.lookup(&id).unwrap().unwrap();
    let mut neighbors = old.outgoing(node).unwrap();
    *port.current.lock().unwrap() = graph(2);
    port.visible
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let new =
        ready(port.acquire_snapshot(context(), CausalBasis::Exact(ReceiptSet::default()))).unwrap();
    assert_eq!(old.note_id(neighbors.next().unwrap()).unwrap(), id);
    assert!(new.note_id(node).is_err());
    assert_eq!(
        ready(port.filter_live_visible(
            &context(),
            std::slice::from_ref(&id),
            NotePlacementFilter::default(),
        ))
        .unwrap(),
        vec![false]
    );
    assert_eq!(
        ready(port.hydrate(context(), old.cut().clone(), vec![id.clone(), id]))
            .unwrap()
            .len(),
        2
    );
}

struct SubscriptionFixture {
    processed: ChangeCursor,
    delivered: SpaceSeq,
    notices: std::collections::VecDeque<ChangeNotice>,
}
impl ChangeSubscription for SubscriptionFixture {
    fn processed(&self) -> &ChangeCursor {
        &self.processed
    }
    fn next(&mut self) -> PortFuture<'_, Option<ChangeNotice>> {
        Box::pin(async {
            let next = self.notices.pop_front();
            if let Some(ChangeNotice::Advanced(c) | ChangeNotice::SeedRequired { cutoff: c }) =
                &next
            {
                self.delivered = c.after;
            }
            Ok(next)
        })
    }
    fn acknowledge(&mut self, processed: ChangeCursor) -> PortFuture<'_, ()> {
        Box::pin(async move {
            self.processed.scope.check(&processed.scope)?;
            if processed.after < self.processed.after || processed.after > self.delivered {
                return Err(DomainError::ResourceNotFound.into());
            }
            self.processed = processed;
            Ok(())
        })
    }
}
fn cursor(n: u64) -> ChangeCursor {
    ChangeCursor {
        scope: scope(1),
        after: SpaceSeq::new(n).unwrap(),
    }
}
struct BroadcastFixture;
impl ChangeBroadcast for BroadcastFixture {
    fn subscribe(
        &self,
        ctx: MaintenanceContext,
        after: ChangeCursor,
    ) -> PortFuture<'_, Box<dyn ChangeSubscription>> {
        Box::pin(async move {
            ctx.authority.require(ServicePurpose::Projection)?;
            scope(1).check(&after.scope)?;
            Ok(Box::new(SubscriptionFixture {
                processed: after.clone(),
                delivered: after.after,
                notices: [
                    ChangeNotice::SeedRequired { cutoff: cursor(10) },
                    ChangeNotice::Advanced(cursor(11)),
                ]
                .into(),
            }) as Box<dyn ChangeSubscription>)
        })
    }
    fn catch_up(
        &self,
        ctx: MaintenanceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult> {
        Box::pin(async move {
            ctx.authority.require(ServicePurpose::Projection)?;
            match request {
                ChangeRead::Seed {
                    scope: expected, ..
                } => {
                    scope(1).check(&expected)?;
                    Ok(ChangeReadResult::Seed(ChangeSeed {
                        notes: vec![],
                        threads: vec![],
                        cutoff: cursor(10),
                        next: None,
                    }))
                }
                ChangeRead::ContinueSeed { .. } => {
                    unreachable!("empty fixture seed has no continuation")
                }
                ChangeRead::Log { after, through, .. } => {
                    scope(1).check(&after.scope)?;
                    Ok(ChangeReadResult::Log(ChangePage {
                        changes: vec![],
                        next: ChangeCursor {
                            after: through,
                            ..after
                        },
                        safe_ack_end: through,
                        cutoff: through,
                        complete: true,
                    }))
                }
            }
        })
    }
}
fn maintenance(purpose: ServicePurpose) -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(purpose),
        budget: budget(),
    }
}
#[test]
fn subscribers_own_independent_acknowledgements_and_seed_cutoffs() {
    let broadcast = BroadcastFixture;
    let mut search =
        ready(broadcast.subscribe(maintenance(ServicePurpose::Projection), cursor(0))).unwrap();
    let mut projection =
        ready(broadcast.subscribe(maintenance(ServicePurpose::Projection), cursor(0))).unwrap();
    assert!(ready(search.acknowledge(cursor(10))).is_err());
    assert!(matches!(
        ready(search.next()).unwrap(),
        Some(ChangeNotice::SeedRequired { .. })
    ));
    let ChangeReadResult::Seed(seed) = ready(broadcast.catch_up(
        maintenance(ServicePurpose::Projection),
        ChangeRead::Seed {
            scope: scope(1),
            cutoff: None,
            limit: PageLimit::new(100).unwrap(),
        },
    ))
    .unwrap() else {
        panic!()
    };
    ready(search.acknowledge(seed.cutoff)).unwrap();
    assert_eq!(projection.processed().after, SpaceSeq::ZERO);
    assert!(matches!(
        ready(search.next()).unwrap(),
        Some(ChangeNotice::Advanced(_))
    ));
    ready(search.acknowledge(cursor(11))).unwrap();
    assert_eq!(search.processed().after, SpaceSeq::new(11).unwrap());
    ready(projection.next()).unwrap();
    ready(projection.acknowledge(cursor(10))).unwrap();
    assert!(
        ready(search.acknowledge(ChangeCursor {
            scope: scope(2),
            after: SpaceSeq::new(11).unwrap()
        }))
        .is_err()
    );
    assert_eq!(projection.processed().after, SpaceSeq::new(10).unwrap());
}

#[derive(Default, Debug)]
struct BackupState {
    holds: usize,
    pauses: usize,
    snapshots: usize,
}
type BackupStateRef = Arc<std::sync::Mutex<BackupState>>;
enum GuardKind {
    Hold,
    Pause,
    Snapshot,
}
struct PhaseGuard {
    state: BackupStateRef,
    kind: GuardKind,
}
impl PhaseGuard {
    fn new(state: &BackupStateRef, kind: GuardKind) -> Self {
        let mut value = state.lock().unwrap();
        match kind {
            GuardKind::Hold => value.holds += 1,
            GuardKind::Pause => value.pauses += 1,
            GuardKind::Snapshot => value.snapshots += 1,
        }
        Self {
            state: state.clone(),
            kind,
        }
    }
}
impl Drop for PhaseGuard {
    fn drop(&mut self) {
        let mut value = self.state.lock().unwrap();
        match self.kind {
            GuardKind::Hold => value.holds -= 1,
            GuardKind::Pause => value.pauses -= 1,
            GuardKind::Snapshot => value.snapshots -= 1,
        }
    }
}
fn witness() -> BackupWitness {
    BackupWitness {
        installation: InstallationId::from_bytes([1; 16]),
        schema_version: 1,
        histories: vec![cursor(10)],
        canaries: vec![],
    }
}
struct HoldFixture {
    _guard: PhaseGuard,
    witness: BackupWitness,
}
impl BackupHold for HoldFixture {
    fn witness(&self) -> &BackupWitness {
        &self.witness
    }
    fn release(self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            drop(self);
            Ok(())
        })
    }
}
struct PauseFixture {
    guard: PhaseGuard,
    fail: bool,
}
impl PausedBackup for PauseFixture {
    fn open_cut(&mut self) -> PortFuture<'_, Box<dyn BackupSnapshot>> {
        Box::pin(async {
            if self.fail {
                return Err(DomainError::ResourceNotFound.into());
            }
            Ok(Box::new(SnapshotFixture {
                guard: PhaseGuard::new(&self.guard.state, GuardKind::Snapshot),
                witness: witness(),
            }) as Box<dyn BackupSnapshot>)
        })
    }
    fn resume(self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            drop(self);
            Ok(())
        })
    }
}
struct SnapshotFixture {
    guard: PhaseGuard,
    witness: BackupWitness,
}
struct NoopSpoolOwner;
impl TemporaryBackupOwner for NoopSpoolOwner {
    fn close(self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl BackupSnapshot for SnapshotFixture {
    fn witness(&self) -> &BackupWitness {
        &self.witness
    }
    fn spool(
        &mut self,
        budget: BackupBudget,
        cancellation: Cancellation,
    ) -> PortFuture<'_, TemporaryBackupSpool> {
        Box::pin(async move {
            assert_eq!(self.guard.state.lock().unwrap().pauses, 0);
            budget.check(BackupProgress {
                elapsed: Duration::from_millis(10),
                retention: BackupRetentionProgress::SqliteWal { pinned_bytes: 20 },
                spool_bytes: 30,
            })?;
            if cancellation.is_cancelled() {
                return Err(DomainError::ResourceNotFound.into());
            }
            let receipt = BackupSpool {
                artifact: ArtifactId::from_bytes([1; 16]),
                kind: BackupArtifactKind::SqliteSnapshotV1,
                bytes: 30,
                digest: ContentDigest::from_bytes([1; 32]),
                witness: self.witness.clone(),
            };
            Ok(TemporaryBackupSpool::new(
                receipt,
                std::path::PathBuf::from("fixture.spool"),
                NoopSpoolOwner,
            ))
        })
    }
    fn close(self: Box<Self>) -> PortFuture<'static, ()> {
        Box::pin(async move {
            drop(self);
            Ok(())
        })
    }
}
struct PreparedFixture {
    state: BackupStateRef,
    fail: bool,
}
impl PreparedBackup for PreparedFixture {
    fn abort(self: Box<Self>) -> PortFuture<'static, ()> {
        drop(self);
        Box::pin(async { Ok(()) })
    }

    fn acquire_hold(&mut self) -> PortFuture<'_, Box<dyn BackupHold>> {
        Box::pin(async {
            Ok(Box::new(HoldFixture {
                _guard: PhaseGuard::new(&self.state, GuardKind::Hold),
                witness: witness(),
            }) as Box<dyn BackupHold>)
        })
    }
    fn pause_writes(&mut self) -> PortFuture<'_, Box<dyn PausedBackup>> {
        Box::pin(async {
            Ok(Box::new(PauseFixture {
                guard: PhaseGuard::new(&self.state, GuardKind::Pause),
                fail: self.fail,
            }) as Box<dyn PausedBackup>)
        })
    }
}
fn backup_budget() -> BackupBudget {
    BackupBudget {
        deadline: Duration::from_secs(1),
        retention: BackupRetentionBudget::SqliteWal {
            max_pinned_bytes: 100,
        },
        max_spool_bytes: 100,
    }
}
fn paired_copy(
    state: &BackupStateRef,
    second_fails: bool,
    budget: BackupBudget,
    cancel: Cancellation,
) -> Result<(), notarium_core::error::PortError> {
    let mut holds = Vec::new();
    let mut pauses = Vec::new();
    let mut snapshots = Vec::new();
    for fail in [false, second_fails] {
        let mut prepared: Box<dyn PreparedBackup> = Box::new(PreparedFixture {
            state: state.clone(),
            fail,
        });
        holds.push(ready(prepared.acquire_hold())?);
        pauses.push(ready(prepared.pause_writes())?);
    }
    for pause in &mut pauses {
        snapshots.push(ready(pause.open_cut())?);
    }
    while let Some(pause) = pauses.pop() {
        ready(pause.resume())?;
    }
    {
        let value = state.lock().unwrap();
        assert_eq!((value.holds, value.pauses, value.snapshots), (2, 0, 2));
    }
    for snapshot in &mut snapshots {
        ready(snapshot.spool(budget, cancel.clone()))?;
    }
    while let Some(snapshot) = snapshots.pop() {
        ready(snapshot.close())?;
    }
    {
        let value = state.lock().unwrap();
        assert_eq!((value.holds, value.pauses, value.snapshots), (2, 0, 0));
    }
    // Stable spools exist; the independent CAS hold survives through blob copy.
    while let Some(hold) = holds.pop() {
        ready(hold.release())?;
    }
    Ok(())
}
#[test]
fn backup_guards_release_every_phase_on_second_participant_failure_budget_or_cancel() {
    let state = Arc::new(std::sync::Mutex::new(BackupState::default()));
    assert!(paired_copy(&state, false, backup_budget(), Cancellation::default()).is_ok());
    assert!(paired_copy(&state, true, backup_budget(), Cancellation::default()).is_err());
    for budget in [
        BackupBudget {
            deadline: Duration::ZERO,
            ..backup_budget()
        },
        BackupBudget {
            retention: BackupRetentionBudget::SqliteWal {
                max_pinned_bytes: 0,
            },
            ..backup_budget()
        },
        BackupBudget {
            max_spool_bytes: 0,
            ..backup_budget()
        },
    ] {
        assert!(paired_copy(&state, false, budget, Cancellation::default()).is_err());
    }
    let cancel = Cancellation::default();
    cancel.cancel();
    assert!(paired_copy(&state, false, backup_budget(), cancel).is_err());
    let value = state.lock().unwrap();
    assert_eq!((value.holds, value.pauses, value.snapshots), (0, 0, 0));
}

#[test]
fn canonical_seams_enforce_command_ranges_chat_staging_and_nanosecond_timestamps() {
    use notarium_core::{error::ValidationReason, value::Timestamp};

    let _ = <dyn NoteWritePort>::mint_and_purge;

    let range =
        CommandSeqRange::new(SpaceSeq::new(101).unwrap(), SpaceSeq::new(102).unwrap()).unwrap();
    assert!(range.contains(SpaceSeq::new(101).unwrap()));
    assert!(range.contains(SpaceSeq::new(102).unwrap()));
    assert!(range.splits_cutoff(SpaceSeq::new(101).unwrap()));
    assert!(!range.splits_cutoff(SpaceSeq::new(100).unwrap()));
    assert!(!range.splits_cutoff(SpaceSeq::new(102).unwrap()));
    assert!(CommandSeqRange::new(SpaceSeq::ZERO, SpaceSeq::new(1).unwrap()).is_err());
    assert!(CommandSeqRange::new(SpaceSeq::new(5).unwrap(), SpaceSeq::new(4).unwrap()).is_err());

    assert!(DomainError::validation(ValidationReason::PurgeResync).requires_resync());
    assert!(!DomainError::validation(ValidationReason::InvalidCutoff).requires_resync());
    assert!(!DomainError::validation(ValidationReason::NotReady).requires_resync());

    assert_eq!(ChatInputBody::INLINE_MAX_BYTES, 32 * 1024);
    assert_eq!(ChatInputBody::MAX_ENTRY_BYTES, 256 * 1024);

    let ts = Timestamp::parse("2026-11-15T12:34:56.123456789Z").unwrap();
    let roundtrip = Timestamp::from_unix_parts(ts.unix_seconds(), ts.nanosecond()).unwrap();
    assert_eq!(ts, roundtrip);
    assert!(Timestamp::from_unix_parts(ts.unix_seconds(), 1_000_000_000).is_err());
}

#[test]
fn resolve_approved_abilities_enforces_all_fail_closed_guards() {
    use notarium_core::{
        auth::{
            AuthenticatedCredential, ChatAudience, EngineAuthContext, SpaceGrant, SpaceRole,
            VerifiedHuman,
        },
        classes::DocClass,
        error::ValidationReason,
        ids::{
            AgentRunId, ChatThreadId, GrantId, LeaseEpoch, NoteId, PrincipalId, RevisionId,
            ScheduleId, SpaceId,
        },
        model::NoteRef,
        ports::{
            AbilityIdentity, AbilityRef, AbilityScope, ApprovedAbilitiesPin,
            MAX_APPROVED_EGRESS_ABILITIES, ProviderEgressRequest,
        },
    };
    use std::collections::{BTreeMap, BTreeSet};

    let primary = scope(1);
    let inst_id = SpaceId::from_bytes([9; 16]);
    let foreign_id = SpaceId::from_bytes([8; 16]);
    let owner = PrincipalId::from_bytes([0x01; 16]);
    let other_owner = PrincipalId::from_bytes([0x02; 16]);
    let run = AgentRunId::from_bytes([0x11; 16]);
    let other_run = AgentRunId::from_bytes([0x12; 16]);
    let schedule = ScheduleId::from_bytes([0x21; 16]);
    let grant = GrantId::from_bytes([0x31; 16]);
    let other_grant = GrantId::from_bytes([0x32; 16]);
    let log_a = ChatThreadId::from_bytes([0x41; 16]);
    let log_b = ChatThreadId::from_bytes([0x42; 16]);
    let sched_cred = AuthenticatedCredential::ScheduledRun {
        schedule: schedule.clone(),
        run: run.clone(),
        lease: LeaseEpoch::new(1).unwrap(),
    };

    let mut full_spaces = BTreeMap::new();
    full_spaces.insert(
        primary.space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
            write_classes: BTreeSet::from([DocClass::UserDoc]),
            project_root: None,
        },
    );
    full_spaces.insert(
        inst_id.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: BTreeSet::from([DocClass::Skill]),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
    );
    full_spaces.insert(
        foreign_id.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: BTreeSet::from([DocClass::Skill]),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
    );
    let make_keeper = |principal: PrincipalId,
                       grant_id: GrantId,
                       cred: AuthenticatedCredential,
                       run_id: AgentRunId,
                       write_space: SpaceId,
                       inst: Option<SpaceId>,
                       keeper_log: Option<ChatThreadId>| {
        let base = EngineAuthContext::for_human(
            VerifiedHuman::attest(principal, grant_id, full_spaces.clone(), false)
                .with_credential(cred)
                .with_instance_space(inst),
        )
        .for_keeper(run_id, write_space, None, BTreeSet::new())
        .unwrap();
        if let Some(log) = keeper_log {
            base.with_verified_keeper_log(log).unwrap()
        } else {
            base
        }
    };

    let keeper = make_keeper(
        owner.clone(),
        grant.clone(),
        sched_cred.clone(),
        run.clone(),
        primary.space_id.clone(),
        Some(inst_id.clone()),
        Some(log_a.clone()),
    );
    let inst_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: inst_id.clone(),
                note_id: NoteId::from_bytes([0xA1; 16]),
            },
        },
        scope: AbilityScope::Instance,
        revision: RevisionId::from_bytes([0xB1; 16]),
    };
    let foreign_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: foreign_id.clone(),
                note_id: NoteId::from_bytes([0xA2; 16]),
            },
        },
        scope: AbilityScope::Space(foreign_id.clone()),
        revision: RevisionId::from_bytes([0xB2; 16]),
    };
    let make_req = |pin: ApprovedAbilitiesPin| ProviderEgressRequest {
        origins: Vec::new(),
        primary: primary.clone(),
        project: None,
        extra_spaces: BTreeSet::new(),
        project_folders: BTreeSet::new(),
        approved_abilities: Some(pin),
    };

    // 1. Positive control: valid ScheduledRun Keeper + Instance ability note succeeds.
    let ok_req = make_req(ApprovedAbilitiesPin {
        abilities: vec![inst_ref.clone()],
        auth: Some(keeper.clone()),
        shadow_check_mutes: None,
    });
    let ok = ok_req
        .resolve_approved_abilities(&keeper)
        .expect("valid ScheduledRun Keeper must resolve approved abilities")
        .expect("non-empty abilities must return Some");
    assert_eq!(ok.abilities.len(), 1);

    // 2. Limit overflow (> MAX_APPROVED_EGRESS_ABILITIES) -> InvalidLimit.
    let overflow: Vec<AbilityRef> = (0..=MAX_APPROVED_EGRESS_ABILITIES)
        .map(|i| AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: primary.space_id.clone(),
                    note_id: NoteId::from_bytes([i as u8; 16]),
                },
            },
            scope: AbilityScope::Space(primary.space_id.clone()),
            revision: RevisionId::from_bytes([i as u8; 16]),
        })
        .collect();
    assert!(matches!(
        make_req(ApprovedAbilitiesPin {
            abilities: overflow,
            auth: None,
            shadow_check_mutes: None,
        })
        .resolve_approved_abilities(&keeper),
        Err(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::InvalidLimit
    ));

    // 3. Non-Keeper (DirectHuman / AgentRun) and non-ScheduledRun Keeper -> AccessDenied.
    let human_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        grant.clone(),
        full_spaces.clone(),
        false,
    ));
    let agent_auth = human_auth
        .for_agent_run(
            run.clone(),
            primary.space_id.clone(),
            ChatAudience::Personal,
            full_spaces.clone(),
        )
        .unwrap();
    let non_sched_keeper = make_keeper(
        owner.clone(),
        grant.clone(),
        AuthenticatedCredential::TrustedNone,
        run.clone(),
        primary.space_id.clone(),
        Some(inst_id.clone()),
        None,
    );
    let wrong_primary_keeper = make_keeper(
        owner.clone(),
        grant.clone(),
        sched_cred.clone(),
        run.clone(),
        foreign_id.clone(),
        Some(inst_id.clone()),
        Some(log_a.clone()),
    );
    for bad_caller in [
        human_auth,
        agent_auth,
        non_sched_keeper,
        wrong_primary_keeper,
    ] {
        assert!(matches!(
            make_req(ApprovedAbilitiesPin {
                abilities: vec![inst_ref.clone()],
                auth: None,
                shadow_check_mutes: None,
            })
            .resolve_approved_abilities(&bad_caller),
            Err(DomainError::AccessDenied)
        ));
    }

    // 4. Mismatched `pin.auth` on EVERY identity field fails closed EVEN WHEN `abilities` is empty!
    let other_run_cred = AuthenticatedCredential::ScheduledRun {
        schedule: schedule.clone(),
        run: other_run.clone(),
        lease: LeaseEpoch::new(1).unwrap(),
    };
    let other_lease_cred = AuthenticatedCredential::ScheduledRun {
        schedule,
        run: run.clone(),
        lease: LeaseEpoch::new(2).unwrap(),
    };
    let mismatched_overrides = [
        make_keeper(
            other_owner,
            grant.clone(),
            sched_cred.clone(),
            run.clone(),
            primary.space_id.clone(),
            Some(inst_id.clone()),
            Some(log_a.clone()),
        ),
        make_keeper(
            owner.clone(),
            other_grant,
            sched_cred.clone(),
            run.clone(),
            primary.space_id.clone(),
            Some(inst_id.clone()),
            Some(log_a.clone()),
        ),
        make_keeper(
            owner.clone(),
            grant.clone(),
            AuthenticatedCredential::TrustedNone,
            run.clone(),
            primary.space_id.clone(),
            Some(inst_id.clone()),
            None,
        ),
        make_keeper(
            owner.clone(),
            grant.clone(),
            other_lease_cred,
            run.clone(),
            primary.space_id.clone(),
            Some(inst_id.clone()),
            Some(log_a.clone()),
        ),
        make_keeper(
            owner.clone(),
            grant.clone(),
            other_run_cred,
            other_run,
            primary.space_id.clone(),
            Some(inst_id.clone()),
            Some(log_a.clone()),
        ),
        make_keeper(
            owner.clone(),
            grant.clone(),
            sched_cred.clone(),
            run.clone(),
            primary.space_id.clone(),
            Some(inst_id.clone()),
            Some(log_b),
        ),
        make_keeper(
            owner.clone(),
            grant.clone(),
            sched_cred.clone(),
            run.clone(),
            foreign_id.clone(),
            Some(inst_id.clone()),
            Some(log_a.clone()),
        ),
    ];
    for bad_override in mismatched_overrides {
        assert!(matches!(
            make_req(ApprovedAbilitiesPin {
                abilities: Vec::new(),
                auth: Some(bad_override),
                shadow_check_mutes: None,
            })
            .resolve_approved_abilities(&keeper),
            Err(DomainError::AccessDenied)
        ));
    }

    // 5. Foreign ability note -> ResourceNotFound; override `instance_space` spoofing or
    //    stripping -> AccessDenied (even with empty abilities or shadow_check_mutes).
    assert!(matches!(
        make_req(ApprovedAbilitiesPin {
            abilities: vec![foreign_ref.clone()],
            auth: None,
            shadow_check_mutes: None,
        })
        .resolve_approved_abilities(&keeper),
        Err(DomainError::ResourceNotFound)
    ));
    let spoofed_inst_override = make_keeper(
        owner.clone(),
        grant.clone(),
        sched_cred.clone(),
        run.clone(),
        primary.space_id.clone(),
        Some(foreign_id),
        Some(log_a.clone()),
    );
    let stripped_inst_override = make_keeper(
        owner,
        grant,
        sched_cred,
        run,
        primary.space_id.clone(),
        None,
        Some(log_a),
    );
    for bad_inst in [spoofed_inst_override, stripped_inst_override] {
        for (abilities, shadow) in [
            (vec![foreign_ref.clone()], None),
            (Vec::new(), Some(BTreeSet::new())),
        ] {
            assert!(matches!(
                make_req(ApprovedAbilitiesPin {
                    abilities,
                    auth: Some(bad_inst.clone()),
                    shadow_check_mutes: shadow,
                })
                .resolve_approved_abilities(&keeper),
                Err(DomainError::AccessDenied)
            ));
        }
    }
}

#[test]
fn branch_egress_scope_preserves_exact_skills_for_keepers() {
    use notarium_core::{
        classes::DocClass,
        ids::{FolderId, HistoryIncarnation, NoteId, SpaceId, SpaceSeq},
        model::NoteRef,
        ports::{BranchEgressScope, NoteEgressWitness},
    };
    use std::collections::BTreeMap;

    let space_id = SpaceId::from_bytes([0x51; 16]);
    let mut scope = BranchEgressScope::default();
    // 33 approved Skill notes in one bucket (densest bucket!) + 270 UserDoc notes
    // across 9 projects (30 each).
    for i in 0..33u8 {
        scope.notes.insert(NoteEgressWitness {
            reference: NoteRef {
                space_id: space_id.clone(),
                note_id: NoteId::from_bytes([0x10, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            },
            class: DocClass::Skill,
            project: None,
        });
    }
    for proj in 0..9u8 {
        let project = FolderId::from_bytes([0x20, proj, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        for i in 0..30u8 {
            scope.notes.insert(NoteEgressWitness {
                reference: NoteRef {
                    space_id: space_id.clone(),
                    note_id: NoteId::from_bytes([
                        0x30, proj, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                class: DocClass::UserDoc,
                project: Some(project.clone()),
            });
        }
    }
    let (plan_notes, _) = scope.plan_bucket_collapse(true);
    assert!(
        !plan_notes.iter().any(|n| n.class == DocClass::Skill),
        "Keeper bucket collapse must never plan collapsing DocClass::Skill witnesses"
    );
    let watermarks = BTreeMap::from([(
        space_id,
        (
            HistoryIncarnation::from_bytes([0x52; 16]),
            SpaceSeq::new(10).unwrap(),
        ),
    )]);
    let services = plan_notes
        .iter()
        .map(|note| (note.bucket_key(), false))
        .collect();
    scope
        .collapse_oversized_buckets_with_watermarks(&watermarks, &services, true)
        .unwrap();
    assert!(
        !scope
            .note_buckets
            .iter()
            .any(|b| b.class == DocClass::Skill),
        "Keeper collapse must never create a DocClass::Skill bucket witness"
    );
    assert_eq!(
        scope
            .notes
            .iter()
            .filter(|n| n.class == DocClass::Skill)
            .count(),
        33,
        "all 33 exact Skill note witnesses must be preserved"
    );
    assert!(
        scope.notes.len() <= BranchEgressScope::MAX_EXACT_NOTES,
        "non-Skill buckets must still collapse to respect MAX_EXACT_NOTES"
    );
}

#[test]
fn branch_taint_bitmask_preserves_secret_bits_and_finish_boundary_commits_cursor_stale() {
    use notarium_core::{
        auth::{
            EngineAuthContext, PendingTaint, Space, SpaceGrant, SpaceKind, SpaceLifecycle,
            SpaceRole, TAINT_EXTERNAL_SPACE, TAINT_SECRET_CONTENT, VerifiedHuman,
        },
        classes::DocClass,
        error::{PortError, ValidationReason},
        ids::{ChatThreadId, GrantId, PrincipalId},
        ports::{ChatThreadKind, SpaceContext},
    };
    use std::collections::{BTreeMap, BTreeSet};

    let space_id = scope(1).space_id;
    let owner = PrincipalId::from_bytes([0x01; 16]);
    let grant = GrantId::from_bytes([0x61; 16]);
    let spaces = BTreeMap::from([(
        space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: BTreeSet::from([DocClass::UserDoc]),
            write_classes: BTreeSet::from([DocClass::UserDoc]),
            project_root: None,
        },
    )]);
    let auth = EngineAuthContext::for_human(
        VerifiedHuman::attest(owner.clone(), grant.clone(), spaces.clone(), false)
            .with_credential(AuthenticatedCredential::TrustedNone),
    );
    auth.taint().mark_bits(TAINT_SECRET_CONTENT);
    assert_eq!(auth.taint().bits(), TAINT_SECRET_CONTENT);

    // Staged & preflight clones must preserve TAINT_SECRET_CONTENT without fabricating bit 0.
    let staged = auth.with_staged_taint();
    assert_eq!(staged.taint().bits(), TAINT_SECRET_CONTENT);
    assert!(!staged.taint().has_external_read());
    let preflight = auth.with_preflight_taint();
    assert_eq!(preflight.taint().bits(), TAINT_SECRET_CONTENT);
    assert!(!preflight.taint().has_external_read());

    // SpaceContext::commit_staged_taint must merge exact bits without fabricating bit 0.
    let fresh_auth = EngineAuthContext::for_human(
        VerifiedHuman::attest(owner.clone(), grant.clone(), spaces.clone(), false)
            .with_credential(AuthenticatedCredential::TrustedNone),
    );
    let base_ctx = SpaceContext::new(fresh_auth.clone(), scope(1), budget()).unwrap();
    let staged_ctx = base_ctx.with_staged_taint();
    staged_ctx.auth().taint().mark_bits(TAINT_SECRET_CONTENT);
    base_ctx.commit_staged_taint(&staged_ctx);
    assert_eq!(fresh_auth.taint().bits(), TAINT_SECRET_CONTENT);

    // intersect_current and check_external_not_narrowed must detect distinct bits.
    let ext_only = EngineAuthContext::for_human(
        VerifiedHuman::attest(owner.clone(), grant.clone(), spaces.clone(), false)
            .with_credential(AuthenticatedCredential::TrustedNone),
    );
    ext_only.taint().mark_external_read();
    let intersected = ext_only.intersect_current(&auth).unwrap();
    assert_eq!(
        intersected.taint().bits(),
        TAINT_EXTERNAL_SPACE | TAINT_SECRET_CONTENT
    );
    assert!(matches!(
        ext_only.check_external_not_narrowed(&intersected, false, false),
        Err(DomainError::CrossSpaceTainted)
    ));

    // check_chat_thread_read_mask must preserve TAINT_SECRET_CONTENT without fabricating bit 0.
    let space_obj = Space {
        id: space_id,
        lifecycle: SpaceLifecycle::Active,
        kind: SpaceKind::Personal,
    };
    let pending = fresh_auth
        .check_chat_thread_read_mask(
            &space_obj,
            &ChatThreadId::from_bytes([0x62; 16]),
            ChatThreadKind::Personal,
            &owner,
            None,
            TAINT_SECRET_CONTENT,
        )
        .unwrap();
    assert_eq!(pending.bits(), TAINT_SECRET_CONTENT);
    pending.discard();

    // PendingTaint::finish_boundary MUST commit on post-boundary CursorStale AND
    // CursorScopeMismatch (fail-closed).
    for reason in [
        ValidationReason::CursorStale,
        ValidationReason::CursorScopeMismatch,
    ] {
        let clean = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            grant.clone(),
            spaces.clone(),
            false,
        ));
        let err: Result<(), PortError> = Err(DomainError::validation(reason).into());
        let _ = PendingTaint::external().finish_boundary(&clean, err);
        assert!(
            clean.taint().has_external_read(),
            "post-boundary {reason:?} must commit boundary taint"
        );
    }

    // ClassEgressFence::{chat_transcript, chat} must preserve exact TAINT_SECRET_CONTENT
    // bits without fabricating TAINT_EXTERNAL_SPACE.
    let transcript_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        grant.clone(),
        spaces.clone(),
        false,
    ));
    let chat_content = CanonicalChatContent::from_canonical_mask(
        space_obj.clone(),
        ChatThreadId::from_bytes([0x63; 16]),
        ThreadEntrySeq::new(1).unwrap(),
        TAINT_SECRET_CONTENT,
        "secret reply".into(),
        ContentDigest::from_bytes([0x63; 32]),
        None,
    );
    assert_eq!(
        ClassEgressFence::chat_transcript(&chat_content, &transcript_auth).unwrap(),
        "secret reply"
    );
    assert_eq!(transcript_auth.taint().bits(), TAINT_SECRET_CONTENT);

    let fence_auth =
        EngineAuthContext::for_human(VerifiedHuman::attest(owner, grant, spaces, false));
    let policy = ProviderPolicy {
        provider: ProviderResourceId::from_bytes([0x64; 16]),
        allowed_classes: BTreeSet::from([DocClass::UserDoc]),
        audience: ProviderAudience::Personal { consented: true },
    };
    let _ = ClassEgressFence::chat(chat_content, &fence_auth, &policy).unwrap();
    assert_eq!(fence_auth.taint().bits(), TAINT_SECRET_CONTENT);
}
