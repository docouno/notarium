use super::*;
use crate::{derived::ProjectedFolder, runtime::checkpoint_tests::Scratch};

#[tokio::test]
async fn project_folder_paths_publish_atomically_across_the_direct_mutation_limit() {
    let scratch = Scratch::new();
    let store = DerivedStore::open_sqlite(&scratch.root(), ProjectionGeneration::new(1).unwrap())
        .await
        .unwrap();
    let scope = HistoryScope {
        space_id: SpaceId::from_bytes([1; 16]),
        incarnation: HistoryIncarnation::from_bytes([2; 16]),
    };
    let id = |dense: u32| FolderId::from_bytes(u128::from(dense + 1).to_be_bytes());
    let root = id(0);
    let mut folders = FolderCatalog::default();
    let limit = DIRECT_MUTATION_LIMIT as u32;
    for dense in 0..=limit {
        let slug = if dense == 0 {
            String::new()
        } else {
            format!("child-{dense}")
        };
        folders.rows.insert(
            id(dense),
            ProjectedFolder {
                space_id: scope.space_id.clone(),
                folder_id: id(dense),
                dense_folder_id: dense,
                parent_folder_id: (dense != 0).then(|| root.clone()),
                slug: slug.clone(),
                slug_fold: slug.clone(),
                display_name: slug,
                norm_path_prefix: None,
                display_path_prefix: String::new(),
                is_project: false,
                project_slug: None,
                project_folder_id: None,
                cover_note_id: None,
                write_locked: false,
                lifecycle: Lifecycle::Active,
                head_rev_id: RevisionId::from_bytes(u128::from(dense + 1).to_be_bytes()),
                active_note_count: 0,
            },
        );
    }
    let before = SpaceSeq::new(1).unwrap();
    let after = before.checked_next().unwrap();
    let mut watermark = ProjectionWatermark {
        scope: scope.clone(),
        root_folder_id: root.clone(),
        next_dense_id: 0,
        next_dense_folder_id: u64::from(limit) + 1,
        projected_seq: before,
        snapshot_seq: SpaceSeq::ZERO,
        graph_settled_seq: SpaceSeq::ZERO,
        schema: None,
        seed_in_progress: false,
        updated_at_ms: 0,
    };
    folders.refresh_paths().unwrap();
    store
        .apply(&SpaceApply {
            expected: None,
            watermark: watermark.clone(),
            mutations: folders
                .rows
                .values()
                .cloned()
                .map(DerivedMutation::UpsertFolder)
                .collect(),
        })
        .await
        .unwrap();

    let parent = folders.rows.get_mut(&root).unwrap();
    parent.is_project = true;
    parent.project_slug = Some("home".into());
    parent.head_rev_id = RevisionId::from_bytes([9; 16]);
    folders.refresh_paths().unwrap();
    let mut sink = CommandSink::new(&store, &scope, after, after);
    for dense in 0..=limit {
        if dense == limit {
            assert!(matches!(sink, CommandSink::Direct { .. }));
        }
        sink.push(vec![DerivedMutation::UpsertFolder(
            folders.rows[&id(dense)].clone(),
        )])
        .await
        .unwrap();
    }
    assert!(matches!(sink, CommandSink::Staged(_)));
    let last = id(limit);
    assert_eq!(
        store
            .folder_by_id(&scope, before, &last)
            .await
            .unwrap()
            .unwrap()
            .project_folder_id,
        None
    );
    watermark.projected_seq = after;
    sink.publish(&watermark, Some(before), None).await.unwrap();
    let projected = load_folders(&store, &scope, after).await.unwrap();
    assert_eq!(projected.rows, folders.rows);
    assert!(
        projected
            .rows
            .values()
            .all(|row| row.project_folder_id.as_ref() == Some(&root))
    );
}
