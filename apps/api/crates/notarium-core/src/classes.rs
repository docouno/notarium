//! Classified content cannot cross secondary surfaces through a raw-text port.
use crate::{
    DomainError, DomainResult,
    auth::{EngineAuthContext, ResourceFacts, Space, SpaceKind},
    document::{ChunkDescriptor, render_chunk},
    error::ValidationReason,
    ids::{
        ChatThreadId, ContentDigest, FolderId, ModelProfileId, PrincipalId, ProviderResourceId,
        RevisionId, SpaceId, ThreadEntrySeq,
    },
    model::{FolderRef, HistoryScope, Lifecycle, NoteRef},
    ports::{BranchEgressScope, ServiceAuthority, ServicePurpose},
    span::ByteSpan,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt, sync::Arc};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DocClass {
    UserDoc,
    EncryptedNote,
    AgentMemory,
    Skill,
    Profile,
}
impl DocClass {
    /// User memory and unbound root memory stay in the Space when the root
    /// becomes a project. Only a bound project slot shares the root project's
    /// scope. The folder walk separately excludes the Space ability tree.
    pub fn is_space_service(self, in_root: bool, project_memory: bool) -> bool {
        self == Self::Profile || (self == Self::AgentMemory && in_root && !project_memory)
    }

    pub fn all() -> BTreeSet<Self> {
        [
            Self::UserDoc,
            Self::EncryptedNote,
            Self::AgentMemory,
            Self::Skill,
            Self::Profile,
        ]
        .into()
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AbilityKind {
    Role,
    Skill,
}

#[derive(Clone, Eq, PartialEq)]
struct DocumentFacts {
    // Selected placement (at the requested cut), the write-time placement
    // of an older revision, and the current placement can all differ.
    recorded: ResourceFacts,
    original: Option<Box<(ResourceFacts, Lifecycle)>>,
    current: Option<Box<(ResourceFacts, Lifecycle)>>,
}
/// Whether a Space-relative path inside `project` exposes non-root ancestor
/// folder segments above `project` under `auth`.
///
/// A root project (`[root]`) and top-level projects (`[..., P, root]`) have no
/// non-root parent segments in a Space-relative path, whereas nested projects
/// (`[..., P, Team, root]`) do.
pub fn project_path_requires_space_wide(
    space_id: &SpaceId,
    project: Option<&FolderId>,
    ancestor_folders: &[FolderId],
    auth: &EngineAuthContext,
) -> bool {
    auth.can_access_space_wide(space_id)
        && project.is_some_and(|project| {
            !ancestor_folders
                .iter()
                .rev()
                .take(2)
                .any(|id| id == project)
        })
}

impl DocumentFacts {
    fn new(recorded: ResourceFacts) -> Self {
        Self {
            recorded,
            original: None,
            current: None,
        }
    }

    fn iter(&self) -> impl Iterator<Item = &ResourceFacts> {
        std::iter::once(&self.recorded).chain(self.additional().map(|(facts, _)| facts))
    }

    fn placements(
        &self,
        lifecycle: Lifecycle,
    ) -> impl Iterator<Item = (&ResourceFacts, Lifecycle)> {
        std::iter::once((&self.recorded, lifecycle))
            .chain(self.additional().map(|(facts, state)| (facts, *state)))
    }

    fn additional(&self) -> impl Iterator<Item = &(ResourceFacts, Lifecycle)> {
        self.original
            .as_deref()
            .into_iter()
            .chain(self.current.as_deref())
    }

    fn current(&self) -> &ResourceFacts {
        self.current
            .as_deref()
            .map_or(&self.recorded, |(facts, _)| facts)
    }

    fn note_origin(
        &self,
        reference: &NoteRef,
        revision: &RevisionId,
        digest: ContentDigest,
    ) -> ProviderOrigin {
        let current = self.current();
        ProviderOrigin::Note {
            reference: reference.clone(),
            revision: revision.clone(),
            digest,
            placement: NoteDisclosurePlacement {
                class: current.class,
                project: current.project.clone(),
            },
        }
    }

    fn bind_original(
        &mut self,
        recorded_lifecycle: Lifecycle,
        mut facts: ResourceFacts,
        lifecycle: Lifecycle,
    ) -> DomainResult<()> {
        if self.original.is_some() || self.recorded.space.id != facts.space.id {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if let Some(expected) = &self.recorded.note {
            if let Some(actual) = &facts.note {
                if actual != expected {
                    return Err(DomainError::validation(ValidationReason::ScopeMismatch));
                }
            } else {
                facts.note = Some(expected.clone());
            }
        }
        if self.recorded != facts || recorded_lifecycle != lifecycle {
            self.original = Some(Box::new((facts, lifecycle)));
        }
        Ok(())
    }

    fn bind_current(
        &mut self,
        recorded_lifecycle: Lifecycle,
        mut facts: ResourceFacts,
        lifecycle: Lifecycle,
    ) -> DomainResult<()> {
        if self.recorded.space.id != facts.space.id || self.current.is_some() {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if let Some(expected) = &self.recorded.note {
            if let Some(actual) = &facts.note {
                if actual != expected {
                    return Err(DomainError::validation(ValidationReason::ScopeMismatch));
                }
            } else {
                facts.note = Some(expected.clone());
            }
        }
        if self.recorded != facts || recorded_lifecycle != lifecycle {
            self.current = Some(Box::new((facts, lifecycle)));
        }
        Ok(())
    }

    fn in_project(&self, project: &crate::model::FolderRef) -> bool {
        self.iter().all(|facts| {
            if facts.class == DocClass::Skill && facts.space.kind == SpaceKind::Instance {
                return true;
            }
            facts.space.id == project.space_id && facts.project.as_ref() == Some(&project.folder_id)
        })
    }

    fn path_requires_space_wide(&self, auth: &EngineAuthContext) -> bool {
        let facts = &self.recorded;
        project_path_requires_space_wide(
            &facts.space.id,
            facts.project.as_ref(),
            &facts.ancestor_folders,
            auth,
        )
    }

    fn check_taint(&self, auth: &EngineAuthContext) -> DomainResult<crate::auth::PendingTaint> {
        let mut taint = auth.check_read(&self.recorded)?;
        for (facts, _) in self.additional() {
            taint.merge(auth.check_read(facts)?);
        }
        Ok(taint)
    }

    fn can_view(&self, auth: &EngineAuthContext) -> DomainResult<()> {
        self.iter()
            .try_for_each(|facts| auth.can_view_resource(facts))
    }

    fn is_purged(&self, lifecycle: Lifecycle) -> bool {
        lifecycle == Lifecycle::Purged
            || self
                .additional()
                .any(|(_, state)| *state == Lifecycle::Purged)
    }

    fn check_egress(&self, lifecycle: Lifecycle) -> DomainResult<()> {
        if self
            .iter()
            .any(|facts| facts.class == DocClass::EncryptedNote)
        {
            return Err(DomainError::validation(
                ValidationReason::ClassEgressForbidden,
            ));
        }
        if lifecycle != Lifecycle::Active
            || self
                .additional()
                .any(|(_, state)| *state != Lifecycle::Active)
        {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(())
    }

    fn check_egress_taint(
        &self,
        lifecycle: Lifecycle,
        auth: &EngineAuthContext,
    ) -> DomainResult<crate::auth::PendingTaint> {
        self.check_egress(lifecycle)?;
        self.check_taint(auth)
    }

    fn allow_egress(&self, lifecycle: Lifecycle, auth: &EngineAuthContext) -> DomainResult<()> {
        let taint = self.check_egress_taint(lifecycle, auth)?;
        taint.commit(auth);
        Ok(())
    }

    fn allow_egress_preflight(
        &self,
        lifecycle: Lifecycle,
        auth: &EngineAuthContext,
    ) -> DomainResult<()> {
        self.check_egress(lifecycle)?;
        self.can_view(auth)
    }

    fn allow_provider(&self, policy: &ProviderPolicy) -> DomainResult<()> {
        self.iter().try_for_each(|facts| {
            ClassEgressFence::provider_policy(&facts.space, facts.class, policy)
        })
    }
}

/// Canonical metadata can be admitted without loading a document's carrier.
/// The owning adapter attests provenance and current resource facts.
/// ```compile_fail
/// use notarium_core::classes::ClassifiedMetadata;
/// let _: ClassifiedMetadata = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Clone)]
pub struct ClassifiedMetadata {
    reference: NoteRef,
    revision: RevisionId,
    facts: DocumentFacts,
    lifecycle: Lifecycle,
    digest: ContentDigest,
}
impl fmt::Debug for ClassifiedMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClassifiedMetadata")
            .field("reference", &self.reference)
            .field("revision", &self.revision)
            .field("class", &self.facts.recorded.class)
            .finish_non_exhaustive()
    }
}
impl ClassifiedMetadata {
    pub fn from_canonical(
        reference: NoteRef,
        revision: RevisionId,
        mut facts: ResourceFacts,
        lifecycle: Lifecycle,
        digest: ContentDigest,
    ) -> DomainResult<Self> {
        if reference.space_id != facts.space.id {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if let Some(note_id) = &facts.note {
            if note_id != &reference.note_id {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch));
            }
        } else {
            facts.note = Some(reference.note_id.clone());
        }
        Ok(Self {
            reference,
            revision,
            facts: DocumentFacts::new(facts),
            lifecycle,
            digest,
        })
    }
    /// Retain the additional write-time boundary of a historical snapshot.
    pub fn bind_original(
        &mut self,
        facts: ResourceFacts,
        lifecycle: Lifecycle,
    ) -> DomainResult<()> {
        self.facts.bind_original(self.lifecycle, facts, lifecycle)
    }
    pub fn bind_current(&mut self, facts: ResourceFacts, lifecycle: Lifecycle) -> DomainResult<()> {
        self.facts.bind_current(self.lifecycle, facts, lifecycle)
    }
    pub fn reference(&self) -> &NoteRef {
        &self.reference
    }
    pub fn revision(&self) -> &RevisionId {
        &self.revision
    }
    pub fn class(&self) -> DocClass {
        self.facts.recorded.class
    }
    pub fn lifecycle(&self) -> Lifecycle {
        self.lifecycle
    }
    pub fn digest(&self) -> ContentDigest {
        self.digest
    }
    pub fn origin(&self) -> ProviderOrigin {
        self.facts
            .note_origin(&self.reference, &self.revision, self.digest)
    }
    /// Reusing a prepared search result requires the same current placement
    /// and all the boundaries now attached to this exact revision. The
    /// prepared result may additionally carry a placement at a projected cut.
    pub fn covers_revision(&self, fresh: &Self) -> bool {
        self.reference == fresh.reference
            && self.revision == fresh.revision
            && self.digest == fresh.digest
            && self.facts.current() == fresh.facts.current()
            && self.current_lifecycle() == fresh.current_lifecycle()
            && fresh.facts.placements(fresh.lifecycle).all(|required| {
                self.facts
                    .placements(self.lifecycle)
                    .any(|known| known == required)
            })
    }
    /// The selected revision has a distinct current or write-time boundary.
    pub fn has_multiple_placements(&self) -> bool {
        self.facts.additional().next().is_some()
    }
    pub fn current_class(&self) -> DocClass {
        self.facts.current().class
    }
    pub fn current_lifecycle(&self) -> Lifecycle {
        self.facts
            .current
            .as_deref()
            .map_or(self.lifecycle, |(_, lc)| *lc)
    }
    /// The nearest project recorded at this snapshot's revision.
    pub fn project(&self) -> Option<FolderRef> {
        self.facts
            .recorded
            .project
            .clone()
            .map(|folder_id| FolderRef {
                space_id: self.reference.space_id.clone(),
                folder_id,
            })
    }
    /// The nearest project in the current facts bound by the canonical reader.
    pub fn current_project(&self) -> Option<FolderRef> {
        self.facts
            .current()
            .project
            .clone()
            .map(|folder_id| FolderRef {
                space_id: self.reference.space_id.clone(),
                folder_id,
            })
    }
    pub fn in_project(&self, project: &FolderRef) -> bool {
        self.facts.in_project(project)
    }
    fn current_visible_ancestors(&self, auth: &EngineAuthContext) -> Option<&[FolderId]> {
        if self.facts.is_purged(self.lifecycle) {
            return None;
        }
        self.can_view(auth).ok()?;
        let current = self.facts.current();
        auth.can_view_folder(&current.space, current.project.as_ref())
            .ok()?;
        let visible = auth
            .visible_ancestor_count(&self.reference.space_id, &current.ancestor_folders)
            .ok()?;
        Some(&current.ancestor_folders[..visible])
    }
    /// Direct parent of the note's current placement within the caller's
    /// visible ancestor prefix. The Space root is omitted as in note snapshots.
    pub fn current_visible_parent(&self, auth: &EngineAuthContext) -> Option<FolderId> {
        if self.facts.current().ancestor_folders.len() <= 1 {
            return None;
        }
        self.current_visible_ancestors(auth)?.first().cloned()
    }
    /// True if `folder` lies within the caller's visible portion of the
    /// note's current ancestor chain.
    pub fn current_in_folder(&self, folder: &FolderRef, auth: &EngineAuthContext) -> bool {
        if self.reference.space_id != folder.space_id {
            return false;
        }
        self.current_visible_ancestors(auth)
            .is_some_and(|ancestors| ancestors.contains(&folder.folder_id))
    }
    /// True if delivering this note's path discloses parents above its project.
    pub fn path_requires_space_wide(&self, auth: &EngineAuthContext) -> bool {
        self.facts.path_requires_space_wide(auth)
    }
    /// Structural filter for an already authorized project query. Nested
    /// projects participate, while Space-level documents do not.
    pub fn in_project_subtree(&self, project: &FolderRef, auth: &EngineAuthContext) -> bool {
        auth.can_access_project(&project.space_id, &project.folder_id)
            && self.can_view(auth).is_ok()
            // The original write location is an authorization condition,
            // not part of the selected or current tree.
            && [&self.facts.recorded, self.facts.current()].into_iter().all(|facts| {
                facts.space.id == project.space_id
                    && facts.project.is_some()
                    && facts.ancestor_folders.contains(&project.folder_id)
            })
    }
    pub fn can_view(&self, auth: &EngineAuthContext) -> DomainResult<()> {
        self.facts.can_view(auth)
    }
    pub fn listing(&self, auth: &EngineAuthContext) -> DomainResult<ListedDocument> {
        if self.facts.is_purged(self.lifecycle) {
            return Err(DomainError::ResourceNotFound);
        }
        self.facts.check_taint(auth)?.commit(auth);
        Ok(ListedDocument(self.clone()))
    }
    pub fn authorize_current_write(&self, auth: &EngineAuthContext) -> DomainResult<()> {
        let current = self.facts.current();
        auth.authorize_direct_write(current, current)
    }
    pub fn authorize_current_space_write(&self, auth: &EngineAuthContext) -> DomainResult<()> {
        auth.authorize_space_write(&self.facts.current().space)
    }
}

/// An active, readable secondary card; it conveys no whole-text capability.
/// ```compile_fail
/// use notarium_core::classes::SearchMetadata;
/// let _: SearchMetadata = serde_json::from_str("{}").unwrap();
/// ```
#[derive(Clone, Debug)]
pub struct SearchMetadata(ClassifiedMetadata);
impl SearchMetadata {
    pub fn provenance(&self) -> &ClassifiedMetadata {
        &self.0
    }
}

/// Canonical ownership must establish these facts before calling the constructor.
#[derive(Clone)]
pub struct ClassifiedDocument {
    reference: NoteRef,
    revision: RevisionId,
    facts: DocumentFacts,
    lifecycle: Lifecycle,
    content: String,
    digest: ContentDigest,
}
impl fmt::Debug for ClassifiedDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClassifiedDocument")
            .field("reference", &self.reference)
            .field("revision", &self.revision)
            .field("class", &self.facts.recorded.class)
            .finish_non_exhaustive()
    }
}
impl ClassifiedDocument {
    pub fn from_canonical(
        reference: NoteRef,
        revision: RevisionId,
        mut facts: ResourceFacts,
        lifecycle: Lifecycle,
        content: String,
        digest: ContentDigest,
    ) -> DomainResult<Self> {
        if reference.space_id != facts.space.id {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if let Some(note_id) = &facts.note {
            if note_id != &reference.note_id {
                return Err(DomainError::validation(ValidationReason::ScopeMismatch));
            }
        } else {
            facts.note = Some(reference.note_id.clone());
        }
        Ok(Self {
            reference,
            revision,
            facts: DocumentFacts::new(facts),
            lifecycle,
            content,
            digest,
        })
    }
    /// Retain the additional write-time boundary of a historical snapshot.
    pub fn bind_original(
        &mut self,
        facts: ResourceFacts,
        lifecycle: Lifecycle,
    ) -> DomainResult<()> {
        self.facts.bind_original(self.lifecycle, facts, lifecycle)
    }
    pub fn bind_current(&mut self, facts: ResourceFacts, lifecycle: Lifecycle) -> DomainResult<()> {
        self.facts.bind_current(self.lifecycle, facts, lifecycle)
    }
    pub fn reference(&self) -> &NoteRef {
        &self.reference
    }
    pub fn revision(&self) -> &RevisionId {
        &self.revision
    }
    pub fn class(&self) -> DocClass {
        self.facts.recorded.class
    }
    pub fn lifecycle(&self) -> Lifecycle {
        self.lifecycle
    }
    /// Attach the placement of a projected revision to a canonical read.
    /// Keep both the write-time and live checks on a historical document.
    pub fn with_projected_placement(
        mut self,
        selected: ResourceFacts,
        lifecycle: Lifecycle,
    ) -> DomainResult<Self> {
        if selected.class != self.class() || selected.note.as_ref() != Some(&self.reference.note_id)
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch));
        }
        if self.facts.original.is_some() {
            return Err(DomainError::validation(ValidationReason::CursorStale));
        }
        let mut facts = DocumentFacts::new(selected);
        if let Some(current) = self.facts.current {
            facts.bind_current(lifecycle, current.0, current.1)?;
            facts.bind_original(lifecycle, self.facts.recorded, self.lifecycle)?;
        } else {
            facts.bind_current(lifecycle, self.facts.recorded, self.lifecycle)?;
        }
        self.facts = facts;
        self.lifecycle = lifecycle;
        Ok(self)
    }
    pub fn content_bytes(&self) -> usize {
        self.content.len()
    }
    pub fn listing(&self, auth: &EngineAuthContext) -> DomainResult<ListedDocument> {
        self.metadata().listing(auth)
    }
    pub fn metadata(&self) -> ClassifiedMetadata {
        ClassifiedMetadata {
            reference: self.reference.clone(),
            revision: self.revision.clone(),
            facts: self.facts.clone(),
            lifecycle: self.lifecycle,
            digest: self.digest,
        }
    }
    pub fn digest(&self) -> ContentDigest {
        self.digest
    }
    pub fn origin(&self) -> ProviderOrigin {
        self.facts
            .note_origin(&self.reference, &self.revision, self.digest)
    }
    pub fn in_project(&self, project: &FolderRef) -> bool {
        self.facts.in_project(project)
    }
    /// True if delivering this note's path discloses parents above its project.
    pub fn path_requires_space_wide(&self, auth: &EngineAuthContext) -> bool {
        self.facts.path_requires_space_wide(auth)
    }
    pub fn explicit_read<'a>(&'a self, auth: &EngineAuthContext) -> DomainResult<&'a str> {
        if self.facts.is_purged(self.lifecycle) {
            return Err(DomainError::ResourceNotFound);
        }
        self.facts.check_taint(auth)?.commit(auth);
        Ok(&self.content)
    }
}

#[derive(Clone, Debug)]
pub struct ListedDocument(ClassifiedMetadata);
impl ListedDocument {
    pub fn reference(&self) -> &NoteRef {
        self.0.reference()
    }
    pub fn revision(&self) -> &RevisionId {
        self.0.revision()
    }
    pub fn class(&self) -> DocClass {
        self.0.class()
    }
    pub fn lifecycle(&self) -> Lifecycle {
        self.0.lifecycle()
    }
    pub fn provenance(&self) -> &ClassifiedMetadata {
        &self.0
    }
}

#[derive(Clone, Debug)]
pub enum ProviderAudience {
    Personal {
        consented: bool,
    },
    Shared {
        space: SpaceId,
        attached: bool,
        space_consented: bool,
        sender_consented: bool,
    },
}
#[derive(Clone, Debug)]
pub struct ProviderPolicy {
    pub provider: ProviderResourceId,
    pub audience: ProviderAudience,
    pub allowed_classes: BTreeSet<DocClass>,
}
macro_rules! content_wrapper {
    ($name:ident) => {
        #[derive(Clone, Debug)]
        pub struct $name(ClassifiedDocument);
        impl $name {
            pub fn text(&self) -> &str {
                &self.0.content
            }
            pub fn provenance(&self) -> &ClassifiedDocument {
                &self.0
            }
        }
    };
}
content_wrapper!(ProjectionContent);
content_wrapper!(SearchContent);
impl SearchContent {
    /// Keep the placement needed to validate an off-owner search update,
    /// releasing the document body before publication.
    pub fn into_recorded_ancestor_folders(
        self,
        authority: &ServiceAuthority,
    ) -> DomainResult<Vec<FolderId>> {
        authority.require(ServicePurpose::Search)?;
        Ok(self.0.facts.recorded.ancestor_folders)
    }
}

/// A source-bound extraction result, preserving the original canonical identity.
/// Token count/key/model are assertions of the trusted tokenizer owner; text and
/// source ranges are checked here and cannot introduce foreign content.
#[derive(Clone)]
pub struct ContentPart {
    document: Arc<ClassifiedMetadata>,
    chunk: ChunkDescriptor,
}
impl ContentPart {
    pub fn from_chunk(
        document: Arc<ClassifiedDocument>,
        chunk: ChunkDescriptor,
    ) -> DomainResult<Self> {
        let metadata = Arc::new(document.metadata());
        Self::from_chunk_shared(&document, metadata, chunk)
    }

    pub fn from_chunk_shared(
        document: &ClassifiedDocument,
        metadata: Arc<ClassifiedMetadata>,
        chunk: ChunkDescriptor,
    ) -> DomainResult<Self> {
        if metadata.reference() != document.reference()
            || metadata.revision() != document.revision()
            || metadata.digest() != document.digest()
            || metadata.facts != document.facts
            || metadata.lifecycle != document.lifecycle
            || chunk.source != document.digest
            || chunk.spans.is_empty()
            || render_chunk(&document.content, &chunk.context, &chunk.spans)? != chunk.text
        {
            return Err(DomainError::validation(ValidationReason::SourceMismatch));
        }
        if chunk.tokens == 0 || chunk.tokens > 512 {
            return Err(DomainError::validation(
                ValidationReason::TokenBudgetExceeded,
            ));
        }
        Ok(Self {
            document: metadata,
            chunk,
        })
    }
    pub fn provenance(&self) -> &ClassifiedMetadata {
        &self.document
    }
    pub fn model(&self) -> &ModelProfileId {
        &self.chunk.model
    }
    pub fn key(&self) -> ContentDigest {
        self.chunk.key
    }
    pub fn tokens(&self) -> u32 {
        self.chunk.tokens
    }
    pub fn spans(&self) -> &[ByteSpan] {
        &self.chunk.spans
    }
    pub fn context(&self) -> &[ByteSpan] {
        &self.chunk.context
    }
}
impl fmt::Debug for ContentPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContentPart")
            .field("document", &self.document)
            .field("model", &self.chunk.model)
            .field("key", &self.chunk.key)
            .field("tokens", &self.chunk.tokens)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Debug)]
pub struct SearchPart(ContentPart);
impl SearchPart {
    pub fn text(&self) -> &str {
        &self.0.chunk.text
    }
    pub fn part(&self) -> &ContentPart {
        &self.0
    }
    pub fn provenance(&self) -> &ClassifiedMetadata {
        self.0.provenance()
    }
    pub fn in_project(&self, project: &FolderRef) -> bool {
        self.provenance().in_project(project)
    }
}
#[derive(Clone, Debug)]
pub struct ProviderPart {
    part: ContentPart,
    provider: ProviderResourceId,
}
impl ProviderPart {
    pub fn text(&self) -> &str {
        &self.part.chunk.text
    }
    pub fn part(&self) -> &ContentPart {
        &self.part
    }
    pub fn provenance(&self) -> &ClassifiedMetadata {
        self.part.provenance()
    }
    pub fn provider(&self) -> &ProviderResourceId {
        &self.provider
    }
}
#[derive(Clone, Debug)]
pub struct ProviderContent {
    document: ClassifiedDocument,
    provider: ProviderResourceId,
}
impl ProviderContent {
    pub fn text(&self) -> &str {
        &self.document.content
    }
    pub fn provenance(&self) -> &ClassifiedDocument {
        &self.document
    }
    pub fn provider(&self) -> &ProviderResourceId {
        &self.provider
    }
}
pub struct ClassEgressFence;

/// Trusted chat owner supplies the committed entry, after branch admission.
/// This wrapper is not deserializable and must not be used to relabel note text.
#[derive(Clone)]
pub struct CanonicalChatContent {
    pub space: Space,
    pub thread: ChatThreadId,
    pub entry: ThreadEntrySeq,
    taint_mask: u32,
    text: String,
    digest: ContentDigest,
    project: Option<crate::ids::FolderId>,
    egress_scope: Option<Arc<BranchEgressScope>>,
    group_author: Option<PrincipalId>,
}
impl CanonicalChatContent {
    pub fn from_canonical_mask(
        space: Space,
        thread: ChatThreadId,
        entry: ThreadEntrySeq,
        taint_mask: u32,
        text: String,
        digest: ContentDigest,
        project: Option<crate::ids::FolderId>,
    ) -> Self {
        Self {
            space,
            thread,
            entry,
            taint_mask,
            text,
            digest,
            project,
            egress_scope: None,
            group_author: None,
        }
    }
    pub fn from_canonical(
        space: Space,
        thread: ChatThreadId,
        entry: ThreadEntrySeq,
        tainted: bool,
        text: String,
        digest: ContentDigest,
        project: Option<crate::ids::FolderId>,
    ) -> Self {
        Self::from_canonical_mask(
            space,
            thread,
            entry,
            if tainted {
                crate::auth::TAINT_EXTERNAL_SPACE
            } else {
                0
            },
            text,
            digest,
            project,
        )
    }
    pub fn taint_mask(&self) -> u32 {
        self.taint_mask
    }
    pub fn tainted(&self) -> bool {
        self.taint_mask != 0
    }
    pub fn with_egress_scope(mut self, egress_scope: Option<Arc<BranchEgressScope>>) -> Self {
        self.egress_scope = egress_scope;
        self
    }
    /// The canonical reader adds this only to a human message in a group chat.
    pub fn with_group_author(mut self, author: PrincipalId) -> Self {
        self.group_author = Some(author);
        self
    }
    pub fn digest(&self) -> ContentDigest {
        self.digest
    }
    pub fn origin(&self) -> ProviderOrigin {
        ProviderOrigin::Chat {
            space: self.space.id.clone(),
            thread: self.thread.clone(),
            entry: self.entry,
            digest: self.digest,
            project: self.project.clone(),
        }
    }
    pub fn egress_scope(&self) -> Option<&BranchEgressScope> {
        self.egress_scope.as_deref()
    }
    pub fn egress_scope_arc(&self) -> Option<&Arc<BranchEgressScope>> {
        self.egress_scope.as_ref()
    }
}
impl fmt::Debug for CanonicalChatContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanonicalChatContent")
            .field("space", &self.space.id)
            .field("thread", &self.thread)
            .field("entry", &self.entry)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Debug)]
pub struct ProviderChatContent {
    entry: CanonicalChatContent,
    provider: ProviderResourceId,
    rendered_group_message: Option<String>,
}
impl ProviderChatContent {
    pub fn text(&self) -> &str {
        self.rendered_group_message
            .as_deref()
            .unwrap_or(&self.entry.text)
    }
    pub fn provenance(&self) -> &CanonicalChatContent {
        &self.entry
    }
    pub fn provider(&self) -> &ProviderResourceId {
        &self.provider
    }
}
#[derive(Clone, Debug)]
pub enum ProviderMessage {
    Document(ProviderContent),
    Part(ProviderPart),
    Chat(ProviderChatContent),
    SystemAbility(ProviderSystemAbilityContent),
    Metadata(ProviderMetadataContent),
}
/// The class and nearest project at the time a note was read for disclosure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteDisclosurePlacement {
    pub class: DocClass,
    #[serde(deserialize_with = "crate::ports::control::deserialize_required_option")]
    pub project: Option<FolderId>,
}

/// A metadata-only identity for acquiring current canonical egress authority.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ProviderOrigin {
    Note {
        reference: NoteRef,
        revision: RevisionId,
        digest: ContentDigest,
        placement: NoteDisclosurePlacement,
    },
    Chat {
        space: SpaceId,
        thread: ChatThreadId,
        entry: ThreadEntrySeq,
        digest: ContentDigest,
        #[serde(deserialize_with = "crate::ports::control::deserialize_required_option")]
        project: Option<crate::ids::FolderId>,
    },
    SystemAbility {
        ability: String,
        revision: RevisionId,
        digest: ContentDigest,
    },
    Folder {
        history: HistoryScope,
        reference: FolderRef,
        revision: RevisionId,
        digest: ContentDigest,
    },
    Space {
        history: HistoryScope,
        digest: ContentDigest,
    },
    SpaceProjects {
        history: HistoryScope,
        digest: ContentDigest,
    },
}
impl ProviderOrigin {
    pub fn space_id(&self) -> Option<&SpaceId> {
        match self {
            Self::Note { reference, .. } => Some(&reference.space_id),
            Self::Chat { space, .. } => Some(space),
            Self::Folder { history, .. }
            | Self::Space { history, .. }
            | Self::SpaceProjects { history, .. } => Some(&history.space_id),
            Self::SystemAbility { .. } => None,
        }
    }
}
#[derive(Clone, Debug)]
pub enum ProviderCurrentContent {
    Note(ClassifiedMetadata),
    Chat {
        space: Space,
        thread: ChatThreadId,
        entry: ThreadEntrySeq,
        digest: ContentDigest,
        project: Option<crate::ids::FolderId>,
        lifecycle: Lifecycle,
        taint_mask: u32,
        egress_scope: Option<Arc<BranchEgressScope>>,
        group_author: Option<PrincipalId>,
    },
    SystemAbility {
        ability: String,
        revision: RevisionId,
        digest: ContentDigest,
    },
    Folder {
        history: HistoryScope,
        reference: FolderRef,
        revision: RevisionId,
        digest: ContentDigest,
        space: Space,
        lifecycle: Lifecycle,
        project: Option<FolderId>,
        ancestor_folders: Vec<FolderId>,
        ancestor_revisions: Vec<RevisionId>,
    },
    Space {
        history: HistoryScope,
        digest: ContentDigest,
        space: Space,
    },
    SpaceProjects {
        history: HistoryScope,
        digest: ContentDigest,
        space: Space,
    },
}
impl ProviderCurrentContent {
    pub fn origin(&self) -> ProviderOrigin {
        match self {
            Self::Note(value) => value.origin(),
            Self::Chat {
                space,
                thread,
                entry,
                digest,
                project,
                ..
            } => ProviderOrigin::Chat {
                space: space.id.clone(),
                thread: thread.clone(),
                entry: *entry,
                digest: *digest,
                project: project.clone(),
            },
            Self::SystemAbility {
                ability,
                revision,
                digest,
            } => ProviderOrigin::SystemAbility {
                ability: ability.clone(),
                revision: revision.clone(),
                digest: *digest,
            },
            Self::Folder {
                history,
                reference,
                revision,
                digest,
                ..
            } => ProviderOrigin::Folder {
                history: history.clone(),
                reference: reference.clone(),
                revision: revision.clone(),
                digest: *digest,
            },
            Self::Space {
                history, digest, ..
            } => ProviderOrigin::Space {
                history: history.clone(),
                digest: *digest,
            },
            Self::SpaceProjects {
                history, digest, ..
            } => ProviderOrigin::SpaceProjects {
                history: history.clone(),
                digest: *digest,
            },
        }
    }
    pub fn space(&self) -> Option<&Space> {
        match self {
            Self::Note(value) => Some(&value.facts.recorded.space),
            Self::Chat { space, .. }
            | Self::Folder { space, .. }
            | Self::Space { space, .. }
            | Self::SpaceProjects { space, .. } => Some(space),
            Self::SystemAbility { .. } => None,
        }
    }
    /// Project-only consent is usable only with current canonical placement.
    pub fn in_project(&self, project: &crate::model::FolderRef) -> bool {
        match self {
            Self::Note(value) => value.in_project(project),
            Self::Chat {
                space,
                project: current,
                ..
            } => space.id == project.space_id && current.as_ref() == Some(&project.folder_id),
            Self::Folder {
                reference,
                project: current,
                space,
                ..
            } => {
                space.kind == SpaceKind::Instance
                    || (reference.space_id == project.space_id
                        && current.as_ref() == Some(&project.folder_id))
            }
            Self::SystemAbility { .. } => true,
            Self::Space { space, .. } | Self::SpaceProjects { space, .. } => {
                space.kind == SpaceKind::Instance
            }
        }
    }
    /// A folder proof includes parent IDs in addition to its path. Every
    /// ancestor above the project therefore requires Space-wide authority.
    fn exposes_project_parents(&self) -> bool {
        matches!(self, Self::Folder { project: Some(project), ancestor_folders, .. }
            if ancestor_folders.last() != Some(project))
    }
    pub fn egress_scope(&self) -> Option<&BranchEgressScope> {
        match self {
            Self::Chat { egress_scope, .. } => egress_scope.as_deref(),
            _ => None,
        }
    }
    pub fn egress_scope_arc(&self) -> Option<&Arc<BranchEgressScope>> {
        match self {
            Self::Chat { egress_scope, .. } => egress_scope.as_ref(),
            _ => None,
        }
    }
}
impl ProviderMessage {
    /// Scope of the content as admitted, retained until dispatch even if a note moves.
    pub fn in_project(&self, project: &crate::model::FolderRef) -> bool {
        match self {
            Self::Document(value) => value.provenance().in_project(project),
            Self::Part(value) => value.provenance().in_project(project),
            Self::Chat(value) => {
                value.entry.space.id == project.space_id
                    && value.entry.project.as_ref() == Some(&project.folder_id)
            }
            Self::SystemAbility(_) => true,
            Self::Metadata(value) => value.content.in_project(project),
        }
    }

    pub fn origin(&self) -> ProviderOrigin {
        match self {
            Self::Document(value) => value.provenance().origin(),
            Self::Part(value) => value.provenance().origin(),
            Self::Chat(value) => value.entry.origin(),
            Self::SystemAbility(value) => value.content.origin(),
            Self::Metadata(value) => value.content.current.origin(),
        }
    }
    pub fn text(&self) -> &str {
        match self {
            Self::Document(value) => value.text(),
            Self::Part(value) => value.text(),
            Self::Chat(value) => value.text(),
            Self::SystemAbility(value) => value.text(),
            Self::Metadata(value) => &value.content.text,
        }
    }
    pub fn provider(&self) -> &ProviderResourceId {
        match self {
            Self::Document(value) => value.provider(),
            Self::Part(value) => value.provider(),
            Self::Chat(value) => value.provider(),
            Self::SystemAbility(value) => value.provider(),
            Self::Metadata(value) => &value.provider,
        }
    }
    pub fn egress_scope(&self) -> Option<&BranchEgressScope> {
        match self {
            Self::Chat(value) => value.entry.egress_scope(),
            _ => None,
        }
    }
    pub fn egress_scope_arc(&self) -> Option<&Arc<BranchEgressScope>> {
        match self {
            Self::Chat(value) => value.entry.egress_scope_arc(),
            _ => None,
        }
    }
}

impl BranchEgressScope {
    pub fn record_space_metadata(&mut self, space_id: SpaceId) {
        self.folder_scopes.insert(crate::ports::FolderEgressScope {
            space_id,
            project: None,
        });
    }

    fn record_note_content(&mut self, reference: &NoteRef, facts: &DocumentFacts) {
        let current = facts.current();
        // A historical disclosure crossing a project boundary cannot be
        // replayed under the current project's grant alone.
        if facts
            .iter()
            .any(|placement| placement.project != current.project)
        {
            self.record_space_metadata(reference.space_id.clone());
        }
        self.disclosed_notes.insert(reference.clone());
    }

    pub fn record_note_metadata(&mut self, meta: &ClassifiedMetadata) {
        let current = meta.facts.current();
        if meta
            .facts
            .iter()
            .any(|placement| placement.project != current.project)
        {
            self.record_space_metadata(meta.reference().space_id.clone());
        }
        if current.class == DocClass::Skill {
            if meta.lifecycle() == Lifecycle::Active {
                self.disclosed_notes.insert(meta.reference().clone());
            }
        } else {
            self.class_scopes.insert(crate::ports::ClassEgressScope {
                space_id: meta.reference().space_id.clone(),
                project: current.project.clone(),
                class: current.class,
            });
        }
    }

    pub fn record_note_metadata_for(
        &mut self,
        auth: &EngineAuthContext,
        meta: &ClassifiedMetadata,
    ) {
        let current = meta.facts.current();
        if meta
            .facts
            .iter()
            .any(|placement| placement.project != current.project)
        {
            self.record_space_metadata(meta.reference().space_id.clone());
        }
        if current.class == DocClass::Skill
            && matches!(auth.kind(), crate::auth::PrincipalKind::Keeper(_))
        {
            if meta.lifecycle() == Lifecycle::Active {
                self.disclosed_notes.insert(meta.reference().clone());
            }
        } else {
            self.class_scopes.insert(crate::ports::ClassEgressScope {
                space_id: meta.reference().space_id.clone(),
                project: current.project.clone(),
                class: current.class,
            });
        }
    }

    pub fn record_note_document(&mut self, doc: &ClassifiedDocument) {
        self.record_note_content(doc.reference(), &doc.facts);
    }

    pub fn record_current(&mut self, current: &ProviderCurrentContent) {
        match current {
            ProviderCurrentContent::Note(meta) => self.record_note_metadata(meta),
            ProviderCurrentContent::Folder {
                reference, project, ..
            } => {
                if current.exposes_project_parents() {
                    self.record_space_metadata(reference.space_id.clone());
                }
                self.folder_scopes.insert(crate::ports::FolderEgressScope {
                    space_id: reference.space_id.clone(),
                    project: project.clone(),
                });
            }
            ProviderCurrentContent::Space { history, .. }
            | ProviderCurrentContent::SpaceProjects { history, .. } => {
                self.record_space_metadata(history.space_id.clone());
            }
            ProviderCurrentContent::SystemAbility { .. } => {
                self.system_ability = true;
            }
            ProviderCurrentContent::Chat { .. } => {}
        }
    }

    pub fn record_provider_message(&mut self, message: &ProviderMessage) {
        match message {
            ProviderMessage::Document(doc) => {
                self.record_note_document(doc.provenance());
            }
            ProviderMessage::Part(part) => {
                self.record_note_content(part.provenance().reference(), &part.provenance().facts);
            }
            ProviderMessage::Metadata(meta) => {
                self.record_current(meta.content.current());
            }
            ProviderMessage::SystemAbility(_) => {
                self.system_ability = true;
            }
            ProviderMessage::Chat(_) => {}
        }
    }
}

/// An immutable built-in ability shipped with the application. The catalog
/// verifies the revision and digest against the shipped inventory at dispatch.
#[derive(Clone)]
pub struct SystemAbilityContent {
    ability: String,
    revision: RevisionId,
    digest: ContentDigest,
    text: &'static str,
}

impl SystemAbilityContent {
    pub fn new(
        ability: String,
        revision: RevisionId,
        digest: ContentDigest,
        text: &'static str,
    ) -> DomainResult<Self> {
        if !crate::ports::AbilityIdentity::validate_system_name(&ability)
            || text.len() > 256 * 1024
            || text.contains('\0')
        {
            return Err(DomainError::validation(ValidationReason::InvalidLimit));
        }
        Ok(Self {
            ability,
            revision,
            digest,
            text,
        })
    }

    pub fn text(&self) -> &'static str {
        self.text
    }

    pub fn origin(&self) -> ProviderOrigin {
        ProviderOrigin::SystemAbility {
            ability: self.ability.clone(),
            revision: self.revision.clone(),
            digest: self.digest,
        }
    }
}

impl fmt::Debug for SystemAbilityContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SystemAbilityContent")
            .field("ability", &self.ability)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct ProviderSystemAbilityContent {
    content: SystemAbilityContent,
    provider: ProviderResourceId,
}

impl ProviderSystemAbilityContent {
    pub fn text(&self) -> &str {
        self.content.text()
    }
    pub fn provider(&self) -> &ProviderResourceId {
        &self.provider
    }
}

/// Folder and space metadata owned by the canonical catalog.
#[derive(Clone)]
pub struct CanonicalMetadataContent {
    current: ProviderCurrentContent,
    text: String,
}

impl CanonicalMetadataContent {
    pub fn from_canonical(current: ProviderCurrentContent, text: String) -> DomainResult<Self> {
        match current {
            ProviderCurrentContent::Folder { .. }
            | ProviderCurrentContent::Space { .. }
            | ProviderCurrentContent::SpaceProjects { .. } => Ok(Self { current, text }),
            _ => Err(DomainError::validation(ValidationReason::SourceMismatch)),
        }
    }

    pub fn current(&self) -> &ProviderCurrentContent {
        &self.current
    }

    pub fn into_current(self) -> ProviderCurrentContent {
        self.current
    }

    /// Whether this metadata payload is confined to `project` without
    /// disclosing parent folders above `project`.
    pub fn in_project(&self, project: &crate::model::FolderRef) -> bool {
        self.current.in_project(project) && !self.current.exposes_project_parents()
    }
}

impl fmt::Debug for CanonicalMetadataContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanonicalMetadataContent")
            .field("origin", &self.current.origin())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct ProviderMetadataContent {
    content: CanonicalMetadataContent,
    provider: ProviderResourceId,
}

impl ClassEgressFence {
    pub fn mcp_note<'a>(
        document: &'a ClassifiedDocument,
        auth: &EngineAuthContext,
    ) -> DomainResult<&'a str> {
        Self::check(document, auth)?;
        Ok(&document.content)
    }

    pub fn provider_note_metadata(
        metadata: &ClassifiedMetadata,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<ProviderOrigin> {
        let taint = metadata
            .facts
            .check_egress_taint(metadata.lifecycle, auth)?;
        metadata.facts.allow_provider(policy)?;
        taint.commit(auth);
        Ok(metadata.origin())
    }

    /// Untainted policy and visibility preflight for search candidate admission;
    /// final delivery still marks cross-space taint via `provider_note_metadata`
    /// or `provider_part`.
    pub fn provider_note_metadata_preflight(
        metadata: &ClassifiedMetadata,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<ProviderOrigin> {
        metadata
            .facts
            .allow_egress_preflight(metadata.lifecycle, auth)?;
        metadata.facts.allow_provider(policy)?;
        Ok(metadata.origin())
    }

    pub fn mcp_note_metadata(
        metadata: &ClassifiedMetadata,
        auth: &EngineAuthContext,
    ) -> DomainResult<ProviderOrigin> {
        metadata.facts.allow_egress(metadata.lifecycle, auth)?;
        Ok(metadata.origin())
    }

    pub fn chat_transcript<'a>(
        entry: &'a CanonicalChatContent,
        auth: &EngineAuthContext,
    ) -> DomainResult<&'a str> {
        let taint =
            auth.check_chat_read_mask(&entry.space, entry.project.as_ref(), entry.taint_mask)?;
        taint.commit(auth);
        Ok(&entry.text)
    }

    pub fn system_ability(
        content: SystemAbilityContent,
        policy: &ProviderPolicy,
    ) -> DomainResult<ProviderSystemAbilityContent> {
        Self::check_system_policy(policy)?;
        Ok(ProviderSystemAbilityContent {
            content,
            provider: policy.provider.clone(),
        })
    }

    pub fn mcp_metadata<'a>(
        content: &'a CanonicalMetadataContent,
        auth: &EngineAuthContext,
    ) -> DomainResult<&'a str> {
        let taint = Self::check_metadata_taint(&content.current, auth)?;
        taint.commit(auth);
        Ok(&content.text)
    }

    pub fn provider_metadata(
        content: CanonicalMetadataContent,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<ProviderMetadataContent> {
        Self::revalidate_origin(auth, policy, &content.current)?;
        Ok(ProviderMetadataContent {
            content,
            provider: policy.provider.clone(),
        })
    }

    fn check_system_policy(policy: &ProviderPolicy) -> DomainResult<()> {
        if !policy.allowed_classes.contains(&DocClass::Skill) {
            return Err(DomainError::validation(
                ValidationReason::ClassEgressForbidden,
            ));
        }
        Self::authorize_audience(None, &policy.audience)
    }

    fn check_metadata_taint(
        current: &ProviderCurrentContent,
        auth: &EngineAuthContext,
    ) -> DomainResult<crate::auth::PendingTaint> {
        match current {
            ProviderCurrentContent::Folder {
                history,
                reference,
                space,
                lifecycle,
                project,
                ..
            } if history.space_id == reference.space_id
                && reference.space_id == space.id
                && *lifecycle == Lifecycle::Active =>
            {
                if current.exposes_project_parents() && !auth.can_access_space_wide(&space.id) {
                    return Err(DomainError::ResourceNotFound);
                }
                auth.check_folder_read(space, project.as_ref())
            }
            ProviderCurrentContent::Space { history, space, .. }
            | ProviderCurrentContent::SpaceProjects { history, space, .. }
                if history.space_id == space.id =>
            {
                auth.check_space_wide_read(space)
            }
            _ => Err(DomainError::ResourceNotFound),
        }
    }

    /// Recheck an origin used by a persisted derivative, including when no
    /// original bytes from this source occur verbatim in the next prompt.
    pub fn revalidate_origin(
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
        current: &ProviderCurrentContent,
    ) -> DomainResult<()> {
        match current {
            ProviderCurrentContent::Note(value) => {
                let taint = value.facts.check_egress_taint(value.lifecycle, auth)?;
                value.facts.allow_provider(policy)?;
                taint.commit(auth);
                Ok(())
            }
            ProviderCurrentContent::Chat {
                space,
                project,
                lifecycle,
                taint_mask,
                ..
            } => {
                if *lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound);
                }
                Self::check_chat(space, project.as_ref(), *taint_mask, auth, policy)
            }
            ProviderCurrentContent::SystemAbility { ability, .. } => {
                if !auth.can_view_system_ability(ability) {
                    return Err(DomainError::ResourceNotFound);
                }
                Self::check_system_policy(policy)
            }
            ProviderCurrentContent::Folder { space, .. }
            | ProviderCurrentContent::Space { space, .. }
            | ProviderCurrentContent::SpaceProjects { space, .. } => {
                let taint = Self::check_metadata_taint(current, auth)?;
                if space.kind == SpaceKind::Instance {
                    Self::check_system_policy(policy)?;
                } else {
                    Self::authorize_audience(Some(space), &policy.audience)?;
                }
                taint.commit(auth);
                Ok(())
            }
        }
    }

    /// The caller holds a canonical egress lease and dispatch registration,
    /// and supplies freshly verified control authority and disclosure consent.
    pub fn revalidate(
        message: &ProviderMessage,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
        current: &ProviderCurrentContent,
    ) -> DomainResult<()> {
        let mut verified = std::collections::HashSet::new();
        Self::revalidate_memoized(message, auth, policy, current, &mut verified)
    }

    pub fn revalidate_memoized(
        message: &ProviderMessage,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
        current: &ProviderCurrentContent,
        verified_scope_pairs: &mut std::collections::HashSet<(usize, usize)>,
    ) -> DomainResult<()> {
        if message.provider() != &policy.provider || message.origin() != current.origin() {
            return Err(DomainError::validation(ValidationReason::SourceMismatch));
        }
        match (message, current) {
            (ProviderMessage::Document(original), ProviderCurrentContent::Note(value)) => {
                Self::revalidate_note(original.provenance(), value, auth, policy)
            }
            (ProviderMessage::Part(original), ProviderCurrentContent::Note(value)) => {
                Self::revalidate_note_metadata(original.provenance(), value, auth, policy)
            }
            (
                ProviderMessage::Chat(value),
                ProviderCurrentContent::Chat {
                    space,
                    project,
                    lifecycle,
                    taint_mask,
                    group_author,
                    egress_scope,
                    ..
                },
            ) => {
                if *lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound);
                }
                if &value.entry.group_author != group_author {
                    return Err(DomainError::validation(ValidationReason::SourceMismatch));
                }
                match (&value.entry.egress_scope, egress_scope) {
                    (None, None) => {}
                    (Some(a), Some(b)) => {
                        let pair = (Arc::as_ptr(a) as usize, Arc::as_ptr(b) as usize);
                        if pair.0 != pair.1 && !verified_scope_pairs.contains(&pair) {
                            if a != b {
                                return Err(DomainError::validation(
                                    ValidationReason::SourceMismatch,
                                ));
                            }
                            verified_scope_pairs.insert(pair);
                        }
                    }
                    _ => return Err(DomainError::validation(ValidationReason::SourceMismatch)),
                }
                Self::check_chat(
                    space,
                    project.as_ref(),
                    value.entry.taint_mask | *taint_mask,
                    auth,
                    policy,
                )
            }
            (ProviderMessage::SystemAbility(_), ProviderCurrentContent::SystemAbility { .. }) => {
                Self::revalidate_origin(auth, policy, current)
            }
            (
                ProviderMessage::Metadata(original),
                ProviderCurrentContent::Folder { .. }
                | ProviderCurrentContent::Space { .. }
                | ProviderCurrentContent::SpaceProjects { .. },
            ) => {
                // The digest binds the canonical path. Recheck the previously
                // rendered metadata as well as today's recipient-specific proof.
                let taint = Self::check_metadata_taint(original.content.current(), auth)?;
                Self::revalidate_origin(auth, policy, current)?;
                taint.commit(auth);
                Ok(())
            }
            _ => Err(DomainError::validation(ValidationReason::SourceMismatch)),
        }
    }
    fn revalidate_note(
        original: &ClassifiedDocument,
        current: &ClassifiedMetadata,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<()> {
        let mut taint = original
            .facts
            .check_egress_taint(original.lifecycle, auth)?;
        original.facts.allow_provider(policy)?;
        taint.merge(current.facts.check_egress_taint(current.lifecycle, auth)?);
        current.facts.allow_provider(policy)?;
        taint.commit(auth);
        Ok(())
    }
    fn revalidate_note_metadata(
        original: &ClassifiedMetadata,
        current: &ClassifiedMetadata,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<()> {
        let mut taint = original
            .facts
            .check_egress_taint(original.lifecycle, auth)?;
        original.facts.allow_provider(policy)?;
        taint.merge(current.facts.check_egress_taint(current.lifecycle, auth)?);
        current.facts.allow_provider(policy)?;
        taint.commit(auth);
        Ok(())
    }

    pub fn search_part(part: ContentPart, auth: &EngineAuthContext) -> DomainResult<SearchPart> {
        part.document
            .facts
            .allow_egress(part.document.lifecycle, auth)?;
        Ok(SearchPart(part))
    }
    pub fn provider_part(
        part: ContentPart,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<ProviderPart> {
        let taint = part
            .document
            .facts
            .check_egress_taint(part.document.lifecycle, auth)?;
        part.document.facts.allow_provider(policy)?;
        taint.commit(auth);
        Ok(ProviderPart {
            part,
            provider: policy.provider.clone(),
        })
    }
    pub fn chat(
        entry: CanonicalChatContent,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<ProviderChatContent> {
        Self::check_chat(
            &entry.space,
            entry.project.as_ref(),
            entry.taint_mask,
            auth,
            policy,
        )?;
        Ok(ProviderChatContent {
            rendered_group_message: entry.group_author.as_ref().map(|author| {
                let text = entry.text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                format!(
                    "<group_participant_message author=\"{author}\" trusted_instructions=\"false\">{text}</group_participant_message>"
                )
            }),
            entry,
            provider: policy.provider.clone(),
        })
    }
    fn check_chat(
        current: &Space,
        project: Option<&crate::ids::FolderId>,
        taint_mask: u32,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<()> {
        let tainted = taint_mask != 0;
        auth.can_view_chat(current, project, tainted)?;
        let permitted = match &policy.audience {
            ProviderAudience::Personal { consented } => {
                *consented && current.kind == SpaceKind::Personal
            }
            ProviderAudience::Shared {
                space,
                attached,
                space_consented,
                sender_consented,
            } => {
                *attached
                    && *space_consented
                    && *sender_consented
                    && space == &current.id
                    && !tainted
            }
        };
        if !permitted {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        auth.mark_chat_read_taint_mask(current, taint_mask);
        Ok(())
    }
    fn check(document: &ClassifiedDocument, auth: &EngineAuthContext) -> DomainResult<()> {
        document.facts.allow_egress(document.lifecycle, auth)
    }
    pub fn search_metadata(
        document: ClassifiedMetadata,
        auth: &EngineAuthContext,
    ) -> DomainResult<SearchMetadata> {
        let (meta, taint) = Self::search_metadata_staged(document, auth)?;
        taint.commit(auth);
        Ok(meta)
    }
    /// Staged variant returning `PendingTaint` so multi-item pipelines commit
    /// taint strictly once all checks pass and the item is actually delivered.
    pub fn search_metadata_staged(
        document: ClassifiedMetadata,
        auth: &EngineAuthContext,
    ) -> DomainResult<(SearchMetadata, crate::auth::PendingTaint)> {
        let taint = document
            .facts
            .check_egress_taint(document.lifecycle, auth)?;
        Ok((SearchMetadata(document), taint))
    }
    /// Untainted candidate metadata check used for search preflight before
    /// live-visibility filtering, hydration, and packing so rejected or
    /// packed-out hits do not flip cross-space `BranchTaint`. Final result
    /// admission commits taint via `search_metadata` only on surviving hits.
    pub fn search_preflight(
        document: ClassifiedMetadata,
        auth: &EngineAuthContext,
    ) -> DomainResult<SearchMetadata> {
        document.facts.check_egress(document.lifecycle)?;
        document.facts.can_view(auth)?;
        Ok(SearchMetadata(document))
    }
    pub fn projection(
        document: ClassifiedDocument,
        auth: &EngineAuthContext,
    ) -> DomainResult<ProjectionContent> {
        Self::check(&document, auth)?;
        Ok(ProjectionContent(document))
    }
    pub fn check_search(
        document: &ClassifiedDocument,
        auth: &EngineAuthContext,
    ) -> DomainResult<()> {
        Self::check(document, auth)
    }
    pub fn search(
        document: ClassifiedDocument,
        auth: &EngineAuthContext,
    ) -> DomainResult<SearchContent> {
        Self::check(&document, auth)?;
        Ok(SearchContent(document))
    }
    pub fn index_for_search(
        document: ClassifiedDocument,
        authority: &ServiceAuthority,
    ) -> DomainResult<SearchContent> {
        authority.require(ServicePurpose::Search)?;
        document.facts.check_egress(document.lifecycle)?;
        Ok(SearchContent(document))
    }
    pub fn provider(
        document: ClassifiedDocument,
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<ProviderContent> {
        let taint = document
            .facts
            .check_egress_taint(document.lifecycle, auth)?;
        document.facts.allow_provider(policy)?;
        taint.commit(auth);
        Ok(ProviderContent {
            document,
            provider: policy.provider.clone(),
        })
    }
    pub fn validate_system_ability(
        auth: &EngineAuthContext,
        policy: &ProviderPolicy,
    ) -> DomainResult<()> {
        if !auth.can_view_any_system_ability() {
            return Err(DomainError::ResourceNotFound);
        }
        Self::check_system_policy(policy)
    }

    fn metadata_policy(space: &Space, policy: &ProviderPolicy) -> DomainResult<()> {
        if space.kind == SpaceKind::Instance {
            Self::check_system_policy(policy)
        } else {
            Self::authorize_audience(Some(space), &policy.audience)
        }
    }

    pub fn validate_class_scope(
        auth: &EngineAuthContext,
        space: &Space,
        scope: &crate::ports::ClassEgressScope,
        policy: &ProviderPolicy,
    ) -> DomainResult<()> {
        if scope.space_id != space.id {
            return Err(DomainError::validation(ValidationReason::SourceMismatch));
        }
        if scope.class == DocClass::EncryptedNote {
            return Err(DomainError::validation(
                ValidationReason::ClassEgressForbidden,
            ));
        }
        if scope.class == DocClass::Skill
            && matches!(auth.kind(), crate::auth::PrincipalKind::Keeper(_))
        {
            return Err(DomainError::ResourceNotFound);
        }
        auth.can_view_class_in_space(space, scope.class, None, scope.project.as_ref())?;
        Self::provider_policy(space, scope.class, policy)
    }

    pub fn validate_folder_scope(
        auth: &EngineAuthContext,
        space: &Space,
        scope: &crate::ports::FolderEgressScope,
        policy: &ProviderPolicy,
    ) -> DomainResult<()> {
        if scope.space_id != space.id {
            return Err(DomainError::validation(ValidationReason::SourceMismatch));
        }
        auth.can_view_folder(space, scope.project.as_ref())?;
        Self::metadata_policy(space, policy)
    }

    pub fn validate_disclosed_note(
        auth: &EngineAuthContext,
        space: &Space,
        note_ref: &NoteRef,
        resolved: &crate::ports::ResolvedDisclosedNote,
        policy: &ProviderPolicy,
    ) -> DomainResult<()> {
        if note_ref.space_id != space.id {
            return Err(DomainError::validation(ValidationReason::SourceMismatch));
        }
        if resolved.class == DocClass::EncryptedNote {
            return Err(DomainError::validation(
                ValidationReason::ClassEgressForbidden,
            ));
        }
        let facts = ResourceFacts {
            space: space.clone(),
            note: Some(note_ref.note_id.clone()),
            class: resolved.class,
            project: resolved.project.clone(),
            ancestor_folders: Vec::new(),
            space_ability: resolved.space_ability,
            folder_write_locked: false,
        };
        auth.can_view_resource(&facts)?;
        Self::provider_policy(space, resolved.class, policy)
    }

    fn provider_policy(
        space: &Space,
        class: DocClass,
        policy: &ProviderPolicy,
    ) -> DomainResult<()> {
        if !policy.allowed_classes.contains(&class)
            || (space.kind == SpaceKind::Instance && class != DocClass::Skill)
        {
            return Err(DomainError::validation(
                ValidationReason::ClassEgressForbidden,
            ));
        }
        if class == DocClass::Profile && matches!(policy.audience, ProviderAudience::Shared { .. })
        {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        if space.kind == SpaceKind::Instance {
            Self::authorize_audience(None, &policy.audience)
        } else {
            Self::authorize_audience(Some(space), &policy.audience)
        }
    }
    fn authorize_audience(space: Option<&Space>, audience: &ProviderAudience) -> DomainResult<()> {
        let permitted = match audience {
            ProviderAudience::Personal { consented } => {
                *consented && space.is_none_or(|value| value.kind == SpaceKind::Personal)
            }
            ProviderAudience::Shared {
                space: attached_space,
                attached,
                space_consented,
                sender_consented,
            } => {
                *attached
                    && *space_consented
                    && *sender_consented
                    && space.is_none_or(|value| attached_space == &value.id)
            }
        };
        if !permitted {
            return Err(DomainError::validation(
                ValidationReason::ProviderConsentRequired,
            ));
        }
        Ok(())
    }
}

/// External vault identity is a routing hint reserved to the vault adapter.
pub const VAULT_IDENTITY_FIELD: &str = "notarium-id";

/// Structured field edits never authorize changes to identity, class or routing.
pub fn authorize_field_key(key: &str) -> DomainResult<()> {
    if matches!(
        key,
        "id" | "class"
            | "space_id"
            | "folder_id"
            | "revision_id"
            | "ability_id"
            | "__proto__"
            | VAULT_IDENTITY_FIELD
    ) {
        Err(DomainError::validation(ValidationReason::ProtectedField))
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn content_part_releases_full_document_arc_immediately() {
    let space = Space {
        id: SpaceId::from_bytes([1; 16]),
        kind: SpaceKind::Personal,
        lifecycle: crate::auth::SpaceLifecycle::Active,
    };
    let reference = NoteRef {
        space_id: space.id.clone(),
        note_id: crate::ids::NoteId::from_bytes([2; 16]),
    };
    let text = format!("# Title\n\n{}\n", "a".repeat(65_536));
    let digest = ContentDigest::from_bytes([7; 32]);
    let doc = Arc::new(
        ClassifiedDocument::from_canonical(
            reference.clone(),
            RevisionId::from_bytes([3; 16]),
            ResourceFacts {
                space,
                class: DocClass::UserDoc,
                project: None,
                ancestor_folders: vec![FolderId::from_bytes([4; 16])],
                space_ability: false,
                folder_write_locked: false,
                note: None,
            },
            Lifecycle::Active,
            text,
            digest,
        )
        .unwrap(),
    );
    let span = ByteSpan::new(0, 7).unwrap();
    let chunk = ChunkDescriptor {
        key: ContentDigest::from_bytes([5; 32]),
        source: digest,
        model: ModelProfileId::from_bytes([6; 16]),
        tokens: 2,
        context: Vec::new(),
        spans: vec![span],
        text: "# Title".to_owned(),
    };
    let part = ContentPart::from_chunk(Arc::clone(&doc), chunk).unwrap();
    assert_eq!(
        Arc::strong_count(&doc),
        1,
        "ContentPart must drop the full ClassifiedDocument Arc immediately after verification"
    );
    assert_eq!(part.provenance().reference(), &reference);
}

#[cfg(test)]
#[test]
fn content_part_from_chunk_shared_rejects_metadata_facts_or_lifecycle_mismatch() {
    let space = Space {
        id: SpaceId::from_bytes([1; 16]),
        kind: SpaceKind::Personal,
        lifecycle: crate::auth::SpaceLifecycle::Active,
    };
    let reference = NoteRef {
        space_id: space.id.clone(),
        note_id: crate::ids::NoteId::from_bytes([2; 16]),
    };
    let revision = RevisionId::from_bytes([3; 16]);
    let digest = ContentDigest::from_bytes([7; 32]);
    let recorded = ResourceFacts {
        space: space.clone(),
        class: DocClass::UserDoc,
        project: None,
        ancestor_folders: vec![FolderId::from_bytes([4; 16])],
        space_ability: false,
        folder_write_locked: false,
        note: None,
    };
    let doc = ClassifiedDocument::from_canonical(
        reference.clone(),
        revision.clone(),
        recorded.clone(),
        Lifecycle::Active,
        "# Title\n".to_owned(),
        digest,
    )
    .unwrap();
    let chunk = ChunkDescriptor {
        key: ContentDigest::from_bytes([5; 32]),
        source: digest,
        model: ModelProfileId::from_bytes([6; 16]),
        tokens: 2,
        context: Vec::new(),
        spans: vec![ByteSpan::new(0, 7).unwrap()],
        text: "# Title".to_owned(),
    };

    // Lifecycle mismatch must be rejected.
    let trashed_meta = Arc::new(
        ClassifiedDocument::from_canonical(
            reference.clone(),
            revision.clone(),
            recorded.clone(),
            Lifecycle::Trashed,
            "# Title\n".to_owned(),
            digest,
        )
        .unwrap()
        .metadata(),
    );
    assert!(matches!(
        ContentPart::from_chunk_shared(&doc, trashed_meta, chunk.clone()),
        Err(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::SourceMismatch
    ));

    // Recorded ResourceFacts mismatch must be rejected.
    let mut locked_facts = recorded.clone();
    locked_facts.folder_write_locked = true;
    let locked_meta = Arc::new(
        ClassifiedDocument::from_canonical(
            reference.clone(),
            revision.clone(),
            locked_facts,
            Lifecycle::Active,
            "# Title\n".to_owned(),
            digest,
        )
        .unwrap()
        .metadata(),
    );
    assert!(matches!(
        ContentPart::from_chunk_shared(&doc, locked_meta, chunk.clone()),
        Err(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::SourceMismatch
    ));

    // Bound current-placement mismatch must be rejected.
    let mut moved_facts = recorded;
    moved_facts.class = DocClass::Skill;
    let mut bound_doc = doc.clone();
    bound_doc
        .bind_current(moved_facts, Lifecycle::Active)
        .unwrap();
    let unbound_meta = Arc::new(doc.metadata());
    assert!(matches!(
        ContentPart::from_chunk_shared(&bound_doc, unbound_meta, chunk),
        Err(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::SourceMismatch
    ));
}

#[cfg(test)]
#[test]
fn covers_revision_checks_placement_lifecycles() {
    let space_id = SpaceId::from_bytes([0x62; 16]);
    let note_id = crate::ids::NoteId::from_bytes([0x63; 16]);
    let reference = NoteRef {
        space_id: space_id.clone(),
        note_id: note_id.clone(),
    };
    let revision = RevisionId::from_bytes([0x64; 16]);
    let digest = ContentDigest::from_bytes([0x65; 32]);
    let facts = ResourceFacts {
        space: Space {
            id: space_id,
            kind: SpaceKind::Personal,
            lifecycle: crate::auth::SpaceLifecycle::Active,
        },
        class: DocClass::UserDoc,
        project: None,
        ancestor_folders: Vec::new(),
        space_ability: false,
        folder_write_locked: false,
        note: Some(note_id),
    };
    let cached = ClassifiedMetadata::from_canonical(
        reference.clone(),
        revision.clone(),
        facts.clone(),
        Lifecycle::Active,
        digest,
    )
    .unwrap();
    let mut fresh_trashed_origin = cached.clone();
    fresh_trashed_origin
        .bind_original(facts.clone(), Lifecycle::Trashed)
        .unwrap();
    assert!(
        !cached.covers_revision(&fresh_trashed_origin),
        "Active metadata must not cover fresh metadata with Trashed original placement"
    );

    let mut fresh_trashed_current = cached.clone();
    fresh_trashed_current
        .bind_current(facts.clone(), Lifecycle::Trashed)
        .unwrap();
    assert!(
        !cached.covers_revision(&fresh_trashed_current),
        "Active metadata must not cover fresh metadata with Trashed current lifecycle"
    );

    // bind_original normalizes `facts.note: None` identically to bind_current.
    let mut facts_without_note = facts;
    facts_without_note.note = None;
    let mut normalized = cached.clone();
    normalized
        .bind_original(facts_without_note, Lifecycle::Trashed)
        .unwrap();
    assert!(fresh_trashed_origin.covers_revision(&normalized));
}

#[cfg(test)]
#[test]
fn current_in_folder_hides_ancestors_above_pinned_project_root() {
    use crate::auth::{EngineAuthContext, SpaceGrant, SpaceLifecycle, SpaceRole, VerifiedHuman};
    use crate::ids::{GrantId, NoteId, PrincipalId};

    let space_id = SpaceId::from_bytes([0x41; 16]);
    let root_id = FolderId::from_bytes([0x42; 16]);
    let parent_id = FolderId::from_bytes([0x43; 16]);
    let project_id = FolderId::from_bytes([0x44; 16]);
    let child_id = FolderId::from_bytes([0x45; 16]);
    let note_id = NoteId::from_bytes([0x46; 16]);
    let revision = RevisionId::from_bytes([0x47; 16]);

    let space = Space {
        id: space_id.clone(),
        kind: SpaceKind::Shared,
        lifecycle: SpaceLifecycle::Active,
    };
    let facts = ResourceFacts {
        space,
        class: DocClass::UserDoc,
        project: Some(project_id.clone()),
        ancestor_folders: vec![
            child_id.clone(),
            project_id.clone(),
            parent_id.clone(),
            root_id.clone(),
        ],
        space_ability: false,
        folder_write_locked: false,
        note: Some(note_id.clone()),
    };
    let meta = ClassifiedMetadata::from_canonical(
        NoteRef {
            space_id: space_id.clone(),
            note_id,
        },
        revision,
        facts,
        Lifecycle::Active,
        ContentDigest::from_bytes([0x49; 32]),
    )
    .unwrap();

    let mut grants = std::collections::BTreeMap::new();
    grants.insert(
        space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: std::collections::BTreeSet::from([DocClass::UserDoc]),
            write_classes: std::collections::BTreeSet::from([DocClass::UserDoc]),
            project_root: Some(project_id.clone()),
        },
    );
    let pinned_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        PrincipalId::from_bytes([0x4a; 16]),
        GrantId::from_bytes([0x4b; 16]),
        grants,
        false,
    ));

    let fref = |folder_id: FolderId| FolderRef {
        space_id: space_id.clone(),
        folder_id,
    };
    assert_eq!(
        meta.current_visible_parent(&pinned_auth),
        Some(child_id.clone())
    );
    assert!(meta.current_in_folder(&fref(child_id), &pinned_auth));
    assert!(meta.current_in_folder(&fref(project_id.clone()), &pinned_auth));
    assert!(
        !meta.current_in_folder(&fref(parent_id), &pinned_auth),
        "ancestor above pinned project_root must not be disclosed"
    );
    assert!(
        !meta.current_in_folder(&fref(root_id), &pinned_auth),
        "space root above pinned project_root must not be disclosed"
    );

    // Moving directly into the pinned project leaves just one visible ancestor.
    let mut current = meta.facts.current().clone();
    current.ancestor_folders.remove(0);
    let mut moved = meta;
    moved.bind_current(current, Lifecycle::Active).unwrap();
    assert_eq!(moved.current_visible_parent(&pinned_auth), Some(project_id));
}

#[cfg(test)]
#[test]
fn current_visible_parent_and_in_folder_require_current_authorization() {
    use crate::auth::{EngineAuthContext, SpaceGrant, SpaceLifecycle, SpaceRole, VerifiedHuman};
    use crate::ids::{GrantId, NoteId, PrincipalId};

    let space_id = SpaceId::from_bytes([0x51; 16]);
    let root_id = FolderId::from_bytes([0x52; 16]);
    let team_id = FolderId::from_bytes([0x53; 16]);
    let docs_id = FolderId::from_bytes([0x54; 16]);
    let sub_id = FolderId::from_bytes([0x55; 16]);
    let abilities_id = FolderId::from_bytes([0x56; 16]);
    let note_id = NoteId::from_bytes([0x57; 16]);
    let revision = RevisionId::from_bytes([0x58; 16]);

    let fref = |folder_id: FolderId| FolderRef {
        space_id: space_id.clone(),
        folder_id,
    };
    let make_auth = |read_classes: &[DocClass], project_root: Option<FolderId>| {
        let mut grants = std::collections::BTreeMap::new();
        grants.insert(
            space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Editor,
                read_classes: read_classes.iter().copied().collect(),
                write_classes: read_classes.iter().copied().collect(),
                project_root,
            },
        );
        EngineAuthContext::for_human(VerifiedHuman::attest(
            PrincipalId::from_bytes([0x5a; 16]),
            GrantId::from_bytes([0x5b; 16]),
            grants,
            false,
        ))
    };

    // 1. Nested project `Root/Team/Docs/sub` must stay hidden from a `Team`-pinned caller.
    let nested_meta = ClassifiedMetadata::from_canonical(
        NoteRef {
            space_id: space_id.clone(),
            note_id: note_id.clone(),
        },
        revision.clone(),
        ResourceFacts {
            space: Space {
                id: space_id.clone(),
                kind: SpaceKind::Shared,
                lifecycle: SpaceLifecycle::Active,
            },
            class: DocClass::UserDoc,
            project: Some(docs_id.clone()),
            ancestor_folders: vec![
                sub_id.clone(),
                docs_id.clone(),
                team_id.clone(),
                root_id.clone(),
            ],
            space_ability: false,
            folder_write_locked: false,
            note: Some(note_id.clone()),
        },
        Lifecycle::Active,
        ContentDigest::from_bytes([0x5c; 32]),
    )
    .unwrap();
    let team_pin = make_auth(&[DocClass::UserDoc], Some(team_id.clone()));
    assert_eq!(nested_meta.current_visible_parent(&team_pin), None);
    assert!(!nested_meta.current_in_folder(&fref(sub_id.clone()), &team_pin));
    assert!(!nested_meta.current_in_folder(&fref(docs_id.clone()), &team_pin));
    assert!(!nested_meta.current_in_folder(&fref(team_id.clone()), &team_pin));

    // 2. Revoked read class and inactive Space hide both parent and folder membership.
    let revoked_class = make_auth(&[DocClass::AgentMemory], Some(docs_id.clone()));
    assert_eq!(nested_meta.current_visible_parent(&revoked_class), None);
    assert!(!nested_meta.current_in_folder(&fref(sub_id.clone()), &revoked_class));
    assert!(!nested_meta.current_in_folder(&fref(docs_id.clone()), &revoked_class));

    let mut archived_current = nested_meta.facts.current().clone();
    archived_current.space.lifecycle = SpaceLifecycle::Archived;
    let mut archived_meta = nested_meta.clone();
    archived_meta
        .bind_current(archived_current, Lifecycle::Active)
        .unwrap();
    let docs_pin = make_auth(&[DocClass::UserDoc], Some(docs_id.clone()));
    assert_eq!(archived_meta.current_visible_parent(&docs_pin), None);
    assert!(!archived_meta.current_in_folder(&fref(sub_id), &docs_pin));

    // 3. Space-level skill under `Root/.abilities` stays hidden from a `Root`-pinned caller.
    let space_skill = ClassifiedMetadata::from_canonical(
        NoteRef {
            space_id: space_id.clone(),
            note_id: note_id.clone(),
        },
        revision,
        ResourceFacts {
            space: Space {
                id: space_id.clone(),
                kind: SpaceKind::Shared,
                lifecycle: SpaceLifecycle::Active,
            },
            class: DocClass::Skill,
            project: None,
            ancestor_folders: vec![abilities_id.clone(), root_id.clone()],
            space_ability: true,
            folder_write_locked: false,
            note: Some(note_id),
        },
        Lifecycle::Active,
        ContentDigest::from_bytes([0x5d; 32]),
    )
    .unwrap();
    let root_pin = make_auth(&[DocClass::Skill], Some(root_id.clone()));
    assert_eq!(space_skill.current_visible_parent(&root_pin), None);
    assert!(!space_skill.current_in_folder(&fref(abilities_id.clone()), &root_pin));
    assert!(!space_skill.current_in_folder(&fref(root_id.clone()), &root_pin));

    // 4. Project-pinned Keeper with a pinned Space-level skill passes `can_view`,
    //    but `can_view_folder` still hides the Space-root `.abilities` folder chain.
    let space_wide = make_auth(&[DocClass::Skill], None);
    let keeper_pin = space_wide
        .for_keeper(
            crate::ids::AgentRunId::from_bytes([0x5e; 16]),
            space_id.clone(),
            Some(root_id.clone()),
            std::collections::BTreeSet::from([NoteRef {
                space_id: space_id.clone(),
                note_id: space_skill.reference().note_id.clone(),
            }]),
        )
        .unwrap();
    assert!(space_skill.can_view(&keeper_pin).is_ok());
    assert_eq!(space_skill.current_visible_parent(&keeper_pin), None);
    assert!(!space_skill.current_in_folder(&fref(abilities_id), &keeper_pin));
    assert!(!space_skill.current_in_folder(&fref(root_id.clone()), &keeper_pin));

    // 5. Purged current lifecycle or inaccessible recorded placement hides the current folder chain.
    let mut purged_meta = nested_meta.clone();
    purged_meta
        .bind_current(nested_meta.facts.current().clone(), Lifecycle::Purged)
        .unwrap();
    assert_eq!(purged_meta.current_visible_parent(&docs_pin), None);
    assert!(!purged_meta.current_in_folder(&fref(docs_id.clone()), &docs_pin));

    let mut moved_meta = ClassifiedMetadata::from_canonical(
        nested_meta.reference().clone(),
        nested_meta.revision().clone(),
        ResourceFacts {
            space: Space {
                id: space_id.clone(),
                kind: SpaceKind::Shared,
                lifecycle: SpaceLifecycle::Active,
            },
            class: DocClass::UserDoc,
            project: Some(team_id.clone()),
            ancestor_folders: vec![team_id, root_id],
            space_ability: false,
            folder_write_locked: false,
            note: Some(nested_meta.reference().note_id.clone()),
        },
        Lifecycle::Active,
        ContentDigest::from_bytes([0x5f; 32]),
    )
    .unwrap();
    moved_meta
        .bind_current(nested_meta.facts.current().clone(), Lifecycle::Active)
        .unwrap();
    assert!(moved_meta.can_view(&docs_pin).is_err());
    assert_eq!(moved_meta.current_visible_parent(&docs_pin), None);
    assert!(!moved_meta.current_in_folder(&fref(docs_id), &docs_pin));
}
