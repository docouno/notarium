//! Additional storage checks for the folder-move workload.

use super::*;
use notarium_canonical::{SpaceRecord, domain::folders::measurements::Guard};
use notarium_core::{
    auth::Cap,
    model::FolderRef,
    ports::{ControlCatalogPort, FolderWriteCheck, MarkProject},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Topology {
    #[default]
    Plain,
    BranchWithProject,
    NestedProject,
}

impl Topology {
    pub(super) const ALL: [Self; 3] = [Self::Plain, Self::BranchWithProject, Self::NestedProject];
}

#[derive(Default)]
pub(super) struct FolderSamples {
    moves: Vec<u64>,
    folders: Vec<u64>,
    classes: Vec<u64>,
    separate_depth_queries: u64,
}

fn take_checks() -> [(u64, u64); 3] {
    [Guard::Folders, Guard::Classes, Guard::Depth].map(Guard::take)
}

impl FolderSamples {
    pub(super) fn record(&mut self, elapsed_ns: u64, nested: bool) -> Result<(), String> {
        let [(folders, folder_ns), (classes, class_ns), (depth, _)] = take_checks();
        self.separate_depth_queries += depth;
        // Height comes from the same query as locks and project boundaries.
        // Only the plain owner lacks AbilityWrite and needs a class check.
        if folders != 1 || classes != u64::from(!nested) || depth != 0 {
            return Err(format!(
                "unexpected subtree query counts: folders={folders}, classes={classes}, depth={depth}"
            ));
        }
        self.moves.push(elapsed_ns);
        self.folders.push(folder_ns);
        if classes > 0 {
            self.classes.push(class_ns);
        }
        Ok(())
    }

    pub(super) fn report(self, metrics: &mut FolderMoveMetrics) {
        let distribution = |ns: Vec<u64>| (!ns.is_empty()).then(|| compute_percentiles_from_ns(ns));
        metrics.moves_executed = self.moves.len();
        metrics.latency = distribution(self.moves);
        metrics.folder_checks = distribution(self.folders);
        metrics.note_class_checks = distribution(self.classes);
        metrics.separate_depth_queries = self.separate_depth_queries;
    }
}

async fn revision(
    store: &CanonicalStore,
    ctx: SpaceContext,
    folder: &FolderId,
) -> Result<RevisionId, MoveFailure> {
    store
        .resolve_folder_path(ctx, Some(folder.clone()), String::new())
        .await
        .map_err(|err| MoveFailure::port("read_folder_revision", None, None, err))?
        .map(|snapshot| snapshot.revision)
        .ok_or_else(|| MoveFailure::new("missing_folder", None, None, folder.to_string()))
}

pub(super) async fn mark(
    store: &CanonicalStore,
    auth: &EngineAuthContext,
    scope: &HistoryScope,
    folder: &FolderId,
    slug: &str,
) -> Result<(SpaceSeq, f64), MoveFailure> {
    let mut request = next_mutation(
        scope,
        auth.principal(),
        MarkProject {
            folder: folder.clone(),
            project_slug: slug.to_owned(),
            display_name: None,
        },
    );
    request.preconditions.revision =
        Some(revision(store, fast_space_ctx(auth, scope), folder).await?);
    let ctx = fast_space_ctx(auth, scope);
    take_checks();
    let start = Instant::now();
    let result = store
        .mark_project(ctx, request)
        .await
        .map_err(|err| MoveFailure::port("mark_project", None, None, err))?;
    let elapsed_us = start.elapsed().as_secs_f64() * 1_000_000.0;
    let seq = result.receipt.seq();
    let [(folders, _), (classes, _), (depth, _)] = take_checks();
    if (folders, classes, depth) != (1, 0, 0) {
        return Err(MoveFailure::new(
            "verify_mark_queries",
            None,
            Some(seq),
            format!(
                "unexpected subtree query counts: folders={folders}, classes={classes}, depth={depth}"
            ),
        ));
    }
    let current = store
        .project_by_slug(fast_space_ctx(auth, scope), slug.to_owned())
        .await
        .map_err(|err| MoveFailure::port("read_marked_project", None, Some(seq), err))?;
    if result.replayed
        || result.receipt.scope() != scope
        || &current.folder.folder_id != folder
        || current.folder != result.value.folder
        || current.revision != result.value.revision
    {
        return Err(MoveFailure::new(
            "mark_receipt",
            None,
            Some(seq),
            folder.to_string(),
        ));
    }
    Ok((seq, elapsed_us))
}

/// Exercise the other side of the class-scan shortcut independently of
/// AbilityWrite. No permission is missing for any actual note in this fixture.
pub(super) async fn check_restricted_grant(
    store: &CanonicalStore,
    space: &SpaceRecord,
    folder: &FolderId,
    metrics: &mut FolderMoveMetrics,
) -> Result<RevisionId, MoveFailure> {
    let auth = owner_auth(
        &space.scope,
        space.owner.clone(),
        BTreeSet::from([DocClass::UserDoc]),
        true,
    );
    let ctx = fast_space_ctx(&auth, &space.scope);
    let expected = revision(store, ctx.clone(), folder).await?;
    take_checks();
    store
        .authorize_folder_subtree_write(
            ctx,
            folder.clone(),
            FolderWriteCheck::Live(expected.clone()),
        )
        .await
        .map_err(|err| MoveFailure::port("restricted_class_probe", None, None, err))?;
    let [(folders, _), (classes, _), (depth, _)] = take_checks();
    metrics.restricted_class_probe_scans = classes;
    if !auth.has_cap(Cap::AbilityWrite) || (folders, classes, depth) != (1, 1, 0) {
        return Err(MoveFailure::new(
            "verify_restricted_class_probe",
            None,
            None,
            "expected one folder and one class query under a UserDoc-only write grant".into(),
        ));
    }
    Ok(expected)
}

const BODY: &str = "Before the move.\n";

pub(super) struct Probes {
    ordinary: NoteRevision,
    inner: NoteRevision,
    inner_project: Option<FolderId>,
}

impl Probes {
    pub(super) async fn seed(
        store: &CanonicalStore,
        space: &SpaceRecord,
        moving: &FolderId,
        children: &[FolderId],
        nested: bool,
    ) -> Result<Self, MoveFailure> {
        let mut notes = Vec::new();
        for (index, folder_id) in children[..2].iter().enumerate() {
            let slug = format!("sub-{index}");
            let project = nested && index == 1;
            store
                .create_folder(CreateFolderSpec {
                    scope: space.scope.clone(),
                    active_epoch: space.active_epoch,
                    folder_id: folder_id.clone(),
                    parent: Some(moving.clone()),
                    slug: slug.clone(),
                    display_name: format!("Sub {index}"),
                    is_project: project,
                    project_slug: project.then_some(slug),
                    actor: space.owner.clone(),
                    timestamp: None,
                })
                .await
                .map_err(|err| MoveFailure::port("seed_probe_folder", None, None, err))?;
            let request = next_mutation(
                &space.scope,
                &space.owner,
                CreateNote {
                    note: NoteId::from_bytes([0x7c + index as u8; 16]),
                    parent: Some(folder_id.clone()),
                    slug: format!("n-{index}"),
                    class: DocClass::UserDoc,
                    carrier: BODY.into(),
                    folder_page: false,
                },
            );
            let created = store
                .create_note(owner_ctx(&space.scope, space.owner.clone()), request)
                .await
                .map_err(|err| MoveFailure::port("seed_probe_note", None, None, err))?;
            notes.push(created.value);
        }
        // Seed one non-UserDoc note in the Space root (outside the moving
        // subtree) so `folder_classes` exercises a non-empty class filter
        // against real rows under the restricted UserDoc-only write grant.
        let memory_probe = next_mutation(
            &space.scope,
            &space.owner,
            CreateNote {
                note: NoteId::from_bytes([0x7e; 16]),
                parent: None,
                slug: "space-memory-probe".into(),
                class: DocClass::AgentMemory,
                carrier: "Space memory witness outside moved subtree.\n".into(),
                folder_page: false,
            },
        );
        store
            .create_note(owner_ctx(&space.scope, space.owner.clone()), memory_probe)
            .await
            .map_err(|err| MoveFailure::port("seed_non_user_doc_probe", None, None, err))?;
        let [ordinary, inner]: [NoteRevision; 2] = notes.try_into().expect("two probe notes");
        Ok(Self {
            ordinary,
            inner,
            inner_project: nested.then(|| children[1].clone()),
        })
    }

    pub(super) async fn verify(
        &self,
        store: &CanonicalStore,
        scope: &HistoryScope,
        owner: &EngineAuthContext,
        project: Option<&FolderId>,
        number: usize,
        receipt: SpaceSeq,
    ) -> Result<(), MoveFailure> {
        for (probe, expected) in [
            (&self.ordinary, project),
            (&self.inner, self.inner_project.as_ref()),
        ] {
            let reader = match expected {
                Some(id) => owner
                    .restrict_to_project(&FolderRef {
                        space_id: scope.space_id.clone(),
                        folder_id: id.clone(),
                    })
                    .map_err(|err| {
                        MoveFailure::port("pin_moved_note", Some(number), Some(receipt), err.into())
                    })?,
                None => owner.clone(),
            };
            let meta = store
                .get_note_metadata(
                    fast_space_ctx(&reader, scope),
                    GetNote {
                        note: probe.note.clone(),
                        revision: None,
                        causal: CausalBasis::Exact(ReceiptSet::default()),
                    },
                )
                .await
                .map_err(|err| {
                    MoveFailure::port("read_moved_note", Some(number), Some(receipt), err)
                })?;
            if meta.metadata.revision() != &probe.revision
                || meta
                    .provenance
                    .as_ref()
                    .is_none_or(|p| p.project.as_ref() != expected)
            {
                return Err(MoveFailure::new(
                    "verify_moved_note",
                    Some(number),
                    Some(receipt),
                    format!(
                        "expected unchanged revision and project {expected:?} for {}",
                        probe.note
                    ),
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn edit(
        &self,
        store: &CanonicalStore,
        scope: &HistoryScope,
        auth: &EngineAuthContext,
    ) -> Result<(), MoveFailure> {
        const AFTER: &str = "After the move.\n";
        let span = ByteSpan::new(0, BODY.len()).unwrap();
        let plan = notarium_syntax::patch::plan(
            BODY,
            span,
            vec![(CarrierEditOrigin::Body, span, AFTER.into())],
        )
        .unwrap();
        let mut request = next_mutation(
            scope,
            auth.principal(),
            EditNote {
                note: self.ordinary.note.clone(),
                plan,
            },
        );
        request.preconditions.revision = Some(self.ordinary.revision.clone());
        let edited = store
            .edit_note(fast_space_ctx(auth, scope), request)
            .await
            .map_err(|err| MoveFailure::port("edit_probe_note", None, None, err))?;
        let receipt = edited.receipt.seq();
        let current = store
            .get_note(
                fast_space_ctx(auth, scope),
                GetNote {
                    note: self.ordinary.note.clone(),
                    revision: None,
                    causal: CausalBasis::Exact(ReceiptSet::new([edited.receipt]).unwrap()),
                },
            )
            .await
            .map_err(|err| MoveFailure::port("read_edited_probe", None, Some(receipt), err))?;
        if edited.replayed
            || current.document.revision() != &edited.value.revision
            || current.document.revision() == &self.ordinary.revision
            || current.document.explicit_read(auth).ok() != Some(AFTER)
        {
            return Err(MoveFailure::new(
                "verify_edited_probe",
                None,
                Some(receipt),
                "text edit did not publish the expected new revision".into(),
            ));
        }
        Ok(())
    }
}
