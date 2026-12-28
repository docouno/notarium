//! One set of stable note identities for live reads and offline recovery.
use super::{runtime_ability_cases::identity, *};
use notarium_canonical::codec;
use notarium_core::{
    auth::SpaceKind,
    classes::DocClass,
    model::{FolderRef, HistoryScope},
    receipt::MutationReceiptToken,
};

pub(super) struct ProjectTree {
    pub root: FolderRef,
    pub team: FolderRef,
    pub docs: FolderRef,
    pub other: FolderRef,
    pub duplicate: FolderRef,
    pub loose: FolderRef,
    pub box_folder: FolderRef,
    /// Ordered like `projects()`, followed by the ordinary Loose folder.
    pub notes: [NoteId; 6],
    pub covers: [NoteId; 6],
}

pub(super) async fn shared_history(fixture: &RuntimeFixture) -> HistoryScope {
    fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: identity(fixture, &fixture.human, 9).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([9; 16]),
                    kind: SpaceKind::Shared,
                    name: "Team workspace".into(),
                },
            },
        )
        .await
        .unwrap()
        .value
        .history
}

async fn current_owner(control: &ControlService) -> notarium_core::auth::EngineAuthContext {
    control
        .trusted_none(
            PerimeterAttestation::attest_checked()
                .with_human_management()
                .with_ability_write(),
            budget(),
        )
        .await
        .unwrap()
}

pub(super) async fn owner(control: &ControlService, scope: HistoryScope) -> SpaceContext {
    SpaceContext::new(current_owner(control).await, scope, budget()).unwrap()
}

pub(super) async fn issue_reader(fixture: &RuntimeFixture, tree: &ProjectTree) -> IssuedPat {
    // The original owner context predates the new Shared Space grant.
    let human = AccountContext::new(current_owner(&fixture.control).await, budget());
    fixture
        .control
        .create_pat(
            human.clone(),
            CreatePat {
                name: format!("Reader {}", tree.root.space_id.as_str()),
                scope: BearerScope::Read,
                ability_write: false,
                selected_spaces: Some(vec![tree.root.space_id.clone()]),
                expires_at_ms: None,
                expected: identity(fixture, &human, 10).await.expected,
            },
        )
        .await
        .unwrap()
        .value
}

pub(super) fn mutation<T>(ctx: &SpaceContext, input: T) -> Mutation<T> {
    Mutation {
        identity: CommandIdentity {
            scope: ctx.scope().clone(),
            actor: ctx.auth().principal().clone(),
            key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
            hash: ContentDigest::from_bytes([0; 32]),
        },
        preconditions: Preconditions::default(),
        input,
    }
}

pub(super) async fn change<T>(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    folder: &FolderRef,
    input: T,
) -> Mutation<T> {
    let current = store
        .resolve_folder_path(ctx.clone(), Some(folder.folder_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&current.reference, folder);
    let mut request = mutation(ctx, input);
    request.preconditions.revision = Some(current.revision);
    request
}

impl ProjectTree {
    pub fn projects(&self) -> [&FolderRef; 5] {
        [
            &self.root,
            &self.team,
            &self.docs,
            &self.other,
            &self.duplicate,
        ]
    }

    pub async fn create(store: &CanonicalStore, ctx: &SpaceContext) -> Self {
        let space = store.read_space(&ctx.scope().space_id).await.unwrap();
        let base = match space.space.kind {
            SpaceKind::Personal => 161,
            SpaceKind::Shared => 181,
            SpaceKind::Instance => unreachable!("Instance has no projects"),
        };
        let ensure = |path: &str| {
            store.ensure_folder_path(
                ctx.clone(),
                mutation(
                    ctx,
                    EnsureFolderPath {
                        base: None,
                        path: path.into(),
                    },
                ),
            )
        };
        let tree = Self {
            root: ensure("").await.unwrap().folder,
            team: ensure("Team").await.unwrap().folder,
            docs: ensure("Team/Docs").await.unwrap().folder,
            other: ensure("Other").await.unwrap().folder,
            duplicate: ensure("Other/Docs").await.unwrap().folder,
            loose: ensure("Team/Loose").await.unwrap().folder,
            box_folder: ensure("Other/Box").await.unwrap().folder,
            notes: std::array::from_fn(|i| NoteId::from_bytes([base + i as u8; 16])),
            covers: std::array::from_fn(|i| NoteId::from_bytes([base + 10 + i as u8; 16])),
        };
        let names = ["root", "team", "docs", "other", "duplicate", "loose"];
        for (i, folder) in tree.projects().into_iter().chain([&tree.loose]).enumerate() {
            let name = names[i];
            for (note, slug, title, tag, body) in [
                (&tree.notes[i], "guide", "Guide", "topic", "Unicornword"),
                (&tree.covers[i], "index", "Cover", "cover", "Coverword"),
            ] {
                let input = CreateNote {
                    note: note.clone(),
                    parent: Some(folder.folder_id.clone()),
                    slug: slug.into(),
                    class: DocClass::UserDoc,
                    carrier: format!(
                        "---\ntitle: {title} {name}\ntags: [{tag}-{name}]\n---\n{body} {name} field notes.\n"
                    ),
                    folder_page: slug == "index",
                };
                store
                    .create_note(ctx.clone(), mutation(ctx, input))
                    .await
                    .unwrap();
            }
        }

        // Mark existing folders from the leaves up. None of the notes, including
        // covers, gets a new revision to record these structural transitions.
        for (folder, slug) in [
            (&tree.docs, "team-docs"),
            (&tree.duplicate, "other-docs"),
            (&tree.team, "team"),
            (&tree.other, "other"),
            (&tree.root, "home"),
        ] {
            let input = MarkProject {
                folder: folder.folder_id.clone(),
                project_slug: slug.into(),
                display_name: (folder == &tree.root).then(|| "Home".into()),
            };
            let request = change(store, ctx, folder, input).await;
            let result = store.mark_project(ctx.clone(), request).await.unwrap();
            assert_eq!(&result.value.folder, folder);
        }
        tree
    }

    pub async fn archive_team(
        &self,
        store: &CanonicalStore,
        ctx: &SpaceContext,
        archived: bool,
    ) -> MutationReceiptToken {
        let input = SetProjectArchived {
            folder: self.team.folder_id.clone(),
            archived,
        };
        let request = change(store, ctx, &self.team, input).await;
        store
            .set_project_archived(ctx.clone(), request)
            .await
            .unwrap()
            .receipt
    }

    pub async fn move_docs(&self, store: &CanonicalStore, ctx: &SpaceContext) {
        Self::move_under(store, ctx, &self.docs, &self.box_folder).await;
    }

    pub async fn move_loose(&self, store: &CanonicalStore, ctx: &SpaceContext) {
        Self::move_under(store, ctx, &self.loose, &self.other).await;
    }

    async fn move_under(
        store: &CanonicalStore,
        ctx: &SpaceContext,
        folder: &FolderRef,
        parent: &FolderRef,
    ) {
        let input = MoveFolder {
            folder: folder.folder_id.clone(),
            new_parent: Some(parent.folder_id.clone()),
        };
        let request = change(store, ctx, folder, input).await;
        let moved = store.move_folder(ctx.clone(), request).await.unwrap();
        assert_eq!(&moved.value().folder, folder);
    }
}
