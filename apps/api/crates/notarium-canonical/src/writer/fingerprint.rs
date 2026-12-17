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
            self.spec.command_hash = hash_parts(
                self.spec.command_hash,
                &[
                    b"confirmed-personal-chat-step-v1",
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
                ],
            );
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
