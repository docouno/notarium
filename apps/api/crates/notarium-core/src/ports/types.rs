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
    pub revision: Option<RevisionId>,
    pub lease: Option<LeaseEpoch>,
    pub lineage: Option<LineageEpoch>,
}
#[derive(Clone, Debug)]
pub struct Committed<T> {
    pub value: T,
    pub receipt: MutationReceiptToken,
}
#[derive(Clone, Debug)]
pub struct NoteSnapshot {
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
    pub metadata: ClassifiedMetadata,
    pub parent: Option<FolderId>,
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
#[derive(Clone, Debug)]
pub struct FolderSnapshot {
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
pub struct ChildFolders {
    pub items: Vec<FolderSnapshot>,
    pub next: Option<FolderId>,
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
pub enum NoteDestination {
    Existing(Option<FolderId>),
    EnsureSuffix {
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
    #[serde(default)]
    pub folder_page: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreateNoteAt {
    pub note: NoteId,
    pub destination: NoteDestination,
    pub slug: String,
    pub class: DocClass,
    pub carrier: String,
    #[serde(default)]
    pub folder_page: bool,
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
pub struct RenameProject {
    pub folder: FolderId,
    pub name: String,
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
#[serde(tag = "scope", content = "target", rename_all = "snake_case")]
pub enum MemoryTarget {
    User { owner: PrincipalId },
    Project { folder: FolderRef },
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
    /// None represents a target that has yet to be created.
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
    pub title: String,
    pub head: ThreadEntrySeq,
    pub revision: RevisionId,
    pub tainted: bool,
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
}
#[derive(Clone, Debug)]
pub struct ChatRead {
    pub thread: ChatThreadId,
    pub leaf: ThreadEntrySeq,
    pub before: Option<ThreadEntrySeq>,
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
    pub project_only: Option<FolderId>,
    pub in_space_abilities: bool,
}

/// Conservative bucket-level note witness formed server-side when a branch
/// accumulates many exact note witnesses inside the same `(space_id, class,
/// project, project_only, in_space_abilities)` tuple.
///
/// `verified_at_seq` records the canonical `SpaceSeq` of `space_id` at which
/// every collapsed witness was verified live; `acquire_egress` fails closed if
/// any structural or lifecycle change occurs in `space_id` after this sequence.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct NoteBucketEgressWitness {
    pub space_id: SpaceId,
    pub class: DocClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<FolderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_only: Option<FolderId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_space_abilities: bool,
    pub verified_at_seq: SpaceSeq,
}
impl NoteBucketEgressWitness {
    pub fn key(&self) -> NoteBucketKey {
        NoteBucketKey {
            space_id: self.space_id.clone(),
            class: self.class,
            project: self.project.clone(),
            project_only: self.project_only.clone(),
            in_space_abilities: self.in_space_abilities,
        }
    }

    pub fn matches_project(&self, project: &FolderRef) -> bool {
        if self.space_id != project.space_id {
            return false;
        }
        if self.class == DocClass::Skill && self.project.is_none() && self.in_space_abilities {
            return true;
        }
        self.project.as_ref() == Some(&project.folder_id)
            || self.project_only.as_ref() == Some(&project.folder_id)
    }
}

/// Live note witness recorded in a chat branch's monotonic egress scope.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct NoteEgressWitness {
    pub reference: NoteRef,
    pub class: DocClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<FolderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_only: Option<FolderId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_space_abilities: bool,
}
impl NoteEgressWitness {
    pub fn bucket_key(&self) -> NoteBucketKey {
        NoteBucketKey {
            space_id: self.reference.space_id.clone(),
            class: self.class,
            project: self.project.clone(),
            project_only: self.project_only.clone(),
            in_space_abilities: self.in_space_abilities,
        }
    }

    pub fn bucket_at(&self, verified_at_seq: SpaceSeq) -> NoteBucketEgressWitness {
        NoteBucketEgressWitness {
            space_id: self.reference.space_id.clone(),
            class: self.class,
            project: self.project.clone(),
            project_only: self.project_only.clone(),
            in_space_abilities: self.in_space_abilities,
            verified_at_seq,
        }
    }

    pub fn matches_project(&self, project: &FolderRef) -> bool {
        if self.reference.space_id != project.space_id {
            return false;
        }
        if self.class == DocClass::Skill && self.project.is_none() && self.in_space_abilities {
            return true;
        }
        self.project.as_ref() == Some(&project.folder_id)
            || self.project_only.as_ref() == Some(&project.folder_id)
    }
}

/// Bucket key identifying a collapsed folder witness group independent of its
/// canonical watermark sequence.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct FolderBucketKey {
    pub space_id: SpaceId,
    pub project: Option<FolderId>,
    pub project_only: Option<FolderId>,
}

/// Conservative bucket-level folder witness formed server-side when a branch
/// accumulates many exact folder witnesses inside the same `(space_id, project,
/// project_only)` tuple.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct FolderBucketEgressWitness {
    pub space_id: SpaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<FolderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_only: Option<FolderId>,
    pub verified_at_seq: SpaceSeq,
}
impl FolderBucketEgressWitness {
    pub fn key(&self) -> FolderBucketKey {
        FolderBucketKey {
            space_id: self.space_id.clone(),
            project: self.project.clone(),
            project_only: self.project_only.clone(),
        }
    }

    pub fn matches_project(&self, project: &FolderRef) -> bool {
        self.space_id == project.space_id
            && (self.project.as_ref() == Some(&project.folder_id)
                || self.project_only.as_ref() == Some(&project.folder_id))
    }
}

/// Live folder witness recorded in a chat branch's monotonic egress scope.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct FolderEgressWitness {
    pub reference: FolderRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<FolderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_only: Option<FolderId>,
}
impl FolderEgressWitness {
    pub fn bucket_key(&self) -> FolderBucketKey {
        FolderBucketKey {
            space_id: self.reference.space_id.clone(),
            project: self.project.clone(),
            project_only: self.project_only.clone(),
        }
    }

    pub fn bucket_at(&self, verified_at_seq: SpaceSeq) -> FolderBucketEgressWitness {
        FolderBucketEgressWitness {
            space_id: self.reference.space_id.clone(),
            project: self.project.clone(),
            project_only: self.project_only.clone(),
            verified_at_seq,
        }
    }

    pub fn matches_project(&self, project: &FolderRef) -> bool {
        self.reference.space_id == project.space_id
            && (self.reference.folder_id == project.folder_id
                || self.project.as_ref() == Some(&project.folder_id)
                || self.project_only.as_ref() == Some(&project.folder_id))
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub system_ability: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub projects: BTreeSet<FolderRef>,
}
impl BranchEgressScope {
    pub const MAX_WITNESSES: usize = super::MAX_PROVIDER_ORIGINS;
    pub const MAX_TOOL_WITNESSES: usize = 256;
    pub const MAX_BYTES: usize = 256 * 1024;
    /// Exact witnesses in one `(space, class, project, project_only, abilities)`
    /// bucket collapse into a conservative bucket witness at this threshold.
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
            && !self.system_ability
            && self.projects.is_empty()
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
        for project in &self.projects {
            spaces.insert(project.space_id.clone());
        }
        spaces
    }

    pub fn secondary_projects(&self, primary: &SpaceId) -> BTreeSet<FolderRef> {
        let mut out = BTreeSet::new();
        for project in &self.projects {
            if &project.space_id != primary {
                out.insert(project.clone());
            }
        }
        for note in &self.notes {
            if let Some(folder_id) = &note.project_only
                && &note.reference.space_id != primary
            {
                out.insert(FolderRef {
                    space_id: note.reference.space_id.clone(),
                    folder_id: folder_id.clone(),
                });
            }
        }
        for bucket in &self.note_buckets {
            if let Some(folder_id) = &bucket.project_only
                && &bucket.space_id != primary
            {
                out.insert(FolderRef {
                    space_id: bucket.space_id.clone(),
                    folder_id: folder_id.clone(),
                });
            }
        }
        for folder in &self.folders {
            if let Some(folder_id) = &folder.project_only
                && &folder.reference.space_id != primary
            {
                out.insert(FolderRef {
                    space_id: folder.reference.space_id.clone(),
                    folder_id: folder_id.clone(),
                });
            }
        }
        for bucket in &self.folder_buckets {
            if let Some(folder_id) = &bucket.project_only
                && &bucket.space_id != primary
            {
                out.insert(FolderRef {
                    space_id: bucket.space_id.clone(),
                    folder_id: folder_id.clone(),
                });
            }
        }
        out
    }

    pub fn insert_note_witness(&mut self, witness: NoteEgressWitness) {
        self.notes.insert(witness);
    }

    pub fn insert_folder_witness(&mut self, witness: FolderEgressWitness) {
        self.folders.insert(witness);
    }

    pub fn insert_note_bucket(&mut self, bucket: NoteBucketEgressWitness) {
        let key = bucket.key();
        if let Some(existing) = self.note_buckets.iter().find(|b| b.key() == key).cloned() {
            let min_seq = existing.verified_at_seq.min(bucket.verified_at_seq);
            if min_seq != existing.verified_at_seq {
                self.note_buckets.remove(&existing);
                let mut updated = existing;
                updated.verified_at_seq = min_seq;
                self.note_buckets.insert(updated);
            }
        } else {
            self.note_buckets.insert(bucket);
        }
    }

    pub fn insert_folder_bucket(&mut self, bucket: FolderBucketEgressWitness) {
        let key = bucket.key();
        if let Some(existing) = self.folder_buckets.iter().find(|b| b.key() == key).cloned() {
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
    ) -> BTreeSet<K>
    where
        K: Ord + Clone,
    {
        let mut to_collapse = BTreeSet::new();
        let mut counts = BTreeMap::<K, usize>::new();
        let mut remaining_exact = 0usize;
        for item in items {
            let k = key_fn(item);
            if existing_keys.contains(&k) {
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

    /// Return exact witnesses in `self` that will be absorbed into existing
    /// buckets or collapsed into newly oversized buckets, together with the
    /// Spaces whose live `last_seq` watermarks are required.
    pub fn plan_bucket_collapse(
        &self,
    ) -> (
        Vec<NoteEgressWitness>,
        Vec<FolderEgressWitness>,
        BTreeSet<SpaceId>,
    ) {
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
        );
        let mut spaces = BTreeSet::new();
        let mut notes = Vec::new();
        for note in &self.notes {
            if note_keys.contains(&note.bucket_key()) {
                spaces.insert(note.reference.space_id.clone());
                notes.push(note.clone());
            }
        }
        let mut folders = Vec::new();
        for folder in &self.folders {
            if folder_keys.contains(&folder.bucket_key()) {
                spaces.insert(folder.reference.space_id.clone());
                folders.push(folder.clone());
            }
        }
        (notes, folders, spaces)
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

    /// Server-side fail-closed collapse: stamps each newly collapsed bucket
    /// with the verified canonical `SpaceSeq` watermark of its Space (keeping
    /// the minimum watermark when merging into an existing bucket).
    pub fn collapse_oversized_buckets_with_watermarks(
        &mut self,
        watermarks: &BTreeMap<SpaceId, SpaceSeq>,
    ) -> DomainResult<()> {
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
        );
        for key in &note_keys {
            let seq = *watermarks
                .get(&key.space_id)
                .ok_or_else(|| DomainError::validation(ValidationReason::SourceMismatch))?;
            self.insert_note_bucket(NoteBucketEgressWitness {
                space_id: key.space_id.clone(),
                class: key.class,
                project: key.project.clone(),
                project_only: key.project_only.clone(),
                in_space_abilities: key.in_space_abilities,
                verified_at_seq: seq,
            });
        }
        if !note_keys.is_empty() {
            self.notes.retain(|n| !note_keys.contains(&n.bucket_key()));
        }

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
        );
        for key in &folder_keys {
            let seq = *watermarks
                .get(&key.space_id)
                .ok_or_else(|| DomainError::validation(ValidationReason::SourceMismatch))?;
            self.insert_folder_bucket(FolderBucketEgressWitness {
                space_id: key.space_id.clone(),
                project: key.project.clone(),
                project_only: key.project_only.clone(),
                verified_at_seq: seq,
            });
        }
        if !folder_keys.is_empty() {
            self.folders
                .retain(|f| !folder_keys.contains(&f.bucket_key()));
        }
        Ok(())
    }

    pub fn contains_all(&self, other: &Self) -> bool {
        let note_keys: BTreeMap<NoteBucketKey, SpaceSeq> = self
            .note_buckets
            .iter()
            .map(|b| (b.key(), b.verified_at_seq))
            .collect();
        let folder_keys: BTreeMap<FolderBucketKey, SpaceSeq> = self
            .folder_buckets
            .iter()
            .map(|b| (b.key(), b.verified_at_seq))
            .collect();
        (!other.system_ability || self.system_ability)
            && other.note_buckets.iter().all(|b| {
                note_keys
                    .get(&b.key())
                    .is_some_and(|seq| *seq <= b.verified_at_seq)
            })
            && other
                .notes
                .iter()
                .all(|n| self.notes.contains(n) || note_keys.contains_key(&n.bucket_key()))
            && other.folder_buckets.iter().all(|b| {
                folder_keys
                    .get(&b.key())
                    .is_some_and(|seq| *seq <= b.verified_at_seq)
            })
            && other
                .folders
                .iter()
                .all(|f| self.folders.contains(f) || folder_keys.contains_key(&f.bucket_key()))
            && other.space_metadata.is_subset(&self.space_metadata)
            && other.space_projects.is_subset(&self.space_projects)
            && other.projects.is_subset(&self.projects)
    }

    pub fn merge_from(&mut self, other: &Self) {
        for bucket in &other.note_buckets {
            self.insert_note_bucket(bucket.clone());
        }
        for note in &other.notes {
            self.notes.insert(note.clone());
        }
        for bucket in &other.folder_buckets {
            self.insert_folder_bucket(bucket.clone());
        }
        for folder in &other.folders {
            self.folders.insert(folder.clone());
        }
        self.space_metadata
            .extend(other.space_metadata.iter().cloned());
        self.space_projects
            .extend(other.space_projects.iter().cloned());
        self.system_ability |= other.system_ability;
        self.projects.extend(other.projects.iter().cloned());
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
            if !seen_note_buckets.insert(bucket.key()) {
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
            || self.projects.len() > super::MAX_PROVIDER_SECONDARY_PROJECTS + 1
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
    pub tainted: bool,
}
impl AppendChat {
    pub const MAX_STRUCTURED_BODY_BYTES: usize = 256 * 1024;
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
            (Self::CreateNote, "create_note" | "ensure_folder_path")
                | (Self::MoveNote, "move_note" | "ensure_folder_path")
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
    pub title: String,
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
#[derive(Clone, Debug)]
pub struct ContentJob {
    pub id: JobId,
    pub kind: ContentJobKind,
    pub state: JobState,
    pub completed_units: u64,
    pub total_units: Option<u64>,
    pub lease: LeaseEpoch,
    pub artifacts: Vec<ArtifactId>,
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
