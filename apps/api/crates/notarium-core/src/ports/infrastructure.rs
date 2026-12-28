use super::{PortFuture, PortStream, context::*, provider::ProviderRuntimeEpochs, types::*};
use crate::{
    DomainError, DomainResult,
    classes::{DocClass, ProviderPart},
    error::ValidationReason,
    ids::*,
    model::*,
    patch::*,
    query::FieldFilterAstV1,
    receipt::*,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub trait StructuralSnapshot: Send + Sync {
    fn cut(&self) -> &SnapshotCut;
    fn lookup(&self, note: &NoteId) -> DomainResult<Option<DenseNodeId>>;
    fn note_id(&self, node: DenseNodeId) -> DomainResult<NoteId>;
    fn doc_class(&self, node: DenseNodeId) -> DomainResult<DocClass>;
    fn folder_subtree<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, DenseNodeIter<'a>>;
    /// Return the active folder itself followed by its active descendants.
    fn folder_descendants<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, Vec<FolderId>>;
    /// Include the folder itself when it is an active project root.
    fn enclosing_project<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, Option<FolderId>>;
    /// Validate against the snapshot's field schema. Return `None` when the
    /// predicate does not restrict the note set.
    fn filter_notes<'a>(
        &'a self,
        filter: &'a FieldFilterAstV1,
    ) -> PortFuture<'a, Option<DenseNodeIter<'a>>>;
    /// Validate filter syntax and declared fields against the snapshot's schema
    /// without materializing the matching note set.
    fn validate_filter<'a>(&'a self, filter: &'a FieldFilterAstV1) -> PortFuture<'a, ()>;
    fn outgoing(&self, node: DenseNodeId) -> DomainResult<DenseNodeIter<'_>>;
    fn incoming(&self, node: DenseNodeId) -> DomainResult<DenseNodeIter<'_>>;
    /// Compact visible note set matching `filter` that avoids `O(N)` node-vector
    /// expansion across the projection -> search boundary. The default fallback
    /// collects `filter_notes`; production snapshots and scale harnesses should
    /// override this with a compact bitmap representation. Return `None` when the
    /// predicate does not restrict the note set. If `exclude_space_service`
    /// is set, apply the service mask before ranking or return `NotReady`.
    fn filter_note_set<'a>(
        &'a self,
        filter: &'a FieldFilterAstV1,
        exclude_space_service: bool,
    ) -> PortFuture<'a, Option<DenseNodeSet>> {
        Box::pin(async move {
            // Only a snapshot with the assignment mask can satisfy this request.
            if exclude_space_service {
                return Err(DomainError::validation(ValidationReason::NotReady).into());
            }
            Ok(self
                .filter_notes(filter)
                .await?
                .map(|iter| DenseNodeSet::Ids(iter.collect())))
        })
    }
    /// Compact visible note set in `folder`'s subtree that avoids `O(N)`
    /// node-vector expansion across the projection -> search boundary. The
    /// default fallback collects `folder_subtree`; production snapshots and scale
    /// harnesses should override this with a compact bitmap representation.
    fn folder_subtree_set<'a>(&'a self, folder: &'a FolderId) -> PortFuture<'a, DenseNodeSet> {
        Box::pin(async move {
            Ok(DenseNodeSet::Ids(
                self.folder_subtree(folder).await?.collect(),
            ))
        })
    }
    /// Collect the first visible neighbors in each direction, outgoing first.
    /// A live projection waits out writer holds before returning the bounded page.
    fn neighbor_page(
        &self,
        node: DenseNodeId,
        per_direction: PageLimit,
    ) -> PortFuture<'_, Vec<DenseNodeId>> {
        Box::pin(async move {
            let limit = usize::from(per_direction.get());
            Ok(self
                .outgoing(node)?
                .take(limit)
                .chain(self.incoming(node)?.take(limit))
                .collect())
        })
    }
    /// Wait for the live visibility fence to become readable within the snapshot's budget.
    fn wait_ready(&self) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}
/// Narrow current visibility using the same placement rules as the selected cut.
#[derive(Clone, Copy, Default)]
pub struct NotePlacementFilter<'a> {
    pub folder: Option<&'a FolderId>,
    pub exclude_space_service: bool,
}

pub trait StructuralReadPort: Send + Sync {
    fn acquire_snapshot(
        &self,
        ctx: SpaceContext,
        causal: CausalBasis,
    ) -> PortFuture<'_, Box<dyn StructuralSnapshot>>;
    /// Return current visibility and placement in request order at one live head.
    /// A hidden filter folder matches no notes, even in an authorized child project.
    fn filter_live_visible<'a>(
        &'a self,
        ctx: &'a SpaceContext,
        notes: &'a [NoteId],
        placement: NotePlacementFilter<'a>,
    ) -> PortFuture<'a, Vec<bool>>;
    /// Preserve request ordering, including absent/hidden rows.
    fn hydrate(
        &self,
        ctx: SpaceContext,
        cut: SnapshotCut,
        notes: Vec<NoteId>,
    ) -> PortFuture<'_, Vec<Option<NoteCard>>>;
}

#[derive(Clone, Debug)]
pub enum ChangeNotice {
    Advanced(ChangeCursor),
    Lagged { resume: ChangeCursor },
    SeedRequired { cutoff: ChangeCursor },
    PurgeResync { cutoff: ChangeCursor },
    Resync { scope: HistoryScope },
}
pub trait ChangeSubscription: Send {
    fn processed(&self) -> &ChangeCursor;
    fn next(&mut self) -> PortFuture<'_, Option<ChangeNotice>>;
    fn acknowledge(&mut self, processed: ChangeCursor) -> PortFuture<'_, ()>;
}
pub trait ChangeBroadcast: Send + Sync {
    fn subscribe(
        &self,
        ctx: MaintenanceContext,
        after: ChangeCursor,
    ) -> PortFuture<'_, Box<dyn ChangeSubscription>>;
    fn catch_up(
        &self,
        ctx: MaintenanceContext,
        request: ChangeRead,
    ) -> PortFuture<'_, ChangeReadResult>;
}

#[derive(Clone)]
pub struct EmbeddingQueryInput {
    pub text: String,
    pub tokens: u32,
    pub classes: BTreeSet<DocClass>,
    pub project_scope: Option<FolderRef>,
    /// The requested search folder, whose live placement constrains project consent.
    pub folder: Option<FolderId>,
}
impl std::fmt::Debug for EmbeddingQueryInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddingQueryInput")
            .field("tokens", &self.tokens)
            .field("classes", &self.classes)
            .field("project_scope", &self.project_scope)
            .field("folder", &self.folder)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Debug)]
pub enum EmbeddingInput {
    Part(ProviderPart),
    Query(EmbeddingQueryInput),
}
impl EmbeddingInput {
    pub fn text(&self) -> &str {
        match self {
            Self::Part(part) => part.text(),
            Self::Query(query) => &query.text,
        }
    }
}
/// How the recipient of an embedding request was selected.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub enum EmbeddingSelection {
    #[default]
    Explicit,
    /// Pin the configured scope of the Space default even when the query itself
    /// is narrower. Model fallback can use another model at the same recipient.
    SearchDefault { project: Option<FolderRef> },
}

#[derive(Clone, Debug)]
pub struct EmbeddingRequest {
    pub intent: CommandKey,
    pub model: ModelProfileId,
    pub provider: ProviderResourceId,
    pub project: Option<FolderRef>,
    pub inputs: Vec<EmbeddingInput>,
    pub declared_tokens: u32,
    pub selection: EmbeddingSelection,
    runtime_epochs: Option<ProviderRuntimeEpochs>,
}
impl EmbeddingRequest {
    pub fn parts(
        intent: CommandKey,
        model: ModelProfileId,
        provider: ProviderResourceId,
        project: Option<FolderRef>,
        chunks: Vec<ProviderPart>,
        declared_tokens: u32,
    ) -> Self {
        Self {
            intent,
            model,
            provider,
            project,
            inputs: chunks.into_iter().map(EmbeddingInput::Part).collect(),
            declared_tokens,
            selection: EmbeddingSelection::Explicit,
            runtime_epochs: None,
        }
    }

    pub fn query(
        intent: CommandKey,
        model: ModelProfileId,
        provider: ProviderResourceId,
        input: EmbeddingQueryInput,
    ) -> Self {
        Self {
            intent,
            model,
            provider,
            project: input.project_scope.clone(),
            declared_tokens: input.tokens,
            inputs: vec![EmbeddingInput::Query(input)],
            selection: EmbeddingSelection::Explicit,
            runtime_epochs: None,
        }
    }

    /// Bind an indexed vector's input to the resolved provider configuration.
    pub fn with_runtime_epochs(mut self, epochs: ProviderRuntimeEpochs) -> Self {
        self.runtime_epochs = Some(epochs);
        self
    }

    pub fn runtime_epochs(&self) -> Option<ProviderRuntimeEpochs> {
        self.runtime_epochs
    }

    /// Provider owners check this before dispatch, then enforce their real model
    /// tokenizer and service budget. Declared tokens never replace actual counting.
    pub fn validate(&self) -> DomainResult<()> {
        if let EmbeddingSelection::SearchDefault {
            project: Some(expected),
        } = &self.selection
            && self.project.as_ref() != Some(expected)
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if !(1..=256).contains(&self.inputs.len()) {
            return Err(DomainError::validation(ValidationReason::InvalidLimit));
        }
        let mut total = 0u32;
        for input in &self.inputs {
            let tokens = match input {
                EmbeddingInput::Part(part) => {
                    if part.provider() != &self.provider || part.part().model() != &self.model {
                        return Err(DomainError::validation(ValidationReason::ScopeMismatch));
                    }
                    part.part().tokens()
                }
                EmbeddingInput::Query(query) => {
                    if query.project_scope != self.project {
                        return Err(DomainError::validation(ValidationReason::ScopeMismatch));
                    }
                    if query.text.trim().is_empty() || query.text.len() > 32 * 1024 {
                        return Err(DomainError::validation(ValidationReason::InvalidLimit));
                    }
                    if query.classes.is_empty() || query.classes.contains(&DocClass::EncryptedNote)
                    {
                        return Err(DomainError::validation(
                            ValidationReason::ClassEgressForbidden,
                        ));
                    }
                    if query.tokens == 0 {
                        return Err(DomainError::validation(
                            ValidationReason::TokenBudgetExceeded,
                        ));
                    }
                    query.tokens
                }
            };
            total = total
                .checked_add(tokens)
                .ok_or_else(|| DomainError::validation(ValidationReason::TokenBudgetExceeded))?;
        }
        if total != self.declared_tokens {
            return Err(DomainError::validation(
                ValidationReason::TokenBudgetExceeded,
            ));
        }
        Ok(())
    }
}
#[derive(Clone, Debug)]
pub struct EmbeddingResult {
    pub model: ModelProfileId,
    pub dimension: u32,
    pub vectors: Vec<Result<Vec<f32>, DomainError>>,
    pub usage: super::provider::ProviderUsage,
}
pub trait EmbeddingProviderPort: Send + Sync {
    /// Resolve current disclosure for the exact provider, model and query scope.
    fn query_disclosure(
        &self,
        _ctx: SpaceContext,
        _provider: ProviderResourceId,
        _model: ModelProfileId,
        _project: Option<FolderRef>,
        _folder: Option<FolderId>,
    ) -> PortFuture<'_, BTreeSet<DocClass>> {
        Box::pin(async { Err(DomainError::AccessDenied.into()) })
    }

    fn embed(
        &self,
        ctx: SpaceContext,
        request: EmbeddingRequest,
    ) -> PortFuture<'_, EmbeddingResult>;
}

/// Trusted capability for the planner currently registered by the composition root.
/// ```compile_fail
/// use notarium_core::ports::BoardPlannerAuthority;
/// let _: BoardPlannerAuthority = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Clone, Debug)]
pub struct BoardPlannerAuthority(Arc<()>);
impl BoardPlannerAuthority {
    pub fn admit() -> Self {
        Self(Arc::new(()))
    }
    pub fn matches(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardGroupFieldKind {
    String,
    Bool,
    Number,
    Date,
    Timestamp,
    Scalar,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "placement", rename_all = "snake_case", deny_unknown_fields)]
pub enum SemanticPlacement {
    InGroup {
        group: GroupKey,
        #[serde(deserialize_with = "super::control::deserialize_required_option")]
        predecessor: Option<NoteId>,
        #[serde(deserialize_with = "super::control::deserialize_required_option")]
        successor: Option<NoteId>,
    },
    OutsideView,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvaluatedBoardRow {
    pub note: NoteId,
    pub expected_note: RevisionId,
    pub expected_rank: RankExpectation,
    pub base_order_binding: ContentDigest,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvaluatedBoardGroup {
    pub group: GroupKey,
    pub rows: Vec<EvaluatedBoardRow>,
}

/// Non-deserializable semantic facts attested by the registered board planner.
/// ```compile_fail
/// use notarium_core::ports::BoardMoveFacts;
/// let _: BoardMoveFacts = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Clone, Debug)]
pub struct BoardMoveFacts {
    authority: BoardPlannerAuthority,
    scope: HistoryScope,
    cutoff: SpaceSeq,
    view: ViewRef,
    view_revision: RevisionId,
    schema_revision: Option<RevisionId>,
    descriptor_fingerprint: ContentDigest,
    group_field: String,
    group_field_kind: BoardGroupFieldKind,
    groups: Vec<EvaluatedBoardGroup>,
    before_placement: SemanticPlacement,
    base_order_binding: ContentDigest,
    after_eligible_in_group: bool,
}
impl PartialEq for BoardMoveFacts {
    fn eq(&self, other: &Self) -> bool {
        self.authority.matches(&other.authority)
            && self.scope == other.scope
            && self.cutoff == other.cutoff
            && self.view == other.view
            && self.view_revision == other.view_revision
            && self.schema_revision == other.schema_revision
            && self.descriptor_fingerprint == other.descriptor_fingerprint
            && self.group_field == other.group_field
            && self.group_field_kind == other.group_field_kind
            && self.groups == other.groups
            && self.before_placement == other.before_placement
            && self.base_order_binding == other.base_order_binding
            && self.after_eligible_in_group == other.after_eligible_in_group
    }
}
impl Eq for BoardMoveFacts {}

pub struct BoardMoveFactsSpec {
    pub scope: HistoryScope,
    pub cutoff: SpaceSeq,
    pub view: ViewRef,
    pub view_revision: RevisionId,
    pub schema_revision: Option<RevisionId>,
    pub descriptor_fingerprint: ContentDigest,
    pub group_field: String,
    pub group_field_kind: BoardGroupFieldKind,
    pub groups: Vec<EvaluatedBoardGroup>,
    pub before_placement: SemanticPlacement,
    pub base_order_binding: ContentDigest,
    pub after_eligible_in_group: bool,
}
impl BoardMoveFacts {
    pub fn attest(authority: &BoardPlannerAuthority, spec: BoardMoveFactsSpec) -> Self {
        Self {
            authority: authority.clone(),
            scope: spec.scope,
            cutoff: spec.cutoff,
            view: spec.view,
            view_revision: spec.view_revision,
            schema_revision: spec.schema_revision,
            descriptor_fingerprint: spec.descriptor_fingerprint,
            group_field: spec.group_field,
            group_field_kind: spec.group_field_kind,
            groups: spec.groups,
            before_placement: spec.before_placement,
            base_order_binding: spec.base_order_binding,
            after_eligible_in_group: spec.after_eligible_in_group,
        }
    }
    pub fn verify_authority(&self, expected: &BoardPlannerAuthority) -> DomainResult<()> {
        if self.authority.matches(expected) {
            Ok(())
        } else {
            Err(DomainError::validation(ValidationReason::InvalidAuthority))
        }
    }
    pub fn scope(&self) -> &HistoryScope {
        &self.scope
    }
    pub fn cutoff(&self) -> SpaceSeq {
        self.cutoff
    }
    pub fn view(&self) -> &ViewRef {
        &self.view
    }
    pub fn view_revision(&self) -> &RevisionId {
        &self.view_revision
    }
    pub fn schema_revision(&self) -> Option<&RevisionId> {
        self.schema_revision.as_ref()
    }
    pub fn descriptor_fingerprint(&self) -> ContentDigest {
        self.descriptor_fingerprint
    }
    pub fn group_field(&self) -> &str {
        &self.group_field
    }
    pub fn group_field_kind(&self) -> BoardGroupFieldKind {
        self.group_field_kind
    }
    pub fn groups(&self) -> &[EvaluatedBoardGroup] {
        &self.groups
    }
    pub fn before_placement(&self) -> &SemanticPlacement {
        &self.before_placement
    }
    pub fn base_order_binding(&self) -> ContentDigest {
        self.base_order_binding
    }
    pub fn after_eligible_in_group(&self) -> bool {
        self.after_eligible_in_group
    }
}

pub trait BoardMutationFactsProvider: Send + Sync {
    fn evaluate_move<'a>(
        &'a self,
        authority: &'a BoardPlannerAuthority,
        ctx: SpaceContext,
        cutoff: Option<SpaceSeq>,
        intent: MoveBoardCard,
    ) -> PortFuture<'a, BoardMoveFacts>;
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultFileStamp {
    pub identity: ContentDigest,
    pub size: u64,
    pub mtime_seconds: i64,
    pub mtime_nanos: u32,
    pub digest: ContentDigest,
}

/// File evidence provided by the vault and forwarded to the canonical writer.
#[derive(Clone, Debug, Serialize)]
pub struct VaultObservationCommit {
    pub prior: ContentDigest,
    pub observed: VaultFileStamp,
    pub claimed_note: bool,
}

#[derive(Clone, Debug)]
pub enum InterceptedPayload {
    EditNote {
        note: NoteId,
        plan: crate::patch::CarrierPatchPlan,
        body: BodyPatchPlan,
        header: HeaderMutation,
    },
    MoveBoardCard {
        card: MoveBoardCard,
        facts: Box<BoardMoveFacts>,
    },
    ExternalObservation {
        observation: ExternalObservation,
        body: BodyPatchPlan,
        header: HeaderMutation,
        vault_commit: Option<VaultObservationCommit>,
    },
}
#[derive(Clone, Debug)]
pub struct InterceptedMutation {
    pub context: SpaceContext,
    pub identity: CommandIdentity,
    pub preconditions: Preconditions,
    pub payload: InterceptedPayload,
}
/// Committed canonical outcome returned directly by a live room after it applies
/// an intercepted mutation, avoiding a redundant receipt read-back.
#[derive(Debug)]
pub enum InterceptedOutcome {
    NoteRevision(Committed<NoteRevision>),
    ExternalObservation(ExternalObservationResult),
    BoardMove(Committed<BoardMoveResult>),
}
#[derive(Debug)]
pub enum InterceptionResult {
    /// Exact canonical outcome applied by the live room.
    Applied(Box<InterceptedOutcome>),
    ClosedRoomReservation(ClosedRoomReservation),
    Conflict(DomainError),
}
#[derive(Debug)]
pub enum RollbackReservation {
    Closed(ClosedRoomReservation),
    SkippedRoomActive,
}
#[derive(Clone, Debug)]
pub enum FilenamePin {
    Unpinned,
    Pinned {
        note: NoteId,
        /// The room's canonical slug, without a filesystem extension.
        filename: String,
        lease: LeaseEpoch,
    },
}
pub trait LiveCollabInterceptor: Send + Sync {
    fn intercept(&self, request: InterceptedMutation) -> PortFuture<'_, InterceptionResult>;
    fn reserve_rollback(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        identity: CommandIdentity,
    ) -> PortFuture<'_, RollbackReservation>;
    fn filename_pin(&self, ctx: SpaceContext, note: NoteId) -> PortFuture<'_, FilenamePin>;

    /// Non-blocking fast check returning a closed-room reservation when no local
    /// room slot is open, opening, or fenced. Returning `None` falls back to
    /// the full async `intercept` path.
    fn try_closed_room_reservation(
        &self,
        _scope: &HistoryScope,
        _note: &NoteId,
        _identity: &CommandIdentity,
    ) -> Option<ClosedRoomReservation> {
        None
    }

    /// Non-blocking hint indicating whether this interceptor currently tracks any
    /// active or opening room in `space`. Defaults to `true` (conservative).
    fn space_has_live_rooms(&self, _space: &SpaceId) -> bool {
        true
    }
}

/// Linear reservation. The runtime owns the lock that protects the corresponding fence.
#[derive(Debug)]
pub struct ClosedRoomReservation {
    note: NoteId,
    identity: CommandIdentity,
    epoch: LeaseEpoch,
    table_pin: Option<Arc<u64>>,
}
impl ClosedRoomReservation {
    /// Attaches the runtime fence table's slot/eviction generation pin while
    /// this reservation is in flight.
    pub fn attach_table_pin(&mut self, pin: Arc<u64>) {
        self.table_pin = Some(pin);
    }
    /// Returns the runtime fence table generation recorded when this
    /// reservation was minted (`0` if minted directly outside a table).
    pub fn table_gen(&self) -> u64 {
        self.table_pin.as_deref().copied().unwrap_or(0)
    }
    /// Releases the runtime eviction pin once the fence lock is held.
    pub fn release_pin(&mut self) {
        self.table_pin = None;
    }
}
#[derive(Debug)]
pub struct CommitPermit {
    pub note: NoteId,
    pub identity: CommandIdentity,
    pub epoch: LeaseEpoch,
}
/// Pure transition kernel; storage applies consume and commit under one fence lock.
#[derive(Clone, Debug)]
pub struct RoomFenceState {
    note: NoteId,
    scope: HistoryScope,
    epoch: LeaseEpoch,
    active: bool,
}
impl RoomFenceState {
    pub fn new(note: NoteId, scope: HistoryScope, epoch: LeaseEpoch) -> Self {
        Self {
            note,
            scope,
            epoch,
            active: false,
        }
    }
    /// Current runtime fence, including epochs consumed by direct-write reservations.
    pub fn epoch(&self) -> LeaseEpoch {
        self.epoch
    }
    pub fn is_active(&self) -> bool {
        self.active
    }
    pub fn open(&mut self) -> DomainResult<()> {
        self.epoch = self.epoch.checked_next()?;
        self.active = true;
        Ok(())
    }
    pub fn close(&mut self) -> DomainResult<()> {
        self.epoch = self.epoch.checked_next()?;
        self.active = false;
        Ok(())
    }
    pub fn reserve(&self, identity: CommandIdentity) -> DomainResult<RollbackReservation> {
        self.scope.check(&identity.scope)?;
        if self.active {
            Ok(RollbackReservation::SkippedRoomActive)
        } else {
            Ok(RollbackReservation::Closed(ClosedRoomReservation {
                note: self.note.clone(),
                identity,
                epoch: self.epoch,
                table_pin: None,
            }))
        }
    }
    pub fn consume(
        &mut self,
        reservation: ClosedRoomReservation,
        identity: &CommandIdentity,
    ) -> DomainResult<CommitPermit> {
        self.scope.check(&identity.scope)?;
        if self.active
            || self.epoch != reservation.epoch
            || self.note != reservation.note
            || identity != &reservation.identity
        {
            return Err(DomainError::validation(ValidationReason::SourceMismatch));
        }
        self.epoch = self.epoch.checked_next()?;
        Ok(CommitPermit {
            note: reservation.note,
            identity: reservation.identity,
            epoch: self.epoch,
        })
    }
}

#[derive(Clone, Debug)]
pub struct BoardDelta {
    pub scope: HistoryScope,
    pub seq: SpaceSeq,
    pub view: ViewRef,
    pub groups: Vec<GroupCount>,
    pub ranks: Vec<(NoteId, String)>,
}
#[derive(Clone, Debug)]
pub enum SpaceEventKind {
    Changed(Change),
    Board(BoardDelta),
    GraphSettled { generation: ProjectionGeneration },
    Job(ContentJob),
    Lifecycle(crate::auth::SpaceLifecycle),
    ResyncRequired,
}
#[derive(Clone, Debug)]
pub struct SpaceEvent {
    pub scope: HistoryScope,
    pub seq: SpaceSeq,
    pub kind: SpaceEventKind,
}
pub trait EventBusPort: Send + Sync {
    fn publish(&self, ctx: MaintenanceContext, event: SpaceEvent) -> PortFuture<'_, ()>;
    fn subscribe(
        &self,
        ctx: SpaceContext,
        after: ChangeCursor,
    ) -> PortFuture<'_, Box<dyn PortStream<SpaceEvent>>>;
}
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(
    tag = "kind",
    content = "target",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RevocationSelector {
    Principal(PrincipalId),
    Session(AuthSessionId),
    Credential(CredentialId),
    ProviderResource(ProviderResourceId),
    SearchEmbeddingDefault(SpaceId),
    ProviderCall(RequestId),
    Schedule(ScheduleId),
    ScheduledRun(AgentRunId),
    AgentRun {
        space: SpaceId,
        run: AgentRunId,
    },
    Grant(GrantId),
    OAuthGrant(OAuthGrantId),
    OAuthFamily(OAuthFamilyId),
    OAuthAccess(CredentialTokenId),
    Membership {
        space: SpaceId,
        principal: PrincipalId,
    },
    Space(SpaceId),
}
impl RevocationSelector {
    pub fn is_v1(&self) -> bool {
        match self {
            Self::Principal(_)
            | Self::SearchEmbeddingDefault(_)
            | Self::OAuthAccess(_)
            | Self::Membership { .. }
            | Self::Space(_) => true,
            Self::Session(id) => id.is_v1(),
            Self::Credential(id) => id.is_v1(),
            Self::ProviderResource(id) => id.is_v1(),
            Self::ProviderCall(id) => id.is_v1(),
            Self::Schedule(id) => id.is_v1(),
            Self::ScheduledRun(id) => id.is_v1(),
            Self::AgentRun { run, .. } => run.is_v1(),
            Self::Grant(id) => id.is_v1(),
            Self::OAuthGrant(id) => id.is_v1(),
            Self::OAuthFamily(id) => id.is_v1(),
        }
    }
}
pub type AuthorityVersion = u64;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionedSelector {
    pub selector: RevocationSelector,
    pub observed_version: AuthorityVersion,
}

impl VersionedSelector {
    pub const fn new(selector: RevocationSelector, observed_version: AuthorityVersion) -> Self {
        Self {
            selector,
            observed_version,
        }
    }

    pub const fn terminal(selector: RevocationSelector) -> Self {
        Self {
            selector,
            observed_version: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevocationReason {
    Logout,
    Expired,
    PermissionChanged,
    SpaceClosed,
    CredentialRemoved,
}
/// Transaction lock shared by canonical archive effects and Control delivery.
/// Both Cloud participants use the same primary PostgreSQL database.
pub const ARCHIVE_REVOCATION_FENCE: i64 = 0x4e54_4152_435f_5631;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RevocationNotice {
    pub selector: RevocationSelector,
    pub authority_version: AuthorityVersion,
    pub reason: RevocationReason,
}

pub trait RevocationSubscriber: Send + Sync {
    fn on_revocation<'a>(
        &'a self,
        ctx: MaintenanceContext,
        notice: RevocationNotice,
    ) -> PortFuture<'a, ()>;

    /// Return `false` once a weak-backed subscriber's owner has been dropped so
    /// the revocation registry can prune dead subscriptions on subsequent writes.
    fn is_alive(&self) -> bool {
        true
    }
}

pub trait SessionRevocationPort: Send + Sync {
    /// Register freshly revalidated selectors and their observed per-selector
    /// monotonic authority versions. Any selector already revoked at a higher
    /// `authority_version` fails admission immediately without blocking Control.
    fn register(
        &self,
        ctx: MaintenanceContext,
        selectors: Vec<VersionedSelector>,
        cancellation: Cancellation,
    ) -> PortFuture<'_, Box<dyn RevocationLease>>;

    /// O(1) liveness check used by provider call recovery to avoid settling an
    /// active in-flight call.
    fn is_active(&self, selector: &RevocationSelector) -> bool;

    /// Advance the selector's revocation high-water mark to `authority_version`,
    /// cancel matching live registrations with `observed_version < authority_version`,
    /// and notify registered subscribers asynchronously.
    fn revoke(
        &self,
        ctx: MaintenanceContext,
        selector: RevocationSelector,
        authority_version: AuthorityVersion,
        reason: RevocationReason,
    ) -> PortFuture<'_, ()>;

    /// Attach a subscriber (such as live collaboration eviction) to receive
    /// revocation notices after cancellation.
    fn subscribe(&self, subscriber: Arc<dyn RevocationSubscriber>);
}

/// Loss of distributed registry authority invalidates a lease and cancels every
/// associated call.
pub trait RevocationLease: Send + Sync {
    fn check(&self) -> Result<(), crate::error::PortError>;
}

/// Revocation lease bound to an archive job or download. Requires an explicit
/// distributed authority refresh under the shared archive settlement fence.
pub trait ArchiveRevocationLease: RevocationLease {
    /// Refresh distributed authority under the shared archive settlement lock.
    /// The caller still checks the synchronous lease before the effect.
    fn revalidate_archive(&self) -> PortFuture<'_, ()>;
}

/// Dual-credential archive read registration sharing one revocation lease and
/// one expiry boundary. `origin` is `Some` only when caller and original
/// exporter differ in credential or delegated ceiling.
#[derive(Clone)]
pub struct RegisteredArchiveReaders {
    pub caller: SpaceContext,
    pub origin: Option<SpaceContext>,
    pub lease: Arc<dyn ArchiveRevocationLease>,
}

impl std::fmt::Debug for RegisteredArchiveReaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredArchiveReaders")
            .field("has_origin", &self.origin.is_some())
            .finish_non_exhaustive()
    }
}

/// Format limits shared by paired backup producers and consumers.
pub const MAX_BACKUP_SPACES: usize = 65_536;
pub const MAX_BACKUP_KEYS: usize = 4096;
pub const MAX_BACKUP_SQLITE_IMAGE_BYTES: u64 = 10 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct BackupBudget {
    pub deadline: Duration,
    pub retention: BackupRetentionBudget,
    pub max_spool_bytes: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct BackupProgress {
    pub elapsed: Duration,
    pub retention: BackupRetentionProgress,
    pub spool_bytes: u64,
}
#[derive(Clone, Copy, Debug)]
pub enum BackupRetentionBudget {
    SqliteWal { max_pinned_bytes: u64 },
    PostgresSnapshot { max_age: Duration },
}
#[derive(Clone, Copy, Debug)]
pub enum BackupRetentionProgress {
    SqliteWal { pinned_bytes: u64 },
    PostgresSnapshot { age: Duration },
}
impl BackupBudget {
    pub fn check(&self, progress: BackupProgress) -> DomainResult<()> {
        let retention_exceeded = match (self.retention, progress.retention) {
            (
                BackupRetentionBudget::SqliteWal { max_pinned_bytes },
                BackupRetentionProgress::SqliteWal { pinned_bytes },
            ) => {
                pinned_bytes > max_pinned_bytes
                    || progress.spool_bytes > MAX_BACKUP_SQLITE_IMAGE_BYTES
            }
            (
                BackupRetentionBudget::PostgresSnapshot { max_age },
                BackupRetentionProgress::PostgresSnapshot { age },
            ) => age > max_age,
            _ => return Err(DomainError::validation(ValidationReason::ScopeMismatch)),
        };
        if progress.elapsed > self.deadline
            || retention_exceeded
            || progress.spool_bytes > self.max_spool_bytes
        {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyCanary {
    pub key: KeyId,
    pub generation: u64,
    pub active: bool,
    pub digest: ContentDigest,
    pub readable: bool,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupWitness {
    pub installation: InstallationId,
    pub schema_version: u32,
    pub histories: Vec<ChangeCursor>,
    pub canaries: Vec<KeyCanary>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupArtifactKind {
    SqliteSnapshotV1,
    PostgresSpoolV1,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupSpool {
    pub artifact: ArtifactId,
    pub kind: BackupArtifactKind,
    pub bytes: u64,
    pub digest: ContentDigest,
    pub witness: BackupWitness,
}

/// Participant-owned async cleanup hook for a [`TemporaryBackupSpool`].
/// Implementations also retain a best-effort `Drop` fallback if the caller
/// drops the last handle without calling [`TemporaryBackupSpool::close`].
pub trait TemporaryBackupOwner: Send + Sync + 'static {
    fn close(self: Box<Self>) -> PortFuture<'static, ()>;
}

/// Private working file for an in-process backup consumer. Keep a lease alive
/// for every reader. Call [`Self::close`] on the last lease to reclaim the
/// file asynchronously off the caller's executor; dropping the last lease
/// triggers best-effort participant cleanup.
#[derive(Clone)]
pub struct TemporaryBackupSpool {
    inner: Arc<TemporaryBackupFile>,
}

struct TemporaryBackupFile {
    receipt: BackupSpool,
    path: PathBuf,
    owner: Box<dyn TemporaryBackupOwner>,
}

impl std::fmt::Debug for TemporaryBackupSpool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TemporaryBackupSpool")
            .field("artifact", &self.inner.receipt.artifact)
            .field("kind", &self.inner.receipt.kind)
            .field("bytes", &self.inner.receipt.bytes)
            .field("digest", &self.inner.receipt.digest)
            .finish_non_exhaustive()
    }
}

impl TemporaryBackupSpool {
    pub fn new(receipt: BackupSpool, path: PathBuf, owner: impl TemporaryBackupOwner) -> Self {
        Self {
            inner: Arc::new(TemporaryBackupFile {
                receipt,
                path,
                owner: Box::new(owner),
            }),
        }
    }

    pub fn receipt(&self) -> &BackupSpool {
        &self.inner.receipt
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Release this handle. If it is the last live handle, asynchronously
    /// reclaim the temporary spool file and await participant cleanup.
    pub async fn close(self) -> Result<(), crate::error::PortError> {
        if let Some(file) = Arc::into_inner(self.inner) {
            file.owner.close().await?;
        }
        Ok(())
    }
}

/// Dropping any phase must abort and release the resources it owns. Implementations
/// retain source snapshots until stable spool or abort, and CAS holds through copy.
pub trait BackupParticipantPort: Send + Sync {
    fn prepare(
        &self,
        ctx: MaintenanceContext,
        backup: BackupId,
        budget: BackupBudget,
    ) -> PortFuture<'_, Box<dyn PreparedBackup>>;
    /// Rebind restored Spaces before serving the materialized backup. Canonical
    /// requires each cutoff to equal that Space's stored head, including zero.
    /// Control validates the restored Space set without mutating client cursors.
    fn restore_cursors(
        &self,
        ctx: MaintenanceContext,
        restored: Vec<ChangeCursor>,
    ) -> PortFuture<'_, ()>;
}
pub trait PreparedBackup: Send {
    fn acquire_hold(&mut self) -> PortFuture<'_, Box<dyn BackupHold>>;
    fn pause_writes(&mut self) -> PortFuture<'_, Box<dyn PausedBackup>>;
    /// Acknowledge the cleanup of resources still owned by this phase.
    fn abort(self: Box<Self>) -> PortFuture<'static, ()>;
}
pub trait BackupHold: Send {
    fn witness(&self) -> &BackupWitness;
    /// Release after the external CAS copy. The coordinator may publish the paired
    /// backup once both participants acknowledge release. A lost hold invalidates the copy.
    fn release(self: Box<Self>) -> PortFuture<'static, ()>;
}
pub trait PausedBackup: Send {
    /// Must pin with a real database read; SELECT 1 alone is not a snapshot pin.
    fn open_cut(&mut self) -> PortFuture<'_, Box<dyn BackupSnapshot>>;
    /// Resume releases only the writer pause, not snapshots or the CAS hold.
    fn resume(self: Box<Self>) -> PortFuture<'static, ()>;
}
pub trait BackupSnapshot: Send {
    fn witness(&self) -> &BackupWitness;
    fn spool(
        &mut self,
        budget: BackupBudget,
        cancellation: Cancellation,
    ) -> PortFuture<'_, TemporaryBackupSpool>;
    fn close(self: Box<Self>) -> PortFuture<'static, ()>;
}
