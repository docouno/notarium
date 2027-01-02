use notarium_control::{
    service::{AuthenticationMode, ControlClock, ControlConfig, ControlService},
    store::{ControlStore, PostgresConfig},
};
use notarium_core::{
    DomainError,
    auth::*,
    epoch::*,
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::*,
    model::*,
    ports::{control::*, *},
    receipt::AccountCommandIdentity,
};
use sqlx::Connection;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

const PG_TEST_MAX_CONCURRENT: usize = 6;

/// Bounds concurrent PostgreSQL fixture databases inside one test binary so
/// parallel connection pools stay well below `max_connections` in
/// `scripts/control-db-fixture.sh`.
static PG_TEST_SEMAPHORE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(PG_TEST_MAX_CONCURRENT);

/// Bounds concurrent password-KDF tests inside one test binary so parallel
/// Argon2id (1 credit) and scrypt (2 credits) calls never exceed production
/// `password::ADMISSION = 4` (`2 * 2 = 4`).
///
/// Encapsulated inside `Fixture::open` so lock ordering is always strictly
/// `KDF_TEST_SEMAPHORE -> PG_TEST_SEMAPHORE` (and inverse drop order on unwind).
static KDF_TEST_SEMAPHORE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

static FIXTURE_SEQ: AtomicU64 = AtomicU64::new(1);

fn process_nonce() -> u64 {
    static PROCESS_NONCE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *PROCESS_NONCE.get_or_init(|| {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).expect("fixture nonce entropy");
        u64::from_le_bytes(bytes)
    })
}

fn validate_fixture_label(label: &str) {
    assert!(
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "invalid fixture label: {label:?}"
    );
}

pub fn format_postgres_database_name(label: &str, nonce: u64, seq: u64) -> String {
    const PREFIX: &str = "auth_";
    const PG_MAX_IDENT_BYTES: usize = 63;
    validate_fixture_label(label);
    let suffix = format!("_{nonce:016x}_{seq}");
    let max_label_len = PG_MAX_IDENT_BYTES
        .checked_sub(PREFIX.len() + suffix.len())
        .expect("postgres fixture suffix exceeds 63-byte identifier limit");
    assert!(
        max_label_len > 0,
        "postgres fixture label prefix must remain non-empty"
    );
    let prefix_len = label.len().min(max_label_len);
    // Labels are validated ASCII-only above, so byte slicing is valid UTF-8.
    let database = format!("{PREFIX}{}{suffix}", &label[..prefix_len]);
    assert!(database.len() <= PG_MAX_IDENT_BYTES);
    assert!(
        database
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    );
    database
}

pub fn next_postgres_database_name(label: &str) -> String {
    format_postgres_database_name(
        label,
        process_nonce(),
        FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed),
    )
}

pub fn project_info(folder: FolderRef, name: &str, slug: impl Into<String>) -> ProjectInfo {
    let project_slug = slug.into();
    ProjectInfo {
        folder,
        name: name.into(),
        path: project_slug.clone(),
        project_slug,
        is_root: false,
        archived: false,
        parent_folder_id: Some(FolderId::from_bytes([0; 16])),
        revision: RevisionId::from_bytes([1; 16]),
    }
}

pub fn budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes([1; 16]),
        cancellation: Cancellation::default(),
        remaining: Duration::from_secs(30),
    }
}
pub fn evidence(kind: AuthEvidenceKind, token: &str) -> PreAuthContext {
    let mut evidence = AuthEvidence::new(kind, token.into());
    if kind == AuthEvidenceKind::Session {
        evidence = evidence.with_human_management();
    }
    PreAuthContext {
        budget: budget(),
        evidence,
    }
}
#[allow(dead_code)]
pub fn unconfirmed_evidence(kind: AuthEvidenceKind, token: &str) -> PreAuthContext {
    PreAuthContext {
        budget: budget(),
        evidence: AuthEvidence::new(kind, token.into()),
    }
}
pub fn empty() -> EmptyRootAuthorization {
    EmptyRootAuthorization::from_classification(
        InstallationId::from_bytes([1; 16]),
        EpochClassification {
            state: StorageEpochState::EmptyRoot,
            reason: EpochReason::ConfirmedEmpty,
        },
    )
    .unwrap()
}
pub fn command(
    actor: &PrincipalId,
    owner: &PrincipalId,
    key: u8,
    expected: ControlRevision,
) -> AccountCommandIdentity {
    AccountCommandIdentity {
        actor: actor.clone(),
        owner: owner.clone(),
        key: CommandKey::from_bytes([key; 16]),
        hash: ContentDigest::from_bytes([key; 32]),
        expected,
    }
}
pub struct Clock(pub AtomicI64, pub AtomicUsize);
impl Default for Clock {
    fn default() -> Self {
        Self(AtomicI64::new(1_700_000_000_000), AtomicUsize::new(0))
    }
}
impl ControlClock for Clock {
    fn now_ms(&self) -> Result<i64, PortError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(self.0.load(Ordering::SeqCst))
    }
}
pub struct CallbackGate {
    pub enabled: AtomicBool,
    pub entered: tokio::sync::Semaphore,
    pub release: tokio::sync::Semaphore,
}
impl Default for CallbackGate {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        }
    }
}
#[derive(Default)]
pub struct Catalog {
    pub fail_after_create: AtomicBool,
    pub fail_after_lifecycle: AtomicBool,
    pub create_gate: CallbackGate,
    pub abilities_gate: CallbackGate,
    pub ability_tip_gate: CallbackGate,
    pub pin_schedule_gate: CallbackGate,
    pub abilities_calls: AtomicUsize,
    pub project_calls: AtomicUsize,
    pub space_read_fault: AtomicU8,
    pub advance_on_full_batch: AtomicBool,
    pub fail_next_visible_notes_batch: Mutex<Option<(usize, PortError)>>,
    pub space_reads: AtomicUsize,
    lifecycle_receipts:
        Mutex<BTreeMap<CommandKey, (ContentDigest, HistoryScope, SpaceLifecycle, CatalogSpace)>>,
    pub entries: Mutex<BTreeMap<SpaceId, (PrincipalId, String, CatalogSpace)>>,
    pub project_entries: Mutex<BTreeMap<(SpaceId, FolderId), ProjectInfo>>,
    pub ability_entries: Mutex<Vec<AbilitySummary>>,
    pub note_entries: Mutex<BTreeMap<(SpaceId, NoteId), CatalogNote>>,
    pub folder_entries: Mutex<BTreeMap<(SpaceId, FolderId), CatalogFolder>>,
    pub pin_deadline: Mutex<Option<std::time::Instant>>,
    pub memory_parent_override: Mutex<Option<FolderId>>,
}
struct TestSchedulePin {
    history: HistoryScope,
    summaries: Vec<AbilitySummary>,
    deadline: Option<std::time::Instant>,
}
impl ScheduleAbilityLease for TestSchedulePin {
    fn history(&self) -> &HistoryScope {
        &self.history
    }
    fn abilities(&self) -> &[AbilitySummary] {
        &self.summaries
    }
    fn pin_deadline(&self) -> Option<std::time::Instant> {
        self.deadline
    }
    fn close(&mut self) -> PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

impl ControlCatalogPort for Catalog {
    fn disclosure(
        &self,
        _: AccountContext,
        _: CatalogDisclosure,
    ) -> PortFuture<'_, notarium_core::classes::CanonicalMetadataContent> {
        Box::pin(async { Err(DomainError::ResourceNotFound.into()) })
    }
    fn space(&self, _: CallBudget, id: SpaceId) -> PortFuture<'_, CatalogSpace> {
        Box::pin(async move {
            self.space_reads.fetch_add(1, Ordering::SeqCst);
            let mut result = self
                .entries
                .lock()
                .unwrap()
                .get(&id)
                .map(|v| v.2.clone())
                .ok_or(DomainError::ResourceNotFound)?;
            match self.space_read_fault.load(Ordering::SeqCst) {
                1 => {
                    return Err(PortError::Unavailable(
                        OperationalFailure::new(
                            ContentDigest::from_bytes([1; 32]),
                            CommitEffect::NotCommitted,
                            RetryAdvice::Never,
                            false,
                        )
                        .unwrap(),
                    ));
                }
                2 => return Err(DomainError::ResourceNotFound.into()),
                3 => result.history.space_id = SpaceId::from_bytes([255; 16]),
                _ => {}
            }
            Ok(result)
        })
    }
    fn agent_run_has_head(&self, _: CallBudget, _: SpaceId, _: AgentRunId) -> PortFuture<'_, bool> {
        Box::pin(async { Ok(false) })
    }
    fn ensure_space(
        &self,
        _: CallBudget,
        request: EnsureCatalogSpace,
    ) -> PortFuture<'_, CatalogSpace> {
        Box::pin(async move {
            let space = CatalogSpace {
                slug: request.space.id.to_string(),
                space: Space {
                    id: request.space.id.clone(),
                    kind: request.space.kind,
                    lifecycle: SpaceLifecycle::Active,
                },
                history: HistoryScope {
                    space_id: request.space.id.clone(),
                    incarnation: HistoryIncarnation::from_bytes([1; 16]),
                },
                last_seq: SpaceSeq::ZERO,
            };
            let result = {
                let mut entries = self.entries.lock().unwrap();
                let existing = entries.entry(request.space.id).or_insert_with(|| {
                    (
                        request.owner.clone(),
                        request.space.name.clone(),
                        space.clone(),
                    )
                });
                assert_eq!(existing.0, request.owner);
                assert_eq!(existing.1, request.space.name);
                assert_eq!(existing.2.space.kind, request.space.kind);
                existing.2.clone()
            };
            if self.create_gate.enabled.swap(false, Ordering::SeqCst) {
                self.create_gate.entered.add_permits(1);
                self.create_gate.release.acquire().await.unwrap().forget();
            }
            if self.fail_after_create.load(Ordering::SeqCst) {
                return Err(DomainError::ResourceNotFound.into());
            }
            Ok(result)
        })
    }
    fn projects(
        &self,
        ctx: SpaceContext,
        visibility: ProjectVisibility,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ProjectInfo>> {
        Box::pin(async move {
            let after = page.continuation().map(FolderId::parse).transpose()?;
            let entries = self.project_entries.lock().unwrap();
            let mut values: Vec<_> = entries
                .values()
                .filter(|value| {
                    value.folder.space_id == ctx.scope().space_id
                        && visibility.includes(value.archived)
                        && ctx
                            .auth()
                            .can_access_project(&value.folder.space_id, &value.folder.folder_id)
                        && after
                            .as_ref()
                            .is_none_or(|after| value.folder.folder_id > *after)
                })
                .take(usize::from(page.limit()) + 1)
                .cloned()
                .collect();
            let continuation = if values.len() > usize::from(page.limit()) {
                values.pop();
                Some(values.last().unwrap().folder.folder_id.to_string())
            } else {
                None
            };
            Ok(ControlPage {
                items: values,
                continuation,
            })
        })
    }
    fn project(&self, ctx: SpaceContext, project: FolderRef) -> PortFuture<'_, ProjectInfo> {
        Box::pin(async move {
            self.project_calls.fetch_add(1, Ordering::SeqCst);
            if project.space_id != ctx.scope().space_id {
                return Err(DomainError::ResourceNotFound.into());
            }
            let space = self
                .entries
                .lock()
                .unwrap()
                .get(&project.space_id)
                .map(|entry| entry.2.clone())
                .ok_or(DomainError::ResourceNotFound)?;
            ctx.check_current(&space.history)?;
            ctx.auth().can_view_resource(&ResourceFacts {
                space: space.space,
                class: notarium_core::classes::DocClass::UserDoc,
                project: Some(project.folder_id.clone()),
                ancestor_folders: vec![project.folder_id.clone()],
                space_ability: false,
                folder_write_locked: false,
                note: None,
            })?;
            self.project_entries
                .lock()
                .unwrap()
                .get(&(project.space_id.clone(), project.folder_id.clone()))
                .cloned()
                .ok_or(DomainError::ResourceNotFound.into())
        })
    }
    fn root_project(&self, ctx: SpaceContext) -> PortFuture<'_, ProjectInfo> {
        Box::pin(async move {
            let project = self
                .project_entries
                .lock()
                .unwrap()
                .values()
                .find(|entry| entry.folder.space_id == ctx.scope().space_id && entry.is_root)
                .map(|entry| entry.folder.clone())
                .ok_or(DomainError::ResourceNotFound)?;
            self.project(ctx, project).await
        })
    }
    fn project_by_slug(&self, ctx: SpaceContext, slug: String) -> PortFuture<'_, ProjectInfo> {
        Box::pin(async move {
            let project = self
                .project_entries
                .lock()
                .unwrap()
                .values()
                .find(|entry| {
                    entry.folder.space_id == ctx.scope().space_id
                        && entry.project_slug.eq_ignore_ascii_case(&slug)
                })
                .map(|entry| entry.folder.clone())
                .ok_or(DomainError::ResourceNotFound)?;
            self.project(ctx, project).await
        })
    }
    fn list_space_abilities(
        &self,
        ctx: SpaceContext,
        project: Option<FolderId>,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        Box::pin(async move {
            self.abilities_calls.fetch_add(1, Ordering::SeqCst);
            if self.abilities_gate.enabled.load(Ordering::SeqCst) {
                self.abilities_gate.entered.add_permits(1);
                let _ = self.abilities_gate.release.acquire().await.unwrap();
            }
            let space_id = ctx.scope().space_id.clone();
            let entries = self.ability_entries.lock().unwrap();
            let mut latest_indices = std::collections::BTreeMap::new();
            for (idx, value) in entries.iter().enumerate() {
                let key = serde_json::to_string(&value.reference.identity).unwrap();
                latest_indices.insert(key, idx);
            }
            let tip_set: std::collections::BTreeSet<usize> = latest_indices.into_values().collect();
            let out = entries
                .iter()
                .enumerate()
                .filter(|(idx, value)| {
                    if !tip_set.contains(idx) {
                        return false;
                    }
                    match &value.reference.identity {
                        AbilityIdentity::Note { note } if note.space_id == space_id => {
                            match &value.reference.scope {
                                AbilityScope::Instance | AbilityScope::Space(_) => true,
                                AbilityScope::Project(folder) => {
                                    project.as_ref() == Some(&folder.folder_id)
                                }
                                AbilityScope::System => false,
                            }
                        }
                        _ => false,
                    }
                })
                .map(|(_, value)| value.clone())
                .collect();
            Ok(out)
        })
    }
    fn ability_summary(
        &self,
        _: AccountContext,
        identity: AbilityIdentity,
    ) -> PortFuture<'_, AbilitySummary> {
        Box::pin(async move {
            if self.ability_tip_gate.enabled.swap(false, Ordering::SeqCst) {
                self.ability_tip_gate.entered.add_permits(1);
                self.ability_tip_gate
                    .release
                    .acquire()
                    .await
                    .unwrap()
                    .forget();
            }
            self.ability_entries
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|value| value.reference.identity == identity)
                .cloned()
                .ok_or(DomainError::ResourceNotFound.into())
        })
    }
    fn pin_schedule_abilities_checked(
        &self,
        ctx: AccountContext,
        refs: Vec<AbilityRef>,
        muted: std::collections::BTreeSet<AbilityIdentity>,
    ) -> PortFuture<'_, notarium_core::ports::ScheduleAbilityPin> {
        Box::pin(async move {
            if self.pin_schedule_gate.enabled.swap(false, Ordering::SeqCst) {
                self.pin_schedule_gate.entered.add_permits(1);
                self.pin_schedule_gate
                    .release
                    .acquire()
                    .await
                    .unwrap()
                    .forget();
            }
            let (space, grant) = ctx
                .auth()
                .spaces()
                .iter()
                .find(|(id, _)| !ctx.auth().is_instance_space(id))
                .ok_or(DomainError::ResourceNotFound)?;
            let facts = self.space(ctx.budget.clone(), space.clone()).await?;
            let mut mismatched = refs
                .iter()
                .any(|reference| muted.contains(&reference.identity));
            let mut project_unavailable = false;
            if let Some(folder_id) = &grant.project_root {
                match self
                    .project(
                        SpaceContext::new(
                            ctx.auth().clone(),
                            facts.history.clone(),
                            ctx.budget.clone(),
                        )?,
                        FolderRef {
                            space_id: space.clone(),
                            folder_id: folder_id.clone(),
                        },
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                        project_unavailable = true;
                    }
                    Err(err) => return Err(err),
                }
            }
            let entries = self.ability_entries.lock().unwrap();
            let mut summaries = Vec::with_capacity(refs.len());
            if !mismatched && !project_unavailable {
                for reference in refs {
                    let Some(summary) = entries
                        .iter()
                        .rev()
                        .find(|entry| entry.reference.identity == reference.identity)
                        .filter(|entry| entry.reference == reference)
                    else {
                        mismatched = true;
                        break;
                    };
                    summaries.push(summary.clone());
                }
            }
            let deadline = *self.pin_deadline.lock().unwrap();
            let lease = Box::new(TestSchedulePin {
                history: facts.history,
                summaries: if mismatched || project_unavailable {
                    Vec::new()
                } else {
                    summaries
                },
                deadline,
            }) as Box<dyn ScheduleAbilityLease>;
            if project_unavailable {
                Ok(notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(lease))
            } else if mismatched {
                Ok(notarium_core::ports::ScheduleAbilityPin::Mismatched(lease))
            } else {
                Ok(notarium_core::ports::ScheduleAbilityPin::Ready(lease))
            }
        })
    }
    fn note(&self, ctx: AccountContext, note: NoteRef) -> PortFuture<'_, CatalogNote> {
        Box::pin(async move {
            let value = self
                .note_entries
                .lock()
                .unwrap()
                .get(&(note.space_id, note.note_id))
                .cloned()
                .ok_or(DomainError::ResourceNotFound)?;
            ctx.auth().can_view_resource(&value.facts)?;
            Ok(value)
        })
    }
    fn visible_notes_batch(
        &self,
        ctx: AccountContext,
        notes: Vec<NoteRef>,
    ) -> PortFuture<'_, std::collections::BTreeSet<NoteRef>> {
        Box::pin(async move {
            let injected = {
                let mut guard = self.fail_next_visible_notes_batch.lock().unwrap();
                match guard.as_mut() {
                    Some((skip, _)) if *skip > 0 => {
                        *skip -= 1;
                        None
                    }
                    Some(_) => guard.take().map(|(_, error)| error),
                    None => None,
                }
            };
            if let Some(error) = injected {
                return Err(error);
            }
            if notes.len() == MAX_CATALOG_VISIBILITY_BATCH
                && self.advance_on_full_batch.swap(false, Ordering::SeqCst)
            {
                let mut entries = self.entries.lock().unwrap();
                let record = &mut entries.get_mut(&notes[0].space_id).unwrap().2;
                record.last_seq = SpaceSeq::new(record.last_seq.get() + 1).unwrap();
            }
            // Mirror the production catalog's visibility request limit.
            if notes.len() > MAX_CATALOG_VISIBILITY_BATCH {
                return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
            }
            let entries = self.note_entries.lock().unwrap();
            let mut out = std::collections::BTreeSet::new();
            for note in notes {
                if let Some(value) = entries.get(&(note.space_id.clone(), note.note_id.clone()))
                    && value.lifecycle == Lifecycle::Active
                    && ctx.auth().can_view_resource(&value.facts).is_ok()
                {
                    out.insert(note);
                }
            }
            Ok(out)
        })
    }
    fn locate_notes(&self, ctx: AccountContext, note: NoteId) -> PortFuture<'_, Vec<CatalogNote>> {
        Box::pin(async move {
            let entries = self.note_entries.lock().unwrap();
            let mut out = Vec::new();
            for space_id in ctx.auth().spaces().keys() {
                if let Some(value) = entries.get(&(space_id.clone(), note.clone()))
                    && value.lifecycle == Lifecycle::Active
                    && ctx.auth().can_view_resource(&value.facts).is_ok()
                {
                    out.push(value.clone());
                }
            }
            Ok(out)
        })
    }
    fn folder(&self, ctx: AccountContext, folder: FolderRef) -> PortFuture<'_, CatalogFolder> {
        Box::pin(async move {
            let value = self
                .folder_entries
                .lock()
                .unwrap()
                .get(&(folder.space_id, folder.folder_id))
                .cloned()
                .ok_or(DomainError::ResourceNotFound)?;
            ctx.auth()
                .can_view_folder(&value.space, value.project.as_ref())?;
            Ok(value)
        })
    }
    fn visible_folders_batch(
        &self,
        ctx: AccountContext,
        folders: Vec<FolderRef>,
    ) -> PortFuture<'_, std::collections::BTreeSet<FolderRef>> {
        Box::pin(async move {
            let entries = self.folder_entries.lock().unwrap();
            let mut out = std::collections::BTreeSet::new();
            for folder in folders {
                if let Some(value) =
                    entries.get(&(folder.space_id.clone(), folder.folder_id.clone()))
                    && value.lifecycle == Lifecycle::Active
                    && ctx
                        .auth()
                        .can_view_folder(&value.space, value.project.as_ref())
                        .is_ok()
                {
                    out.insert(folder);
                }
            }
            Ok(out)
        })
    }
    fn authorize_folder_subtree_write(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        check: FolderWriteCheck,
    ) -> PortFuture<'_, bool> {
        Box::pin(async move {
            let reference = FolderRef {
                space_id: ctx.scope().space_id.clone(),
                folder_id: folder,
            };
            let value = self
                .folder_entries
                .lock()
                .unwrap()
                .get(&(reference.space_id.clone(), reference.folder_id.clone()))
                .cloned()
                .ok_or(DomainError::ResourceNotFound)?;
            if value.lifecycle == Lifecycle::Purged
                || (matches!(check, FolderWriteCheck::Live(_))
                    && value.lifecycle != Lifecycle::Active)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let grant = ctx
                .auth()
                .spaces()
                .get(&ctx.scope().space_id)
                .ok_or(DomainError::ResourceNotFound)?;
            let class = grant
                .write_classes
                .iter()
                .copied()
                .find(|class| {
                    !matches!(
                        class,
                        notarium_core::classes::DocClass::AgentMemory
                            | notarium_core::classes::DocClass::Skill
                    ) && grant.read_classes.contains(class)
                })
                .ok_or(DomainError::SpaceReadOnly)?;
            let resource = ResourceFacts {
                space: value.space,
                class,
                project: value.project,
                ancestor_folders: value.ancestor_folders,
                space_ability: false,
                folder_write_locked: value.write_locked,
                note: None,
            };
            ctx.auth().authorize_direct_write(&resource, &resource)?;
            Ok(false)
        })
    }
    fn change_lifecycle(
        &self,
        _: CallBudget,
        identity: AccountCommandIdentity,
        scope: HistoryScope,
        lifecycle: SpaceLifecycle,
    ) -> PortFuture<'_, CatalogSpace> {
        Box::pin(async move {
            let mut receipts = self.lifecycle_receipts.lock().unwrap();
            let result = if let Some((hash, old_scope, old_lifecycle, result)) =
                receipts.get(&identity.key)
            {
                assert_eq!(*hash, identity.hash);
                assert_eq!(*old_scope, scope);
                assert_eq!(*old_lifecycle, lifecycle);
                result.clone()
            } else {
                let mut entries = self.entries.lock().unwrap();
                let current = entries
                    .get_mut(&scope.space_id)
                    .ok_or(DomainError::ResourceNotFound)?;
                current.2.history.check(&scope)?;
                current.2.space.lifecycle = lifecycle;
                let result = current.2.clone();
                receipts.insert(
                    identity.key,
                    (identity.hash, scope, lifecycle, result.clone()),
                );
                result
            };
            if self.fail_after_lifecycle.load(Ordering::SeqCst) {
                return Err(DomainError::ResourceNotFound.into());
            }
            Ok(result)
        })
    }
    fn inspect_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> PortFuture<'_, MemoryTargetSnapshot> {
        Box::pin(async move {
            let (entry, parent, ancestors) = match &target {
                MemoryTarget::User { owner } => {
                    let entries = self.entries.lock().unwrap();
                    let entry = entries
                        .values()
                        .find(|(id, _, value)| {
                            id == owner && value.space.kind == SpaceKind::Personal
                        })
                        .ok_or(DomainError::ResourceNotFound)?
                        .2
                        .clone();
                    let root = FolderId::from_bytes([0xee; 16]);
                    (entry, root, vec![])
                }
                MemoryTarget::Project { folder } => {
                    let entry = self
                        .entries
                        .lock()
                        .unwrap()
                        .get(&folder.space_id)
                        .ok_or(DomainError::ResourceNotFound)?
                        .2
                        .clone();
                    (
                        entry,
                        folder.folder_id.clone(),
                        vec![folder.folder_id.clone()],
                    )
                }
            };
            let facts = ResourceFacts {
                space: entry.space.clone(),
                class: notarium_core::classes::DocClass::AgentMemory,
                project: ancestors.first().cloned(),
                ancestor_folders: ancestors,
                space_ability: false,
                folder_write_locked: false,
                note: None,
            };
            ctx.auth().authorize_direct_write(&facts, &facts)?;
            let digest = blake3::hash(format!("{target:?}:{category}").as_bytes());
            let reference = NoteRef {
                space_id: entry.space.id,
                note_id: NoteId::from_bytes(digest.as_bytes()[..16].try_into().unwrap()),
            };
            let effective_parent = self
                .memory_parent_override
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(parent);
            Ok(MemoryTargetSnapshot {
                resolved: ResolvedMemoryTarget {
                    target,
                    note: reference,
                    category,
                },
                scope: entry.history,
                parent: effective_parent,
                revision: None,
            })
        })
    }
}
pub struct Revoker {
    pub registry: notarium_control::CancellationRegistry,
    pub fail: AtomicBool,
    pub gate: AtomicBool,
    pub entered: tokio::sync::Semaphore,
    pub release: tokio::sync::Semaphore,
    pub calls: Mutex<Vec<RequestId>>,
}
impl Default for Revoker {
    fn default() -> Self {
        Self {
            registry: notarium_control::CancellationRegistry::new(),
            fail: AtomicBool::new(false),
            gate: AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
            calls: Mutex::new(vec![]),
        }
    }
}
impl SessionRevocationPort for Revoker {
    fn register(
        &self,
        ctx: MaintenanceContext,
        selectors: Vec<VersionedSelector>,
        cancellation: Cancellation,
    ) -> PortFuture<'_, Box<dyn RevocationLease>> {
        self.registry.register(ctx, selectors, cancellation)
    }
    fn is_active(&self, selector: &RevocationSelector) -> bool {
        self.registry.is_active(selector)
    }
    fn revoke(
        &self,
        ctx: MaintenanceContext,
        selector: RevocationSelector,
        authority_version: AuthorityVersion,
        reason: RevocationReason,
    ) -> PortFuture<'_, ()> {
        Box::pin(async move {
            ctx.authority.require(ServicePurpose::Revocation)?;
            self.calls.lock().unwrap().push(ctx.budget.request.clone());
            self.entered.add_permits(1);
            if self.fail.load(Ordering::SeqCst) {
                return Err(DomainError::AccessDenied.into());
            }
            if self.gate.load(Ordering::SeqCst) {
                self.release.acquire().await.unwrap().forget();
            }
            self.registry
                .revoke(ctx, selector, authority_version, reason)
                .await
        })
    }
    fn subscribe(&self, subscriber: Arc<dyn RevocationSubscriber>) {
        self.registry.subscribe(subscriber);
    }
}
pub enum Observer {
    Sqlite(sqlx::SqliteConnection),
    Postgres(sqlx::PgConnection),
}
impl Observer {
    pub async fn set_password_hash(&mut self, account: &PrincipalId, hash: &str) {
        match self {
            Self::Sqlite(c) => {
                sqlx::query("UPDATE users SET password_hash=$1 WHERE user_id=$2")
                    .bind(hash)
                    .bind(account.as_str())
                    .execute(c)
                    .await
                    .unwrap();
            }
            Self::Postgres(c) => {
                sqlx::query("UPDATE users SET password_hash=$1 WHERE user_id=$2")
                    .bind(hash)
                    .bind(account.as_str())
                    .execute(c)
                    .await
                    .unwrap();
            }
        }
    }
    #[allow(
        dead_code,
        reason = "Used by the integrated Canonical revocation fixture"
    )]
    pub async fn seed_session(
        &mut self,
        account: &PrincipalId,
        id: &AuthSessionId,
        token: &notarium_control::auth::token::MintedToken,
        now: i64,
    ) {
        let sql = "INSERT INTO sessions(session_id,token_hash,user_id,created_at,expires_at,last_used_at,auth_version)
            SELECT $1,$2,user_id,$3,$4,$3,auth_version FROM users WHERE user_id=$5";
        let query = sqlx::query(sql)
            .bind(id.as_str())
            .bind(token.digest.as_slice())
            .bind(now)
            .bind(now + 3_600_000)
            .bind(account.as_str());
        match self {
            Self::Sqlite(conn) => {
                query.execute(conn).await.unwrap();
            }
            Self::Postgres(conn) => {
                sqlx::query(sql)
                    .bind(id.as_str())
                    .bind(token.digest.as_slice())
                    .bind(now)
                    .bind(now + 3_600_000)
                    .bind(account.as_str())
                    .execute(conn)
                    .await
                    .unwrap();
            }
        }
    }

    pub async fn seed_oauth_access(
        &mut self,
        account: &PrincipalId,
        token: &notarium_control::auth::token::MintedToken,
    ) {
        macro_rules! execute {
            ($sql:literal; $($bind:expr),*)=>{
                match &mut *self {
                    Self::Sqlite(c)=>{sqlx::query($sql)$(.bind($bind))*.execute(c).await.unwrap();},
                    Self::Postgres(c)=>{sqlx::query($sql)$(.bind($bind))*.execute(c).await.unwrap();},
                }
            }
        }
        execute!("INSERT INTO oauth_clients(client_id,kind,redirect_uris,client_name,created_at) VALUES('test-client','dcr','[]','test client',0)";);
        let grant = OAuthGrantId::from_bytes([1; 16]).to_string();
        let family = OAuthFamilyId::from_bytes([1; 16]).to_string();
        execute!("INSERT INTO oauth_grants(grant_id,user_id,client_id,resource_uri,scope,created_at) VALUES($1,$2,'test-client','https://resource.example/','read',0)";&grant,account.as_str());
        execute!("INSERT INTO oauth_refresh_families(family_id,grant_id,created_at) VALUES($1,$2,0)";&family,&grant);
        execute!("INSERT INTO oauth_access_tokens(token_id,token_hash,grant_id,family_id,resource_uri,scope,issued_at,expires_at) VALUES($1,$2,$3,$4,'https://resource.example/','write',0,1800000000000)";token.id.as_ref().unwrap(),token.digest.as_slice(),&grant,&family);
    }
    pub async fn execute(&mut self, sql: &'static str) {
        match self {
            Self::Sqlite(c) => {
                sqlx::query(sql).execute(c).await.unwrap();
            }
            Self::Postgres(c) => {
                sqlx::query(sql).execute(c).await.unwrap();
            }
        }
    }
    #[allow(dead_code)]
    pub async fn execute_with_arg(&mut self, sql: &'static str, arg: &str) {
        match self {
            Self::Sqlite(c) => {
                sqlx::query(sql).bind(arg).execute(c).await.unwrap();
            }
            Self::Postgres(c) => {
                sqlx::query(sql).bind(arg).execute(c).await.unwrap();
            }
        }
    }
    pub async fn count(&mut self, sql: &'static str) -> i64 {
        match self {
            Self::Sqlite(c) => sqlx::query_scalar(sql).fetch_one(c).await.unwrap(),
            Self::Postgres(c) => sqlx::query_scalar(sql).fetch_one(c).await.unwrap(),
        }
    }
    pub async fn text(&mut self, sql: &'static str) -> String {
        match self {
            Self::Sqlite(c) => sqlx::query_scalar(sql).fetch_one(c).await.unwrap(),
            Self::Postgres(c) => sqlx::query_scalar(sql).fetch_one(c).await.unwrap(),
        }
    }
    async fn close(self) {
        match self {
            Self::Sqlite(c) => c.close().await.unwrap(),
            Self::Postgres(c) => c.close().await.unwrap(),
        }
    }
}
pub struct Fixture {
    pub store: ControlStore,
    pub observer: Observer,
    pub catalog: Arc<Catalog>,
    pub revoker: Arc<Revoker>,
    pub clock: Arc<Clock>,
    pub root: Option<PathBuf>,
    socket: Option<PathBuf>,
    admin: Option<sqlx::PgConnection>,
    database: Option<String>,
    // Keep semaphore permits last: Rust drops struct fields in declaration
    // order, so `store`, `observer`, and `admin` close before releasing the
    // PostgreSQL slot, and `_pg_permit` releases before `_kdf_permit` (exact
    // inverse of `KDF -> PG` acquisition order) even when unwinding on panic.
    _pg_permit: Option<tokio::sync::SemaphorePermit<'static>>,
    _kdf_permit: Option<tokio::sync::SemaphorePermit<'static>>,
}
impl Fixture {
    #[allow(
        dead_code,
        reason = "only non-KDF integration suites open a fixture without KDF admission"
    )]
    pub async fn new(pg: bool, label: &str) -> Self {
        Self::open(pg, label, false, 1).await
    }

    #[allow(
        dead_code,
        reason = "only password-KDF integration suites acquire KDF admission"
    )]
    pub async fn new_with_kdf(pg: bool, label: &str) -> Self {
        Self::open(pg, label, true, 1).await
    }

    #[allow(
        dead_code,
        reason = "only multi-stack PostgreSQL suites reserve extra PG slots"
    )]
    pub async fn new_with_pg_slots(pg: bool, label: &str, pg_slots: u32) -> Self {
        Self::open(pg, label, false, pg_slots).await
    }

    async fn open(pg: bool, label: &str, kdf: bool, pg_slots: u32) -> Self {
        validate_fixture_label(label);
        assert!(
            pg_slots >= 1
                && usize::try_from(pg_slots).is_ok_and(|slots| slots <= PG_TEST_MAX_CONCURRENT),
            "postgres fixture pg_slots {pg_slots} must be within 1..={PG_TEST_MAX_CONCURRENT}"
        );
        let kdf_permit = if kdf {
            Some(KDF_TEST_SEMAPHORE.acquire().await.unwrap())
        } else {
            None
        };
        let (store, observer, root, socket, admin, database, pg_permit) = if pg {
            let pg_permit = PG_TEST_SEMAPHORE.acquire_many(pg_slots).await.unwrap();
            let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../../.artifacts/control-db-fixture/active.json");
            let descriptor: serde_json::Value =
                serde_json::from_slice(&std::fs::read(file).expect("run with database fixture"))
                    .unwrap();
            let socket = PathBuf::from(descriptor["socket"].as_str().unwrap());
            let options = sqlx::postgres::PgConnectOptions::new()
                .socket(&socket)
                .username("postgres")
                .database("postgres");
            let mut admin = sqlx::PgConnection::connect_with(&options).await.unwrap();
            let database = next_postgres_database_name(label);
            sqlx::QueryBuilder::<sqlx::Postgres>::new("CREATE DATABASE ")
                .push(&database)
                .build()
                .execute(&mut admin)
                .await
                .unwrap();
            let store = ControlStore::postgres(PostgresConfig::unix_socket(
                socket.clone(),
                &database,
                "postgres",
            ))
            .await
            .unwrap();
            let mut observer = sqlx::PgConnection::connect_with(&options.database(&database))
                .await
                .unwrap();
            sqlx::query("SET search_path TO v1_control,pg_catalog")
                .execute(&mut observer)
                .await
                .unwrap();
            (
                store,
                Observer::Postgres(observer),
                None,
                Some(socket),
                Some(admin),
                Some(database),
                Some(pg_permit),
            )
        } else {
            let seq = FIXTURE_SEQ.fetch_add(1, Ordering::Relaxed);
            let parent =
                PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").expect("use pinned runner"))
                    .join("control-tests");
            std::fs::create_dir_all(&parent).unwrap();
            let root = parent.join(format!("auth-{label}-{:016x}-{seq}", process_nonce()));
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(root.join("v1")).unwrap();
            let store = ControlStore::sqlite(&DataRoot::new(&root)).await.unwrap();
            let mut observer = sqlx::SqliteConnection::connect(&format!(
                "sqlite:{}",
                root.join("v1/control.sqlite").display()
            ))
            .await
            .unwrap();
            sqlx::query("PRAGMA foreign_keys=ON")
                .execute(&mut observer)
                .await
                .unwrap();
            (
                store,
                Observer::Sqlite(observer),
                Some(root),
                None,
                None,
                None,
                None,
            )
        };
        let mut result = Self {
            store,
            observer,
            root,
            socket,
            admin,
            database,
            catalog: Arc::default(),
            revoker: Arc::default(),
            clock: Arc::default(),
            _pg_permit: pg_permit,
            _kdf_permit: kdf_permit,
        };
        // The composition fixture owns paired-root publication. Auth never
        // infers readiness from an empty control schema.
        result.observer.execute("INSERT INTO v1_storage_epoch(singleton,epoch_version,state,installation_id) VALUES(1,1,'ready','install_01010101010101010101010101010101')").await;
        result
    }

    #[allow(
        dead_code,
        reason = "only tests opening extra connections to the fixture database call this"
    )]
    pub fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    #[allow(
        dead_code,
        reason = "only tests opening extra connections to the fixture socket call this"
    )]
    pub fn socket(&self) -> Option<&Path> {
        self.socket.as_deref()
    }
    pub async fn service(
        &self,
        mode: AuthenticationMode,
    ) -> Result<Arc<ControlService>, PortError> {
        Ok(Arc::new(
            ControlService::open(
                self.store.clone(),
                self.catalog.clone(),
                self.revoker.clone(),
                self.clock.clone(),
                ControlConfig {
                    authentication: mode,
                    resource_uri: "https://resource.example/".into(),
                    max_auth_spaces: 100,
                    schedule_limits: notarium_core::ports::control::RunLimits::HARD_CEILING,
                },
                budget(),
            )
            .await?,
        ))
    }
    /// Leave the catalog committed and the admission awaiting its receipt.
    #[allow(
        dead_code,
        reason = "only context and provider tests interrupt activation"
    )]
    pub async fn interrupt_personal_activation(
        &mut self,
        service: &ControlService,
        account: &AccountContext,
    ) -> (SpaceContext, SpaceLifecycleChange) {
        let personal = service
            .list_spaces(account.clone(), ControlPageRequest::new(10, None).unwrap())
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|item| item.space.kind == SpaceKind::Personal)
            .unwrap();
        let ctx = SpaceContext::new(account.auth().clone(), personal.history, budget()).unwrap();
        let id = personal.space.id.as_str();
        let sql = "SELECT revision FROM space_admission WHERE space_id=$1";
        let revision: i64 = match &mut self.observer {
            Observer::Sqlite(c) => sqlx::query_scalar(sql).bind(id).fetch_one(c).await.unwrap(),
            Observer::Postgres(c) => sqlx::query_scalar(sql).bind(id).fetch_one(c).await.unwrap(),
        };
        let request = SpaceLifecycleChange {
            command: CommandKey::from_bytes([254; 16]),
            lifecycle: SpaceLifecycle::Active,
            expected: ControlRevision::new(revision as u64).unwrap(),
        };
        self.catalog
            .fail_after_lifecycle
            .store(true, Ordering::SeqCst);
        let result = service
            .change_space_lifecycle(ctx.clone(), request.clone())
            .await;
        self.catalog
            .fail_after_lifecycle
            .store(false, Ordering::SeqCst);
        assert!(result.is_err());
        assert_eq!(
            self.observer
                .count("SELECT COUNT(*) FROM space_admission WHERE state='closing'")
                .await,
            1
        );
        (ctx, request)
    }

    #[allow(
        dead_code,
        reason = "only archive isolation tests reopen under repeatable read"
    )]
    pub async fn set_postgres_default_repeatable_read(&mut self) {
        let admin = self.admin.as_mut().expect("postgres fixture");
        let socket = self.socket.clone().expect("postgres socket");
        let database = self.database.as_deref().expect("postgres database");
        sqlx::QueryBuilder::<sqlx::Postgres>::new("ALTER DATABASE ")
            .push(database)
            .push(" SET default_transaction_isolation = 'repeatable read'")
            .build()
            .execute(admin)
            .await
            .unwrap();
        let next =
            ControlStore::postgres(PostgresConfig::unix_socket(socket, database, "postgres"))
                .await
                .unwrap();
        let old = std::mem::replace(&mut self.store, next);
        old.close().await;
    }

    pub async fn close(mut self) {
        self.store.close().await;
        self.observer.close().await;
        if let Some(root) = self.root {
            std::fs::remove_dir_all(root).unwrap();
        }
        if let (Some(mut admin), Some(database)) = (self.admin.take(), self.database.as_deref()) {
            sqlx::QueryBuilder::<sqlx::Postgres>::new("DROP DATABASE ")
                .push(database)
                .build()
                .execute(&mut admin)
                .await
                .unwrap();
            admin.close().await.unwrap();
        }
    }
}
