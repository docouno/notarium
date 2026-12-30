use super::*;
use crate::{
    derived::{DerivedMutation, ProjectionWatermark, SpaceApply},
    index::{FastIndexBuilder, IndexIdentity, IndexNote, L0Delta, NotePartition, NoteSortHeader},
    mmap::MmapPool,
};
use notarium_core::{
    auth::{EngineAuthContext, Space, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
    epoch::DataRoot,
    value::Timestamp,
};

#[test]
fn bootstrap_tags_share_the_metadata_byte_budget() {
    let mut remaining = 5;
    let tags = own_visible_tags(vec!["ab", "界"], &mut remaining).unwrap();
    assert_eq!(tags, ["ab", "界"]);
    assert_eq!(remaining, 0);
    let mut remaining = 4;
    assert!(matches!(
        own_visible_tags(vec!["ab", "界"], &mut remaining),
        Err(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
}

fn reader(space: &Space, project: &FolderId, classes: BTreeSet<DocClass>) -> EngineAuthContext {
    EngineAuthContext::for_human(VerifiedHuman::attest(
        PrincipalId::from_bytes([1; 16]),
        GrantId::from_bytes([2; 16]),
        BTreeMap::from([(
            space.id.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: classes,
                write_classes: BTreeSet::new(),
                project_root: Some(project.clone()),
            },
        )]),
        false,
    ))
}

#[tokio::test]
async fn project_dictionary_caps_memory_and_other_tags_independently_in_dense_order() {
    for bucketed in [false, true] {
        exercise(bucketed).await;
    }
}

async fn exercise(bucketed: bool) {
    let dir = std::env::temp_dir().join(format!(
        "notarium-vocabulary-{:016x}",
        getrandom::u64().unwrap()
    ));
    let layout = DataRoot::new(dir.clone());
    let generation = ProjectionGeneration::new(1).unwrap();
    let store = DerivedStore::open_sqlite(&layout, generation)
        .await
        .unwrap();
    let seq = SpaceSeq::new(1).unwrap();
    let scope = HistoryScope {
        space_id: SpaceId::from_bytes([3; 16]),
        incarnation: HistoryIncarnation::from_bytes([4; 16]),
    };
    let space = Space {
        id: scope.space_id.clone(),
        lifecycle: SpaceLifecycle::Active,
        kind: SpaceKind::Shared,
    };
    let root = FolderId::from_bytes([5; 16]);
    let nested = FolderId::from_bytes([6; 16]);
    let loose = FolderId::from_bytes([7; 16]);
    let mut builder = FastIndexBuilder::default();
    for (dense, folder) in [(0, &root), (1, &nested), (2, &loose)] {
        builder
            .add_folder(dense, folder, Lifecycle::Active)
            .unwrap();
    }
    let ts = Timestamp::from_unix_parts(1_700_000_000, 0).unwrap();
    let mut mutations = Vec::new();
    // The first slots must not consume either scan quota. The last visible
    // note in each class has the smallest key and the lowest note ID.
    const MEMORY_START: u32 = 4;
    const DOCUMENT_START: u32 = MEMORY_START + 1_001;
    const FILLER_START: u32 = DOCUMENT_START + 1_001;
    let end = FILLER_START + if bucketed { 66 } else { 0 };
    for dense in 0..end {
        let note_id = NoteId::from_bytes(u128::from(end - dense).to_be_bytes());
        let (doc_class, folder, partition, slug, tags) = match dense {
            0 => (
                DocClass::AgentMemory,
                1,
                NotePartition::NearestProject(1),
                "memory-000-hidden".into(),
                vec!["000-hidden".into()],
            ),
            1 => (
                DocClass::AgentMemory,
                0,
                NotePartition::SpaceService,
                "memory-000-private".into(),
                vec!["000-private".into()],
            ),
            2 => (
                DocClass::UserDoc,
                2,
                NotePartition::NearestProject(0),
                "index".into(),
                vec!["000-cover".into()],
            ),
            3 => (
                DocClass::EncryptedNote,
                2,
                NotePartition::NearestProject(0),
                "encrypted".into(),
                Vec::new(),
            ),
            MEMORY_START..DOCUMENT_START => {
                let i = DOCUMENT_START - dense - 1;
                let (parent, slug) = if i == 1 {
                    (0, "project-memory-cat-0001".into())
                } else {
                    (2, format!("memory-cat-{i:04}"))
                };
                (
                    DocClass::AgentMemory,
                    parent,
                    NotePartition::NearestProject(0),
                    slug,
                    vec![format!("tag-{i:04}-m")],
                )
            }
            DOCUMENT_START..FILLER_START => {
                let i = FILLER_START - dense - 1;
                (
                    DocClass::UserDoc,
                    2,
                    NotePartition::NearestProject(0),
                    format!("doc-{i}"),
                    vec![format!("tag-{i:04}-u")],
                )
            }
            _ => (
                DocClass::UserDoc,
                1,
                NotePartition::NearestProject(1),
                format!("filler-{dense}"),
                (0..1_000).map(|i| format!("fill-{dense}-{i}")).collect(),
            ),
        };
        builder
            .add_note(IndexNote {
                dense,
                id: &note_id,
                header: NoteSortHeader::new(ts, ts, folder, doc_class, Lifecycle::Active),
                partition,
                ancestors: &[0],
                trashed_ancestor: false,
                fields: &BTreeMap::new(),
                tags: &tags,
            })
            .unwrap();
        if dense == 2 {
            builder.add_cover(dense);
        }
        let memory_slot = (dense == DOCUMENT_START - 2).then(|| MemorySlotBinding {
            target: MemoryTarget::Project {
                folder: FolderRef {
                    space_id: space.id.clone(),
                    folder_id: root.clone(),
                },
            },
            category: "cat-0001".into(),
        });
        mutations.push(DerivedMutation::UpsertNote(Box::new(ProjectedNote {
            space_id: space.id.clone(),
            dense_id: dense,
            note_id,
            rev_id: RevisionId::from_bytes([8; 16]),
            parent_folder_id: [&root, &nested, &loose][folder as usize].clone(),
            dense_folder_id: folder,
            slug_fold: slug.clone(),
            slug,
            title: String::new(),
            title_fold: String::new(),
            preview: String::new(),
            doc_class,
            memory_slot,
            lifecycle: Lifecycle::Active,
            byte_size: 10,
            content_digest: Some(ContentDigest::from_bytes([9; 32])),
            tags_msgpack: rmp_serde::to_vec_named(&tags).unwrap(),
            raw_fields_msgpack: rmp_serde::to_vec_named(&Option::<()>::None).unwrap(),
            view_blocks_msgpack: Vec::new(),
            created_at_sec: ts.unix_seconds(),
            created_at_nsec: 0,
            updated_at_sec: ts.unix_seconds(),
            updated_at_nsec: 0,
            header_diagnostic_msgpack: Vec::new(),
            evaluated_fields_msgpack: Vec::new(),
            diagnostics_msgpack: Vec::new(),
            rank_version: ContentDigest::from_bytes([10; 32]),
            has_pending_nota: false,
            has_invalid_nota: false,
        })));
    }
    store
        .apply(&SpaceApply {
            expected: None,
            watermark: ProjectionWatermark {
                scope: scope.clone(),
                root_folder_id: root.clone(),
                next_dense_id: u64::from(end),
                next_dense_folder_id: 3,
                projected_seq: seq,
                snapshot_seq: seq,
                graph_settled_seq: seq,
                schema: None,
                seed_in_progress: false,
                updated_at_ms: 0,
            },
            mutations,
        })
        .await
        .unwrap();
    let path = layout.space_fast_index_with_nonce(
        generation,
        &space.id,
        seq,
        "00000000000000000000000000000002",
    );
    let (handle, _) = builder
        .publish(
            &path,
            IndexIdentity {
                generation,
                scope: scope.clone(),
                seq,
            },
        )
        .unwrap();
    let pool = MmapPool::new(NonZeroUsize::MIN);
    let index = IndexView::new(handle.open(&pool).unwrap(), Arc::new(L0Delta::default()));
    assert_eq!(index.tags_bucketed(), bucketed);
    let source = ViewSource {
        scope: crate::nota::SourceScope::Project,
        classes: BTreeSet::from([DocClass::AgentMemory]),
        ..ViewSource::default()
    };
    let active = index.posting(&PostingKey::Active).unwrap();
    let selected =
        query::view_source_candidates(&index, &source, Some(&root), active.clone()).unwrap();
    assert!(!selected.contains(1));
    assert!(
        selected.contains(0),
        "a structural project selection includes nested projects"
    );
    let replay = query::view_source_candidates(&index, &source, None, active).unwrap();
    assert!(
        replay.contains(1),
        "folder replay must verify service assignments at its own cut"
    );
    let auth = reader(&space, &root, DocClass::all());
    let mut members = query::project_members(&index, &space, &auth, &root).unwrap();
    assert_eq!(members.cardinality(), 2_003);
    assert!(members.contains(3), "encrypted identities still count");
    for shift in [false, true] {
        if shift {
            members.remove(MEMORY_START);
            members.remove(DOCUMENT_START);
        }
        store.take_sqlite_read_work();
        let (tags, categories) = collect(&store, &scope, seq, &index, members.clone())
            .await
            .unwrap();
        let (transactions, _) = store.take_sqlite_read_work();
        assert_eq!(transactions, if bucketed { 10 } else { 5 });
        let first = usize::from(bucketed && !shift);
        let expected_tags: Vec<_> = (first..first + 25)
            .flat_map(|i| [format!("tag-{i:04}-m"), format!("tag-{i:04}-u")])
            .collect();
        assert_eq!(tags, expected_tags);
        let first = usize::from(!shift);
        let expected_categories: Vec<_> =
            (first..first + 50).map(|i| format!("cat-{i:04}")).collect();
        assert_eq!(categories, expected_categories);
    }
    let docs = reader(&space, &root, BTreeSet::from([DocClass::UserDoc]));
    let members = query::project_members(&index, &space, &docs, &root).unwrap();
    assert_eq!(members.cardinality(), 1_001);
    let (tags, categories) = collect(&store, &scope, seq, &index, members).await.unwrap();
    assert_eq!(tags.len(), 50);
    assert!(tags.iter().all(|tag| tag.ends_with("-u")));
    assert!(categories.is_empty());
    drop((index, pool, store));
    std::fs::remove_dir_all(dir).unwrap();
}
