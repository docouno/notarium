use super::*;
use notarium_canonical::CreateFolderSpec;
use notarium_core::{
    patch::CarrierEditOrigin,
    ports::{EditNote, NoteLinkDirection, PageLimit, RenameNote},
};
use std::sync::atomic::Ordering;

#[tokio::test]
async fn edits_reuse_folder_catalog_and_rename_reads_only_dependent_links() {
    for unrelated in [0, 12] {
        let scratch = Scratch::new();
        let root = scratch.root();
        let (canonical, canonical_runtime) = CanonicalRuntime::open(
            CanonicalConfig::local_default(InstallationId::from_bytes(entropy()), root.clone()),
        )
        .await
        .unwrap();
        let ctx = owner(&canonical).await;
        let scope = ctx.scope();
        let derived =
            DerivedStore::open_sqlite(&root, ProjectionGeneration::new(GENERATION).unwrap())
                .await
                .unwrap();
        for i in 0..unrelated {
            let slug = format!("folder-{i}");
            canonical
                .create_folder(CreateFolderSpec {
                    scope: scope.clone(),
                    active_epoch: LeaseEpoch::new(1).unwrap(),
                    folder_id: FolderId::from_bytes(entropy()),
                    parent: None,
                    display_name: slug.clone(),
                    slug,
                    is_project: false,
                    project_slug: None,
                    actor: ctx.auth().principal().clone(),
                    timestamp: None,
                })
                .await
                .unwrap();
        }
        let target = create(&canonical, &ctx, "target", "plain body".into())
            .await
            .value;
        let source = create(
            &canonical,
            &ctx,
            "source",
            format!("{} [[target]]", format!("[[{}]] ", target.note).repeat(500)),
        )
        .await;
        let runtime = start(&canonical, &derived, &root).await;
        let engine = runtime.engine();
        engine
            .wait_for_projected(scope, source.receipt.seq(), &budget())
            .await
            .unwrap();
        let initial = engine.published_cut(scope).unwrap();
        runtime.shutdown().await.unwrap();

        let mut folders = None;
        let stop = Cancellation::default();
        let warm = create(&canonical, &ctx, "warm", "first command in the feed".into())
            .await
            .receipt
            .seq();
        let warmed = apply::command_with_folders(
            &engine,
            &initial,
            CommandSeqRange::new(warm, warm).unwrap(),
            &stop,
            &mut folders,
        )
        .await
        .unwrap()
        .cut;
        assert!(derived.folder_page_reads.swap(0, Ordering::Relaxed) > 0);
        derived.reverse_link_reads.store(0, Ordering::Relaxed);
        let body = notarium_syntax::frontmatter::analyze("plain body", DocClass::UserDoc)
            .unwrap()
            .carrier
            .body;
        let edit = canonical
            .edit_note(
                ctx.clone(),
                Mutation {
                    identity: command_identity(&ctx),
                    preconditions: Preconditions {
                        revision: Some(target.revision),
                        ..Default::default()
                    },
                    input: EditNote {
                        note: target.note.clone(),
                        plan: notarium_syntax::patch::plan(
                            "plain body",
                            body,
                            vec![(CarrierEditOrigin::Body, body, "updated body".into())],
                        )
                        .unwrap(),
                    },
                },
            )
            .await
            .unwrap();
        let q = edit.receipt.seq();
        let edited = apply::command_with_folders(
            &engine,
            &warmed,
            CommandSeqRange::new(q, q).unwrap(),
            &stop,
            &mut folders,
        )
        .await
        .unwrap()
        .cut;
        assert_eq!(derived.folder_page_reads.load(Ordering::Relaxed), 0);
        assert_eq!(derived.reverse_link_reads.load(Ordering::Relaxed), 0);

        let renamed = canonical
            .rename_note(
                ctx.clone(),
                Mutation {
                    identity: command_identity(&ctx),
                    preconditions: Preconditions {
                        revision: Some(edit.value.revision),
                        ..Default::default()
                    },
                    input: RenameNote {
                        note: target.note.clone(),
                        slug: "renamed".into(),
                        title: Some("Renamed".into()),
                        plan: None,
                    },
                },
            )
            .await
            .unwrap();
        let r = renamed.receipt.seq();
        let current = apply::command_with_folders(
            &engine,
            &edited,
            CommandSeqRange::new(q.checked_next().unwrap(), r).unwrap(),
            &stop,
            &mut folders,
        )
        .await
        .unwrap()
        .cut;
        assert_eq!(derived.folder_page_reads.load(Ordering::Relaxed), 0);
        assert_eq!(derived.reverse_link_reads.load(Ordering::Relaxed), 1);
        let index = engine.open_index(&current).unwrap();
        let dense = index.dense_id(&source.value.note).unwrap();
        let target_dense = index.dense_id(&target.note).unwrap();
        let links = derived
            .link_page(
                &scope.space_id,
                crate::derived::LinkAddress::Source(dense),
                Some(&crate::derived::LinkPosition::from_key(dense, 499)),
                super::super::worker::page_limit(),
            )
            .await
            .unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].raw_target, "target");
        assert_eq!(links[0].resolved_dense_id, Some(target_dense));
        canonical_runtime.shutdown().await.unwrap();
    }
}

async fn long_link_keys(canonical: &CanonicalStore, derived: &DerivedStore, root: &DataRoot) {
    let ctx = owner(canonical).await;
    // The full names exceed PostgreSQL's B-tree tuple limit even after compression.
    let mut bytes = [0; 4096];
    blake3::Hasher::new().finalize_xof().fill(&mut bytes);
    let prefix = hex::encode(bytes);
    let old = format!("{prefix}a");
    let live = format!("{prefix}b");
    let original = create(canonical, &ctx, "before", format!("# {old}\n")).await;
    let renamed = canonical
        .rename_note(
            ctx.clone(),
            Mutation {
                identity: command_identity(&ctx),
                preconditions: Preconditions {
                    revision: Some(original.value.revision),
                    ..Default::default()
                },
                input: RenameNote {
                    note: original.value.note,
                    slug: "after".into(),
                    title: Some("Short title".into()),
                    plan: None,
                },
            },
        )
        .await
        .unwrap();
    // Both cold and incremental candidates come from decoded YAML. Only the
    // individual names containing NUL are ineligible for the SQL lookup index.
    let header = |alias: &str| {
        format!("---\nslug: \"Bad\\0Slug\"\naliases: [\"Bad\\u0000Alias\", {alias}]\n---\n")
    };
    let active = create(
        canonical,
        &ctx,
        "active",
        format!("{}# {live}\n", header("Early")),
    )
    .await;
    let body =
        format!("[[{old}]] [[{live}]] [[{prefix}c]] [[{prefix}/active]] [[early]] [[late]]\n");
    let cold = create(canonical, &ctx, "cold", body.clone()).await;
    let runtime = start(canonical, derived, root).await;
    let engine = runtime.engine();
    let check = async |source: Committed<NoteRevision>, late: Option<NoteId>| {
        let seq = source.receipt.seq();
        engine
            .wait_for_projected(ctx.scope(), seq, &budget())
            .await
            .unwrap();
        let page = engine
            .note_links(
                ctx.clone(),
                &source.value.note,
                NoteLinkDirection::Outgoing,
                None,
                PageLimit::new(8).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.cut.projected_seq, seq);
        assert_eq!(page.links.len(), 6);
        assert_eq!(page.links[0].raw_target, old);
        assert_eq!(page.links[0].target.as_ref(), Some(&renamed.value.note));
        assert_eq!(page.links[1].raw_target, live);
        assert_eq!(page.links[1].target.as_ref(), Some(&active.value.note));
        assert_eq!(page.links[2].target, None);
        assert_eq!(page.links[3].target, None);
        assert_eq!(page.links[4].target.as_ref(), Some(&active.value.note));
        assert_eq!(page.links[5].target, late);
    };
    check(cold, None).await;
    let added = create(canonical, &ctx, "added", header("Late")).await;
    // Resolve the same targets against persisted candidates and historical aliases.
    check(
        create(canonical, &ctx, "incremental", body).await,
        Some(added.value.note),
    )
    .await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn long_link_keys_survive_cold_seed_and_replay_sqlite() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(entropy());
    let config = CanonicalConfig::local_default(installation, root.clone());
    let (canonical, writer) = CanonicalRuntime::open(config).await.unwrap();
    let derived = DerivedStore::open_sqlite(&root, ProjectionGeneration::new(GENERATION).unwrap())
        .await
        .unwrap();
    long_link_keys(&canonical, &derived, &root).await;
    writer.shutdown().await.unwrap();
}

#[tokio::test]
async fn long_link_keys_survive_cold_seed_and_replay_postgres() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (config, pool, canonical_schema, prefix) = postgres_fixture(&root).await;
    let (canonical, writer) = CanonicalRuntime::open(config).await.unwrap();
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_postgres(pool.clone(), &prefix, generation)
        .await
        .unwrap();
    long_link_keys(&canonical, &derived, &root).await;
    writer.shutdown().await.unwrap();
    for schema in [
        canonical_schema,
        format!("{prefix}_g1"),
        format!("{prefix}_ctrl"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE"
        )))
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;
}
