//! Live authority for delivery of previously committed command results.
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, ResourceFacts, Space},
    classes::DocClass,
    error::PortError,
    ids::{AgentRunId, ChatThreadId, ContentDigest, FolderId, JobId, NoteId, RevisionId, SpaceSeq},
    model::{FolderRef, HistoryScope, NoteRef},
    ports::{AbilityScope, AuthorityGuard, LinkTarget, ResolvedMemoryTarget},
    receipt::MutationReceiptToken,
};

pub(crate) trait VerifyReplayedOutcome: serde::de::DeserializeOwned {
    fn verify_replayed(
        &self,
        scope: &HistoryScope,
        canonical_seq: SpaceSeq,
        idemp: &CommandIdentitySpec,
    ) -> Result<(), PortError>;
}

pub(crate) fn verify_receipt_token(
    receipt: &MutationReceiptToken,
    scope: &HistoryScope,
    canonical_seq: SpaceSeq,
) -> Result<(), PortError> {
    if receipt.scope() != scope || receipt.seq() != canonical_seq {
        return Err(crate::codec::internal_not_committed(
            "corrupt_replayed_receipt",
            "replayed receipt scope or sequence does not match command_receipts row",
        ));
    }
    Ok(())
}

pub(crate) fn corrupt_replayed_target(detail: &'static str) -> PortError {
    crate::codec::internal_not_committed("corrupt_replayed_receipt", detail)
}

macro_rules! impl_non_idempotent_outcome {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl VerifyReplayedOutcome for $ty {
                fn verify_replayed(
                    &self,
                    _scope: &HistoryScope,
                    _canonical_seq: SpaceSeq,
                    _idemp: &CommandIdentitySpec,
                ) -> Result<(), PortError> {
                    Err(corrupt_replayed_target(
                        "non-idempotent command cannot replay a stored receipt",
                    ))
                }
            }
        )+
    };
}

impl_non_idempotent_outcome!(
    u8,
    (u64, String),
    (u64, u64, Vec<(String, String)>),
    FolderRef,
    FolderId,
    (FolderRef, RevisionId, SpaceSeq),
    (RevisionId, SpaceSeq),
);

impl VerifyReplayedOutcome for u64 {
    fn verify_replayed(
        &self,
        _scope: &HistoryScope,
        canonical_seq: SpaceSeq,
        idemp: &CommandIdentitySpec,
    ) -> Result<(), PortError> {
        if idemp.authority.is_some() || *self != canonical_seq.get() {
            return Err(corrupt_replayed_target(
                "replayed sequence outcome mismatch or unexpected authority",
            ));
        }
        Ok(())
    }
}

use super::CommandIdentitySpec;
use crate::{
    domain::common::{
        FolderAncestryCache, build_resource_facts_tx, combine_lifecycle, load_folder_ancestry_tx,
        load_note_head_row_opt_tx, load_note_heads_batch_tx, load_purge_fenced_notes_batch_tx,
    },
    runtime::{SpaceRecord, load_space_record, taint::BoundaryTaint},
    sql_exec::BackendConn,
};

fn take_pending_bits(taint: notarium_core::auth::PendingTaint) -> u32 {
    let bits = taint.bits();
    taint.discard();
    bits
}

#[derive(Clone, Debug)]
pub(crate) enum ReplayResource {
    Write(NoteId),
    WriteUnpurged(NoteId),
    WriteUnpurgedClass(NoteId, DocClass),
    Read(NoteId),
    View(NoteId),
    Create(NoteId, Option<FolderId>, DocClass),
    CreateAt(NoteId, Option<FolderId>, DocClass),
    Move(NoteId, Option<FolderId>),
    MoveAt(NoteId, Option<FolderId>),
    SpaceWideWrite,
    EnsureFolder(FolderId),
    WriteFolder(Option<FolderId>),
    WriteFolderSubtree(FolderId, std::sync::Arc<std::sync::atomic::AtomicBool>),
    ReadLinkFolder(FolderId, NoteId),
}

#[derive(Clone, Debug)]
pub(crate) enum VaultReplayCheck {
    /// Caller supplied a concrete binding generation and root identity.
    Binding {
        generation: ContentDigest,
        root_identity: ContentDigest,
    },
    /// Room-intercepted observation whose binding is stored in the committed outcome.
    ObservationOutcome,
}

#[derive(Clone, Debug)]
pub(crate) enum ReplayPolicy {
    Documents(Vec<ReplayResource>),
    ManageProject(FolderId),
    RollbackRun(AgentRunId),
    Schema(Vec<ReplayResource>),
    Vault(Vec<ReplayResource>, Box<VaultReplayCheck>),
    Memory {
        target: ResolvedMemoryTarget,
        conditional: bool,
    },
    Chat {
        thread: ChatThreadId,
        reads: Vec<NoteRef>,
        boundary: BoundaryTaint,
        creating: bool,
        expected_input: Option<notarium_core::ids::PendingInputId>,
        expected_entry: Option<notarium_core::ids::ThreadEntrySeq>,
        expected_leaf: Option<notarium_core::ids::ThreadEntrySeq>,
        expected_mentions_agent: Option<bool>,
        expected_kind: Option<notarium_core::ports::ChatEntryKind>,
    },
    Job(
        Option<JobId>,
        Vec<NoteId>,
        Option<notarium_core::ports::ContentJobKind>,
    ),
}

#[derive(Debug)]
pub(crate) struct ReplayAuthority {
    pub(crate) auth: EngineAuthContext,
    pub(crate) policy: ReplayPolicy,
    pub(crate) canonical_effect: Option<AuthorityGuard>,
    ability_scope: Option<AbilityScope>,
}

/// A domain fingerprint becomes usable by the writer only after binding a policy.
pub(crate) struct UnboundCommand {
    pub(super) spec: CommandIdentitySpec,
    canonical_effect: Option<AuthorityGuard>,
    pub(super) ability_scope: Option<AbilityScope>,
}

impl UnboundCommand {
    pub(crate) fn new(spec: CommandIdentitySpec, canonical_effect: Option<AuthorityGuard>) -> Self {
        Self {
            spec,
            canonical_effect,
            ability_scope: None,
        }
    }

    pub(crate) fn with_policy(
        mut self,
        auth: &EngineAuthContext,
        policy: ReplayPolicy,
    ) -> CommandIdentitySpec {
        self.spec.authority = Some(std::sync::Arc::new(ReplayAuthority {
            auth: auth.clone(),
            policy,
            canonical_effect: self.canonical_effect,
            ability_scope: self.ability_scope,
        }));
        self.spec
    }

    pub(crate) fn for_note(self, auth: &EngineAuthContext, note: &NoteId) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Documents(vec![ReplayResource::WriteUnpurged(note.clone())]),
        )
    }

    pub(crate) fn for_purge_note(
        self,
        auth: &EngineAuthContext,
        note: &NoteId,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Documents(vec![ReplayResource::Write(note.clone())]),
        )
    }

    pub(crate) fn for_create(
        self,
        auth: &EngineAuthContext,
        note: &NoteId,
        parent: Option<&FolderId>,
        class: DocClass,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Documents(vec![ReplayResource::Create(
                note.clone(),
                parent.cloned(),
                class,
            )]),
        )
    }

    pub(crate) fn for_create_at(
        self,
        auth: &EngineAuthContext,
        note: &NoteId,
        parent: Option<&FolderId>,
        class: DocClass,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Documents(vec![ReplayResource::CreateAt(
                note.clone(),
                parent.cloned(),
                class,
            )]),
        )
    }

    pub(crate) fn for_move(
        self,
        auth: &EngineAuthContext,
        note: &NoteId,
        parent: Option<&FolderId>,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Documents(vec![ReplayResource::Move(note.clone(), parent.cloned())]),
        )
    }

    pub(crate) fn for_move_at(
        self,
        auth: &EngineAuthContext,
        note: &NoteId,
        parent: Option<&FolderId>,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Documents(vec![ReplayResource::MoveAt(note.clone(), parent.cloned())]),
        )
    }

    pub(crate) fn for_job(
        self,
        auth: &EngineAuthContext,
        job: Option<&JobId>,
        notes: &[NoteId],
        kind: Option<notarium_core::ports::ContentJobKind>,
    ) -> CommandIdentitySpec {
        self.with_policy(auth, ReplayPolicy::Job(job.cloned(), notes.to_vec(), kind))
    }

    pub(crate) fn for_chat(
        self,
        auth: &EngineAuthContext,
        thread: &ChatThreadId,
        reads: Vec<NoteRef>,
        boundary: &BoundaryTaint,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Chat {
                thread: thread.clone(),
                reads,
                boundary: boundary.clone(),
                creating: false,
                expected_input: None,
                expected_entry: None,
                expected_leaf: None,
                expected_mentions_agent: None,
                expected_kind: None,
            },
        )
    }

    pub(crate) fn for_chat_append(
        self,
        auth: &EngineAuthContext,
        thread: &ChatThreadId,
        expected_leaf: notarium_core::ids::ThreadEntrySeq,
        expected_kind: notarium_core::ports::ChatEntryKind,
        reads: Vec<NoteRef>,
        boundary: &BoundaryTaint,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Chat {
                thread: thread.clone(),
                reads,
                boundary: boundary.clone(),
                creating: false,
                expected_input: None,
                expected_entry: None,
                expected_leaf: Some(expected_leaf),
                expected_mentions_agent: None,
                expected_kind: Some(expected_kind),
            },
        )
    }

    pub(crate) fn for_chat_consume(
        self,
        auth: &EngineAuthContext,
        thread: &ChatThreadId,
        expected_leaf: notarium_core::ids::ThreadEntrySeq,
        boundary: &BoundaryTaint,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Chat {
                thread: thread.clone(),
                reads: Vec::new(),
                boundary: boundary.clone(),
                creating: false,
                expected_input: None,
                expected_entry: None,
                expected_leaf: Some(expected_leaf),
                expected_mentions_agent: None,
                expected_kind: Some(notarium_core::ports::ChatEntryKind::Human),
            },
        )
    }

    pub(crate) fn for_chat_input(
        self,
        auth: &EngineAuthContext,
        thread: &ChatThreadId,
        input: notarium_core::ids::PendingInputId,
        expected_leaf: notarium_core::ids::ThreadEntrySeq,
        mentions_agent: bool,
        boundary: &BoundaryTaint,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Chat {
                thread: thread.clone(),
                reads: Vec::new(),
                boundary: boundary.clone(),
                creating: false,
                expected_input: Some(input),
                expected_entry: None,
                expected_leaf: Some(expected_leaf),
                expected_mentions_agent: Some(mentions_agent),
                expected_kind: Some(notarium_core::ports::ChatEntryKind::Human),
            },
        )
    }

    pub(crate) fn for_chat_redaction(
        self,
        auth: &EngineAuthContext,
        thread: &ChatThreadId,
        entry: notarium_core::ids::ThreadEntrySeq,
        boundary: &BoundaryTaint,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Chat {
                thread: thread.clone(),
                reads: Vec::new(),
                boundary: boundary.clone(),
                creating: false,
                expected_input: None,
                expected_entry: Some(entry),
                expected_leaf: None,
                expected_mentions_agent: None,
                expected_kind: None,
            },
        )
    }

    pub(crate) fn for_create_chat(
        self,
        auth: &EngineAuthContext,
        thread: &ChatThreadId,
        boundary: &BoundaryTaint,
    ) -> CommandIdentitySpec {
        self.with_policy(
            auth,
            ReplayPolicy::Chat {
                thread: thread.clone(),
                reads: Vec::new(),
                boundary: boundary.clone(),
                creating: true,
                expected_input: None,
                expected_entry: None,
                expected_leaf: None,
                expected_mentions_agent: None,
                expected_kind: None,
            },
        )
    }

    pub(crate) fn for_link(
        self,
        auth: &EngineAuthContext,
        source: &NoteId,
        target: &LinkTarget,
    ) -> CommandIdentitySpec {
        let mut resources = vec![ReplayResource::WriteUnpurged(source.clone())];
        match target {
            LinkTarget::Note(note) => resources.push(ReplayResource::Read(note.clone())),
            LinkTarget::Folder(folder) => resources.push(ReplayResource::ReadLinkFolder(
                folder.clone(),
                source.clone(),
            )),
            LinkTarget::AuthoredName(_) => {}
        }
        self.with_policy(auth, ReplayPolicy::Documents(resources))
    }
}

impl CommandIdentitySpec {
    pub(crate) fn matches_note_target(&self, note: &NoteId) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        match &authority.policy {
            ReplayPolicy::Documents(targets) | ReplayPolicy::Vault(targets, _) => {
                let mut primary = targets.iter().filter_map(|t| match t {
                    ReplayResource::Write(n)
                    | ReplayResource::WriteUnpurged(n)
                    | ReplayResource::WriteUnpurgedClass(n, _)
                    | ReplayResource::Create(n, ..)
                    | ReplayResource::CreateAt(n, ..)
                    | ReplayResource::Move(n, ..)
                    | ReplayResource::MoveAt(n, ..)
                    | ReplayResource::View(n) => Some(n),
                    _ => None,
                });
                primary.next().is_none_or(|expected| expected == note)
            }
            ReplayPolicy::Memory { target, .. } => &target.note.note_id == note,
            _ => false,
        }
    }

    pub(crate) fn matches_folder_target(&self, folder: &FolderId) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        match &authority.policy {
            ReplayPolicy::ManageProject(expected) => expected == folder,
            ReplayPolicy::Documents(targets) | ReplayPolicy::Vault(targets, _) => targets
                .iter()
                .find_map(|t| match t {
                    ReplayResource::WriteFolderSubtree(expected, _) => Some(expected),
                    _ => None,
                })
                .is_some_and(|expected| expected == folder),
            _ => false,
        }
    }

    pub(crate) fn matches_mint_new_note(&self, note: &NoteId) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        match &authority.policy {
            ReplayPolicy::Documents(targets) | ReplayPolicy::Vault(targets, _) => {
                targets.iter().any(|t| {
                    matches!(
                        t,
                        ReplayResource::WriteUnpurgedClass(expected, DocClass::EncryptedNote)
                            if expected == note
                    )
                })
            }
            _ => false,
        }
    }

    pub(crate) fn matches_schema_note(&self, note: &NoteId) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        match &authority.policy {
            ReplayPolicy::Schema(targets) => targets
                .iter()
                .any(|t| matches!(t, ReplayResource::Create(expected, ..) if expected == note)),
            _ => false,
        }
    }

    pub(crate) fn matches_explicit_placement_parent(&self, parent: &FolderId) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        match &authority.policy {
            ReplayPolicy::Documents(targets) | ReplayPolicy::Vault(targets, _) => {
                let explicit = targets.iter().find_map(|t| match t {
                    ReplayResource::Create(_, Some(expected), _)
                    | ReplayResource::CreateAt(_, Some(expected), _)
                    | ReplayResource::Move(_, Some(expected))
                    | ReplayResource::MoveAt(_, Some(expected)) => Some(expected),
                    _ => None,
                });
                explicit.is_none_or(|expected| expected == parent)
            }
            _ => false,
        }
    }

    pub(crate) fn matches_chat_thread(&self, thread: &ChatThreadId) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        matches!(
            &authority.policy,
            ReplayPolicy::Chat {
                thread: expected,
                ..
            } if expected == thread
        )
    }

    pub(crate) fn matches_chat_kind(&self, actual: &notarium_core::ports::ChatEntryKind) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        match &authority.policy {
            ReplayPolicy::Chat {
                expected_kind: Some(expected),
                ..
            } => actual == expected,
            ReplayPolicy::Chat {
                expected_kind: None,
                ..
            } => true,
            _ => false,
        }
    }

    pub(crate) fn matches_chat_leaf(&self, actual: notarium_core::ids::ThreadEntrySeq) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        match &authority.policy {
            ReplayPolicy::Chat {
                expected_leaf: Some(expected),
                ..
            } => actual == *expected,
            ReplayPolicy::Chat {
                expected_leaf: None,
                ..
            } => true,
            _ => false,
        }
    }

    pub(crate) fn matches_chat_appended_meta(
        &self,
        parent: Option<notarium_core::ids::ThreadEntrySeq>,
    ) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        match &authority.policy {
            ReplayPolicy::Chat {
                expected_leaf: Some(expected_leaf),
                ..
            } => {
                let normalized = (*expected_leaf != notarium_core::ids::ThreadEntrySeq::ZERO)
                    .then_some(*expected_leaf);
                parent == normalized
            }
            ReplayPolicy::Chat {
                expected_leaf: None,
                ..
            } => true,
            _ => false,
        }
    }

    pub(crate) fn matches_chat_queued_meta(
        &self,
        queued_base_leaf: notarium_core::ids::ThreadEntrySeq,
        mentions_agent: bool,
    ) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        matches!(
            &authority.policy,
            ReplayPolicy::Chat {
                expected_leaf: Some(expected_leaf),
                expected_mentions_agent: Some(expected_mentions),
                ..
            } if *expected_leaf == queued_base_leaf && *expected_mentions == mentions_agent
        )
    }

    pub(crate) fn matches_chat_input(&self, input: &notarium_core::ids::PendingInputId) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        matches!(
            &authority.policy,
            ReplayPolicy::Chat {
                expected_input: Some(expected),
                ..
            } if expected == input
        )
    }

    pub(crate) fn matches_chat_entry(&self, entry: notarium_core::ids::ThreadEntrySeq) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        matches!(
            &authority.policy,
            ReplayPolicy::Chat {
                expected_entry: Some(expected),
                ..
            } if *expected == entry
        )
    }

    pub(crate) fn matches_job_target(&self, job: &JobId) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        matches!(
            &authority.policy,
            ReplayPolicy::Job(expected, ..) if expected.as_ref().is_none_or(|id| id == job)
        )
    }

    pub(crate) fn is_chat_policy(&self) -> bool {
        let Some(authority) = self.authority.as_deref() else {
            return true;
        };
        matches!(&authority.policy, ReplayPolicy::Chat { .. })
    }

    pub(crate) fn ability_scope(&self) -> Option<&AbilityScope> {
        self.authority.as_ref()?.ability_scope.as_ref()
    }

    pub(crate) fn require_vault_binding(
        &mut self,
        binding: &crate::vault::VaultBinding,
    ) -> Result<(), PortError> {
        let Some(authority) = self.authority.as_deref() else {
            return Err(crate::codec::internal_not_committed(
                "vault_replay_authority_missing",
                "vault command requires replay authority",
            ));
        };
        let ReplayPolicy::Documents(targets) = &authority.policy else {
            return Err(crate::codec::internal_not_committed(
                "vault_replay_policy_unexpected",
                "vault command requires document replay policy",
            ));
        };
        self.authority = Some(std::sync::Arc::new(ReplayAuthority {
            auth: authority.auth.clone(),
            policy: ReplayPolicy::Vault(
                targets.clone(),
                Box::new(VaultReplayCheck::Binding {
                    generation: binding.generation,
                    root_identity: binding.root_identity,
                }),
            ),
            canonical_effect: authority.canonical_effect.clone(),
            ability_scope: authority.ability_scope.clone(),
        }));
        Ok(())
    }

    async fn authorize_confirmed_chat_step(
        &self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        committing: bool,
    ) -> Result<(), PortError> {
        let Some(super::fingerprint::ConfirmedCommandProof { step, kind }) =
            self.fingerprint_proof.as_deref()
        else {
            return Ok(());
        };
        let Some(ReplayAuthority { auth, .. }) = self.authority.as_deref() else {
            return Err(DomainError::validation(
                notarium_core::error::ValidationReason::InvalidAuthority,
            )
            .into());
        };
        if step.identity().actor != self.actor || step.identity().key != self.command_key {
            return Err(DomainError::validation(
                notarium_core::error::ValidationReason::InvalidAuthority,
            )
            .into());
        }
        crate::chats::verify_confirmed_chat_step_tx(tx, auth, scope, step, kind, committing).await
    }

    /// A purge can remove the revisions that once attributed a skipped note to
    /// the run. Older detailed and sanitized envelopes still name that note.
    pub(crate) fn rollback_disclosures(
        &self,
        scope: &HistoryScope,
        receipt: &super::StoredReceiptRow,
    ) -> Result<std::collections::BTreeSet<NoteId>, PortError> {
        let mut notes = std::collections::BTreeSet::new();
        if receipt.status == "completed"
            && self
                .authority
                .as_deref()
                .is_some_and(|a| matches!(a.policy, ReplayPolicy::RollbackRun(_)))
        {
            let wire: crate::domain::common::StoredCommittedRollbackV1 =
                crate::codec::decode_msgpack_bounded(
                    &receipt.response_blob,
                    crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
                )
                .map_err(|err| {
                    crate::codec::internal_not_committed(
                        "decode_replayed_rollback",
                        err.to_string(),
                    )
                })?;
            scope.check(wire.receipt.scope())?;
            notes.extend(wire.disclosed_notes().cloned());
        }
        Ok(notes)
    }

    pub(crate) fn authority_auth(&self) -> Option<&EngineAuthContext> {
        self.authority.as_deref().map(|a| &a.auth)
    }

    pub(crate) async fn authorize_rollback_disclosures(
        &self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        receipt: &super::StoredReceiptRow,
    ) -> Result<notarium_core::auth::PendingTaint, PortError> {
        let notes = self.rollback_disclosures(scope, receipt)?;
        if notes.is_empty() {
            return Ok(notarium_core::auth::PendingTaint::CLEAN);
        }
        let auth = &self.authority.as_ref().expect("rollback authority").auth;
        let space = load_space_record(tx, &scope.space_id).await?;
        space.scope.check(scope)?;
        let ids = notes.iter().cloned().collect::<Vec<_>>();
        if crate::runtime::are_any_notes_purge_fenced_tx(tx, &scope.space_id, &ids).await? {
            return Err(DomainError::ResourceNotFound.into());
        }
        let heads =
            crate::domain::common::load_note_heads_batch_tx(tx, &scope.space_id, &ids).await?;
        let seeds: Vec<FolderId> = heads
            .values()
            .map(|head| head.parent_folder_id.clone())
            .collect();
        let mut folder_cache = crate::domain::common::FolderAncestryCache::default();
        folder_cache
            .preload_batch_tx(tx, &scope.space_id, &seeds)
            .await?;
        let mut taint_bits = 0u32;
        for note in notes {
            let Some(head) = heads.get(&note) else {
                return Err(DomainError::ResourceNotFound.into());
            };
            let (facts, ancestry) = folder_cache
                .build_resource_facts_tx(
                    tx,
                    &space.space,
                    &head.parent_folder_id,
                    head.doc_class,
                    head.memory_slot.as_ref(),
                    Some(head.note_id.clone()),
                    false,
                )
                .await?;
            if ancestry.folder_lifecycle == notarium_core::model::Lifecycle::Purged {
                return Err(DomainError::ResourceNotFound.into());
            }
            let read_taint = authorize_head(
                auth,
                &ReplayResource::Read(note),
                &facts,
                crate::domain::common::combine_lifecycle(head.lifecycle, ancestry.folder_lifecycle),
            )?;
            taint_bits |= take_pending_bits(read_taint);
        }
        Ok(notarium_core::auth::PendingTaint::from_bits(taint_bits))
    }

    /// Phase 1: runs unconditionally BEFORE any SELECT on `command_receipts` or
    /// `pending_purges`. Performs only Space/actor/capability/class checks and
    /// never probes target entities (`note_heads`, `folder_heads`, `chat_threads`,
    /// `content_jobs`, `revision_purge_fences`).
    pub(crate) async fn authorize_pre_lookup_tx(
        &self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        committing: bool,
    ) -> Result<SpaceRecord, PortError> {
        let srec = load_space_record(tx, &scope.space_id).await?;
        srec.scope.check(scope)?;
        self.authorize_confirmed_chat_step(tx, scope, committing)
            .await?;
        let Some(ReplayAuthority { auth, policy, .. }) = self.authority.as_deref() else {
            return Ok(srec);
        };
        match policy {
            ReplayPolicy::ManageProject(_) => {
                crate::domain::folders::authorize_project_management(auth, &srec.space)?;
                auth.folder_mutation_class(&srec.space.id)?;
            }
            ReplayPolicy::RollbackRun(_) => {
                auth.authorize_direct_space_write(&srec.space)?;
            }
            ReplayPolicy::Memory {
                target,
                conditional,
            } => {
                if target.note.space_id != srec.scope.space_id
                    || target.note.note_id
                        != crate::catalog::memory::fixed_note_id(&target.target, &target.category)?
                {
                    return Err(DomainError::validation(
                        notarium_core::error::ValidationReason::ScopeMismatch,
                    )
                    .into());
                }
                auth.authorize_memory_target_in_space(
                    &srec.space,
                    Some(&srec.owner),
                    &target.target,
                    *conditional,
                )?;
            }
            ReplayPolicy::Chat { .. } => {
                crate::chats::authorize_chat_write_on_space(auth, &srec.space)?;
            }
            ReplayPolicy::Job(_, _, kind) => {
                auth.authorize_job_write(&srec.space, kind.as_ref())?;
            }
            ReplayPolicy::Vault(targets, check) => {
                crate::vault::check_write_actor(auth, scope, &srec)?;
                authorize_static_resources(auth, &srec.space, targets)?;
                if let VaultReplayCheck::Binding {
                    generation,
                    root_identity,
                } = check.as_ref()
                {
                    crate::vault::require_active_binding_tx(
                        tx,
                        &srec.scope,
                        auth,
                        *generation,
                        *root_identity,
                    )
                    .await?;
                }
            }
            ReplayPolicy::Documents(targets) | ReplayPolicy::Schema(targets) => {
                auth.authorize_space_write(&srec.space)?;
                if matches!(policy, ReplayPolicy::Schema(_)) {
                    authorize_schema_space(auth, &srec.space)?;
                }
                authorize_static_resources(auth, &srec.space, targets)?;
                auth.authorize_direct_space_write(&srec.space)?;
            }
        }
        Ok(srec)
    }

    /// Phase 2a: runs ONLY when a receipt exists for `(actor, key)` with a
    /// different `command_hash` (before returning `IdempotencyKeyReused`).
    /// For non-creating `Chat` commands, verifies thread visibility and stages
    /// `thread_taint` so an `IdempotencyKeyReused` error on a secret/external-tainted
    /// thread commits the thread's taint and cannot probe an inaccessible thread.
    pub(crate) async fn authorize_replay_mismatch_tx(
        &self,
        tx: &mut BackendConn<'_>,
        srec: &SpaceRecord,
    ) -> Result<(), PortError> {
        if let Some(ReplayAuthority {
            auth,
            policy:
                ReplayPolicy::Chat {
                    thread,
                    boundary,
                    creating: false,
                    ..
                },
            ..
        }) = self.authority.as_deref()
        {
            let (thread_taint, _) =
                crate::chats::authorize_chat_replay_tx(tx, &srec.space, auth, thread).await?;
            boundary.stage(thread_taint);
        }
        Ok(())
    }

    /// Phase 2b: runs ONLY after a receipt matched `self.command_hash`.
    /// Enforces live target-level authorization, purge fences, subtree locks,
    /// confirmed create link targets, and replay taint.
    pub(crate) async fn authorize_replay_match_tx(
        &self,
        tx: &mut BackendConn<'_>,
        srec: &SpaceRecord,
    ) -> Result<notarium_core::auth::PendingTaint, PortError> {
        let Some(ReplayAuthority { auth, policy, .. }) = self.authority.as_deref() else {
            return Ok(notarium_core::auth::PendingTaint::CLEAN);
        };
        let mut taint_bits = 0u32;
        if let Some(step) = self.confirmed_chat_step()
            && let Some(targets) = step.create_link_targets()
        {
            // A completed create keeps its original bytes. As with link
            // receipts, replay checks live readability (including trash)
            // without treating the old target assignment as a fresh write.
            let note_ids: Vec<_> = targets.keys().cloned().collect();
            let fenced = load_purge_fenced_notes_batch_tx(tx, &srec.space.id, &note_ids).await?;
            if !fenced.is_empty() {
                return Err(DomainError::ResourceNotFound.into());
            }
            let heads = load_note_heads_batch_tx(tx, &srec.space.id, &note_ids).await?;
            if heads.len() != note_ids.len() {
                return Err(DomainError::ResourceNotFound.into());
            }
            let parents: Vec<_> = heads.values().map(|h| h.parent_folder_id.clone()).collect();
            let mut folders = FolderAncestryCache::default();
            folders
                .preload_batch_tx(tx, &srec.space.id, &parents)
                .await?;
            for (note, head) in heads {
                let ancestry = folders
                    .load_ancestry_tx(tx, &srec.space.id, &head.parent_folder_id, false)
                    .await?;
                let project_memory = if head.lifecycle == notarium_core::model::Lifecycle::Purged
                    && head.doc_class == DocClass::AgentMemory
                    && head.parent_folder_id == srec.root_folder_id
                {
                    crate::domain::purge::was_project_memory_tx(tx, &srec.space.id, &note).await?
                } else {
                    head.memory_slot
                        .as_ref()
                        .is_some_and(|slot| slot.is_project())
                };
                let (facts, ancestry) = ancestry.for_resource_scope(
                    &srec.space,
                    head.doc_class,
                    project_memory,
                    Some(head.note_id),
                );
                taint_bits |= take_pending_bits(authorize_head(
                    auth,
                    &ReplayResource::Read(note),
                    &facts,
                    combine_lifecycle(head.lifecycle, ancestry.folder_lifecycle),
                )?);
            }
        }
        match policy {
            ReplayPolicy::ManageProject(folder) => {
                authorize_folder_tx(tx, srec, auth, folder, true, true).await?;
            }
            ReplayPolicy::RollbackRun(run) => {
                // `rollback_agent_run_by_id` replay intentionally enforces live active-folder
                // visibility on the run's current sources (see `rollback_receipts`).
                crate::domain::rollback::authorize_rollback_run_replay_tx(tx, srec, auth, run)
                    .await?;
            }
            ReplayPolicy::Memory {
                target,
                conditional,
            } => {
                let (_, head) =
                    crate::catalog::memory::authorized_slot(tx, auth, srec, target, *conditional)
                        .await?;
                if head.is_none_or(|head| head.lifecycle != notarium_core::model::Lifecycle::Active)
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
            }
            ReplayPolicy::Chat {
                thread,
                reads,
                boundary,
                ..
            } => {
                let (thread_taint, shared_or_group) =
                    crate::chats::authorize_chat_replay_tx(tx, &srec.space, auth, thread).await?;
                let thread_bits = thread_taint.bits();
                boundary.stage(thread_taint);
                taint_bits |= thread_bits;
                let mut reads_by_space: std::collections::BTreeMap<
                    notarium_core::ids::SpaceId,
                    Vec<NoteId>,
                > = std::collections::BTreeMap::new();
                for note in reads {
                    reads_by_space
                        .entry(note.space_id.clone())
                        .or_default()
                        .push(note.note_id.clone());
                }
                struct LoadedReplaySpace {
                    space: notarium_core::auth::Space,
                    fenced: std::collections::BTreeSet<NoteId>,
                    heads: std::collections::BTreeMap<NoteId, crate::domain::common::BatchNoteHead>,
                }
                let mut loaded_spaces: std::collections::BTreeMap<
                    notarium_core::ids::SpaceId,
                    LoadedReplaySpace,
                > = std::collections::BTreeMap::new();
                let mut folder_cache = crate::domain::common::FolderAncestryCache::default();
                for note in reads {
                    if !loaded_spaces.contains_key(&note.space_id) {
                        let space = if note.space_id == srec.space.id {
                            srec.space.clone()
                        } else {
                            if auth
                                .spaces()
                                .get(&note.space_id)
                                .is_none_or(|g| g.read_classes.is_empty())
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            if shared_or_group && !auth.is_instance_space(&note.space_id) {
                                return Err(DomainError::CrossSpaceTainted.into());
                            }
                            let target_space =
                                crate::runtime::load_space_record(tx, &note.space_id).await?;
                            if target_space.space.lifecycle
                                != notarium_core::auth::SpaceLifecycle::Active
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            let mut ref_boundary =
                                auth.check_space_boundary(&target_space.space)?;
                            boundary.stage_bits(ref_boundary.bits());
                            if shared_or_group
                                && target_space.space.kind
                                    != notarium_core::auth::SpaceKind::Instance
                            {
                                return Err(DomainError::CrossSpaceTainted.into());
                            }
                            if target_space.space.kind != notarium_core::auth::SpaceKind::Instance {
                                ref_boundary.merge(notarium_core::auth::PendingTaint::external());
                            }
                            let ref_bits = ref_boundary.bits();
                            boundary.stage(ref_boundary);
                            taint_bits |= ref_bits;
                            target_space.space
                        };
                        let mut note_ids = reads_by_space
                            .get(&note.space_id)
                            .cloned()
                            .unwrap_or_default();
                        note_ids.sort();
                        note_ids.dedup();
                        let fenced = crate::domain::common::load_purge_fenced_notes_batch_tx(
                            tx,
                            &note.space_id,
                            &note_ids,
                        )
                        .await?;
                        let heads = crate::domain::common::load_note_heads_batch_tx(
                            tx,
                            &note.space_id,
                            &note_ids,
                        )
                        .await?;
                        let seeds: Vec<FolderId> =
                            heads.values().map(|h| h.parent_folder_id.clone()).collect();
                        folder_cache
                            .preload_batch_tx(tx, &note.space_id, &seeds)
                            .await?;
                        loaded_spaces.insert(
                            note.space_id.clone(),
                            LoadedReplaySpace {
                                space,
                                fenced,
                                heads,
                            },
                        );
                    }
                    let loaded = loaded_spaces
                        .get(&note.space_id)
                        .expect("replay space preloaded above");
                    if loaded.fenced.contains(&note.note_id) {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let Some(head) = loaded.heads.get(&note.note_id) else {
                        return Err(DomainError::ResourceNotFound.into());
                    };
                    let (facts, ancestry) = folder_cache
                        .build_resource_facts_tx(
                            tx,
                            &loaded.space,
                            &head.parent_folder_id,
                            head.doc_class,
                            head.memory_slot.as_ref(),
                            Some(head.note_id.clone()),
                            false,
                        )
                        .await?;
                    if ancestry.folder_lifecycle == notarium_core::model::Lifecycle::Purged {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let read_taint = authorize_head(
                        auth,
                        &ReplayResource::Read(note.note_id.clone()),
                        &facts,
                        crate::domain::common::combine_lifecycle(
                            head.lifecycle,
                            ancestry.folder_lifecycle,
                        ),
                    )?;
                    taint_bits |= take_pending_bits(read_taint);
                }
            }
            ReplayPolicy::Job(job, notes, kind) => {
                taint_bits |= take_pending_bits(
                    crate::peers::authorize_job_replay_tx(
                        tx,
                        &srec.space,
                        auth,
                        job.as_ref(),
                        notes,
                        kind.as_ref(),
                        self.archive_admission.as_deref(),
                    )
                    .await?,
                );
            }
            ReplayPolicy::Vault(targets, _)
            | ReplayPolicy::Documents(targets)
            | ReplayPolicy::Schema(targets) => {
                for target in targets {
                    taint_bits |= take_pending_bits(
                        authorize_resource(tx, srec, auth, target, self.ability_scope()).await?,
                    );
                }
            }
        }
        Ok(notarium_core::auth::PendingTaint::from_bits(taint_bits))
    }

    pub(crate) async fn authorize_replayed_outcome(
        &self,
        tx: &mut BackendConn<'_>,
        scope: &HistoryScope,
        canonical_seq: SpaceSeq,
        status: &str,
        response_blob: &[u8],
    ) -> Result<(), PortError> {
        if status != "completed" {
            return Ok(());
        }
        if let Some(ReplayAuthority {
            policy: ReplayPolicy::Memory { target, .. },
            ..
        }) = self.authority.as_deref()
        {
            let stored: crate::domain::memory::StoredMemoryAppend =
                crate::codec::decode_msgpack_bounded(
                    response_blob,
                    crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
                )
                .map_err(|err| {
                    crate::codec::internal_not_committed("decode_replayed_receipt", err.to_string())
                })?;
            if stored.value.note != target.note.note_id {
                return Err(corrupt_replayed_target(
                    "replayed memory receipt note mismatch",
                ));
            }
            let matched: Option<(i64,)> = match tx {
                BackendConn::Sqlite(conn) => sqlx::query_as(
                    "SELECT 1 FROM revisions
                     WHERE space_id = ? AND history_incarnation = ? AND rev_id = ?
                       AND entity_type = 'note' AND entity_key = ? AND visibility_seq = ?",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(stored.value.revision.as_str())
                .bind(stored.value.note.as_str())
                .bind(canonical_seq.get() as i64)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    crate::codec::internal_not_committed(
                        "sqlite_verify_memory_replay_rev",
                        err.to_string(),
                    )
                })?,
                BackendConn::Postgres(conn) => sqlx::query_as(
                    "SELECT 1::BIGINT FROM revisions
                     WHERE space_id = $1 AND history_incarnation = $2 AND rev_id = $3
                       AND entity_type = 'note' AND entity_key = $4 AND visibility_seq = $5",
                )
                .bind(scope.space_id.as_str())
                .bind(scope.incarnation.as_bytes().as_slice())
                .bind(stored.value.revision.as_str())
                .bind(stored.value.note.as_str())
                .bind(canonical_seq.get() as i64)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("pg_verify_memory_replay_rev", err))?,
            };
            if matched.is_none() {
                return Err(corrupt_replayed_target(
                    "replayed memory receipt revision does not match canonical sequence",
                ));
            }
            return Ok(());
        }
        if let Some(ReplayAuthority {
            auth,
            policy: ReplayPolicy::Vault(_, check),
            ..
        }) = self.authority.as_deref()
            && matches!(check.as_ref(), VaultReplayCheck::ObservationOutcome)
        {
            use crate::{domain::common::StoredExternalObsReceiptV1, vault};

            let receipt: StoredExternalObsReceiptV1 =
                crate::codec::decode_msgpack_bounded(response_blob, 16 * 1024)?;
            let Some((generation, root_identity)) = receipt.vault_binding else {
                return Err(vault::observation_changed());
            };
            if !vault::active_binding_tx(tx, scope, auth)
                .await?
                .is_some_and(|binding| {
                    binding.scope == *scope
                        && binding.generation == generation
                        && binding.root_identity == root_identity
                })
            {
                return Err(vault::observation_changed());
            }
            return Ok(());
        }
        if let Some(ReplayAuthority {
            policy: ReplayPolicy::ManageProject(expected_folder),
            ..
        }) = self.authority.as_deref()
        {
            let srec = load_space_record(tx, &scope.space_id).await?;
            srec.scope.check(scope)?;
            let stored: crate::domain::common::StoredCommittedFolderRevV1 =
                crate::codec::decode_msgpack_bounded(response_blob, 16 * 1024)?;
            if stored.value.folder.space_id != srec.space.id
                || stored.value.folder.folder_id != *expected_folder
            {
                return Err(corrupt_replayed_target(
                    "replayed project command folder receipt mismatch",
                ));
            }
            verify_folder_replay_revision_tx(
                tx,
                &srec.scope,
                &stored.value.folder.folder_id,
                &stored.value.revision,
                canonical_seq,
            )
            .await?;
            return Ok(());
        }
        let Some(ReplayAuthority {
            auth,
            policy: ReplayPolicy::Documents(targets),
            ..
        }) = self.authority.as_deref()
        else {
            return Ok(());
        };
        let has_placement = targets
            .iter()
            .any(|t| matches!(t, ReplayResource::CreateAt(..) | ReplayResource::MoveAt(..)));
        let has_ensured = targets
            .iter()
            .any(|t| matches!(t, ReplayResource::EnsureFolder(_)));
        let has_folder_subtree = targets
            .iter()
            .any(|t| matches!(t, ReplayResource::WriteFolderSubtree(..)));
        if !has_placement && !has_ensured && !has_folder_subtree {
            return Ok(());
        }
        let srec = load_space_record(tx, &scope.space_id).await?;
        srec.scope.check(scope)?;
        if has_ensured {
            let stored: crate::domain::common::StoredCommittedFolderRefV1 =
                crate::codec::decode_msgpack_bounded(response_blob, 16 * 1024)?;
            if stored.value.space_id != srec.space.id {
                return Err(DomainError::ResourceNotFound.into());
            }
            authorize_folder_tx(tx, &srec, auth, &stored.value.folder_id, false, false).await?;
            let created_seq: Option<(i64,)> = match tx {
                BackendConn::Sqlite(conn) => sqlx::query_as(
                    "SELECT created_seq FROM folder_heads WHERE space_id = ? AND folder_id = ?",
                )
                .bind(srec.space.id.as_str())
                .bind(stored.value.folder_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    crate::codec::internal_not_committed(
                        "sqlite_verify_ensured_folder_seq",
                        err.to_string(),
                    )
                })?,
                BackendConn::Postgres(conn) => sqlx::query_as(
                    "SELECT created_seq FROM folder_heads WHERE space_id = $1 AND folder_id = $2",
                )
                .bind(srec.space.id.as_str())
                .bind(stored.value.folder_id.as_str())
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    crate::runtime::pg_read_error("pg_verify_ensured_folder_seq", err)
                })?,
            };
            if created_seq.map(|(seq,)| seq) != Some(canonical_seq.get() as i64) {
                return Err(corrupt_replayed_target(
                    "replayed ensured folder does not match command sequence",
                ));
            }
        }
        if has_folder_subtree {
            let stored: crate::domain::common::StoredCommittedFolderRevV1 =
                crate::codec::decode_msgpack_bounded(response_blob, 16 * 1024)?;
            if stored.value.folder.space_id != srec.space.id {
                return Err(DomainError::ResourceNotFound.into());
            }
            if stored.value.contains_project && !auth.can_access_space_wide(&srec.space.id) {
                return Err(DomainError::ResourceNotFound.into());
            }
            verify_folder_replay_revision_tx(
                tx,
                &srec.scope,
                &stored.value.folder.folder_id,
                &stored.value.revision,
                canonical_seq,
            )
            .await?;
        }
        if !has_placement {
            return Ok(());
        }
        let stored: crate::domain::common::StoredCommittedNotePlacementV1 =
            crate::codec::decode_msgpack_bounded(response_blob, 16 * 1024)?;
        let parent = &stored.value.parent;
        for target in targets {
            let (note, expected_parent, class, slot) = match target {
                ReplayResource::CreateAt(note, exp_parent, orig_class) => {
                    (note, exp_parent.as_ref(), *orig_class, None)
                }
                ReplayResource::MoveAt(note, exp_parent) => {
                    let Some(head) = load_note_head_row_opt_tx(tx, &srec.space.id, note).await?
                    else {
                        return Err(DomainError::ResourceNotFound.into());
                    };
                    (note, exp_parent.as_ref(), head.doc_class, head.memory_slot)
                }
                _ => continue,
            };
            if expected_parent.is_some_and(|exp| exp != parent) {
                return Err(corrupt_replayed_target(
                    "replayed note placement parent does not match explicit destination",
                ));
            }
            verify_placement_replay_revision_tx(
                tx,
                &srec.scope,
                note,
                &stored.value.revision,
                canonical_seq,
                parent,
            )
            .await?;
            authorize_destination_tx(tx, &srec, auth, Some(parent), class, slot.as_ref(), false)
                .await?;
        }
        Ok(())
    }
}

async fn verify_folder_replay_revision_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    folder: &FolderId,
    revision: &notarium_core::ids::RevisionId,
    canonical_seq: SpaceSeq,
) -> Result<(), PortError> {
    let exists: Option<(i64,)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT 1 FROM revisions
             WHERE space_id = ? AND history_incarnation = ? AND rev_id = ?
               AND entity_type = 'folder' AND entity_key = ? AND visibility_seq = ?
             LIMIT 1",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(revision.as_str())
        .bind(folder.as_str())
        .bind(canonical_seq.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| {
            crate::codec::internal_not_committed("sqlite_verify_folder_replay_rev", err.to_string())
        })?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT 1::BIGINT FROM revisions
             WHERE space_id = $1 AND history_incarnation = $2 AND rev_id = $3
               AND entity_type = 'folder' AND entity_key = $4 AND visibility_seq = $5
             LIMIT 1",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(revision.as_str())
        .bind(folder.as_str())
        .bind(canonical_seq.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_verify_folder_replay_rev", err))?,
    };
    if exists.is_none() {
        return Err(corrupt_replayed_target(
            "replayed folder revision does not match historical revision at command sequence",
        ));
    }
    Ok(())
}

async fn verify_placement_replay_revision_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    note: &NoteId,
    revision: &notarium_core::ids::RevisionId,
    canonical_seq: SpaceSeq,
    parent: &FolderId,
) -> Result<(), PortError> {
    // Verify that `stored.value.parent` and `stored.value.revision` match the
    // historical revision committed at `canonical_seq` so tampered EnsureSuffix
    // receipts cannot substitute another accessible folder or revision token.
    let rev_metadata: Option<(Vec<u8>,)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(
            "SELECT metadata_msgpack FROM revisions
             WHERE space_id = ? AND history_incarnation = ? AND rev_id = ?
               AND entity_type = 'note' AND entity_key = ? AND visibility_seq = ?
             LIMIT 1",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(revision.as_str())
        .bind(note.as_str())
        .bind(canonical_seq.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| {
            crate::codec::internal_not_committed(
                "sqlite_verify_placement_replay_rev",
                err.to_string(),
            )
        })?,
        BackendConn::Postgres(conn) => sqlx::query_as(
            "SELECT metadata_msgpack FROM revisions
             WHERE space_id = $1 AND history_incarnation = $2 AND rev_id = $3
               AND entity_type = 'note' AND entity_key = $4 AND visibility_seq = $5
             LIMIT 1",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(revision.as_str())
        .bind(note.as_str())
        .bind(canonical_seq.get() as i64)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_verify_placement_replay_rev", err))?,
    };
    let Some((raw_meta,)) = rev_metadata else {
        return Err(corrupt_replayed_target(
            "replayed placement receipt missing matching historical note revision",
        ));
    };
    let env = crate::codec::RevisionMetadataEnvelope::decode(&raw_meta).map_err(|err| {
        crate::codec::internal_not_committed("decode_placement_replay_rev", err.to_string())
    })?;
    match env.payload {
        crate::codec::RevisionMetadataPayload::Note(rev_note)
            if rev_note.note_id == *note && rev_note.parent_folder_id == *parent =>
        {
            Ok(())
        }
        _ => Err(corrupt_replayed_target(
            "replayed placement receipt parent does not match historical revision",
        )),
    }
}

pub(crate) fn authorize_schema_space(
    auth: &EngineAuthContext,
    space: &Space,
) -> Result<(), PortError> {
    auth.authorize_space_write(space)?;
    if auth.spaces()[&space.id].project_root.is_some() {
        return Err(DomainError::SpaceReadOnly.into());
    }
    Ok(())
}

async fn authorize_folder_tx(
    tx: &mut BackendConn<'_>,
    srec: &SpaceRecord,
    auth: &EngineAuthContext,
    folder: &FolderId,
    subtree: bool,
    require_active: bool,
) -> Result<bool, PortError> {
    let class = auth.folder_mutation_class(&srec.space.id)?;
    let ancestry = load_folder_ancestry_tx(tx, &srec.space.id, folder, require_active).await?;
    if ancestry.folder_lifecycle == notarium_core::model::Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }
    auth.can_view_folder(&srec.space, ancestry.project.as_ref())?;
    if subtree && ancestry.project.as_ref() == Some(folder) {
        crate::domain::folders::authorize_project_space_write(auth, &srec.space)?;
    }
    let facts = ancestry.for_folder(&srec.space, class);
    auth.authorize_direct_write(&facts, &facts)?;
    if subtree {
        let facts =
            crate::domain::folders::authorize_folder_subtree_tx(tx, srec, folder, auth, true)
                .await?;
        return Ok(facts.contains_project);
    }
    Ok(false)
}

/// Placement commands store the exact parent in the sanitized receipt. This
/// lookup cannot deliver the note or admit a write through a locked folder.
pub(crate) async fn replay_note_placement_parent_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    identity: &CommandIdentitySpec,
    proof: &notarium_core::ports::NotePlacementReplayProof,
) -> Result<Option<FolderRef>, PortError> {
    use notarium_core::ports::NotePlacementReplayProof;

    if let Some(guard) = identity.canonical_effect() {
        guard.check()?;
    }
    let Some((srec, status, _, blob, canonical_seq)) =
        super::lookup_matching_command_receipt_tx(tx, scope, identity, false).await?
    else {
        return Ok(None);
    };
    if status != "completed" {
        return Ok(None);
    }
    let auth = identity
        .authority_auth()
        .ok_or(DomainError::ResourceNotFound)?;
    let stored: crate::domain::common::StoredCommittedNotePlacementV1 =
        crate::codec::decode_msgpack_bounded(&blob, 16 * 1024)?;
    stored.verify_replayed(scope, canonical_seq, identity)?;
    let (note, class, slot) = match proof {
        NotePlacementReplayProof::CreateAt(create) => (&create.note, create.class, None),
        NotePlacementReplayProof::Move { note, .. } => {
            let head = load_note_head_row_opt_tx(tx, &srec.space.id, note)
                .await?
                .ok_or(DomainError::ResourceNotFound)?;
            (note, head.doc_class, head.memory_slot)
        }
    };
    if note != &stored.value.note {
        return Err(DomainError::ResourceNotFound.into());
    }
    // A receipt cannot reveal a placement after purge or loss of note access.
    let source = ReplayResource::Read(note.clone());
    authorize_resource(tx, &srec, auth, &source, None)
        .await?
        .discard();
    let parent = stored.value.parent;
    verify_placement_replay_revision_tx(
        tx,
        &srec.scope,
        note,
        &stored.value.revision,
        canonical_seq,
        &parent,
    )
    .await?;
    authorize_destination_tx(tx, &srec, auth, Some(&parent), class, slot.as_ref(), true).await?;
    if let Some(guard) = identity.canonical_effect() {
        guard.check()?;
    }
    Ok(Some(FolderRef {
        space_id: srec.space.id,
        folder_id: parent,
    }))
}

async fn authorize_destination_tx(
    tx: &mut BackendConn<'_>,
    srec: &SpaceRecord,
    auth: &EngineAuthContext,
    parent: Option<&FolderId>,
    class: DocClass,
    memory_slot: Option<&notarium_core::ports::MemorySlotBinding>,
    witness_only: bool,
) -> Result<
    (
        notarium_core::auth::ResourceFacts,
        crate::domain::common::FolderAncestryFacts,
    ),
    PortError,
> {
    let (mut facts, ancestry) = build_resource_facts_tx(
        tx,
        &srec.space,
        parent.unwrap_or(&srec.root_folder_id),
        class,
        memory_slot,
        None,
        false,
    )
    .await?;
    if ancestry.folder_lifecycle == notarium_core::model::Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }
    if witness_only {
        auth.can_view_folder(&srec.space, ancestry.project.as_ref())?;
        facts.folder_write_locked = false;
    }
    auth.authorize_direct_write(&facts, &facts)?;
    Ok((facts, ancestry))
}

fn authorize_static_resources(
    auth: &EngineAuthContext,
    space: &Space,
    targets: &[ReplayResource],
) -> Result<(), PortError> {
    for target in targets {
        match target {
            ReplayResource::SpaceWideWrite => {
                auth.folder_mutation_class(&space.id)?;
                crate::domain::folders::authorize_project_space_write(auth, space)?;
            }
            ReplayResource::EnsureFolder(_)
            | ReplayResource::WriteFolder(_)
            | ReplayResource::WriteFolderSubtree(..) => {
                auth.folder_mutation_class(&space.id)?;
            }
            ReplayResource::Create(_, _, class)
            | ReplayResource::CreateAt(_, _, class)
            | ReplayResource::WriteUnpurgedClass(_, class) => {
                if matches!(auth.kind(), notarium_core::auth::PrincipalKind::Keeper(_))
                    && *class == DocClass::Skill
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                auth.authorize_direct_class_write(space, *class, false)?;
            }
            ReplayResource::Write(_)
            | ReplayResource::WriteUnpurged(_)
            | ReplayResource::Read(_)
            | ReplayResource::View(_)
            | ReplayResource::Move(..)
            | ReplayResource::MoveAt(..)
            | ReplayResource::ReadLinkFolder(..) => {}
        }
    }
    Ok(())
}

async fn authorize_resource(
    tx: &mut BackendConn<'_>,
    srec: &SpaceRecord,
    auth: &EngineAuthContext,
    target: &ReplayResource,
    ability_scope: Option<&AbilityScope>,
) -> Result<notarium_core::auth::PendingTaint, PortError> {
    let note = match target {
        ReplayResource::SpaceWideWrite => {
            return Ok(notarium_core::auth::PendingTaint::CLEAN);
        }
        ReplayResource::EnsureFolder(base) => {
            authorize_folder_tx(tx, srec, auth, base, false, false).await?;
            return Ok(notarium_core::auth::PendingTaint::CLEAN);
        }
        ReplayResource::WriteFolder(folder) => {
            let folder = folder.as_ref().unwrap_or(&srec.root_folder_id);
            authorize_folder_tx(tx, srec, auth, folder, false, false).await?;
            return Ok(notarium_core::auth::PendingTaint::CLEAN);
        }
        ReplayResource::WriteFolderSubtree(folder, live_contains_project) => {
            if authorize_folder_tx(tx, srec, auth, folder, true, false).await? {
                live_contains_project.store(true, std::sync::atomic::Ordering::Release);
            }
            return Ok(notarium_core::auth::PendingTaint::CLEAN);
        }
        ReplayResource::ReadLinkFolder(folder, source) => {
            let head =
                crate::domain::common::load_note_head_row_tx(tx, &srec.space.id, source).await?;
            let ancestry = load_folder_ancestry_tx(tx, &srec.space.id, folder, false).await?;
            let facts = ancestry.for_folder(&srec.space, head.doc_class);
            if ancestry.folder_lifecycle == notarium_core::model::Lifecycle::Purged {
                return Err(DomainError::ResourceNotFound.into());
            }
            return Ok(auth.check_read(&facts)?);
        }
        ReplayResource::View(note) => {
            let (_, taint) =
                crate::domain::board::authorized_view_head(tx, &srec.space, auth, note).await?;
            return Ok(taint);
        }
        ReplayResource::Read(note)
        | ReplayResource::Write(note)
        | ReplayResource::WriteUnpurged(note)
        | ReplayResource::WriteUnpurgedClass(note, _)
        | ReplayResource::Create(note, ..)
        | ReplayResource::CreateAt(note, ..)
        | ReplayResource::Move(note, ..)
        | ReplayResource::MoveAt(note, ..) => note,
    };
    if matches!(
        target,
        ReplayResource::Read(_)
            | ReplayResource::WriteUnpurged(_)
            | ReplayResource::WriteUnpurgedClass(..)
            | ReplayResource::Create(..)
            | ReplayResource::CreateAt(..)
            | ReplayResource::Move(..)
            | ReplayResource::MoveAt(..)
    ) && crate::runtime::is_note_purge_fenced_tx(tx, &srec.space.id, note.as_str()).await?
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let Some(head) = load_note_head_row_opt_tx(tx, &srec.space.id, note).await? else {
        return Err(DomainError::ResourceNotFound.into());
    };
    let ancestry =
        load_folder_ancestry_tx(tx, &srec.space.id, &head.parent_folder_id, false).await?;
    let orig_create_ancestry = match target {
        ReplayResource::CreateAt(_, _, orig_class) if *orig_class != head.doc_class => {
            Some((*orig_class, ancestry.clone()))
        }
        _ => None,
    };
    let project_memory = if head.lifecycle == notarium_core::model::Lifecycle::Purged
        && head.doc_class == DocClass::AgentMemory
        && head.parent_folder_id == srec.root_folder_id
    {
        crate::domain::purge::was_project_memory_tx(tx, &srec.space.id, note).await?
    } else {
        head.memory_slot
            .as_ref()
            .is_some_and(|slot| slot.is_project())
    };
    let (facts, ancestry) = ancestry.for_resource_scope(
        &srec.space,
        head.doc_class,
        project_memory,
        Some(head.note_id.clone()),
    );
    if ancestry.folder_lifecycle == notarium_core::model::Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }
    let taint = authorize_head(
        auth,
        target,
        &facts,
        crate::domain::common::combine_lifecycle(head.lifecycle, ancestry.folder_lifecycle),
    )?;
    // Link preconditions describe the source. Its read-only target
    // can be an ordinary document in another project.
    if !matches!(target, ReplayResource::Read(_)) {
        crate::catalog::abilities::check_ability_scope(&facts, &ancestry, ability_scope)?;
    }
    if let Some((orig_class, orig_ancestry)) = orig_create_ancestry {
        let (orig_facts, _) = orig_ancestry.for_resource_scope(
            &srec.space,
            orig_class,
            false,
            Some(head.note_id.clone()),
        );
        auth.authorize_direct_write(&orig_facts, &orig_facts)?;
    }
    if let Some((parent, class)) = destination(target, Some(head.doc_class)) {
        authorize_destination_tx(
            tx,
            srec,
            auth,
            parent,
            class,
            head.memory_slot.as_ref(),
            false,
        )
        .await?;
    }
    Ok(taint)
}

fn destination(
    target: &ReplayResource,
    current: Option<DocClass>,
) -> Option<(Option<&FolderId>, DocClass)> {
    match target {
        ReplayResource::Create(_, parent, class) => Some((parent.as_ref(), *class)),
        ReplayResource::CreateAt(_, Some(parent), class) => Some((Some(parent), *class)),
        ReplayResource::Move(_, parent) => Some((parent.as_ref(), current?)),
        ReplayResource::MoveAt(_, Some(parent)) => Some((Some(parent), current?)),
        _ => None,
    }
}

fn authorize_head(
    auth: &EngineAuthContext,
    target: &ReplayResource,
    facts: &ResourceFacts,
    lifecycle: notarium_core::model::Lifecycle,
) -> Result<notarium_core::auth::PendingTaint, PortError> {
    if matches!(
        target,
        ReplayResource::Read(_)
            | ReplayResource::WriteUnpurged(_)
            | ReplayResource::WriteUnpurgedClass(..)
            | ReplayResource::Create(..)
            | ReplayResource::CreateAt(..)
            | ReplayResource::Move(..)
            | ReplayResource::MoveAt(..)
    ) && lifecycle == notarium_core::model::Lifecycle::Purged
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    if matches!(target, ReplayResource::Read(_)) {
        Ok(auth.check_read(facts)?)
    } else {
        auth.authorize_direct_write(facts, facts)?;
        Ok(notarium_core::auth::PendingTaint::CLEAN)
    }
}
