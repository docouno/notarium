//! Command fingerprint helpers and confirmed chat-step proof binding.
use std::sync::Arc;

use notarium_core::{
    ids::{ContentDigest, FolderId, RevisionId},
    model::NoteRef,
    ports::{AbilityScope, ChatInputBody, ConfirmedChatStep, Preconditions, SpaceContext},
};

use super::replay::UnboundCommand;

#[derive(Clone, Debug)]
pub(super) struct ConfirmedCommandProof {
    pub(super) step: Arc<ConfirmedChatStep>,
    pub(super) kind: &'static str,
}

fn hash_parts(previous: ContentDigest, parts: &[&[u8]]) -> ContentDigest {
    let mut hash = blake3::Hasher::new_derive_key("notarium command predicates v2");
    hash.update(previous.as_bytes());
    for part in parts {
        hash.update(&(part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    ContentDigest::from_bytes(*hash.finalize().as_bytes())
}

pub(crate) fn chat_reference_digest(refs: &[NoteRef]) -> ContentDigest {
    let mut hash = blake3::Hasher::new_derive_key("notarium ordered chat references v2");
    for reference in refs {
        for id in [reference.space_id.as_str(), reference.note_id.as_str()] {
            hash.update(&(id.len() as u64).to_be_bytes());
            hash.update(id.as_bytes());
        }
    }
    ContentDigest::from_bytes(*hash.finalize().as_bytes())
}

impl UnboundCommand {
    pub(crate) fn with_confirmed_chat_step(
        mut self,
        ctx: &SpaceContext,
        kind: &'static str,
    ) -> Self {
        if let Some(step) = ctx.confirmed_chat_step() {
            let witness = step.witness();
            let mut hash = blake3::Hasher::new_derive_key("notarium command predicates v2");
            let push = |h: &mut blake3::Hasher, part: &[u8]| {
                h.update(&(part.len() as u64).to_be_bytes());
                h.update(part);
            };
            let push_confirmed_project =
                |h: &mut blake3::Hasher,
                 project: Option<&notarium_core::ports::ConfirmedProject>| {
                    match project {
                        None => push(h, &[0]),
                        Some(notarium_core::ports::ConfirmedProject::Unassigned) => push(h, &[1]),
                        Some(notarium_core::ports::ConfirmedProject::Project(id)) => {
                            push(h, &[2]);
                            push(h, id.as_str().as_bytes());
                        }
                    }
                };
            hash.update(self.spec.command_hash.as_bytes());
            for part in [
                b"confirmed-personal-chat-step-v2".as_slice(),
                witness.source().space_id.as_str().as_bytes(),
                witness.source().incarnation.as_bytes(),
                witness.thread().as_str().as_bytes(),
                witness.call_id().as_str().as_bytes(),
                &witness.model().seq.get().to_be_bytes(),
                witness.model().revision.as_str().as_bytes(),
                witness.model().digest.as_bytes(),
                &witness.tool().seq.get().to_be_bytes(),
                witness.tool().revision.as_str().as_bytes(),
                witness.tool().digest.as_bytes(),
                witness.envelope_digest().as_bytes(),
            ] {
                push(&mut hash, part);
            }
            push_confirmed_project(&mut hash, step.source_project());
            push_confirmed_project(&mut hash, step.link_target_project());
            match step.create_link_targets() {
                None => push(&mut hash, &[0]),
                Some(targets) => {
                    push(&mut hash, &[1]);
                    push(&mut hash, &(targets.len() as u64).to_be_bytes());
                    for (note_id, project) in targets {
                        push(&mut hash, note_id.as_str().as_bytes());
                        push_confirmed_project(&mut hash, Some(project));
                    }
                }
            }
            match step.destination() {
                None => push(&mut hash, &[0]),
                Some(dest) => {
                    push(&mut hash, &[1]);
                    push(&mut hash, dest.anchor.space_id.as_str().as_bytes());
                    push(&mut hash, dest.anchor.folder_id.as_str().as_bytes());
                    push(&mut hash, dest.anchor_revision.as_str().as_bytes());
                    push(&mut hash, dest.anchor_path.as_bytes());
                    match &dest.anchor_project {
                        None => push(&mut hash, &[0]),
                        Some(id) => {
                            push(&mut hash, &[1]);
                            push(&mut hash, id.as_str().as_bytes());
                        }
                    }
                    push(
                        &mut hash,
                        &(dest.anchor_ancestors.len() as u64).to_be_bytes(),
                    );
                    for id in &dest.anchor_ancestors {
                        push(&mut hash, id.as_str().as_bytes());
                    }
                    push(
                        &mut hash,
                        &(dest.anchor_ancestor_revisions.len() as u64).to_be_bytes(),
                    );
                    for rev in &dest.anchor_ancestor_revisions {
                        push(&mut hash, rev.as_str().as_bytes());
                    }
                    push(&mut hash, dest.missing_suffix.as_bytes());
                    match &dest.move_source {
                        None => push(&mut hash, &[0]),
                        Some(source) => {
                            push(&mut hash, &[1]);
                            push(&mut hash, source.note.as_str().as_bytes());
                            push(&mut hash, source.revision.as_str().as_bytes());
                            push_confirmed_project(&mut hash, Some(&source.project));
                        }
                    }
                }
            }
            self.spec.command_hash = ContentDigest::from_bytes(*hash.finalize().as_bytes());
            self.spec.fingerprint_proof = Some(Arc::new(ConfirmedCommandProof {
                step: step.clone(),
                kind,
            }));
        }
        self
    }

    pub(crate) fn with_preconditions(mut self, pre: &Preconditions) -> Self {
        // IDs are nonempty and the two counters are bounded by i64::MAX.
        let revision = pre.revision.as_ref().map_or("", RevisionId::as_str);
        let lease = pre.lease.map_or(u64::MAX, |v| v.get()).to_be_bytes();
        let lineage = pre.lineage.map_or(u64::MAX, |v| v.get()).to_be_bytes();
        let (schema_tag, schema_rev): (&[u8], &str) = match &pre.schema_revision {
            None => (&[0], ""),
            Some(None) => (&[1], ""),
            Some(Some(rev)) => (&[2], rev.as_str()),
        };
        self.spec.command_hash = hash_parts(
            self.spec.command_hash,
            &[
                revision.as_bytes(),
                &lease,
                &lineage,
                schema_tag,
                schema_rev.as_bytes(),
            ],
        );
        self.with_ability_scope(pre.ability_scope.as_ref())
    }

    pub(crate) fn with_ability_scope(mut self, expected: Option<&AbilityScope>) -> Self {
        let Some(scope) = expected else {
            return self;
        };
        let (kind, space, folder) = match scope {
            AbilityScope::Project(project) => (
                "project",
                project.space_id.as_str(),
                project.folder_id.as_str(),
            ),
            AbilityScope::Space(space) => ("space", space.as_str(), ""),
            AbilityScope::Instance => ("instance", "", ""),
            AbilityScope::System => ("system", "", ""),
        };
        self.spec.command_hash = hash_parts(
            self.spec.command_hash,
            &[
                b"ability-scope",
                kind.as_bytes(),
                space.as_bytes(),
                folder.as_bytes(),
            ],
        );
        self.ability_scope = Some(scope.clone());
        self
    }

    pub(crate) fn with_rename_title(mut self, title: Option<&str>) -> Self {
        self.spec.command_hash =
            hash_parts(self.spec.command_hash, &[&[u8::from(title.is_some())]]);
        self
    }

    pub(crate) fn with_rename_plan_hash(mut self, plan_hash: Option<&[u8; 32]>) -> Self {
        if let Some(hash) = plan_hash {
            self.spec.command_hash = hash_parts(self.spec.command_hash, &[b"rename-plan-v1", hash]);
        }
        self
    }

    pub(crate) fn with_chat_body(mut self, body: &ChatInputBody, refs: &[NoteRef]) -> Self {
        let ref_digest = chat_reference_digest(refs);
        let ChatInputBody::Text(s) = body;
        let size = s.len() as u64;
        self.spec.command_hash = hash_parts(
            self.spec.command_hash,
            &[&size.to_be_bytes(), ref_digest.as_bytes()],
        );
        self
    }

    pub(crate) fn with_schema_placement(
        mut self,
        parent: &FolderId,
        slug: &str,
        expected: Option<&RevisionId>,
    ) -> Self {
        self.spec.command_hash = hash_parts(
            self.spec.command_hash,
            &[
                parent.as_str().as_bytes(),
                slug.as_bytes(),
                expected.map_or("", RevisionId::as_str).as_bytes(),
            ],
        );
        self
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, time::Duration};

    use notarium_core::{
        auth::{
            AuthenticatedCredential, EngineAuthContext, ProposalHumanAccess, SpaceGrant, SpaceRole,
            VerifiedHuman,
        },
        classes::DocClass,
        ids::{
            ChatThreadId, CommandKey, GrantId, HistoryIncarnation, NoteId, PrincipalId, RequestId,
            SpaceId, ThreadEntrySeq,
        },
        model::HistoryScope,
        ports::{
            CallBudget, Cancellation, ChatProposalEntryWitness, ChatProposalWitness,
            ConfirmedEffectKind, ConfirmedProject,
        },
        receipt::CommandIdentity,
    };

    use super::*;
    use crate::domain::common::derive_command_identity_spec;

    #[test]
    fn confirmed_chat_step_fields_participate_in_command_hash() {
        let space = SpaceId::from_bytes([1; 16]);
        let scope = HistoryScope {
            space_id: space.clone(),
            incarnation: HistoryIncarnation::from_bytes([2; 16]),
        };
        let principal = PrincipalId::from_bytes([3; 16]);
        let grant = SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        };
        let human = VerifiedHuman::attest(
            principal.clone(),
            GrantId::from_bytes([4; 16]),
            BTreeMap::from([(space.clone(), grant)]),
            true,
        )
        .with_human_management(true)
        .with_credential(AuthenticatedCredential::TrustedNone);
        let auth = EngineAuthContext::for_human(human.clone());
        let budget = CallBudget {
            request: RequestId::from_bytes([5; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(10),
        };
        let reader = EngineAuthContext::for_proposal_human(
            &auth,
            human.clone(),
            ProposalHumanAccess::ReadOnly,
        )
        .unwrap();
        let confirmed_auth =
            EngineAuthContext::for_proposal_human(&auth, human, ProposalHumanAccess::Write)
                .unwrap();
        let base_ctx = SpaceContext::new(confirmed_auth, scope.clone(), budget).unwrap();
        let make_witness = |kind| {
            ChatProposalWitness::attest_canonical(
                scope.clone(),
                &reader,
                ChatThreadId::from_bytes([7; 16]),
                CommandKey::from_bytes([8; 16]),
                "create_note".into(),
                kind,
                ContentDigest::from_bytes([9; 32]),
                ChatProposalEntryWitness {
                    seq: ThreadEntrySeq::new(1).unwrap(),
                    revision: RevisionId::from_bytes([10; 16]),
                    digest: ContentDigest::from_bytes([11; 32]),
                },
                ChatProposalEntryWitness {
                    seq: ThreadEntrySeq::new(2).unwrap(),
                    revision: RevisionId::from_bytes([12; 16]),
                    digest: ContentDigest::from_bytes([13; 32]),
                },
            )
            .unwrap()
        };
        let identity = CommandIdentity {
            scope: scope.clone(),
            actor: principal,
            key: CommandKey::from_bytes([14; 16]),
            hash: ContentDigest::from_bytes([15; 32]),
        };
        let target_note = NoteId::from_bytes([16; 16]);
        let project_a = FolderId::from_bytes([17; 16]);
        let project_b = FolderId::from_bytes([18; 16]);

        let hash_for = |ctx: &SpaceContext, kind: &'static str| {
            derive_command_identity_spec(ctx, &identity, kind, b"payload")
                .with_confirmed_chat_step(ctx, kind)
                .spec
                .command_hash
        };

        let ctx_create_none = base_ctx
            .clone()
            .with_confirmed_chat_step(make_witness(ConfirmedEffectKind::CreateNote), &identity)
            .unwrap();
        let ctx_create_proj = base_ctx
            .clone()
            .with_confirmed_chat_step(make_witness(ConfirmedEffectKind::CreateNote), &identity)
            .unwrap()
            .with_confirmed_create_link_targets(BTreeMap::from([(
                target_note.clone(),
                ConfirmedProject::Project(project_a.clone()),
            )]))
            .unwrap();
        let ctx_create_unassigned = base_ctx
            .clone()
            .with_confirmed_chat_step(make_witness(ConfirmedEffectKind::CreateNote), &identity)
            .unwrap()
            .with_confirmed_create_link_targets(BTreeMap::from([(
                target_note,
                ConfirmedProject::Unassigned,
            )]))
            .unwrap();

        let h_none = hash_for(&ctx_create_none, "create_note");
        let h_proj = hash_for(&ctx_create_proj, "create_note");
        let h_unassigned = hash_for(&ctx_create_unassigned, "create_note");
        assert_ne!(h_none, h_proj);
        assert_ne!(h_none, h_unassigned);
        assert_ne!(h_proj, h_unassigned);

        let ctx_link_a = base_ctx
            .clone()
            .with_confirmed_chat_step(make_witness(ConfirmedEffectKind::Link), &identity)
            .unwrap()
            .with_confirmed_note_projects(
                ConfirmedProject::Project(project_a.clone()),
                Some(ConfirmedProject::Project(project_b.clone())),
            )
            .unwrap();
        let ctx_link_b = base_ctx
            .clone()
            .with_confirmed_chat_step(make_witness(ConfirmedEffectKind::Link), &identity)
            .unwrap()
            .with_confirmed_note_projects(
                ConfirmedProject::Project(project_a.clone()),
                Some(ConfirmedProject::Unassigned),
            )
            .unwrap();
        let ctx_link_unassigned_source = base_ctx
            .clone()
            .with_confirmed_chat_step(make_witness(ConfirmedEffectKind::Link), &identity)
            .unwrap()
            .with_confirmed_note_projects(
                ConfirmedProject::Unassigned,
                Some(ConfirmedProject::Project(project_b.clone())),
            )
            .unwrap();
        let h_link_a = hash_for(&ctx_link_a, "link");
        let h_link_b = hash_for(&ctx_link_b, "link");
        let h_link_src = hash_for(&ctx_link_unassigned_source, "link");
        assert_ne!(h_link_a, h_link_b);
        assert_ne!(h_link_a, h_link_src);
        assert_ne!(h_link_b, h_link_src);

        let base_dest = notarium_core::ports::ConfirmedNoteDestination {
            anchor: notarium_core::model::FolderRef {
                space_id: space.clone(),
                folder_id: project_a.clone(),
            },
            anchor_revision: RevisionId::from_bytes([19; 16]),
            anchor_path: "alpha".into(),
            anchor_ancestors: vec![project_a.clone()],
            anchor_ancestor_revisions: vec![RevisionId::from_bytes([19; 16])],
            anchor_project: Some(project_a.clone()),
            missing_suffix: "docs".into(),
            move_source: Some(notarium_core::ports::ConfirmedMoveSource {
                note: NoteId::from_bytes([20; 16]),
                revision: RevisionId::from_bytes([21; 16]),
                project: ConfirmedProject::Project(project_a.clone()),
            }),
        };
        let move_hash = |dest: notarium_core::ports::ConfirmedNoteDestination| {
            let ctx = base_ctx
                .clone()
                .with_confirmed_chat_step(make_witness(ConfirmedEffectKind::MoveNote), &identity)
                .unwrap()
                .with_confirmed_note_destination(dest)
                .unwrap();
            hash_for(&ctx, "move_note")
        };
        let h_move_base = move_hash(base_dest.clone());
        let mut diff_anchor_project = base_dest.clone();
        diff_anchor_project.anchor_project = Some(project_b.clone());
        assert_ne!(h_move_base, move_hash(diff_anchor_project));

        let mut diff_suffix = base_dest.clone();
        diff_suffix.missing_suffix = "notes".into();
        assert_ne!(h_move_base, move_hash(diff_suffix));

        let mut diff_move_source_project = base_dest;
        diff_move_source_project
            .move_source
            .as_mut()
            .unwrap()
            .project = ConfirmedProject::Unassigned;
        assert_ne!(h_move_base, move_hash(diff_move_source_project));
    }
}
