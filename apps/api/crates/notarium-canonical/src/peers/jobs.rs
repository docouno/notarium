use super::*;

fn job_kind_to_db(kind: &ContentJobKind) -> &'static str {
    match kind {
        ContentJobKind::Import { .. } => "import",
        ContentJobKind::Export { .. } | ContentJobKind::ExportSpace { .. } => "export",
        ContentJobKind::Backup => "backup",
        ContentJobKind::Restore { .. } => "restore",
        ContentJobKind::Reindex => "reindex",
        ContentJobKind::Reembed { .. } => "reembed",
    }
}

pub(super) fn job_state_to_db(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "queued",
        JobState::Running => "running",
        JobState::Succeeded => "succeeded",
        JobState::Failed => "failed",
        JobState::Cancelled => "cancelled",
    }
}

fn job_state_from_db(raw: &str) -> Result<JobState, PortError> {
    match raw {
        "queued" => Ok(JobState::Queued),
        "running" => Ok(JobState::Running),
        "succeeded" => Ok(JobState::Succeeded),
        "failed" => Ok(JobState::Failed),
        "cancelled" => Ok(JobState::Cancelled),
        other => Err(internal_not_committed(
            "corrupt_job_state",
            format!("unknown content_jobs.state '{other}'"),
        )),
    }
}

fn check_job_read_on_space(
    auth: &EngineAuthContext,
    space: &Space,
) -> Result<notarium_core::auth::PendingTaint, DomainError> {
    auth.check_job_read(space, None)
}

// Export work runs under the fixed, freshly attested Space grant. It may not
// spend a different Space's branch authority to produce a downloadable result.
pub(super) fn authorize_job_read_on_space(
    auth: &EngineAuthContext,
    space: &Space,
) -> Result<(), DomainError> {
    let pending = check_job_read_on_space(auth, space)?;
    if pending.will_taint() {
        pending.discard();
        return Err(DomainError::AccessDenied);
    }
    pending.discard();
    Ok(())
}

pub(super) fn authorize_full_space_export(
    auth: &EngineAuthContext,
    space: &Space,
) -> Result<(), PortError> {
    authorize_job_read_on_space(auth, space)?;
    auth.can_view_job_kind(space, &ContentJobKind::ExportSpace { encrypted: true })?;
    Ok(())
}

pub(super) fn authorize_job_write_on_space(
    auth: &EngineAuthContext,
    space: &Space,
    kind: Option<&ContentJobKind>,
) -> Result<(), DomainError> {
    auth.authorize_job_write(space, kind)
}

fn new_job_id() -> Result<JobId, PortError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| internal_not_committed("csprng_job_id", err.to_string()))?;
    Ok(JobId::from_bytes(bytes))
}

fn new_effective_read_id() -> Result<EffectiveReadId, PortError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| internal_not_committed("csprng_read_id", err.to_string()))?;
    Ok(EffectiveReadId::from_bytes(bytes))
}

fn sanitize_erased_job_kind(job_kind_raw: &str) -> Result<ContentJobKind, PortError> {
    match job_kind_raw {
        // Fail closed once payload metadata is erased by hard-purge: without the
        // original payload we cannot prove the export excluded encrypted notes.
        "export" => Ok(ContentJobKind::Export {
            notes: Vec::new(),
            encrypted: true,
        }),
        "backup" => Ok(ContentJobKind::Backup),
        "reindex" => Ok(ContentJobKind::Reindex),
        other => Err(internal_not_committed(
            "unexpected_erased_job_kind",
            format!("job_kind '{other}' lacks payload_msgpack"),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_content_job_row(
    job_id_raw: String,
    job_kind_raw: String,
    payload_msgpack: Option<Vec<u8>>,
    payload_erased: i64,
    state_raw: String,
    completed_raw: i64,
    total_opt: Option<i64>,
    lease_raw: i64,
    artifacts_json: String,
) -> Result<ContentJob, PortError> {
    let id = JobId::parse(&job_id_raw)
        .map_err(|_| internal_not_committed("corrupt_job_id", "invalid JobId"))?;
    let state = job_state_from_db(&state_raw)?;
    let completed_units = u64::try_from(completed_raw)
        .map_err(|_| internal_not_committed("corrupt_job_completed", "negative completed_units"))?;
    let total_units = match total_opt {
        Some(t) => Some(
            u64::try_from(t)
                .map_err(|_| internal_not_committed("corrupt_job_total", "negative total_units"))?,
        ),
        None => None,
    };
    let lease = LeaseEpoch::new(
        u64::try_from(lease_raw)
            .map_err(|_| internal_not_committed("corrupt_job_lease", "negative lease_epoch"))?,
    )?;

    let (kind, artifacts) = if payload_erased != 0 {
        (sanitize_erased_job_kind(&job_kind_raw)?, Vec::new())
    } else {
        let bytes = payload_msgpack.ok_or_else(|| {
            internal_not_committed("missing_job_payload", "active job lacks payload_msgpack")
        })?;
        let stored_kind = decode_job_payload(&bytes)?;
        let parsed_artifacts: Vec<ArtifactId> = serde_json::from_str(&artifacts_json)
            .map_err(|err| internal_not_committed("corrupt_job_artifacts", err.to_string()))?;
        (stored_kind.into(), parsed_artifacts)
    };

    Ok(ContentJob {
        id,
        kind,
        state,
        completed_units,
        total_units,
        lease,
        artifacts,
        import_diagnostic: None,
    })
}

pub(crate) const fn doc_class_mask_bit(class: DocClass) -> i32 {
    match class {
        DocClass::UserDoc => 1 << 0,
        DocClass::EncryptedNote => 1 << 1,
        DocClass::AgentMemory => 1 << 2,
        DocClass::Skill => 1 << 3,
        DocClass::Profile => 1 << 4,
    }
}

// These bits follow from the job itself, independently of any selected notes.
fn job_kind_mask(kind: &ContentJobKind) -> i32 {
    match kind {
        ContentJobKind::ExportSpace { .. } => ALL_DOC_CLASSES_MASK,
        ContentJobKind::Export {
            encrypted: true, ..
        } => doc_class_mask_bit(DocClass::EncryptedNote),
        _ => 0,
    }
}

fn caller_readable_classes_mask(auth: &EngineAuthContext, space_id: &SpaceId) -> i32 {
    let Some(grant) = auth.spaces().get(space_id) else {
        return 0;
    };
    grant
        .read_classes
        .iter()
        .fold(0i32, |acc, class| acc | doc_class_mask_bit(*class))
}

pub(super) struct LoadedJobRow {
    pub(super) job: ContentJob,
    pub(super) lease_owner: Option<String>,
    pub(super) lease_until_ms: Option<i64>,
    pub(super) attempts: u64,
    pub(super) payload_erased_by_purge: bool,
    pub(super) required_classes_mask: i32,
}

/// Check the retained input, delegation, and visibility mask using the change
/// reader's decoder. Return the selected notes that need purge ownership. The
/// caller checks MessagePack shape before deserialization.
pub fn verify_retained_job_payload(
    kind: &str,
    erased: bool,
    required_classes_mask: i64,
    payload: Option<&[u8]>,
    delegation: Option<&[u8]>,
    mut check_body: impl FnMut(&[u8]) -> Result<(), PortError>,
) -> Result<Vec<NoteId>, PortError> {
    let invalid = || DomainError::validation(ValidationReason::InvalidArchive);
    if !(0..=i64::from(ALL_DOC_CLASSES_MASK)).contains(&required_classes_mask) {
        return Err(invalid().into());
    }
    let is_archive = matches!(kind, "import" | "export");
    let input = if erased {
        if payload.is_some() || delegation.is_some() {
            return Err(invalid().into());
        }
        sanitize_erased_job_kind(kind).map_err(|_| invalid())?
    } else {
        let wire = payload.ok_or_else(invalid)?;
        if wire.len() > MAX_MSGPACK_DECODE_BYTES {
            return Err(invalid().into());
        }
        check_body(wire)?;
        let input = decode_job_payload(wire).map_err(|_| invalid())?;
        if is_archive {
            let del = delegation.ok_or_else(invalid)?;
            if del.len() > MAX_JOB_DELEGATION_BYTES {
                return Err(invalid().into());
            }
            check_body(del)?;
            decode_job_delegation(del).map_err(|_| invalid())?;
        } else if delegation.is_some() {
            return Err(invalid().into());
        }
        ContentJobKind::from(input)
    };
    let mandatory = i64::from(job_kind_mask(&input));
    if job_kind_to_db(&input) != kind || (required_classes_mask & mandatory) != mandatory {
        return Err(invalid().into());
    }
    if let ContentJobKind::Export { notes, .. } = input {
        if !notes.is_empty() && required_classes_mask == 0 {
            return Err(invalid().into());
        }
        return Ok(notes);
    }
    Ok(Vec::new())
}

pub(super) async fn load_job_row_opt_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    job_id: &JobId,
) -> Result<Option<LoadedJobRow>, PortError> {
    #[allow(clippy::type_complexity)]
    let raw: Option<(
        String,
        Option<Vec<u8>>,
        i64,
        i64,
        String,
        Option<String>,
        i64,
        Option<i64>,
        i64,
        i64,
        Option<i64>,
        String,
    )> = match tx {
        BackendConn::Sqlite(conn) => {
            let r = sqlx::query(
                "SELECT job_kind, payload_msgpack, payload_erased_by_purge, required_classes_mask,
                        state, lease_owner, lease_epoch, lease_until_ms, attempts,
                        completed_units, total_units, artifacts_json
                 FROM content_jobs
                 WHERE space_id = $1 AND job_id = $2",
            )
            .bind(space_id.as_str())
            .bind(job_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_job", err.to_string()))?;
            r.map(|row| {
                (
                    row.get("job_kind"),
                    row.get("payload_msgpack"),
                    row.get("payload_erased_by_purge"),
                    row.get("required_classes_mask"),
                    row.get("state"),
                    row.get("lease_owner"),
                    row.get("lease_epoch"),
                    row.get("lease_until_ms"),
                    row.get("attempts"),
                    row.get("completed_units"),
                    row.get("total_units"),
                    row.get("artifacts_json"),
                )
            })
        }
        BackendConn::Postgres(conn) => {
            let r = sqlx::query(
                "SELECT job_kind, payload_msgpack, payload_erased_by_purge::BIGINT AS pe,
                        required_classes_mask::BIGINT AS rcm, state,
                        lease_owner, lease_epoch, lease_until_ms, attempts::BIGINT AS att,
                        completed_units, total_units, artifacts_json
                 FROM content_jobs
                 WHERE space_id = $1 AND job_id = $2",
            )
            .bind(space_id.as_str())
            .bind(job_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| crate::runtime::pg_read_error("pg_load_job", err))?;
            r.map(|row| {
                (
                    row.get("job_kind"),
                    row.get("payload_msgpack"),
                    row.get("pe"),
                    row.get("rcm"),
                    row.get("state"),
                    row.get("lease_owner"),
                    row.get("lease_epoch"),
                    row.get("lease_until_ms"),
                    row.get("att"),
                    row.get("completed_units"),
                    row.get("total_units"),
                    row.get("artifacts_json"),
                )
            })
        }
    };

    let Some((
        jkind,
        pmsg,
        perased,
        rcm_raw,
        state_raw,
        lease_owner,
        lepoch,
        lease_until_ms,
        att_raw,
        comp_raw,
        tot_opt,
        art_json,
    )) = raw
    else {
        return Ok(None);
    };

    let job = decode_content_job_row(
        job_id.as_str().to_owned(),
        jkind,
        pmsg,
        perased,
        state_raw,
        comp_raw,
        tot_opt,
        lepoch,
        art_json,
    )?;
    let attempts = u64::try_from(att_raw)
        .map_err(|_| internal_not_committed("corrupt_job_attempts", "negative attempts"))?;
    let required_classes_mask = i32::try_from(rcm_raw)
        .map_err(|_| internal_not_committed("corrupt_job_mask", "invalid required_classes_mask"))?;
    Ok(Some(LoadedJobRow {
        job,
        lease_owner,
        lease_until_ms,
        attempts,
        payload_erased_by_purge: perased != 0,
        required_classes_mask,
    }))
}

pub(super) async fn visit_authorized_export_notes_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    notes: &[NoteId],
    visit: impl FnMut(&BatchNoteHead, &str) -> Result<(), PortError> + Send,
) -> Result<(), PortError> {
    authorize_job_read_on_space(auth, space)?;
    let (pending, _) = authorize_export_notes_tx(tx, space, auth, notes, None, visit).await?;
    if pending.will_taint() {
        pending.discard();
        return Err(DomainError::AccessDenied.into());
    }
    pending.discard();
    Ok(())
}

async fn authorize_export_notes_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    notes: &[NoteId],
    admission: Option<&ArchiveAdmission>,
    mut visit: impl FnMut(&BatchNoteHead, &str) -> Result<(), PortError> + Send,
) -> Result<(notarium_core::auth::PendingTaint, i32), PortError> {
    if notes.is_empty() {
        return Ok((notarium_core::auth::PendingTaint::CLEAN, 0));
    }
    // Keep purge checks ahead of any per-note disclosure or visitor effects.
    let page_size = if admission.is_some() {
        200
    } else {
        notes.len()
    };
    for page in notes.chunks(page_size) {
        check_admission(admission)?;
        if crate::runtime::are_any_notes_purge_fenced_tx(tx, &space.id, page).await? {
            return Err(DomainError::ResourceNotFound.into());
        }
    }
    // Keep the visitor's unique NoteId order without retaining every selected
    // folder's ancestor chain and revision vector for the entire transaction.
    check_admission(admission)?;
    let mut unique = notes.iter().collect::<BTreeSet<_>>().into_iter().cloned();
    let mut pending = notarium_core::auth::PendingTaint::CLEAN;
    let mut classes_mask = 0i32;
    loop {
        check_admission(admission)?;
        let page: Vec<_> = unique.by_ref().take(200).collect();
        if page.is_empty() {
            break;
        }
        let heads = crate::domain::common::load_note_heads_batch_tx(tx, &space.id, &page).await?;
        if heads.len() != page.len() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let seeds: Vec<notarium_core::ids::FolderId> = heads
            .values()
            .map(|head| head.parent_folder_id.clone())
            .collect();
        let mut folders = FolderAncestryCache::default();
        folders.preload_batch_tx(tx, &space.id, &seeds).await?;
        for head in heads.into_values() {
            if head.lifecycle != Lifecycle::Active {
                return Err(DomainError::ResourceNotFound.into());
            }
            let (facts, ancestry) = folders
                .build_resource_facts_tx(
                    tx,
                    space,
                    &head.parent_folder_id,
                    head.doc_class,
                    head.memory_slot.as_ref(),
                    Some(head.note_id.clone()),
                    true,
                )
                .await?;
            pending.merge(auth.check_read(&facts)?);
            classes_mask |= doc_class_mask_bit(head.doc_class);
            visit(&head, &ancestry.folder_path)?;
        }
    }
    Ok((pending, classes_mask))
}

fn authorize_job_row_access(
    space: &Space,
    auth: &EngineAuthContext,
    row: &LoadedJobRow,
) -> Result<notarium_core::auth::PendingTaint, PortError> {
    auth.can_view_job_kind(space, &row.job.kind)?;
    let caller_mask = caller_readable_classes_mask(auth, &space.id);
    if (row.required_classes_mask & caller_mask) != row.required_classes_mask {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(auth.check_job_read(space, Some(&row.job.kind))?)
}

pub(crate) async fn authorize_job_replay_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    job: Option<&JobId>,
    notes: &[NoteId],
    kind: Option<&ContentJobKind>,
    admission: Option<&ArchiveAdmission>,
) -> Result<notarium_core::auth::PendingTaint, PortError> {
    authorize_job_write_on_space(auth, space, kind)?;
    let mut pending = notarium_core::auth::PendingTaint::CLEAN;
    if let Some(id) = job {
        let current = load_job_row_opt_tx(tx, &space.id, id)
            .await?
            .ok_or(DomainError::ResourceNotFound)?;
        pending.merge(authorize_job_row_access(space, auth, &current)?);
        authorize_job_write_on_space(auth, space, Some(&current.job.kind))?;
    }
    if !notes.is_empty() {
        let (export_taint, _) =
            authorize_export_notes_tx(tx, space, auth, notes, admission, |_, _| Ok(())).await?;
        pending.merge(export_taint);
    }
    Ok(pending)
}

pub(super) async fn create_job_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<ContentJobKind>,
    registration: Option<Box<dyn notarium_core::ports::ArchiveRevocationLease>>,
) -> Result<Committed<ContentJob>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "create_job");
    validate_mutation_identity(&ctx, &request.identity)?;
    crate::domain::common::require_empty_preconditions(&request.preconditions)?;
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;
    authorize_job_write_on_space(ctx.auth(), &space_rec.space, Some(&request.input))?;

    let payload_wire = StoredJobPayloadV1::from(request.input);
    let is_archive = matches!(
        &payload_wire,
        StoredJobPayloadV1::Import { .. }
            | StoredJobPayloadV1::Export { .. }
            | StoredJobPayloadV1::ExportSpace { .. }
    );
    let delegation = if is_archive {
        let Some(delegation) = JobDelegation::capture(ctx.auth(), ctx.scope()) else {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        };
        if registration.is_none() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        Some(delegation)
    } else {
        if registration.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        None
    };
    let admission = registration.map(|lease| ArchiveAdmission::new(lease, &ctx, deadline));
    check_admission(admission.as_deref())?;
    let payload_bytes = encode_job_payload(&payload_wire)?;
    let delegation_bytes = delegation.as_ref().map(encode_job_delegation).transpose()?;
    let input = ContentJobKind::from(payload_wire);
    let export_notes = match &input {
        ContentJobKind::Export { notes, .. } => notes.as_slice(),
        _ => &[][..],
    };
    let operation = if admission.is_some() {
        "create_archive_job"
    } else {
        "create_job"
    };
    let mut idemp = derive_command_identity_spec(
        &ctx,
        &request.identity,
        operation,
        &payload_bytes,
    )
    .for_job(ctx.auth(), None, export_notes, Some(input.clone()));
    idemp.archive_admission = admission.clone();

    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let auth = ctx.auth().clone();

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: payload_bytes.len() as u64,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                authorize_job_write_on_space(&auth, &live_space.space, Some(&input))?;

                let mut owner_notes: Vec<NoteId> = Vec::new();
                let mut total_units: Option<u64> = None;
                let mut required_classes_mask = job_kind_mask(&input);

                if let ContentJobKind::Export { notes, .. } = &input {
                    let (taint, notes_mask) = authorize_export_notes_tx(
                        tx,
                        &live_space.space,
                        &auth,
                        notes,
                        admission.as_deref(),
                        |head, _| {
                            owner_notes.push(head.note_id.clone());
                            Ok(())
                        },
                    )
                    .await?;
                    required_classes_mask |= notes_mask;
                    item_ctx.record_delivery_taint(auth.clone(), taint);
                    total_units = Some(notes.len() as u64);
                }

                check_admission(admission.as_deref())?;
                let seq = item_ctx.alloc_next_seq()?;
                let job_id = new_job_id()?;
                let rev_id = new_revision_id()?;
                let seq_i64 = seq.get() as i64;
                let jkind_str = job_kind_to_db(&input);
                let tot_i64 = total_units.map(|u| u as i64);

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "INSERT INTO content_jobs (
                                space_id, job_id, job_kind, payload_msgpack, delegation_msgpack,
                                payload_erased_by_purge, required_classes_mask, state, lease_owner,
                                lease_epoch, lease_until_ms, attempts, completed_units, total_units,
                                artifacts_json, result_msgpack, error_ref, created_seq, updated_seq
                             ) VALUES (?, ?, ?, ?, ?, 0, ?, 'queued', NULL, 0, NULL, 0, 0, ?, '[]', NULL, NULL, ?, ?)",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(job_id.as_str())
                        .bind(jkind_str)
                        .bind(&payload_bytes)
                        .bind(delegation_bytes.as_deref())
                        .bind(required_classes_mask)
                        .bind(tot_i64)
                        .bind(seq_i64)
                        .bind(seq_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_create_job", err.to_string()))?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "INSERT INTO content_jobs (
                                space_id, job_id, job_kind, payload_msgpack, delegation_msgpack,
                                payload_erased_by_purge, required_classes_mask, state, lease_owner,
                                lease_epoch, lease_until_ms, attempts, completed_units, total_units,
                                artifacts_json, result_msgpack, error_ref, created_seq, updated_seq
                             ) VALUES ($1, $2, $3, $4, $5, 0, $6, 'queued', NULL, 0, NULL, 0, 0, $7, '[]', NULL, NULL, $8, $8)",
                        )
                        .bind(scope.space_id.as_str())
                        .bind(job_id.as_str())
                        .bind(jkind_str)
                        .bind(&payload_bytes)
                        .bind(delegation_bytes.as_deref())
                        .bind(required_classes_mask)
                        .bind(tot_i64)
                        .bind(seq_i64)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_create_job", err.to_string()))?;
                    }
                }

                crate::writer::insert_job_owners_tx(
                    tx,
                    &scope.space_id,
                    "content_job",
                    job_id.as_str(),
                    &owner_notes,
                    admission.as_deref(),
                )
                .await?;
                check_admission(admission.as_deref())?;
                if admission.is_some()
                    && let ContentJobKind::Import { artifact } = &input
                {
                    let locator = archive_uploads::attach_archive_source_tx(
                        tx,
                        &scope,
                        artifact,
                        auth.principal(),
                    )
                    .await?;
                    archive_import::persist_import_source_tx(
                        tx, &scope, &job_id, artifact, locator,
                    )
                    .await?;
                }
                let job_val = ContentJob {
                    id: job_id.clone(),
                    kind: input,
                    state: JobState::Queued,
                    completed_units: 0,
                    total_units,
                    lease: LeaseEpoch::ZERO,
                    import_diagnostic: None,
                    artifacts: Vec::new(),
                };
                let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                let full_resp = StoredCommittedJobV1 {
                    value: (&job_val).into(),
                    receipt: receipt.clone(),
                };
                let full_bytes = CanonicalStore::encode_command_outcome(&full_resp)?;

                let (detail_blob, sanitized_blob) = if !owner_notes.is_empty() {
                    let sanitized_job = ContentJob {
                        id: job_id.clone(),
                        kind: sanitize_erased_job_kind("export")?,
                        state: JobState::Queued,
                        completed_units: 0,
                        total_units,
                        lease: LeaseEpoch::ZERO,
                        import_diagnostic: None,
                        artifacts: Vec::new(),
                    };
                    let san_resp = StoredCommittedJobV1 {
                        value: (&sanitized_job).into(),
                        receipt,
                    };
                    (
                        Some(full_bytes.clone()),
                        CanonicalStore::encode_command_outcome(&san_resp)?,
                    )
                } else {
                    (None, full_bytes.clone())
                };

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope,
                    range,
                    "create_job",
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::UnknownEffect,
                    },
                    Vec::new(),
                )?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "create_job".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "job".to_owned(),
                        entity_id: job_id.as_str().to_owned(),
                        op_kind: "create".to_owned(),
                        rev_id,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                        folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: detail_blob,
                    receipt_sanitized_blob: sanitized_blob,
                    receipt_owner_note_ids: owner_notes,
                    response_bytes: full_bytes,
                    receipt_only: false,
                })
            })
        }),
    };

    let (stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedJobV1>(store, &ctx.budget, intent)
        .await?;
    Ok(stored.into_committed(replayed))
}

pub(crate) async fn read_visible_job_tx(
    tx: &mut BackendConn<'_>,
    space: &Space,
    auth: &EngineAuthContext,
    job: &JobId,
) -> Result<(ContentJob, notarium_core::auth::PendingTaint), PortError> {
    auth.can_view_job_kind(space, &ContentJobKind::Backup)?;

    let found = match load_job_row_opt_tx(tx, &space.id, job).await {
        Ok(Some(found)) => found,
        Ok(None)
        | Err(PortError::Domain(DomainError::ValidationFailed {
            diagnostic:
                notarium_core::error::Diagnostic {
                    reason: ValidationReason::BudgetExceeded,
                    ..
                },
        })) => return Err(DomainError::ResourceNotFound.into()),
        Err(error) => return Err(error),
    };
    let taint = authorize_job_row_access(space, auth, &found)?;
    Ok((found.job, taint))
}

pub(super) async fn get_job_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    job: JobId,
) -> Result<ContentJob, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();

    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let srec = load_space_record(tx, &scope.space_id).await?;
                srec.scope.check(&scope)?;
                auth.can_view_job_kind(&srec.space, &ContentJobKind::Backup)?;
                let mut boundary = auth.check_space_boundary(&srec.space)?;
                let inner = match read_visible_job_tx(tx, &srec.space, &auth, &job).await {
                    Ok((mut found, item_taint)) => {
                        boundary.merge(item_taint);
                        if found.state == JobState::Failed
                            && matches!(found.kind, ContentJobKind::Import { .. })
                        {
                            import_diagnostic_tx(tx, &scope, &job, &auth)
                                .await
                                .map(|diag| {
                                    found.import_diagnostic = diag;
                                    found
                                })
                        } else {
                            Ok(found)
                        }
                    }
                    Err(err) => Err(err),
                };
                Ok((inner, boundary))
            })
        })
        .await?;
    boundary.finish_boundary(ctx.auth(), tx_result)
}

// The entry path belongs to the uploader. Keep it out of shared listings,
// change notifications and command receipts, even for readers of this Space.
async fn import_diagnostic_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    job: &JobId,
    auth: &EngineAuthContext,
) -> Result<Option<ImportDiagnostic>, PortError> {
    let Some(caller) = JobDelegation::capture(auth, scope) else {
        return Ok(None);
    };
    let sql = "SELECT delegation_msgpack, result_msgpack FROM content_jobs
               WHERE space_id=$1 AND job_id=$2 AND payload_erased_by_purge=0
                 AND state='failed' AND job_kind='import'
                 AND delegation_msgpack IS NOT NULL AND result_msgpack IS NOT NULL";
    let row: Option<(Vec<u8>, Vec<u8>)> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_as(sql)
                .bind(scope.space_id.as_str())
                .bind(job.as_str())
                .fetch_optional(&mut **conn)
                .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as(sql)
                .bind(scope.space_id.as_str())
                .bind(job.as_str())
                .fetch_optional(&mut **conn)
                .await
        }
    }
    .map_err(|err| internal_not_committed("read_import_diagnostic", err.to_string()))?;
    let Some((delegation_bytes, result)) = row else {
        return Ok(None);
    };
    let d = decode_job_delegation(&delegation_bytes)?;
    if d.scope() == scope
        && d.principal() == caller.principal()
        && d.grant() == caller.grant()
        && d.credential_reference() == caller.credential_reference()
    {
        let diagnostic: ImportDiagnostic =
            decode_msgpack_bounded(&result, MAX_MSGPACK_DECODE_BYTES)?;
        validate_import_diagnostic(&diagnostic)?;
        Ok(Some(diagnostic))
    } else {
        Ok(None)
    }
}

pub(super) fn validate_import_diagnostic(diagnostic: &ImportDiagnostic) -> Result<(), PortError> {
    if let Some(path) = &diagnostic.path
        && notarium_syntax::unicode::portable_archive_path(path, ImportDiagnostic::MAX_PATH_DEPTH)?
            != *path
    {
        return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
    }
    Ok(())
}

fn canonicalize_job_states(states: &[JobState]) -> Vec<JobState> {
    let mut order = Vec::new();
    for candidate in [
        JobState::Queued,
        JobState::Running,
        JobState::Succeeded,
        JobState::Failed,
        JobState::Cancelled,
    ] {
        if states.contains(&candidate) {
            order.push(candidate);
        }
    }
    order
}

fn compute_job_query_fingerprint(scope: &HistoryScope, states: &[JobState]) -> ContentDigest {
    let mut h = blake3::Hasher::new();
    h.update(b"notarium-job-query-v1:");
    h.update(scope.space_id.as_str().as_bytes());
    h.update(&[0]);
    h.update(scope.incarnation.as_bytes());
    h.update(&[0]);
    for s in states {
        h.update(job_state_to_db(*s).as_bytes());
        h.update(b",");
    }
    ContentDigest::from_bytes(*h.finalize().as_bytes())
}

pub(super) async fn list_jobs_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: ReadRequest<JobQuery, JobId>,
) -> Result<CursorPage<ContentJob, JobId>, PortError> {
    let scope_in = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let inner = std::sync::Arc::clone(&store.inner);

    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let job_reads = &inner.job_reads;
                let srec = load_space_record(tx, &scope_in.space_id).await?;
                srec.scope.check(&scope_in)?;
                let page_taint = check_job_read_on_space(&auth, &srec.space)?;
                if let ReadRequest::Continue { cursor } = &request {
                    if let Err(err) = srec.scope.check(&cursor.scope) {
                        page_taint.discard();
                        return Err(err.into());
                    }
                    if cursor.version != 1 {
                        page_taint.discard();
                        return Err(
                            DomainError::validation(ValidationReason::CursorScopeMismatch).into(),
                        );
                    }
                }
                let caller_mask = caller_readable_classes_mask(&auth, &srec.scope.space_id);
                let inner = async {
                    let (effective_read_id, base_cut, fingerprint, states, limit, after_key_opt) =
                        match request {
                            ReadRequest::Open { query, causal } => {
                                match &causal {
                                    CausalBasis::Exact(receipts) => {
                                        for r in receipts.for_scope(&srec.scope)? {
                                            if r.seq() > srec.last_seq {
                                                return Err(DomainError::validation(
                                                    ValidationReason::InvalidCutoff,
                                                )
                                                .into());
                                            }
                                        }
                                    }
                                    CausalBasis::Await(watermarks) => {
                                        if watermarks.required(&srec.scope)? > srec.last_seq {
                                            return Err(DomainError::validation(
                                                ValidationReason::NotReady,
                                            )
                                            .into());
                                        }
                                    }
                                }
                                let norm_states = canonicalize_job_states(&query.states);
                                let fp = compute_job_query_fingerprint(&srec.scope, &norm_states);
                                let read_id = new_effective_read_id()?;
                                (
                                    read_id,
                                    srec.last_seq,
                                    fp,
                                    norm_states,
                                    query.limit,
                                    None::<(i64, String)>,
                                )
                            }
                            ReadRequest::Continue { cursor } => {
                                let Some(retained) = job_reads.get(&cursor.effective_read) else {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorStale,
                                    )
                                    .into());
                                };
                                if retained.principal != *auth.principal() {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorScopeMismatch,
                                    )
                                    .into());
                                }
                                let eff = EffectiveRead {
                                    id: retained.id.clone(),
                                    cut: SnapshotCut {
                                        scope: retained.scope.clone(),
                                        generation: ProjectionGeneration::ZERO,
                                        canonical_seq: retained.base_cut,
                                        projected_seq: retained.base_cut,
                                    },
                                    fingerprint: retained.fingerprint,
                                    exact_receipts: ReceiptSet::default(),
                                    overlay: Vec::new(),
                                };
                                cursor.check(&eff)?;
                                if retained.caller_mask != caller_mask
                                    || retained.base_cut != srec.last_seq
                                    || retained.progress_digest
                                        != job_progress_digest(
                                            tx,
                                            &srec.scope.space_id,
                                            caller_mask,
                                            &retained.states,
                                        )
                                        .await?
                                {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorStale,
                                    )
                                    .into());
                                }
                                if cursor.last.cells.len() != 1 {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorScopeMismatch,
                                    )
                                    .into());
                                }
                                let SortCell::Value(ScalarValue::Number(num)) =
                                    &cursor.last.cells[0]
                                else {
                                    return Err(DomainError::validation(
                                        ValidationReason::CursorScopeMismatch,
                                    )
                                    .into());
                                };
                                let last_seq_i64: i64 =
                                    num.as_json().as_i64().ok_or_else(|| {
                                        DomainError::validation(
                                            ValidationReason::CursorScopeMismatch,
                                        )
                                    })?;
                                (
                                    retained.id,
                                    retained.base_cut,
                                    retained.fingerprint,
                                    retained.states,
                                    retained.limit,
                                    Some((last_seq_i64, cursor.last.entity_id.as_str().to_owned())),
                                )
                            }
                        };

                    let fetch_limit = i64::from(limit.get()) + 1;
                    let base_cut_i64 = base_cut.get() as i64;
                    let page_cap = usize::from(limit.get());
                    let mut rows = query_jobs_page_tx(
                        tx,
                        &srec.scope.space_id,
                        base_cut_i64,
                        caller_mask,
                        &states,
                        after_key_opt.as_ref(),
                        fetch_limit,
                    )
                    .await?;
                    let has_more = rows.len() > page_cap;
                    if has_more {
                        rows.truncate(page_cap);
                    }
                    let last_seq_for_cursor = rows.last().map_or(0, |(seq, _)| *seq);
                    let items: Vec<ContentJob> = rows.into_iter().map(|(_, job)| job).collect();

                    let next = if has_more {
                        let last_job = items.last().expect("non-empty page when has_more");
                        if after_key_opt.is_none() {
                            job_reads.register(RetainedJobRead {
                                id: effective_read_id.clone(),
                                scope: srec.scope.clone(),
                                principal: auth.principal().clone(),
                                caller_mask,
                                fingerprint,
                                base_cut,
                                progress_digest: job_progress_digest(
                                    tx,
                                    &srec.scope.space_id,
                                    caller_mask,
                                    &states,
                                )
                                .await?,
                                states,
                                limit,
                                created_at: Instant::now(),
                            });
                        }
                        let seq_num = ExactNumber::from(last_seq_for_cursor);
                        Some(KeysetCursor {
                            version: 1,
                            scope: srec.scope.clone(),
                            fingerprint,
                            effective_read: effective_read_id,
                            generation: ProjectionGeneration::ZERO,
                            base_cut,
                            last: SortTuple {
                                cells: vec![SortCell::Value(ScalarValue::Number(seq_num))],
                                entity_id: last_job.id.clone(),
                            },
                        })
                    } else {
                        None
                    };

                    Ok(CursorPage {
                        items,
                        next,
                        scope: srec.scope,
                        canonical_seq: base_cut,
                        projected_seq: base_cut,
                        incomplete: false,
                        diagnostics: Vec::new(),
                    })
                }
                .await;
                Ok((inner, page_taint))
            })
        })
        .await?;
    boundary.finish_boundary(ctx.auth(), tx_result)
}

const ALL_JOB_STATE_COUNT: usize = 5;

pub(super) fn unique_job_state_strs(states: &[JobState]) -> Vec<&'static str> {
    let mut out = Vec::with_capacity(states.len().min(ALL_JOB_STATE_COUNT));
    for state in states {
        let db = job_state_to_db(*state);
        if !out.contains(&db) {
            out.push(db);
        }
    }
    out
}

pub(super) const SQLITE_JOB_PROGRESS_DIGEST_SQL: &str =
    "SELECT required_classes_mask, progress_version
     FROM space_job_progress_versions
     WHERE space_id = ?1
     ORDER BY required_classes_mask ASC";

pub(super) const PG_JOB_PROGRESS_DIGEST_SQL: &str = "SELECT required_classes_mask, progress_version
     FROM space_job_progress_versions
     WHERE space_id = $1
     ORDER BY required_classes_mask ASC";

const EXPIRED_LEASE_PROBE_LIMIT: usize = 65;

pub(super) const SQLITE_CLAIM_QUEUED_SQL: &str = "SELECT job_id, created_seq FROM content_jobs
     WHERE space_id = ?1 AND state = 'queued'
     ORDER BY created_seq ASC, job_id ASC
     LIMIT 1";

pub(super) const SQLITE_CLAIM_EXPIRED_PROBE_SQL: &str =
    "SELECT job_id, created_seq FROM content_jobs INDEXED BY idx_content_jobs_running_lease
     WHERE space_id = ?1 AND state = 'running'
       AND lease_until_ms IS NOT NULL AND lease_until_ms <= ?2
     ORDER BY lease_until_ms ASC, created_seq ASC, job_id ASC
     LIMIT 65";

pub(super) const SQLITE_CLAIM_EXPIRED_FIFO_SQL: &str =
    "SELECT job_id, created_seq FROM content_jobs INDEXED BY idx_content_jobs_running_created
     WHERE space_id = ?1 AND state = 'running'
       AND lease_until_ms IS NOT NULL AND lease_until_ms <= ?2
       AND created_seq <= ?3
     ORDER BY created_seq ASC, job_id ASC
     LIMIT 1";

pub(super) const PG_CLAIM_QUEUED_SQL: &str = "SELECT job_id, created_seq FROM content_jobs
     WHERE space_id = $1 AND state = 'queued'
     ORDER BY created_seq ASC, job_id COLLATE \"C\" ASC
     LIMIT 1";

pub(super) const PG_CLAIM_EXPIRED_PROBE_SQL: &str = "SELECT job_id, created_seq FROM content_jobs
     WHERE space_id = $1 AND state = 'running'
       AND lease_until_ms IS NOT NULL AND lease_until_ms <= $2
     ORDER BY lease_until_ms ASC, created_seq ASC, job_id COLLATE \"C\" ASC
     LIMIT 65";

pub(super) const PG_CLAIM_EXPIRED_FIFO_SQL: &str = "SELECT job_id, created_seq FROM content_jobs
     WHERE space_id = $1 AND state = 'running'
       AND lease_until_ms IS NOT NULL AND lease_until_ms <= $2
       AND created_seq <= $3
     ORDER BY created_seq ASC, job_id COLLATE \"C\" ASC
     LIMIT 1";

/// Adaptive O(1) FIFO selection across queued jobs and expired running leases:
/// 1. Seek oldest queued job via `idx_content_jobs_queued`.
/// 2. Probe up to `EXPIRED_LEASE_PROBE_LIMIT` (65) expired running jobs via
///    `idx_content_jobs_running_lease` (`O(1)` when 0..64 leases are expired,
///    regardless of how many live running jobs exist).
/// 3. Only if an outage backlog produces >= 65 expired running jobs, seek the
///    oldest expired job in exact `(created_seq, job_id)` FIFO order via
///    `idx_content_jobs_running_created` bounded by `created_seq <= max_seq`
///    (when no earlier queued job caps `max_seq`, this fallback scans earlier
///    still-active running leases linearly until the first expired lease).
pub(super) async fn select_claim_next_job_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    now_ms: i64,
    is_read_probe: bool,
) -> Result<Option<(String, i64)>, PortError> {
    let map_pg = |stage: &'static str, err: sqlx::Error| {
        if is_read_probe {
            crate::runtime::pg_read_error(stage, err)
        } else {
            internal_not_committed(stage, err.to_string())
        }
    };
    let queued: Option<(String, i64)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(SQLITE_CLAIM_QUEUED_SQL)
            .bind(space_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_claim_queued", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(PG_CLAIM_QUEUED_SQL)
            .bind(space_id.as_str())
            .fetch_optional(&mut **conn)
            .await
            .map_err(|err| map_pg("pg_claim_queued", err))?,
    };
    let expired_probe: Vec<(String, i64)> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_as(SQLITE_CLAIM_EXPIRED_PROBE_SQL)
            .bind(space_id.as_str())
            .bind(now_ms)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_claim_expired_probe", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_as(PG_CLAIM_EXPIRED_PROBE_SQL)
            .bind(space_id.as_str())
            .bind(now_ms)
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| map_pg("pg_claim_expired_probe", err))?,
    };
    let expired: Option<(String, i64)> = if expired_probe.len() < EXPIRED_LEASE_PROBE_LIMIT {
        expired_probe
            .into_iter()
            .min_by(|(ja, sa), (jb, sb)| sa.cmp(sb).then_with(|| ja.cmp(jb)))
    } else {
        let max_seq = queued.as_ref().map_or(i64::MAX, |(_, seq)| *seq);
        match tx {
            BackendConn::Sqlite(conn) => sqlx::query_as(SQLITE_CLAIM_EXPIRED_FIFO_SQL)
                .bind(space_id.as_str())
                .bind(now_ms)
                .bind(max_seq)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_claim_expired_fifo", err.to_string())
                })?,
            BackendConn::Postgres(conn) => sqlx::query_as(PG_CLAIM_EXPIRED_FIFO_SQL)
                .bind(space_id.as_str())
                .bind(now_ms)
                .bind(max_seq)
                .fetch_optional(&mut **conn)
                .await
                .map_err(|err| map_pg("pg_claim_expired_fifo", err))?,
        }
    };
    Ok([queued, expired]
        .into_iter()
        .flatten()
        .min_by(|(ja, sa), (jb, sb)| sa.cmp(sb).then_with(|| ja.cmp(jb))))
}

/// Heartbeats can change the visible progress of a running job without a SpaceSeq.
/// Read the O(1) (at most 32 mask buckets) per-Space progress version table and
/// hash only masks satisfied by `caller_mask`, so hidden running jobs never
/// trigger spurious `CursorStale` or linear scans of `content_jobs`.
async fn job_progress_digest(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    caller_mask: i32,
    states: &[JobState],
) -> Result<Option<ContentDigest>, PortError> {
    if !states.is_empty() && !states.contains(&JobState::Running) {
        return Ok(None);
    }
    type ProgressVersionRow = (i32, i64);
    let rows: Vec<ProgressVersionRow> = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_as::<_, ProgressVersionRow>(SQLITE_JOB_PROGRESS_DIGEST_SQL)
                .bind(space_id.as_str())
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| {
                    internal_not_committed("sqlite_job_progress_digest", err.to_string())
                })?
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_as::<_, ProgressVersionRow>(PG_JOB_PROGRESS_DIGEST_SQL)
                .bind(space_id.as_str())
                .fetch_all(&mut **conn)
                .await
                .map_err(|err| crate::runtime::pg_read_error("job_progress_digest", err))?
        }
    };
    let mut hash = blake3::Hasher::new();
    for (mask, version) in rows {
        if (mask & caller_mask) == mask {
            hash.update(&mask.to_be_bytes());
            hash.update(&version.to_be_bytes());
        }
    }
    Ok(Some(ContentDigest::from_bytes(*hash.finalize().as_bytes())))
}

const ALL_DOC_CLASSES_MASK: i32 = 31;

/// Enumerate every 5-bit `required_classes_mask` value satisfied by `caller_mask`.
/// Returns `None` when the caller holds all five document classes so `list_jobs`
/// can use the mask-free indexes directly without a residual bitmask filter.
fn compatible_job_masks(caller_mask: i32) -> Option<Vec<i32>> {
    let effective = caller_mask & ALL_DOC_CLASSES_MASK;
    if effective == ALL_DOC_CLASSES_MASK {
        return None;
    }
    let mut masks = Vec::with_capacity(1usize << effective.count_ones());
    let mut sub = effective;
    loop {
        masks.push(sub);
        if sub == 0 {
            break;
        }
        sub = (sub - 1) & effective;
    }
    Some(masks)
}

fn jobs_page_arms(
    caller_mask: i32,
    state_strs: &[&'static str],
) -> Vec<(Option<&'static str>, Option<i32>)> {
    let states: Vec<Option<&'static str>> =
        if state_strs.is_empty() || state_strs.len() >= ALL_JOB_STATE_COUNT {
            vec![None]
        } else {
            state_strs.iter().copied().map(Some).collect()
        };
    let masks: Vec<Option<i32>> = match compatible_job_masks(caller_mask) {
        None => vec![None],
        Some(submasks) => submasks.into_iter().map(Some).collect(),
    };
    let mut arms = Vec::with_capacity(states.len() * masks.len());
    for state in states {
        for &mask in &masks {
            arms.push((state, mask));
        }
    }
    arms
}

fn push_sqlite_jobs_arm_sql(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    space_id: &str,
    base_cut_i64: i64,
    arm: (Option<&'static str>, Option<i32>),
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
    keys_only: bool,
) {
    let (single_state, exact_mask) = arm;
    if keys_only {
        qb.push("SELECT job_id, created_seq FROM content_jobs WHERE space_id = ");
    } else {
        qb.push(
            "SELECT job_id, job_kind, payload_msgpack, payload_erased_by_purge,
                    state, completed_units, total_units, lease_epoch, artifacts_json, created_seq
             FROM content_jobs
             WHERE space_id = ",
        );
    }
    qb.push_bind(space_id);
    if let Some(state) = single_state {
        qb.push(" AND state = ");
        qb.push_bind(state);
    }
    if let Some(mask) = exact_mask {
        qb.push(" AND required_classes_mask = ");
        qb.push_bind(mask);
    }
    if let Some((after_seq, after_id)) = after_key {
        let bound_seq = base_cut_i64.min(*after_seq);
        qb.push(" AND created_seq <= ");
        qb.push_bind(bound_seq);
        qb.push(" AND (created_seq < ");
        qb.push_bind(*after_seq);
        qb.push(" OR (created_seq = ");
        qb.push_bind(*after_seq);
        qb.push(" AND job_id > ");
        qb.push_bind(after_id.as_str());
        qb.push("))");
    } else {
        qb.push(" AND created_seq <= ");
        qb.push_bind(base_cut_i64);
    }
    qb.push(" ORDER BY created_seq DESC, job_id ASC LIMIT ");
    qb.push_bind(fetch_limit);
}

pub(super) fn push_sqlite_jobs_page_sql(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    space_id: &str,
    base_cut_i64: i64,
    caller_mask: i32,
    state_strs: &[&'static str],
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
) -> bool {
    let arms = jobs_page_arms(caller_mask, state_strs);
    if arms.len() == 1 {
        push_sqlite_jobs_arm_sql(
            qb,
            space_id,
            base_cut_i64,
            arms[0],
            after_key,
            fetch_limit,
            false,
        );
        true
    } else {
        // Project only covering `(job_id, created_seq)` inside each UNION ALL arm so
        // SQLite never copies `payload_msgpack` BLOBs into temp B-trees, then fetch
        // full rows by PK for at most `fetch_limit` winners.
        qb.push(
            "SELECT cj.job_id, cj.job_kind, cj.payload_msgpack, cj.payload_erased_by_purge,
                    cj.state, cj.completed_units, cj.total_units, cj.lease_epoch,
                    cj.artifacts_json, cj.created_seq
             FROM (
                 SELECT job_id, created_seq FROM (",
        );
        for (idx, arm) in arms.into_iter().enumerate() {
            if idx > 0 {
                qb.push(" UNION ALL ");
            }
            qb.push("SELECT * FROM (");
            push_sqlite_jobs_arm_sql(
                qb,
                space_id,
                base_cut_i64,
                arm,
                after_key,
                fetch_limit,
                true,
            );
            qb.push(")");
        }
        qb.push(") ORDER BY created_seq DESC, job_id ASC LIMIT ");
        qb.push_bind(fetch_limit);
        qb.push(") AS winners CROSS JOIN content_jobs cj ON cj.space_id = ");
        qb.push_bind(space_id);
        qb.push(
            " AND cj.job_id = winners.job_id ORDER BY winners.created_seq DESC, winners.job_id ASC",
        );
        false
    }
}

fn push_pg_jobs_arm_sql(
    qb: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    space_id: &str,
    base_cut_i64: i64,
    arm: (Option<&'static str>, Option<i32>),
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
    keys_only: bool,
) {
    let (single_state, exact_mask) = arm;
    if keys_only {
        qb.push("SELECT job_id, created_seq FROM content_jobs WHERE space_id = ");
    } else {
        qb.push(
            "SELECT job_id, job_kind, payload_msgpack, payload_erased_by_purge::BIGINT AS pe,
                    state, completed_units, total_units, lease_epoch, artifacts_json, created_seq
             FROM content_jobs
             WHERE space_id = ",
        );
    }
    qb.push_bind(space_id);
    if let Some(state) = single_state {
        qb.push(" AND state = ");
        qb.push_bind(state);
    }
    if let Some(mask) = exact_mask {
        qb.push(" AND required_classes_mask = ");
        qb.push_bind(mask);
    }
    if let Some((after_seq, after_id)) = after_key {
        let bound_seq = base_cut_i64.min(*after_seq);
        qb.push(" AND created_seq <= ");
        qb.push_bind(bound_seq);
        qb.push(" AND (created_seq < ");
        qb.push_bind(*after_seq);
        qb.push(" OR (created_seq = ");
        qb.push_bind(*after_seq);
        qb.push(" AND job_id COLLATE \"C\" > ");
        qb.push_bind(after_id.as_str());
        qb.push("))");
    } else {
        qb.push(" AND created_seq <= ");
        qb.push_bind(base_cut_i64);
    }
    qb.push(" ORDER BY created_seq DESC, job_id COLLATE \"C\" ASC LIMIT ");
    qb.push_bind(fetch_limit);
}

pub(super) fn push_pg_jobs_page_sql(
    qb: &mut sqlx::QueryBuilder<sqlx::Postgres>,
    space_id: &str,
    base_cut_i64: i64,
    caller_mask: i32,
    state_strs: &[&'static str],
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
) -> bool {
    let arms = jobs_page_arms(caller_mask, state_strs);
    if arms.len() == 1 {
        push_pg_jobs_arm_sql(
            qb,
            space_id,
            base_cut_i64,
            arms[0],
            after_key,
            fetch_limit,
            false,
        );
        true
    } else {
        // Project only covering `(job_id, created_seq)` inside each UNION ALL arm so
        // PostgreSQL uses Index Only Scans without fetching heap/TOAST BLOBs for
        // discarded rows, materialize the `<= fetch_limit` winners, and drive a
        // LATERAL PK lookup per winner so PG never swaps `content_jobs` to the outer side.
        qb.push(
            "WITH winners AS MATERIALIZED (
                 SELECT job_id, created_seq FROM (",
        );
        for (idx, arm) in arms.into_iter().enumerate() {
            if idx > 0 {
                qb.push(" UNION ALL ");
            }
            qb.push("(");
            push_pg_jobs_arm_sql(
                qb,
                space_id,
                base_cut_i64,
                arm,
                after_key,
                fetch_limit,
                true,
            );
            qb.push(")");
        }
        qb.push(") AS filtered_jobs ORDER BY created_seq DESC, job_id COLLATE \"C\" ASC LIMIT ");
        qb.push_bind(fetch_limit);
        qb.push(
            ") SELECT cj.job_id, cj.job_kind, cj.payload_msgpack,
                     cj.payload_erased_by_purge::BIGINT AS pe,
                     cj.state, cj.completed_units, cj.total_units, cj.lease_epoch,
                     cj.artifacts_json, cj.created_seq
              FROM winners w
              JOIN LATERAL (
                  SELECT cj.job_id, cj.job_kind, cj.payload_msgpack,
                         cj.payload_erased_by_purge, cj.state, cj.completed_units,
                         cj.total_units, cj.lease_epoch, cj.artifacts_json, cj.created_seq
                  FROM content_jobs cj
                  WHERE cj.space_id = ",
        );
        qb.push_bind(space_id);
        qb.push(
            " AND cj.job_id = w.job_id
                  LIMIT 1
              ) cj ON TRUE
              ORDER BY w.created_seq DESC, w.job_id COLLATE \"C\" ASC",
        );
        false
    }
}

async fn query_jobs_page_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    base_cut_i64: i64,
    caller_mask: i32,
    states: &[JobState],
    after_key: Option<&(i64, String)>,
    fetch_limit: i64,
) -> Result<Vec<(i64, ContentJob)>, PortError> {
    let state_strs = unique_job_state_strs(states);

    type RawJob = (
        String,
        String,
        Option<Vec<u8>>,
        i64,
        String,
        i64,
        Option<i64>,
        i64,
        String,
        i64,
    );
    macro_rules! read {
        ($conn:expr, $dialect:ty, $build:ident) => {{
            let mut qb = sqlx::QueryBuilder::<$dialect>::new("");
            let persistent = $build(
                &mut qb,
                space_id.as_str(),
                base_cut_i64,
                caller_mask,
                &state_strs,
                after_key,
                fetch_limit,
            );
            qb.build_query_as::<RawJob>()
                .persistent(persistent)
                .fetch_all(&mut **$conn)
                .await
        }};
    }
    let rows = match tx {
        BackendConn::Sqlite(conn) => read!(conn, sqlx::Sqlite, push_sqlite_jobs_page_sql)
            .map_err(|err| internal_not_committed("sqlite_list_jobs", err.to_string()))?,
        BackendConn::Postgres(conn) => read!(conn, sqlx::Postgres, push_pg_jobs_page_sql)
            .map_err(|err| crate::runtime::pg_read_error("pg_list_jobs", err))?,
    };
    let mut out = Vec::with_capacity(rows.len());
    for (jid, jk, pmsg, pe, st, comp, tot, le, art, cseq) in rows {
        let job = decode_content_job_row(jid, jk, pmsg, pe, st, comp, tot, le, art)?;
        out.push((cseq, job));
    }
    Ok(out)
}

async fn load_job_owner_notes_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    job_id: &JobId,
) -> Result<Vec<NoteId>, PortError> {
    let raw: Vec<String> = match tx {
        BackendConn::Sqlite(conn) => {
            let rows = sqlx::query(
                "SELECT note_id FROM payload_owners
                 WHERE space_id = ? AND payload_kind = 'content_job' AND payload_id = ?",
            )
            .bind(space_id.as_str())
            .bind(job_id.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("sqlite_load_job_owners", err.to_string()))?;
            rows.into_iter().map(|r| r.get("note_id")).collect()
        }
        BackendConn::Postgres(conn) => {
            let rows = sqlx::query(
                "SELECT note_id FROM payload_owners
                 WHERE space_id = $1 AND payload_kind = 'content_job' AND payload_id = $2",
            )
            .bind(space_id.as_str())
            .bind(job_id.as_str())
            .fetch_all(&mut **conn)
            .await
            .map_err(|err| internal_not_committed("pg_load_job_owners", err.to_string()))?;
            rows.into_iter().map(|r| r.get("note_id")).collect()
        }
    };
    let mut notes = Vec::with_capacity(raw.len());
    for s in raw {
        if let Ok(nid) = NoteId::parse(&s) {
            notes.push(nid);
        }
    }
    Ok(notes)
}

pub(super) async fn cancel_job_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<CancelJob>,
) -> Result<Committed<ContentJob>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "cancel_job");
    validate_mutation_identity(&ctx, &request.identity)?;
    crate::domain::common::require_empty_preconditions(&request.preconditions)?;
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let fp = format!(
        "job={};expected_lease={}",
        request.input.job.as_str(),
        request.input.expected_lease.get()
    );
    let idemp = derive_command_identity_spec(&ctx, &request.identity, "cancel_job", fp.as_bytes())
        .for_job(ctx.auth(), Some(&request.input.job), &[], None);

    let scope = space_rec.scope.clone();
    let active_epoch = space_rec.active_epoch;
    let auth = ctx.auth().clone();
    let input = request.input;

    let intent = PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: Some(idemp),
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope.space_id).await?;
                authorize_job_write_on_space(&auth, &live_space.space, None)?;

                let Some(loaded) = load_job_row_opt_tx(tx, &scope.space_id, &input.job).await?
                else {
                    return Err(DomainError::ResourceNotFound.into());
                };

                let taint = authorize_job_row_access(&live_space.space, &auth, &loaded)?;
                item_ctx.record_delivery_taint(auth.clone(), taint);
                let mut cur_job = loaded.job;
                authorize_job_write_on_space(&auth, &live_space.space, Some(&cur_job.kind))?;

                if cur_job.lease != input.expected_lease {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                if !matches!(cur_job.state, JobState::Queued | JobState::Running) {
                    return Err(DomainError::validation(ValidationReason::InvalidState).into());
                }

                let new_lease = cur_job.lease.checked_next()?;
                let seq = item_ctx.alloc_next_seq()?;
                let rev_id = new_revision_id()?;
                let seq_i64 = seq.get() as i64;
                let lease_i64 = new_lease.get() as i64;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = 'cancelled',
                                 lease_owner = NULL,
                                 lease_until_ms = NULL,
                                 claim_space_epoch = NULL,
                                 import_plan_digest = NULL,
                                 import_plan_msgpack = NULL,
                                 lease_epoch = ?,
                                 updated_seq = ?
                             WHERE space_id = ? AND job_id = ?",
                        )
                        .bind(lease_i64)
                        .bind(seq_i64)
                        .bind(scope.space_id.as_str())
                        .bind(input.job.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_cancel_job", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE content_jobs
                             SET state = 'cancelled',
                                 lease_owner = NULL,
                                 lease_until_ms = NULL,
                                 claim_space_epoch = NULL,
                                 import_plan_digest = NULL,
                                 import_plan_msgpack = NULL,
                                 lease_epoch = $1,
                                 updated_seq = $2
                             WHERE space_id = $3 AND job_id = $4",
                        )
                        .bind(lease_i64)
                        .bind(seq_i64)
                        .bind(scope.space_id.as_str())
                        .bind(input.job.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_cancel_job", err.to_string()))?;
                    }
                }

                if matches!(cur_job.kind, ContentJobKind::Import { .. }) {
                    archive_import::release_import_source_tx(tx, &scope, &input.job).await?;
                }
                cur_job.state = JobState::Cancelled;
                cur_job.lease = new_lease;

                let owner_notes = load_job_owner_notes_tx(tx, &scope.space_id, &input.job).await?;
                let receipt = MutationReceiptToken::new(scope.clone(), seq)?;
                let full_resp = StoredCommittedJobV1 {
                    value: (&cur_job).into(),
                    receipt: receipt.clone(),
                };
                let full_bytes = CanonicalStore::encode_command_outcome(&full_resp)?;
                let (detail_blob, sanitized_blob) = if !owner_notes.is_empty() {
                    let mut san_job = cur_job.clone();
                    if matches!(san_job.kind, ContentJobKind::Export { .. }) {
                        san_job.kind = sanitize_erased_job_kind("export")?;
                        san_job.artifacts.clear();
                    }
                    let san_resp = StoredCommittedJobV1 {
                        value: (&san_job).into(),
                        receipt,
                    };
                    (
                        Some(full_bytes.clone()),
                        CanonicalStore::encode_command_outcome(&san_resp)?,
                    )
                } else {
                    (None, full_bytes.clone())
                };

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope,
                    range,
                    "cancel_job",
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::UnknownEffect,
                    },
                    Vec::new(),
                )?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "cancel_job".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "job".to_owned(),
                        entity_id: input.job.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id,
                        lifecycle: Lifecycle::Active,
                        doc_class: None,
                        folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: detail_blob,
                    receipt_sanitized_blob: sanitized_blob,
                    receipt_owner_note_ids: owner_notes,
                    response_bytes: full_bytes,
                    receipt_only: false,
                })
            })
        }),
    };

    let (stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedJobV1>(store, &ctx.budget, intent)
        .await?;
    Ok(stored.into_committed(replayed))
}
