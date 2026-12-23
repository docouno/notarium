//! Metadata-only canonical ownership consumed by control. No document bodies or SQL.
use super::{PortFuture, context::*, control::*, types::*};
use crate::classes::{AbilityKind, CanonicalMetadataContent, ClassifiedMetadata};
use crate::{
    DomainError, auth::*, error::PortError, ids::*, model::*, receipt::AccountCommandIdentity,
};
use std::collections::BTreeSet;

#[derive(Clone, Debug)]
pub struct CatalogSpace {
    pub space: Space,
    pub slug: String,
    pub history: HistoryScope,
    pub last_seq: SpaceSeq,
}

#[derive(Clone, Debug)]
pub struct CatalogNote {
    pub reference: NoteRef,
    pub lifecycle: Lifecycle,
    pub facts: ResourceFacts,
    pub fixed_memory: bool,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrashedFolderAncestry {
    pub reference: FolderRef,
    pub project: Option<FolderId>,
    pub ancestors: Vec<FolderId>,
    pub write_locked: bool,
}

#[derive(Clone, Debug)]
pub struct CatalogFolder {
    pub project: Option<FolderId>,
    pub reference: FolderRef,
    pub space: Space,
    pub lifecycle: Lifecycle,
    pub ancestor_folders: Vec<FolderId>,
    pub write_locked: bool,
}

/// When checking write authority, a settled receipt can refer to a folder
/// that has since been trashed. Its current subtree is still protected.
#[derive(Clone, Debug)]
pub enum FolderWriteCheck {
    Live(RevisionId),
    Replay,
}

/// Canonical folder mutation preflight payload evaluated against the same
/// authorization and structural pipeline as the writer.
#[derive(Clone, Debug)]
pub enum FolderChangePreflight {
    Move {
        new_parent: Option<FolderId>,
    },
    Rename {
        name: String,
    },
    RenameProject {
        project_slug: Option<String>,
        display_name: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FolderPreflightOutcome {
    WouldApply,
    Unchanged,
}

#[derive(Clone, Debug)]
pub enum CatalogDisclosure {
    Folder(FolderRef),
    Space(HistoryScope),
    SpaceProjects(HistoryScope),
}

#[derive(Clone, Debug)]
pub struct EnsureCatalogSpace {
    pub identity: AccountCommandIdentity,
    pub owner: PrincipalId,
    pub space: CreateSpace,
}

/// Metadata-only summary of an ability note (`DocClass::Skill`)
/// or built-in system ability, used for discovery, activation, and schedule pinning.
#[derive(Clone, Debug)]
pub struct AbilitySummary {
    pub reference: AbilityRef,
    pub kind: AbilityKind,
    pub name: String,
    pub description: Option<String>,
    pub lifecycle: Lifecycle,
    pub healthy: bool,
    pub skill_links: Vec<AbilitySkillLink>,
    pub metadata: Option<ClassifiedMetadata>,
}

/// Shared pure predicate checking whether an attached skill link on `role`
/// matches a candidate `skill` summary under directional scope rules.
pub fn ability_link_matches_summary(
    role: &AbilitySummary,
    link: &AbilitySkillLink,
    skill: &AbilitySummary,
    instance_space: Option<&SpaceId>,
) -> bool {
    if skill.kind != AbilityKind::Skill || !role.reference.scope.can_attach(&skill.reference.scope)
    {
        return false;
    }
    match link {
        AbilitySkillLink::System(name) => {
            matches!(&skill.reference.identity, AbilityIdentity::System { name: s } if s == name)
        }
        AbilitySkillLink::Note { space_id, note_id } => match &skill.reference.identity {
            AbilityIdentity::Note { note } if &note.note_id == note_id => {
                if let Some(explicit) = space_id {
                    &note.space_id == explicit
                } else {
                    skill.reference.scope == AbilityScope::Instance
                        || role
                            .reference
                            .note_ref()
                            .is_some_and(|n| n.space_id == note.space_id)
                        || instance_space.is_some_and(|inst| *inst == note.space_id)
                }
            }
            _ => false,
        },
        AbilitySkillLink::Slug(slug) => skill.name == *slug,
    }
}

/// Select all highest-precedence healthy active skills matching a `Slug` link
/// attached to `role` under `can_attach` rules, deduplicated by
/// `reference.identity`.
pub fn select_best_slug_matches<'a>(
    role: &AbilitySummary,
    slug: &str,
    candidates: &[&'a AbilitySummary],
) -> Vec<&'a AbilitySummary> {
    let matching: Vec<&'a AbilitySummary> = candidates
        .iter()
        .copied()
        .filter(|skill| {
            skill.kind == AbilityKind::Skill
                && skill.healthy
                && skill.lifecycle == Lifecycle::Active
                && skill.name == slug
                && role.reference.scope.can_attach(&skill.reference.scope)
        })
        .collect();
    let Some(best_prec) = matching
        .iter()
        .map(|skill| skill.reference.scope.precedence())
        .min()
    else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    matching
        .into_iter()
        .filter(|skill| {
            skill.reference.scope.precedence() == best_prec
                && seen.insert(skill.reference.identity.clone())
        })
        .collect()
}

/// Verify that an approved/resolved set of `skills` matches `role.skill_links`
/// exactly: every link resolves, `Slug` links resolve to a unique highest-
/// precedence winner (rejecting shadowed lower-precedence duplicates), and no
/// unreferenced extra skill is included.
pub fn attached_skills_match_links(
    role: &AbilitySummary,
    skills: &[&AbilitySummary],
    instance_space: Option<&SpaceId>,
) -> bool {
    if role.skill_links.is_empty() {
        return skills.is_empty();
    }
    let mut matched = vec![false; skills.len()];
    for link in &role.skill_links {
        match link {
            AbilitySkillLink::Slug(_) => {
                let matching: Vec<(usize, &AbilitySummary)> = skills
                    .iter()
                    .copied()
                    .enumerate()
                    .filter(|(_, skill)| {
                        ability_link_matches_summary(role, link, skill, instance_space)
                    })
                    .collect();
                let Some(best_prec) = matching
                    .iter()
                    .map(|(_, skill)| skill.reference.scope.precedence())
                    .min()
                else {
                    return false;
                };
                let winners: Vec<usize> = matching
                    .into_iter()
                    .filter(|(_, skill)| skill.reference.scope.precedence() == best_prec)
                    .map(|(idx, _)| idx)
                    .collect();
                if winners.len() != 1 {
                    return false;
                }
                matched[winners[0]] = true;
            }
            AbilitySkillLink::Note { space_id, .. } => {
                let matching: Vec<(usize, &AbilitySummary)> = skills
                    .iter()
                    .copied()
                    .enumerate()
                    .filter(|(_, skill)| {
                        ability_link_matches_summary(role, link, skill, instance_space)
                    })
                    .collect();
                if matching.is_empty() {
                    return false;
                }
                // Unqualified note links resolve deterministically to the role's
                // own Space before falling back to the Instance Space (matching
                // `resolve_attached_skills` and schedule approval resolution).
                let preferred_space = space_id.as_ref().or_else(|| {
                    role.reference
                        .note_ref()
                        .map(|note| &note.space_id)
                        .filter(|role_space| {
                            matching.iter().any(|(_, skill)| {
                                skill.reference.note_ref().map(|n| &n.space_id) == Some(*role_space)
                            })
                        })
                });
                let winners: Vec<usize> = matching
                    .into_iter()
                    .filter(|(_, skill)| {
                        preferred_space.is_none_or(|want| {
                            skill.reference.note_ref().map(|n| &n.space_id) == Some(want)
                        })
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                if winners.len() != 1 {
                    return false;
                }
                matched[winners[0]] = true;
            }
            AbilitySkillLink::System(_) => {
                let winners: Vec<usize> = skills
                    .iter()
                    .copied()
                    .enumerate()
                    .filter(|(_, skill)| {
                        ability_link_matches_summary(role, link, skill, instance_space)
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                if winners.len() != 1 {
                    return false;
                }
                matched[winners[0]] = true;
            }
        }
    }
    matched.into_iter().all(|v| v)
}

/// The owner holds these current ability note tips stable for the lifetime of the
/// lease. Control uses it through the commit that binds scheduling authority.
pub trait ScheduleAbilityLease: Send {
    fn history(&self) -> &HistoryScope;
    fn abilities(&self) -> &[AbilitySummary];
    /// Wall-clock deadline before which a held backend disclosure lock
    /// (such as a PostgreSQL `FOR SHARE` transaction timeout) is guaranteed to
    /// remain live, or `None` for non-expiring in-memory pins.
    fn pin_deadline(&self) -> Option<std::time::Instant> {
        None
    }
    /// Explicitly roll back and recycle any pinned storage snapshot connection.
    fn close(&mut self) -> PortFuture<'_, ()>;
}

/// Implementations check exact identity/placement and return only admitted metadata
/// from canonical Space, folder and ability catalog state.
/// Outcome of [`ControlCatalogPort::pin_schedule_abilities_checked`].
pub enum ScheduleAbilityPin {
    /// All requested abilities were verified, active, healthy, and unshadowed;
    /// the lease pins the involved Spaces until dropped or closed.
    Ready(Box<dyn ScheduleAbilityLease>),
    /// The target Space (and project root, if scoped) is active, but the
    /// requested role/skill set is currently missing, changed, muted, or
    /// shadowed; the lease still pins the involved Spaces across the Control
    /// write lock so a transient catalog edit cannot race a `RoleChanged` pause.
    Mismatched(Box<dyn ScheduleAbilityLease>),
    /// The target Space is active, but the schedule's scoped `project_root` is
    /// currently missing, trashed, or demoted; the lease still pins the target
    /// Space across the Control write lock so a concurrent restore/promote
    /// cannot race a `SpaceUnavailable` pause.
    ProjectUnavailable(Box<dyn ScheduleAbilityLease>),
}

/// Maximum number of references per note or folder visibility request.
pub const MAX_CATALOG_VISIBILITY_BATCH: usize = 2048;

/// Cross-owner writes are idempotent on the supplied identity and exact payload.
pub trait ControlCatalogPort: Send + Sync {
    fn disclosure(
        &self,
        ctx: AccountContext,
        source: CatalogDisclosure,
    ) -> PortFuture<'_, CanonicalMetadataContent>;
    /// Load folder disclosure proofs for a batch of folders across admitted
    /// Spaces in a single read transaction, skipping hidden/inaccessible entries.
    fn folder_disclosures(
        &self,
        ctx: AccountContext,
        folders: Vec<FolderRef>,
    ) -> PortFuture<'_, Vec<CanonicalMetadataContent>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(folders.len());
            for folder in folders {
                match self
                    .disclosure(ctx.clone(), CatalogDisclosure::Folder(folder))
                    .await
                {
                    Ok(proof) => out.push(proof),
                    Err(PortError::Domain(
                        DomainError::ResourceNotFound | DomainError::AccessDenied,
                    )) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(out)
        })
    }
    /// Return only active, visible projects from one consistent snapshot
    /// across all admitted Spaces. Preserve input order and duplicates.
    fn existing_projects(
        &self,
        ctx: AccountContext,
        projects: Vec<FolderRef>,
    ) -> PortFuture<'_, Vec<FolderRef>> {
        Box::pin(async move {
            let mut spaces = std::collections::BTreeMap::new();
            let mut out = Vec::with_capacity(projects.len());
            for reference in projects {
                if !ctx.auth().spaces().contains_key(&reference.space_id) {
                    continue;
                }
                let space = if let Some(cached) = spaces.get(&reference.space_id) {
                    let Some(space) = cached else {
                        continue;
                    };
                    space
                } else {
                    match self
                        .space(ctx.budget.clone(), reference.space_id.clone())
                        .await
                    {
                        Ok(space) => {
                            spaces.insert(reference.space_id.clone(), Some(space));
                            spaces
                                .get(&reference.space_id)
                                .and_then(Option::as_ref)
                                .expect("cached space")
                        }
                        Err(PortError::Domain(
                            DomainError::ResourceNotFound | DomainError::AccessDenied,
                        )) => {
                            spaces.insert(reference.space_id.clone(), None);
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                };
                if space.space.lifecycle != SpaceLifecycle::Active {
                    continue;
                }
                let scope_ctx = SpaceContext::new(
                    ctx.auth().clone(),
                    space.history.clone(),
                    ctx.budget.clone(),
                )?;
                match self.project(scope_ctx, reference.clone()).await {
                    Ok(_) => out.push(reference),
                    Err(PortError::Domain(
                        DomainError::ResourceNotFound | DomainError::AccessDenied,
                    )) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(out)
        })
    }
    fn space(&self, budget: CallBudget, space: SpaceId) -> PortFuture<'_, CatalogSpace>;
    /// Whether `run` has recorded any canonical document heads in `space`.
    /// Used to decide whether a non-owner Space Editor may observe a Keeper
    /// run's liveness during rollback fencing without leaking zero-edit private runs.
    fn agent_run_has_head(
        &self,
        budget: CallBudget,
        space: SpaceId,
        run: AgentRunId,
    ) -> PortFuture<'_, bool>;
    fn projects(
        &self,
        ctx: SpaceContext,
        visibility: ProjectVisibility,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<ProjectInfo>>;
    fn project(&self, ctx: SpaceContext, project: FolderRef) -> PortFuture<'_, ProjectInfo>;
    /// Resolve the Space root only if explicitly marked and currently visible.
    fn root_project(&self, ctx: SpaceContext) -> PortFuture<'_, ProjectInfo>;
    /// Look up the active project handle in one admitted Space. A current
    /// exact slug takes precedence over an authorized historical alias.
    fn project_by_slug(&self, ctx: SpaceContext, slug: String) -> PortFuture<'_, ProjectInfo>;
    /// Whether any strict descendant folder (active or trashed, matching
    /// subtree write authorization) below `folder` is marked as a project.
    /// Requires Space-wide read authority in `folder.space_id`.
    fn folder_has_nested_project(
        &self,
        ctx: SpaceContext,
        folder: FolderRef,
    ) -> PortFuture<'_, bool>;
    /// List permitted Space abilities and those of the selected project.
    /// A root project owns `.project-abilities/` alongside the Space's `.abilities/`.
    fn list_space_abilities(
        &self,
        ctx: SpaceContext,
        project: Option<FolderId>,
    ) -> PortFuture<'_, Vec<AbilitySummary>>;
    /// Scan only the selected projects' catalogs in one Space, excluding
    /// the Space-level catalog even when the root project is selected.
    fn list_project_abilities(
        &self,
        ctx: SpaceContext,
        projects: Vec<FolderId>,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        Box::pin(async move {
            if projects.len() > MAX_PROJECT_ABILITIES_PROJECTS {
                return Err(DomainError::validation(
                    crate::error::ValidationReason::BudgetExceeded,
                )
                .into());
            }
            let unique_projects: BTreeSet<FolderId> = projects.into_iter().collect();
            let mut out = Vec::new();
            for project in unique_projects {
                match self
                    .list_space_abilities(ctx.clone(), Some(project.clone()))
                    .await
                {
                    Ok(items) => {
                        for item in items {
                            if matches!(
                                &item.reference.scope,
                                AbilityScope::Project(folder) if folder.folder_id == project
                            ) {
                                if out.len() >= MAX_PROJECT_ABILITIES_BATCH {
                                    return Err(DomainError::validation(
                                        crate::error::ValidationReason::BudgetExceeded,
                                    )
                                    .into());
                                }
                                out.push(item);
                            }
                        }
                    }
                    Err(PortError::Domain(
                        DomainError::ResourceNotFound | DomainError::AccessDenied,
                    )) => {}
                    Err(error) => return Err(error),
                }
            }
            out.sort_by(|a, b| {
                a.reference
                    .scope
                    .precedence()
                    .cmp(&b.reference.scope.precedence())
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| a.reference.identity.cmp(&b.reference.identity))
            });
            Ok(out)
        })
    }
    /// Inspect the live tip of a single note-backed or system ability.
    fn ability_summary(
        &self,
        ctx: AccountContext,
        identity: AbilityIdentity,
    ) -> PortFuture<'_, AbilitySummary>;
    /// Inspect the live tips of a batch of note-backed or system abilities in
    /// input order. Fails with the first missing/unreadable ability error.
    fn ability_summaries(
        &self,
        ctx: AccountContext,
        identities: Vec<AbilityIdentity>,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(identities.len());
            for identity in identities {
                out.push(self.ability_summary(ctx.clone(), identity).await?);
            }
            Ok(out)
        })
    }
    /// Locate all readable note-backed abilities matching a bare `NoteId`
    /// across the caller's `Skill`-readable Spaces in a single lookup.
    fn locate_ability_summaries(
        &self,
        ctx: AccountContext,
        note: NoteId,
    ) -> PortFuture<'_, Vec<AbilitySummary>> {
        Box::pin(async move {
            let mut out = Vec::new();
            for (space_id, grant) in ctx.auth().spaces() {
                if !grant
                    .read_classes
                    .contains(&crate::classes::DocClass::Skill)
                {
                    continue;
                }
                let identity = AbilityIdentity::Note {
                    note: NoteRef {
                        space_id: space_id.clone(),
                        note_id: note.clone(),
                    },
                };
                match self.ability_summary(ctx.clone(), identity).await {
                    Ok(summary) => out.push(summary),
                    Err(PortError::Domain(
                        crate::DomainError::ResourceNotFound | crate::DomainError::AccessDenied,
                    )) => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(out)
        })
    }
    /// Pin the target Space (and Instance Space when accessible) while checking
    /// `refs` against live catalog state and shadow precedence. Unlike
    /// `pin_schedule_abilities`, a role/skill mismatch, missing project root,
    /// or shadowing condition returns `ScheduleAbilityPin::Mismatched(lease)`
    /// with the Space pin still held so Control can commit a `RoleChanged`
    /// pause atomically without racing a transient catalog change.
    fn pin_schedule_abilities_checked(
        &self,
        ctx: AccountContext,
        refs: Vec<AbilityRef>,
        muted: std::collections::BTreeSet<AbilityIdentity>,
    ) -> PortFuture<'_, ScheduleAbilityPin>;
    /// Convenience wrapper over [`Self::pin_schedule_abilities_checked`] that
    /// requires a `Ready` pin and closes the lease with `ResourceNotFound` on
    /// `Mismatched`.
    fn pin_schedule_abilities(
        &self,
        ctx: AccountContext,
        refs: Vec<AbilityRef>,
        muted: std::collections::BTreeSet<AbilityIdentity>,
    ) -> PortFuture<'_, Box<dyn ScheduleAbilityLease>> {
        Box::pin(async move {
            match self
                .pin_schedule_abilities_checked(ctx, refs, muted)
                .await?
            {
                ScheduleAbilityPin::Ready(lease) => Ok(lease),
                ScheduleAbilityPin::Mismatched(mut lease)
                | ScheduleAbilityPin::ProjectUnavailable(mut lease) => {
                    let _ = lease.close().await;
                    Err(DomainError::ResourceNotFound.into())
                }
            }
        })
    }
    /// Pin one live note-backed ability at `expected` revision across a Control
    /// write transaction, failing with `RevisionConflict { current }` if the
    /// live tip moved.
    fn pin_ability_revision(
        &self,
        ctx: AccountContext,
        note: NoteRef,
        expected: RevisionId,
    ) -> PortFuture<'_, Box<dyn ScheduleAbilityLease>> {
        Box::pin(async move {
            let space = self
                .space(ctx.budget.clone(), note.space_id.clone())
                .await?;
            let summary = self
                .ability_summary(ctx, AbilityIdentity::Note { note })
                .await?;
            if summary.reference.revision != expected {
                return Err(DomainError::RevisionConflict {
                    current: summary.reference.revision,
                    lineage: None,
                }
                .into());
            }
            struct StaticAbilityPin {
                history: HistoryScope,
                abilities: Vec<AbilitySummary>,
            }
            impl ScheduleAbilityLease for StaticAbilityPin {
                fn history(&self) -> &HistoryScope {
                    &self.history
                }
                fn abilities(&self) -> &[AbilitySummary] {
                    &self.abilities
                }
                fn close(&mut self) -> PortFuture<'_, ()> {
                    Box::pin(async { Ok(()) })
                }
            }
            Ok(Box::new(StaticAbilityPin {
                history: space.history,
                abilities: vec![summary],
            }) as Box<dyn ScheduleAbilityLease>)
        })
    }
    fn note(&self, ctx: AccountContext, note: NoteRef) -> PortFuture<'_, CatalogNote>;
    /// Batch-check live visibility for a set of notes across one or more Spaces.
    /// Hidden/purged/unauthorized notes are omitted from the returned set.
    fn visible_notes_batch(
        &self,
        ctx: AccountContext,
        notes: Vec<NoteRef>,
    ) -> PortFuture<'_, std::collections::BTreeSet<NoteRef>>;
    /// Locate all active, caller-viewable notes matching `note` across the
    /// caller's authorized Spaces in one read, ordered by `space_id`.
    fn locate_notes(&self, ctx: AccountContext, note: NoteId) -> PortFuture<'_, Vec<CatalogNote>>;
    fn folder(&self, ctx: AccountContext, folder: FolderRef) -> PortFuture<'_, CatalogFolder>;
    /// Batch-check live visibility for a set of folders across one or more Spaces.
    /// Hidden/purged/unauthorized folders are omitted from the returned set.
    fn visible_folders_batch(
        &self,
        ctx: AccountContext,
        folders: Vec<FolderRef>,
    ) -> PortFuture<'_, std::collections::BTreeSet<FolderRef>>;
    /// Live canonical ancestry for a trashed folder (or folder under a trashed
    /// ancestor) used exclusively to enforce live provider consent during
    /// idempotent folder-mutation replay without trusting stale journaled
    /// ancestry. Rejects purged folders and active folders without trashed
    /// ancestry with `ResourceNotFound`.
    fn trashed_folder_ancestry(
        &self,
        _ctx: AccountContext,
        _folder: FolderRef,
    ) -> PortFuture<'_, TrashedFolderAncestry> {
        Box::pin(async { Err(DomainError::ResourceNotFound.into()) })
    }
    /// Check current ancestry, nested projects, locks, classes, and abilities
    /// in one read. Live operations also require an active folder at the
    /// expected revision. Replay only authorizes a previously settled result.
    /// The physical root subtree always requires a Space-wide grant.
    fn authorize_folder_subtree_write(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        check: FolderWriteCheck,
    ) -> PortFuture<'_, ()>;
    /// Preflight a folder move, rename, or project rename against the same
    /// canonical validation and authorization pipeline as the writer.
    fn preflight_folder_change(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        expected: RevisionId,
        change: FolderChangePreflight,
    ) -> PortFuture<'_, FolderPreflightOutcome>;
    fn ensure_space(
        &self,
        budget: CallBudget,
        request: EnsureCatalogSpace,
    ) -> PortFuture<'_, CatalogSpace>;
    fn change_lifecycle(
        &self,
        budget: CallBudget,
        identity: AccountCommandIdentity,
        scope: HistoryScope,
        lifecycle: SpaceLifecycle,
    ) -> PortFuture<'_, CatalogSpace>;
    fn inspect_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> PortFuture<'_, MemoryTargetSnapshot>;
}
