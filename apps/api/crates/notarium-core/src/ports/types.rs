//! Shared typed payloads. Transport serialization and storage rows are separate.
use crate::{
    DomainError, DomainResult,
    auth::{AuthenticatedCredential, EngineAuthContext},
    classes::*,
    error::{Diagnostic, ValidationReason},
    ids::*,
    model::*,
    patch::*,
    query::*,
    receipt::*,
    value::*,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageLimit(u16);
impl PageLimit {
    pub const MAX: u16 = 200;

    pub fn new(value: u16) -> DomainResult<Self> {
        if value == 0 || value > Self::MAX {
            return Err(DomainError::validation(ValidationReason::InvalidLimit));
        }
        Ok(Self(value))
    }
    pub fn get(self) -> u16 {
        self.0
    }
}
#[derive(Clone, Debug)]
pub struct Mutation<T> {
    pub identity: CommandIdentity,
    pub preconditions: Preconditions,
    pub input: T,
}
#[derive(Clone, Debug, Eq, PartialEq, Default)]
pub struct Preconditions {
    /// Authoring must still address this ability scope at commit and replay.
    pub ability_scope: Option<super::AbilityScope>,
    pub revision: Option<RevisionId>,
    pub lease: Option<LeaseEpoch>,
    pub lineage: Option<LineageEpoch>,
    /// Optional expected Space field-schema revision verified atomically inside
    /// fresh `edit_note` commits (`Some(None)` expects no active Space schema;
    /// `Some(Some(rev))` expects exact revision `rev`).
    pub schema_revision: Option<Option<RevisionId>>,
}
#[derive(Clone, Debug)]
pub struct Committed<T> {
    pub value: T,
    pub receipt: MutationReceiptToken,
    /// `true` when this receipt was replayed from an already-committed command
    /// receipt rather than newly committed by this call.
    pub replayed: bool,
}
#[derive(Clone, Debug)]
pub struct NoteSnapshot {
    /// Current catalog placement, independent of the requested revision's path.
    pub current_ability_scope: Option<super::AbilityScope>,
    pub document: ClassifiedDocument,
    pub parent: Option<FolderId>,
    pub byte_size: u64,
    pub fields: BTreeMap<String, FieldObservation<FieldValue>>,
    pub diagnostics: Vec<Diagnostic>,
    pub provenance: Option<NoteProvenance>,
}
/// Metadata-only view of one committed note revision without hydrating its body blob.
#[derive(Clone, Debug)]
pub struct NoteMetadataSnapshot {
    /// Current catalog placement, independent of the requested revision's path.
    pub current_ability_scope: Option<super::AbilityScope>,
    /// Fixed memory slots cannot be moved between folders.
    pub fixed_memory: bool,
    pub metadata: ClassifiedMetadata,
    pub parent: Option<FolderId>,
    pub byte_size: u64,
    pub provenance: Option<NoteProvenance>,
}
/// Metadata associated with the exact note revision returned by the store.
#[derive(Clone, Debug)]
pub struct NoteProvenance {
    pub title: String,
    pub path: String,
    pub project: Option<FolderId>,
    pub principal: PrincipalId,
    pub modified_at: Timestamp,
    pub folder_page: bool,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderProjectMeta {
    pub slug: String,
    pub archived: bool,
}
#[derive(Clone, Debug)]
pub struct FolderSnapshot {
    pub is_root: bool,
    pub project_meta: Option<FolderProjectMeta>,
    /// Distance from the Space root, even when higher ancestors are private.
    pub depth: u16,
    pub reference: FolderRef,
    pub history: HistoryScope,
    pub revision: RevisionId,
    pub path: String,
    pub ancestor_folders: Vec<FolderId>,
    pub ancestor_revisions: Vec<RevisionId>,
    pub name: String,
    pub parent: Option<FolderId>,
    pub project: Option<FolderId>,
    pub cover_note: Option<NoteId>,
}
#[derive(Clone, Debug)]
pub enum ChildFoldersRequest {
    Open {
        /// Reject structural changes since a companion note page was selected.
        at_seq: Option<SpaceSeq>,
        folder: Option<FolderId>,
        content: ChildFolderContent,
        limit: PageLimit,
    },
    Continue {
        cursor: ChildFoldersCursor,
        limit: PageLimit,
    },
}
/// Selection is independent from authority: both modes enforce current grants.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChildFolderContent {
    All,
    /// Exclude Space service folders, including direct reads inside them.
    Project,
}
/// A continuation retains the opening folder, selection and canonical cut.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChildFoldersCursor {
    pub scope: HistoryScope,
    pub folder: FolderId,
    pub content: ChildFolderContent,
    pub after: FolderId,
    pub cut_seq: SpaceSeq,
}
#[derive(Clone, Debug)]
pub struct ChildFolders {
    pub items: Vec<FolderSnapshot>,
    pub next: Option<ChildFoldersCursor>,
    pub cut_seq: SpaceSeq,
}
/// One canonical read transaction. A missing child page signals a metadata
/// budget overflow, not an empty folder.
#[derive(Clone, Debug)]
pub struct ProjectBootstrapSnapshot {
    pub project: super::ProjectInfo,
    pub folder: FolderSnapshot,
    pub children: Option<ChildFolders>,
    pub cover: Option<NoteMetadataSnapshot>,
    pub cut_seq: SpaceSeq,
}
/// Maximum distinct values in each project bootstrap vocabulary list.
pub const MAX_PROJECT_BOOTSTRAP_VALUES: usize = 50;

/// Project bootstrap aggregates from a single authorized projection cut.
/// Producers apply current visibility to the counted notes and vocabulary.
#[derive(Clone, Debug)]
pub struct ProjectNoteCounts {
    pub project: FolderRef,
    pub cut: SnapshotCut,
    pub counts: BTreeMap<DocClass, u64>,
    /// Sorted distinct visible tags at the same cut as the counts, excluding
    /// encrypted notes. At most `MAX_PROJECT_BOOTSTRAP_VALUES` values.
    pub known_tags: Vec<String>,
    /// Sorted distinct visible agent-memory categories at that cut. At most
    /// `MAX_PROJECT_BOOTSTRAP_VALUES` values.
    pub known_categories: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct EnsureFolderPath {
    pub base: Option<FolderId>,
    pub path: String,
}
#[derive(Clone, Debug)]
pub struct NoteCard {
    pub document: SearchMetadata,
    pub title: String,
    pub path: String,
    pub preview: String,
}
/// Explicit listing metadata, including trash and encrypted-note identities.
/// Search/view/graph cards retain their stricter active metadata capability.
#[derive(Clone, Debug)]
pub struct NoteListCard {
    pub document: ListedDocument,
    pub title: String,
    pub path: String,
    pub tags: Vec<String>,
    pub view_type: Option<String>,
}
#[derive(Clone, Debug)]
pub struct FolderPage {
    pub folder: FolderRef,
    pub page: Option<NoteSnapshot>,
    pub children: CursorPage<NoteListCard>,
    pub total: u64,
}
#[derive(Clone, Debug)]
pub struct NoteQuery {
    pub folder: Option<FolderId>,
    pub recursive: bool,
    pub classes: BTreeSet<DocClass>,
    pub lifecycle: LifecycleMask,
    pub filter: FieldFilterAstV1,
    pub tag: Option<String>,
    pub sort: SortSpec,
    pub limit: PageLimit,
}
#[derive(Clone, Debug)]
pub struct GetNote {
    pub note: NoteId,
    pub revision: Option<RevisionId>,
    pub causal: CausalBasis,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum NoteDestination {
    Existing(Option<FolderId>),
    EnsureSuffix {
        #[serde(deserialize_with = "super::control::deserialize_required_option")]
        base: Option<FolderId>,
        suffix: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateNote {
    pub note: NoteId,
    pub parent: Option<FolderId>,
    pub slug: String,
    pub class: DocClass,
    pub carrier: String,
    pub folder_page: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateNoteAt {
    pub note: NoteId,
    pub destination: NoteDestination,
    pub slug: String,
    pub class: DocClass,
    pub carrier: String,
    pub folder_page: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateNoteAtProof {
    pub note: NoteId,
    pub destination: NoteDestination,
    pub slug: String,
    pub class: DocClass,
    pub carrier_digest: ContentDigest,
    pub folder_page: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotePlacementReplayProof {
    CreateAt(CreateNoteAtProof),
    Move {
        note: NoteId,
        destination: NoteDestination,
        slug_digest: ContentDigest,
    },
}
#[derive(Clone, Debug)]
pub enum NoteWriteProof {
    Edit {
        note: NoteId,
        plan_digest: ContentDigest,
    },
    Rename {
        note: NoteId,
        slug: String,
        title: Option<String>,
        plan_digest: Option<ContentDigest>,
    },
    Move {
        note: NoteId,
        destination: NoteDestination,
        slug_digest: ContentDigest,
    },
    Link {
        source: NoteId,
        target: LinkTarget,
        relation: String,
        target_title_digest: Option<ContentDigest>,
    },
}
#[derive(Clone, Debug)]
pub struct EditNote {
    pub note: NoteId,
    pub plan: CarrierPatchPlan,
}
#[derive(Clone, Debug)]
pub struct DeleteNote {
    pub note: NoteId,
    pub disposition: DeleteDisposition,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeleteDisposition {
    Trash,
    Restore,
    Purge,
}
#[derive(Clone, Debug)]
pub struct MintAndPurge {
    pub old_note: NoteId,
    pub expected_revision: RevisionId,
    pub new_note: NoteId,
    pub new_slug: Option<String>,
    pub encrypted_carrier: String,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MintAndPurgeResult {
    pub old_note: NoteId,
    pub new_note: NoteRevision,
}
#[derive(Clone, Debug)]
pub struct MoveNote {
    pub note: NoteId,
    pub parent: Option<FolderId>,
    pub slug: String,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MoveNoteTo {
    pub note: NoteId,
    pub destination: NoteDestination,
    pub slug: String,
}
#[derive(Clone, Debug)]
pub struct RenameNote {
    pub note: NoteId,
    pub slug: String,
    pub title: Option<String>,
    pub plan: Option<CarrierPatchPlan>,
}
#[derive(Clone, Debug)]
pub struct MoveFolder {
    pub folder: FolderId,
    pub new_parent: Option<FolderId>,
}
#[derive(Clone, Debug)]
pub struct RenameFolder {
    pub folder: FolderId,
    pub name: String,
}
#[derive(Clone, Debug)]
pub struct MarkProject {
    pub folder: FolderId,
    pub project_slug: String,
    /// Only the root has a project display name separate from its folder name.
    pub display_name: Option<String>,
}
#[derive(Clone, Debug)]
pub struct SetProjectArchived {
    pub folder: FolderId,
    pub archived: bool,
}
#[derive(Clone, Debug)]
pub struct RenameProject {
    pub folder: FolderId,
    pub project_slug: Option<String>,
    pub display_name: Option<String>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NoteRevision {
    pub note: NoteId,
    pub revision: RevisionId,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NotePlacement {
    pub note: NoteId,
    pub revision: RevisionId,
    pub parent: FolderId,
}
impl NotePlacement {
    pub fn note_revision(&self) -> NoteRevision {
        NoteRevision {
            note: self.note.clone(),
            revision: self.revision.clone(),
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FolderRevision {
    pub folder: FolderRef,
    pub revision: RevisionId,
    pub contains_project: bool,
}
#[derive(Clone, Debug)]
pub enum BatchItem {
    Create(CreateNote),
    Edit(EditNote),
    Delete(DeleteNote),
    Move(MoveNote),
}
#[derive(Clone, Debug)]
pub struct AcceptBatch {
    pub items: Vec<Mutation<BatchItem>>,
}
#[derive(Clone, Debug)]
pub struct BatchResult<T> {
    pub items: Vec<Result<Committed<T>, DomainError>>,
    pub committed_high_watermark: SpaceSeq,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "scope",
    content = "target",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum MemoryTarget {
    User { owner: PrincipalId },
    Project { folder: FolderRef },
}
/// A fixed memory slot is identified by its target and category, never its path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySlotBinding {
    pub target: MemoryTarget,
    pub category: String,
}
impl MemorySlotBinding {
    pub fn is_project(&self) -> bool {
        matches!(self.target, MemoryTarget::Project { .. })
    }
}
#[derive(Clone, Debug)]
pub struct ResolvedMemoryTarget {
    pub target: MemoryTarget,
    pub note: NoteRef,
    pub category: String,
}
/// An authorized memory target observed without materializing it.
#[derive(Clone, Debug)]
pub struct MemoryTargetSnapshot {
    pub resolved: ResolvedMemoryTarget,
    pub scope: HistoryScope,
    pub parent: FolderId,
    /// `None` represents either a slot that has no active revision yet (not yet
    /// created or undone by rollback) or a caller without `DocClass::AgentMemory`
    /// read consent (which must use unconditional `MemoryWriteMode::CreateIfMissing`).
    pub revision: Option<RevisionId>,
}
#[derive(Clone, Debug)]
pub struct AppendMemory {
    pub target: ResolvedMemoryTarget,
    pub text: String,
    pub summary: Option<String>,
    pub mode: MemoryWriteMode,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryWriteMode {
    RequireExisting,
    CreateIfMissing,
    RequireAbsent,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryAppendOutcome {
    Created,
    Appended,
    Skipped,
}
#[derive(Clone, Debug)]
pub struct MemoryAppendResult {
    pub revision: NoteRevision,
    pub outcome: MemoryAppendOutcome,
    pub summary_updated: bool,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkTarget {
    Note(NoteId),
    Folder(FolderId),
    AuthoredName(String),
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Link {
    pub source: NoteId,
    pub target: LinkTarget,
    pub relation: String,
    pub target_title: Option<String>,
}
#[derive(Clone, Debug)]
pub struct LinkBatch {
    pub items: Vec<Mutation<Link>>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", content = "revision", rename_all = "snake_case")]
pub enum RankExpectation {
    Absent,
    Existing(RevisionId),
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RollbackResult {
    pub restored: Vec<NoteRevision>,
    pub trashed: Vec<NoteRevision>,
    pub skipped_manual_edits: Vec<NoteId>,
    pub skipped_room_active: Vec<NoteId>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EntityId {
    Note(NoteId),
    Folder(FolderId),
    Thread(ChatThreadId),
    Job(JobId),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeKind {
    Create,
    Edit,
    Move,
    Rename,
    Trash,
    Restore,
    Purge,
    Redact,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CommandSeqRange {
    pub first_seq: SpaceSeq,
    pub last_seq: SpaceSeq,
}
impl CommandSeqRange {
    pub fn new(first_seq: SpaceSeq, last_seq: SpaceSeq) -> DomainResult<Self> {
        if first_seq == SpaceSeq::ZERO || first_seq > last_seq {
            return Err(DomainError::validation(ValidationReason::InvalidRange));
        }
        Ok(Self {
            first_seq,
            last_seq,
        })
    }
    pub fn contains(self, seq: SpaceSeq) -> bool {
        seq >= self.first_seq && seq <= self.last_seq
    }
    pub fn splits_cutoff(self, cutoff: SpaceSeq) -> bool {
        cutoff >= self.first_seq && cutoff < self.last_seq
    }
}
#[derive(Clone, Debug)]
pub struct Change {
    /// A folder command may change descendant assignments without moving it.
    pub project_boundary_changed: bool,
    pub cursor: ChangeCursor,
    pub command_range: CommandSeqRange,
    pub entity: EntityId,
    pub kind: ChangeKind,
    pub revision: RevisionId,
    pub lifecycle: Lifecycle,
    pub class: Option<DocClass>,
    pub effect: MutationEffect,
    pub provenance: Option<NoteProvenance>,
}
#[derive(Clone, Debug)]
pub struct ChangePage {
    pub changes: Vec<Change>,
    pub next: ChangeCursor,
    pub safe_ack_end: SpaceSeq,
    pub cutoff: SpaceSeq,
    pub complete: bool,
}
#[derive(Clone, Debug)]
pub enum ChangeRead {
    Log {
        after: ChangeCursor,
        through: SpaceSeq,
        limit: PageLimit,
    },
    Seed {
        scope: HistoryScope,
        cutoff: Option<SpaceSeq>,
        limit: PageLimit,
    },
    ContinueSeed {
        cursor: SeedCursor,
    },
}
/// Notes precede threads; an empty note phase does not require a dummy NoteId.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SeedPosition {
    NotesAfter(NoteId),
    ThreadsAfter(ChatThreadId),
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeedCursor {
    pub cutoff: ChangeCursor,
    pub after: SeedPosition,
    pub limit: PageLimit,
}
#[derive(Clone, Debug)]
pub struct ChangeSeed {
    pub notes: Vec<NoteSnapshot>,
    pub threads: Vec<ChatThread>,
    pub cutoff: ChangeCursor,
    pub next: Option<SeedCursor>,
}
#[derive(Clone, Debug)]
pub enum ChangeReadResult {
    Log(ChangePage),
    Seed(ChangeSeed),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatThreadKind {
    Personal,
    SpaceGroup,
    KeeperLog,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChatThread {
    pub id: ChatThreadId,
    pub space: SpaceId,
    pub kind: ChatThreadKind,
    pub owner: PrincipalId,
    pub project_folder: Option<FolderId>,
    pub title: Arc<str>,
    pub head: ThreadEntrySeq,
    pub revision: RevisionId,
    pub updated_seq: SpaceSeq,
    pub tainted: bool,
    pub taint_mask: u32,
    pub active_run: Option<AgentRunId>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChatEntryKind {
    Human,
    Model,
    Tool { call_id: CommandKey },
    Compaction,
    Redacted,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChatBody {
    Inline(String),
    Blob(ContentDigest),
    Redacted,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChatInputBody {
    Text(String),
}
impl ChatInputBody {
    /// Threshold above which canonical chat storage spills the UTF-8 body to CAS.
    pub const INLINE_MAX_BYTES: u64 = 32 * 1024;
    /// Hard upper bound for a single chat entry body accepted by canonical write paths.
    pub const MAX_ENTRY_BYTES: usize = 256 * 1024;
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChatEntry {
    pub thread: ChatThreadId,
    pub seq: ThreadEntrySeq,
    pub parent: Option<ThreadEntrySeq>,
    pub is_chain_node: bool,
    pub depth: u32,
    pub ancestors: Vec<ThreadEntrySeq>,
    pub author: PrincipalId,
    pub run: Option<AgentRunId>,
    pub kind: ChatEntryKind,
    pub body: ChatBody,
    pub tainted: bool,
    pub compacts_through: Option<ThreadEntrySeq>,
    pub referenced_notes: Vec<NoteRef>,
    /// Thread head revision produced by the commit that appended this entry (if known).
    pub thread_revision: Option<RevisionId>,
}
#[derive(Clone, Debug)]
pub struct ChatRead {
    pub thread: ChatThreadId,
    pub leaf: ThreadEntrySeq,
    pub before: Option<ThreadEntrySeq>,
    /// Exclusive lower bound on returned entry sequences (`entry_seq > after`),
    /// pushed into canonical SQL so scheduled runs skip prior audit history.
    pub after: Option<ThreadEntrySeq>,
    pub max_entries: PageLimit,
}
#[derive(Clone, Debug)]
pub struct ChatBranch {
    pub thread: ChatThread,
    pub entries: Vec<ChatEntry>,
    pub next_ancestor: Option<ThreadEntrySeq>,
}
/// Oldest retained prefix of the selected prompt, hydrated from its actual branch.
#[derive(Clone, Debug)]
pub struct ChatCompactionPrefix {
    pub branch: ChatBranch,
    pub contents: Vec<HydratedChatEntry>,
    /// A completion must summarize the prefix before using the unprocessed suffix.
    pub has_tail: bool,
}
/// A bounded batch of entry identities from one already selected branch.
#[derive(Clone, Debug)]
pub struct ChatContentRead {
    pub thread: ChatThreadId,
    pub leaf: ThreadEntrySeq,
    pub entries: Vec<ThreadEntrySeq>,
}
#[derive(Clone, Debug)]
pub struct HydratedChatEntry {
    pub seq: ThreadEntrySeq,
    pub content: CanonicalChatContent,
    pub interruption: Option<super::CompletionFinish>,
    pub tool_calls: Vec<super::ProviderToolCall>,
}
/// Bucket key identifying a collapsed note witness group independent of its
/// canonical watermark sequence.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct NoteBucketKey {
    pub space_id: SpaceId,
    pub class: DocClass,
    pub project: Option<FolderId>,
}

/// Conservative bucket-level note witness formed server-side when a branch
/// accumulates many exact note witnesses inside the same `(space_id, class,
/// project)` tuple.
///
/// `verified_incarnation` and `verified_at_seq` record the canonical history
/// incarnation and `SpaceSeq` of `space_id` at which every collapsed witness
/// was verified live. `acquire_egress` fails closed on a history change, rewind,
/// or a later structural or lifecycle change that can affect this bucket.
/// Archiving preserves project placement. Space service buckets remain valid
/// when the Space root becomes a project.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteBucketEgressWitness {
    pub space_id: SpaceId,
    pub class: DocClass,
    #[serde(deserialize_with = "crate::ports::control::deserialize_required_option")]
    pub project: Option<FolderId>,
    /// True only when canonical placement verified every member as a Space
    /// service. Mixed groups retain ordinary structural invalidation.
    pub all_space_service: bool,
    pub verified_incarnation: HistoryIncarnation,
    pub verified_at_seq: SpaceSeq,
}
impl NoteBucketEgressWitness {
    pub fn key(&self) -> NoteBucketKey {
        NoteBucketKey {
            space_id: self.space_id.clone(),
            class: self.class,
            project: self.project.clone(),
        }
    }

    pub fn matches_project(&self, project: &FolderRef) -> bool {
        self.space_id == project.space_id && self.project.as_ref() == Some(&project.folder_id)
    }
}

/// Live note witness recorded in a chat branch's monotonic egress scope.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteEgressWitness {
    pub reference: NoteRef,
    pub class: DocClass,
    #[serde(deserialize_with = "crate::ports::control::deserialize_required_option")]
    pub project: Option<FolderId>,
}
impl NoteEgressWitness {
    pub fn bucket_key(&self) -> NoteBucketKey {
        NoteBucketKey {
            space_id: self.reference.space_id.clone(),
            class: self.class,
            project: self.project.clone(),
        }
    }

    pub fn matches_project(&self, project: &FolderRef) -> bool {
        self.reference.space_id == project.space_id
            && self.project.as_ref() == Some(&project.folder_id)
    }
}

/// Bucket key identifying a collapsed folder witness group independent of its
/// canonical watermark sequence.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct FolderBucketKey {
    pub space_id: SpaceId,
    pub project: Option<FolderId>,
}

/// Conservative bucket-level folder witness formed server-side when a branch
/// accumulates many exact folder witnesses inside the same `(space_id, project)`
/// tuple.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderBucketEgressWitness {
    pub space_id: SpaceId,
    #[serde(deserialize_with = "crate::ports::control::deserialize_required_option")]
    pub project: Option<FolderId>,
    pub verified_incarnation: HistoryIncarnation,
    pub verified_at_seq: SpaceSeq,
}
impl FolderBucketEgressWitness {
    pub fn key(&self) -> FolderBucketKey {
        FolderBucketKey {
            space_id: self.space_id.clone(),
            project: self.project.clone(),
        }
    }

    pub fn matches_project(&self, project: &FolderRef) -> bool {
        self.space_id == project.space_id && self.project.as_ref() == Some(&project.folder_id)
    }
}

/// Live folder witness recorded in a chat branch's monotonic egress scope.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderEgressWitness {
    pub reference: FolderRef,
    #[serde(deserialize_with = "crate::ports::control::deserialize_required_option")]
    pub project: Option<FolderId>,
}
impl FolderEgressWitness {
    pub fn bucket_key(&self) -> FolderBucketKey {
        FolderBucketKey {
            space_id: self.reference.space_id.clone(),
            project: self.project.clone(),
        }
    }

    pub fn matches_project(&self, project: &FolderRef) -> bool {
        self.reference.space_id == project.space_id
            && self.project.as_ref() == Some(&project.folder_id)
    }
}

/// Monotonic branch-level egress scope for derived chat entries.
///
/// Stores only opaque identifiers and document classes (never user text,
/// titles, or digests). Canonical storage inherits and merges this scope
/// monotonically along `parent_seq`, collapsing dense per-note/per-folder
/// witnesses into conservative `(space, project, doc_class)` buckets so long
/// branches remain O(1) to update and never hit `MAX_BYTES`, while
/// `acquire_egress` revalidates every referenced Space, project, note, folder,
/// and collapsed bucket live before dispatch.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct BranchEgressScope {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub notes: BTreeSet<NoteEgressWitness>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub note_buckets: BTreeSet<NoteBucketEgressWitness>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub folders: BTreeSet<FolderEgressWitness>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub folder_buckets: BTreeSet<FolderBucketEgressWitness>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub space_metadata: BTreeSet<SpaceId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub space_projects: BTreeSet<SpaceId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub skill_spaces: BTreeSet<SpaceId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub system_ability: bool,
}
impl BranchEgressScope {
    pub const MAX_WITNESSES: usize = super::MAX_PROVIDER_ORIGINS;
    pub const MAX_TOOL_WITNESSES: usize = 256;
    pub const MAX_BYTES: usize = 256 * 1024;
    /// Exact witnesses in one `(space, class, project)` bucket collapse into a
    /// conservative bucket witness at this threshold.
    pub const BUCKET_COLLAPSE_THRESHOLD: usize = 64;
    /// Maximum total exact note witnesses kept before collapsing the densest bucket.
    pub const MAX_EXACT_NOTES: usize = 256;
    /// Maximum total exact folder witnesses kept before collapsing the densest bucket.
    pub const MAX_EXACT_FOLDERS: usize = 128;

    pub fn is_empty(&self) -> bool {
        self.notes.is_empty()
            && self.note_buckets.is_empty()
            && self.folders.is_empty()
            && self.folder_buckets.is_empty()
            && self.space_metadata.is_empty()
            && self.space_projects.is_empty()
            && self.skill_spaces.is_empty()
            && !self.system_ability
    }

    pub fn witness_count(&self) -> usize {
        self.notes
            .len()
            .saturating_add(self.note_buckets.len())
            .saturating_add(self.folders.len())
            .saturating_add(self.folder_buckets.len())
    }

    pub fn spaces(&self) -> BTreeSet<SpaceId> {
        let mut spaces = BTreeSet::new();
        for note in &self.notes {
            spaces.insert(note.reference.space_id.clone());
        }
        for bucket in &self.note_buckets {
            spaces.insert(bucket.space_id.clone());
        }
        for folder in &self.folders {
            spaces.insert(folder.reference.space_id.clone());
        }
        for bucket in &self.folder_buckets {
            spaces.insert(bucket.space_id.clone());
        }
        for space in &self.space_metadata {
            spaces.insert(space.clone());
        }
        for space in &self.space_projects {
            spaces.insert(space.clone());
        }
        for space in &self.skill_spaces {
            spaces.insert(space.clone());
        }
        spaces
    }

    pub fn insert_note_witness(&mut self, witness: NoteEgressWitness) {
        self.notes.insert(witness);
    }

    pub fn insert_folder_witness(&mut self, witness: FolderEgressWitness) {
        self.folders.insert(witness);
    }

    pub fn insert_note_bucket(&mut self, bucket: NoteBucketEgressWitness) {
        let key = bucket.key();
        if let Some(existing) = self
            .note_buckets
            .iter()
            .find(|b| b.key() == key && b.verified_incarnation == bucket.verified_incarnation)
            .cloned()
        {
            let min_seq = existing.verified_at_seq.min(bucket.verified_at_seq);
            let all_space_service = existing.all_space_service && bucket.all_space_service;
            if min_seq != existing.verified_at_seq
                || all_space_service != existing.all_space_service
            {
                self.note_buckets.remove(&existing);
                let mut updated = existing;
                updated.verified_at_seq = min_seq;
                updated.all_space_service = all_space_service;
                self.note_buckets.insert(updated);
            }
        } else {
            self.note_buckets.insert(bucket);
        }
    }

    /// Absorb live placement of newly covered exact notes. A group can lose
    /// its service exemption, but later service members cannot restore it.
    /// Returns whether a new persisted anchor is required.
    pub fn absorb_note_bucket_services(
        &mut self,
        verified: &BTreeMap<NoteBucketKey, bool>,
    ) -> bool {
        let changed: Vec<_> = self
            .note_buckets
            .iter()
            .filter(|bucket| {
                bucket.all_space_service && verified.get(&bucket.key()) == Some(&false)
            })
            .cloned()
            .collect();
        let changed_any = !changed.is_empty();
        for mut bucket in changed {
            bucket.all_space_service = false;
            self.insert_note_bucket(bucket);
        }
        changed_any
    }

    pub fn insert_folder_bucket(&mut self, bucket: FolderBucketEgressWitness) {
        let key = bucket.key();
        if let Some(existing) = self
            .folder_buckets
            .iter()
            .find(|b| b.key() == key && b.verified_incarnation == bucket.verified_incarnation)
            .cloned()
        {
            let min_seq = existing.verified_at_seq.min(bucket.verified_at_seq);
            if min_seq != existing.verified_at_seq {
                self.folder_buckets.remove(&existing);
                let mut updated = existing;
                updated.verified_at_seq = min_seq;
                self.folder_buckets.insert(updated);
            }
        } else {
            self.folder_buckets.insert(bucket);
        }
    }

    fn select_collapse_keys<T, K>(
        items: &BTreeSet<T>,
        existing_keys: &BTreeSet<K>,
        threshold: usize,
        max_exact: usize,
        key_fn: impl Fn(&T) -> K,
        exempt_fn: impl Fn(&K) -> bool,
    ) -> BTreeSet<K>
    where
        K: Ord + Clone,
    {
        let mut to_collapse = BTreeSet::new();
        let mut counts = BTreeMap::<K, usize>::new();
        let mut remaining_exact = 0usize;
        for item in items {
            let k = key_fn(item);
            if exempt_fn(&k) {
                remaining_exact += 1;
            } else if existing_keys.contains(&k) {
                to_collapse.insert(k);
            } else {
                *counts.entry(k).or_default() += 1;
                remaining_exact += 1;
            }
        }
        if remaining_exact >= threshold || remaining_exact > max_exact {
            let mut ranked: Vec<(K, usize)> = counts.into_iter().collect();
            ranked.sort_by(|(k1, c1), (k2, c2)| c2.cmp(c1).then_with(|| k1.cmp(k2)));
            for (k, count) in ranked {
                if count >= threshold || remaining_exact > max_exact {
                    remaining_exact = remaining_exact.saturating_sub(count);
                    to_collapse.insert(k);
                } else {
                    break;
                }
            }
        }
        to_collapse
    }

    fn collapse_bucket_keys(
        &self,
        preserve_exact_skills: bool,
    ) -> (BTreeSet<NoteBucketKey>, BTreeSet<FolderBucketKey>) {
        let existing_note_keys: BTreeSet<NoteBucketKey> = self
            .note_buckets
            .iter()
            .map(NoteBucketEgressWitness::key)
            .collect();
        let note_keys = Self::select_collapse_keys(
            &self.notes,
            &existing_note_keys,
            Self::BUCKET_COLLAPSE_THRESHOLD,
            Self::MAX_EXACT_NOTES,
            NoteEgressWitness::bucket_key,
            |key| preserve_exact_skills && key.class == DocClass::Skill,
        );
        let existing_folder_keys: BTreeSet<FolderBucketKey> = self
            .folder_buckets
            .iter()
            .map(FolderBucketEgressWitness::key)
            .collect();
        let folder_keys = Self::select_collapse_keys(
            &self.folders,
            &existing_folder_keys,
            Self::BUCKET_COLLAPSE_THRESHOLD,
            Self::MAX_EXACT_FOLDERS,
            FolderEgressWitness::bucket_key,
            |_| false,
        );
        (note_keys, folder_keys)
    }

    /// Return exact witnesses in `self` that will be absorbed into existing
    /// buckets or collapsed into newly oversized buckets.
    pub fn plan_bucket_collapse(&self) -> (Vec<NoteEgressWitness>, Vec<FolderEgressWitness>) {
        self.plan_bucket_collapse_with_options(false)
    }

    /// Return exact witnesses in `self` that will be absorbed into existing
    /// buckets or collapsed into newly oversized buckets. When
    /// `preserve_exact_skills` is true (Keeper runs), `DocClass::Skill` note
    /// witnesses are kept exact so Keepers never fail bucket-level class checks.
    pub fn plan_bucket_collapse_with_options(
        &self,
        preserve_exact_skills: bool,
    ) -> (Vec<NoteEgressWitness>, Vec<FolderEgressWitness>) {
        let (note_keys, folder_keys) = self.collapse_bucket_keys(preserve_exact_skills);
        let notes = self
            .notes
            .iter()
            .filter(|note| note_keys.contains(&note.bucket_key()))
            .cloned()
            .collect();
        let folders = self
            .folders
            .iter()
            .filter(|folder| folder_keys.contains(&folder.bucket_key()))
            .cloned()
            .collect();
        (notes, folders)
    }

    /// Return witnesses from `delta` that would be absorbed by an already
    /// collapsed bucket in `self`. Canonical writes must live-verify these
    /// witnesses even when `self.contains_all(delta)` would otherwise skip a
    /// new JSON anchor write.
    pub fn witnesses_covered_by_buckets(
        &self,
        delta: &Self,
    ) -> (Vec<NoteEgressWitness>, Vec<FolderEgressWitness>) {
        let note_keys: BTreeSet<NoteBucketKey> = self
            .note_buckets
            .iter()
            .map(NoteBucketEgressWitness::key)
            .collect();
        let folder_keys: BTreeSet<FolderBucketKey> = self
            .folder_buckets
            .iter()
            .map(FolderBucketEgressWitness::key)
            .collect();
        let notes = delta
            .notes
            .iter()
            .filter(|n| note_keys.contains(&n.bucket_key()))
            .cloned()
            .collect();
        let folders = delta
            .folders
            .iter()
            .filter(|f| folder_keys.contains(&f.bucket_key()))
            .cloned()
            .collect();
        (notes, folders)
    }

    /// Fail closed if any existing collapsed bucket in `self` belongs to a
    /// Space whose live canonical history incarnation no longer matches the
    /// incarnation recorded when that bucket was formed.
    pub fn check_bucket_incarnations(
        &self,
        watermarks: &BTreeMap<SpaceId, (HistoryIncarnation, SpaceSeq)>,
    ) -> DomainResult<()> {
        for bucket in &self.note_buckets {
            if let Some((live_inc, _)) = watermarks.get(&bucket.space_id)
                && &bucket.verified_incarnation != live_inc
            {
                return Err(DomainError::validation(ValidationReason::SourceMismatch));
            }
        }
        for bucket in &self.folder_buckets {
            if let Some((live_inc, _)) = watermarks.get(&bucket.space_id)
                && &bucket.verified_incarnation != live_inc
            {
                return Err(DomainError::validation(ValidationReason::SourceMismatch));
            }
        }
        Ok(())
    }

    /// Server-side fail-closed collapse: stamps each newly collapsed bucket
    /// with the verified canonical `(HistoryIncarnation, SpaceSeq)` watermark
    /// of its Space (keeping the minimum watermark when merging into an
    /// existing bucket of the same incarnation, and failing closed on
    /// incarnation drift).
    pub fn collapse_oversized_buckets_with_watermarks(
        &mut self,
        watermarks: &BTreeMap<SpaceId, (HistoryIncarnation, SpaceSeq)>,
        note_bucket_services: &BTreeMap<NoteBucketKey, bool>,
    ) -> DomainResult<()> {
        self.collapse_oversized_buckets_with_watermarks_and_options(
            watermarks,
            note_bucket_services,
            false,
        )
    }

    pub fn collapse_oversized_buckets_with_watermarks_and_options(
        &mut self,
        watermarks: &BTreeMap<SpaceId, (HistoryIncarnation, SpaceSeq)>,
        note_bucket_services: &BTreeMap<NoteBucketKey, bool>,
        preserve_exact_skills: bool,
    ) -> DomainResult<()> {
        self.check_bucket_incarnations(watermarks)?;
        let (note_keys, folder_keys) = self.collapse_bucket_keys(preserve_exact_skills);
        for key in &note_keys {
            let (incarnation, seq) = watermarks
                .get(&key.space_id)
                .ok_or_else(|| DomainError::validation(ValidationReason::SourceMismatch))?;
            self.insert_note_bucket(NoteBucketEgressWitness {
                space_id: key.space_id.clone(),
                class: key.class,
                project: key.project.clone(),
                all_space_service: *note_bucket_services
                    .get(key)
                    .ok_or_else(|| DomainError::validation(ValidationReason::SourceMismatch))?,
                verified_incarnation: *incarnation,
                verified_at_seq: *seq,
            });
        }
        if !note_keys.is_empty() {
            self.notes.retain(|n| !note_keys.contains(&n.bucket_key()));
        }

        for key in &folder_keys {
            let (incarnation, seq) = watermarks
                .get(&key.space_id)
                .ok_or_else(|| DomainError::validation(ValidationReason::SourceMismatch))?;
            self.insert_folder_bucket(FolderBucketEgressWitness {
                space_id: key.space_id.clone(),
                project: key.project.clone(),
                verified_incarnation: *incarnation,
                verified_at_seq: *seq,
            });
        }
        if !folder_keys.is_empty() {
            self.folders
                .retain(|f| !folder_keys.contains(&f.bucket_key()));
        }
        Ok(())
    }

    pub fn contains_all(&self, other: &Self) -> bool {
        let note_keys: BTreeSet<NoteBucketKey> =
            self.note_buckets.iter().map(|b| b.key()).collect();
        let folder_keys: BTreeSet<FolderBucketKey> =
            self.folder_buckets.iter().map(|b| b.key()).collect();
        (!other.system_ability || self.system_ability)
            && other.note_buckets.iter().all(|b| {
                self.note_buckets.iter().any(|sb| {
                    sb.key() == b.key()
                        && (!sb.all_space_service || b.all_space_service)
                        && sb.verified_incarnation == b.verified_incarnation
                        && sb.verified_at_seq <= b.verified_at_seq
                })
            })
            && other
                .notes
                .iter()
                .all(|n| self.notes.contains(n) || note_keys.contains(&n.bucket_key()))
            && other.folder_buckets.iter().all(|b| {
                self.folder_buckets.iter().any(|sb| {
                    sb.key() == b.key()
                        && sb.verified_incarnation == b.verified_incarnation
                        && sb.verified_at_seq <= b.verified_at_seq
                })
            })
            && other
                .folders
                .iter()
                .all(|f| self.folders.contains(f) || folder_keys.contains(&f.bucket_key()))
            && other.space_metadata.iter().all(|space| {
                self.space_metadata.contains(space) || self.skill_spaces.contains(space)
            })
            && other.space_projects.is_subset(&self.space_projects)
            && other.skill_spaces.is_subset(&self.skill_spaces)
    }

    pub fn merge_from(&mut self, other: &Self) {
        let Self {
            notes,
            note_buckets,
            folders,
            folder_buckets,
            space_metadata,
            space_projects,
            skill_spaces,
            system_ability,
        } = other;
        for bucket in note_buckets {
            self.insert_note_bucket(bucket.clone());
        }
        for note in notes {
            self.notes.insert(note.clone());
        }
        for bucket in folder_buckets {
            self.insert_folder_bucket(bucket.clone());
        }
        for folder in folders {
            self.folders.insert(folder.clone());
        }
        self.space_metadata.extend(space_metadata.iter().cloned());
        self.space_projects.extend(space_projects.iter().cloned());
        self.skill_spaces.extend(skill_spaces.iter().cloned());
        // `skill_spaces` strictly subsumes Space-level metadata for the same Space.
        self.space_metadata
            .retain(|space| !self.skill_spaces.contains(space));
        self.system_ability |= *system_ability;
    }

    /// Return the witnesses added or tightened in `self` relative to `checkpoint`,
    /// covering every field exhaustively so new witness categories cannot be skipped.
    pub fn difference(&self, checkpoint: &Self) -> Self {
        let Self {
            notes,
            note_buckets,
            folders,
            folder_buckets,
            space_metadata,
            space_projects,
            skill_spaces,
            system_ability,
        } = self;
        Self {
            notes: notes.difference(&checkpoint.notes).cloned().collect(),
            note_buckets: note_buckets
                .difference(&checkpoint.note_buckets)
                .cloned()
                .collect(),
            folders: folders.difference(&checkpoint.folders).cloned().collect(),
            folder_buckets: folder_buckets
                .difference(&checkpoint.folder_buckets)
                .cloned()
                .collect(),
            space_metadata: space_metadata
                .difference(&checkpoint.space_metadata)
                .cloned()
                .collect(),
            space_projects: space_projects
                .difference(&checkpoint.space_projects)
                .cloned()
                .collect(),
            skill_spaces: skill_spaces
                .difference(&checkpoint.skill_spaces)
                .cloned()
                .collect(),
            system_ability: *system_ability && !checkpoint.system_ability,
        }
    }

    pub fn validate(&self, max_witnesses: usize) -> DomainResult<()> {
        if self
            .notes
            .iter()
            .any(|note| note.class == DocClass::EncryptedNote)
            || self
                .note_buckets
                .iter()
                .any(|bucket| bucket.class == DocClass::EncryptedNote)
        {
            return Err(DomainError::validation(
                ValidationReason::ClassEgressForbidden,
            ));
        }
        let mut seen_note_buckets = BTreeSet::new();
        for bucket in &self.note_buckets {
            if (bucket.all_space_service && bucket.project.is_some())
                || !seen_note_buckets.insert(bucket.key())
            {
                return Err(DomainError::validation(ValidationReason::InvalidQuery));
            }
        }
        let mut seen_folder_buckets = BTreeSet::new();
        for bucket in &self.folder_buckets {
            if !seen_folder_buckets.insert(bucket.key()) {
                return Err(DomainError::validation(ValidationReason::InvalidQuery));
            }
        }
        if self.witness_count() > max_witnesses
            || self.spaces().len() > super::MAX_PROVIDER_SOURCE_SPACES
        {
            return Err(DomainError::validation(ValidationReason::InvalidLimit));
        }
        Ok(())
    }
}
#[derive(Clone, Debug)]
pub struct CreateChat {
    pub thread: ChatThreadId,
    pub kind: ChatThreadKind,
    pub owner: PrincipalId,
    pub project_folder: Option<FolderId>,
    pub title: String,
}
#[derive(Clone, Debug)]
pub struct ForkChat {
    pub thread: ChatThreadId,
    pub parent: ThreadEntrySeq,
}
#[derive(Clone, Debug)]
pub struct AppendChat {
    pub thread: ChatThreadId,
    pub parent: ThreadEntrySeq,
    pub kind: ChatEntryKind,
    pub body: ChatInputBody,
    pub tool_calls: Vec<super::ProviderToolCall>,
    /// Inclusive prefix boundary for `ChatEntryKind::Compaction` entries.
    pub compacts_through: Option<ThreadEntrySeq>,
    /// Incremental egress disclosures introduced by this turn; Canonical merges
    /// it monotonically with the parent branch's egress scope.
    pub egress_delta: Option<BranchEgressScope>,
    /// Provider interruption retained with a partial Model body.
    pub interruption: Option<super::CompletionFinish>,
    pub proposed_diff: Option<String>,
    pub proposed_effect: Option<ConfirmedEffectKind>,
    pub referenced_notes: Vec<NoteRef>,
    /// Explicitly sets `TAINT_EXTERNAL_SPACE` on this entry. Other taint bits
    /// (such as `TAINT_SECRET_CONTENT`) flow authoritatively from
    /// `ctx.auth().taint()`, referenced notes, egress collapse, and thread state.
    pub tainted: bool,
}
impl AppendChat {
    pub const MAX_STRUCTURED_BODY_BYTES: usize = 256 * 1024;
    pub const MAX_REFERENCED_NOTES: usize = 256;
}
/// Queue metadata visible to the supervisor. The pending body is transferred
/// inside the consume transaction, after the sender's live admission.
#[derive(Clone, Debug)]
pub struct QueuedChatInput {
    pub id: PendingInputId,
    pub sender: PrincipalId,
    pub queued_base_leaf: ThreadEntrySeq,
    pub in_flight_run: AgentRunId,
    pub mentions_agent: bool,
}
/// A human input whose durable receipt covers both direct append and FIFO admission.
#[derive(Clone, Debug)]
pub struct SubmitUserChatInput {
    pub identity: CommandIdentity,
    pub id: PendingInputId,
    pub thread: ChatThreadId,
    pub expected_leaf: ThreadEntrySeq,
    pub body: String,
    pub mentions_agent: bool,
}
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum SubmitUserChatOutcome {
    Appended(Committed<ChatEntry>),
    Queued(QueuedChatInput),
    Full { limit: u8 },
    Changed,
}
#[derive(Clone, Debug)]
pub struct ConsumePending {
    pub thread: ChatThreadId,
    pub input: PendingInputId,
    /// The run that was active when the input was queued.
    pub expected_run: AgentRunId,
    /// The current claim owned by the drainer. It may have advanced since enqueue.
    pub expected_active_run: AgentRunId,
    pub current_leaf: ThreadEntrySeq,
}
#[derive(Clone, Debug)]
pub enum ConsumedPending {
    Appended {
        entry: Box<ChatEntry>,
        intervening_human: bool,
    },
    AlreadyConsumed,
    BranchChanged {
        queued: ThreadEntrySeq,
        current: ThreadEntrySeq,
    },
}
#[derive(Clone, Debug)]
pub struct DismissPending {
    pub thread: ChatThreadId,
    pub input: PendingInputId,
}
#[derive(Clone, Debug)]
pub struct ClaimChatRun {
    pub thread: ChatThreadId,
    pub run: AgentRunId,
    pub expected_leaf: ThreadEntrySeq,
    pub previous_run: Option<AgentRunId>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClaimChatRunOutcome {
    Claimed,
    Busy(AgentRunId),
    Changed,
}
#[derive(Clone, Debug)]
pub struct ChatRunRequest {
    pub thread: ChatThreadId,
    pub expected_run: AgentRunId,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FinishChatRunOutcome {
    Cleared,
    Pending,
    Changed,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReclaimChatRunOutcome {
    pub outcome: FinishChatRunOutcome,
    pub cancelled_inputs: Vec<PendingInputId>,
}
#[derive(Clone, Debug)]
pub struct ChatProposalRead {
    pub thread: ChatThreadId,
    pub entry: ThreadEntrySeq,
}
#[derive(Clone, Debug)]
pub struct ChatProposalEntryWitness {
    pub seq: ThreadEntrySeq,
    pub revision: RevisionId,
    pub digest: ContentDigest,
}
/// Typed canonical effect family attested for a confirmed chat proposal.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmedEffectKind {
    CreateNote,
    MoveNote,
    EditNote,
    RenameNote,
    TrashNote,
    Link,
    AppendMemory,
}
impl ConfirmedEffectKind {
    pub fn allows_canonical_command(self, kind: &str) -> bool {
        matches!(
            (self, kind),
            (Self::CreateNote, "create_note")
                | (Self::MoveNote, "move_note")
                | (Self::EditNote, "edit_note")
                | (Self::RenameNote, "rename_note")
                | (Self::TrashNote, "trash_note")
                | (Self::Link, "link")
                | (Self::AppendMemory, "append_memory")
        )
    }

    pub fn is_create(self) -> bool {
        self == Self::CreateNote
    }

    pub fn is_move(self) -> bool {
        self == Self::MoveNote
    }

    pub const fn as_db_str(self) -> &'static str {
        match self {
            Self::CreateNote => "create_note",
            Self::MoveNote => "move_note",
            Self::EditNote => "edit_note",
            Self::RenameNote => "rename_note",
            Self::TrashNote => "trash_note",
            Self::Link => "link",
            Self::AppendMemory => "append_memory",
        }
    }

    pub fn from_db_str(raw: &str) -> Option<Self> {
        match raw {
            "create_note" => Some(Self::CreateNote),
            "move_note" => Some(Self::MoveNote),
            "edit_note" => Some(Self::EditNote),
            "rename_note" => Some(Self::RenameNote),
            "trash_note" => Some(Self::TrashNote),
            "link" => Some(Self::Link),
            "append_memory" => Some(Self::AppendMemory),
            _ => None,
        }
    }
}
/// The chat owner attests these facts after verifying the immutable carrier
/// pair. No request decoder can mint the witness.
///
/// ```compile_fail
/// use notarium_core::ports::ChatProposalWitness;
/// let _: ChatProposalWitness = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Clone)]
pub struct ChatProposalWitness {
    source: HistoryScope,
    owner: PrincipalId,
    credential: AuthenticatedCredential,
    thread: ChatThreadId,
    call_id: CommandKey,
    tool_name: String,
    effect_kind: ConfirmedEffectKind,
    envelope_digest: ContentDigest,
    model: ChatProposalEntryWitness,
    tool: ChatProposalEntryWitness,
}
impl ChatProposalWitness {
    /// Called by the canonical owner only after verifying authority and both
    /// carrier digests, including the tool call in the Model envelope.
    #[allow(clippy::too_many_arguments)]
    pub fn attest_canonical(
        source: HistoryScope,
        reader: &EngineAuthContext,
        thread: ChatThreadId,
        call_id: CommandKey,
        tool_name: String,
        effect_kind: ConfirmedEffectKind,
        envelope_digest: ContentDigest,
        model: ChatProposalEntryWitness,
        tool: ChatProposalEntryWitness,
    ) -> DomainResult<Self> {
        reader.authorize_proposal_read()?;
        let Some(
            credential @ (AuthenticatedCredential::Session(_)
            | AuthenticatedCredential::TrustedNone),
        ) = reader.credential()
        else {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        };
        if model.seq == ThreadEntrySeq::ZERO || model.seq >= tool.seq {
            return Err(DomainError::validation(ValidationReason::InvalidState));
        }
        Ok(Self {
            source,
            owner: reader.principal().clone(),
            credential: credential.clone(),
            thread,
            call_id,
            tool_name,
            effect_kind,
            envelope_digest,
            model,
            tool,
        })
    }
    pub fn authorize_writer(&self, writer: &EngineAuthContext) -> DomainResult<()> {
        if !writer.human_management()
            || writer.principal() != &self.owner
            || writer.credential() != Some(&self.credential)
        {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority));
        }
        if writer.taint().is_tainted() {
            return Err(DomainError::CrossSpaceTainted);
        }
        Ok(())
    }
    pub fn source(&self) -> &HistoryScope {
        &self.source
    }
    pub fn owner(&self) -> &PrincipalId {
        &self.owner
    }
    pub fn thread(&self) -> &ChatThreadId {
        &self.thread
    }
    pub fn call_id(&self) -> &CommandKey {
        &self.call_id
    }
    pub fn tool_name(&self) -> &str {
        &self.tool_name
    }
    pub fn effect_kind(&self) -> ConfirmedEffectKind {
        self.effect_kind
    }
    pub fn envelope_digest(&self) -> ContentDigest {
        self.envelope_digest
    }
    pub fn model(&self) -> &ChatProposalEntryWitness {
        &self.model
    }
    pub fn tool(&self) -> &ChatProposalEntryWitness {
        &self.tool
    }
}
impl fmt::Debug for ChatProposalWitness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatProposalWitness")
            .field("source", &self.source)
            .field("thread", &self.thread)
            .field("call_id", &self.call_id)
            .finish_non_exhaustive()
    }
}
/// Trusted content from an unredacted tool entry and its immutable model call.
#[derive(Clone)]
pub struct CanonicalChatProposal {
    pub content: CanonicalChatContent,
    pub call_id: CommandKey,
    pub revision: RevisionId,
    pub digest: ContentDigest,
    pub model_entry: ThreadEntrySeq,
    pub model_revision: RevisionId,
    pub model_digest: ContentDigest,
    pub envelope: String,
    witness: ChatProposalWitness,
}
impl CanonicalChatProposal {
    pub fn from_canonical(
        content: CanonicalChatContent,
        envelope: String,
        witness: ChatProposalWitness,
    ) -> Self {
        Self {
            content,
            call_id: witness.call_id().clone(),
            revision: witness.tool().revision.clone(),
            digest: witness.tool().digest,
            model_entry: witness.model().seq,
            model_revision: witness.model().revision.clone(),
            model_digest: witness.model().digest,
            envelope,
            witness,
        }
    }
    pub fn witness(&self) -> &ChatProposalWitness {
        &self.witness
    }
}
impl fmt::Debug for CanonicalChatProposal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanonicalChatProposal")
            .field("witness", &self.witness)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Debug)]
pub struct RedactChatEntry {
    pub thread: ChatThreadId,
    pub entry: ThreadEntrySeq,
    pub expected_thread_revision: RevisionId,
}
#[derive(Clone, Debug)]
pub struct RedactedChat {
    pub thread: ChatThreadId,
    pub entry: ThreadEntrySeq,
    pub parent: Option<ThreadEntrySeq>,
    pub thread_revision: RevisionId,
    pub invalidated_contexts: Vec<ThreadEntrySeq>,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct ViewRef {
    pub note: NoteId,
    pub key: ViewKey,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum GroupKey {
    Value(ScalarValue),
    Absent,
    EmptyList,
    Bad,
}
#[derive(Clone, Debug)]
pub struct ViewQuery {
    pub view: ViewRef,
    pub filter: FieldFilterAstV1,
    /// A client override. An absent value uses the view author's ordering.
    pub sort: Option<SortSpec>,
    pub group_by: Option<String>,
    pub limit: PageLimit,
}
#[derive(Clone, Debug)]
pub struct ViewRow {
    pub card: NoteCard,
    pub group: GroupKey,
    pub rank: Option<String>,
}
#[derive(Clone, Debug)]
pub struct ViewResult {
    pub rows: CursorPage<ViewRow>,
    pub groups: Vec<GroupCount>,
    pub effective_read: EffectiveReadId,
    pub view_revision: RevisionId,
    /// Folder whose read authority admitted this view query.
    pub source_folder: FolderRef,
    /// Project owning `source_folder` on the retained projection cut (falling
    /// back to live head only when `source_folder` postdates the cut).
    pub source_project: Option<FolderId>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupCount {
    pub group: GroupKey,
    pub count: u64,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RankNeighbor {
    pub note: NoteId,
    pub expected_rank: RankExpectation,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MoveBoardCard {
    pub view: ViewRef,
    pub note: NoteId,
    pub group: GroupKey,
    pub before: Option<RankNeighbor>,
    pub after: Option<RankNeighbor>,
    pub fields: BTreeMap<String, Option<YamlValue>>,
    pub expected_note: RevisionId,
    pub expected_view: RevisionId,
    pub expected_rank: RankExpectation,
}
#[derive(Clone, Debug)]
pub struct BoardMoveResult {
    pub revision: NoteRevision,
    pub rank_revision: RevisionId,
    pub group: GroupKey,
    pub rank: String,
}
#[derive(Clone, Debug)]
pub enum GraphTier {
    Superclusters,
    Lens {
        /// Intersect cluster membership with the project, tags and field filter.
        /// The owner resolves this stable identity in the request's history scope.
        cluster: Option<ClusterId>,
        project: Option<FolderId>,
        tags: Vec<String>,
    },
    Neighborhood {
        note: NoteId,
        hops: u8,
    },
}
#[derive(Clone, Debug)]
pub struct GraphQuery {
    pub tier: GraphTier,
    pub filter: FieldFilterAstV1,
    pub causal: Option<CausalBasis>,
}
impl GraphQuery {
    pub fn validate(&self) -> DomainResult<()> {
        if matches!(self.tier,GraphTier::Neighborhood{hops,..} if !(1..=2).contains(&hops)) {
            return Err(DomainError::validation(ValidationReason::InvalidLimit));
        }
        Ok(())
    }
    pub fn node_limit(&self) -> usize {
        match self.tier {
            GraphTier::Superclusters => 500,
            _ => 2000,
        }
    }
}
/// Graph identities belong to the request/result history scope. Cluster identity
/// survives projection generations; it is neither a note nor a dense node index.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum GraphNodeId {
    Note(NoteId),
    Cluster(ClusterId),
}
#[derive(Clone, Debug)]
pub struct GraphNode {
    pub id: GraphNodeId,
    pub card: Option<NoteCard>,
    pub member_count: u64,
}
#[derive(Clone, Debug)]
pub struct GraphEdge {
    pub source: GraphNodeId,
    pub target: GraphNodeId,
    pub weight: f64,
}
#[derive(Clone, Debug)]
pub struct GraphResult {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub hidden_count: u64,
    pub truncated: bool,
    pub cut: SnapshotCut,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoteLinkDirection {
    Outgoing,
    Incoming,
}
/// Outgoing authored links include unresolved targets. Incoming links are
/// emitted only when the source and focal target both pass visibility checks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NoteLink {
    pub source: NoteId,
    pub ordinal: u32,
    pub raw_target: String,
    pub target: Option<NoteId>,
    pub resolved_tier: Option<u32>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NoteLinkCursor {
    pub cut: SnapshotCut,
    pub note: NoteId,
    pub direction: NoteLinkDirection,
    pub src_dense_id: u32,
    pub link_ord: u32,
}
#[derive(Clone, Debug)]
pub struct NoteLinkPage {
    pub cut: SnapshotCut,
    pub links: Vec<NoteLink>,
    pub next: Option<NoteLinkCursor>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChatBacklink {
    pub thread: ChatThread,
    pub title: Arc<str>,
    pub entry: ThreadEntrySeq,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChatBacklinkCursor {
    pub scope: HistoryScope,
    pub generation: ProjectionGeneration,
    pub note: NoteId,
    pub after: (SpaceId, ChatThreadId, ThreadEntrySeq),
}
#[derive(Clone, Debug)]
pub struct ChatBacklinkPage {
    pub links: Vec<ChatBacklink>,
    /// A continuation refers only to a visible occurrence already returned.
    pub next: Option<ChatBacklinkCursor>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnsuredFolder {
    pub folder: FolderRef,
    pub created: bool,
}
#[derive(Clone, Debug)]
pub struct SearchQuery {
    /// Exclude Space-level service documents before ranking a project subtree.
    pub exclude_space_service: bool,
    pub text: String,
    pub filter: FieldFilterAstV1,
    pub classes: BTreeSet<DocClass>,
    pub folder: Option<FolderId>,
    pub causal: CausalBasis,
    pub include_chats: bool,
    pub top_k: PageLimit,
    pub model: Option<ModelProfileId>,
}
#[derive(Clone, Debug)]
pub struct RecallQuery {
    pub query: SearchQuery,
    pub graph_depth: u8,
    pub token_budget: u32,
    /// Maximum sum of admitted chunk tokens from one note.
    pub max_per_source: Option<u16>,
}
impl RecallQuery {
    pub const MAX_GRAPH_DEPTH: u8 = 3;
}
#[derive(Clone, Debug)]
pub struct SearchHit {
    pub card: NoteCard,
    pub score: f64,
    pub chunks: Vec<SearchPart>,
}
#[derive(Clone, Debug)]
pub struct ChatSearchHit {
    pub thread: ChatThreadId,
    pub entry: ThreadEntrySeq,
    pub kind: ChatThreadKind,
    pub project_folder: Option<FolderId>,
    pub author: PrincipalId,
    pub snippet: String,
    pub score: f64,
}
#[derive(Clone, Debug)]
pub struct SearchResult {
    pub hits: Vec<SearchHit>,
    pub chat_hits: Vec<ChatSearchHit>,
    pub cut: SnapshotCut,
    pub degraded: Option<SearchDegradation>,
    pub truncated: bool,
}
#[derive(Clone, Copy, Debug)]
pub enum SearchDegradation {
    EmbeddingsPending,
    ModelUnavailable,
    ProviderUnavailable,
    BudgetExceeded,
}

#[derive(Clone, Debug)]
pub enum ContentJobKind {
    Import { artifact: ArtifactId },
    Export { notes: Vec<NoteId>, encrypted: bool },
    ExportSpace { encrypted: bool },
    Backup,
    Restore { artifact: ArtifactId },
    Reindex,
    Reembed { model: ModelProfileId },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}
/// A preflight rejection visible to the original import caller on a job detail read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImportDiagnostic {
    pub reason: ValidationReason,
    /// A portable relative archive path, omitted when the entry name itself is unsafe.
    pub path: Option<String>,
}

impl ImportDiagnostic {
    pub const MAX_PATH_DEPTH: usize = 64;
}

#[derive(Clone, Debug)]
pub struct ContentJob {
    pub id: JobId,
    pub kind: ContentJobKind,
    pub state: JobState,
    pub completed_units: u64,
    pub total_units: Option<u64>,
    pub lease: LeaseEpoch,
    pub artifacts: Vec<ArtifactId>,
    pub import_diagnostic: Option<ImportDiagnostic>,
}
#[derive(Clone, Debug)]
pub struct JobQuery {
    pub states: Vec<JobState>,
    pub limit: PageLimit,
}
#[derive(Clone, Debug)]
pub struct CancelJob {
    pub job: JobId,
    pub expected_lease: LeaseEpoch,
}
#[derive(Clone, Debug)]
pub enum ObservedContent {
    Carrier(String),
    Planned(CarrierPatchPlan),
}
#[derive(Clone, Debug)]
pub struct ExternalObservation {
    pub note: NoteId,
    pub observed_digest: ContentDigest,
    pub base_revision: RevisionId,
    pub disk_identity: ContentDigest,
    pub content: ObservedContent,
}
#[derive(Clone, Debug)]
pub enum ExternalObservationResult {
    Committed(Committed<NoteRevision>),
    NoChange { revision: RevisionId },
    Conflict { current: RevisionId },
}
