//! Project directory pages and cover hints preserve their input contracts.
use super::{
    project_tree::{ProjectTree, mutation},
    real_reads::{ProjectorHarness, wait_projected},
    *,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_directory_contracts_sqlite() {
    exercise(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_directory_contracts_postgres() {
    exercise(true).await;
}

async fn ensure(fixture: &RuntimeFixture, ctx: &SpaceContext, path: String) {
    fixture
        .canonical
        .ensure_folder_path(
            ctx.clone(),
            mutation(ctx, EnsureFolderPath { base: None, path }),
        )
        .await
        .unwrap();
    // Pagination requires a stable read cut, including after creating the
    // cover on the preceding iteration of the path-length checks.
    wait_projected(fixture, ctx).await;
}

async fn folder_pages(fixture: &RuntimeFixture, project: Option<&str>) -> Vec<String> {
    let mut args = json!({"limit": 1});
    if let Some(project) = project {
        args["project"] = json!(project);
    }
    let mut paths = Vec::new();
    for _ in 0..20 {
        let output = call(fixture, &fixture.human, 20, "list_notes", args.clone())
            .await
            .unwrap()
            .structured_content;
        paths.extend(
            output["folders"]
                .as_array()
                .unwrap()
                .iter()
                .map(|folder| folder["path"].as_str().unwrap().to_owned()),
        );
        let Some(cursor) = output.get("nextCursor") else {
            paths.sort();
            return paths;
        };
        args["cursor"] = cursor.clone();
    }
    panic!("folder listing did not finish");
}

async fn exercise(pg: bool) {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    let fixture = RuntimeFixture::open_named(pg, "directory_contracts").await;
    let ctx = fixture.personal_scope().await;
    let (harness, _, search) =
        ProjectorHarness::bind_reads(&fixture, "directory_contracts_derived", ctx.scope()).await;
    ProjectTree::create(&fixture.canonical, &ctx).await;
    let slug = fixture
        .canonical
        .read_space(&ctx.scope().space_id)
        .await
        .unwrap()
        .slug;
    ensure(&fixture, &ctx, "Visible".into()).await;
    ensure(&fixture, &ctx, ".abilities/Library".into()).await;

    let project_paths = folder_pages(&fixture, Some(&slug)).await;
    assert_eq!(project_paths, ["Other", "Team", "Visible"]);
    assert_eq!(
        folder_pages(&fixture, None).await,
        [".abilities", "Other", "Team", "Visible"]
    );
    let start = call(
        &fixture,
        &fixture.human,
        21,
        "start_session",
        json!({"project": slug}),
    )
    .await
    .unwrap()
    .structured_content;
    let mut bootstrap_paths = start["project"]["index"]["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|folder| folder["path"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    bootstrap_paths.sort();
    assert_eq!(bootstrap_paths, project_paths);
    let session = start["session"]["id"].clone();
    for path in [".abilities", ".abilities/Library"] {
        for selector in [json!({"project": slug}), json!({"session": session})] {
            let mut args = selector;
            args["path"] = json!(path);
            let output = call(&fixture, &fixture.human, 22, "list_notes", args)
                .await
                .unwrap()
                .structured_content;
            assert_eq!(output, json!({"items": [], "folders": [], "total": 0}));
        }
    }

    // Unicode-equivalent lookup paths can be shorter than the canonical path.
    // Cover hints must stay usable after resolving that canonical spelling.
    let canonical_parent = vec!["ſ".repeat(127); 16].join("/");
    let lookup_parent = vec!["s".repeat(127); 16].join("/");
    for (key, leaf, bytes) in [(23, "e".repeat(16), 4096), (24, "e".repeat(17), 4097)] {
        let canonical_path = format!("{canonical_parent}/{leaf}");
        assert_eq!(canonical_path.len(), bytes);
        ensure(&fixture, &ctx, canonical_path.clone()).await;
        let listing = call(
            &fixture,
            &fixture.human,
            key,
            "list_notes",
            json!({
                "project": slug,
                "path": format!("{lookup_parent}/{leaf}"),
            }),
        )
        .await
        .unwrap()
        .structured_content;
        assert_eq!(listing["folderPage"]["status"], "missing");
        assert_eq!(listing["folderPage"]["folderPath"], canonical_path);
        if bytes == 4096 {
            let mut create = listing["folderPage"]["createWith"].clone();
            assert_eq!(create["path"], canonical_path);
            create["body"] = json!("# Directory cover\n");
            call(&fixture, &fixture.human, 25, "create_note", create)
                .await
                .unwrap();
        } else {
            assert!(listing["folderPage"].get("createWith").is_none());
        }
    }
    search.shutdown().await;
    harness.shutdown().await;
    fixture.close().await;
}
