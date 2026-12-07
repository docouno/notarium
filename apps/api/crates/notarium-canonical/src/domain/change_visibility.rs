//! Authority for log metadata and bounded overlay versions at one command boundary.
use super::common::{FolderAncestryCache, NoteHeadRow, combine_lifecycle};
use crate::{
    CanonicalStore, SpaceRecord,
    codec::{RevisionMetadataEnvelope, RevisionMetadataPayload},
    runtime::{
        StoredRevisionRecord, load_space_record, read_immutable_revision_tx, require_command_end_tx,
    },
    sql_exec::BackendConn,
};
use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PendingTaint, PrincipalKind},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{JobId, NoteId, RevisionId, SpaceSeq},
    model::Lifecycle,
    ports::{
        Change, ChangeKind, ContentJobKind, EntityId, MaintenanceContext, NoteProvenance,
        SpaceContext,
    },
    receipt::{AwaitReason, MutationEffect},
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

pub(crate) struct ChangePagePreload {
    pub(crate) folder_cuts: Vec<i64>,
    pub(crate) preloaded_notes: HashSet<NoteId>,
    pub(crate) fenced_notes: HashSet<NoteId>,
    pub(crate) note_heads: Option<BTreeMap<NoteId, NoteHeadRow>>,
}

pub(crate) struct ChangeVisibility<'a> {
    space: &'a SpaceRecord,
    auth: &'a EngineAuthContext,
    live: FolderAncestryCache,
    historical: FolderAncestryCache,
    cut: SpaceSeq,
    folder_cuts: Option<Vec<i64>>,
    historical_epoch: Option<usize>,
    preloaded_notes: Option<HashSet<NoteId>>,
    fenced_notes: Option<HashSet<NoteId>>,
    preloaded_heads: Option<BTreeMap<NoteId, NoteHeadRow>>,
    all_notes_visible: bool,
    live_notes: HashMap<NoteId, bool>,
    #[allow(clippy::type_complexity)]
    jobs: HashMap<JobId, Option<(Arc<[NoteId]>, bool)>>,
    visible_versions: HashMap<NoteId, Option<(RevisionId, bool)>>,
}

impl<'a> ChangeVisibility<'a> {
    pub(crate) fn new(space: &'a SpaceRecord, auth: &'a EngineAuthContext) -> Self {
        let all_notes_visible = !matches!(auth.kind(), PrincipalKind::Keeper(_))
            && auth.spaces().get(&space.space.id).is_some_and(|grant| {
                grant.project_root.is_none() && grant.read_classes == DocClass::all()
            });
        Self {
            space,
            auth,
            all_notes_visible,
            live: Default::default(),
            historical: Default::default(),
            cut: SpaceSeq::ZERO,
            folder_cuts: None,
            historical_epoch: None,
            preloaded_notes: None,
            fenced_notes: None,
            preloaded_heads: None,
            live_notes: HashMap::new(),
            jobs: HashMap::new(),
            visible_versions: HashMap::new(),
        }
    }

    pub(crate) fn with_preload(mut self, preload: ChangePagePreload) -> Self {
        self.folder_cuts = Some(preload.folder_cuts);
        self.preloaded_notes = Some(preload.preloaded_notes);
        self.fenced_notes = Some(preload.fenced_notes);
        self.preloaded_heads = preload.note_heads;
        self
    }

    pub(crate) fn all_notes_visible(&self) -> bool {
        self.all_notes_visible
    }

    fn is_preloaded_fenced(&self, note: &NoteId) -> Option<bool> {
        let notes = self.preloaded_notes.as_ref()?;
        if !notes.contains(note) {
            return None;
        }
        Some(
            self.fenced_notes
                .as_ref()
                .is_some_and(|set| set.contains(note)),
        )
    }

    async fn live_note_visible(
        &mut self,
        tx: &mut BackendConn<'_>,
        note: &NoteId,
    ) -> Result<bool, PortError> {
        if let Some(&allowed) = self.live_notes.get(note) {
            return Ok(allowed);
        }
        let allowed = if self
            .preloaded_notes
            .as_ref()
            .is_some_and(|notes| notes.contains(note))
            && self.preloaded_heads.is_some()
        {
            if self
                .fenced_notes
                .as_ref()
                .is_some_and(|set| set.contains(note))
            {
                false
            } else if let Some(head) = self
                .preloaded_heads
                .as_ref()
                .and_then(|heads| heads.get(note))
                .cloned()
            {
                if head.lifecycle == Lifecycle::Purged {
                    false
                } else {
                    let (facts, anc) = self
                        .live
                        .build_resource_facts_tx(
                            tx,
                            &self.space.space,
                            &head.parent_folder_id,
                            head.doc_class,
                            Some(head.note_id.clone()),
                            false,
                        )
                        .await?;
                    let effective = combine_lifecycle(head.lifecycle, anc.folder_lifecycle);
                    effective != Lifecycle::Purged && self.auth.can_view_resource(&facts).is_ok()
                }
            } else {
                false
            }
        } else if let Some((facts, _)) = self
            .live
            .live_note_facts(tx, &self.space.space, note, false)
            .await?
        {
            self.auth.can_view_resource(&facts).is_ok()
        } else {
            false
        };
        self.live_notes.insert(note.clone(), allowed);
        Ok(allowed)
    }

    async fn note_version_inner(
        &mut self,
        tx: &mut BackendConn<'_>,
        note: &NoteId,
        preloaded_rev: Option<&StoredRevisionRecord>,
        want_provenance: bool,
    ) -> Result<(Option<RevisionId>, Option<NoteProvenance>, PendingTaint), PortError> {
        if !want_provenance && let Some(known) = self.visible_versions.get(note) {
            return Ok(match known {
                Some((rev, external)) => (
                    Some(rev.clone()),
                    None,
                    PendingTaint::from_external(*external),
                ),
                None => (None, None, PendingTaint::CLEAN),
            });
        }
        let result: Result<(RevisionId, Option<NoteProvenance>, PendingTaint), PortError> = async {
            if !self.live_note_visible(tx, note).await? {
                return Err(DomainError::ResourceNotFound.into());
            }
            let owned_rev;
            let revision = if let Some(hit) = preloaded_rev
                && self.is_preloaded_fenced(note) == Some(false)
                && hit.visibility_seq == self.cut
                && hit.space_seq == self.cut
            {
                hit
            } else if self.is_preloaded_fenced(note) == Some(true) {
                return Err(DomainError::ResourceNotFound.into());
            } else {
                owned_rev = read_immutable_revision_tx(
                    tx,
                    &self.space.scope,
                    "note",
                    note.as_str(),
                    self.cut,
                )
                .await?
                .ok_or(DomainError::ResourceNotFound)?;
                &owned_rev
            };
            let RevisionMetadataPayload::Note(meta) = &revision.metadata.payload else {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            };
            let (facts, ancestry) = self
                .historical
                .build_resource_facts_tx(
                    tx,
                    &self.space.space,
                    &meta.parent_folder_id,
                    meta.doc_class,
                    Some(note.clone()),
                    false,
                )
                .await?;
            let taint = self.auth.check_read(&facts)?;
            let provenance = want_provenance.then(|| {
                ancestry.note_provenance(
                    note,
                    &meta.slug,
                    meta.title.clone(),
                    revision.actor_id.clone(),
                    meta.logical_updated_at.unwrap_or(revision.created_at),
                )
            });
            Ok((revision.revision_id.clone(), provenance, taint))
        }
        .await;
        match admitted(result)? {
            Some((rev_id, provenance, taint)) => {
                self.visible_versions
                    .insert(note.clone(), Some((rev_id.clone(), taint.will_taint())));
                Ok((Some(rev_id), provenance, taint))
            }
            None => {
                self.visible_versions.insert(note.clone(), None);
                Ok((None, None, PendingTaint::CLEAN))
            }
        }
    }

    async fn note_version(
        &mut self,
        tx: &mut BackendConn<'_>,
        note: &NoteId,
    ) -> Result<(Option<RevisionId>, PendingTaint), PortError> {
        let (rev, _, taint) = self.note_version_inner(tx, note, None, false).await?;
        Ok((rev, taint))
    }

    async fn authorize_job(
        &mut self,
        tx: &mut BackendConn<'_>,
        job: &JobId,
    ) -> Result<PendingTaint, PortError> {
        let (notes, mut taint) = match self.jobs.get(job) {
            Some(Some((notes, external))) => {
                (notes.clone(), PendingTaint::from_external(*external))
            }
            Some(None) => return Err(DomainError::ResourceNotFound.into()),
            None => {
                let found = admitted(
                    crate::peers::read_visible_job_tx(tx, &self.space.space, self.auth, job).await,
                )?;
                let cached = found.map(|(job, taint)| {
                    let notes: Arc<[NoteId]> = match job.kind {
                        ContentJobKind::Export { notes, .. } if !self.all_notes_visible => {
                            Arc::from(notes)
                        }
                        _ => Arc::from([]),
                    };
                    (notes, taint.will_taint())
                });
                self.jobs.insert(job.clone(), cached.clone());
                let (notes, external) = cached.ok_or(DomainError::ResourceNotFound)?;
                (notes, PendingTaint::from_external(external))
            }
        };
        for note in notes.iter() {
            let (rev, note_taint) = self.note_version(tx, note).await?;
            if rev.is_none() {
                taint.discard();
                note_taint.discard();
                return Err(DomainError::ResourceNotFound.into());
            }
            taint.merge(note_taint);
        }
        Ok(taint)
    }

    pub(crate) async fn filter(
        &mut self,
        tx: &mut BackendConn<'_>,
        change: &mut Change,
    ) -> Result<Option<PendingTaint>, PortError> {
        self.filter_page_change(tx, change, None, false).await
    }

    pub(crate) async fn filter_page_change(
        &mut self,
        tx: &mut BackendConn<'_>,
        change: &mut Change,
        preloaded_rev: Option<&StoredRevisionRecord>,
        with_provenance: bool,
    ) -> Result<Option<PendingTaint>, PortError> {
        let cut = change.command_range.last_seq;
        if self.cut != cut {
            self.cut = cut;
            self.visible_versions.clear();
            let keep_historical = self.folder_cuts.as_ref().is_some_and(|cuts| {
                let epoch = cuts.partition_point(|&v| v <= cut.get() as i64);
                let can_keep = self.historical_epoch == Some(epoch);
                if !can_keep {
                    self.historical_epoch = Some(epoch);
                }
                can_keep
            });
            if !keep_historical {
                self.historical = FolderAncestryCache::at_cut(&self.space.scope, cut);
            }
        }
        let record = self.space;
        let space = &record.space;
        let want_note_provenance = with_provenance
            && change.lifecycle != Lifecycle::Purged
            && change.class != Some(DocClass::EncryptedNote);
        let mut computed_provenance: Option<NoteProvenance> = None;
        let allowed: Result<PendingTaint, PortError> = async {
            match &change.entity {
                EntityId::Note(note) if self.all_notes_visible => {
                    if change.lifecycle != Lifecycle::Purged {
                        let fenced = match self.is_preloaded_fenced(note) {
                            Some(fenced) => fenced,
                            None => {
                                crate::runtime::is_note_purge_fenced_tx(
                                    tx,
                                    &space.id,
                                    note.as_str(),
                                )
                                .await?
                            }
                        };
                        if fenced {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                    }
                    Ok(self
                        .auth
                        .check_folder_read(space, &record.root_folder_id, &[])?)
                }
                EntityId::Note(_) if change.kind == ChangeKind::Purge => {
                    let grant = self
                        .auth
                        .spaces()
                        .get(&space.id)
                        .ok_or(DomainError::ResourceNotFound)?;
                    if grant.project_root.is_some()
                        || (matches!(self.auth.kind(), PrincipalKind::Keeper(_))
                            && change.class == Some(DocClass::Skill))
                        || !change
                            .class
                            .is_some_and(|class| grant.read_classes.contains(&class))
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    Ok(self
                        .auth
                        .check_folder_read(space, &record.root_folder_id, &[])?)
                }
                EntityId::Note(note) => {
                    let (version, provenance, mut taint) = self
                        .note_version_inner(tx, note, preloaded_rev, want_note_provenance)
                        .await?;
                    let Some(version) = version else {
                        taint.discard();
                        return Err(DomainError::ResourceNotFound.into());
                    };
                    if version == change.revision {
                        computed_provenance = provenance;
                    } else if change.kind == ChangeKind::Move {
                        // Physical Board moves publish rank revisions owned by both the card and its View.
                        let raw = super::notes::load_revision_metadata_opt_tx(
                            tx,
                            &record.scope,
                            &change.revision,
                        )
                        .await?
                        .ok_or(DomainError::ResourceNotFound)?;
                        let RevisionMetadataPayload::Rank(rank) =
                            RevisionMetadataEnvelope::decode(&raw)?.payload
                        else {
                            taint.discard();
                            return Err(DomainError::ResourceNotFound.into());
                        };
                        if rank.target_note_id != *note {
                            taint.discard();
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let (view_rev, view_taint) =
                            self.note_version(tx, &rank.view_note_id).await?;
                        if view_rev.is_none() {
                            taint.discard();
                            view_taint.discard();
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        taint.merge(view_taint);
                    }
                    Ok(taint)
                }
                EntityId::Folder(folder)
                    if self
                        .auth
                        .spaces()
                        .get(&space.id)
                        .is_some_and(|g| g.project_root.is_none()) =>
                {
                    Ok(self.auth.check_folder_read(space, folder, &[])?)
                }
                EntityId::Folder(folder) => {
                    let live = self
                        .live
                        .load_ancestry_tx(tx, &space.id, folder, false)
                        .await?;
                    self.auth.can_view_folder(space, folder, &live.ancestors)?;
                    let old = self
                        .historical
                        .load_ancestry_tx(tx, &space.id, folder, false)
                        .await?;
                    Ok(self.auth.check_folder_read(space, folder, &old.ancestors)?)
                }
                EntityId::Thread(id) => {
                    let live_mask =
                        crate::chats::can_view_live_thread_tx(tx, space, self.auth, id).await?;
                    let old = read_immutable_revision_tx(
                        tx,
                        &self.space.scope,
                        "thread",
                        id.as_str(),
                        cut,
                    )
                    .await?
                    .ok_or(DomainError::ResourceNotFound)?;
                    let RevisionMetadataPayload::Thread(meta) = old.metadata.payload else {
                        return Err(DomainError::validation(ValidationReason::InvalidState).into());
                    };
                    let mask = crate::chats::merge_thread_taint_mask(
                        live_mask,
                        meta.taint_mask,
                        meta.tainted,
                    );
                    Ok(self.auth.check_chat_thread_read_mask(
                        space,
                        id,
                        meta.kind,
                        &meta.owner_id,
                        meta.project_folder_id.as_ref(),
                        mask,
                    )?)
                }
                EntityId::Job(id) => self.authorize_job(tx, id).await,
            }
        }
        .await;
        let Some(mut taint) = admitted(allowed)? else {
            return Ok(None);
        };
        if want_note_provenance && let EntityId::Note(note) = &change.entity {
            if let Some(provenance) = computed_provenance {
                change.provenance = Some(provenance);
            } else if self.all_notes_visible {
                let owned_rev;
                let revision = if let Some(hit) = preloaded_rev
                    && self.is_preloaded_fenced(note) == Some(false)
                    && hit.visibility_seq == cut
                    && hit.space_seq == cut
                {
                    Some(hit)
                } else if self.is_preloaded_fenced(note) == Some(true) {
                    taint.discard();
                    return Ok(None);
                } else {
                    match read_immutable_revision_tx(
                        tx,
                        &self.space.scope,
                        "note",
                        note.as_str(),
                        cut,
                    )
                    .await
                    {
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                            taint.discard();
                            return Ok(None);
                        }
                        result => {
                            owned_rev = result?;
                            owned_rev.as_ref()
                        }
                    }
                };
                if let Some(revision) = revision
                    && revision.revision_id == change.revision
                    && let RevisionMetadataPayload::Note(meta) = &revision.metadata.payload
                {
                    let ancestry = self
                        .historical
                        .load_ancestry_tx(
                            tx,
                            &self.space.scope.space_id,
                            &meta.parent_folder_id,
                            false,
                        )
                        .await?;
                    change.provenance = Some(ancestry.note_provenance(
                        note,
                        &meta.slug,
                        meta.title.clone(),
                        revision.actor_id.clone(),
                        meta.logical_updated_at.unwrap_or(revision.created_at),
                    ));
                }
            }
        }
        // An overlay describes the complete command. A scoped subscriber cannot
        // apply just the visible rows. Fall back to its projection watermark.
        if !self.all_notes_visible
            && let MutationEffect::Notes { versions, .. } = &change.effect
        {
            let single = match (&change.entity, versions.as_slice()) {
                (EntityId::Note(id), [row])
                    if id == &row.note_id
                        && row.rank_version
                            == super::common::note_rank_version_digest(&row.revision, None) =>
                {
                    let (rev, check_taint) = self.note_version(tx, id).await?;
                    taint.merge(check_taint);
                    rev.as_ref() == Some(&row.revision)
                }
                _ => false,
            };
            if !single {
                change.effect = MutationEffect::AwaitProjection {
                    reason: AwaitReason::UnavailableVersion,
                };
            }
        }
        Ok(Some(taint))
    }
}

impl CanonicalStore {
    /// Applies canonical change visibility before a worker publishes an event
    /// to one specific subscriber. The trusted projection context only bounds
    /// the read. The subscriber's own authority decides the returned data.
    pub async fn filter_projection_event_change(
        &self,
        projection: &MaintenanceContext,
        subscriber: &SpaceContext,
        mut change: Change,
    ) -> Result<Option<Change>, PortError> {
        change.cursor.check(subscriber.scope())?;
        let auth = subscriber.auth().clone();
        let result = self
            .with_projection_read(projection, move |tx| {
                Box::pin(async move {
                    let record = load_space_record(tx, &change.cursor.scope.space_id).await?;
                    change.cursor.check(&record.scope)?;
                    require_command_end_tx(tx, &record.scope, change.command_range.last_seq)
                        .await?;
                    let taint = ChangeVisibility::new(&record, &auth)
                        .filter(tx, &mut change)
                        .await?;
                    Ok(taint.map(|t| (change, t)))
                })
            })
            .await?;
        Ok(result.map(|(change, taint)| {
            taint.commit(subscriber.auth());
            change
        }))
    }
}

fn admitted<T>(result: Result<T, PortError>) -> Result<Option<T>, PortError> {
    match result {
        Ok(item) => Ok(Some(item)),
        Err(PortError::Domain(
            DomainError::ResourceNotFound
            | DomainError::AccessDenied
            | DomainError::CrossSpaceTainted,
        )) => Ok(None),
        Err(error) => Err(error),
    }
}
