use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, CanonicalStore, CreateFolderSpec, CreateSpaceSpec,
    changes::SyntheticNoteSpec,
};
use notarium_core::{
    DomainError, DomainResult,
    auth::{EngineAuthContext, Space, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
    classes::{ClassEgressFence, DocClass},
    epoch::{DataRoot, SearchIndexKind},
    error::ValidationReason,
    ids::{
        CommandKey, ContentDigest, FolderId, GrantId, HistoryIncarnation, InstallationId,
        LeaseEpoch, ModelProfileId, NoteId, PrincipalId, ProjectionGeneration, RequestId,
        RevisionId, SpaceId, SpaceSeq,
    },
    model::{DenseNodeId, DenseNodeIter, DenseNodeSet, FolderRef, Lifecycle, SnapshotCut},
    ports::{
        CallBudget, Cancellation, MaintenanceContext, MarkProject, MoveFolder, Mutation, NoteCard,
        NoteWritePort, PageLimit, PortFuture, Preconditions, SearchPort, SearchQuery,
        ServiceAuthority, ServicePurpose, SpaceContext, StructuralReadPort, StructuralSnapshot,
    },
    query::{FieldFilterAstV1, Predicate},
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
};
use notarium_search::{
    SearchDependencies, SearchEngine,
    config::{SearchConfig, VectorMode},
    layout::{SearchLayout, SearchManifest},
    ports::SearchCarrierReadPort,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, SystemTime},
};

pub struct Scratch(DataRoot);

impl Scratch {
    pub fn new() -> io::Result<Self> {
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
        let root = target.join(format!("search-scale-{}", std::process::id()));
        fs::create_dir(&root)?;
        Ok(Self(DataRoot::new(root)))
    }

    pub fn root(&self) -> &DataRoot {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.root());
    }
}

pub struct Fixture {
    pub root: DataRoot,
    pub projection: Arc<Projection>,
    pub root_folder: FolderId,
    pub selective: FolderId,
    pub broad: FolderId,
    pub space: Space,
    pub model: ModelProfileId,
    pub revisions: Vec<RevisionId>,
    pub store: Arc<CanonicalStore>,
    runtime: CanonicalRuntime,
    pub corpus: FolderId,
    destination: FolderId,
    pub owner: PrincipalId,
}

#[derive(Clone, Copy)]
enum Transition<'a> {
    Mark(&'a FolderId, &'static str),
    MoveCorpusTo(&'a FolderId),
}

pub struct ProjectChecks {
    pub tantivy_docs_written: usize,
    pub unchanged_lexical_files: usize,
    pub unchanged_vector_files: usize,
    pub destination_hits: usize,
    pub pinned_queries: usize,
    pub pinned_query_ms: Vec<f64>,
    pub pinned_text_hits: usize,
    pub pinned_text_query_ms: Vec<f64>,
}

fn folder_query(folder: &FolderId, text: &str) -> SearchQuery {
    SearchQuery {
        text: text.to_owned(),
        filter: FieldFilterAstV1 {
            version: 1,
            predicate: Predicate::All(Vec::new()),
        },
        classes: BTreeSet::from([DocClass::UserDoc]),
        folder: Some(folder.clone()),
        exclude_space_service: true,
        causal: CausalBasis::Exact(ReceiptSet::default()),
        include_chats: false,
        top_k: PageLimit::new(10).expect("valid page limit"),
        model: None,
    }
}

impl Fixture {
    pub async fn open(root: &DataRoot, count: u32) -> Result<Self, Box<dyn Error>> {
        let owner = PrincipalId::from_bytes([1; 16]);
        let root_folder = FolderId::from_bytes([2; 16]);
        let corpus = FolderId::from_bytes([3; 16]);
        let destination = FolderId::from_bytes([4; 16]);
        let selective = FolderId::from_bytes([5; 16]);
        let broad = FolderId::from_bytes([6; 16]);
        let lease = LeaseEpoch::new(1)?;
        let config =
            CanonicalConfig::local_default(InstallationId::from_bytes([1; 16]), root.clone());
        let (store, runtime) = CanonicalRuntime::open(config).await?;
        let store = Arc::new(store);
        let space = store
            .create_space(CreateSpaceSpec {
                space_id: SpaceId::from_bytes([1; 16]),
                incarnation: HistoryIncarnation::from_bytes([1; 16]),
                root_folder_id: root_folder.clone(),
                slug: "search-scale".to_owned(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: lease,
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await?;
        for (folder, parent, slug) in [
            (&corpus, None, "corpus"),
            (&destination, None, "destination"),
            (&selective, Some(corpus.clone()), "selective"),
            (&broad, Some(corpus.clone()), "broad"),
        ] {
            store
                .create_folder(CreateFolderSpec {
                    scope: space.scope.clone(),
                    active_epoch: lease,
                    folder_id: folder.clone(),
                    parent,
                    slug: slug.to_owned(),
                    display_name: slug.to_owned(),
                    is_project: folder == &destination,
                    project_slug: (folder == &destination).then(|| slug.to_owned()),
                    actor: owner.clone(),
                    timestamp: None,
                })
                .await?;
        }
        let notes: Vec<_> = (1..=count)
            .map(|index| NoteId::from_bytes(u128::from(index).to_be_bytes()))
            .collect();
        let selective_notes = (0..count)
            .take_while(|&ordinal| {
                u64::from(ordinal * super::CHUNKS) < notarium_search::vector::EXACT_SCAN_LIMIT
            })
            .count();
        let mut revisions = Vec::with_capacity(notes.len());
        for (page, group) in notes.chunks(150).enumerate() {
            let mut writes = Vec::with_capacity(group.len());
            for (slot, note_id) in group.iter().enumerate() {
                let ordinal = (page * 150 + slot) as u32;
                let super::SourceNote { title, carrier, .. } = super::source_note(ordinal)?;
                let parent = if (ordinal as usize) < selective_notes {
                    &selective
                } else {
                    &broad
                };
                writes.push(SyntheticNoteSpec {
                    note_id: note_id.clone(),
                    parent_folder: Some(parent.clone()),
                    slug: format!("scale-{ordinal}"),
                    title,
                    doc_class: DocClass::UserDoc,
                    lifecycle: Lifecycle::Active,
                    carrier,
                    fields: BTreeMap::new(),
                });
            }
            let (_, committed) = store
                .commit_synthetic_note_batch_for_test(&space.scope, lease, &owner, writes)
                .await
                .map_err(|error| format!("preparing canonical fixture batch {page}: {error:?}"))?;
            if !committed.iter().map(|(note, _)| note).eq(group.iter()) {
                return Err("canonical corpus identities disagree with the search fixture".into());
            }
            revisions.extend(committed.into_iter().map(|(_, revision)| revision));
        }
        let current = store.read_space(&space.scope.space_id).await?;
        let parents = BTreeMap::from([
            (root_folder.clone(), None),
            (corpus.clone(), Some(root_folder.clone())),
            (destination.clone(), Some(root_folder.clone())),
            (selective.clone(), Some(corpus.clone())),
            (broad.clone(), Some(corpus.clone())),
        ]);
        let cut = SnapshotCut {
            scope: space.scope,
            generation: ProjectionGeneration::new(1)?,
            canonical_seq: current.last_seq,
            projected_seq: current.last_seq,
        };
        let projection = Arc::new(Projection::new(
            store.clone(),
            cut,
            notes,
            selective_notes,
            selective.clone(),
            broad.clone(),
            BTreeSet::from([destination.clone()]),
            parents,
        ));
        let model = ModelProfileId::from_bytes(*b"deterministic-v1");
        Ok(Self {
            root: root.clone(),
            projection,
            root_folder,
            selective,
            broad,
            space: space.space,
            model,
            revisions,
            store,
            runtime,
            corpus,
            destination,
            owner,
        })
    }

    pub async fn project_checks(&self) -> Result<ProjectChecks, Box<dyn Error>> {
        let cut = self.projection.cut();
        let scope = &cut.scope;
        let layout = SearchLayout::open(&self.root, scope.clone())?;
        let initial = layout.search_manifest()?.ok_or("missing search manifest")?;
        let tantivy = layout.index_dir(&initial)?;
        let vectors = self.root.search(&scope.space_id, SearchIndexKind::Vector);
        let vectors_before = contents(&vectors)?;
        let lexical_before = contents(&tantivy)?;
        if lexical_before.is_empty() || vectors_before.is_empty() {
            return Err("missing index witnesses before project checks".into());
        }
        let engine = SearchEngine::start(
            SearchConfig::new(
                self.root.clone(),
                VectorMode::DeterministicTest { dimension: 384 },
            ),
            SearchDependencies::new(self.store.clone(), self.projection.clone()),
        );
        engine.start_space(scope.clone())?;
        let grant = SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let auth = EngineAuthContext::for_human(
            VerifiedHuman::attest(
                self.owner.clone(),
                GrantId::from_bytes([1; 16]),
                BTreeMap::from([(scope.space_id.clone(), grant)]),
                true,
            )
            .with_human_management(true),
        );
        let budget = CallBudget {
            request: RequestId::from_bytes([1; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(30),
        };
        let context = SpaceContext::new(auth, scope.clone(), budget)?;
        let pre_dest = engine
            .search(
                context.clone(),
                folder_query(&self.destination, "facet0000"),
            )
            .await?;
        if !pre_dest.hits.is_empty() {
            return Err("destination folder unexpectedly matched notes before MoveFolder".into());
        }
        let pre_sel = engine
            .search(context.clone(), folder_query(&self.selective, "facet0000"))
            .await?;
        if pre_sel.hits.is_empty() {
            return Err("selective folder did not match notes before MoveFolder".into());
        }

        let inspection = MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Projection),
            budget: context.budget.clone(),
        };
        self.verify_folders(&inspection).await?;
        self.verify_canonical_corpus(&inspection).await?;
        let view = self.projection.snapshot();
        let all = view.notes.as_slice();
        let (selective_notes, broad_notes) = all.split_at(view.selective_notes);
        let empty = &all[..0];
        let (root, dest, corpus, selective) = (
            &self.root_folder,
            &self.destination,
            &self.corpus,
            &self.selective,
        );

        // Query the exact grants at each cut. The broad range follows the
        // ordinary folder, while the nested project's range stays independent.
        use Transition::{Mark, MoveCorpusTo};
        let checks = [
            (Mark(root, "home"), vec![(root, all), (dest, empty)]),
            (
                Mark(selective, "subset"),
                vec![(root, broad_notes), (selective, selective_notes)],
            ),
            (
                MoveCorpusTo(dest),
                vec![
                    (root, empty),
                    (dest, broad_notes),
                    (selective, selective_notes),
                ],
            ),
            (
                Mark(corpus, "corpus"),
                vec![
                    (dest, empty),
                    (corpus, broad_notes),
                    (selective, selective_notes),
                ],
            ),
            (
                MoveCorpusTo(root),
                vec![
                    (root, empty),
                    (dest, empty),
                    (corpus, broad_notes),
                    (selective, selective_notes),
                ],
            ),
        ];
        let mut destination_hits = 0;
        let mut pinned_queries = 0;
        let mut pinned_query_ms = Vec::new();
        let mut pinned_text_hits = 0;
        let mut pinned_text_query_ms = Vec::new();
        for (index, (step, pins)) in checks.into_iter().enumerate() {
            let seq = self
                .apply_transition(&context, step, index as u8 + 1)
                .await?;
            self.await_search(&layout, &initial, seq).await?;
            self.verify_folders(&inspection).await?;
            for (project, expected) in pins {
                let started = std::time::Instant::now();
                self.verify_pin(&engine, &context, project, expected)
                    .await?;
                pinned_query_ms.push(started.elapsed().as_secs_f64() * 1_000.0);
                pinned_queries += 1;

                let text_started = std::time::Instant::now();
                let hits = self
                    .verify_pin_text(&engine, &context, project, expected)
                    .await?;
                pinned_text_query_ms.push(text_started.elapsed().as_secs_f64() * 1_000.0);
                pinned_text_hits += hits;
            }
            if let MoveCorpusTo(parent) = step {
                // A Space-wide folder search still includes nested projects.
                let post_dest = engine
                    .search(context.clone(), folder_query(dest, "facet0000"))
                    .await?;
                let post_sel = engine
                    .search(context.clone(), folder_query(selective, "facet0000"))
                    .await?;
                if post_sel.hits.is_empty() {
                    return Err("nested project lost its own hits after MoveFolder".into());
                }
                if parent == dest {
                    let browse = engine
                        .search(context.clone(), folder_query(dest, ""))
                        .await?;
                    if post_dest.hits.is_empty()
                        || browse.hits.first().is_none_or(|hit| {
                            hit.card.document.provenance().reference().note_id != selective_notes[0]
                        })
                    {
                        return Err("destination search missed the nested project".into());
                    }
                    destination_hits = post_dest.hits.len();
                } else if !post_dest.hits.is_empty() {
                    return Err("old destination retained moved project hits".into());
                }
            }
        }

        engine.shutdown().await;
        self.verify_canonical_corpus(&inspection).await?;
        if lexical_before != contents(&tantivy)? || vectors_before != contents(&vectors)? {
            return Err("marking or moving projects rewrote search data".into());
        }
        Ok(ProjectChecks {
            tantivy_docs_written: engine.lexical_additions_for_test(),
            unchanged_lexical_files: lexical_before.len(),
            unchanged_vector_files: vectors_before.len(),
            destination_hits,
            pinned_queries,
            pinned_query_ms,
            pinned_text_hits,
            pinned_text_query_ms,
        })
    }

    async fn verify_pin_text(
        &self,
        engine: &SearchEngine,
        ctx: &SpaceContext,
        folder: &FolderId,
        expected: &[NoteId],
    ) -> Result<usize, Box<dyn Error>> {
        let project = FolderRef {
            space_id: ctx.scope().space_id.clone(),
            folder_id: folder.clone(),
        };
        let result = engine
            .search(
                ctx.clone().restrict_to_project(&project)?,
                folder_query(folder, "facet0000"),
            )
            .await?;
        if result.cut.projected_seq != self.projection.cut().projected_seq {
            return Err(format!(
                "stale pinned text search cut for {folder}: {}",
                result.cut.projected_seq.get()
            )
            .into());
        }
        if result.degraded.is_some() {
            return Err(format!(
                "pinned text search degraded for {folder}: {:?}",
                result.degraded
            )
            .into());
        }
        if expected.is_empty() != result.hits.is_empty() {
            return Err(format!(
                "pinned project {folder} text hit mismatch (expected_empty={}, actual_hits={}) at cut {}",
                expected.is_empty(),
                result.hits.len(),
                result.cut.projected_seq.get()
            )
            .into());
        }
        for hit in &result.hits {
            let meta = hit.card.document.provenance();
            if !meta.in_project(&project) {
                return Err(format!(
                    "pinned text search leaked note {} outside project {folder}",
                    meta.reference().note_id
                )
                .into());
            }
        }
        Ok(result.hits.len())
    }

    async fn verify_pin(
        &self,
        engine: &SearchEngine,
        ctx: &SpaceContext,
        folder: &FolderId,
        expected: &[NoteId],
    ) -> Result<(), Box<dyn Error>> {
        let project = FolderRef {
            space_id: ctx.scope().space_id.clone(),
            folder_id: folder.clone(),
        };
        // Blank browse is ordered by note ID and has no vector perturbation.
        let query = folder_query(folder, "");
        let limit = usize::from(query.top_k.get());
        let result = engine
            .search(ctx.clone().restrict_to_project(&project)?, query)
            .await?;
        let expected = &expected[..expected.len().min(limit)];
        if result.cut.projected_seq != self.projection.cut().projected_seq
            || result.hits.len() != expected.len()
            || !result.hits.iter().zip(expected).all(|(hit, id)| {
                let meta = hit.card.document.provenance();
                &meta.reference().note_id == id && meta.in_project(&project)
            })
        {
            return Err(format!(
                "invalid pinned search for {folder} at cut {}",
                result.cut.projected_seq.get()
            )
            .into());
        }
        Ok(())
    }

    async fn apply_transition(
        &self,
        ctx: &SpaceContext,
        step: Transition<'_>,
        key: u8,
    ) -> Result<SpaceSeq, Box<dyn Error>> {
        let folder = match step {
            Transition::Mark(folder, _) => folder,
            Transition::MoveCorpusTo(_) => &self.corpus,
        };
        let snapshot = self
            .store
            .resolve_folder_path(ctx.clone(), Some(folder.clone()), String::new())
            .await?
            .ok_or("missing source folder")?;
        let identity = CommandIdentity {
            scope: ctx.scope().clone(),
            actor: self.owner.clone(),
            key: CommandKey::from_bytes([key; 16]),
            hash: ContentDigest::from_bytes([key; 32]),
        };
        let preconditions = Preconditions {
            revision: Some(snapshot.revision),
            ..Default::default()
        };
        let committed = match step {
            Transition::Mark(_, slug) => {
                self.store
                    .mark_project(
                        ctx.clone(),
                        Mutation {
                            identity,
                            preconditions,
                            input: MarkProject {
                                folder: folder.clone(),
                                project_slug: slug.to_owned(),
                                display_name: None,
                            },
                        },
                    )
                    .await?
            }
            Transition::MoveCorpusTo(parent) => self
                .store
                .move_folder(
                    ctx.clone(),
                    Mutation {
                        identity,
                        preconditions,
                        input: MoveFolder {
                            folder: folder.clone(),
                            new_parent: Some(parent.clone()),
                        },
                    },
                )
                .await?
                .into_applied()
                .ok_or_else(|| "expected move_folder to apply".to_owned())?,
        };
        let seq = committed.receipt.seq();
        let mut view = self.projection.view.write().unwrap();
        match step {
            Transition::Mark(id, _) => {
                view.projects.insert(id.clone());
            }
            Transition::MoveCorpusTo(parent) => {
                view.parents
                    .insert(self.corpus.clone(), Some(parent.clone()));
            }
        }
        view.cut.canonical_seq = seq;
        view.cut.projected_seq = seq;
        Ok(seq)
    }

    async fn await_search(
        &self,
        layout: &SearchLayout,
        initial: &SearchManifest,
        seq: SpaceSeq,
    ) -> Result<(), Box<dyn Error>> {
        let scope = &initial.scope;
        let after = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if self
                    .store
                    .min_consumer_watermark(&scope.space_id, &scope.incarnation)
                    .is_some_and(|watermark| watermark >= seq)
                    && let Some(manifest) = layout.search_manifest()?
                    && manifest.tantivy_seq == seq
                {
                    return Ok::<_, notarium_search::layout::LayoutError>(manifest);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        if after.tantivy_commit != initial.tantivy_commit
            || after.active_index_dir != initial.active_index_dir
        {
            return Err(format!("search rewrote the index at cut {}", seq.get()).into());
        }
        Ok(())
    }

    async fn verify_folders(&self, ctx: &MaintenanceContext) -> Result<(), Box<dyn Error>> {
        let view = self.projection.snapshot();
        let scope = &view.cut.scope;
        let cutoff = view.cut.projected_seq;
        let limit = PageLimit::new(50)?;
        let folders = self
            .store
            .read_projection_folders_page(ctx, scope, cutoff, None, limit)
            .await
            .map_err(|error| {
                format!(
                    "canonical folder page at cut {}, first page: {error:?}",
                    cutoff.get()
                )
            })?;
        if folders.next.is_some() || folders.rows.len() != view.parents.len() {
            return Err(
                format!("unexpected canonical folder count at cut {}", cutoff.get()).into(),
            );
        }
        for ((id, parent), row) in view.parents.iter().zip(folders.rows) {
            let folder = row.metadata;
            if id != &folder.folder_id
                || parent != &folder.parent_folder_id
                || folder.is_root != (id == &self.root_folder)
                || folder.is_project != view.projects.contains(id)
                || folder.lifecycle != Lifecycle::Active
            {
                return Err(format!(
                    "canonical folder {id} has unexpected placement or state at cut {}",
                    cutoff.get()
                )
                .into());
            }
        }
        Ok(())
    }

    async fn verify_canonical_corpus(
        &self,
        ctx: &MaintenanceContext,
    ) -> Result<(), Box<dyn Error>> {
        let cut = self.projection.cut();
        let scope = &cut.scope;
        let cutoff = cut.projected_seq;
        eprintln!("Verifying canonical corpus at cut {}", cutoff.get());
        let notes = self.projection.notes();
        let limit = PageLimit::new(50)?;
        let mut after: Option<NoteId> = None;
        let mut seen = 0;
        loop {
            let page = self
                .store
                .read_projection_notes_page(ctx, scope, cutoff, after.clone(), limit)
                .await
                .map_err(|error| {
                    let cursor = after.as_ref().map_or("<start>", NoteId::as_str);
                    format!(
                        "canonical note page at cut {}, after {cursor}, with {seen} notes verified: {error:?}",
                        cutoff.get()
                    )
                })?;
            for row in page.rows {
                let meta = &row.metadata;
                let parent = if seen as u64 * u64::from(super::CHUNKS)
                    < notarium_search::vector::EXACT_SCAN_LIMIT
                {
                    &self.selective
                } else {
                    &self.broad
                };
                if notes.get(seen) != Some(&meta.note_id)
                    || self.revisions.get(seen) != Some(&row.revision_id)
                    || &meta.parent_folder_id != parent
                    || meta.doc_class != DocClass::UserDoc
                    || meta.lifecycle != Lifecycle::Active
                {
                    return Err(format!(
                        "canonical note {} at ordinal {seen} disagrees with the fixture at cut {}",
                        meta.note_id,
                        cutoff.get()
                    )
                    .into());
                }
                seen += 1;
            }
            let Some(next) = page.next else { break };
            if after.as_ref().is_some_and(|prior| &next <= prior) {
                return Err(format!(
                    "canonical note cursor failed to advance at {} at cut {}",
                    next,
                    cutoff.get()
                )
                .into());
            }
            after = Some(next);
        }
        if seen != notes.len() {
            return Err(format!(
                "saw {seen} canonical notes at cut {}, expected {}",
                cutoff.get(),
                notes.len()
            )
            .into());
        }
        Ok(())
    }

    pub async fn shutdown(self) -> Result<(), Box<dyn Error>> {
        self.runtime.shutdown().await?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct ProjectionSnapshot {
    pub cut: SnapshotCut,
    pub notes: Arc<Vec<NoteId>>,
    selective_notes: usize,
    selective: FolderId,
    broad: FolderId,
    projects: BTreeSet<FolderId>,
    pin: Option<FolderId>,
    parents: BTreeMap<FolderId, Option<FolderId>>,
    lookups: Arc<AtomicUsize>,
}

impl ProjectionSnapshot {
    fn ancestors<'a>(&'a self, folder: &'a FolderId) -> impl Iterator<Item = &'a FolderId> {
        std::iter::successors(Some(folder), |id| {
            self.parents.get(*id).and_then(Option::as_ref)
        })
    }

    fn project(&self, folder: &FolderId) -> Option<&FolderId> {
        self.ancestors(folder).find_map(|id| self.projects.get(id))
    }

    fn visible(&self, folder: &FolderId) -> bool {
        self.parents.contains_key(folder)
            && self
                .pin
                .as_ref()
                .is_none_or(|pin| self.project(folder) == Some(pin))
    }

    fn require_visible(&self, folder: &FolderId) -> DomainResult<()> {
        if self.visible(folder) {
            Ok(())
        } else {
            Err(DomainError::ResourceNotFound)
        }
    }

    fn in_folder(&self, member: &FolderId, folder: &FolderId) -> bool {
        self.visible(member) && self.ancestors(member).any(|ancestor| ancestor == folder)
    }

    fn subtree(&self, folder: &FolderId) -> DomainResult<std::ops::Range<u32>> {
        self.require_visible(folder)?;
        let total = self.notes.len() as u32;
        let split = self.selective_notes as u32;
        Ok(
            match (
                self.in_folder(&self.selective, folder),
                self.in_folder(&self.broad, folder),
            ) {
                (true, true) => 0..total,
                (true, false) => 0..split,
                (false, true) => split..total,
                (false, false) => 0..0,
            },
        )
    }

    fn visible_note(&self, slot: usize, pin: Option<&FolderId>) -> Option<&NoteId> {
        let note = self.notes.get(slot)?;
        let folder = if slot < self.selective_notes {
            &self.selective
        } else {
            &self.broad
        };
        pin.is_none_or(|id| self.project(folder) == Some(id))
            .then_some(note)
    }

    fn visible_slot(&self, note: &NoteId, pin: Option<&FolderId>) -> Option<u32> {
        let hex = note.as_str().strip_prefix(NoteId::PREFIX)?;
        let slot = u32::from_str_radix(hex, 16).ok()?.checked_sub(1)?;
        (self.visible_note(slot as usize, pin) == Some(note)).then_some(slot)
    }
}

impl StructuralSnapshot for ProjectionSnapshot {
    fn cut(&self) -> &SnapshotCut {
        &self.cut
    }

    fn lookup(&self, note: &NoteId) -> DomainResult<Option<DenseNodeId>> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        Ok(self
            .visible_slot(note, self.pin.as_ref())
            .map(|slot| DenseNodeId::new(self.cut.generation, slot)))
    }

    fn note_id(&self, node: DenseNodeId) -> DomainResult<NoteId> {
        self.visible_note(node.index(self.cut.generation)? as usize, self.pin.as_ref())
            .cloned()
            .ok_or(DomainError::ResourceNotFound)
    }

    fn doc_class(&self, node: DenseNodeId) -> DomainResult<DocClass> {
        self.visible_note(node.index(self.cut.generation)? as usize, self.pin.as_ref())
            .ok_or(DomainError::ResourceNotFound)?;
        Ok(DocClass::UserDoc)
    }

    fn folder_subtree<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, DenseNodeIter<'a>> {
        Box::pin(async move {
            Ok(DenseNodeIter::from_iter(
                self.cut.generation,
                self.subtree(folder)?,
            ))
        })
    }

    fn folder_subtree_set<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, DenseNodeSet> {
        Box::pin(async move {
            let range = self.subtree(folder)?;
            let mut bitmap = croaring::Bitmap::new();
            if !range.is_empty() {
                bitmap.add_range(range);
            }
            Ok(DenseNodeSet::PortableRoaring {
                generation: self.cut.generation,
                bytes: bitmap.serialize::<croaring::Portable>(),
            })
        })
    }

    fn folder_descendants<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, Vec<FolderId>> {
        Box::pin(async move {
            self.require_visible(folder)?;
            Ok(std::iter::once(folder)
                .chain(
                    self.parents.keys().filter(|candidate| {
                        *candidate != folder && self.in_folder(candidate, folder)
                    }),
                )
                .cloned()
                .collect())
        })
    }

    fn enclosing_project<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, Option<FolderId>> {
        Box::pin(async move {
            self.require_visible(folder)?;
            Ok(self.project(folder).cloned())
        })
    }

    fn validate_filter<'a>(&'a self, filter: &'a FieldFilterAstV1) -> PortFuture<'a, ()> {
        Box::pin(async move {
            filter.validate_declared(&std::collections::BTreeMap::new())?;
            if !matches!(&filter.predicate, Predicate::All(items) if items.is_empty()) {
                return Err(unavailable().into());
            }
            Ok(())
        })
    }

    fn filter_notes<'a>(
        &'a self,
        filter: &'a FieldFilterAstV1,
    ) -> PortFuture<'a, Option<DenseNodeIter<'a>>> {
        Box::pin(async move {
            if !matches!(&filter.predicate, Predicate::All(items) if items.is_empty()) {
                return Err(unavailable().into());
            }
            match &self.pin {
                Some(pin) => self.folder_subtree(pin).await.map(Some),
                None => Ok(None),
            }
        })
    }

    fn filter_note_set<'a>(
        &'a self,
        filter: &'a FieldFilterAstV1,
        _exclude_space_service: bool,
    ) -> PortFuture<'a, Option<DenseNodeSet>> {
        Box::pin(async move {
            // Both scale corpora contain only ordinary UserDocs.
            if !matches!(&filter.predicate, Predicate::All(items) if items.is_empty()) {
                return Err(unavailable().into());
            }
            match &self.pin {
                Some(pin) => self.folder_subtree_set(pin).await.map(Some),
                None => Ok(None),
            }
        })
    }

    fn outgoing(&self, _: DenseNodeId) -> DomainResult<DenseNodeIter<'_>> {
        Err(unavailable())
    }

    fn incoming(&self, _: DenseNodeId) -> DomainResult<DenseNodeIter<'_>> {
        Err(unavailable())
    }
}

pub struct Projection {
    store: Arc<CanonicalStore>,
    view: RwLock<ProjectionSnapshot>,
}

impl Projection {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<CanonicalStore>,
        cut: SnapshotCut,
        notes: Vec<NoteId>,
        selective_notes: usize,
        selective: FolderId,
        broad: FolderId,
        projects: BTreeSet<FolderId>,
        parents: BTreeMap<FolderId, Option<FolderId>>,
    ) -> Self {
        Self {
            store,
            view: RwLock::new(ProjectionSnapshot {
                cut,
                notes: Arc::new(notes),
                selective_notes,
                selective,
                broad,
                projects,
                pin: None,
                parents,
                lookups: Arc::new(AtomicUsize::new(0)),
            }),
        }
    }

    pub fn single_folder(
        store: Arc<CanonicalStore>,
        cut: SnapshotCut,
        root: FolderId,
        notes: Vec<NoteId>,
    ) -> Self {
        let count = notes.len();
        Self::new(
            store,
            cut,
            notes,
            count,
            root.clone(),
            root.clone(),
            BTreeSet::new(),
            BTreeMap::from([(root, None)]),
        )
    }

    pub fn snapshot(&self) -> ProjectionSnapshot {
        self.view.read().unwrap().clone()
    }

    pub fn cut(&self) -> SnapshotCut {
        self.view.read().unwrap().cut.clone()
    }

    pub fn notes(&self) -> Arc<Vec<NoteId>> {
        self.view.read().unwrap().notes.clone()
    }

    pub fn reset_lookups(&self) {
        self.view
            .read()
            .unwrap()
            .lookups
            .store(0, Ordering::Relaxed);
    }

    pub fn lookups(&self) -> usize {
        self.view.read().unwrap().lookups.load(Ordering::Relaxed)
    }
}

impl StructuralReadPort for Projection {
    fn acquire_snapshot(
        &self,
        ctx: SpaceContext,
        _: CausalBasis,
    ) -> PortFuture<'_, Box<dyn StructuralSnapshot>> {
        Box::pin(async move {
            let mut view = self.snapshot();
            ctx.check_current(&view.cut.scope)?;
            view.pin = ctx
                .auth()
                .spaces()
                .get(&view.cut.scope.space_id)
                .ok_or(DomainError::ResourceNotFound)?
                .project_root
                .clone();
            Ok(Box::new(view) as Box<dyn StructuralSnapshot>)
        })
    }

    fn filter_live_visible<'a>(
        &'a self,
        ctx: &'a SpaceContext,
        notes: &'a [NoteId],
        placement: notarium_core::ports::NotePlacementFilter<'a>,
    ) -> PortFuture<'a, Vec<bool>> {
        Box::pin(async move {
            let view = self.view.read().unwrap();
            ctx.check_current(&view.cut.scope)?;
            let grant = ctx.auth().spaces().get(&view.cut.scope.space_id);
            Ok(notes
                .iter()
                .map(|note| {
                    grant
                        .and_then(|grant| view.visible_slot(note, grant.project_root.as_ref()))
                        .is_some_and(|slot| {
                            let parent = if (slot as usize) < view.selective_notes {
                                &view.selective
                            } else {
                                &view.broad
                            };
                            placement
                                .folder
                                .is_none_or(|folder| view.in_folder(parent, folder))
                        })
                })
                .collect())
        })
    }

    fn hydrate(
        &self,
        ctx: SpaceContext,
        cut: SnapshotCut,
        notes: Vec<NoteId>,
    ) -> PortFuture<'_, Vec<Option<NoteCard>>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(notes.len());
            let mut offset = 0usize;
            while offset < notes.len() {
                let chunk = SearchCarrierReadPort::read_note_documents_at_cutoff(
                    &*self.store,
                    ServiceAuthority::admit(ServicePurpose::Search),
                    ctx.budget.clone(),
                    cut.scope.clone(),
                    cut.projected_seq,
                    notes[offset..].to_vec(),
                )
                .await?;
                if chunk.is_empty() {
                    break;
                }
                offset += chunk.len();
                out.extend(chunk.into_iter().map(|(_, row)| {
                    let row = row?;
                    let document =
                        ClassEgressFence::search_metadata(row.document.metadata(), ctx.auth())
                            .ok()?;
                    Some(NoteCard {
                        document,
                        title: row.title,
                        path: String::new(),
                        preview: String::new(),
                    })
                }));
            }
            Ok(out)
        })
    }
}

fn unavailable() -> DomainError {
    DomainError::validation(ValidationReason::NotReady)
}

#[derive(Eq, PartialEq)]
struct FileWitness {
    digest: blake3::Hash,
    modified: SystemTime,
    #[cfg(unix)]
    inode: u64,
}

fn contents(root: &Path) -> io::Result<BTreeMap<PathBuf, FileWitness>> {
    let mut hashes = BTreeMap::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                directories.push(path);
                continue;
            }
            if path
                .extension()
                .is_some_and(|extension| extension == "lock")
            {
                continue;
            }
            let mut input = fs::File::open(&path)?;
            let metadata = input.metadata()?;
            let mut hash = blake3::Hasher::new();
            io::copy(&mut input, &mut hash)?;
            hashes.insert(
                path,
                FileWitness {
                    digest: hash.finalize(),
                    modified: metadata.modified()?,
                    #[cfg(unix)]
                    inode: std::os::unix::fs::MetadataExt::ino(&metadata),
                },
            );
        }
    }
    Ok(hashes)
}

pub struct PeakDisk {
    root: PathBuf,
    peak: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    sampler: Option<JoinHandle<()>>,
}

impl PeakDisk {
    pub const INTERVAL_MS: u64 = 100;
    pub fn start(root: &Path) -> Self {
        let root = root.join("v1/search");
        let peak = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let sampler = std::thread::spawn({
            let (root, peak, stop) = (root.clone(), peak.clone(), stop.clone());
            move || {
                while !stop.load(Ordering::Acquire) {
                    peak.fetch_max(size(&root, &mut Default::default()), Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(Self::INTERVAL_MS));
                }
            }
        });
        Self {
            root,
            peak,
            stop,
            sampler: Some(sampler),
        }
    }

    pub fn finish(mut self) -> u64 {
        self.close();
        self.peak
            .load(Ordering::Relaxed)
            .max(size(&self.root, &mut Default::default()))
    }

    fn close(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(sampler) = self.sampler.take() {
            let _ = sampler.join();
        }
    }
}

impl Drop for PeakDisk {
    fn drop(&mut self) {
        self.close();
    }
}

fn size(path: &Path, seen: &mut std::collections::HashSet<(u64, u64)>) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_dir() {
        return fs::read_dir(path)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| size(&entry.path(), seen))
            .sum();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if seen.insert((meta.dev(), meta.ino())) {
            meta.blocks() * 512
        } else {
            0
        }
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}
