//! Exercise the real projector and search subscriber over the same journal.
//! Compare the cost of a count to one folder read and to a deliberate walk.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

use notarium_canonical::CanonicalStore;
use notarium_core::{
    classes::DocClass,
    epoch::DataRoot,
    ids::{FolderId, SpaceSeq},
    model::FolderRef,
    ports::{
        Committed, FolderRevision, MarkProject, MoveFolder, NoteReadPort, NoteWritePort, PageLimit,
        PortFuture, SearchPort, SearchQuery, SetProjectArchived, SpaceContext,
    },
    query::{FieldFilterAstV1, Predicate},
    receipt::{AwaitWatermarks, CausalBasis},
};
use notarium_projections::{ProjectionEngine, derived::DerivedStore, measurement::measure};
use notarium_search::{
    SearchDependencies, SearchEngine,
    config::{SearchConfig, VectorMode},
    layout::{SearchLayout, SearchManifest},
};

use super::{
    fixture::{Corpus, EDIT_MARKER, SEARCH_MARKER, card_id},
    observations::Observer,
    report::{
        CORPUS_FOLDERS, CORPUS_NOTES, CountProfile, MINIMUM_SAMPLES, ProjectMeasurements,
        StructuralChange, Timing, direct_notes,
    },
    workloads::{PHASE_WAIT, time_ns, wait, wait_for_graph},
};

struct Workload<'a> {
    fixture: &'a Corpus,
    store: &'a CanonicalStore,
    projector: &'a Arc<ProjectionEngine>,
    watched: &'a Observer,
    search: SearchEngine,
    layout: SearchLayout,
    head: SpaceSeq,
}

pub(crate) async fn run(
    fixture: &Corpus,
    store: &CanonicalStore,
    projector: &Arc<ProjectionEngine>,
    derived: &DerivedStore,
    watched: &Observer,
    root: &DataRoot,
) -> ProjectMeasurements {
    let scope = &fixture.space.scope;
    let mut run = Workload {
        fixture,
        store,
        projector,
        watched,
        search: SearchEngine::start(
            SearchConfig::new(root.clone(), VectorMode::Disabled),
            SearchDependencies::new(Arc::new(store.clone()), projector.clone()),
        ),
        layout: SearchLayout::open(root, scope.clone()).unwrap(),
        head: fixture.head,
    };
    run.search.start_space(scope.clone()).unwrap();
    let initial = run.wait_for_search().await;
    let seeded_documents = run.search.lexical_additions_for_test();
    watched.watch_folder_move().await;

    let root_folder = &fixture.space.root_folder_id;
    let work = &fixture.moved_folder;
    let archive = &fixture.destination_folder;
    // The branch and all notes predate the two marks. Its two nested
    // projects retain their own assignments through every change.
    run.verify_assignment(root_folder, None).await;
    run.mark(root_folder, "home").await;
    run.verify_assignment(root_folder, Some(root_folder)).await;
    let ordinary_move = run.move_branch(archive).await;
    run.verify_assignment(archive, Some(archive)).await;
    let mark_project = run.mark(work, "work").await;
    run.verify_assignment(archive, Some(work)).await;

    let (folder, single) = measure(derived.folder_by_id(scope, run.head, work)).await;
    assert!(folder.unwrap().is_some_and(|row| row.is_project));
    let (page, traversal) = measure(async {
        derived
            .folder_by_id(scope, run.head, work)
            .await
            .unwrap()
            .unwrap();
        derived
            .folders_page(scope, run.head, None, PageLimit::new(50).unwrap())
            .await
            .unwrap()
    })
    .await;
    assert_eq!(page.len(), CORPUS_FOLDERS);
    let single_note = run.counts(&fixture.tiny_project, false, 1).await;
    let full_subtree = run.counts(work, false, CORPUS_NOTES).await;
    let exact_grant = run.counts(work, true, direct_notes(CORPUS_NOTES)).await;

    let project_move = run.move_branch(root_folder).await;
    run.verify_assignment(root_folder, Some(work)).await;
    // Non-structural project mutations must skip subtree path refresh completely.
    let archive_toggle = run.set_archived(work, true).await;
    let unarchive_toggle = run.set_archived(work, false).await;
    let non_structural_refreshed_folders =
        archive_toggle.refreshed_folders + unarchive_toggle.refreshed_folders;
    // Leave the board under the archive for the subsequent import and rebuild.
    run.move_branch(archive).await;
    run.verify_assignment(archive, Some(work)).await;
    let after = run.wait_for_search().await;
    assert_eq!(after.tantivy_commit, initial.tantivy_commit);
    assert_eq!(after.active_index_dir, initial.active_index_dir);
    let after_writes = run.search.lexical_additions_for_test();
    let (unqualified_move_rewrites, candidate_move_rewrites, _) =
        watched.folder_move_touches().await;

    run.head = fixture.edit_marker(store, true).await;
    wait(projector, fixture, run.head).await;
    run.wait_for_search().await;
    run.verify_hits(work, true, EDIT_MARKER, &[(5, Some(work))])
        .await;
    let control_tantivy_additions = run.search.lexical_additions_for_test() - after_writes;
    let (links, candidates, _) = watched.folder_move_touches().await;
    run.head = fixture.edit_marker(store, false).await;
    wait(projector, fixture, run.head).await;
    run.wait_for_search().await;
    run.verify_hits(work, false, EDIT_MARKER, &[]).await;
    run.search.shutdown().await;
    // Reverting the control link changed the graph again. Finish that
    // work before the next workload evicts the checkpoint for cold reads.
    wait_for_graph(derived, fixture, run.head).await;

    ProjectMeasurements {
        single_note,
        full_subtree,
        exact_grant,
        single_lookup: single.aggregate,
        traversal_control: traversal.aggregate,
        ordinary_move,
        mark_project,
        project_move,
        non_structural_refreshed_folders,
        seeded_documents,
        tantivy_additions: after_writes - seeded_documents,
        unqualified_move_rewrites,
        candidate_move_rewrites,
        control_tantivy_additions,
        control_link_rewrites: links - unqualified_move_rewrites,
        control_candidate_rewrites: candidates - candidate_move_rewrites,
    }
}

fn project(fixture: &Corpus, folder: &FolderId) -> FolderRef {
    FolderRef {
        space_id: fixture.space.scope.space_id.clone(),
        folder_id: folder.clone(),
    }
}

fn context(fixture: &Corpus, project: &FolderRef, pinned: bool) -> SpaceContext {
    let ctx = fixture.ctx();
    if pinned {
        ctx.restrict_to_project(project).unwrap()
    } else {
        ctx
    }
}

impl Workload<'_> {
    async fn wait_for_search(&self) -> SearchManifest {
        let scope = &self.fixture.space.scope;
        tokio::time::timeout(PHASE_WAIT, async {
            loop {
                if self
                    .store
                    .min_consumer_watermark(&scope.space_id, &scope.incarnation)
                    .is_some_and(|ack| ack >= self.head)
                    && let Some(manifest) = self.layout.search_manifest().unwrap()
                    && manifest.tantivy_seq == self.head
                {
                    assert_eq!(&manifest.scope, scope);
                    return manifest;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("search subscription stalled at {:?}", self.head))
    }

    async fn mark(&mut self, folder: &FolderId, slug: &str) -> StructuralChange {
        let mut command = self.fixture.command(MarkProject {
            folder: folder.clone(),
            project_slug: slug.into(),
            display_name: None,
        });
        command.preconditions.revision = Some(self.revision(folder).await);
        self.change(self.store.mark_project(self.fixture.ctx(), command))
            .await
    }

    async fn move_branch(&mut self, parent: &FolderId) -> StructuralChange {
        let folder = &self.fixture.moved_folder;
        let mut command = self.fixture.command(MoveFolder {
            folder: folder.clone(),
            new_parent: Some(parent.clone()),
        });
        command.preconditions.revision = Some(self.revision(folder).await);
        let fut = self.store.move_folder(self.fixture.ctx(), command);
        self.change(Box::pin(async move {
            Ok(fut
                .await?
                .into_applied()
                .expect("benchmark move_folder must move to a distinct parent"))
        }))
        .await
    }

    async fn set_archived(&mut self, folder: &FolderId, archived: bool) -> StructuralChange {
        let mut command = self.fixture.command(SetProjectArchived {
            folder: folder.clone(),
            archived,
        });
        command.preconditions.revision = Some(self.revision(folder).await);
        self.change(self.store.set_project_archived(self.fixture.ctx(), command))
            .await
    }

    async fn revision(&self, folder: &FolderId) -> notarium_core::ids::RevisionId {
        self.store
            .resolve_folder_path(self.fixture.ctx(), Some(folder.clone()), String::new())
            .await
            .unwrap()
            .unwrap()
            .revision
    }

    async fn change(
        &mut self,
        commit: PortFuture<'_, Committed<FolderRevision>>,
    ) -> StructuralChange {
        let (_, _, before) = self.watched.folder_move_touches().await;
        self.projector.take_path_refresh_work_for_test();
        let started = Instant::now();
        let result = commit.await.expect("commit the structural change");
        let command_ns = time_ns(started);
        assert!(!result.replayed);
        self.head = result.receipt.seq();
        let started = Instant::now();
        wait(self.projector, self.fixture, self.head).await;
        let projected_after_commit_ns = time_ns(started);
        let (refreshed_folders, refresh_time) = self.projector.take_path_refresh_work_for_test();
        self.wait_for_search().await;
        let (_, _, paths) = self.watched.folder_move_touches().await;
        StructuralChange {
            command_ns,
            projected_after_commit_ns,
            refreshed_folders,
            refresh_paths_ns: u64::try_from(refresh_time.as_nanos()).unwrap(),
            updated_folder_paths: paths - before,
        }
    }

    async fn verify_assignment(&self, parent: &FolderId, owner: Option<&FolderId>) {
        let archive = &self.fixture.destination_folder;
        let root = &self.fixture.space.root_folder_id;
        let work = &self.fixture.moved_folder;
        let focused = &self.fixture.scoped_folder;
        let nested = &self.fixture.nested_folder;
        let rows = [(0, Some(nested)), (1, Some(focused)), (5, owner)];
        self.verify_hits(root, false, SEARCH_MARKER, &rows).await;
        self.verify_hits(
            archive,
            false,
            SEARCH_MARKER,
            if parent == archive { &rows } else { &[] },
        )
        .await;
        for folder in [root, archive, focused, nested, work] {
            if (folder == work && owner != Some(work)) || (folder == root && owner.is_none()) {
                continue;
            }
            let expected: Vec<_> = rows
                .iter()
                .copied()
                .filter(|(_, project)| *project == Some(folder))
                .collect();
            self.verify_hits(folder, true, SEARCH_MARKER, &expected)
                .await;
        }
    }

    async fn verify_hits(
        &self,
        folder: &FolderId,
        pinned: bool,
        marker: &str,
        expected: &[(usize, Option<&FolderId>)],
    ) {
        let ctx = context(self.fixture, &project(self.fixture, folder), pinned);
        let query = SearchQuery {
            text: marker.into(),
            filter: FieldFilterAstV1 {
                version: 1,
                predicate: Predicate::All(Vec::new()),
            },
            classes: BTreeSet::from([DocClass::UserDoc]),
            folder: Some(folder.clone()),
            exclude_space_service: folder == &self.fixture.space.root_folder_id,
            causal: CausalBasis::Await(AwaitWatermarks::at(ctx.scope().clone(), self.head)),
            include_chats: false,
            model: None,
            top_k: PageLimit::new(10).unwrap(),
        };
        let result = self
            .search
            .search(ctx, query)
            .await
            .expect("query project at the receipt cut");
        assert_eq!(result.cut.projected_seq, self.head);
        let mut expected = expected
            .iter()
            .map(|(index, id)| (card_id(*index), id.map(|id| project(self.fixture, id))))
            .collect::<BTreeMap<_, _>>();
        for hit in result.hits {
            let metadata = hit.card.document.provenance();
            let project = expected
                .remove(&metadata.reference().note_id)
                .expect("unexpected marker hit");
            assert_eq!(
                metadata.current_project(),
                project,
                "wrong project after a structural command"
            );
            if pinned {
                // A pinned reader sees the project's own name, even after
                // the move places additional ancestors above that project.
                let path = if folder == &self.fixture.nested_folder {
                    "nested/task-000000.md"
                } else if folder == &self.fixture.scoped_folder {
                    "focused/task-000001.md"
                } else if folder == &self.fixture.destination_folder {
                    "archive/work/other/task-000005.md"
                } else {
                    "work/other/task-000005.md"
                };
                assert_eq!(hit.card.path, path);
            }
            for chunk in hit.chunks {
                assert_eq!(chunk.provenance().current_project(), project);
            }
        }
        assert!(
            expected.is_empty(),
            "missing marker hits for {folder:?}: {expected:?}"
        );
    }

    async fn counts(&self, folder: &FolderId, pinned: bool, expected: usize) -> CountProfile {
        let project = project(self.fixture, folder);
        let reads = self.projector.note_reads();
        let mut total = Vec::new();
        let mut aggregate = Vec::new();
        let mut dictionary = Vec::new();
        let mut work = None;
        for _ in 0..MINIMUM_SAMPLES {
            let ctx = context(self.fixture, &project, pinned);
            let causal = CausalBasis::Await(AwaitWatermarks::at(ctx.scope().clone(), self.head));
            let started = Instant::now();
            let (counts, profile) =
                measure(reads.project_note_counts(ctx, project.clone(), causal, Some(self.head)))
                    .await;
            let elapsed = time_ns(started);
            let dict_ns = u64::try_from(profile.dictionary_time.as_nanos()).unwrap();
            total.push(elapsed);
            aggregate.push(elapsed - dict_ns);
            dictionary.push(dict_ns);
            let counts = counts.expect("read project aggregates");
            assert_eq!(counts.cut.projected_seq, self.head);
            assert_eq!(counts.cut.canonical_seq, self.head);
            assert_eq!(counts.counts[&DocClass::UserDoc], expected as u64);
            assert_eq!(counts.known_tags, ["focus", "general"]);
            assert!(counts.known_categories.is_empty());
            let actual = (profile.aggregate, profile.dictionary);
            assert_eq!(
                *work.get_or_insert(actual),
                actual,
                "the same cut must do the same work"
            );
        }
        let (aggregate_work, dictionary_work) = work.unwrap();
        CountProfile {
            notes: expected,
            aggregate: aggregate_work,
            dictionary: dictionary_work,
            total_time: Timing::from_samples(total),
            aggregate_time: Timing::from_samples(aggregate),
            dictionary_time: Timing::from_samples(dictionary),
        }
    }
}

pub(crate) async fn verify_rebuild(
    engine: &Arc<ProjectionEngine>,
    fixture: &Corpus,
    cut: SpaceSeq,
    total: usize,
) {
    let work = project(fixture, &fixture.moved_folder);
    for (pinned, expected) in [(false, total), (true, direct_notes(total))] {
        let ctx = context(fixture, &work, pinned);
        let causal = CausalBasis::Await(AwaitWatermarks::at(ctx.scope().clone(), cut));
        let result = engine
            .note_reads()
            .project_note_counts(ctx, work.clone(), causal, None)
            .await
            .expect("project count at final cut");
        assert_eq!(result.cut.projected_seq, cut);
        assert_eq!(result.counts[&DocClass::UserDoc], expected as u64);
    }
}
