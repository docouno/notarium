use std::sync::Arc;

use croaring::Bitmap;
use notarium_canonical::CreateFolderSpec;
use notarium_core::{
    auth::ChatAudience,
    model::FolderRef,
    patch::CarrierEditOrigin,
    ports::{EditNote, MarkProject, MoveFolder, MoveNote, NoteReadPort, SetProjectArchived},
};

use super::*;
use crate::{
    index::{IndexView, PostingKey},
    runtime::{ProjectionEngine, PublishedCut},
};

fn request<T>(ctx: &SpaceContext, revision: Option<RevisionId>, input: T) -> Mutation<T> {
    Mutation {
        identity: command_identity(ctx),
        preconditions: Preconditions {
            revision,
            ..Default::default()
        },
        input,
    }
}

async fn folder(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    parent: Option<FolderId>,
    slug: &str,
    is_project: bool,
) -> FolderId {
    let id = FolderId::from_bytes(entropy());
    store
        .create_folder(CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: id.clone(),
            parent,
            slug: slug.into(),
            display_name: slug.into(),
            is_project,
            project_slug: is_project.then(|| slug.into()),
            actor: ctx.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    id
}

async fn revision(store: &CanonicalStore, ctx: &SpaceContext, id: &FolderId) -> RevisionId {
    store
        .resolve_folder_path(ctx.clone(), Some(id.clone()), String::new())
        .await
        .unwrap()
        .unwrap()
        .revision
}

async fn mark(store: &CanonicalStore, ctx: &SpaceContext, id: &FolderId, slug: &str) {
    let input = MarkProject {
        folder: id.clone(),
        project_slug: slug.to_owned(),
        display_name: None,
    };
    let rev = revision(store, ctx, id).await;
    store
        .mark_project(ctx.clone(), request(ctx, Some(rev), input))
        .await
        .unwrap();
}

async fn head(store: &CanonicalStore, scope: &HistoryScope) -> SpaceSeq {
    store.read_space(&scope.space_id).await.unwrap().last_seq
}

async fn current(
    runtime: &ProjectorRuntime,
    scope: &HistoryScope,
    seq: SpaceSeq,
) -> Arc<PublishedCut> {
    runtime
        .engine()
        .wait_for_cut(scope, seq, &budget(), Duration::from_secs(15))
        .await
        .unwrap()
}

fn assert_members(view: &IndexView, key: PostingKey, ids: &[&NoteId]) {
    let expected: Bitmap = ids.iter().map(|id| view.dense_id(id).unwrap()).collect();
    assert_eq!(view.posting(&key).unwrap(), expected, "{key:?}");
}

fn nearest(view: &IndexView, folder: &FolderId, ids: &[&NoteId]) {
    assert_members(
        view,
        PostingKey::NearestProject(view.dense_folder_id(folder).unwrap()),
        ids,
    );
}

// Stop at the durable derived SQL commit, before publishing a new checkpoint.
// The slot journal can describe note edits, but cannot replay changes to
// independent membership bitmaps.
async fn apply_without_checkpoint(
    engine: &ProjectionEngine,
    cut: &Arc<PublishedCut>,
    derived: &DerivedStore,
    seq: SpaceSeq,
    expected_journal_rows: usize,
) -> IndexView {
    let before = cut.watermark.projected_seq;
    let applied = apply::command(
        engine,
        cut,
        CommandSeqRange::new(before.checked_next().unwrap(), seq).unwrap(),
        &Cancellation::default(),
    )
    .await
    .unwrap();
    let watermark = &applied.cut.watermark;
    assert_eq!(watermark.snapshot_seq, before);
    assert_eq!(watermark.projected_seq, seq);
    assert_eq!(
        derived
            .replay_page(watermark, before)
            .await
            .unwrap()
            .unwrap()
            .len(),
        expected_journal_rows
    );
    engine.open_index(&applied.cut).unwrap()
}

async fn exercise(store: &CanonicalStore, derived: &DerivedStore, root: &DataRoot) {
    let owner = owner(store).await;
    let ctx = SpaceContext::new(
        EngineAuthContext::for_human(
            VerifiedHuman::attest(
                owner.auth().principal().clone(),
                GrantId::from_bytes(entropy()),
                owner.auth().spaces().clone(),
                true,
            )
            .with_human_management(true),
        ),
        owner.scope().clone(),
        budget(),
    )
    .unwrap();
    let scope = ctx.scope();
    let home = store
        .read_space(&scope.space_id)
        .await
        .unwrap()
        .root_folder_id;
    let branch = folder(store, &ctx, None, "branch", false).await;
    let nested = folder(store, &ctx, Some(branch.clone()), "nested", true).await;
    let other = folder(store, &ctx, None, "other", true).await;
    let plain = create(store, &ctx, "plain", "Root\n".into())
        .await
        .value
        .note;
    let note =
        async |parent: &FolderId, slug: &str, class: DocClass, folder_page: bool, carrier: &str| {
            let input = CreateNote {
                note: NoteId::from_bytes(entropy()),
                parent: Some(parent.clone()),
                slug: slug.into(),
                class,
                folder_page,
                carrier: carrier.into(),
            };
            store
                .create_note(ctx.clone(), request(&ctx, None, input))
                .await
                .unwrap()
                .value
        };
    let ordinary = note(
        &branch,
        "item",
        DocClass::UserDoc,
        false,
        "---\ntags: [visible]\n---\nBody\n",
    )
    .await
    .note;
    let inner = note(
        &nested,
        "deep",
        DocClass::UserDoc,
        false,
        "---\ntags: [nested]\n---\nBody\n",
    )
    .await
    .note;
    let service = note(&home, "memory", DocClass::AgentMemory, false, "Memory\n")
        .await
        .note;
    let marked = {
        let runtime = start(store, derived, root).await;
        let engine = runtime.engine();
        let initial = current(&runtime, scope, head(store, scope).await).await;
        let before = engine.open_index(&initial).unwrap();
        assert_members(
            &before,
            PostingKey::UnassignedOrdinary,
            &[&plain, &ordinary],
        );
        runtime.shutdown().await.unwrap();
        mark(store, &ctx, &home, "home").await;
        let seq = head(store, scope).await;
        let view = apply_without_checkpoint(&engine, &initial, derived, seq, 0).await;
        nearest(&view, &home, &[&plain, &ordinary]);
        nearest(&view, &nested, &[&inner]);
        assert_members(&view, PostingKey::UnassignedOrdinary, &[]);
        assert_members(&view, PostingKey::SpaceService, &[&service]);
        assert_members(
            &before,
            PostingKey::UnassignedOrdinary,
            &[&plain, &ordinary],
        );
        seq
    };

    let carrier = "---\ntags: [cover-only]\n---\nCover\n";
    let (covered, cover) = {
        let runtime = start(store, derived, root).await;
        let engine = runtime.engine();
        let recovered = current(&runtime, scope, marked).await;
        assert_eq!(recovered.watermark.snapshot_seq, marked);
        nearest(
            &engine.open_index(&recovered).unwrap(),
            &home,
            &[&plain, &ordinary],
        );
        runtime.shutdown().await.unwrap();
        let cover = note(&branch, "index", DocClass::UserDoc, true, carrier).await;
        let seq = head(store, scope).await;
        let view = apply_without_checkpoint(&engine, &recovered, derived, seq, 0).await;
        nearest(&view, &home, &[&plain, &ordinary, &cover.note]);
        assert_members(&view, PostingKey::CoverNotes, &[&cover.note]);
        (seq, cover)
    };

    let edited_seq = {
        let runtime = start(store, derived, root).await;
        let engine = runtime.engine();
        let recovered = current(&runtime, scope, covered).await;
        assert_eq!(recovered.watermark.snapshot_seq, covered);
        assert_members(
            &engine.open_index(&recovered).unwrap(),
            PostingKey::CoverNotes,
            &[&cover.note],
        );
        runtime.shutdown().await.unwrap();
        let body = notarium_syntax::frontmatter::analyze(carrier, DocClass::UserDoc)
            .unwrap()
            .carrier
            .body;
        let plan = notarium_syntax::patch::plan(
            carrier,
            body,
            vec![(CarrierEditOrigin::Body, body, "Edited #trail\n".into())],
        )
        .unwrap();
        let edit = EditNote {
            note: cover.note.clone(),
            plan,
        };
        store
            .edit_note(ctx.clone(), request(&ctx, Some(cover.revision), edit))
            .await
            .unwrap();
        let seq = head(store, scope).await;
        let view = apply_without_checkpoint(&engine, &recovered, derived, seq, 1).await;
        assert_members(&view, PostingKey::CoverNotes, &[&cover.note]);
        seq
    };

    let mut runtime = start(store, derived, root).await;
    let engine = runtime.engine();
    let edited = current(&runtime, scope, edited_seq).await;
    assert_eq!(edited.watermark.snapshot_seq, covered);
    let retained = engine.open_index(&edited).unwrap();
    assert_members(&retained, PostingKey::CoverNotes, &[&cover.note]);
    assert_members(&retained, PostingKey::Tag("trail".into()), &[&cover.note]);
    let archive = SetProjectArchived {
        folder: nested.clone(),
        archived: true,
    };
    let rev = revision(store, &ctx, &nested).await;
    store
        .set_project_archived(ctx.clone(), request(&ctx, Some(rev), archive))
        .await
        .unwrap();
    let transfer = MoveFolder {
        folder: branch.clone(),
        new_parent: Some(other.clone()),
    };
    let rev = revision(store, &ctx, &branch).await;
    store
        .move_folder(ctx.clone(), request(&ctx, Some(rev), transfer))
        .await
        .unwrap();
    let latest = head(store, scope).await;
    let moved = current(&runtime, scope, latest).await;
    let check = |view: &IndexView| {
        nearest(view, &home, &[&plain]);
        nearest(view, &other, &[&ordinary, &cover.note]);
        nearest(view, &nested, &[&inner]);
        assert_members(view, PostingKey::CoverNotes, &[&cover.note]);
        assert_members(view, PostingKey::SpaceService, &[&service]);
        assert_members(view, PostingKey::UnassignedOrdinary, &[]);
        assert_members(
            view,
            PostingKey::FolderSubtree(view.dense_folder_id(&other).unwrap()),
            &[&ordinary, &cover.note, &inner],
        );
    };
    check(&engine.open_index(&moved).unwrap());
    nearest(&retained, &home, &[&plain, &ordinary, &cover.note]);
    engine.checkpoint_for_test(scope, latest).await.unwrap();
    let compacted = current(&runtime, scope, latest).await;
    assert_eq!(compacted.watermark.snapshot_seq, latest);
    check(&engine.open_index(&compacted).unwrap());
    let next = derived.generation().checked_next().unwrap();
    runtime.rotate(next, &budget()).await.unwrap();
    let rebuilt = current(&runtime, scope, latest).await;
    assert_eq!(rebuilt.base.identity().generation, next);
    check(&engine.open_index(&rebuilt).unwrap());
    let project = FolderRef {
        space_id: scope.space_id.clone(),
        folder_id: other.clone(),
    };
    let counts = engine
        .note_reads()
        .project_note_counts(
            ctx.clone().restrict_to_project(&project).unwrap(),
            project,
            CausalBasis::Await(Default::default()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(counts.counts.get(&DocClass::UserDoc), Some(&1));
    assert_eq!(counts.known_tags, ["visible"]);
    drop((retained, edited, moved, compacted, rebuilt));
    // A project mark at an unchanged path preserves the structural subtree
    // and the archived boundary below it.
    mark(store, &ctx, &branch, "branch").await;
    {
        let cut = current(&runtime, scope, head(store, scope).await).await;
        let view = engine.open_index(&cut).unwrap();
        nearest(&view, &other, &[]);
        nearest(&view, &branch, &[&ordinary, &cover.note]);
        nearest(&view, &nested, &[&inner]);
        assert_members(
            &view,
            PostingKey::FolderSubtree(view.dense_folder_id(&other).unwrap()),
            &[&ordinary, &cover.note, &inner],
        );
    }
    check_cover_lifecycle(store, &ctx, &runtime, &cover.note, &home).await;
    runtime.shutdown().await.unwrap();
}

async fn check_cover_lifecycle(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    runtime: &ProjectorRuntime,
    cover: &NoteId,
    home: &FolderId,
) {
    let scope = ctx.scope();
    let engine = runtime.engine();
    let view = async || {
        let cut = current(runtime, scope, head(store, scope).await).await;
        engine.open_index(&cut).unwrap()
    };
    let run = AgentRunId::from_bytes(entropy());
    let auth = ctx
        .auth()
        .for_agent_run(
            run.clone(),
            scope.space_id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    let agent = SpaceContext::new(auth, scope.clone(), budget()).unwrap();
    let assert_cover = async |in_home: bool| {
        let view = view().await;
        assert_members(&view, PostingKey::CoverNotes, &[cover]);
        let key = PostingKey::NearestProject(view.dense_folder_id(home).unwrap());
        assert_eq!(
            view.posting(&key)
                .unwrap()
                .contains(view.dense_id(cover).unwrap()),
            in_home
        );
    };
    let transfer = MoveNote {
        note: cover.clone(),
        parent: Some(home.clone()),
        slug: "index".into(),
    };
    store
        .move_note(agent.clone(), request(&agent, None, transfer))
        .await
        .unwrap();
    assert_cover(true).await;
    store
        .rollback_agent_run_by_id(ctx.clone(), request(ctx, None, run))
        .await
        .unwrap();
    assert_cover(false).await;

    for disposition in [
        DeleteDisposition::Trash,
        DeleteDisposition::Restore,
        DeleteDisposition::Purge,
    ] {
        let change = DeleteNote {
            note: cover.clone(),
            disposition,
        };
        store
            .delete_note(ctx.clone(), request(ctx, None, change))
            .await
            .unwrap();
        let view = view().await;
        if disposition == DeleteDisposition::Restore {
            assert_members(&view, PostingKey::CoverNotes, &[cover]);
        } else {
            assert_members(&view, PostingKey::CoverNotes, &[]);
        }
        assert_eq!(
            view.dense_id(cover).is_none(),
            disposition == DeleteDisposition::Purge
        );
    }
}

#[tokio::test]
async fn project_membership_and_covers_survive_recovery_on_sqlite() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, writer) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let derived = DerivedStore::open_sqlite(&root, ProjectionGeneration::new(GENERATION).unwrap())
        .await
        .unwrap();
    exercise(&store, &derived, &root).await;
    writer.shutdown().await.unwrap();
}

#[tokio::test]
async fn project_membership_and_covers_survive_recovery_on_postgres() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (config, pool, schema, prefix) = postgres_fixture(&root).await;
    let (store, writer) = CanonicalRuntime::open(config).await.unwrap();
    let derived = DerivedStore::open_postgres(
        pool.clone(),
        &prefix,
        ProjectionGeneration::new(GENERATION).unwrap(),
    )
    .await
    .unwrap();
    exercise(&store, &derived, &root).await;
    writer.shutdown().await.unwrap();
    for name in [
        schema,
        format!("{prefix}_g1"),
        format!("{prefix}_g2"),
        format!("{prefix}_ctrl"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {name} CASCADE"
        )))
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;
}
