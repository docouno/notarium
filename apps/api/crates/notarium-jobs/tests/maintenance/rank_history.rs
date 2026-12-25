use super::*;
use ability_history::{agent_context, mutation};
use notarium_core::value::ScalarValue;
use std::sync::Arc;

// Supply the two unranked cards at the creation cut. The canonical writer
// assigns both ranks and the rollback writer removes the run-created card.
struct UnrankedCards {
    cutoff: SpaceSeq,
    cards: [NoteRevision; 2],
}

impl BoardMutationFactsProvider for UnrankedCards {
    fn evaluate_move<'a>(
        &'a self,
        authority: &'a BoardPlannerAuthority,
        ctx: SpaceContext,
        _: Option<SpaceSeq>,
        intent: MoveBoardCard,
    ) -> PortFuture<'a, BoardMoveFacts> {
        Box::pin(async move {
            let rows = self
                .cards
                .iter()
                .map(|card| EvaluatedBoardRow {
                    note: card.note.clone(),
                    expected_note: card.revision.clone(),
                    expected_rank: RankExpectation::Absent,
                    base_order_binding: notarium_syntax::content_digest(card.note.as_str()),
                })
                .collect::<Vec<_>>();
            Ok(BoardMoveFacts::attest(
                authority,
                BoardMoveFactsSpec {
                    scope: ctx.scope().clone(),
                    cutoff: self.cutoff,
                    view: intent.view,
                    view_revision: intent.expected_view,
                    schema_revision: None,
                    descriptor_fingerprint: ContentDigest::from_bytes([0; 32]),
                    group_field: "status".into(),
                    group_field_kind: BoardGroupFieldKind::String,
                    before_placement: SemanticPlacement::InGroup {
                        group: intent.group.clone(),
                        predecessor: None,
                        successor: Some(rows[1].note.clone()),
                    },
                    base_order_binding: rows[0].base_order_binding,
                    groups: vec![EvaluatedBoardGroup {
                        group: intent.group,
                        rows,
                    }],
                    after_eligible_in_group: true,
                },
            ))
        })
    }
}

pub(super) struct Board {
    view: ViewRef,
    removed: NoteId,
    retained: NoteId,
    revision: RevisionId,
}

pub(super) async fn create(store: &CanonicalStore, ctx: &SpaceContext) -> Board {
    let note = async |author: &SpaceContext, slug: &str, carrier: String| {
        let input = CreateNote {
            folder_page: false,
            note: NoteId::from_bytes(codec::ordered_id_16().unwrap()),
            parent: None,
            slug: slug.into(),
            class: DocClass::UserDoc,
            carrier,
        };
        store
            .create_note(author.clone(), mutation(author, input))
            .await
            .unwrap()
            .value
    };
    let key = ViewKey::from_bytes([0x9a; 16]);
    let board = note(
        ctx,
        "status-board",
        format!(
            "```nota\nid: {key}\ntype: board\ngroup_by: status\nfilter: {{exists: status}}\n```\n"
        ),
    )
    .await;
    let view = ViewRef {
        note: board.note,
        key,
    };
    let (run, agent) = agent_context(ctx);
    let first = note(&agent, "first-card", "---\nstatus: todo\n---\nFirst".into()).await;
    let second = note(ctx, "second-card", "---\nstatus: todo\n---\nSecond".into()).await;
    let space = &ctx.scope().space_id;
    let binding = store
        .register_board_facts_provider(Arc::new(UnrankedCards {
            cutoff: store.read_space(space).await.unwrap().last_seq,
            cards: [first.clone(), second.clone()],
        }))
        .unwrap();
    let input = MoveBoardCard {
        view: view.clone(),
        note: first.note.clone(),
        group: GroupKey::Value(ScalarValue::String("todo".into())),
        before: None,
        after: None,
        fields: BTreeMap::new(),
        expected_note: first.revision,
        expected_view: board.revision,
        expected_rank: RankExpectation::Absent,
    };
    let moved = store
        .move_board_card(ctx.clone(), mutation(ctx, input))
        .await
        .unwrap();
    assert!(store.unregister_board_facts_provider(&binding));
    let ranks = store
        .inspect_view_overlays_for_test(space, &view)
        .await
        .unwrap();
    assert_eq!(ranks[&first.note].rank_rev_id, moved.value.rank_revision);
    assert!(ranks[&second.note].sort_rank_lexo < ranks[&first.note].sort_rank_lexo);
    let rollback = store
        .rollback_agent_run_by_id(ctx.clone(), mutation(ctx, run))
        .await
        .unwrap();
    assert_eq!(rollback.value.trashed[0].note, first.note);
    Board {
        view,
        removed: first.note,
        revision: ranks[&second.note].rank_rev_id.clone(),
        retained: second.note,
    }
}

impl Board {
    pub(super) async fn check(&self, store: &CanonicalStore, cut: &ChangeCursor) {
        let key = format!("{}:{}:{}", self.view.note, self.view.key, self.removed);
        let latest = store
            .read_entity_revision_at_cutoff(&cut.scope, "rank", &key, Some(cut.after))
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(latest.metadata.payload, codec::RevisionMetadataPayload::Rank(r) if r.removed)
        );
        let ranks = store
            .inspect_view_overlays_for_test(&cut.scope.space_id, &self.view)
            .await
            .unwrap();
        assert_eq!(ranks.len(), 1);
        assert_eq!(ranks[&self.retained].rank_rev_id, self.revision);
        let page = store
            .read_projection_overlays_page(
                &authority(ServicePurpose::Projection),
                &cut.scope,
                cut.after,
                None,
                PageLimit::new(2).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 1);
        assert_eq!(page.rows[0].metadata.target_note_id, self.retained);
        assert_eq!(page.rows[0].revision_id, self.revision);
    }
}
