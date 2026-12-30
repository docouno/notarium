use super::*;
use notarium_core::{
    ports::{
        ChangeBroadcast, ChangeRead, ChangeReadResult, EnsureFolderPath, EntityId,
        MaintenanceContext, MarkProject, PageLimit, ServiceAuthority, ServicePurpose,
    },
    receipt::ChangeCursor,
};

pub(super) async fn assert_folder_boundary(
    store: &CanonicalStore,
    scope: &HistoryScope,
    after: SpaceSeq,
    through: SpaceSeq,
    expected: bool,
) {
    let ChangeReadResult::Log(page) = store
        .catch_up(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Projection),
                budget: make_budget(),
            },
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: scope.clone(),
                    after,
                },
                through,
                limit: PageLimit::new(100).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected a change log page");
    };
    assert!(page.complete);
    assert_eq!(page.safe_ack_end, through);
    let folders: Vec<_> = page
        .changes
        .iter()
        .filter(|change| matches!(change.entity, EntityId::Folder(_)))
        .collect();
    assert!(!folders.is_empty(), "the command must emit a folder event");
    assert!(
        folders
            .iter()
            .all(|change| change.folder_effects.project_boundary_changed == expected)
    );
}

pub(super) async fn check_cover_rollback(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
) {
    let human = SpaceContext::new(
        EngineAuthContext::for_human(
            verified_owner(scope, owner.clone()).with_human_management(true),
        ),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let folder = store
        .ensure_folder_path(
            human.clone(),
            next_mutation(
                scope,
                owner,
                EnsureFolderPath {
                    base: None,
                    path: "rollback-boundary".into(),
                },
            ),
        )
        .await
        .unwrap()
        .folder;
    let before = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let current = store
        .resolve_folder_path(human.clone(), Some(folder.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let mut command = next_mutation(
        scope,
        owner,
        MarkProject {
            folder: folder.folder_id.clone(),
            project_slug: "rollback-boundary".into(),
            display_name: None,
        },
    );
    command.preconditions.revision = Some(current.revision);
    let marked = store.mark_project(human.clone(), command).await.unwrap();
    assert_folder_boundary(store, scope, before, marked.receipt.seq(), true).await;

    let run = sample_run_id(240);
    let cover = sample_note_id(240);
    let created = store
        .create_note(
            agent_run_ctx(&human, run.clone()),
            next_mutation(
                scope,
                owner,
                CreateNote {
                    folder_page: true,
                    note: cover.clone(),
                    parent: Some(folder.folder_id.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Project cover\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let current = store
        .resolve_folder_path(human.clone(), Some(folder.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.cover_note, Some(cover));
    let rolled = store
        .rollback_agent_run_by_id(human.clone(), next_mutation(scope, owner, run))
        .await
        .unwrap();
    assert_eq!(rolled.value.trashed.len(), 1);
    assert_folder_boundary(
        store,
        scope,
        created.receipt.seq(),
        rolled.receipt.seq(),
        false,
    )
    .await;
    let current = store
        .resolve_folder_path(human, Some(folder.folder_id), String::new())
        .await
        .unwrap()
        .unwrap();
    assert!(current.cover_note.is_none());
    assert!(current.project_meta.is_some());
}
