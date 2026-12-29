use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PendingTaint, ResourceFacts, SpaceLifecycle},
    classes::{ClassEgressFence, ClassifiedDocument, ClassifiedMetadata, DocClass},
    document::charge_metadata,
    error::{Diagnostic, PortError, ValidationReason},
    ids::{
        BodyIdentity, ContentDigest, HeaderIdentity, LeaseEpoch, LineageEpoch, NoteId, RevisionId,
        SpaceId, SpaceSeq,
    },
    model::{FolderRef, Lifecycle, NoteRef, SnapshotCut},
    patch::{CarrierEditOrigin, CarrierPatchPlan, HeaderMutation},
    ports::{
        AbilityScope, AcceptBatch, BatchItem, BatchResult, Committed, ConfirmedChatStep,
        ConfirmedEffectKind, CreateNote, CreateNoteAt, DeleteDisposition, DeleteNote, EditNote,
        ExternalObservation, ExternalObservationResult, FilenamePin, GetNote, InterceptedMutation,
        InterceptedOutcome, InterceptedPayload, InterceptionResult, Link, LinkBatch, LinkTarget,
        MemorySlotBinding, MemoryTarget, MoveNote, MoveNoteTo, Mutation, NoteCard,
        NoteMetadataSnapshot, NotePlacement, NotePlacementReplayProof, NoteRevision, NoteSnapshot,
        ObservedContent, Preconditions, RenameNote, ResolvedMemoryTarget, SpaceContext,
    },
    query::{FieldObservation, FieldValue},
    receipt::{CausalBasis, CommandIdentity, MutationReceiptToken},
    span::ByteSpan,
    value::YamlValue,
};
use notarium_syntax::{frontmatter::FieldEdit, markdown::card_preview};

use crate::{
    CanonicalStore,
    blobs::{
        BlobCodecTag, BlobOwnerKind, BlobReferenceClaim, PreparedBlobSource,
        activate_and_bind_blob_ref_tx, bind_existing_active_blob_ref_tx,
    },
    catalog::{
        abilities::{check_ability_scope, check_created_ability_directory_tx},
        memory::{authorized_slot, slot_binding},
    },
    changes::{
        ChangedNoteSummaryV1, EffectBodyV1, StoredAwaitReasonV1, build_effect_payload_draft,
    },
    codec::{
        NoteRevisionMetadata, RevisionMetadataEnvelope, RevisionMetadataPayload, doc_class_to_db,
        encode_schema_descriptor, encode_timestamp_parts, evaluate_fields_with_schema,
        internal_not_committed, lifecycle_to_db, new_prefixed_hex_id, new_revision_id,
        normalize_slug_key, normalize_title_key, now_utc_timestamp, unavailable_retryable,
    },
    domain::common::{
        CommandDeadline, FolderAncestryCache, NoteHeadRow, SpaceSchemaRevision,
        StoredCommittedNotePlacementV1, StoredCommittedNoteRevV1, StoredCommittedSchemaRevV1,
        StoredExternalObsReceiptV1, UpdateSpaceSchema, build_resource_facts_tx,
        check_collab_preconditions_tx, derive_command_identity_spec,
        enforce_abilities_folder_note_cap_tx, extract_agent_run_from_auth, insert_note_alias_tx,
        is_note_room_active_tx, load_current_space_schema_tx, load_folder_ancestry_tx,
        load_note_head_row_opt_tx, load_note_head_row_tx, note_rank_version_digest,
        upsert_agent_run_head_tx, validate_mutation_identity,
    },
    runtime::{
        insert_revision_row, is_note_purge_fenced_tx, load_space_record,
        read_immutable_revision_tx, validate_snapshot_cutoff_tx,
    },
    sql_exec::{BackendConn, on_backend},
    vault::{VaultWrite, upsert_observation_tx},
    writer::{BatchEventDraft, ItemCommitArtifacts, PreparedWriteIntent},
};

#[derive(Clone, Debug)]
pub(crate) struct PreparedCarrierInfo {
    pub raw_fields: Option<BTreeMap<String, YamlValue>>,
    pub diagnostics: Vec<Diagnostic>,
    pub title: String,
    pub title_fold: String,
    pub byte_size: u64,
    pub prepared_blob: PreparedBlobSource,
}

pub(crate) type EvaluatedFields = BTreeMap<String, FieldObservation<FieldValue>>;

/// Canonical carrier and CRDT snapshot prepared by the actor owning this room lease.
#[derive(Clone)]
pub struct RoomCommandSettlement {
    pub owner_id: String,
    pub expected_lease: LeaseEpoch,
    pub expected_lineage: LineageEpoch,
    pub expected_base_rev: RevisionId,
    pub final_carrier: String,
    pub yrs_snapshot: Vec<u8>,
    pub compacted_through_update_seq: Option<u64>,
}

pub(super) struct PreparedRoomCommand {
    pub space: crate::SpaceRecord,
    pub head: NoteHeadRow,
    pub base_carrier: String,
    pub final_carrier: String,
    pub transition: crate::peers::RoomCarrierTransition,
}

pub(super) async fn prepare_room_command_or_replay<
    T: serde::de::DeserializeOwned + Send + 'static,
>(
    store: &CanonicalStore,
    ctx: &mut SpaceContext,
    deadline: CommandDeadline,
    note: &NoteId,
    settlement: RoomCommandSettlement,
    idemp: &crate::writer::CommandIdentitySpec,
) -> Result<PreflightOrReplay<T, PreparedRoomCommand>, PortError> {
    let transition = crate::peers::RoomCarrierTransition::for_room_command(
        settlement.owner_id,
        settlement.expected_lease,
        settlement.expected_lineage,
        settlement.yrs_snapshot,
        settlement.compacted_through_update_seq,
    );
    let preflight = transition.preflight_check();
    let scope_pf = ctx.scope().clone();
    let auth_pf = ctx.auth().clone();
    let note_pf = note.clone();
    let expected_base = settlement.expected_base_rev;
    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    let (space, head) = match deadline
        .prepare(&ctx.budget, || {
            preflight_or_replay_tx::<T, _, _>(store, ctx, idemp, move |tx, live_space| {
                Box::pin(async move {
                    preflight
                        .check_before_staging_writer_tx(
                            tx,
                            live_space,
                            &scope_pf,
                            &note_pf,
                            &auth_pf,
                            Some(&expected_base),
                        )
                        .await
                })
            })
        })
        .await?
    {
        PreflightOrReplay::Replayed(replayed) => {
            return Ok(PreflightOrReplay::Replayed(replayed));
        }
        PreflightOrReplay::Proceed(pair) => pair,
    };
    if head.doc_class != DocClass::UserDoc {
        return Err(DomainError::validation(ValidationReason::ClassMismatch).into());
    }
    let digest = head.content_digest.ok_or_else(|| {
        internal_not_committed(
            "room_missing_digest",
            "active room note lacks content_blake3",
        )
    })?;
    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    let bytes = deadline
        .prepare(&ctx.budget, || {
            store.read_verified_blob_with_budget(&space.scope, digest, Some(&ctx.budget))
        })
        .await?;
    let base_carrier = String::from_utf8(bytes).map_err(|_| {
        internal_not_committed(
            "room_corrupt_utf8",
            "active room carrier is not valid UTF-8",
        )
    })?;
    Ok(PreflightOrReplay::Proceed(PreparedRoomCommand {
        space,
        head,
        base_carrier,
        final_carrier: settlement.final_carrier,
        transition,
    }))
}

impl PreparedRoomCommand {
    pub async fn stage_carrier(
        &self,
        store: &CanonicalStore,
        ctx: &SpaceContext,
        deadline: CommandDeadline,
    ) -> Result<(PreparedCarrierInfo, crate::blobs::StagedBlobTicket), PortError> {
        let header = enforce_room_frontmatter_unchanged_with_header(
            &self.base_carrier,
            &self.final_carrier,
            self.head.doc_class,
        )?;
        let info = analyze_and_prepare_carrier_async(
            deadline,
            &ctx.budget,
            &self.final_carrier,
            self.head.doc_class,
            &self.head.slug,
            store.blob_codec(),
            header,
        )
        .await?;
        let ticket = deadline
            .prepare(&ctx.budget, || {
                store.stage_blob_for_batch(
                    &self.space.scope,
                    self.space.active_epoch,
                    &info.prepared_blob,
                    ctx.canonical_effect(),
                )
            })
            .await?;
        Ok((info, ticket))
    }
}

impl CanonicalStore {
    pub fn derive_carrier_identities(revision: &RevisionId) -> (BodyIdentity, HeaderIdentity) {
        derive_body_header_identities(revision)
    }

    /// Commit the original edit and its complete room state in the same writer transaction.
    pub async fn commit_intercepted_edit_note(
        &self,
        mut ctx: SpaceContext,
        identity: CommandIdentity,
        preconditions: Preconditions,
        input: EditNote,
        settlement: RoomCommandSettlement,
    ) -> Result<Committed<NoteRevision>, PortError> {
        let deadline = CommandDeadline::start(&ctx.budget, "edit_room");
        let active_op = self.enter_write_op(&ctx.scope().space_id)?;
        super::common::validate_confirmable_mutation_identity(&ctx, &identity)?;
        let idemp = edit_note_identity(&ctx, &identity, &input, &preconditions);
        let work = match prepare_room_command_or_replay::<StoredCommittedNoteRevV1>(
            self,
            &mut ctx,
            deadline,
            &input.note,
            settlement,
            &idemp,
        )
        .await?
        {
            PreflightOrReplay::Replayed(replayed) => return Ok(replayed.into_committed(true)),
            PreflightOrReplay::Proceed(work) => work,
        };
        let (info, ticket) = work.stage_carrier(self, &ctx, deadline).await?;
        let intent = build_carrier_replacement_intent(
            self,
            &work.space.scope,
            work.space.active_epoch,
            Some(idemp),
            "edit_note",
            ctx.auth().clone(),
            identity,
            preconditions,
            input.note,
            work.head.head_rev_id,
            CarrierReplacement::Edit,
            info,
            ticket,
            Some(CarrierRoomWrite::Accepted(work.transition)),
        );
        let (stored, replayed) = self
            .submit_write_command_until_with_replay::<StoredCommittedNoteRevV1>(
                &ctx.budget,
                deadline.at,
                intent,
                Some(active_op),
            )
            .await?;
        Ok(stored.into_committed(replayed))
    }
}

pub(crate) fn revision_fields(bytes: &[u8]) -> Result<EvaluatedFields, PortError> {
    match RevisionMetadataEnvelope::decode(bytes)?.payload {
        RevisionMetadataPayload::Note(note) => Ok(note.evaluated_fields),
        _ => Err(internal_not_committed(
            "invalid_note_revision",
            "expected note fields",
        )),
    }
}

pub(crate) fn changed_note_fields(
    previous: &EvaluatedFields,
    current: &EvaluatedFields,
) -> EvaluatedFields {
    let mut changes = EvaluatedFields::new();
    for (key, value) in current {
        if previous.get(key).unwrap_or(&FieldObservation::Absent) != value {
            changes.insert(key.clone(), value.clone());
        }
    }
    for (key, value) in previous {
        if *value != FieldObservation::Absent && !current.contains_key(key) {
            changes.insert(key.clone(), FieldObservation::Absent);
        }
    }
    changes
}

pub(crate) async fn changed_revision_fields_tx(
    tx: &mut BackendConn<'_>,
    scope: &notarium_core::model::HistoryScope,
    previous_rev: &RevisionId,
    current: &EvaluatedFields,
) -> Result<EvaluatedFields, PortError> {
    let bytes = load_revision_metadata_tx(tx, scope, previous_rev).await?;
    Ok(changed_note_fields(&revision_fields(&bytes)?, current))
}

async fn load_revision_metadata_tx(
    tx: &mut BackendConn<'_>,
    scope: &notarium_core::model::HistoryScope,
    revision: &RevisionId,
) -> Result<Vec<u8>, PortError> {
    load_revision_metadata_opt_tx(tx, scope, revision)
        .await?
        .ok_or_else(|| {
            internal_not_committed("read_revision_metadata", "missing previous revision")
        })
}

pub(super) async fn load_revision_metadata_opt_tx(
    tx: &mut BackendConn<'_>,
    scope: &notarium_core::model::HistoryScope,
    revision: &RevisionId,
) -> Result<Option<Vec<u8>>, PortError> {
    match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar(
                "SELECT metadata_msgpack FROM revisions WHERE space_id = ? AND rev_id = ?",
            )
            .bind(scope.space_id.as_str())
            .bind(revision.as_str())
            .fetch_optional(&mut **conn)
            .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar(
                "SELECT metadata_msgpack FROM revisions WHERE space_id = $1 AND rev_id = $2",
            )
            .bind(scope.space_id.as_str())
            .bind(revision.as_str())
            .fetch_optional(&mut **conn)
            .await
        }
    }
    .map_err(|e| crate::runtime::pg_read_error("read_revision_metadata", e))
}

pub(crate) async fn analyze_and_prepare_carrier_async(
    deadline: CommandDeadline,
    budget: &notarium_core::ports::CallBudget,
    carrier: &str,
    class: DocClass,
    slug: &str,
    codec: BlobCodecTag,
    preparsed_hdr: Option<PreparsedHeaderTuple>,
) -> Result<PreparedCarrierInfo, PortError> {
    const ASYNC_CARRIER_THRESHOLD_BYTES: usize = 64 * 1024;
    if carrier.len() <= ASYNC_CARRIER_THRESHOLD_BYTES {
        deadline.remaining(budget)?;
        return analyze_carrier_metadata(carrier, class, slug, preparsed_hdr, || {
            PreparedBlobSource::prepare(carrier.as_bytes(), codec)
        });
    }
    deadline
        .prepare(budget, || async {
            let permit = crate::runtime::import_blocking_permit().await?;
            let carrier = carrier.to_owned();
            let slug = slug.to_owned();
            // Dropping the wait aborts work still queued in the blocking pool.
            let mut task = tokio::task::JoinSet::new();
            task.spawn_blocking(move || {
                let _permit = permit;
                analyze_carrier_metadata(&carrier, class, &slug, preparsed_hdr, || {
                    PreparedBlobSource::prepare(carrier.as_bytes(), codec)
                })
            });
            task.join_next()
                .await
                .expect("one carrier preparation task")
                .map_err(|err| internal_not_committed("carrier_prepare_join", err.to_string()))?
        })
        .await
}

fn analyze_carrier_metadata(
    carrier: &str,
    class: DocClass,
    slug: &str,
    preparsed_hdr: Option<PreparsedHeaderTuple>,
    prepared: impl FnOnce() -> Result<PreparedBlobSource, PortError>,
) -> Result<PreparedCarrierInfo, PortError> {
    let (raw_fields, diagnostics, headings) = if class == DocClass::EncryptedNote {
        notarium_syntax::encrypted::validate_for_write(carrier)?;
        (None, Vec::new(), Vec::new())
    } else if let Some((fields, diag_opt, body_start)) = preparsed_hdr
        && let Ok(body_span) = ByteSpan::new(body_start, carrier.len())
    {
        let md = notarium_syntax::markdown::analyze(carrier, body_span)?;
        let diags = diag_opt
            .map(|reason| Diagnostic {
                reason,
                location: None,
            })
            .into_iter()
            .collect();
        (fields, diags, md.headings)
    } else {
        let header = notarium_syntax::frontmatter::analyze(carrier, class)?;
        let md = notarium_syntax::markdown::analyze(carrier, header.carrier.body)?;
        let diags = header
            .diagnostic
            .map(|reason| Diagnostic {
                reason,
                location: None,
            })
            .into_iter()
            .collect();
        (header.fields, diags, md.headings)
    };
    notarium_syntax::frontmatter::validate_field_budget(raw_fields.as_ref())?;
    // Encrypted carriers have no parsed fields or headings and use their slug.
    let title = notarium_syntax::markdown::note_title(raw_fields.as_ref(), &headings)?
        .unwrap_or(slug)
        .to_owned();
    let title_fold = normalize_title_key(&title);
    let prepared_blob = prepared()?;
    Ok(PreparedCarrierInfo {
        raw_fields,
        diagnostics,
        title,
        title_fold,
        byte_size: carrier.len() as u64,
        prepared_blob,
    })
}

fn derive_body_header_identities(rev: &RevisionId) -> (BodyIdentity, HeaderIdentity) {
    let h_body = blake3::hash(format!("body:{}", rev.as_str()).as_bytes());
    let h_hdr = blake3::hash(format!("hdr:{}", rev.as_str()).as_bytes());
    let mut b_arr = [0u8; 16];
    let mut h_arr = [0u8; 16];
    b_arr.copy_from_slice(&h_body.as_bytes()[..16]);
    h_arr.copy_from_slice(&h_hdr.as_bytes()[..16]);
    (
        BodyIdentity::from_bytes(b_arr),
        HeaderIdentity::from_bytes(h_arr),
    )
}

fn build_collab_edit_payload(
    _note: &NoteId,
    before_carrier: &str,
    after_carrier: &str,
    plan: &CarrierPatchPlan,
    class: DocClass,
    base_rev: &RevisionId,
) -> Result<(notarium_core::patch::BodyPatchPlan, HeaderMutation), PortError> {
    let (body_id, hdr_id) = derive_body_header_identities(base_rev);
    let body_plan = notarium_syntax::patch::body_plan(before_carrier, plan, body_id)?;
    let has_header_edit = plan
        .edits
        .iter()
        .any(|e| e.origin == CarrierEditOrigin::Header);
    let header_mut = if !has_header_edit || class == DocClass::EncryptedNote {
        HeaderMutation::Preserve
    } else {
        collab_raw_header(before_carrier, after_carrier, class, hdr_id)?
    };
    Ok((body_plan, header_mut))
}

fn collab_raw_header(
    before: &str,
    after: &str,
    class: DocClass,
    identity: HeaderIdentity,
) -> Result<HeaderMutation, PortError> {
    Ok(
        match notarium_syntax::live::raw_header_plan_between(before, after, class, identity)? {
            Some(plan) => HeaderMutation::RawHeader(plan),
            None => HeaderMutation::Preserve,
        },
    )
}

fn create_note_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    input: &CreateNote,
    expected_scope: Option<&AbilityScope>,
    root: &notarium_core::ids::FolderId,
    digest: ContentDigest,
) -> crate::writer::CommandIdentitySpec {
    let parent = input
        .parent
        .as_ref()
        .filter(|id| *id != root)
        .map_or("", |id| id.as_str());
    let mut hash = blake3::Hasher::new();
    for part in [
        input.note.as_str(),
        parent,
        &input.slug,
        doc_class_to_db(input.class),
    ] {
        hash.update(part.as_bytes());
        hash.update(&[0]);
    }
    hash.update(digest.as_bytes());
    if input.folder_page {
        hash.update(b"folder-page");
    }
    derive_command_identity_spec(ctx, identity, "create_note", hash.finalize().as_bytes())
        .with_ability_scope(expected_scope)
        .with_confirmed_chat_step(ctx, "create_note")
        .for_create(ctx.auth(), &input.note, input.parent.as_ref(), input.class)
}

fn create_note_at_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    input: &CreateNoteAt,
    expected_scope: Option<&AbilityScope>,
    resolved: &super::folder_paths::ResolvedNoteDestination,
    root: &notarium_core::ids::FolderId,
    digest: ContentDigest,
) -> crate::writer::CommandIdentitySpec {
    create_note_at_fields_identity(
        ctx,
        identity,
        &input.note,
        &input.slug,
        input.class,
        input.folder_page,
        expected_scope,
        resolved,
        root,
        digest,
    )
}

#[allow(clippy::too_many_arguments)]
fn create_note_at_fields_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    note: &NoteId,
    slug: &str,
    class: DocClass,
    folder_page: bool,
    expected_scope: Option<&AbilityScope>,
    resolved: &super::folder_paths::ResolvedNoteDestination,
    root: &notarium_core::ids::FolderId,
    digest: ContentDigest,
) -> crate::writer::CommandIdentitySpec {
    let base_opt = resolved.base_option(root);
    let mut hash = blake3::Hasher::new();
    hash.update(b"create_note_at\0");
    match resolved {
        super::folder_paths::ResolvedNoteDestination::Existing(_) => {
            hash.update(b"existing\0");
        }
        super::folder_paths::ResolvedNoteDestination::EnsureSuffix { suffix, .. } => {
            hash.update(b"ensure_suffix\0");
            hash.update(suffix.as_bytes());
            hash.update(&[0]);
        }
    }
    let base = base_opt.as_ref().map_or("", |id| id.as_str());
    for part in [note.as_str(), base, slug, doc_class_to_db(class)] {
        hash.update(part.as_bytes());
        hash.update(&[0]);
    }
    hash.update(digest.as_bytes());
    if folder_page {
        hash.update(b"folder-page");
    }
    let unbound =
        derive_command_identity_spec(ctx, identity, "create_note", hash.finalize().as_bytes())
            .with_ability_scope(expected_scope)
            .with_confirmed_chat_step(ctx, "create_note");
    match resolved {
        super::folder_paths::ResolvedNoteDestination::Existing(_) => unbound.for_create_at(
            ctx.auth(),
            note,
            Some(base_opt.as_ref().unwrap_or(root)),
            class,
        ),
        super::folder_paths::ResolvedNoteDestination::EnsureSuffix { .. } => {
            unbound.for_create_at(ctx.auth(), note, None, class)
        }
    }
}

fn edit_note_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    input: &EditNote,
    preconditions: &Preconditions,
) -> crate::writer::CommandIdentitySpec {
    edit_identity(
        ctx,
        identity,
        preconditions,
        &input.note,
        notarium_syntax::patch::plan_digest(&input.plan),
    )
}

fn edit_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    preconditions: &Preconditions,
    note: &NoteId,
    plan: ContentDigest,
) -> crate::writer::CommandIdentitySpec {
    let mut hash = blake3::Hasher::new();
    hash.update(note.as_str().as_bytes());
    hash.update(plan.as_bytes());
    derive_command_identity_spec(ctx, identity, "edit_note", hash.finalize().as_bytes())
        .with_preconditions(preconditions)
        .with_confirmed_chat_step(ctx, "edit_note")
        .for_note(ctx.auth(), note)
}

fn rename_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    preconditions: &Preconditions,
    note: &NoteId,
    slug: &str,
    title: Option<&str>,
    plan: Option<ContentDigest>,
) -> crate::writer::CommandIdentitySpec {
    let fp = format!(
        "note={}\0slug={slug}\0title={}",
        note.as_str(),
        title.unwrap_or("<none>")
    );
    derive_command_identity_spec(ctx, identity, "rename_note", fp.as_bytes())
        .with_preconditions(preconditions)
        .with_rename_title(title)
        .with_rename_plan_hash(plan.as_ref().map(ContentDigest::as_bytes))
        .with_confirmed_chat_step(ctx, "rename_note")
        .for_note(ctx.auth(), note)
}

/// Check the exact command and its current authority without opening an
/// earlier project to recover the old carrier or file name.
pub(super) async fn replay_note_write_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<notarium_core::ports::NoteWriteProof>,
) -> Result<Option<Committed<NoteRevision>>, PortError> {
    use notarium_core::ports::NoteWriteProof;
    let pre = &request.preconditions;
    let deadline = CommandDeadline::start(&ctx.budget, "replay_note_write");
    match request.input {
        NoteWriteProof::Edit { note, plan_digest } => {
            super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
            let identity = edit_identity(&ctx, &request.identity, pre, &note, plan_digest);
            let receipt =
                replay_command::<StoredCommittedNoteRevV1>(store, &ctx, deadline, &identity)
                    .await?;
            Ok(receipt.map(|stored| stored.into_committed(true)))
        }
        NoteWriteProof::Rename {
            note,
            slug,
            title,
            plan_digest,
        } => {
            super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
            super::common::reject_schema_precondition(pre)?;
            let identity = rename_identity(
                &ctx,
                &request.identity,
                pre,
                &note,
                &slug,
                title.as_deref(),
                plan_digest,
            );
            let receipt =
                replay_command::<StoredCommittedNoteRevV1>(store, &ctx, deadline, &identity)
                    .await?;
            Ok(receipt.map(|stored| stored.into_committed(true)))
        }
        NoteWriteProof::Move {
            note,
            destination,
            slug_digest,
        } => {
            let proof = NotePlacementReplayProof::Move {
                note,
                destination,
                slug_digest,
            };
            let identity =
                placement_replay_identity(store, &ctx, deadline, &request.identity, pre, &proof)
                    .await?;
            let receipt =
                replay_command::<StoredCommittedNotePlacementV1>(store, &ctx, deadline, &identity)
                    .await?;
            Ok(receipt.map(|stored| {
                let committed = stored.into_committed(true);
                Committed {
                    value: committed.value.note_revision(),
                    receipt: committed.receipt,
                    replayed: true,
                }
            }))
        }
        NoteWriteProof::Link {
            source,
            target,
            relation,
            target_title_digest,
        } => {
            super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
            super::common::reject_schema_precondition(pre)?;
            let identity = link_identity(
                &ctx,
                &request.identity,
                pre,
                &source,
                &target,
                &relation,
                target_title_digest,
            )?;
            let receipt =
                replay_command::<StoredCommittedNoteRevV1>(store, &ctx, deadline, &identity)
                    .await?;
            Ok(receipt.map(|stored| stored.into_committed(true)))
        }
    }
}

fn check_schema_revision_precondition(
    current: &Option<super::common::CurrentSpaceSchema>,
    expected: &Option<Option<RevisionId>>,
) -> Result<(), PortError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    match (current, expected) {
        (Some(cur), exp_opt) if exp_opt.as_ref() != Some(&cur.schema_revision) => {
            Err(DomainError::RevisionConflict {
                current: cur.schema_revision.clone(),
                lineage: None,
            }
            .into())
        }
        (None, Some(unexpected)) => Err(DomainError::RevisionConflict {
            current: unexpected.clone(),
            lineage: None,
        }
        .into()),
        _ => Ok(()),
    }
}

async fn authorize_create_placement(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    parent: Option<notarium_core::ids::FolderId>,
    class: DocClass,
) -> Result<crate::SpaceRecord, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    if let crate::runtime::SqlDriverState::Sqlite { fast_read_pool, .. } = &store.inner.sql {
        store.ensure_open()?;
        let wal = store.inner.wal_coord.get().ok_or_else(|| {
            internal_not_committed("sqlite_wal_coord_missing", "missing WAL coordinator")
        })?;
        return fast_read_pool
            .with_read_conn(wal, Some(&ctx.budget), move |conn| {
                let space = crate::sqlite_fast::load_space_record_rusqlite(conn, &scope.space_id)?;
                space.scope.check(&scope)?;
                auth.authorize_space_write(&space.space)?;
                let (facts, _) = crate::sqlite_fast::build_resource_facts_rusqlite(
                    conn,
                    &space.space,
                    parent.as_ref().unwrap_or(&space.root_folder_id),
                    class,
                    None,
                    None,
                    true,
                )?;
                auth.authorize_direct_write(&facts, &facts)?;
                Ok(space)
            })
            .await;
    }
    store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                auth.authorize_space_write(&space.space)?;
                let (facts, _) = build_resource_facts_tx(
                    tx,
                    &space.space,
                    parent.as_ref().unwrap_or(&space.root_folder_id),
                    class,
                    None,
                    None,
                    true,
                )
                .await?;
                auth.authorize_direct_write(&facts, &facts)?;
                Ok(space)
            })
        })
        .await
}

fn validate_create_preconditions(
    conditions: &Preconditions,
    class: DocClass,
) -> Result<(), PortError> {
    if conditions.ability_scope.is_none() {
        return super::common::require_empty_preconditions(conditions);
    }
    if class != DocClass::Skill
        || conditions.revision.is_some()
        || conditions.schema_revision.is_some()
        || conditions.lease.is_some()
        || conditions.lineage.is_some()
    {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

struct PreparedCreateNote {
    planned: super::folder_paths::PlannedNoteDestination,
    binding: Option<MemorySlotBinding>,
    anc: super::common::FolderAncestryFacts,
}

#[allow(clippy::too_many_arguments)]
async fn prepare_create_note_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    note: &NoteId,
    slug: &str,
    slug_fold: &str,
    class: DocClass,
    folder_page: bool,
    resolved: &super::folder_paths::ResolvedNoteDestination,
    slot: Option<&ResolvedMemoryTarget>,
    expected_scope: Option<&AbilityScope>,
    confirmed: Option<&ConfirmedChatStep>,
) -> Result<PreparedCreateNote, PortError> {
    auth.authorize_space_write(&space.space)?;
    let mut folders = FolderAncestryCache::default();
    if let Some(step) = confirmed
        && let Some(targets) = step.create_link_targets()
    {
        let mut ids: Vec<_> = targets.keys().cloned().collect();
        let fenced =
            super::common::load_purge_fenced_notes_batch_tx(tx, &space.space.id, &ids).await?;
        ids.retain(|id| !fenced.contains(id));
        let heads = super::common::load_note_heads_batch_tx(tx, &space.space.id, &ids).await?;
        let parents: Vec<_> = heads
            .values()
            .filter(|head| head.lifecycle == Lifecycle::Active)
            .map(|head| head.parent_folder_id.clone())
            .collect();
        folders
            .preload_batch_tx(tx, &space.space.id, &parents)
            .await?;
        // Check in command order so earlier reads still commit their taint
        // before a later missing, fenced or inactive target fails.
        for (target, project) in targets {
            let head = heads
                .get(target)
                .filter(|head| head.lifecycle == Lifecycle::Active)
                .ok_or(DomainError::ResourceNotFound)?;
            let (facts, _) = folders
                .build_resource_facts_tx(
                    tx,
                    &space.space,
                    &head.parent_folder_id,
                    head.doc_class,
                    head.memory_slot.as_ref(),
                    Some(target.clone()),
                    true,
                )
                .await?;
            if facts.project.as_ref() != project.as_option() {
                return Err(DomainError::ResourceNotFound.into());
            }
            auth.check_read(&facts)?.commit(auth);
        }
    }
    let verified_base = super::folder_paths::preflight_destination_base_tx(
        tx,
        space,
        auth,
        &mut folders,
        resolved,
        confirmed,
        class,
        true,
    )
    .await?;
    // For unconfirmed EnsureSuffix, check ONLY visible live note-id collisions
    // before descending into hidden or locked subfolders so a known visible
    // collision cannot probe the suffix without probing hidden or purged IDs.
    let unconfirmed_ensure = confirmed.is_none()
        && matches!(
            resolved,
            super::folder_paths::ResolvedNoteDestination::EnsureSuffix { .. }
        );
    let mut prechecked_note_id = if unconfirmed_ensure {
        if folder_page {
            auth.folder_mutation_class(&space.scope.space_id)?;
        }
        Some(super::common::check_visible_note_id_collision_tx(tx, &space.space, auth, note).await?)
    } else {
        None
    };
    let planned = super::folder_paths::plan_note_destination_tx(
        tx,
        space,
        auth,
        &mut folders,
        resolved,
        Some(verified_base),
        confirmed,
        class,
        true,
    )
    .await?;
    let binding = if let Some(target) = slot {
        let (parent, head) = authorized_slot(tx, auth, space, target, false).await?;
        if !planned.missing.is_empty()
            || parent != planned.nearest_folder
            || *note != target.note.note_id
            || class != DocClass::AgentMemory
        {
            return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
        }
        if let Some(head) = head {
            return Err(DomainError::RevisionConflict {
                current: head.head_rev_id,
                lineage: None,
            }
            .into());
        }
        Some(slot_binding(target))
    } else {
        None
    };
    let (facts, anc) = placement_facts_tx(
        tx,
        space,
        &planned.nearest_folder,
        planned.missing.first().map(|(_, key)| key.as_str()),
        class,
        binding.as_ref(),
        None,
    )
    .await?;
    if slot.is_some() {
        auth.authorize_memory_slot_write(&facts, &facts)?;
    } else {
        auth.authorize_direct_write(&facts, &facts)?;
    }
    if planned.missing.is_empty() {
        check_ability_scope(&facts, &anc, expected_scope)?;
    }
    if folder_page {
        let folder_class = auth.folder_mutation_class(&space.scope.space_id)?;
        let folder_facts =
            load_folder_ancestry_tx(tx, &space.scope.space_id, &planned.nearest_folder, true)
                .await?
                .for_folder(&space.space, folder_class);
        auth.authorize_direct_write(&folder_facts, &folder_facts)?;
    }
    // Unify visible NoteId collision precedence across `Existing` and
    // `EnsureSuffix`: once the destination is authorized, reject visible live
    // NoteId collisions BEFORE sibling probes while deferring hidden/purged IDs.
    if prechecked_note_id.is_none() {
        prechecked_note_id = Some(
            super::common::check_visible_note_id_collision_tx(tx, &space.space, auth, note).await?,
        );
    }
    let mut hidden_sibling_collision = false;
    if planned.missing.is_empty() {
        match super::common::check_note_sibling_collision_tx(
            tx,
            &space.space,
            &space.root_folder_id,
            Some(auth),
            &planned.nearest_folder,
            slug,
            slug_fold,
            None,
            true,
        )
        .await
        {
            Ok(()) => {}
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                hidden_sibling_collision = true;
            }
            Err(err) => return Err(err),
        }
        match super::common::check_note_portable_folder_collision_tx(
            tx,
            &space.space,
            &space.root_folder_id,
            Some(auth),
            &planned.nearest_folder,
            slug,
            slug_fold,
            true,
        )
        .await
        {
            Ok(()) => {}
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                hidden_sibling_collision = true;
            }
            Err(err) => return Err(err),
        }
    } else if let Some((first_slug, first_folded)) = planned.missing.first() {
        // When creating missing suffix folders, only the first missing
        // component lands in an existing folder and can physically collide
        // with an active note `<base>`. Check it BEFORE handling
        // `DeferredUnavailable` so a hidden/purged `NoteId` fails with the
        // exact same `PathConflict` as a fresh `NoteId` on visible collisions.
        match super::common::check_folder_portable_note_collision_tx(
            tx,
            &space.space,
            &space.root_folder_id,
            Some(auth),
            &planned.nearest_folder,
            first_slug,
            first_folded,
            true,
        )
        .await
        {
            Ok(()) => {}
            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                hidden_sibling_collision = true;
            }
            Err(err) => return Err(err),
        }
    }
    if planned.missing.is_empty() {
        enforce_abilities_folder_note_cap_tx(tx, space, &anc, class, None).await?;
    }
    if hidden_sibling_collision
        || matches!(
            prechecked_note_id,
            Some(super::common::NoteIdPrecheck::DeferredUnavailable)
        )
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(PreparedCreateNote {
        planned,
        binding,
        anc,
    })
}

pub(crate) async fn create_note_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<CreateNote>,
    vault: Option<Box<VaultWrite>>,
) -> Result<Committed<NoteRevision>, PortError> {
    let budget = ctx.budget.clone();
    let deadline = super::common::CommandDeadline::start(&budget, "create_note");
    let active_op_guard = store.enter_write_op(&ctx.scope().space_id)?;
    if let Some(vault) = &vault {
        validate_mutation_identity(&ctx, &request.identity)?;
        deadline
            .prepare(&ctx.budget, || vault.require_current_binding(store, &ctx))
            .await?;
    } else {
        super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    }
    validate_create_preconditions(&request.preconditions, request.input.class)?;
    if let Some(step) = ctx.confirmed_chat_step()
        && (request.input.class != DocClass::UserDoc
            || step
                .destination()
                .is_none_or(|destination| destination.move_source.is_some()))
    {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    let slug_fold = super::folder_cover::validate_create(&request.input)?;

    let info = analyze_and_prepare_carrier_async(
        deadline,
        &budget,
        &request.input.carrier,
        request.input.class,
        &request.input.slug,
        store.blob_codec(),
        None,
    )
    .await?;

    ctx.budget.remaining = deadline.remaining(&budget)?;
    let space_rec = deadline
        .prepare(&budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let digest = info.prepared_blob.digest;
    let mut idemp = create_note_identity(
        &ctx,
        &request.identity,
        &request.input,
        request.preconditions.ability_scope.as_ref(),
        &space_rec.root_folder_id,
        digest,
    );
    if let Some(vault) = &vault {
        vault.bind_command(&mut idemp)?;
    }
    ctx.budget.remaining = deadline.remaining(&budget)?;
    let space_rec = match deadline
        .prepare(&budget, || {
            let ctx_pf = ctx.clone();
            let note_pf = request.input.note.clone();
            let slug_pf = request.input.slug.clone();
            let slug_fold_pf = slug_fold.clone();
            let parent_pf = request.input.parent.clone();
            let class_pf = request.input.class;
            let folder_page_pf = request.input.folder_page;
            let expected_scope_pf = request.preconditions.ability_scope.clone();
            let confirmed_pf = idemp
                .confirmed_chat_step()
                .filter(|step| step.witness().effect_kind().is_create())
                .cloned();
            let vault_pf = vault.as_deref().cloned();
            preflight_or_replay_tx::<StoredCommittedNoteRevV1, _, _>(
                store,
                &ctx,
                &idemp,
                move |tx, live_space| {
                    Box::pin(async move {
                        if let Some(vault) = &vault_pf {
                            vault.check(tx, &ctx_pf).await?;
                            vault.check_watch_fence()?;
                        }
                        let resolved = super::folder_paths::ResolvedNoteDestination::Existing(
                            parent_pf.unwrap_or_else(|| live_space.root_folder_id.clone()),
                        );
                        prepare_create_note_tx(
                            tx,
                            &live_space,
                            ctx_pf.auth(),
                            &note_pf,
                            &slug_pf,
                            &slug_fold_pf,
                            class_pf,
                            folder_page_pf,
                            &resolved,
                            None,
                            expected_scope_pf.as_ref(),
                            confirmed_pf.as_deref(),
                        )
                        .await?;
                        Ok(live_space)
                    })
                },
            )
        })
        .await?
    {
        PreflightOrReplay::Replayed(replayed) => {
            deadline.remaining(&budget)?;
            return Ok(replayed.into_committed(true));
        }
        PreflightOrReplay::Proceed(space_rec) => space_rec,
    };

    let ticket = deadline
        .wait(&budget, || {
            store.stage_blob_for_batch(
                &space_rec.scope,
                space_rec.active_epoch,
                &info.prepared_blob,
                ctx.canonical_effect(),
            )
        })
        .await??;
    let mut intent = build_create_note_intent(
        &space_rec.scope,
        space_rec.active_epoch,
        Some(idemp),
        ctx.auth().clone(),
        request.input,
        None,
        slug_fold,
        info,
        ticket,
    );
    if let Some(vault) = vault {
        intent = vault.wrap(ctx.clone(), intent, Some(digest));
    }
    ctx.budget.remaining = deadline.remaining(&budget)?;
    store
        .submit_write_command_until_with_replay::<StoredCommittedNoteRevV1>(
            &ctx.budget,
            deadline.at,
            intent,
            Some(active_op_guard),
        )
        .await
        .map(|(stored, replayed)| stored.into_committed(replayed))
}

#[allow(clippy::too_many_arguments)]
enum CreateTarget {
    Existing(Option<notarium_core::ids::FolderId>),
    Resolved(super::folder_paths::ResolvedNoteDestination),
}

struct CreateNoteIntentFields {
    note: notarium_core::ids::NoteId,
    slug: String,
    class: DocClass,
    folder_page: bool,
    target: CreateTarget,
    slot: Option<ResolvedMemoryTarget>,
    placement_response: bool,
}

pub(crate) fn validate_import_note(note: &CreateNote) -> Result<String, PortError> {
    // An untrusted ZIP cannot publish service data or assign a folder cover.
    if !matches!(note.class, DocClass::UserDoc | DocClass::EncryptedNote) || note.folder_page {
        return Err(DomainError::validation(ValidationReason::UnsupportedArchiveEntry).into());
    }
    super::folder_cover::validate_create(note)
}

/// Validate in staging using the writer's carrier, schema and metadata limits.
pub(crate) fn preflight_import_note(
    note: &CreateNote,
    parent: &notarium_core::ids::FolderId,
    is_root_child: bool,
    schema: Option<&super::common::CurrentSpaceSchema>,
    codec: BlobCodecTag,
    staged_byte_limit: u64,
) -> Result<(), PortError> {
    let slug_fold = validate_import_note(note)?;
    let info = analyze_carrier_metadata(&note.carrier, note.class, &note.slug, None, || {
        PreparedBlobSource::prepare(note.carrier.as_bytes(), codec)
    })?;
    if info.prepared_blob.compressed_size() > staged_byte_limit {
        return Err(DomainError::validation(ValidationReason::BudgetExceeded).into());
    }
    let metadata = created_note_metadata(
        note.note.clone(),
        note.slug.clone(),
        note.class,
        None,
        false,
        parent,
        is_root_child,
        slug_fold,
        info,
        schema,
    );
    RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(metadata)).encode()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn created_note_metadata(
    note_id: NoteId,
    slug: String,
    class: DocClass,
    memory_slot: Option<MemorySlotBinding>,
    folder_page: bool,
    parent: &notarium_core::ids::FolderId,
    is_root_child: bool,
    slug_fold: String,
    info: PreparedCarrierInfo,
    schema: Option<&super::common::CurrentSpaceSchema>,
) -> NoteRevisionMetadata {
    let evaluated_fields = if class == DocClass::EncryptedNote {
        BTreeMap::new()
    } else {
        evaluate_fields_with_schema(
            info.raw_fields.as_ref(),
            info.diagnostics.first(),
            schema.map(|value| &value.fields),
        )
    };
    NoteRevisionMetadata {
        memory_slot,
        folder_page,
        note_id,
        parent_folder_id: parent.clone(),
        is_root_child,
        slug,
        slug_fold,
        title: info.title,
        doc_class: class,
        lifecycle: Lifecycle::Active,
        visibility_mask: 0,
        byte_size: info.byte_size,
        content_digest: Some(info.prepared_blob.digest),
        schema_revision: schema.map(|value| value.schema_revision.clone()),
        raw_fields: info.raw_fields,
        evaluated_fields,
        diagnostics: info.diagnostics,
        logical_updated_at: None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_create_note_intent(
    scope: &notarium_core::model::HistoryScope,
    active_epoch: notarium_core::ids::LeaseEpoch,
    idemp: Option<crate::writer::CommandIdentitySpec>,
    auth: notarium_core::auth::EngineAuthContext,
    input: CreateNote,
    slot: Option<ResolvedMemoryTarget>,
    slug_fold: String,
    info: PreparedCarrierInfo,
    ticket: crate::blobs::StagedBlobTicket,
) -> PreparedWriteIntent {
    build_create_note_core_intent(
        scope,
        active_epoch,
        idemp,
        auth,
        CreateNoteIntentFields {
            note: input.note,
            slug: input.slug,
            class: input.class,
            folder_page: input.folder_page,
            target: CreateTarget::Existing(input.parent),
            slot,
            placement_response: false,
        },
        slug_fold,
        info,
        ticket,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_create_note_core_intent(
    scope: &notarium_core::model::HistoryScope,
    active_epoch: notarium_core::ids::LeaseEpoch,
    idemp: Option<crate::writer::CommandIdentitySpec>,
    auth: notarium_core::auth::EngineAuthContext,
    input: CreateNoteIntentFields,
    slug_fold: String,
    info: PreparedCarrierInfo,
    ticket: crate::blobs::StagedBlobTicket,
) -> PreparedWriteIntent {
    let scope_cl = scope.clone();
    let staged_bytes = ticket.compressed_size;
    let expected_scope = idemp.as_ref().and_then(|id| id.ability_scope()).cloned();
    let confirmed = idemp
        .as_ref()
        .and_then(|id| id.confirmed_chat_step())
        .filter(|step| step.witness().effect_kind().is_create())
        .cloned();

    PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: idemp,
        source_note_ids: Vec::new(),
        staged_bytes,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope_cl.space_id).await?;
                let resolved = match input.target {
                    CreateTarget::Existing(parent) => {
                        super::folder_paths::ResolvedNoteDestination::Existing(
                            parent.unwrap_or_else(|| item_ctx.root_folder_id.clone()),
                        )
                    }
                    CreateTarget::Resolved(resolved) => resolved,
                };
                let PreparedCreateNote {
                    planned,
                    binding,
                    anc,
                } = prepare_create_note_tx(
                    tx,
                    &live_space,
                    &auth,
                    &input.note,
                    &input.slug,
                    &slug_fold,
                    input.class,
                    input.folder_page,
                    &resolved,
                    input.slot.as_ref(),
                    expected_scope.as_ref(),
                    confirmed.as_deref(),
                )
                .await?;

                let total_seqs = planned.missing.len() as u64 + 1 + u64::from(input.folder_page);
                let (first_seq, visibility_seq) = item_ctx.preview_seq_range(total_seqs)?;
                let now_ts = now_utc_timestamp()?;
                let (parent_id, folder_events) =
                    super::folder_paths::materialize_missing_folders_tx(
                        tx,
                        &live_space,
                        &auth,
                        &planned,
                        item_ctx,
                        visibility_seq,
                        now_ts,
                    )
                    .await?;
                let created_folders = !folder_events.is_empty();
                if created_folders {
                    check_created_ability_directory_tx(
                        tx,
                        &live_space,
                        &parent_id,
                        input.class,
                        expected_scope.as_ref(),
                    )
                    .await?;
                }
                let seq = item_ctx.alloc_next_seq()?;
                let rev_id = new_revision_id()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let vis_i64 = visibility_seq.get() as i64;
                let digest = info.prepared_blob.digest;

                item_ctx.record_staged_ticket(ticket.clone());
                activate_and_bind_blob_ref_tx(
                    tx,
                    &item_ctx.scope,
                    item_ctx.active_epoch,
                    &BlobReferenceClaim {
                        ticket,
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: input.note.as_str().to_owned(),
                        owner_rev_id: rev_id.as_str().to_owned(),
                        resource_key: "carrier".to_owned(),
                    },
                    seq,
                )
                .await?;

                let class_str = doc_class_to_db(input.class);
                let (slot_kind, slot_owner, slot_category) = match &binding {
                    Some(slot) => {
                        let (kind, owner) = match &slot.target {
                            MemoryTarget::User { owner } => ("user", owner.as_str()),
                            MemoryTarget::Project { folder } => {
                                ("project", folder.folder_id.as_str())
                            }
                        };
                        (Some(kind), Some(owner), Some(slot.category.as_str()))
                    }
                    None => (None, None, None),
                };
                on_backend!(tx, |conn| sqlx::query(
                    "INSERT INTO note_heads (
                        space_id, note_id, parent_folder_id, slug, slug_fold,
                        title, title_fold, doc_class, head_rev_id,
                        content_blake3, byte_size, lifecycle_state, visibility_mask,
                        settlement_successor_id, created_seq, updated_seq,
                        created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id,
                        memory_slot_kind, memory_slot_owner, memory_slot_category
                     ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'active', 0, NULL, $12, $13, $14, $15, $14, $15, $16, $17, $18, $19)",
                )
                .bind(scope_cl.space_id.as_str())
                .bind(input.note.as_str())
                .bind(parent_id.as_str())
                .bind(&input.slug)
                .bind(&slug_fold)
                .bind(&info.title)
                .bind(&info.title_fold)
                .bind(class_str)
                .bind(rev_id.as_str())
                .bind(digest.as_bytes().as_slice())
                .bind(info.byte_size as i64)
                .bind(seq_i64)
                .bind(vis_i64)
                .bind(sec)
                .bind(nsec)
                .bind(auth.principal().as_str())
                .bind(slot_kind)
                .bind(slot_owner)
                .bind(slot_category)
                .execute(&mut **conn)
                .await
                .map(|_| ()))
                .map_err(|err| crate::codec::sql_not_committed("create_note_head", err))?;

                let current_schema = load_current_space_schema_tx(tx, &scope_cl.space_id).await?;
                let metadata = created_note_metadata(
                    input.note.clone(),
                    input.slug,
                    input.class,
                    binding,
                    input.folder_page,
                    &parent_id,
                    !created_folders && anc.is_root_child,
                    slug_fold,
                    info,
                    current_schema.as_ref(),
                );
                let run_opt = extract_agent_run_from_auth(&auth);
                let cover_event = if input.folder_page {
                    let cover_seq = item_ctx.alloc_next_seq()?;
                    super::folder_cover::assign(
                        tx,
                        &scope_cl,
                        &parent_id,
                        Some(&input.note),
                        cover_seq,
                        visibility_seq,
                        auth.principal(),
                        run_opt.as_ref(),
                        now_ts,
                    )
                    .await?
                } else {
                    None
                };
                let changed_fields =
                    changed_note_fields(&EvaluatedFields::new(), &metadata.evaluated_fields);
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(metadata))
                    .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &rev_id,
                    "note",
                    input.note.as_str(),
                    seq,
                    visibility_seq,
                    None,
                    None,
                    Some(digest),
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope_cl,
                        run_id,
                        auth.principal(),
                        first_seq,
                        visibility_seq,
                        now_ts,
                    )
                    .await?;
                }

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(first_seq, visibility_seq)?;
                let body = if created_folders || cover_event.is_some() {
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::Structural,
                    }
                } else {
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: input.note.clone(),
                            revision: rev_id.clone(),
                            rank_version: note_rank_version_digest(&rev_id, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: input.class,
                            changed_fields,
                        }],
                    }
                };
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl.clone(),
                    range,
                    "create_note",
                    body,
                    vec![input.note.clone()],
                )?;

                let receipt = MutationReceiptToken::new(scope_cl.clone(), visibility_seq)?;
                let resp_bytes = if input.placement_response {
                    let stored_resp = StoredCommittedNotePlacementV1 {
                        value: NotePlacement {
                            note: input.note.clone(),
                            revision: rev_id.clone(),
                            parent: parent_id,
                        },
                        receipt,
                    };
                    CanonicalStore::encode_command_outcome(&stored_resp)?
                } else {
                    let stored_resp = StoredCommittedNoteRevV1 {
                        value: NoteRevision {
                            note: input.note.clone(),
                            revision: rev_id.clone(),
                        },
                        receipt,
                        originating_grant: None,
                    };
                    CanonicalStore::encode_command_outcome(&stored_resp)?
                };
                let mut events = Vec::with_capacity(
                    folder_events.len() + 1 + usize::from(cover_event.is_some()),
                );
                events.extend(folder_events);
                events.push(BatchEventDraft {
                    space_seq: seq,
                    entity_type: "note".to_owned(),
                    entity_id: input.note.as_str().to_owned(),
                    op_kind: "create".to_owned(),
                    rev_id,
                    lifecycle: Lifecycle::Active,
                    doc_class: Some(input.class),
                    folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                });
                if let Some(event) = cover_event {
                    events.push(event);
                }

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "create_note".to_owned(),
                    events,
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: vec![input.note],
                    response_bytes: resp_bytes,
                    receipt_only: false,
                })
            })
        }),
    }
}

// New folders inherit the project's boundary and the locks of their nearest
// ancestor. Only a new root .abilities starts a Space service subtree.
async fn placement_facts_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    nearest: &notarium_core::ids::FolderId,
    first_missing: Option<&str>,
    class: DocClass,
    memory_slot: Option<&MemorySlotBinding>,
    note: Option<NoteId>,
) -> Result<(ResourceFacts, super::common::FolderAncestryFacts), PortError> {
    let mut ancestry = load_folder_ancestry_tx(tx, &space.space.id, nearest, true).await?;
    if let Some(key) = first_missing {
        ancestry.space_service |=
            ancestry.is_root_child && key == notarium_syntax::ability::ABILITIES_FOLDER_SLUG;
        ancestry.is_root_child = false;
        ancestry.cover_note = None;
    }
    Ok(ancestry.for_resource(&space.space, class, memory_slot, note))
}

async fn placement_replay_identity(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    deadline: CommandDeadline,
    command: &CommandIdentity,
    pre: &Preconditions,
    proof: &NotePlacementReplayProof,
) -> Result<crate::writer::CommandIdentitySpec, PortError> {
    super::common::validate_confirmable_mutation_identity(ctx, command)?;
    let destination = match proof {
        NotePlacementReplayProof::CreateAt(create) => {
            validate_create_preconditions(pre, create.class)?;
            &create.destination
        }
        NotePlacementReplayProof::Move { destination, .. } => {
            super::common::reject_schema_precondition(pre)?;
            destination
        }
    };
    let space = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space.scope.check(ctx.scope())?;
    let root = &space.root_folder_id;
    let resolved = super::folder_paths::parse_note_destination(destination, root)?;
    Ok(match proof {
        NotePlacementReplayProof::CreateAt(create) => create_note_at_fields_identity(
            ctx,
            command,
            &create.note,
            &create.slug,
            create.class,
            create.folder_page,
            pre.ability_scope.as_ref(),
            &resolved,
            root,
            create.carrier_digest,
        ),
        NotePlacementReplayProof::Move {
            note, slug_digest, ..
        } => move_note_to_identity(ctx, command, note, *slug_digest, &resolved, root, pre),
    })
}

pub(super) async fn replay_note_placement_parent_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<NotePlacementReplayProof>,
) -> Result<Option<FolderRef>, PortError> {
    let deadline = CommandDeadline::start(&ctx.budget, "replay_note_placement_parent");
    let identity = placement_replay_identity(
        store,
        &ctx,
        deadline,
        &request.identity,
        &request.preconditions,
        &request.input,
    )
    .await?;
    let scope = ctx.scope().clone();
    let inner = Arc::clone(&store.inner);
    deadline
        .prepare(&ctx.budget, || {
            store.with_read_tx_budget(Some(&ctx.budget), |tx| {
                Box::pin(async move {
                    let space = load_space_record(tx, &scope.space_id).await?;
                    space.scope.check(&scope)?;
                    inner.check_writer_epoch(&scope.space_id, space.active_epoch)?;
                    crate::writer::replay::replay_note_placement_parent_tx(
                        tx,
                        &scope,
                        &identity,
                        &request.input,
                    )
                    .await
                })
            })
        })
        .await
}

/// Retry an acknowledged destination plan without permitting a fresh write
/// through the caller's wider, current grants.
pub(super) async fn replay_create_note_at_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<notarium_core::ports::CreateNoteAtProof>,
) -> Result<Option<Committed<NotePlacement>>, PortError> {
    let deadline = CommandDeadline::start(&ctx.budget, "replay_create_note_at");
    let identity = placement_replay_identity(
        store,
        &ctx,
        deadline,
        &request.identity,
        &request.preconditions,
        &NotePlacementReplayProof::CreateAt(request.input),
    )
    .await?;
    let receipt =
        replay_command::<StoredCommittedNotePlacementV1>(store, &ctx, deadline, &identity).await?;
    Ok(receipt.map(|stored| stored.into_committed(true)))
}

pub(crate) async fn create_note_at_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<CreateNoteAt>,
) -> Result<Committed<NotePlacement>, PortError> {
    let budget = ctx.budget.clone();
    let deadline = super::common::CommandDeadline::start(&budget, "create_note");
    let active_op_guard = store.enter_write_op(&ctx.scope().space_id)?;
    super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    validate_create_preconditions(&request.preconditions, request.input.class)?;
    if let Some(step) = ctx.confirmed_chat_step()
        && (request.input.class != DocClass::UserDoc
            || step
                .destination()
                .is_none_or(|destination| destination.move_source.is_some()))
    {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    let slug_fold = super::folder_cover::validate_create_at(&request.input)?;
    let info = analyze_and_prepare_carrier_async(
        deadline,
        &budget,
        &request.input.carrier,
        request.input.class,
        &request.input.slug,
        store.blob_codec(),
        None,
    )
    .await?;

    ctx.budget.remaining = deadline.remaining(&budget)?;
    let space_rec = deadline
        .prepare(&budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let resolved = super::folder_paths::parse_note_destination(
        &request.input.destination,
        &space_rec.root_folder_id,
    )?;
    if let Some(step) = ctx.confirmed_chat_step() {
        super::folder_paths::validate_confirmed_note_destination(step, &resolved, false)?;
    }

    let idemp = create_note_at_identity(
        &ctx,
        &request.identity,
        &request.input,
        request.preconditions.ability_scope.as_ref(),
        &resolved,
        &space_rec.root_folder_id,
        info.prepared_blob.digest,
    );
    ctx.budget.remaining = deadline.remaining(&budget)?;
    let space_rec = match deadline
        .prepare(&budget, || {
            let auth_pf = ctx.auth().clone();
            let note_pf = request.input.note.clone();
            let slug_pf = request.input.slug.clone();
            let slug_fold_pf = slug_fold.clone();
            let class_pf = request.input.class;
            let folder_page_pf = request.input.folder_page;
            let resolved_pf = resolved.clone();
            let expected_scope_pf = request.preconditions.ability_scope.clone();
            let confirmed_pf = idemp
                .confirmed_chat_step()
                .filter(|step| step.witness().effect_kind().is_create())
                .cloned();
            preflight_or_replay_tx::<StoredCommittedNotePlacementV1, _, _>(
                store,
                &ctx,
                &idemp,
                move |tx, live_space| {
                    Box::pin(async move {
                        prepare_create_note_tx(
                            tx,
                            &live_space,
                            &auth_pf,
                            &note_pf,
                            &slug_pf,
                            &slug_fold_pf,
                            class_pf,
                            folder_page_pf,
                            &resolved_pf,
                            None,
                            expected_scope_pf.as_ref(),
                            confirmed_pf.as_deref(),
                        )
                        .await?;
                        Ok(live_space)
                    })
                },
            )
        })
        .await?
    {
        PreflightOrReplay::Replayed(replayed) => {
            deadline.remaining(&budget)?;
            return Ok(replayed.into_committed(true));
        }
        PreflightOrReplay::Proceed(space_rec) => space_rec,
    };

    let ticket = deadline
        .wait(&budget, || {
            store.stage_blob_for_batch(
                &space_rec.scope,
                space_rec.active_epoch,
                &info.prepared_blob,
                ctx.canonical_effect(),
            )
        })
        .await??;

    let intent = build_create_note_core_intent(
        &space_rec.scope,
        space_rec.active_epoch,
        Some(idemp),
        ctx.auth().clone(),
        CreateNoteIntentFields {
            note: request.input.note,
            slug: request.input.slug,
            class: request.input.class,
            folder_page: request.input.folder_page,
            target: CreateTarget::Resolved(resolved),
            slot: None,
            placement_response: true,
        },
        slug_fold,
        info,
        ticket,
    );
    ctx.budget.remaining = deadline.remaining(&budget)?;
    let (stored, replayed) = store
        .submit_write_command_until_with_replay::<StoredCommittedNotePlacementV1>(
            &ctx.budget,
            deadline.at,
            intent,
            Some(active_op_guard),
        )
        .await?;
    Ok(stored.into_committed(replayed))
}

enum EditBaseRead {
    Lookup,
    Guarded(crate::blobs::FastLocalBlobReadPlan),
}

#[allow(clippy::large_enum_variant)]
enum EditPhase1Read {
    Replayed(StoredCommittedNoteRevV1, notarium_core::auth::PendingTaint),
    Proceed {
        space_rec: crate::SpaceRecord,
        base_head: NoteHeadRow,
        base_digest: ContentDigest,
        base_read: EditBaseRead,
    },
}

pub(crate) async fn edit_note_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<EditNote>,
) -> Result<Committed<NoteRevision>, PortError> {
    let budget = ctx.budget.clone();
    let deadline = super::common::CommandDeadline::start(&budget, "edit_note");
    let active_op_guard = store.enter_write_op(&ctx.scope().space_id)?;
    super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    let idemp = edit_note_identity(
        &ctx,
        &request.identity,
        &request.input,
        &request.preconditions,
    );

    ctx.budget.remaining = deadline.remaining(&budget)?;
    let phase1 = deadline
        .prepare_read(&budget, || {
            let scope_p1 = ctx.scope().clone();
            let auth_p1 = ctx.auth().clone();
            let nid_p1 = request.input.note.clone();
            let prec_p1 = request.preconditions.clone();
            let expected_hash_p1 = request.input.plan.base_content_hash;
            let idemp_p1 = idemp.clone();
            let store_p1 = store.clone();
            let mut attempt_budget = budget.clone();
            attempt_budget.remaining = deadline
                .at
                .saturating_duration_since(tokio::time::Instant::now());

            async move {
                store_p1
                    .with_read_tx_budget(Some(&attempt_budget), |tx| {
                        let store_tx = store_p1.clone();
                        Box::pin(async move {
                            let srec = load_space_record(tx, &scope_p1.space_id).await?;
                            srec.scope.check(&scope_p1)?;

                            // Check idempotency receipt BEFORE reading live head so replayed edits work even if head moved on!
                            store_tx
                                .inner
                                .check_writer_epoch(&srec.scope.space_id, srec.active_epoch)?;
                            if let Some(existing) = crate::writer::lookup_command_receipt_tx(
                                &store_tx.inner,
                                tx,
                                &scope_p1,
                                &idemp_p1,
                            )
                            .await?
                            {
                                let crate::writer::StoredReceiptRow {
                                    status,
                                    canonical_seq: _,
                                    response_blob,
                                    pending_taint,
                                } = existing;
                                if status == "completed" {
                                    let decoded: StoredCommittedNoteRevV1 =
                                        match crate::codec::decode_msgpack_bounded(
                                            &response_blob,
                                            crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
                                        ) {
                                            Ok(decoded) => decoded,
                                            Err(err) => {
                                                pending_taint.discard();
                                                return Err(internal_not_committed(
                                                    "decode_replayed_receipt",
                                                    err.to_string(),
                                                ));
                                            }
                                        };
                                    return Ok(EditPhase1Read::Replayed(decoded, pending_taint));
                                }
                                pending_taint.discard();
                            }

                            auth_p1.authorize_space_write(&srec.space)?;
                            if is_note_purge_fenced_tx(tx, &scope_p1.space_id, nid_p1.as_str())
                                .await?
                            {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            let head =
                                load_note_head_row_tx(tx, &scope_p1.space_id, &nid_p1).await?;
                            if head.lifecycle != Lifecycle::Active {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            let (facts, anc) = head
                                .resource_facts_tx(tx, &srec.space, &srec.root_folder_id, true)
                                .await?;
                            auth_p1.authorize_direct_write(&facts, &facts)?;
                            check_confirmed_source(
                                idemp_p1.confirmed_chat_step().map(AsRef::as_ref),
                                &head,
                                &facts,
                            )?;
                            check_ability_scope(&facts, &anc, prec_p1.ability_scope.as_ref())?;
                            if let Some(expected_rev) = &prec_p1.revision
                                && *expected_rev != head.head_rev_id
                            {
                                return Err(DomainError::RevisionConflict {
                                    current: head.head_rev_id,
                                    lineage: None,
                                }
                                .into());
                            }
                            check_collab_preconditions_tx(
                                tx,
                                &scope_p1.space_id,
                                &nid_p1,
                                &prec_p1,
                            )
                            .await?;
                            if prec_p1.schema_revision.is_some() {
                                let current_schema =
                                    load_current_space_schema_tx(tx, &scope_p1.space_id).await?;
                                check_schema_revision_precondition(
                                    &current_schema,
                                    &prec_p1.schema_revision,
                                )?;
                            }

                            let base_digest = head.content_digest.ok_or_else(|| {
                                internal_not_committed(
                                    "active_note_missing_digest",
                                    "active note lacks content_blake3",
                                )
                            })?;
                            if base_digest != expected_hash_p1 {
                                return Err(DomainError::validation(
                                    ValidationReason::SourceMismatch,
                                )
                                .into());
                            }

                            let fast_local_read = store_tx
                                .try_prepare_local_blob_read_in_tx(
                                    tx,
                                    &srec.scope.space_id,
                                    base_digest,
                                )
                                .await?;

                            Ok(EditPhase1Read::Proceed {
                                space_rec: srec,
                                base_head: head,
                                base_digest,
                                base_read: fast_local_read
                                    .map_or(EditBaseRead::Lookup, EditBaseRead::Guarded),
                            })
                        })
                    })
                    .await
            }
        })
        .await;

    ctx.budget.remaining = deadline.remaining(&budget)?;
    let phase1 = phase1?;

    let (space_rec, base_head, base_digest, base_read) = match phase1 {
        EditPhase1Read::Replayed(replayed, pending_taint) => {
            pending_taint.commit(ctx.auth());
            return Ok(replayed.into_committed(true));
        }
        EditPhase1Read::Proceed {
            space_rec,
            base_head,
            base_digest,
            base_read,
        } => (space_rec, base_head, base_digest, base_read),
    };

    let raw_bytes = match base_read {
        EditBaseRead::Guarded(plan) => {
            let pub_id = plan.publication_id().to_owned();
            let outcome = deadline
                .prepare(&budget, || plan.read_verified_or_not_found_async())
                .await?;
            ctx.budget.remaining = deadline.remaining(&budget)?;
            store
                .resolve_local_read_outcome(
                    &space_rec.scope.space_id,
                    &pub_id,
                    outcome,
                    Some(&ctx.budget),
                )
                .await?
        }
        EditBaseRead::Lookup => {
            deadline
                .prepare(&budget, || {
                    store.read_verified_blob_with_budget(
                        &space_rec.scope,
                        base_digest,
                        Some(&ctx.budget),
                    )
                })
                .await?
        }
    };
    deadline.remaining(&budget)?;
    let base_carrier = String::from_utf8(raw_bytes).map_err(|_| {
        internal_not_committed(
            "corrupt_note_utf8",
            "canonical note carrier is not valid UTF-8",
        )
    })?;

    let new_carrier = notarium_syntax::patch::apply(&base_carrier, &request.input.plan)?;
    let preparsed_hdr = if base_head.doc_class != DocClass::EncryptedNote {
        enforce_protected_frontmatter_unchanged_with_header(
            &base_carrier,
            &new_carrier,
            base_head.doc_class,
        )?
    } else {
        None
    };

    let mut reservation_opt = None;
    if let Some(interceptor) = store.inner.collab_interceptor.get()
        && base_head.doc_class == DocClass::UserDoc
    {
        if let Some(res) = interceptor.try_closed_room_reservation(
            ctx.scope(),
            &request.input.note,
            &request.identity,
        ) {
            reservation_opt = Some(CarrierRoomWrite::Reserved(res));
        } else {
            let (body_plan, header_mut) = build_collab_edit_payload(
                &request.input.note,
                &base_carrier,
                &new_carrier,
                &request.input.plan,
                base_head.doc_class,
                &base_head.head_rev_id,
            )?;
            ctx.budget.remaining = deadline.remaining(&budget)?;
            let mut dispatched = false;
            let response = deadline
                .wait(&budget, || async {
                    dispatched = true;
                    interceptor
                        .intercept(InterceptedMutation {
                            context: ctx.clone(),
                            identity: request.identity.clone(),
                            preconditions: request.preconditions.clone(),
                            payload: InterceptedPayload::EditNote {
                                note: request.input.note.clone(),
                                plan: request.input.plan.clone(),
                                body: body_plan,
                                header: header_mut,
                            },
                        })
                        .await
                })
                .await;
            let unknown = || {
                crate::codec::unknown_commit_outcome(
                    "edit_room_outcome_unknown",
                    "the room may have applied the note edit",
                )
            };
            match response.map_err(|err| if dispatched { unknown() } else { err })?? {
                InterceptionResult::Applied(outcome) => match *outcome {
                    InterceptedOutcome::NoteRevision(committed)
                        if committed.value.note == request.input.note
                            && committed.receipt.scope() == ctx.scope() =>
                    {
                        return Ok(committed);
                    }
                    _ => return Err(missing_applied_outcome()),
                },
                InterceptionResult::Conflict(err) => {
                    // A concurrent attempt can commit after phase one and before the room
                    // checks this request's original body identity.
                    if matches!(err, DomainError::RevisionConflict { .. })
                        && let Some(replayed) = replay_command::<StoredCommittedNoteRevV1>(
                            store, &ctx, deadline, &idemp,
                        )
                        .await?
                    {
                        return Ok(replayed.into_committed(true));
                    }
                    return Err(err.into());
                }
                InterceptionResult::ClosedRoomReservation(res) => {
                    reservation_opt = Some(CarrierRoomWrite::Reserved(res));
                }
            }
        }
    }

    let info = analyze_and_prepare_carrier_async(
        deadline,
        &budget,
        &new_carrier,
        base_head.doc_class,
        &base_head.slug,
        store.blob_codec(),
        preparsed_hdr,
    )
    .await?;
    let ticket = deadline
        .wait(&budget, || {
            store.stage_blob_for_batch(
                &space_rec.scope,
                space_rec.active_epoch,
                &info.prepared_blob,
                ctx.canonical_effect(),
            )
        })
        .await??;

    let intent = build_carrier_replacement_intent(
        store,
        &space_rec.scope,
        space_rec.active_epoch,
        Some(idemp),
        "edit_note",
        ctx.auth().clone(),
        request.identity,
        request.preconditions,
        request.input.note,
        base_head.head_rev_id,
        CarrierReplacement::Edit,
        info,
        ticket,
        reservation_opt,
    );

    ctx.budget.remaining = deadline.remaining(&budget)?;
    let (stored, replayed) = store
        .submit_write_command_until_with_replay::<StoredCommittedNoteRevV1>(
            &ctx.budget,
            deadline.at,
            intent,
            Some(active_op_guard),
        )
        .await?;
    Ok(stored.into_committed(replayed))
}

pub(crate) enum CarrierRoomWrite {
    Reserved(notarium_core::ports::ClosedRoomReservation),
    Accepted(crate::peers::RoomCarrierTransition),
}

enum CarrierRoomCommit {
    Direct { has_closed_session: bool },
    Accepted(crate::peers::RoomCarrierTransition),
}

async fn prepare_carrier_room_tx(
    tx: &mut BackendConn<'_>,
    item_ctx: &mut crate::writer::ItemExecCtx,
    fences: &crate::RoomFenceTable,
    room: Option<CarrierRoomWrite>,
    identity: &CommandIdentity,
    note: &NoteId,
) -> Result<CarrierRoomCommit, PortError> {
    let scope = item_ctx.scope.clone();
    let state = match room {
        Some(CarrierRoomWrite::Accepted(transition)) => {
            return Ok(CarrierRoomCommit::Accepted(transition));
        }
        Some(CarrierRoomWrite::Reserved(reservation)) => {
            fences
                .stage_reservation(item_ctx, &scope, note, reservation, identity)
                .await?;
            crate::domain::common::durable_note_room_state_tx(tx, &scope.space_id, note).await?
        }
        None => {
            crate::domain::common::check_note_room_direct_write_tx(tx, fences, &scope, note).await?
        }
    };
    Ok(CarrierRoomCommit::Direct {
        has_closed_session: state.require_writable()?,
    })
}

impl CarrierRoomCommit {
    #[allow(clippy::too_many_arguments)]
    async fn commit(
        self,
        tx: &mut BackendConn<'_>,
        item_ctx: &mut crate::writer::ItemExecCtx,
        store: &CanonicalStore,
        note: &NoteId,
        base: &RevisionId,
        revision: &RevisionId,
        seq: SpaceSeq,
    ) -> Result<(), PortError> {
        match self {
            Self::Accepted(transition) => {
                transition
                    .commit_revision(tx, item_ctx, store, note, base, revision, seq, None)
                    .await?;
            }
            Self::Direct {
                has_closed_session: true,
            } => {
                crate::domain::common::sync_closed_collab_session_on_direct_write_tx(
                    tx,
                    &item_ctx.scope.space_id,
                    note,
                    revision,
                    seq,
                )
                .await?;
            }
            Self::Direct {
                has_closed_session: false,
            } => (),
        }
        Ok(())
    }
}

// The project of a note may change without advancing its own revision.
fn check_confirmed_source(
    confirmed: Option<&ConfirmedChatStep>,
    head: &NoteHeadRow,
    facts: &ResourceFacts,
) -> Result<(), PortError> {
    let Some(step) = confirmed else {
        return Ok(());
    };
    if step.witness().effect_kind() == ConfirmedEffectKind::AppendMemory {
        // The memory writer checks the exact slot and its owning project.
        return Ok(());
    }
    let project = step
        .source_project()
        .ok_or_else(|| DomainError::validation(ValidationReason::InvalidAuthority))?;
    if facts.project.as_ref() != project.as_option() {
        return Err(DomainError::RevisionConflict {
            current: head.head_rev_id.clone(),
            lineage: None,
        }
        .into());
    }
    Ok(())
}

pub(crate) enum CarrierReplacement {
    Edit,
    Rename(String, String),
    RestartMemory,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_carrier_replacement_intent(
    store: &CanonicalStore,
    scope: &notarium_core::model::HistoryScope,
    active_epoch: notarium_core::ids::LeaseEpoch,
    idemp: Option<crate::writer::CommandIdentitySpec>,
    command_kind: &'static str,
    auth: notarium_core::auth::EngineAuthContext,
    identity: CommandIdentity,
    preconditions: Preconditions,
    note_id: NoteId,
    expected_base_rev: RevisionId,
    operation: CarrierReplacement,
    info: PreparedCarrierInfo,
    ticket: crate::blobs::StagedBlobTicket,
    reservation_opt: Option<CarrierRoomWrite>,
) -> PreparedWriteIntent {
    let scope_cl = scope.clone();
    let confirmed = idemp
        .as_ref()
        .and_then(|id| id.confirmed_chat_step())
        .cloned();
    let staged_bytes = ticket.compressed_size;
    let room_store = store.clone();

    PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: idemp,
        source_note_ids: vec![note_id.clone()],
        staged_bytes,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                auth.authorize_space_write(&item_ctx.space)?;
                let head = load_note_head_row_tx(tx, &scope_cl.space_id, &note_id).await?;
                let restarting = matches!(operation, CarrierReplacement::RestartMemory);
                let expected_lifecycle = if restarting {
                    Lifecycle::Trashed
                } else {
                    Lifecycle::Active
                };
                if head.lifecycle != expected_lifecycle
                    || (restarting && head.doc_class != DocClass::AgentMemory)
                {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let (facts, anc) = head
                    .resource_facts_tx(tx, &item_ctx.space, &item_ctx.root_folder_id, true)
                    .await?;
                if command_kind == "append_memory" {
                    auth.authorize_memory_slot_write(&facts, &facts)?;
                } else {
                    auth.authorize_direct_write(&facts, &facts)?;
                }
                check_confirmed_source(confirmed.as_deref(), &head, &facts)?;
                check_ability_scope(&facts, &anc, preconditions.ability_scope.as_ref())?;

                let room = prepare_carrier_room_tx(
                    tx,
                    item_ctx,
                    &room_store.inner.room_fences,
                    reservation_opt,
                    &identity,
                    &note_id,
                )
                .await?;
                if head.head_rev_id != expected_base_rev {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                if let Some(prec_rev) = &preconditions.revision
                    && *prec_rev != head.head_rev_id
                {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                check_collab_preconditions_tx(tx, &scope_cl.space_id, &note_id, &preconditions)
                    .await?;
                let current_schema = load_current_space_schema_tx(tx, &scope_cl.space_id).await?;
                if matches!(operation, CarrierReplacement::Edit) {
                    check_schema_revision_precondition(
                        &current_schema,
                        &preconditions.schema_revision,
                    )?;
                }

                let (final_slug, final_slug_fold) = match &operation {
                    CarrierReplacement::Rename(slug, folded) => {
                        super::folder_cover::validate_slug_change(
                            &head.slug_fold,
                            folded,
                            slug,
                            anc.cover_note.as_ref() == Some(&note_id),
                        )?;
                        (slug.clone(), folded.clone())
                    }
                    _ => (head.slug.clone(), head.slug_fold.clone()),
                };
                if restarting || final_slug_fold != head.slug_fold {
                    super::common::check_note_sibling_collision_tx(
                        tx,
                        &item_ctx.space,
                        &item_ctx.root_folder_id,
                        Some(&auth),
                        &head.parent_folder_id,
                        &final_slug,
                        &final_slug_fold,
                        Some(&note_id),
                        true,
                    )
                    .await?;
                    super::common::check_note_portable_folder_collision_tx(
                        tx,
                        &item_ctx.space,
                        &item_ctx.root_folder_id,
                        Some(&auth),
                        &head.parent_folder_id,
                        &final_slug,
                        &final_slug_fold,
                        true,
                    )
                    .await?;
                }

                let seq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let digest = info.prepared_blob.digest;

                item_ctx.record_staged_ticket(ticket.clone());
                activate_and_bind_blob_ref_tx(
                    tx,
                    &item_ctx.scope,
                    item_ctx.active_epoch,
                    &BlobReferenceClaim {
                        ticket,
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: note_id.as_str().to_owned(),
                        owner_rev_id: new_rev.as_str().to_owned(),
                        resource_key: "carrier".to_owned(),
                    },
                    seq,
                )
                .await?;
                let room_grant =
                    matches!(&room, CarrierRoomCommit::Accepted(_)).then(|| auth.grant().clone());
                room.commit(
                    tx,
                    item_ctx,
                    &room_store,
                    &note_id,
                    &head.head_rev_id,
                    &new_rev,
                    seq,
                )
                .await?;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET lifecycle_state = 'active', slug = ?, slug_fold = ?, title = ?, title_fold = ?,
                                 head_rev_id = ?, content_blake3 = ?, byte_size = ?,
                                 updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?, last_actor_id = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(&final_slug)
                        .bind(&final_slug_fold)
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_update_note_head", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET lifecycle_state = 'active', slug = $1, slug_fold = $2, title = $3, title_fold = $4,
                                 head_rev_id = $5, content_blake3 = $6, byte_size = $7,
                                 updated_seq = $8, updated_at_sec = $9, updated_at_nsec = $10, last_actor_id = $11
                             WHERE space_id = $12 AND note_id = $13",
                        )
                        .bind(&final_slug)
                        .bind(&final_slug_fold)
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_update_note_head", err.to_string())
                        })?;
                    }
                }

                if final_slug_fold != head.slug_fold || info.title_fold != head.title_fold {
                    insert_note_alias_tx(
                        tx,
                        &scope_cl.space_id,
                        &head.parent_folder_id,
                        &head.slug_fold,
                        &head.title_fold,
                        &note_id,
                        seq,
                    )
                    .await?;
                }

                let eval_fields = if head.doc_class == DocClass::EncryptedNote {
                    BTreeMap::new()
                } else {
                    evaluate_fields_with_schema(
                        info.raw_fields.as_ref(),
                        info.diagnostics.first(),
                        current_schema.as_ref().map(|s| &s.fields),
                    )
                };

                let run_opt = extract_agent_run_from_auth(&auth);
                let changed_fields =
                    changed_revision_fields_tx(tx, &scope_cl, &head.head_rev_id, &eval_fields)
                        .await?;
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        memory_slot: head.memory_slot.clone(),
                        folder_page: anc.cover_note.as_ref() == Some(&note_id),
                        note_id: note_id.clone(),
                        parent_folder_id: head.parent_folder_id,
                        is_root_child: anc.is_root_child,
                        slug: final_slug,
                        slug_fold: final_slug_fold,
                        title: info.title,
                        doc_class: head.doc_class,
                        lifecycle: Lifecycle::Active,
                        visibility_mask: head.visibility_mask,
                        byte_size: info.byte_size,
                        content_digest: Some(digest),
                        schema_revision: current_schema.map(|s| s.schema_revision),
                        raw_fields: info.raw_fields,
                        evaluated_fields: eval_fields,
                        diagnostics: info.diagnostics,
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &new_rev,
                    "note",
                    note_id.as_str(),
                    seq,
                    seq,
                    Some(&head.head_rev_id),
                    None,
                    Some(digest),
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope_cl,
                        run_id,
                        auth.principal(),
                        seq,
                        seq,
                        now_ts,
                    )
                    .await?;
                }

                let op_kind = match operation {
                    CarrierReplacement::Rename(..) => "rename",
                    CarrierReplacement::Edit => "edit",
                    CarrierReplacement::RestartMemory => "restore",
                };

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl.clone(),
                    range,
                    command_kind,
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: note_id.clone(),
                            revision: new_rev.clone(),
                            rank_version: note_rank_version_digest(&new_rev, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: head.doc_class,
                            changed_fields,
                        }],
                    },
                    vec![note_id.clone()],
                )?;

                let receipt = MutationReceiptToken::new(scope_cl.clone(), seq)?;
                let stored_resp = StoredCommittedNoteRevV1 {
                    value: NoteRevision {
                        note: note_id.clone(),
                        revision: new_rev.clone(),
                    },
                    receipt,
                    originating_grant: None,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;
                let receipt_detail_blob = room_grant
                    .as_ref()
                    .map(|grant| {
                        CanonicalStore::encode_command_outcome(&StoredCommittedNoteRevV1 {
                            originating_grant: Some(grant.clone()),
                            ..stored_resp.clone()
                        })
                    })
                    .transpose()?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: command_kind.to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "note".to_owned(),
                        entity_id: note_id.as_str().to_owned(),
                        op_kind: op_kind.to_owned(),
                        rev_id: new_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: Some(head.doc_class),
                        folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: vec![note_id],
                    response_bytes: resp_bytes,
                    receipt_only: false,
                })
            })
        }),
    }
}

pub(crate) async fn delete_note_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<DeleteNote>,
    vault: Option<Box<VaultWrite>>,
) -> Result<Committed<NoteRevision>, PortError> {
    if vault.is_some() && request.input.disposition != DeleteDisposition::Trash {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    if ctx.confirmed_chat_step().is_some() && request.input.disposition != DeleteDisposition::Trash
    {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if request.input.disposition == DeleteDisposition::Purge {
        return crate::domain::purge::purge_note_impl(store, ctx, request).await;
    }
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "delete_note");

    if vault.is_none() && request.input.disposition == DeleteDisposition::Trash {
        super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    } else {
        validate_mutation_identity(&ctx, &request.identity)?;
    }
    super::common::reject_schema_precondition(&request.preconditions)?;
    if let Some(vault) = &vault {
        deadline
            .prepare(&ctx.budget, || vault.require_current_binding(store, &ctx))
            .await?;
    }
    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let disp_tag = match request.input.disposition {
        DeleteDisposition::Trash => "trash_note",
        DeleteDisposition::Restore => "restore_note",
        DeleteDisposition::Purge => unreachable!(),
    };
    let note = &request.input.note;
    let fp = format!("{disp_tag}={note}");
    let mut idemp = derive_command_identity_spec(&ctx, &request.identity, disp_tag, fp.as_bytes())
        .with_preconditions(&request.preconditions)
        .with_confirmed_chat_step(&ctx, disp_tag)
        .for_note(ctx.auth(), note);

    if let Some(vault) = &vault {
        vault.bind_command(&mut idemp)?;
    }
    let mut intent = build_trash_or_restore_intent(
        store,
        &space_rec.scope,
        space_rec.active_epoch,
        Some(idemp),
        ctx.auth().clone(),
        request.preconditions,
        request.input,
    );
    if let Some(vault) = vault {
        intent = vault.wrap(ctx.clone(), intent, None);
    }

    let (stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedNoteRevV1>(store, &ctx.budget, intent)
        .await?;
    Ok(stored.into_committed(replayed))
}

/// A relocation or lifecycle revision keeps the carrier bytes and collaborative lineage.
async fn advance_collab_metadata_revision_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
    previous: &RevisionId,
    next: &RevisionId,
    seq: SpaceSeq,
) -> Result<(), PortError> {
    match tx {
        BackendConn::Sqlite(conn) => sqlx::query(
            "UPDATE collab_sessions SET carrier_rev_id = ?, updated_seq = ?
             WHERE space_id = ? AND note_id = ? AND carrier_rev_id = ?",
        )
        .bind(next.as_str())
        .bind(seq.get() as i64)
        .bind(space_id.as_str())
        .bind(note_id.as_str())
        .bind(previous.as_str())
        .execute(&mut **conn)
        .await
        .map(|_| ()),
        BackendConn::Postgres(conn) => sqlx::query(
            "UPDATE collab_sessions SET carrier_rev_id = $1, updated_seq = $2
             WHERE space_id = $3 AND note_id = $4 AND carrier_rev_id = $5",
        )
        .bind(next.as_str())
        .bind(seq.get() as i64)
        .bind(space_id.as_str())
        .bind(note_id.as_str())
        .bind(previous.as_str())
        .execute(&mut **conn)
        .await
        .map(|_| ()),
    }
    .map_err(|err| internal_not_committed("advance_collab_metadata_revision", err.to_string()))
}

fn build_trash_or_restore_intent(
    store: &CanonicalStore,
    scope: &notarium_core::model::HistoryScope,
    active_epoch: notarium_core::ids::LeaseEpoch,
    idemp: Option<crate::writer::CommandIdentitySpec>,
    auth: notarium_core::auth::EngineAuthContext,
    preconditions: Preconditions,
    input: DeleteNote,
) -> PreparedWriteIntent {
    let scope_cl = scope.clone();
    let confirmed = idemp
        .as_ref()
        .and_then(|id| id.confirmed_chat_step())
        .cloned();
    let room_fences = std::sync::Arc::clone(&store.inner.room_fences);
    let note_id = input.note.clone();

    PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: idemp,
        source_note_ids: vec![note_id.clone()],
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope_cl.space_id).await?;
                auth.authorize_space_write(&live_space.space)?;
                let head = load_note_head_row_tx(tx, &scope_cl.space_id, &note_id).await?;
                if head.lifecycle == Lifecycle::Purged {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let require_active_folders = input.disposition == DeleteDisposition::Restore;
                let (facts, anc) = head
                    .resource_facts_tx(
                        tx,
                        &live_space.space,
                        &live_space.root_folder_id,
                        require_active_folders,
                    )
                    .await?;
                auth.authorize_direct_write(&facts, &facts)?;
                check_confirmed_source(confirmed.as_deref(), &head, &facts)?;
                check_ability_scope(&facts, &anc, preconditions.ability_scope.as_ref())?;

                if let Some(prec_rev) = &preconditions.revision
                    && *prec_rev != head.head_rev_id
                {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                check_collab_preconditions_tx(tx, &scope_cl.space_id, &note_id, &preconditions)
                    .await?;

                let (target_lc, op_kind, cmd_kind) = match input.disposition {
                    DeleteDisposition::Trash => {
                        if head.lifecycle != Lifecycle::Active {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidState).into()
                            );
                        }
                        if is_note_room_active_tx(tx, &room_fences, &scope_cl, &note_id).await? {
                            return Err(unavailable_retryable(
                                "trash_blocked_by_active_room",
                                "cannot trash note while live collaborative room is active",
                                std::time::Duration::from_millis(50),
                            ));
                        }
                        (Lifecycle::Trashed, "trash", "trash_note")
                    }
                    DeleteDisposition::Restore => {
                        if head.lifecycle != Lifecycle::Trashed {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidState).into()
                            );
                        }
                        let mut hidden_collision = false;
                        match super::common::check_note_sibling_collision_tx(
                            tx,
                            &item_ctx.space,
                            &item_ctx.root_folder_id,
                            Some(&auth),
                            &head.parent_folder_id,
                            &head.slug,
                            &head.slug_fold,
                            Some(&note_id),
                            true,
                        )
                        .await
                        {
                            Ok(()) => {}
                            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                                hidden_collision = true;
                            }
                            Err(err) => return Err(err),
                        }
                        match super::common::check_note_portable_folder_collision_tx(
                            tx,
                            &item_ctx.space,
                            &item_ctx.root_folder_id,
                            Some(&auth),
                            &head.parent_folder_id,
                            &head.slug,
                            &head.slug_fold,
                            true,
                        )
                        .await
                        {
                            Ok(()) => {}
                            Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                                hidden_collision = true;
                            }
                            Err(err) => return Err(err),
                        }
                        enforce_abilities_folder_note_cap_tx(
                            tx,
                            &live_space,
                            &anc,
                            head.doc_class,
                            Some(&note_id),
                        )
                        .await?;
                        if hidden_collision {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        (Lifecycle::Active, "restore", "restore_note")
                    }
                    DeleteDisposition::Purge => unreachable!(),
                };

                let digest = head.content_digest.ok_or_else(|| {
                    internal_not_committed("note_missing_digest", "non-purged note lacks digest")
                })?;

                if is_note_purge_fenced_tx(tx, &scope_cl.space_id, note_id.as_str()).await? {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let bytes = load_revision_metadata_tx(tx, &scope_cl, &head.head_rev_id).await?;
                let prev = match RevisionMetadataEnvelope::decode(&bytes)?.payload {
                    RevisionMetadataPayload::Note(meta) if meta.note_id == note_id => meta,
                    _ => {
                        return Err(internal_not_committed(
                            "invalid_note_head",
                            "current revision does not identify the note",
                        ));
                    }
                };

                let was_bound = anc.cover_note.as_ref() == Some(&note_id);
                let folder_page = was_bound || prev.folder_page;
                let cover_target = if was_bound || (folder_page && target_lc == Lifecycle::Active) {
                    let target = (target_lc == Lifecycle::Active).then_some(&note_id);
                    (anc.cover_note.as_ref() != target).then_some(target)
                } else {
                    None
                };
                if cover_target.is_some() {
                    super::folder_cover::authorize_cover_folder_mutation_tx(
                        tx,
                        &live_space.space,
                        &auth,
                        &head.parent_folder_id,
                        target_lc == Lifecycle::Active,
                    )
                    .await?;
                }
                let total_seqs = if cover_target.is_some() { 2 } else { 1 };
                let (_first_seq, visibility_seq) = item_ctx.preview_seq_range(total_seqs)?;
                let seq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let vis_i64 = visibility_seq.get() as i64;
                let lc_str = lifecycle_to_db(target_lc);

                bind_existing_active_blob_ref_tx(
                    tx,
                    &scope_cl.space_id,
                    BlobOwnerKind::NoteRevision,
                    note_id.as_str(),
                    new_rev.as_str(),
                    "carrier",
                    digest,
                    seq,
                )
                .await?;

                advance_collab_metadata_revision_tx(
                    tx,
                    &scope_cl.space_id,
                    &note_id,
                    &head.head_rev_id,
                    &new_rev,
                    seq,
                )
                .await?;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET lifecycle_state = ?, head_rev_id = ?, updated_seq = ?,
                                 updated_at_sec = ?, updated_at_nsec = ?, last_actor_id = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(lc_str)
                        .bind(new_rev.as_str())
                        .bind(vis_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_trash_restore_note", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET lifecycle_state = $1, head_rev_id = $2, updated_seq = $3,
                                 updated_at_sec = $4, updated_at_nsec = $5, last_actor_id = $6
                             WHERE space_id = $7 AND note_id = $8",
                        )
                        .bind(lc_str)
                        .bind(new_rev.as_str())
                        .bind(vis_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_trash_restore_note", err.to_string())
                        })?;
                    }
                }

                let run_opt = extract_agent_run_from_auth(&auth);
                let cover_event = if let Some(cover) = cover_target {
                    let cover_seq = item_ctx.alloc_next_seq()?;
                    super::folder_cover::assign(
                        tx,
                        &scope_cl,
                        &head.parent_folder_id,
                        cover,
                        cover_seq,
                        visibility_seq,
                        auth.principal(),
                        run_opt.as_ref(),
                        now_ts,
                    )
                    .await?
                } else {
                    None
                };
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        memory_slot: head.memory_slot.clone(),
                        folder_page,
                        note_id: note_id.clone(),
                        parent_folder_id: head.parent_folder_id,
                        is_root_child: anc.is_root_child,
                        slug: head.slug,
                        slug_fold: head.slug_fold,
                        title: head.title,
                        doc_class: head.doc_class,
                        lifecycle: target_lc,
                        visibility_mask: head.visibility_mask,
                        byte_size: head.byte_size,
                        content_digest: Some(digest),
                        schema_revision: prev.schema_revision,
                        raw_fields: prev.raw_fields,
                        evaluated_fields: prev.evaluated_fields,
                        diagnostics: prev.diagnostics,
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &new_rev,
                    "note",
                    note_id.as_str(),
                    seq,
                    visibility_seq,
                    Some(&head.head_rev_id),
                    None,
                    Some(digest),
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope_cl,
                        run_id,
                        auth.principal(),
                        seq,
                        visibility_seq,
                        now_ts,
                    )
                    .await?;
                }

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, visibility_seq)?;
                let body = if cover_event.is_some() {
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::Structural,
                    }
                } else {
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: note_id.clone(),
                            revision: new_rev.clone(),
                            rank_version: note_rank_version_digest(&new_rev, None),
                            lifecycle: target_lc,
                            doc_class: head.doc_class,
                            changed_fields: BTreeMap::new(),
                        }],
                    }
                };
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl.clone(),
                    range,
                    cmd_kind,
                    body,
                    vec![note_id.clone()],
                )?;

                let receipt = MutationReceiptToken::new(scope_cl.clone(), visibility_seq)?;
                let stored_resp = StoredCommittedNoteRevV1 {
                    value: NoteRevision {
                        note: note_id.clone(),
                        revision: new_rev.clone(),
                    },
                    receipt,
                    originating_grant: None,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;
                let mut events = Vec::with_capacity(if cover_event.is_some() { 2 } else { 1 });
                events.push(BatchEventDraft {
                    space_seq: seq,
                    entity_type: "note".to_owned(),
                    entity_id: note_id.as_str().to_owned(),
                    op_kind: op_kind.to_owned(),
                    rev_id: new_rev,
                    lifecycle: target_lc,
                    doc_class: Some(head.doc_class),
                    folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                });
                if let Some(event) = cover_event {
                    events.push(event);
                }

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: cmd_kind.to_owned(),
                    events,
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: vec![note_id],
                    response_bytes: resp_bytes,
                    receipt_only: false,
                })
            })
        }),
    }
}

fn move_note_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    input: &MoveNote,
    preconditions: &Preconditions,
) -> crate::writer::CommandIdentitySpec {
    let fp = format!(
        "note={}\0parent={}\0slug={}",
        input.note.as_str(),
        input
            .parent
            .as_ref()
            .map(|p| p.as_str())
            .unwrap_or("<root>"),
        input.slug
    );
    derive_command_identity_spec(ctx, identity, "move_note", fp.as_bytes())
        .with_preconditions(preconditions)
        .with_confirmed_chat_step(ctx, "move_note")
        .for_move(ctx.auth(), &input.note, input.parent.as_ref())
}

fn move_note_to_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    note: &NoteId,
    slug_digest: ContentDigest,
    resolved: &super::folder_paths::ResolvedNoteDestination,
    root: &notarium_core::ids::FolderId,
    preconditions: &Preconditions,
) -> crate::writer::CommandIdentitySpec {
    let base_opt = resolved.base_option(root);
    let mut hash = blake3::Hasher::new();
    hash.update(b"move_note_to\0");
    match resolved {
        super::folder_paths::ResolvedNoteDestination::Existing(_) => {
            hash.update(b"existing\0");
        }
        super::folder_paths::ResolvedNoteDestination::EnsureSuffix { suffix, .. } => {
            hash.update(b"ensure_suffix\0");
            hash.update(suffix.as_bytes());
            hash.update(&[0]);
        }
    }
    let base = base_opt.as_ref().map_or("<root>", |id| id.as_str());
    for part in [note.as_str(), base] {
        hash.update(part.as_bytes());
        hash.update(&[0]);
    }
    hash.update(slug_digest.as_bytes());
    let unbound =
        derive_command_identity_spec(ctx, identity, "move_note", hash.finalize().as_bytes())
            .with_preconditions(preconditions)
            .with_confirmed_chat_step(ctx, "move_note");
    match resolved {
        super::folder_paths::ResolvedNoteDestination::Existing(_) => {
            unbound.for_move_at(ctx.auth(), note, Some(base_opt.as_ref().unwrap_or(root)))
        }
        super::folder_paths::ResolvedNoteDestination::EnsureSuffix { .. } => {
            unbound.for_move_at(ctx.auth(), note, None)
        }
    }
}

async fn check_move_pin(
    interceptor: &dyn notarium_core::ports::LiveCollabInterceptor,
    ctx: &SpaceContext,
    note: &NoteId,
) -> Result<(), PortError> {
    if let FilenamePin::Pinned { .. } = interceptor.filename_pin(ctx.clone(), note.clone()).await? {
        return Err(unavailable_retryable(
            "move_note_blocked_by_filename_pin",
            "cannot move note while live room holds a filename pin",
            std::time::Duration::from_millis(50),
        ));
    }
    Ok(())
}

fn validate_confirmed_move(
    ctx: &SpaceContext,
    note: &NoteId,
    revision: Option<&RevisionId>,
) -> Result<(), PortError> {
    if let Some(step) = ctx.confirmed_chat_step()
        && !step
            .move_source()
            .is_some_and(|source| &source.note == note && Some(&source.revision) == revision)
    {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    Ok(())
}

struct PreparedMoveBeforePin {
    head: NoteHeadRow,
    current: notarium_core::auth::ResourceFacts,
    source_anc: super::common::FolderAncestryFacts,
    folder_page: bool,
    verified_base: Option<super::folder_paths::VerifiedDestinationBase>,
}

/// Phase A of move/rename validation (shared by preflight before `FilenamePin`
/// and by the writer before `lock_move_pin_tx`). Never descends an `EnsureSuffix`
/// path before the room pin check.
#[allow(clippy::too_many_arguments)]
async fn prepare_move_before_pin_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    note_id: &NoteId,
    raw_slug: &str,
    new_slug_fold: &str,
    resolved: &super::folder_paths::ResolvedNoteDestination,
    preconditions: &Preconditions,
    confirmed_source: Option<&ConfirmedChatStep>,
    confirmed_dest: Option<&ConfirmedChatStep>,
    folders: &mut FolderAncestryCache,
) -> Result<PreparedMoveBeforePin, PortError> {
    auth.authorize_space_write(&space.space)?;
    if is_note_purge_fenced_tx(tx, &space.scope.space_id, note_id.as_str()).await? {
        return Err(DomainError::ResourceNotFound.into());
    }
    let head = load_note_head_row_tx(tx, &space.scope.space_id, note_id).await?;
    if head.lifecycle != Lifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    let (current, source_anc) = authorize_note_source_tx(
        tx,
        space,
        auth,
        &head,
        confirmed_source,
        preconditions.ability_scope.as_ref(),
    )
    .await?;
    let verified_base = if head.memory_slot.is_some() {
        if confirmed_dest.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        match resolved {
            super::folder_paths::ResolvedNoteDestination::Existing(parent)
                if parent != &head.parent_folder_id =>
            {
                return Err(DomainError::validation(ValidationReason::InvalidState).into());
            }
            _ => None,
        }
    } else {
        let verified = super::folder_paths::preflight_destination_base_tx(
            tx,
            space,
            auth,
            folders,
            resolved,
            confirmed_dest,
            head.doc_class,
            false,
        )
        .await?;
        if let super::folder_paths::ResolvedNoteDestination::Existing(parent) = resolved {
            authorize_note_destination_tx(
                tx,
                space,
                auth,
                &head,
                (&current, source_anc.clone()),
                (parent, None),
                preconditions.ability_scope.as_ref(),
            )
            .await?;
        }
        Some(verified)
    };
    if let Some(expected_rev) = &preconditions.revision
        && *expected_rev != head.head_rev_id
    {
        return Err(DomainError::RevisionConflict {
            current: head.head_rev_id,
            lineage: None,
        }
        .into());
    }
    check_collab_preconditions_tx(tx, &space.scope.space_id, note_id, preconditions).await?;
    let folder_page = if head.slug_fold == super::folder_cover::SLUG {
        crate::runtime::load_folder_head_row(tx, &space.scope.space_id, &head.parent_folder_id)
            .await?
            .cover_note_id
            .as_ref()
            == Some(note_id)
    } else {
        false
    };
    super::folder_cover::validate_slug_change(
        &head.slug_fold,
        new_slug_fold,
        raw_slug,
        folder_page,
    )?;
    Ok(PreparedMoveBeforePin {
        head,
        current,
        source_anc,
        folder_page,
        verified_base,
    })
}

/// Phase B of move/rename destination planning (writer-only, strictly AFTER
/// `lock_move_pin_tx`). Descends `EnsureSuffix` at most once.
#[allow(clippy::too_many_arguments)]
async fn finish_move_plan_after_pin_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    prepared: PreparedMoveBeforePin,
    resolved: &super::folder_paths::ResolvedNoteDestination,
    confirmed_dest: Option<&ConfirmedChatStep>,
    ability_scope: Option<&AbilityScope>,
    folders: &mut FolderAncestryCache,
) -> Result<
    (
        NoteHeadRow,
        bool,
        super::folder_paths::PlannedNoteDestination,
        super::common::FolderAncestryFacts,
    ),
    PortError,
> {
    let PreparedMoveBeforePin {
        head,
        current,
        source_anc,
        folder_page,
        verified_base,
    } = prepared;
    let (planned, after_anc) = if head.memory_slot.is_some() {
        ensure_fixed_memory_destination_stays_tx(
            tx,
            space,
            auth,
            &head,
            resolved,
            confirmed_dest.is_some(),
        )
        .await?;
        (
            super::folder_paths::PlannedNoteDestination::existing(head.parent_folder_id.clone()),
            source_anc,
        )
    } else {
        let planned = super::folder_paths::plan_note_destination_tx(
            tx,
            space,
            auth,
            folders,
            resolved,
            verified_base,
            confirmed_dest,
            head.doc_class,
            false,
        )
        .await?;
        let after_anc = authorize_note_destination_tx(
            tx,
            space,
            auth,
            &head,
            (&current, source_anc),
            (
                &planned.nearest_folder,
                planned.missing.first().map(|(_, key)| key.as_str()),
            ),
            ability_scope,
        )
        .await?;
        (planned, after_anc)
    };
    Ok((head, folder_page, planned, after_anc))
}

pub(crate) async fn move_note_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<MoveNote>,
    vault: Option<Box<VaultWrite>>,
) -> Result<Committed<NoteRevision>, PortError> {
    let deadline = super::common::CommandDeadline::start(&ctx.budget, "move_note");
    if let Some(vault) = &vault {
        validate_mutation_identity(&ctx, &request.identity)?;
        deadline
            .prepare(&ctx.budget, || vault.require_current_binding(store, &ctx))
            .await?;
    } else {
        super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    }
    super::common::reject_schema_precondition(&request.preconditions)?;
    validate_confirmed_move(
        &ctx,
        &request.input.note,
        request.preconditions.revision.as_ref(),
    )?;
    notarium_syntax::unicode::PortableFilename::note_slug(&request.input.slug)?;
    let new_slug_fold = normalize_slug_key(&request.input.slug)?;

    let mut idemp = move_note_identity(
        &ctx,
        &request.identity,
        &request.input,
        &request.preconditions,
    );
    if let Some(vault) = &vault {
        vault.bind_command(&mut idemp)?;
    }

    let (space_rec, pin) = if let Some(interceptor) = store.inner.collab_interceptor.get() {
        let space = match deadline
            .prepare(&ctx.budget, || {
                let ctx_pf = ctx.clone();
                let note_pf = request.input.note.clone();
                let slug_pf = request.input.slug.clone();
                let slug_fold_pf = new_slug_fold.clone();
                let parent_pf = request.input.parent.clone();
                let prec_pf = request.preconditions.clone();
                let confirmed_pf = idemp.confirmed_chat_step().cloned();
                let vault_pf = vault.as_deref().cloned();
                preflight_or_replay_tx::<StoredCommittedNoteRevV1, _, _>(
                    store,
                    &ctx,
                    &idemp,
                    move |tx, live_space| {
                        Box::pin(async move {
                            if let Some(vault) = &vault_pf {
                                vault.check(tx, &ctx_pf).await?;
                                vault.check_watch_fence()?;
                            }
                            let resolved = super::folder_paths::ResolvedNoteDestination::Existing(
                                parent_pf.unwrap_or_else(|| live_space.root_folder_id.clone()),
                            );
                            let mut folders = FolderAncestryCache::default();
                            prepare_move_before_pin_tx(
                                tx,
                                &live_space,
                                ctx_pf.auth(),
                                &note_pf,
                                &slug_pf,
                                &slug_fold_pf,
                                &resolved,
                                &prec_pf,
                                confirmed_pf.as_deref(),
                                confirmed_pf.as_deref(),
                                &mut folders,
                            )
                            .await?;
                            Ok(live_space)
                        })
                    },
                )
            })
            .await?
        {
            PreflightOrReplay::Replayed(replayed) => return Ok(replayed.into_committed(true)),
            PreflightOrReplay::Proceed(space) => space,
        };
        ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
        let pin = deadline
            .prepare(&ctx.budget, || {
                prepare_unpinned_move(store, interceptor.as_ref(), &ctx, &request.input.note)
            })
            .await?;
        (space, pin)
    } else {
        let space = deadline
            .prepare(&ctx.budget, || {
                store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
            })
            .await?;
        space.scope.check(ctx.scope())?;
        // A room may have opened since the vault inspected the disk move.
        let pin = if vault.is_some() {
            MovePin::RequireInactive(store.inner.room_fences.clone())
        } else {
            MovePin::Checked
        };
        (space, pin)
    };

    let mut intent = build_move_note_intent(
        &space_rec.scope,
        space_rec.active_epoch,
        Some(idemp),
        ctx.auth().clone(),
        request.preconditions,
        MetadataChange::Move(request.input),
        new_slug_fold,
        Ok(pin),
    );
    if let Some(vault) = vault {
        intent = vault.wrap(ctx.clone(), intent, None);
    }

    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    let (stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedNoteRevV1>(store, &ctx.budget, intent)
        .await?;
    Ok(stored.into_committed(replayed))
}

pub(crate) async fn move_note_to_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<MoveNoteTo>,
) -> Result<Committed<NotePlacement>, PortError> {
    let deadline = super::common::CommandDeadline::start(&ctx.budget, "move_note");
    super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    super::common::reject_schema_precondition(&request.preconditions)?;
    validate_confirmed_move(
        &ctx,
        &request.input.note,
        request.preconditions.revision.as_ref(),
    )?;
    notarium_syntax::unicode::PortableFilename::note_slug(&request.input.slug)?;
    let new_slug_fold = normalize_slug_key(&request.input.slug)?;

    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let resolved = super::folder_paths::parse_note_destination(
        &request.input.destination,
        &space_rec.root_folder_id,
    )?;
    if let Some(step) = ctx.confirmed_chat_step() {
        super::folder_paths::validate_confirmed_note_destination(step, &resolved, true)?;
    }

    let idemp = move_note_to_identity(
        &ctx,
        &request.identity,
        &request.input.note,
        notarium_syntax::content_digest(&request.input.slug),
        &resolved,
        &space_rec.root_folder_id,
        &request.preconditions,
    );

    let (space_rec, pin) = if let Some(interceptor) = store.inner.collab_interceptor.get() {
        let space = match deadline
            .prepare(&ctx.budget, || {
                let auth_pf = ctx.auth().clone();
                let note_pf = request.input.note.clone();
                let slug_pf = request.input.slug.clone();
                let slug_fold_pf = new_slug_fold.clone();
                let resolved_pf = resolved.clone();
                let prec_pf = request.preconditions.clone();
                let confirmed_pf = idemp.confirmed_chat_step().cloned();
                preflight_or_replay_tx::<StoredCommittedNotePlacementV1, _, _>(
                    store,
                    &ctx,
                    &idemp,
                    move |tx, live_space| {
                        Box::pin(async move {
                            let mut folders = FolderAncestryCache::default();
                            prepare_move_before_pin_tx(
                                tx,
                                &live_space,
                                &auth_pf,
                                &note_pf,
                                &slug_pf,
                                &slug_fold_pf,
                                &resolved_pf,
                                &prec_pf,
                                confirmed_pf.as_deref(),
                                confirmed_pf.as_deref(),
                                &mut folders,
                            )
                            .await?;
                            Ok(live_space)
                        })
                    },
                )
            })
            .await?
        {
            PreflightOrReplay::Replayed(replayed) => return Ok(replayed.into_committed(true)),
            PreflightOrReplay::Proceed(space) => space,
        };
        ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
        let pin = deadline
            .prepare(&ctx.budget, || {
                prepare_unpinned_move(store, interceptor.as_ref(), &ctx, &request.input.note)
            })
            .await?;
        (space, pin)
    } else {
        (space_rec, MovePin::Checked)
    };

    let intent = build_move_note_intent(
        &space_rec.scope,
        space_rec.active_epoch,
        Some(idemp),
        ctx.auth().clone(),
        request.preconditions,
        MetadataChange::MoveAt(request.input, resolved),
        new_slug_fold,
        Ok(pin),
    );

    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    let (stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedNotePlacementV1>(store, &ctx.budget, intent)
        .await?;
    Ok(stored.into_committed(replayed))
}

// A move can follow the creation or restoration of the same note in this batch.
enum MovePin {
    Checked,
    RequireInactive(Arc<super::RoomFenceTable>),
    UnpinnedAt {
        fences: Arc<super::RoomFenceTable>,
        observed_active_lease: Option<LeaseEpoch>,
    },
    PinnedAt {
        fences: Arc<super::RoomFenceTable>,
        filename: String,
        lease: LeaseEpoch,
    },
}

async fn prepare_unpinned_move(
    store: &CanonicalStore,
    interceptor: &dyn notarium_core::ports::LiveCollabInterceptor,
    ctx: &SpaceContext,
    note: &NoteId,
) -> Result<MovePin, PortError> {
    let fences = store.inner.room_fences.clone();
    let observed_active_lease = fences.observed_active_lease(ctx.scope(), note).await;
    check_move_pin(interceptor, ctx, note).await?;
    Ok(MovePin::UnpinnedAt {
        fences,
        observed_active_lease,
    })
}

async fn lock_move_pin_tx(
    tx: &mut BackendConn<'_>,
    scope: &notarium_core::model::HistoryScope,
    head: &NoteHeadRow,
    pin: MovePin,
) -> Result<Option<tokio::sync::OwnedMutexGuard<notarium_core::ports::RoomFenceState>>, PortError> {
    let (fences, expected_lease, expected_slug) = match pin {
        MovePin::Checked => return Ok(None),
        MovePin::RequireInactive(fences) => {
            if is_note_room_active_tx(tx, &fences, scope, &head.note_id).await? {
                return Err(move_pin_changed());
            }
            return Ok(None);
        }
        MovePin::UnpinnedAt {
            fences,
            observed_active_lease,
        } => (fences, observed_active_lease, None),
        MovePin::PinnedAt {
            fences,
            filename,
            lease,
        } => (fences, Some(lease), Some(filename)),
    };
    // Retain the per-note fence through the mutation. Reading the durable lease
    // inside the Space writer transaction covers takeover by another process.
    let guard = fences.lock_for_write(scope, &head.note_id)?;
    let active_lease = match tx {
        BackendConn::Sqlite(conn) => {
            sqlx::query_scalar::<_, i64>(
                "SELECT lease_epoch FROM collab_sessions
             WHERE space_id = ? AND note_id = ? AND room_state = 'active'",
            )
            .bind(scope.space_id.as_str())
            .bind(head.note_id.as_str())
            .fetch_optional(&mut **conn)
            .await
        }
        BackendConn::Postgres(conn) => {
            sqlx::query_scalar::<_, i64>(
                "SELECT lease_epoch FROM collab_sessions
             WHERE space_id = $1 AND note_id = $2 AND room_state = 'active'",
            )
            .bind(scope.space_id.as_str())
            .bind(head.note_id.as_str())
            .fetch_optional(&mut **conn)
            .await
        }
    }
    .map_err(|error| internal_not_committed("move_room_pin_lease", error.to_string()))?;
    if active_lease.is_some_and(|lease| {
        expected_lease.is_none_or(|exp| u64::try_from(lease).ok() != Some(exp.get()))
            || expected_slug.is_some_and(|filename| filename != head.slug)
    }) {
        return Err(move_pin_changed());
    }
    Ok(Some(guard))
}

fn move_pin_changed() -> PortError {
    unavailable_retryable(
        "move_note_pin_changed",
        "retry the move after checking the newly active room",
        std::time::Duration::from_millis(50),
    )
}

async fn prepare_batch_move_pin(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    input: &MoveNote,
) -> Result<MovePin, PortError> {
    let Some(interceptor) = store.inner.collab_interceptor.get() else {
        return Ok(MovePin::Checked);
    };
    match read_active_note_for_mutation(
        store,
        ctx,
        &input.note,
        &Preconditions::default(),
        NoteMutationAccess::Move(input.parent.clone()),
    )
    .await
    {
        Ok(_) => prepare_unpinned_move(store, interceptor.as_ref(), ctx, &input.note).await,
        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
            Ok(MovePin::RequireInactive(store.inner.room_fences.clone()))
        }
        Err(error) => Err(error),
    }
}

enum MetadataChange {
    Move(MoveNote),
    Rename(RenameNote),
    MoveAt(MoveNoteTo, super::folder_paths::ResolvedNoteDestination),
}

#[allow(clippy::too_many_arguments)]
fn build_move_note_intent(
    scope: &notarium_core::model::HistoryScope,
    active_epoch: notarium_core::ids::LeaseEpoch,
    idemp: Option<crate::writer::CommandIdentitySpec>,
    auth: notarium_core::auth::EngineAuthContext,
    preconditions: Preconditions,
    change: MetadataChange,
    new_slug_fold: String,
    pin: Result<MovePin, PortError>,
) -> PreparedWriteIntent {
    let scope_cl = scope.clone();
    let is_move = matches!(
        &change,
        MetadataChange::Move(_) | MetadataChange::MoveAt(..)
    );
    let confirmed = idemp
        .as_ref()
        .and_then(|id| id.confirmed_chat_step())
        .cloned();
    let placement_response = matches!(&change, MetadataChange::MoveAt(..));
    let note_id = match &change {
        MetadataChange::Move(mv) => &mv.note,
        MetadataChange::Rename(rename) => &rename.note,
        MetadataChange::MoveAt(mv, _) => &mv.note,
    }
    .clone();

    PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: idemp,
        source_note_ids: vec![note_id.clone()],
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope_cl.space_id).await?;
                let move_confirmed = is_move.then_some(confirmed.as_deref()).flatten();
                let (slug, resolved) = match change {
                    MetadataChange::Move(mv) => (
                        mv.slug,
                        super::folder_paths::ResolvedNoteDestination::Existing(
                            mv.parent.unwrap_or_else(|| item_ctx.root_folder_id.clone()),
                        ),
                    ),
                    MetadataChange::Rename(rename) => {
                        let parent = load_note_head_row_tx(tx, &scope_cl.space_id, &note_id)
                            .await?
                            .parent_folder_id;
                        (
                            rename.slug,
                            super::folder_paths::ResolvedNoteDestination::Existing(parent),
                        )
                    }
                    MetadataChange::MoveAt(mv, resolved) => (mv.slug, resolved),
                };
                let mut folders = FolderAncestryCache::default();
                let prepared = prepare_move_before_pin_tx(
                    tx,
                    &live_space,
                    &auth,
                    &note_id,
                    &slug,
                    &new_slug_fold,
                    &resolved,
                    &preconditions,
                    confirmed.as_deref(),
                    move_confirmed,
                    &mut folders,
                )
                .await?;
                let _pin_guard = lock_move_pin_tx(tx, &scope_cl, &prepared.head, pin?).await?;
                let (head, folder_page, planned, after_anc) = finish_move_plan_after_pin_tx(
                    tx,
                    &live_space,
                    &auth,
                    prepared,
                    &resolved,
                    move_confirmed,
                    preconditions.ability_scope.as_ref(),
                    &mut folders,
                )
                .await?;
                let creating_folders = !planned.missing.is_empty();
                let move_cover = folder_page
                    && (creating_folders || planned.nearest_folder != head.parent_folder_id);
                let dest_cover_changes = move_cover
                    && (creating_folders || after_anc.cover_note.as_ref() != Some(&note_id));
                if move_cover {
                    super::folder_cover::authorize_cover_folder_mutation_tx(
                        tx,
                        &live_space.space,
                        &auth,
                        &head.parent_folder_id,
                        true,
                    )
                    .await?;
                    if dest_cover_changes {
                        super::folder_cover::authorize_cover_folder_mutation_tx(
                            tx,
                            &live_space.space,
                            &auth,
                            &planned.nearest_folder,
                            true,
                        )
                        .await?;
                    }
                }

                let mut hidden_collision = false;
                if !creating_folders
                    && (planned.nearest_folder != head.parent_folder_id
                        || new_slug_fold != head.slug_fold)
                {
                    match super::common::check_note_sibling_collision_tx(
                        tx,
                        &live_space.space,
                        &item_ctx.root_folder_id,
                        Some(&auth),
                        &planned.nearest_folder,
                        &slug,
                        &new_slug_fold,
                        Some(&note_id),
                        true,
                    )
                    .await
                    {
                        Ok(()) => {}
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                            hidden_collision = true;
                        }
                        Err(err) => return Err(err),
                    }
                    match super::common::check_note_portable_folder_collision_tx(
                        tx,
                        &live_space.space,
                        &item_ctx.root_folder_id,
                        Some(&auth),
                        &planned.nearest_folder,
                        &slug,
                        &new_slug_fold,
                        true,
                    )
                    .await
                    {
                        Ok(()) => {}
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                            hidden_collision = true;
                        }
                        Err(err) => return Err(err),
                    }
                }
                if planned.missing.is_empty() && planned.nearest_folder != head.parent_folder_id {
                    enforce_abilities_folder_note_cap_tx(
                        tx,
                        &live_space,
                        &after_anc,
                        head.doc_class,
                        Some(&note_id),
                    )
                    .await?;
                }
                if hidden_collision {
                    return Err(DomainError::ResourceNotFound.into());
                }

                let digest = head.content_digest.ok_or_else(|| {
                    internal_not_committed("note_missing_digest", "active note lacks digest")
                })?;
                let prev_rev = read_immutable_revision_tx(
                    tx,
                    &scope_cl,
                    "note",
                    note_id.as_str(),
                    head.updated_seq,
                )
                .await?;
                let (prev_raw_fields, prev_eval_fields, prev_diags, prev_schema_rev) =
                    match prev_rev.map(|r| r.metadata.payload) {
                        Some(RevisionMetadataPayload::Note(nm)) => (
                            nm.raw_fields,
                            nm.evaluated_fields,
                            nm.diagnostics,
                            nm.schema_revision,
                        ),
                        _ => (None, BTreeMap::new(), Vec::new(), None),
                    };

                let final_title = if head.doc_class == DocClass::EncryptedNote {
                    slug.clone()
                } else {
                    head.title.clone()
                };
                let final_title_fold = normalize_title_key(&final_title);

                let total_seqs = planned.missing.len() as u64
                    + 1
                    + u64::from(move_cover)
                    + u64::from(dest_cover_changes);
                let (first_seq, visibility_seq) = item_ctx.preview_seq_range(total_seqs)?;
                let now_ts = now_utc_timestamp()?;
                let (dest_parent, folder_events) =
                    super::folder_paths::materialize_missing_folders_tx(
                        tx,
                        &live_space,
                        &auth,
                        &planned,
                        item_ctx,
                        visibility_seq,
                        now_ts,
                    )
                    .await?;
                let created_folders = !folder_events.is_empty();
                if created_folders {
                    check_created_ability_directory_tx(
                        tx,
                        &live_space,
                        &dest_parent,
                        head.doc_class,
                        preconditions.ability_scope.as_ref(),
                    )
                    .await?;
                }

                let seq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let vis_i64 = visibility_seq.get() as i64;

                bind_existing_active_blob_ref_tx(
                    tx,
                    &scope_cl.space_id,
                    BlobOwnerKind::NoteRevision,
                    note_id.as_str(),
                    new_rev.as_str(),
                    "carrier",
                    digest,
                    seq,
                )
                .await?;

                advance_collab_metadata_revision_tx(
                    tx,
                    &scope_cl.space_id,
                    &note_id,
                    &head.head_rev_id,
                    &new_rev,
                    seq,
                )
                .await?;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET parent_folder_id = ?, slug = ?, slug_fold = ?,
                                 title = ?, title_fold = ?, head_rev_id = ?,
                                 updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?, last_actor_id = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(dest_parent.as_str())
                        .bind(&slug)
                        .bind(&new_slug_fold)
                        .bind(&final_title)
                        .bind(&final_title_fold)
                        .bind(new_rev.as_str())
                        .bind(vis_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_move_note", err.to_string()))?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET parent_folder_id = $1, slug = $2, slug_fold = $3,
                                 title = $4, title_fold = $5, head_rev_id = $6,
                                 updated_seq = $7, updated_at_sec = $8, updated_at_nsec = $9, last_actor_id = $10
                             WHERE space_id = $11 AND note_id = $12",
                        )
                        .bind(dest_parent.as_str())
                        .bind(&slug)
                        .bind(&new_slug_fold)
                        .bind(&final_title)
                        .bind(&final_title_fold)
                        .bind(new_rev.as_str())
                        .bind(vis_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_move_note", err.to_string()))?;
                    }
                }

                if dest_parent != head.parent_folder_id || new_slug_fold != head.slug_fold {
                    insert_note_alias_tx(
                        tx,
                        &scope_cl.space_id,
                        &head.parent_folder_id,
                        &head.slug_fold,
                        &head.title_fold,
                        &note_id,
                        seq,
                    )
                    .await?;
                }

                let run_opt = extract_agent_run_from_auth(&auth);
                let mut cover_events = Vec::new();
                if move_cover {
                    let src_seq = item_ctx.alloc_next_seq()?;
                    if let Some(event) = super::folder_cover::assign(
                        tx,
                        &scope_cl,
                        &head.parent_folder_id,
                        None,
                        src_seq,
                        visibility_seq,
                        auth.principal(),
                        run_opt.as_ref(),
                        now_ts,
                    )
                    .await?
                    {
                        cover_events.push(event);
                    }
                    if dest_cover_changes {
                        let dst_seq = item_ctx.alloc_next_seq()?;
                        if let Some(event) = super::folder_cover::assign(
                            tx,
                            &scope_cl,
                            &dest_parent,
                            Some(&note_id),
                            dst_seq,
                            visibility_seq,
                            auth.principal(),
                            run_opt.as_ref(),
                            now_ts,
                        )
                        .await?
                        {
                            cover_events.push(event);
                        }
                    }
                }
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        memory_slot: head.memory_slot.clone(),
                        folder_page,
                        note_id: note_id.clone(),
                        parent_folder_id: dest_parent.clone(),
                        is_root_child: !created_folders && after_anc.is_root_child,
                        slug,
                        slug_fold: new_slug_fold,
                        title: final_title,
                        doc_class: head.doc_class,
                        lifecycle: Lifecycle::Active,
                        visibility_mask: head.visibility_mask,
                        byte_size: head.byte_size,
                        content_digest: Some(digest),
                        schema_revision: prev_schema_rev,
                        raw_fields: prev_raw_fields,
                        evaluated_fields: prev_eval_fields,
                        diagnostics: prev_diags,
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &new_rev,
                    "note",
                    note_id.as_str(),
                    seq,
                    visibility_seq,
                    Some(&head.head_rev_id),
                    None,
                    Some(digest),
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope_cl,
                        run_id,
                        auth.principal(),
                        first_seq,
                        visibility_seq,
                        now_ts,
                    )
                    .await?;
                }

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(first_seq, visibility_seq)?;
                let body = if created_folders || !cover_events.is_empty() {
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::Structural,
                    }
                } else {
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: note_id.clone(),
                            revision: new_rev.clone(),
                            rank_version: note_rank_version_digest(&new_rev, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: head.doc_class,
                            changed_fields: BTreeMap::new(),
                        }],
                    }
                };
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl.clone(),
                    range,
                    "move_note",
                    body,
                    vec![note_id.clone()],
                )?;

                let receipt = MutationReceiptToken::new(scope_cl.clone(), visibility_seq)?;
                let resp_bytes = if placement_response {
                    let stored_resp = StoredCommittedNotePlacementV1 {
                        value: NotePlacement {
                            note: note_id.clone(),
                            revision: new_rev.clone(),
                            parent: dest_parent,
                        },
                        receipt,
                    };
                    CanonicalStore::encode_command_outcome(&stored_resp)?
                } else {
                    let stored_resp = StoredCommittedNoteRevV1 {
                        value: NoteRevision {
                            note: note_id.clone(),
                            revision: new_rev.clone(),
                        },
                        receipt,
                        originating_grant: None,
                    };
                    CanonicalStore::encode_command_outcome(&stored_resp)?
                };
                let mut events = Vec::with_capacity(folder_events.len() + 1 + cover_events.len());
                events.extend(folder_events);
                events.push(BatchEventDraft {
                    space_seq: seq,
                    entity_type: "note".to_owned(),
                    entity_id: note_id.as_str().to_owned(),
                    op_kind: "move".to_owned(),
                    rev_id: new_rev,
                    lifecycle: Lifecycle::Active,
                    doc_class: Some(head.doc_class),
                    folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                });
                events.extend(cover_events);

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "move_note".to_owned(),
                    events,
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: vec![note_id],
                    response_bytes: resp_bytes,
                    receipt_only: false,
                })
            })
        }),
    }
}

pub(crate) async fn rename_note_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<RenameNote>,
) -> Result<Committed<NoteRevision>, PortError> {
    let deadline = super::common::CommandDeadline::start(&ctx.budget, "rename_note");
    super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    super::common::reject_schema_precondition(&request.preconditions)?;
    if request.input.title.is_some() && request.input.plan.is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidQuery).into());
    }
    notarium_syntax::unicode::PortableFilename::note_slug(&request.input.slug)?;
    let new_slug_fold = normalize_slug_key(&request.input.slug)?;

    let idemp = rename_identity(
        &ctx,
        &request.identity,
        &request.preconditions,
        &request.input.note,
        &request.input.slug,
        request.input.title.as_deref(),
        request
            .input
            .plan
            .as_ref()
            .map(notarium_syntax::patch::plan_digest),
    );

    let (mut space_rec, mut base_head) = match deadline
        .prepare(&ctx.budget, || {
            read_or_replay_active_note_for_mutation(
                store,
                &ctx,
                &idemp,
                &request.input.note,
                &request.preconditions,
                NoteMutationAccess::Current,
            )
        })
        .await?
    {
        PreflightOrReplay::Replayed(replayed) => return Ok(replayed.into_committed(true)),
        PreflightOrReplay::Proceed(loaded) => loaded,
    };

    let was_fenced = store
        .inner
        .room_fences
        .is_room_fenced(&space_rec.scope.space_id, &request.input.note);
    let move_pin = if let Some(interceptor) = store.inner.collab_interceptor.get() {
        let fences = store.inner.room_fences.clone();
        ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
        let (observed_active_lease, pin) = deadline
            .wait(&ctx.budget, || async {
                let lease = fences
                    .observed_active_lease(ctx.scope(), &request.input.note)
                    .await;
                let pin = interceptor
                    .filename_pin(ctx.clone(), request.input.note.clone())
                    .await?;
                Ok::<_, PortError>((lease, pin))
            })
            .await??;
        match pin {
            FilenamePin::Unpinned => MovePin::UnpinnedAt {
                fences,
                observed_active_lease,
            },
            FilenamePin::Pinned {
                note,
                filename,
                lease,
            } if note == request.input.note && filename == request.input.slug => {
                MovePin::PinnedAt {
                    fences,
                    filename,
                    lease,
                }
            }
            FilenamePin::Pinned { .. } => {
                return Err(unavailable_retryable(
                    "rename_note_blocked_by_filename_pin",
                    "cannot rename note slug while live room holds filename pin",
                    std::time::Duration::from_millis(50),
                ));
            }
        }
    } else {
        MovePin::Checked
    };

    if let Some(explicit_title) = &request.input.title {
        let trimmed = explicit_title.trim();
        if trimmed.is_empty() || trimmed.contains('\r') || trimmed.contains('\n') {
            return Err(DomainError::validation(ValidationReason::InvalidPathComponent).into());
        }
        if matches!(move_pin, MovePin::PinnedAt { .. }) {
            return Err(unavailable_retryable(
                "rename_note_blocked_by_filename_pin",
                "cannot rewrite note title while live room holds filename pin",
                std::time::Duration::from_millis(50),
            ));
        }
        if was_fenced
            || store
                .inner
                .room_fences
                .fenced_recovery_revision(
                    &space_rec.scope.space_id,
                    &request.input.note,
                    &base_head.head_rev_id,
                )
                .is_some()
        {
            ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
            let refreshed = match deadline
                .prepare(&ctx.budget, || {
                    read_or_replay_active_note_for_mutation(
                        store,
                        &ctx,
                        &idemp,
                        &request.input.note,
                        &request.preconditions,
                        NoteMutationAccess::Current,
                    )
                })
                .await?
            {
                PreflightOrReplay::Replayed(replayed) => return Ok(replayed.into_committed(true)),
                PreflightOrReplay::Proceed(loaded) => loaded,
            };
            space_rec = refreshed.0;
            base_head = refreshed.1;
        }
        if base_head.doc_class == DocClass::EncryptedNote && trimmed != request.input.slug {
            return Err(DomainError::UnsafePlaintextOutsideAgeFence.into());
        }
        if base_head.doc_class != DocClass::EncryptedNote {
            let base_digest = base_head.content_digest.ok_or_else(|| {
                internal_not_committed("active_note_missing_digest", "active note lacks digest")
            })?;
            let raw_bytes = deadline
                .wait(&ctx.budget, || {
                    store.read_verified_blob(&space_rec.scope, base_digest)
                })
                .await??;
            let base_carrier = String::from_utf8(raw_bytes).map_err(|_| {
                internal_not_committed("corrupt_note_utf8", "carrier not valid UTF-8")
            })?;
            let updated_carrier =
                apply_title_surgery_to_carrier(&base_carrier, base_head.doc_class, trimmed)?;
            let info = analyze_and_prepare_carrier_async(
                deadline,
                &ctx.budget,
                &updated_carrier,
                base_head.doc_class,
                &request.input.slug,
                store.blob_codec(),
                None,
            )
            .await?;
            let ticket = deadline
                .wait(&ctx.budget, || {
                    store.stage_blob_for_batch(
                        &space_rec.scope,
                        space_rec.active_epoch,
                        &info.prepared_blob,
                        ctx.canonical_effect(),
                    )
                })
                .await??;
            let intent = build_carrier_replacement_intent(
                store,
                &space_rec.scope,
                space_rec.active_epoch,
                Some(idemp),
                "rename_note",
                ctx.auth().clone(),
                request.identity,
                request.preconditions,
                request.input.note,
                base_head.head_rev_id,
                CarrierReplacement::Rename(request.input.slug, new_slug_fold),
                info,
                ticket,
                None,
            );
            let (stored, replayed) = store
                .submit_write_command_until_with_replay::<StoredCommittedNoteRevV1>(
                    &ctx.budget,
                    deadline.at,
                    intent,
                    None,
                )
                .await?;
            return Ok(stored.into_committed(replayed));
        }
    }

    if let Some(plan) = request.input.plan {
        if matches!(move_pin, MovePin::PinnedAt { .. }) {
            return Err(unavailable_retryable(
                "rename_note_blocked_by_filename_pin",
                "cannot rewrite note carrier while live room holds filename pin",
                std::time::Duration::from_millis(50),
            ));
        }
        if was_fenced
            || store
                .inner
                .room_fences
                .fenced_recovery_revision(
                    &space_rec.scope.space_id,
                    &request.input.note,
                    &base_head.head_rev_id,
                )
                .is_some()
        {
            ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
            let refreshed = match deadline
                .prepare(&ctx.budget, || {
                    read_or_replay_active_note_for_mutation(
                        store,
                        &ctx,
                        &idemp,
                        &request.input.note,
                        &request.preconditions,
                        NoteMutationAccess::Current,
                    )
                })
                .await?
            {
                PreflightOrReplay::Replayed(replayed) => return Ok(replayed.into_committed(true)),
                PreflightOrReplay::Proceed(loaded) => loaded,
            };
            space_rec = refreshed.0;
            base_head = refreshed.1;
        }
        let base_digest = base_head.content_digest.ok_or_else(|| {
            internal_not_committed("active_note_missing_digest", "active note lacks digest")
        })?;
        if base_digest != plan.base_content_hash {
            return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
        }
        let raw_bytes = deadline
            .wait(&ctx.budget, || {
                store.read_verified_blob(&space_rec.scope, base_digest)
            })
            .await??;
        let base_carrier = String::from_utf8(raw_bytes)
            .map_err(|_| internal_not_committed("corrupt_note_utf8", "carrier not valid UTF-8"))?;
        let updated_carrier = notarium_syntax::patch::apply(&base_carrier, &plan)?;
        let preparsed_hdr = if base_head.doc_class != DocClass::EncryptedNote {
            enforce_protected_frontmatter_unchanged_with_header(
                &base_carrier,
                &updated_carrier,
                base_head.doc_class,
            )?
        } else {
            None
        };
        let info = analyze_and_prepare_carrier_async(
            deadline,
            &ctx.budget,
            &updated_carrier,
            base_head.doc_class,
            &request.input.slug,
            store.blob_codec(),
            preparsed_hdr,
        )
        .await?;
        let ticket = deadline
            .wait(&ctx.budget, || {
                store.stage_blob_for_batch(
                    &space_rec.scope,
                    space_rec.active_epoch,
                    &info.prepared_blob,
                    ctx.canonical_effect(),
                )
            })
            .await??;
        let intent = build_carrier_replacement_intent(
            store,
            &space_rec.scope,
            space_rec.active_epoch,
            Some(idemp),
            "rename_note",
            ctx.auth().clone(),
            request.identity,
            request.preconditions,
            request.input.note,
            base_head.head_rev_id,
            CarrierReplacement::Rename(request.input.slug, new_slug_fold),
            info,
            ticket,
            None,
        );
        let (stored, replayed) = store
            .submit_write_command_until_with_replay::<StoredCommittedNoteRevV1>(
                &ctx.budget,
                deadline.at,
                intent,
                None,
            )
            .await?;
        return Ok(stored.into_committed(replayed));
    }

    // Pure slug rename without carrier body rewrite!
    let intent = build_move_note_intent(
        &space_rec.scope,
        space_rec.active_epoch,
        Some(idemp),
        ctx.auth().clone(),
        request.preconditions,
        MetadataChange::Rename(request.input),
        new_slug_fold,
        Ok(move_pin),
    );
    let (stored, replayed) = store
        .submit_write_command_until_with_replay::<StoredCommittedNoteRevV1>(
            &ctx.budget,
            deadline.at,
            intent,
            None,
        )
        .await?;
    Ok(stored.into_committed(replayed))
}

fn apply_title_surgery_to_carrier(
    carrier: &str,
    class: DocClass,
    new_title: &str,
) -> Result<String, PortError> {
    let hdr = notarium_syntax::frontmatter::analyze(carrier, class)?;
    let body = hdr.carrier.body;
    let markdown = notarium_syntax::markdown::analyze(carrier, body)?;
    let mut edits = Vec::new();
    let title = hdr.fields.as_ref().and_then(|fields| fields.get("title"));
    let heading = if let Some(title) = title {
        let plan = notarium_syntax::frontmatter::patch_frontmatter(
            carrier,
            class,
            &[FieldEdit::Set {
                key: "title".to_owned(),
                value: YamlValue::String(new_title.to_owned()),
            }],
        )?;
        edits.extend(
            plan.edits
                .into_iter()
                .map(|edit| (edit.origin, edit.bytes.0, edit.replacement)),
        );
        markdown
            .leading_h1(carrier, body)
            .filter(|heading| match title {
                YamlValue::String(title) if !title.trim().is_empty() => {
                    heading.title.trim() == title.trim()
                }
                _ => true,
            })
    } else {
        markdown.headings.iter().find(|heading| heading.level == 1)
    };
    let escaped_heading = escape_markdown_heading(new_title);
    if let Some(heading) = heading.filter(|heading| heading.title.trim() != new_title) {
        let start = heading.heading_span.start();
        let text = heading
            .heading_span
            .slice(carrier)?
            .trim_end_matches(['\r', '\n']);
        let span = ByteSpan::new(start, start + text.len())?;
        edits.push((
            CarrierEditOrigin::Body,
            span,
            format!("# {escaped_heading}"),
        ));
    } else if title.is_none() && heading.is_none() {
        let at = body.start();
        let eol = hdr.carrier.eol;
        let padding = if hdr.carrier.header.is_some()
            && !notarium_syntax::lines::ends_with_eol(&carrier[..at])
        {
            eol
        } else {
            ""
        };
        let after = if body.is_empty() { "" } else { eol };
        edits.push((
            CarrierEditOrigin::Body,
            ByteSpan::new(at, at)?,
            format!("{padding}# {escaped_heading}{eol}{after}"),
        ));
    }
    let plan = notarium_syntax::patch::plan(carrier, body, edits)?;
    notarium_syntax::patch::apply(carrier, &plan).map_err(PortError::from)
}

/// Escape inline Markdown syntax inside an ATX H1 heading so CommonMark /
/// GFM parsing recovers the exact literal `title` string.
fn escape_markdown_heading(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for ch in title.chars() {
        if matches!(
            ch,
            '\\' | '*' | '_' | '`' | '[' | ']' | '<' | '>' | '~' | '&' | '!' | '#'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
#[test]
fn rename_synchronizes_only_the_heading_used_as_title() {
    let matching = "---\r\ntitle: Guide\r\n---\r\n# Guide\r\nParagraph\r\n";
    let distinct = matching.replace("# Guide", "# First chapter");
    let delayed = matching.replace("# Guide", "Introductory paragraph\r\n\r\n# Guide");
    for (source, expected) in [
        (matching.to_owned(), matching.replace("Guide", "Updated")),
        (distinct.clone(), distinct.replacen("Guide", "Updated", 1)),
        (delayed.clone(), delayed.replacen("Guide", "Updated", 1)),
    ] {
        assert_eq!(
            apply_title_surgery_to_carrier(&source, DocClass::UserDoc, "Updated").unwrap(),
            expected
        );
    }

    for literal in [
        "Phase *beta*",
        "a_b_c",
        "`code` & [link](url) <tag> ~~strike~~ !img #tail \\slash",
    ] {
        let updated =
            apply_title_surgery_to_carrier("# Initial\n\nBody\n", DocClass::UserDoc, literal)
                .unwrap();
        let hdr = notarium_syntax::frontmatter::analyze(&updated, DocClass::UserDoc).unwrap();
        let md = notarium_syntax::markdown::analyze(&updated, hdr.carrier.body).unwrap();
        assert_eq!(
            md.headings.first().map(|h| h.title.trim()),
            Some(literal),
            "escaped H1 must round-trip exact literal title: {updated}"
        );
    }
}

// Retain only carrier versions named by a remaining edit. Each savepoint decides
// whether that version and class are the current head after preceding outcomes.
#[derive(Default)]
struct BatchEditSources {
    bytes: HashMap<(NoteId, ContentDigest), RequestedCarrier>,
    classes: HashMap<NoteId, BTreeSet<DocClass>>,
}

#[derive(Default)]
struct RequestedCarrier {
    remaining: usize,
    carrier: Option<Arc<str>>,
}

impl BatchEditSources {
    fn take_base(&mut self, note: &NoteId, digest: ContentDigest) -> Option<Arc<str>> {
        use std::collections::hash_map::Entry;
        let Entry::Occupied(mut entry) = self.bytes.entry((note.clone(), digest)) else {
            return None;
        };
        entry.get_mut().remaining -= 1;
        if entry.get().remaining == 0 {
            entry.remove().carrier
        } else {
            entry.get().carrier.clone()
        }
    }

    fn remember(&mut self, note: &NoteId, digest: ContentDigest, carrier: &str) {
        if let Some(slot) = self.bytes.get_mut(&(note.clone(), digest)) {
            slot.carrier.get_or_insert_with(|| Arc::from(carrier));
        }
    }
}

struct PreparedBatchEdit {
    variants: BTreeMap<DocClass, Result<PreparedCarrierInfo, PortError>>,
    ticket: Option<crate::blobs::StagedBlobTicket>,
}

// Only find candidate receipts here. The writer checks the current authority, hash, and
// status before returning a stored outcome at the item's position in the batch.
async fn batch_receipt_keys(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    keys: Vec<String>,
) -> Result<HashSet<String>, PortError> {
    if keys.is_empty() {
        return Ok(Default::default());
    }
    let scope = ctx.scope().clone();
    let actor = ctx.auth().principal().clone();
    store.with_read_tx_budget(Some(&ctx.budget), |tx| Box::pin(async move {
        let rows: Vec<String> = match tx {
            BackendConn::Sqlite(conn) => sqlx::query_scalar(
                "SELECT idempotency_key FROM command_receipts WHERE space_id=? AND history_incarnation=? AND actor_id=?
                 AND idempotency_key IN (SELECT value FROM json_each(?))",
            ).bind(scope.space_id.as_str()).bind(scope.incarnation.as_bytes().as_slice()).bind(actor.as_str())
             .bind(serde_json::to_string(&keys).map_err(|e| internal_not_committed("encode_batch_receipt_keys", e.to_string()))?).fetch_all(&mut **conn).await,
            BackendConn::Postgres(conn) => sqlx::query_scalar(
                "SELECT idempotency_key FROM command_receipts WHERE space_id=$1 AND history_incarnation=$2 AND actor_id=$3
                 AND idempotency_key=ANY($4)",
            ).bind(scope.space_id.as_str()).bind(scope.incarnation.as_bytes().as_slice()).bind(actor.as_str())
             .bind(&keys).fetch_all(&mut **conn).await,
        }.map_err(|err| crate::runtime::pg_read_error("lookup_batch_receipt_keys", err))?;
        Ok(rows.into_iter().collect())
    })).await
}

fn validate_batch_item(ctx: &SpaceContext, item: &Mutation<BatchItem>) -> Result<(), PortError> {
    let confirmable = matches!(
        &item.input,
        BatchItem::Create(_)
            | BatchItem::Edit(_)
            | BatchItem::Move(_)
            | BatchItem::Delete(DeleteNote {
                disposition: DeleteDisposition::Trash,
                ..
            })
    );
    if confirmable {
        super::common::validate_confirmable_mutation_identity(ctx, &item.identity)?;
    } else {
        validate_mutation_identity(ctx, &item.identity)?;
    }
    match &item.input {
        BatchItem::Create(cr) => validate_create_preconditions(&item.preconditions, cr.class),
        BatchItem::Move(_) | BatchItem::Delete(_) => {
            super::common::reject_schema_precondition(&item.preconditions)
        }
        BatchItem::Edit(_) => Ok(()),
    }
}

pub(crate) async fn accept_batch_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: AcceptBatch,
) -> Result<BatchResult<NoteRevision>, PortError> {
    let deadline = super::common::CommandDeadline::start(&ctx.budget, "accept_batch");
    if request.items.is_empty() && ctx.confirmed_chat_step().is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    let budget = ctx.budget.clone();
    let space_rec = deadline
        .wait(&budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&budget))
        })
        .await??;
    deadline.remaining(&budget)?;
    space_rec.scope.check(ctx.scope())?;
    store
        .inner
        .check_writer_epoch(&space_rec.scope.space_id, space_rec.active_epoch)?;
    if let Some(effect) = ctx.canonical_effect() {
        effect.check()?;
    }

    if request.items.is_empty() {
        ctx.auth().authorize_direct_space_write(&space_rec.space)?;
        return Ok(BatchResult {
            items: Vec::new(),
            committed_high_watermark: space_rec.last_seq,
        });
    }

    let intents = deadline
        .wait(&budget, || {
            prepare_batch_intents(store, &mut ctx, &space_rec, request, &deadline)
        })
        .await??;
    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    let (raw_outcomes, committed_high_watermark) = store
        .submit_write_batch::<StoredCommittedNoteRevV1>(
            &ctx.budget,
            &space_rec.scope.space_id,
            intents,
        )
        .await
        .map_err(|error| batch_error(error, false))?;

    batch_results(
        raw_outcomes,
        committed_high_watermark,
        StoredCommittedNoteRevV1::into_committed,
    )
}

fn can_write_batch_space(ctx: &SpaceContext, space: &crate::SpaceRecord) -> bool {
    ctx.auth()
        .authorize_direct_space_write(&space.space)
        .is_ok()
}

async fn prepare_batch_intents(
    store: &CanonicalStore,
    ctx: &mut SpaceContext,
    space_rec: &crate::SpaceRecord,
    request: AcceptBatch,
    deadline: &super::common::CommandDeadline,
) -> Result<Vec<PreparedWriteIntent>, PortError> {
    let space_write_ok = can_write_batch_space(ctx, space_rec);
    let receipts = if space_write_ok {
        let keys = request
            .items
            .iter()
            .filter(|item| {
                matches!(item.input, BatchItem::Create(_) | BatchItem::Edit(_))
                    || (store.inner.collab_interceptor.get().is_some()
                        && matches!(item.input, BatchItem::Move(_)))
            })
            .filter(|item| validate_batch_item(ctx, item).is_ok())
            .map(|item| item.identity.key.as_str().to_owned())
            .collect();
        batch_receipt_keys(store, ctx, keys).await?
    } else {
        HashSet::new()
    };
    let mut sources = BatchEditSources::default();
    let mut edited_notes = BTreeSet::new();
    if space_write_ok {
        for item in &request.items {
            match &item.input {
                BatchItem::Edit(edit) if !receipts.contains(item.identity.key.as_str()) => {
                    sources
                        .bytes
                        .entry((edit.note.clone(), edit.plan.base_content_hash))
                        .or_default()
                        .remaining += 1;
                    edited_notes.insert(edit.note.clone());
                }
                _ => {}
            }
        }
    }
    for nid in edited_notes {
        let scope = space_rec.scope.clone();
        let note = nid.clone();
        let auth = ctx.auth().clone();
        let space = space_rec.space.clone();
        let head = store
            .with_read_tx_budget(Some(&ctx.budget), |tx| {
                Box::pin(async move {
                    if is_note_purge_fenced_tx(tx, &scope.space_id, note.as_str()).await? {
                        return Ok(None);
                    }
                    let Some(head) = load_note_head_row_opt_tx(tx, &scope.space_id, &note).await?
                    else {
                        return Ok(None);
                    };
                    if head.lifecycle == Lifecycle::Purged {
                        return Ok(None);
                    }
                    let (facts, _) = match build_resource_facts_tx(
                        tx,
                        &space,
                        &head.parent_folder_id,
                        head.doc_class,
                        head.memory_slot.as_ref(),
                        Some(head.note_id.clone()),
                        true,
                    )
                    .await
                    {
                        Ok(facts) => facts,
                        Err(PortError::Domain(_)) => return Ok(None),
                        Err(error) => return Err(error),
                    };
                    if auth.authorize_direct_write(&facts, &facts).is_err() {
                        return Ok(None);
                    }
                    Ok(Some(head))
                })
            })
            .await?;
        if let Some(head) = head {
            sources
                .classes
                .entry(nid.clone())
                .or_default()
                .insert(head.doc_class);
            // A preceding restore can reactivate a trashed head without changing its carrier.
            if let Some(digest) = head.content_digest
                && let Some(slot) = sources.bytes.get_mut(&(nid, digest))
            {
                let bytes = store.read_verified_blob(&space_rec.scope, digest).await?;
                slot.carrier = Some(
                    String::from_utf8(bytes)
                        .map_err(|e| internal_not_committed("batch_edit_base_utf8", e.to_string()))?
                        .into(),
                );
            }
        }
    }

    enum DeferredBatchSlot {
        Ready(PreparedWriteIntent),
        Create {
            idemp: Option<crate::writer::CommandIdentitySpec>,
            cr: CreateNote,
            slug_fold: String,
            info: PreparedCarrierInfo,
        },
        Edit {
            idemp: Option<crate::writer::CommandIdentitySpec>,
            preconditions: Preconditions,
            note: NoteId,
            base_content_hash: ContentDigest,
            variants: BTreeMap<DocClass, Result<PreparedCarrierInfo, PortError>>,
            blob: Option<PreparedBlobSource>,
        },
    }

    let mut slots: Vec<DeferredBatchSlot> = Vec::with_capacity(request.items.len());
    let mut placements = BTreeMap::new();
    for item_mut in request.items {
        ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
        if let Err(err) = validate_batch_item(ctx, &item_mut) {
            slots.push(DeferredBatchSlot::Ready(build_failing_item_intent(
                &space_rec.scope,
                space_rec.active_epoch,
                err,
            )));
            continue;
        }
        // Validate pure item syntax and confirmed-step invariants BEFORE checking
        // `receipts` so invalid items never probe `command_receipts` existence.
        enum ValidatedBatchSyntax {
            Create(String),
            Move(String),
            Other,
        }
        let validated_syntax = match &item_mut.input {
            BatchItem::Create(cr) => {
                if let Some(step) = ctx.confirmed_chat_step()
                    && (cr.class != DocClass::UserDoc
                        || step
                            .destination()
                            .is_none_or(|destination| destination.move_source.is_some()))
                {
                    return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
                }
                match super::folder_cover::validate_create(cr) {
                    Ok(sf) => ValidatedBatchSyntax::Create(sf),
                    Err(err) => {
                        slots.push(DeferredBatchSlot::Ready(build_failing_item_intent(
                            &space_rec.scope,
                            space_rec.active_epoch,
                            err,
                        )));
                        continue;
                    }
                }
            }
            BatchItem::Delete(del) if del.disposition == DeleteDisposition::Purge => {
                slots.push(DeferredBatchSlot::Ready(build_failing_item_intent(
                    &space_rec.scope,
                    space_rec.active_epoch,
                    DomainError::validation(ValidationReason::InvalidState).into(),
                )));
                continue;
            }
            BatchItem::Move(mv) => {
                validate_confirmed_move(ctx, &mv.note, item_mut.preconditions.revision.as_ref())?;
                match notarium_syntax::unicode::PortableFilename::note_slug(&mv.slug)
                    .and_then(|_| normalize_slug_key(&mv.slug))
                {
                    Ok(sf) => ValidatedBatchSyntax::Move(sf),
                    Err(err) => {
                        slots.push(DeferredBatchSlot::Ready(build_failing_item_intent(
                            &space_rec.scope,
                            space_rec.active_epoch,
                            err.into(),
                        )));
                        continue;
                    }
                }
            }
            _ => ValidatedBatchSyntax::Other,
        };
        let idemp = match &item_mut.input {
            BatchItem::Create(cr) => Some(create_note_identity(
                ctx,
                &item_mut.identity,
                cr,
                item_mut.preconditions.ability_scope.as_ref(),
                &space_rec.root_folder_id,
                notarium_syntax::content_digest(&cr.carrier),
            )),
            BatchItem::Edit(ed) => Some(edit_note_identity(
                ctx,
                &item_mut.identity,
                ed,
                &item_mut.preconditions,
            )),
            BatchItem::Move(mv) => Some(move_note_identity(
                ctx,
                &item_mut.identity,
                mv,
                &item_mut.preconditions,
            )),
            BatchItem::Delete(del) => {
                let disp_tag = match del.disposition {
                    DeleteDisposition::Trash => "trash_note",
                    DeleteDisposition::Restore => "restore_note",
                    DeleteDisposition::Purge => unreachable!(),
                };
                let fp = format!("{disp_tag}={}", del.note.as_str());
                Some(
                    derive_command_identity_spec(ctx, &item_mut.identity, disp_tag, fp.as_bytes())
                        .with_preconditions(&item_mut.preconditions)
                        .with_confirmed_chat_step(ctx, disp_tag)
                        .for_note(ctx.auth(), &del.note),
                )
            }
        };
        if !space_write_ok
            || receipts.contains(item_mut.identity.key.as_str())
                && matches!(
                    item_mut.input,
                    BatchItem::Create(_) | BatchItem::Edit(_) | BatchItem::Move(_)
                )
        {
            let mut deferred = build_failing_item_intent(
                &space_rec.scope,
                space_rec.active_epoch,
                DomainError::ResourceNotFound.into(),
            );
            deferred.idempotency = idemp;
            slots.push(DeferredBatchSlot::Ready(deferred));
            continue;
        }
        match (item_mut.input, validated_syntax) {
            (BatchItem::Create(cr), ValidatedBatchSyntax::Create(slug_fold)) => {
                let res: Result<(String, PreparedCarrierInfo), PortError> = async {
                    let placement = (cr.parent.clone(), cr.class);
                    let admitted = match placements.entry(placement) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                            authorize_create_placement(store, ctx, cr.parent.clone(), cr.class)
                                .await
                                .map(|_| ()),
                        ),
                    };
                    admitted.clone()?;
                    let info = analyze_and_prepare_carrier_async(
                        *deadline,
                        &ctx.budget,
                        &cr.carrier,
                        cr.class,
                        &cr.slug,
                        store.blob_codec(),
                        None,
                    )
                    .await?;
                    sources
                        .classes
                        .entry(cr.note.clone())
                        .or_default()
                        .insert(cr.class);
                    sources.remember(&cr.note, info.prepared_blob.digest, &cr.carrier);
                    Ok((slug_fold, info))
                }
                .await;
                match res {
                    Ok((slug_fold, info)) => slots.push(DeferredBatchSlot::Create {
                        idemp,
                        cr,
                        slug_fold,
                        info,
                    }),
                    Err(err) => {
                        let mut failed = build_failing_item_intent(
                            &space_rec.scope,
                            space_rec.active_epoch,
                            err,
                        );
                        failed.idempotency = idemp;
                        slots.push(DeferredBatchSlot::Ready(failed));
                    }
                }
            }
            (BatchItem::Edit(ed), ValidatedBatchSyntax::Other) => {
                type EditVariants = BTreeMap<DocClass, Result<PreparedCarrierInfo, PortError>>;
                let prepared: Result<(EditVariants, Option<PreparedBlobSource>), PortError> =
                    async {
                        let base = sources
                            .take_base(&ed.note, ed.plan.base_content_hash)
                            .ok_or_else(|| {
                                DomainError::validation(ValidationReason::SourceMismatch)
                            })?;
                        let next = notarium_syntax::patch::apply(&base, &ed.plan)?;
                        let blob =
                            PreparedBlobSource::prepare_async(next.as_bytes(), store.blob_codec())
                                .await?;
                        let mut variants = BTreeMap::new();
                        for &class in sources.classes.get(&ed.note).into_iter().flatten() {
                            let variant = (|| {
                                let header = if class == DocClass::EncryptedNote {
                                    None
                                } else {
                                    enforce_protected_frontmatter_unchanged_with_header(
                                        &base, &next, class,
                                    )?
                                };
                                // An empty fallback marks a title derived from the slug. The
                                // savepoint fills it from the actual head after any move.
                                analyze_carrier_metadata(&next, class, "", header, || {
                                    Ok(blob.clone())
                                })
                            })();
                            variants.insert(class, variant);
                        }
                        let blob_opt = if variants.values().any(Result::is_ok) {
                            sources.remember(&ed.note, blob.digest, &next);
                            Some(blob)
                        } else {
                            None
                        };
                        Ok((variants, blob_opt))
                    }
                    .await;
                match prepared {
                    Ok((variants, blob)) => slots.push(DeferredBatchSlot::Edit {
                        idemp,
                        preconditions: item_mut.preconditions,
                        note: ed.note,
                        base_content_hash: ed.plan.base_content_hash,
                        variants,
                        blob,
                    }),
                    Err(err) => slots.push(DeferredBatchSlot::Ready(build_batch_edit_intent(
                        store,
                        &space_rec.scope,
                        space_rec.active_epoch,
                        idemp,
                        ctx.auth().clone(),
                        item_mut.preconditions,
                        ed.note,
                        ed.plan.base_content_hash,
                        Err(err),
                    ))),
                }
            }
            (BatchItem::Delete(del), ValidatedBatchSyntax::Other) => {
                slots.push(DeferredBatchSlot::Ready(build_trash_or_restore_intent(
                    store,
                    &space_rec.scope,
                    space_rec.active_epoch,
                    idemp,
                    ctx.auth().clone(),
                    item_mut.preconditions,
                    del,
                )));
            }
            (BatchItem::Move(mv), ValidatedBatchSyntax::Move(sf)) => {
                let pin = deadline
                    .wait(&ctx.budget, || prepare_batch_move_pin(store, ctx, &mv))
                    .await?;
                slots.push(DeferredBatchSlot::Ready(build_move_note_intent(
                    &space_rec.scope,
                    space_rec.active_epoch,
                    idemp,
                    ctx.auth().clone(),
                    item_mut.preconditions,
                    MetadataChange::Move(mv),
                    sf,
                    pin,
                )));
            }
            _ => unreachable!("validated syntax variant matches batch item"),
        }
    }

    // Stage each unique Create/Edit blob once for the batch.
    let mut batch_blobs: Vec<&PreparedBlobSource> = Vec::new();
    for slot in &slots {
        match slot {
            DeferredBatchSlot::Create { info, .. } => batch_blobs.push(&info.prepared_blob),
            DeferredBatchSlot::Edit {
                blob: Some(blob), ..
            } => batch_blobs.push(blob),
            _ => {}
        }
    }
    let mut staged_by_digest = std::collections::HashMap::new();
    for blob in batch_blobs {
        if let std::collections::hash_map::Entry::Vacant(entry) =
            staged_by_digest.entry(blob.digest)
        {
            let ticket = deadline
                .prepare(&ctx.budget, || {
                    store.stage_blob_for_batch(
                        &space_rec.scope,
                        space_rec.active_epoch,
                        blob,
                        ctx.canonical_effect(),
                    )
                })
                .await?;
            entry.insert(ticket);
        }
    }

    let mut intents = Vec::with_capacity(slots.len());
    for slot in slots {
        match slot {
            DeferredBatchSlot::Ready(intent) => intents.push(intent),
            DeferredBatchSlot::Create {
                idemp,
                cr,
                slug_fold,
                info,
            } => {
                let ticket = staged_by_digest
                    .get(&info.prepared_blob.digest)
                    .cloned()
                    .ok_or_else(|| {
                        internal_not_committed("missing_staged_batch_create_blob", "ticket missing")
                    })?;
                intents.push(build_create_note_intent(
                    &space_rec.scope,
                    space_rec.active_epoch,
                    idemp,
                    ctx.auth().clone(),
                    cr,
                    None,
                    slug_fold,
                    info,
                    ticket,
                ));
            }
            DeferredBatchSlot::Edit {
                idemp,
                preconditions,
                note,
                base_content_hash,
                variants,
                blob,
            } => {
                let ticket = match blob {
                    Some(b) => Some(staged_by_digest.get(&b.digest).cloned().ok_or_else(|| {
                        internal_not_committed("missing_staged_batch_edit_blob", "ticket missing")
                    })?),
                    None => None,
                };
                intents.push(build_batch_edit_intent(
                    store,
                    &space_rec.scope,
                    space_rec.active_epoch,
                    idemp,
                    ctx.auth().clone(),
                    preconditions,
                    note,
                    base_content_hash,
                    Ok(PreparedBatchEdit { variants, ticket }),
                ));
            }
        }
    }

    Ok(intents)
}

#[allow(clippy::too_many_arguments)]
fn build_batch_edit_intent(
    store: &CanonicalStore,
    scope: &notarium_core::model::HistoryScope,
    active_epoch: notarium_core::ids::LeaseEpoch,
    idemp: Option<crate::writer::CommandIdentitySpec>,
    auth: notarium_core::auth::EngineAuthContext,
    preconditions: Preconditions,
    note_id: NoteId,
    expected_base_digest: ContentDigest,
    prepared: Result<PreparedBatchEdit, PortError>,
) -> PreparedWriteIntent {
    let scope_cl = scope.clone();
    let confirmed = idemp
        .as_ref()
        .and_then(|id| id.confirmed_chat_step())
        .cloned();
    let room_fences = std::sync::Arc::clone(&store.inner.room_fences);
    let staged_bytes = prepared
        .as_ref()
        .ok()
        .and_then(|edit| edit.ticket.as_ref())
        .map_or(0, |ticket| ticket.compressed_size);

    PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: idemp,
        source_note_ids: vec![note_id.clone()],
        staged_bytes,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope_cl.space_id).await?;
                auth.authorize_space_write(&live_space.space)?;
                let head = load_note_head_row_tx(tx, &scope_cl.space_id, &note_id).await?;
                if head.lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let (facts, anc) = head
                    .resource_facts_tx(tx, &live_space.space, &live_space.root_folder_id, true)
                    .await?;
                auth.authorize_direct_write(&facts, &facts)?;
                check_confirmed_source(confirmed.as_deref(), &head, &facts)?;
                check_ability_scope(&facts, &anc, preconditions.ability_scope.as_ref())?;

                if let Some(prec_rev) = &preconditions.revision
                    && *prec_rev != head.head_rev_id
                {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                check_collab_preconditions_tx(tx, &scope_cl.space_id, &note_id, &preconditions)
                    .await?;
                let current_schema = load_current_space_schema_tx(tx, &scope_cl.space_id).await?;
                check_schema_revision_precondition(
                    &current_schema,
                    &preconditions.schema_revision,
                )?;
                if is_note_room_active_tx(tx, &room_fences, &scope_cl, &note_id).await? {
                    return Err(unavailable_retryable(
                        "batch_edit_blocked_by_active_or_fenced_room",
                        "cannot overwrite note carrier directly while collaborative room is active or fenced",
                        std::time::Duration::from_millis(50),
                    ));
                }

                if head.content_digest != Some(expected_base_digest) {
                    return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
                }
                let PreparedBatchEdit {
                    mut variants,
                    ticket,
                } = prepared?;
                let mut info = variants.remove(&head.doc_class).ok_or_else(|| {
                    DomainError::RevisionConflict {
                        current: head.head_rev_id.clone(),
                        lineage: None,
                    }
                })??;
                let ticket = ticket.ok_or_else(|| {
                    internal_not_committed(
                        "missing_batch_edit_ticket",
                        "valid carrier variant lacks CAS ticket",
                    )
                })?;
                if info.title.is_empty() {
                    info.title.clone_from(&head.slug);
                    info.title_fold = normalize_title_key(&head.slug);
                }

                let seq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let digest = info.prepared_blob.digest;

                item_ctx.record_staged_ticket(ticket.clone());
                activate_and_bind_blob_ref_tx(
                    tx,
                    &item_ctx.scope,
                    item_ctx.active_epoch,
                    &BlobReferenceClaim {
                        ticket,
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: note_id.as_str().to_owned(),
                        owner_rev_id: new_rev.as_str().to_owned(),
                        resource_key: "carrier".to_owned(),
                    },
                    seq,
                )
                .await?;
                crate::domain::common::sync_closed_collab_session_on_direct_write_tx(
                    tx,
                    &scope_cl.space_id,
                    &note_id,
                    &new_rev,
                    seq,
                )
                .await?;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = ?, title_fold = ?, head_rev_id = ?, content_blake3 = ?,
                                 byte_size = ?, updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?,
                                 last_actor_id = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_batch_edit", err.to_string()))?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = $1, title_fold = $2, head_rev_id = $3, content_blake3 = $4,
                                 byte_size = $5, updated_seq = $6, updated_at_sec = $7, updated_at_nsec = $8,
                                 last_actor_id = $9
                             WHERE space_id = $10 AND note_id = $11",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(note_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_batch_edit", err.to_string()))?;
                    }
                }

                if info.title_fold != head.title_fold {
                    insert_note_alias_tx(
                        tx,
                        &scope_cl.space_id,
                        &head.parent_folder_id,
                        &head.slug_fold,
                        &head.title_fold,
                        &note_id,
                        seq,
                    )
                    .await?;
                }

                let eval_fields = if head.doc_class == DocClass::EncryptedNote {
                    BTreeMap::new()
                } else {
                    evaluate_fields_with_schema(
                        info.raw_fields.as_ref(),
                        info.diagnostics.first(),
                        current_schema.as_ref().map(|s| &s.fields),
                    )
                };

                let run_opt = extract_agent_run_from_auth(&auth);
                let changed_fields =
                    changed_revision_fields_tx(tx, &scope_cl, &head.head_rev_id, &eval_fields)
                        .await?;
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        memory_slot: head.memory_slot.clone(),
                        folder_page: anc.cover_note.as_ref() == Some(&note_id),
                        note_id: note_id.clone(),
                        parent_folder_id: head.parent_folder_id,
                        is_root_child: anc.is_root_child,
                        slug: head.slug,
                        slug_fold: head.slug_fold,
                        title: info.title,
                        doc_class: head.doc_class,
                        lifecycle: Lifecycle::Active,
                        visibility_mask: head.visibility_mask,
                        byte_size: info.byte_size,
                        content_digest: Some(digest),
                        schema_revision: current_schema.map(|s| s.schema_revision),
                        raw_fields: info.raw_fields,
                        evaluated_fields: eval_fields,
                        diagnostics: info.diagnostics,
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &new_rev,
                    "note",
                    note_id.as_str(),
                    seq,
                    seq,
                    Some(&head.head_rev_id),
                    None,
                    Some(digest),
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope_cl,
                        run_id,
                        auth.principal(),
                        seq,
                        seq,
                        now_ts,
                    )
                    .await?;
                }

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl.clone(),
                    range,
                    "edit_note",
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: note_id.clone(),
                            revision: new_rev.clone(),
                            rank_version: note_rank_version_digest(&new_rev, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: head.doc_class,
                            changed_fields,
                        }],
                    },
                    vec![note_id.clone()],
                )?;

                let receipt = MutationReceiptToken::new(scope_cl.clone(), seq)?;
                let stored_resp = StoredCommittedNoteRevV1 {
                    value: NoteRevision {
                        note: note_id.clone(),
                        revision: new_rev.clone(),
                    },
                    receipt,
                    originating_grant: None,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "edit_note".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "note".to_owned(),
                        entity_id: note_id.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id: new_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: Some(head.doc_class),
                        folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: vec![note_id],
                    response_bytes: resp_bytes,
                    receipt_only: false,
                })
            })
        }),
    }
}

fn build_failing_item_intent(
    scope: &notarium_core::model::HistoryScope,
    active_epoch: notarium_core::ids::LeaseEpoch,
    err: PortError,
) -> PreparedWriteIntent {
    PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: None,
        source_note_ids: Vec::new(),
        staged_bytes: 0,
        required_semantic_cut: None,
        execute: Box::new(move |_tx, _item_ctx| Box::pin(async move { Err(err) })),
    }
}

fn link_identity(
    ctx: &SpaceContext,
    identity: &CommandIdentity,
    preconditions: &Preconditions,
    source: &NoteId,
    target: &LinkTarget,
    relation: &str,
    target_title_digest: Option<ContentDigest>,
) -> Result<crate::writer::CommandIdentitySpec, PortError> {
    use notarium_syntax::extract::format_link_line;
    let bare = format_link_line(relation, target, None)?;
    let kind = match target {
        LinkTarget::Note(_) => "note",
        LinkTarget::Folder(_) => "folder",
        LinkTarget::AuthoredName(_) => "authored",
    };
    let mut hash = blake3::Hasher::new();
    for part in [source.as_str(), kind, &bare] {
        hash.update(part.as_bytes());
        hash.update(&[0]);
    }
    if let Some(title) = target_title_digest {
        hash.update(title.as_bytes());
    }
    let mut preconditions = preconditions.clone();
    if ctx.confirmed_chat_step().is_some() {
        // The approved envelope binds the expected revision. The CAS for this
        // write can instead be a previous step's receipt, which the caller
        // may no longer be allowed to see on replay. Keep it on the write.
        preconditions.revision = None;
    }
    Ok(
        derive_command_identity_spec(ctx, identity, "link", hash.finalize().as_bytes())
            .with_preconditions(&preconditions)
            .with_confirmed_chat_step(ctx, "link")
            .for_link(ctx.auth(), source, target),
    )
}

fn prepare_link(
    ctx: &SpaceContext,
    item: &Mutation<Link>,
) -> Result<(crate::writer::CommandIdentitySpec, String), PortError> {
    use notarium_syntax::extract::{format_link_line, validate_link_label};
    let link = &item.input;
    let (digest, line) = match &link.target_title {
        Some(title) => {
            let label = validate_link_label(title)?;
            let line = format_link_line(&link.relation, &link.target, Some(label))?;
            (Some(notarium_syntax::content_digest(label)), line)
        }
        None => (None, format_link_line(&link.relation, &link.target, None)?),
    };
    let spec = link_identity(
        ctx,
        &item.identity,
        &item.preconditions,
        &link.source,
        &link.target,
        &link.relation,
        digest,
    )?;
    Ok((spec, line))
}

pub(crate) async fn link_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<Link>,
) -> Result<Committed<NoteRevision>, PortError> {
    let deadline = crate::domain::common::CommandDeadline::start(&ctx.budget, "link");
    super::common::validate_confirmable_mutation_identity(&ctx, &request.identity)?;
    super::common::reject_schema_precondition(&request.preconditions)?;
    let (idemp, link_line) = prepare_link(&ctx, &request)?;
    let (space_rec, base_head) = match deadline
        .prepare(&ctx.budget, || {
            read_or_replay_active_note_for_mutation(
                store,
                &ctx,
                &idemp,
                &request.input.source,
                &request.preconditions,
                NoteMutationAccess::Link(
                    request.input.target.clone(),
                    request.input.target_title.is_some(),
                ),
            )
        })
        .await?
    {
        PreflightOrReplay::Replayed(replayed) => return Ok(replayed.into_committed(true)),
        PreflightOrReplay::Proceed(loaded) => loaded,
    };

    let intent = deadline
        .prepare(&ctx.budget, || async {
            let unstaged = finish_prepare_link_unstaged(
                store, &ctx, space_rec, base_head, request, &link_line, idemp, None, deadline,
            )
            .await?;
            let ticket = store
                .stage_blob_for_batch(
                    &unstaged.space_rec.scope,
                    unstaged.space_rec.active_epoch,
                    &unstaged.info.prepared_blob,
                    ctx.canonical_effect(),
                )
                .await?;
            Ok(build_link_item_intent(
                store,
                &unstaged.space_rec.scope,
                unstaged.space_rec.active_epoch,
                Some(unstaged.idemp),
                ctx.auth().clone(),
                unstaged.request.preconditions,
                unstaged.request.input,
                unstaged.base_digest,
                unstaged.info,
                ticket,
            ))
        })
        .await?;
    let (stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedNoteRevV1>(store, &ctx.budget, intent)
        .await?;
    Ok(stored.into_committed(replayed))
}

#[allow(clippy::too_many_arguments)]
async fn authorize_link_target_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    source_class: DocClass,
    source_project: Option<&notarium_core::ids::FolderId>,
    target: &LinkTarget,
    has_target_title: bool,
    confirmed: Option<&ConfirmedChatStep>,
) -> Result<(), PortError> {
    let check_project = |target: &ResourceFacts| {
        if confirmed.is_some_and(|step| {
            step.link_target_project()
                .is_none_or(|expected| expected.as_option() != target.project.as_ref())
        }) {
            return Err(DomainError::ResourceNotFound);
        }
        Ok(())
    };
    match target {
        LinkTarget::Note(target_nid) => {
            let tfacts = FolderAncestryCache::default()
                .live_note_facts(tx, &space.space, target_nid, true)
                .await?
                .ok_or(DomainError::ResourceNotFound)?
                .facts;
            check_project(&tfacts)?;
            let target_taint = auth.check_read(&tfacts)?;
            if has_target_title {
                if tfacts.class != source_class {
                    target_taint.discard();
                    return Err(
                        DomainError::validation(ValidationReason::ClassEgressForbidden).into(),
                    );
                }
                if tfacts.project.as_ref() != source_project {
                    target_taint.discard();
                    return Err(DomainError::validation(ValidationReason::ScopeMismatch).into());
                }
            }
            target_taint.commit(auth);
        }
        LinkTarget::Folder(target_fid) => {
            let fanc = load_folder_ancestry_tx(tx, &space.scope.space_id, target_fid, true).await?;
            let tfacts = fanc.for_folder(&space.space, source_class);
            check_project(&tfacts)?;
            auth.check_read(&tfacts)?.commit(auth);
        }
        LinkTarget::AuthoredName(_) => {
            if confirmed.is_some_and(|step| step.link_target_project().is_some()) {
                return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
            }
        }
    }

    Ok(())
}

struct PreparedLinkUnstaged {
    space_rec: crate::runtime::SpaceRecord,
    request: Mutation<Link>,
    idemp: crate::writer::CommandIdentitySpec,
    base_digest: ContentDigest,
    info: PreparedCarrierInfo,
}

async fn prepare_link_unstaged(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    request: Mutation<Link>,
    link_line: &str,
    idemp: crate::writer::CommandIdentitySpec,
    expected_epoch: Option<notarium_core::ids::LeaseEpoch>,
    deadline: CommandDeadline,
) -> Result<PreparedLinkUnstaged, PortError> {
    let (space_rec, base_head) = read_active_note_for_mutation(
        store,
        ctx,
        &request.input.source,
        &request.preconditions,
        NoteMutationAccess::Link(
            request.input.target.clone(),
            request.input.target_title.is_some(),
        ),
    )
    .await?;
    finish_prepare_link_unstaged(
        store,
        ctx,
        space_rec,
        base_head,
        request,
        link_line,
        idemp,
        expected_epoch,
        deadline,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_prepare_link_unstaged(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    space_rec: crate::runtime::SpaceRecord,
    base_head: crate::domain::common::NoteHeadRow,
    request: Mutation<Link>,
    link_line: &str,
    idemp: crate::writer::CommandIdentitySpec,
    expected_epoch: Option<notarium_core::ids::LeaseEpoch>,
    deadline: CommandDeadline,
) -> Result<PreparedLinkUnstaged, PortError> {
    if expected_epoch.is_some_and(|epoch| epoch != space_rec.active_epoch) {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    if base_head.doc_class == DocClass::EncryptedNote {
        return Err(DomainError::UnsafePlaintextOutsideAgeFence.into());
    }

    let base_digest = base_head.content_digest.ok_or_else(|| {
        internal_not_committed("link_source_missing_digest", "source note lacks digest")
    })?;
    let raw_bytes = store
        .read_verified_blob(&space_rec.scope, base_digest)
        .await?;
    let base_carrier = String::from_utf8(raw_bytes).map_err(|_| {
        internal_not_committed("link_source_utf8", "source carrier not valid UTF-8")
    })?;

    let new_carrier = append_link_line_to_carrier(
        &base_carrier,
        base_head.doc_class,
        &request.input.source,
        link_line,
    )?;
    let info = analyze_and_prepare_carrier_async(
        deadline,
        &ctx.budget,
        &new_carrier,
        base_head.doc_class,
        &base_head.slug,
        store.blob_codec(),
        None,
    )
    .await?;
    Ok(PreparedLinkUnstaged {
        space_rec,
        request,
        idemp,
        base_digest,
        info,
    })
}

// Preserve the underlying diagnostic and error category. A failed item cannot speak
// for a neighbor which committed, replayed, or has an unknown commit outcome.
fn batch_error(error: PortError, has_other_outcome: bool) -> PortError {
    use notarium_core::error::{CommitEffect, OperationalFailure, RetryAdvice};
    if !has_other_outcome && !has_commit_outcome::<()>(&Err(error.clone())) {
        return error;
    }
    let change = |failure: OperationalFailure| {
        OperationalFailure::new(
            failure.diagnostic_ref(),
            CommitEffect::Unknown,
            RetryAdvice::RetrySameCommand,
            true,
        )
        .expect("batch items carry stable command identities")
    };
    match error {
        PortError::Unavailable(failure) => PortError::Unavailable(change(failure)),
        PortError::Internal(failure) => PortError::Internal(change(failure)),
        PortError::Cancelled(failure) => PortError::Cancelled(change(failure)),
        PortError::DeadlineExceeded(failure) => PortError::DeadlineExceeded(change(failure)),
        PortError::Domain(error) => {
            crate::codec::unknown_commit_outcome("batch_interrupted", error.code())
        }
    }
}

fn has_commit_outcome<T>(item: &Result<T, PortError>) -> bool {
    use notarium_core::error::CommitEffect;
    match item {
        Ok(_) => true,
        Err(PortError::Domain(_)) => false,
        Err(
            PortError::Unavailable(f)
            | PortError::Internal(f)
            | PortError::Cancelled(f)
            | PortError::DeadlineExceeded(f),
        ) => f.effect() == CommitEffect::Unknown,
    }
}

fn batch_results<S, T>(
    raw: Vec<Result<(S, bool), PortError>>,
    committed_high_watermark: SpaceSeq,
    convert: impl Fn(S, bool) -> Committed<T>,
) -> Result<BatchResult<T>, PortError> {
    let may_have_committed = raw.iter().any(has_commit_outcome);
    let mut items = Vec::with_capacity(raw.len());
    for result in raw {
        items.push(match result {
            Ok((row, replayed)) => Ok(convert(row, replayed)),
            Err(PortError::Domain(domain)) => Err(domain),
            Err(error) => return Err(batch_error(error, may_have_committed)),
        });
    }
    Ok(BatchResult {
        items,
        committed_high_watermark,
    })
}

pub(crate) async fn link_many_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: LinkBatch,
) -> Result<BatchResult<NoteRevision>, PortError> {
    let budget = ctx.budget.clone();
    let deadline = super::common::CommandDeadline::start(&budget, "link_many");
    if request.items.is_empty() && ctx.confirmed_chat_step().is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
    }
    let space = deadline
        .wait(&budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&budget))
        })
        .await??;
    space.scope.check(ctx.scope())?;
    store
        .inner
        .check_writer_epoch(&space.scope.space_id, space.active_epoch)?;
    if let Some(effect) = ctx.canonical_effect() {
        effect.check()?;
    }
    if request.items.is_empty() {
        ctx.auth().authorize_direct_space_write(&space.space)?;
        return Ok(BatchResult {
            items: Vec::new(),
            committed_high_watermark: space.last_seq,
        });
    }
    let space_write_ok = can_write_batch_space(&ctx, &space);
    let receipts = if space_write_ok {
        let keys = request
            .items
            .iter()
            .map(|item| item.identity.key.as_str().to_owned())
            .collect();
        deadline
            .wait(&budget, || batch_receipt_keys(store, &ctx, keys))
            .await??
    } else {
        HashSet::new()
    };
    deadline.remaining(&budget)?;
    let mut pending = request.items.into_iter().peekable();
    let mut outcomes = Vec::with_capacity(pending.len());
    let mut high_watermark = space.last_seq;
    while pending.peek().is_some() {
        let has_committed = outcomes.iter().any(has_commit_outcome);
        if let Some(effect) = ctx.canonical_effect() {
            effect
                .check()
                .map_err(|error| batch_error(error, has_committed))?;
        }
        store
            .inner
            .check_writer_epoch(&space.scope.space_id, space.active_epoch)
            .map_err(|error| batch_error(error, has_committed))?;
        let mut sources = HashSet::new();
        let mut prepared_steps = Vec::new();
        while let Some(next) = pending.peek() {
            // Appending a link has an implicit base. Only a repeated source needs
            // the preceding savepoint's durable result before it can stage its bytes.
            if !sources.insert(next.input.source.clone()) {
                break;
            }
            let item = pending.next().expect("peeked");
            let result = deadline
                .wait(&budget, || {
                    prepare_link_batch_item_unstaged(
                        store,
                        &ctx,
                        &space,
                        item,
                        space_write_ok,
                        &receipts,
                        deadline,
                    )
                })
                .await
                .map_err(|error| batch_error(error, outcomes.iter().any(has_commit_outcome)))?;
            prepared_steps.push(match result {
                Ok(step) => step,
                Err(error) => PreparedLinkBatchStep::Immediate(Box::new(
                    build_failing_item_intent(&space.scope, space.active_epoch, error),
                )),
            });
        }
        // Stage all prepared blobs for this wave in one deduplicated, canonical
        // ascending-digest pass after all `read_verified_blob` calls have released
        // their shared guards, preventing same-digest and AB/BA RwLock deadlocks.
        let blobs_to_stage: Vec<&crate::blobs::PreparedBlobSource> = prepared_steps
            .iter()
            .filter_map(|step| match step {
                PreparedLinkBatchStep::Ready(unstaged) => Some(&unstaged.info.prepared_blob),
                PreparedLinkBatchStep::Immediate(_) => None,
            })
            .collect();
        let mut staged_tickets = HashMap::new();
        for blob in blobs_to_stage {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                staged_tickets.entry(blob.digest)
            {
                let ticket = deadline
                    .wait(&budget, || {
                        store.stage_blob_for_batch(
                            &space.scope,
                            space.active_epoch,
                            blob,
                            ctx.canonical_effect(),
                        )
                    })
                    .await
                    .map_err(|error| batch_error(error, outcomes.iter().any(has_commit_outcome)))?
                    .map_err(|error| batch_error(error, outcomes.iter().any(has_commit_outcome)))?;
                entry.insert(ticket);
            }
        }
        let mut intents = Vec::with_capacity(prepared_steps.len());
        for step in prepared_steps {
            match step {
                PreparedLinkBatchStep::Immediate(intent) => intents.push(*intent),
                PreparedLinkBatchStep::Ready(unstaged) => {
                    let ticket = staged_tickets
                        .get(&unstaged.info.prepared_blob.digest)
                        .cloned()
                        .ok_or_else(|| {
                            batch_error(
                                internal_not_committed(
                                    "missing_staged_link_ticket",
                                    "sorted batch staging omitted a prepared link digest",
                                ),
                                outcomes.iter().any(has_commit_outcome),
                            )
                        })?;
                    intents.push(build_link_item_intent(
                        store,
                        &unstaged.space_rec.scope,
                        unstaged.space_rec.active_epoch,
                        Some(unstaged.idemp),
                        ctx.auth().clone(),
                        unstaged.request.preconditions,
                        unstaged.request.input,
                        unstaged.base_digest,
                        unstaged.info,
                        ticket,
                    ));
                }
            }
        }
        staged_tickets.clear();
        ctx.budget.remaining = deadline
            .remaining(&budget)
            .map_err(|error| batch_error(error, outcomes.iter().any(has_commit_outcome)))?;
        let group = store
            .submit_write_batch::<StoredCommittedNoteRevV1>(
                &ctx.budget,
                &space.scope.space_id,
                intents,
            )
            .await;
        match group {
            Ok((items, cut)) => {
                high_watermark = cut;
                outcomes.extend(items);
            }
            Err(error) => return Err(batch_error(error, outcomes.iter().any(has_commit_outcome))),
        }
    }
    batch_results(
        outcomes,
        high_watermark,
        StoredCommittedNoteRevV1::into_committed,
    )
}

enum PreparedLinkBatchStep {
    Immediate(Box<PreparedWriteIntent>),
    Ready(Box<PreparedLinkUnstaged>),
}

async fn prepare_link_batch_item_unstaged(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    space: &crate::runtime::SpaceRecord,
    item: Mutation<Link>,
    space_write_ok: bool,
    receipts: &HashSet<String>,
    deadline: CommandDeadline,
) -> Result<PreparedLinkBatchStep, PortError> {
    super::common::validate_confirmable_mutation_identity(ctx, &item.identity)?;
    super::common::reject_schema_precondition(&item.preconditions)?;
    let (spec, line) = prepare_link(ctx, &item)?;
    if !space_write_ok || receipts.contains(item.identity.key.as_str()) {
        let mut replay = build_failing_item_intent(
            &space.scope,
            space.active_epoch,
            DomainError::ResourceNotFound.into(),
        );
        replay.idempotency = Some(spec);
        return Ok(PreparedLinkBatchStep::Immediate(Box::new(replay)));
    }
    Ok(
        match prepare_link_unstaged(
            store,
            ctx,
            item,
            &line,
            spec.clone(),
            Some(space.active_epoch),
            deadline,
        )
        .await
        {
            Ok(unstaged) => PreparedLinkBatchStep::Ready(Box::new(unstaged)),
            Err(error) => {
                let mut failed = build_failing_item_intent(&space.scope, space.active_epoch, error);
                failed.idempotency = Some(spec);
                PreparedLinkBatchStep::Immediate(Box::new(failed))
            }
        },
    )
}

fn append_link_line_to_carrier(
    carrier: &str,
    class: DocClass,
    source: &NoteId,
    link_line: &str,
) -> Result<String, PortError> {
    let hdr = notarium_syntax::frontmatter::analyze(carrier, class)?;
    let eol = hdr.carrier.eol;
    let clean_link_line = notarium_syntax::lines::strip_ending(link_line);
    let (prefix, target) = clean_link_line
        .strip_suffix("]]")
        .and_then(|line| line.split_once("[["))
        .ok_or_else(|| internal_not_committed("invalid_link_line", "missing link target"))?;
    let target = target.split_once('|').map_or(target, |(target, _)| target);
    if carrier.contains(&format!("{prefix}[[{target}"))
        && let notarium_syntax::extract::ExtractedDocDelta::Plain(parsed) =
            notarium_syntax::extract::extract(carrier, class, source, "", None)?
        && parsed.links.iter().any(|link| {
            let before = carrier[..link.span.start()].rsplit(['\r', '\n']).next();
            let after = carrier[link.span.end()..].split(['\r', '\n']).next();
            link.raw == target
                && before == Some(prefix)
                && after.is_some_and(|line| line.trim().is_empty())
        })
    {
        return Ok(carrier.to_owned());
    }
    let needs_nl = !carrier.is_empty() && notarium_syntax::lines::ending(carrier).is_none();
    let insertion = if needs_nl {
        format!("{eol}{clean_link_line}{eol}")
    } else {
        format!("{clean_link_line}{eol}")
    };
    let end = carrier.len();
    let plan = notarium_syntax::patch::plan(
        carrier,
        hdr.carrier.body,
        vec![(CarrierEditOrigin::Body, ByteSpan::new(end, end)?, insertion)],
    )?;
    let updated = notarium_syntax::patch::apply(carrier, &plan)?;
    let expected_start = end + if needs_nl { eol.len() } else { 0 } + prefix.len();
    let visible = matches!(
        notarium_syntax::extract::extract(&updated, class, source, "", None)?,
        notarium_syntax::extract::ExtractedDocDelta::Plain(parsed)
            if parsed.links.iter().any(|link| link.span.start() == expected_start && link.raw == target)
    );
    if !visible {
        // The carrier can end inside an authored fence or HTML block.
        return Err(DomainError::validation(ValidationReason::InvalidQuery).into());
    }
    Ok(updated)
}

#[allow(clippy::too_many_arguments)]
fn build_link_item_intent(
    store: &CanonicalStore,
    scope: &notarium_core::model::HistoryScope,
    active_epoch: notarium_core::ids::LeaseEpoch,
    idemp: Option<crate::writer::CommandIdentitySpec>,
    auth: notarium_core::auth::EngineAuthContext,
    preconditions: Preconditions,
    link: Link,
    expected_base_digest: ContentDigest,
    info: PreparedCarrierInfo,
    ticket: crate::blobs::StagedBlobTicket,
) -> PreparedWriteIntent {
    let scope_cl = scope.clone();
    let confirmed = idemp
        .as_ref()
        .and_then(|id| id.confirmed_chat_step())
        .cloned();
    let room_fences = std::sync::Arc::clone(&store.inner.room_fences);
    let staged_bytes = ticket.compressed_size;
    let source_id = link.source.clone();

    PreparedWriteIntent {
        scope: scope.clone(),
        active_epoch,
        idempotency: idemp,
        source_note_ids: vec![source_id.clone()],
        staged_bytes,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope_cl.space_id).await?;
                auth.authorize_space_write(&live_space.space)?;
                let head = load_note_head_row_tx(tx, &scope_cl.space_id, &source_id).await?;
                if head.lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let (facts, anc) = head
                    .resource_facts_tx(tx, &live_space.space, &live_space.root_folder_id, true)
                    .await?;
                auth.authorize_direct_write(&facts, &facts)?;
                check_confirmed_source(confirmed.as_deref(), &head, &facts)?;
                check_ability_scope(&facts, &anc, preconditions.ability_scope.as_ref())?;

                authorize_link_target_tx(
                    tx,
                    &live_space,
                    &auth,
                    head.doc_class,
                    facts.project.as_ref(),
                    &link.target,
                    link.target_title.is_some(),
                    confirmed.as_deref(),
                )
                .await?;
                if head.doc_class == DocClass::EncryptedNote {
                    return Err(DomainError::UnsafePlaintextOutsideAgeFence.into());
                }
                if let Some(prec_rev) = &preconditions.revision
                    && *prec_rev != head.head_rev_id
                {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                if head.content_digest != Some(expected_base_digest) {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                check_collab_preconditions_tx(tx, &scope_cl.space_id, &source_id, &preconditions)
                    .await?;
                if let LinkTarget::AuthoredName(authored) = &link.target
                    && let Some(norm) = notarium_syntax::extract::normalize_wikilink_leaf(authored)
                    && note_claims_authored_link_tx(
                        tx,
                        &scope_cl.space_id,
                        &source_id,
                        &head.slug_fold,
                        &head.title_fold,
                        info.raw_fields.as_ref(),
                        &norm,
                    )
                    .await?
                {
                    return Err(DomainError::validation(ValidationReason::InvalidQuery).into());
                }
                if is_note_room_active_tx(tx, &room_fences, &scope_cl, &source_id).await? {
                    return Err(unavailable_retryable(
                        "link_blocked_by_active_or_fenced_room",
                        "cannot rewrite note carrier for link while collaborative room is active or fenced",
                        std::time::Duration::from_millis(50),
                    ));
                }

                let mut owner_notes = vec![source_id.clone()];
                if let LinkTarget::Note(target) = &link.target
                    && *target != source_id
                {
                    owner_notes.push(target.clone());
                }
                let seq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let digest = info.prepared_blob.digest;

                item_ctx.record_staged_ticket(ticket.clone());
                activate_and_bind_blob_ref_tx(
                    tx,
                    &item_ctx.scope,
                    item_ctx.active_epoch,
                    &BlobReferenceClaim {
                        ticket,
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: source_id.as_str().to_owned(),
                        owner_rev_id: new_rev.as_str().to_owned(),
                        resource_key: "carrier".to_owned(),
                    },
                    seq,
                )
                .await?;
                crate::domain::common::sync_closed_collab_session_on_direct_write_tx(
                    tx,
                    &scope_cl.space_id,
                    &source_id,
                    &new_rev,
                    seq,
                )
                .await?;

                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = ?, title_fold = ?, head_rev_id = ?, content_blake3 = ?,
                                 byte_size = ?, updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?,
                                 last_actor_id = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(source_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_link_note", err.to_string()))?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = $1, title_fold = $2, head_rev_id = $3, content_blake3 = $4,
                                 byte_size = $5, updated_seq = $6, updated_at_sec = $7, updated_at_nsec = $8,
                                 last_actor_id = $9
                             WHERE space_id = $10 AND note_id = $11",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(source_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_link_note", err.to_string()))?;
                    }
                }

                if info.title_fold != head.title_fold {
                    insert_note_alias_tx(
                        tx,
                        &scope_cl.space_id,
                        &head.parent_folder_id,
                        &head.slug_fold,
                        &head.title_fold,
                        &source_id,
                        seq,
                    )
                    .await?;
                }

                let current_schema = load_current_space_schema_tx(tx, &scope_cl.space_id).await?;
                let eval_fields = evaluate_fields_with_schema(
                    info.raw_fields.as_ref(),
                    info.diagnostics.first(),
                    current_schema.as_ref().map(|s| &s.fields),
                );
                let run_opt = extract_agent_run_from_auth(&auth);
                let changed_fields =
                    changed_revision_fields_tx(tx, &scope_cl, &head.head_rev_id, &eval_fields)
                        .await?;
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        memory_slot: head.memory_slot.clone(),
                        folder_page: anc.cover_note.as_ref() == Some(&source_id),
                        note_id: source_id.clone(),
                        parent_folder_id: head.parent_folder_id,
                        is_root_child: anc.is_root_child,
                        slug: head.slug,
                        slug_fold: head.slug_fold,
                        title: info.title,
                        doc_class: head.doc_class,
                        lifecycle: Lifecycle::Active,
                        visibility_mask: head.visibility_mask,
                        byte_size: info.byte_size,
                        content_digest: Some(digest),
                        schema_revision: current_schema.map(|s| s.schema_revision),
                        raw_fields: info.raw_fields,
                        evaluated_fields: eval_fields,
                        diagnostics: info.diagnostics,
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &new_rev,
                    "note",
                    source_id.as_str(),
                    seq,
                    seq,
                    Some(&head.head_rev_id),
                    None,
                    Some(digest),
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope_cl,
                        run_id,
                        auth.principal(),
                        seq,
                        seq,
                        now_ts,
                    )
                    .await?;
                }

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl.clone(),
                    range,
                    "link",
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: source_id.clone(),
                            revision: new_rev.clone(),
                            rank_version: note_rank_version_digest(&new_rev, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: head.doc_class,
                            changed_fields,
                        }],
                    },
                    owner_notes.clone(),
                )?;

                let receipt = MutationReceiptToken::new(scope_cl.clone(), seq)?;
                let stored_resp = StoredCommittedNoteRevV1 {
                    value: NoteRevision {
                        note: source_id.clone(),
                        revision: new_rev.clone(),
                    },
                    receipt,
                    originating_grant: None,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "link".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "note".to_owned(),
                        entity_id: source_id.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id: new_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: Some(head.doc_class),
                        folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: owner_notes,
                    response_bytes: resp_bytes,
                    receipt_only: false,
                })
            })
        }),
    }
}

fn check_observed_digest(carrier: &str, declared: ContentDigest) -> Result<(), PortError> {
    if notarium_syntax::content_digest(carrier) != declared {
        return Err(DomainError::validation(ValidationReason::InvalidDigest).into());
    }
    Ok(())
}

fn observed_body_plan(
    before: &str,
    after: &str,
    identity: BodyIdentity,
) -> Result<notarium_core::patch::BodyPatchPlan, PortError> {
    use notarium_syntax::{carrier::Carrier, patch};

    // The room applies the header separately. Check the observed file size
    // and translate only the body, without counting the previous header.
    if after.len() > notarium_core::document::MAX_BLOB_BYTES {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    let old_body = Carrier::scan(before)?.body.slice(before)?;
    let new_body = Carrier::scan(after)?.body.slice(after)?;
    let span = ByteSpan::new(0, old_body.len())?;
    let plan = patch::plan(
        old_body,
        span,
        vec![(CarrierEditOrigin::Body, span, new_body.to_owned())],
    )?;
    Ok(patch::body_plan(old_body, &plan, identity)?)
}

fn observation_plan_fingerprint(plan: &CarrierPatchPlan) -> ContentDigest {
    let mut hash = blake3::Hasher::new_derive_key("notarium external observation plan v1");
    hash.update(notarium_syntax::patch::plan_digest(plan).as_bytes());
    ContentDigest::from_bytes(*hash.finalize().as_bytes())
}

async fn verify_observation_replay(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    deadline: &super::common::CommandDeadline,
    observation: &ExternalObservation,
    replayed: &StoredExternalObsReceiptV1,
    idemp: &crate::writer::CommandIdentitySpec,
) -> Result<(), PortError> {
    match &observation.content {
        ObservedContent::Carrier(carrier) => {
            check_observed_digest(carrier, observation.observed_digest)
        }
        ObservedContent::Planned(plan) => {
            if let Some(verified) = replayed.verified_plan
                && verified == observation_plan_fingerprint(plan)
            {
                return Ok(());
            }
            // The receipt binds this note and base. Verification is internal to the
            // write and never grants the caller access to the historical carrier.
            let scope = ctx.scope().clone();
            let note = observation.note.clone();
            let revision = observation.base_revision.clone();
            let authority = idemp.clone();
            ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
            let digest = store
                .with_read_tx_budget(Some(&ctx.budget), |tx| {
                    Box::pin(async move {
                        let srec = authority.authorize_pre_lookup_tx(tx, &scope, false).await?;
                        authority
                            .authorize_replay_match_tx(tx, &srec)
                            .await?
                            .discard();
                        if is_note_purge_fenced_tx(tx, &scope.space_id, note.as_str()).await? {
                            return Err(DomainError::ResourceNotFound.into());
                        }
                        let bytes = load_revision_metadata_opt_tx(tx, &scope, &revision)
                            .await?
                            .ok_or(DomainError::ResourceNotFound)?;
                        match RevisionMetadataEnvelope::decode(&bytes)?.payload {
                            RevisionMetadataPayload::Note(previous)
                                if previous.note_id == note
                                    && previous.lifecycle != Lifecycle::Purged =>
                            {
                                previous
                                    .content_digest
                                    .ok_or(DomainError::ResourceNotFound.into())
                            }
                            _ => Err(DomainError::ResourceNotFound.into()),
                        }
                    })
                })
                .await?;
            if digest != plan.base_content_hash {
                return Err(DomainError::validation(ValidationReason::SourceMismatch).into());
            }
            let bytes = store.read_verified_blob(ctx.scope(), digest).await?;
            // Re-check current authority, erasure, history and identity after CAS I/O.
            ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
            if try_replay_completed_receipt::<StoredExternalObsReceiptV1>(
                store,
                ctx.scope(),
                idemp,
                Some(&ctx.budget),
            )
            .await?
            .is_none()
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let base = std::str::from_utf8(&bytes).map_err(|_| {
                internal_not_committed("obs_corrupt_utf8", "carrier not valid UTF-8")
            })?;
            let carrier = notarium_syntax::patch::apply(base, plan)?;
            check_observed_digest(&carrier, observation.observed_digest)
        }
    }
}

async fn preflight_or_replay_observation_head(
    store: &CanonicalStore,
    ctx: &mut SpaceContext,
    request: &Mutation<ExternalObservation>,
    idemp: &crate::writer::CommandIdentitySpec,
    vault: Option<&VaultWrite>,
    deadline: &super::common::CommandDeadline,
) -> Result<
    PreflightOrReplay<ExternalObservationResult, (crate::SpaceRecord, super::common::NoteHeadRow)>,
    PortError,
> {
    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    let ctx_pf = ctx.clone();
    let note_pf = request.input.note.clone();
    let prec_pf = request.preconditions.clone();
    let confirmed_pf = ctx.confirmed_chat_step().cloned();
    let vault_pf = vault.cloned();
    let outcome = deadline
        .wait(&ctx.budget, || {
            preflight_or_replay_tx::<StoredExternalObsReceiptV1, _, _>(
                store,
                ctx,
                idemp,
                move |tx, live_space| {
                    Box::pin(async move {
                        if let Some(vault) = &vault_pf {
                            vault.check(tx, &ctx_pf).await?;
                            vault.check_watch_fence()?;
                        }
                        read_active_note_for_mutation_tx(
                            tx,
                            live_space,
                            ctx_pf.auth(),
                            &note_pf,
                            &prec_pf,
                            &NoteMutationAccess::Current,
                            confirmed_pf.as_deref(),
                        )
                        .await
                    })
                },
            )
        })
        .await??;
    deadline.remaining(&ctx.budget)?;
    match outcome {
        PreflightOrReplay::Replayed(replayed) => {
            deadline
                .prepare(&ctx.budget, || {
                    Box::pin(verify_observation_replay(
                        store,
                        ctx.clone(),
                        deadline,
                        &request.input,
                        &replayed,
                        idemp,
                    ))
                })
                .await?;
            Ok(PreflightOrReplay::Replayed(external_observation_result(
                replayed, true,
            )))
        }
        PreflightOrReplay::Proceed(head) => Ok(PreflightOrReplay::Proceed(head)),
    }
}

fn external_observation_identity(
    ctx: &SpaceContext,
    request: &Mutation<ExternalObservation>,
    vault_commit: Option<&notarium_core::ports::VaultObservationCommit>,
    vault_binding: Option<&crate::vault::VaultBinding>,
) -> Result<crate::writer::CommandIdentitySpec, PortError> {
    let mut fp = blake3::Hasher::new();
    fp.update(request.input.note.as_str().as_bytes());
    fp.update(&[0]);
    fp.update(request.input.observed_digest.as_bytes());
    fp.update(&[0]);
    fp.update(request.input.base_revision.as_str().as_bytes());
    fp.update(&[0]);
    fp.update(request.input.disk_identity.as_bytes());
    if let Some(commit) = vault_commit {
        fp.update(b"vault-observation-commit");
        fp.update(&CanonicalStore::encode_command_outcome(commit)?);
    }
    let idemp = derive_command_identity_spec(
        ctx,
        &request.identity,
        "accept_external_observation",
        fp.finalize().as_bytes(),
    )
    .with_preconditions(&request.preconditions);
    Ok(if vault_commit.is_some() {
        let check = match vault_binding {
            Some(binding) => crate::writer::replay::VaultReplayCheck::Binding {
                generation: binding.generation,
                root_identity: binding.root_identity,
            },
            None => crate::writer::replay::VaultReplayCheck::ObservationOutcome,
        };
        idemp.with_policy(
            ctx.auth(),
            crate::writer::replay::ReplayPolicy::Vault(
                vec![crate::writer::replay::ReplayResource::WriteUnpurged(
                    request.input.note.clone(),
                )],
                Box::new(check),
            ),
        )
    } else {
        idemp.for_note(ctx.auth(), &request.input.note)
    })
}

fn external_observation_result(
    outcome: StoredExternalObsReceiptV1,
    replayed: bool,
) -> ExternalObservationResult {
    ExternalObservationResult::Committed(Committed {
        value: outcome.value,
        receipt: outcome.receipt,
        replayed,
    })
}

impl CanonicalStore {
    /// Record the verified filesystem observation alongside its merged live carrier and snapshot.
    pub async fn commit_intercepted_external_observation(
        &self,
        mut ctx: SpaceContext,
        identity: CommandIdentity,
        preconditions: Preconditions,
        input: ExternalObservation,
        settlement: RoomCommandSettlement,
        vault_commit: Option<notarium_core::ports::VaultObservationCommit>,
    ) -> Result<ExternalObservationResult, PortError> {
        let deadline = CommandDeadline::start(&ctx.budget, "observation_room");
        let active_op = self.enter_write_op(&ctx.scope().space_id)?;
        let request = Mutation {
            identity,
            preconditions,
            input,
        };
        validate_mutation_identity(&ctx, &request.identity)?;
        super::common::reject_schema_precondition(&request.preconditions)?;
        let idemp = external_observation_identity(&ctx, &request, vault_commit.as_ref(), None)?;
        let work = match prepare_room_command_or_replay::<StoredExternalObsReceiptV1>(
            self,
            &mut ctx,
            deadline,
            &request.input.note,
            settlement,
            &idemp,
        )
        .await
        {
            Ok(PreflightOrReplay::Replayed(replayed)) => {
                deadline
                    .prepare(&ctx.budget, || {
                        Box::pin(verify_observation_replay(
                            self,
                            ctx.clone(),
                            &deadline,
                            &request.input,
                            &replayed,
                            &idemp,
                        ))
                    })
                    .await?;
                return Ok(external_observation_result(replayed, true));
            }
            Ok(PreflightOrReplay::Proceed(work)) => work,
            Err(error) => return observation_error(error),
        };
        if work.head.head_rev_id != request.input.base_revision {
            return Ok(ExternalObservationResult::Conflict {
                current: work.head.head_rev_id,
            });
        }
        let verified_plan = match &request.input.content {
            ObservedContent::Carrier(carrier) => {
                check_observed_digest(carrier, request.input.observed_digest)?;
                None
            }
            ObservedContent::Planned(plan) => {
                let carrier = notarium_syntax::patch::apply(&work.base_carrier, plan)?;
                check_observed_digest(&carrier, request.input.observed_digest)?;
                Some(observation_plan_fingerprint(plan))
            }
        };
        let (info, ticket) = work.stage_carrier(self, &ctx, deadline).await?;
        let intent = build_observation_intent(
            self,
            &ctx,
            &work.space,
            request,
            idemp,
            info,
            ticket,
            verified_plan,
            Some(CarrierRoomWrite::Accepted(work.transition)),
            vault_commit,
        );
        match self
            .submit_write_command_until_with_replay::<StoredExternalObsReceiptV1>(
                &ctx.budget,
                deadline.at,
                intent,
                Some(active_op),
            )
            .await
        {
            Ok((outcome, replayed)) => Ok(external_observation_result(outcome, replayed)),
            Err(error) => observation_error(error),
        }
    }
}

pub(crate) async fn accept_external_observation_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: Mutation<ExternalObservation>,
    vault: Option<Box<(VaultWrite, notarium_core::ports::VaultObservationCommit)>>,
) -> Result<ExternalObservationResult, PortError> {
    let deadline =
        super::common::CommandDeadline::start(&ctx.budget, "accept_external_observation");
    let budget = ctx.budget.clone();
    validate_mutation_identity(&ctx, &request.identity)?;
    super::common::reject_schema_precondition(&request.preconditions)?;
    if let Some(vault) = &vault {
        deadline
            .prepare(&budget, || vault.0.require_current_binding(store, &ctx))
            .await?;
    }
    let vault_commit = vault.as_ref().map(|entry| entry.1.clone());
    let vault_guard = vault.as_deref().map(|(guard, _)| guard);
    let idemp = external_observation_identity(
        &ctx,
        &request,
        vault_commit.as_ref(),
        vault_guard.map(VaultWrite::binding),
    )?;

    let (space_rec, base_head) = match preflight_or_replay_observation_head(
        store,
        &mut ctx,
        &request,
        &idemp,
        vault_guard,
        &deadline,
    )
    .await
    {
        Ok(PreflightOrReplay::Replayed(replayed)) => return Ok(replayed),
        Ok(PreflightOrReplay::Proceed(head)) => head,
        Err(error) => return observation_error(error),
    };

    if base_head.head_rev_id != request.input.base_revision {
        return Ok(ExternalObservationResult::Conflict {
            current: base_head.head_rev_id,
        });
    }
    let same_digest = base_head.content_digest == Some(request.input.observed_digest);
    if let ObservedContent::Carrier(carrier) = &request.input.content {
        check_observed_digest(carrier, request.input.observed_digest)?;
        if same_digest {
            deadline.remaining(&budget)?;
            return Ok(ExternalObservationResult::NoChange {
                revision: base_head.head_rev_id,
            });
        }
    }

    let base_digest = base_head.content_digest.ok_or_else(|| {
        internal_not_committed("obs_missing_digest", "active note lacks content_blake3")
    })?;
    let raw_bytes = deadline
        .wait(&budget, || {
            store.read_verified_blob(&space_rec.scope, base_digest)
        })
        .await??;
    let base_carrier = String::from_utf8(raw_bytes)
        .map_err(|_| internal_not_committed("obs_corrupt_utf8", "carrier not valid UTF-8"))?;

    let (new_carrier, verified_plan) = match &request.input.content {
        ObservedContent::Carrier(carrier) => (Cow::Borrowed(carrier.as_str()), None),
        ObservedContent::Planned(plan) => {
            let carrier = notarium_syntax::patch::apply(&base_carrier, plan)?;
            check_observed_digest(&carrier, request.input.observed_digest)?;
            if same_digest {
                #[cfg(feature = "test-support")]
                {
                    let pause = store
                        .writer_faults()?
                        .planned_observation_pause_once
                        .lock()
                        .expect("planned observation test pause")
                        .take();
                    if let Some(pause) = pause {
                        deadline
                            .wait(&budget, || async {
                                let _ = pause.entered.send(());
                                let _ = pause.release.await;
                            })
                            .await?;
                    }
                }
                let current = match preflight_or_replay_observation_head(
                    store,
                    &mut ctx,
                    &request,
                    &idemp,
                    vault_guard,
                    &deadline,
                )
                .await
                {
                    Ok(PreflightOrReplay::Replayed(replayed)) => return Ok(replayed),
                    Ok(PreflightOrReplay::Proceed((_, head))) => head.head_rev_id,
                    Err(PortError::Domain(DomainError::RevisionConflict { current, .. })) => {
                        current
                    }
                    Err(error) => return observation_error(error),
                };
                if current == base_head.head_rev_id {
                    return Ok(ExternalObservationResult::NoChange { revision: current });
                }
                return Ok(ExternalObservationResult::Conflict { current });
            }
            (
                Cow::Owned(carrier),
                Some(observation_plan_fingerprint(plan)),
            )
        }
    };
    let preparsed_hdr = if base_head.doc_class != DocClass::EncryptedNote {
        enforce_protected_frontmatter_unchanged_with_header(
            &base_carrier,
            &new_carrier,
            base_head.doc_class,
        )?
    } else {
        None
    };

    let mut reservation_opt = None;
    if let Some(interceptor) = store.inner.collab_interceptor.get()
        && base_head.doc_class == DocClass::UserDoc
    {
        if let Some(res) = interceptor.try_closed_room_reservation(
            ctx.scope(),
            &request.input.note,
            &request.identity,
        ) {
            reservation_opt = Some(CarrierRoomWrite::Reserved(res));
        } else {
            let (body_plan, header_mut) = match &request.input.content {
                ObservedContent::Planned(plan) => build_collab_edit_payload(
                    &request.input.note,
                    &base_carrier,
                    &new_carrier,
                    plan,
                    base_head.doc_class,
                    &base_head.head_rev_id,
                )?,
                ObservedContent::Carrier(_) => {
                    let (body_id, header_id) =
                        derive_body_header_identities(&base_head.head_rev_id);
                    (
                        observed_body_plan(&base_carrier, &new_carrier, body_id)?,
                        collab_raw_header(
                            &base_carrier,
                            &new_carrier,
                            base_head.doc_class,
                            header_id,
                        )?,
                    )
                }
            };
            ctx.budget.remaining = deadline.remaining(&budget)?;
            let unknown = || {
                crate::codec::unknown_commit_outcome(
                    "observation_room_outcome_unknown",
                    "the room may have applied the external observation",
                )
            };
            // A ready reply can distinguish a confirmed non-write from a lost room response.
            let reply = tokio::select! {
                biased;
                result = interceptor.intercept(InterceptedMutation {
                    context: ctx.clone(),
                    identity: request.identity.clone(),
                    preconditions: request.preconditions.clone(),
                    payload: InterceptedPayload::ExternalObservation {
                        observation: request.input.clone(),
                        body: body_plan,
                        header: header_mut,
                        vault_commit: vault_commit.clone(),
                    },
                }) => result?,
                () = budget.cancellation.cancelled() => return Err(unknown()),
                () = tokio::time::sleep_until(deadline.at) => return Err(unknown()),
            };
            match reply {
                InterceptionResult::Applied(outcome) => match *outcome {
                    InterceptedOutcome::ExternalObservation(outcome) => match &outcome {
                        ExternalObservationResult::Committed(committed)
                            if committed.value.note == request.input.note
                                && committed.receipt.scope() == ctx.scope() =>
                        {
                            return Ok(outcome);
                        }
                        ExternalObservationResult::Committed(_) => {
                            return Err(missing_applied_outcome());
                        }
                        _ => return Ok(outcome),
                    },
                    _ => return Err(missing_applied_outcome()),
                },
                InterceptionResult::Conflict(DomainError::RevisionConflict { .. }) => {
                    let current = match preflight_or_replay_observation_head(
                        store,
                        &mut ctx,
                        &request,
                        &idemp,
                        vault_guard,
                        &deadline,
                    )
                    .await
                    {
                        Ok(PreflightOrReplay::Replayed(replayed)) => return Ok(replayed),
                        Ok(PreflightOrReplay::Proceed((_, head))) => head.head_rev_id,
                        Err(PortError::Domain(DomainError::RevisionConflict {
                            current, ..
                        })) => current,
                        Err(error) => return observation_error(error),
                    };
                    return Ok(ExternalObservationResult::Conflict { current });
                }
                InterceptionResult::Conflict(other) => return observation_error(other.into()),
                InterceptionResult::ClosedRoomReservation(res) => {
                    reservation_opt = Some(CarrierRoomWrite::Reserved(res));
                }
            }
        }
    }

    let info = analyze_and_prepare_carrier_async(
        deadline,
        &budget,
        &new_carrier,
        base_head.doc_class,
        &base_head.slug,
        store.blob_codec(),
        preparsed_hdr,
    )
    .await?;
    let ticket = deadline
        .wait(&budget, || {
            store.stage_blob_for_batch(
                &space_rec.scope,
                space_rec.active_epoch,
                &info.prepared_blob,
                ctx.canonical_effect(),
            )
        })
        .await??;

    let intent = build_observation_intent(
        store,
        &ctx,
        &space_rec,
        request,
        idemp,
        info,
        ticket,
        verified_plan,
        reservation_opt,
        vault_commit,
    );
    ctx.budget.remaining = deadline.remaining(&budget)?;
    match deadline
        .submit_with_replay::<StoredExternalObsReceiptV1>(store, &ctx.budget, intent)
        .await
    {
        Ok((outcome, replayed)) => Ok(external_observation_result(outcome, replayed)),
        Err(error) => observation_error(error),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_observation_intent(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    space_rec: &crate::SpaceRecord,
    request: Mutation<ExternalObservation>,
    idemp: crate::writer::CommandIdentitySpec,
    info: PreparedCarrierInfo,
    ticket: crate::blobs::StagedBlobTicket,
    verified_plan: Option<ContentDigest>,
    reservation_opt: Option<CarrierRoomWrite>,
    vault_commit: Option<notarium_core::ports::VaultObservationCommit>,
) -> PreparedWriteIntent {
    let scope_cl = space_rec.scope.clone();
    let staged_bytes = ticket.compressed_size;
    let auth = ctx.auth().clone();
    let Mutation {
        identity,
        preconditions,
        input: obs_input,
    } = request;
    let room_store = store.clone();
    let vault_commit = vault_commit.map(|commit| (ctx.clone(), commit));

    PreparedWriteIntent {
        scope: scope_cl.clone(),
        active_epoch: space_rec.active_epoch,
        idempotency: Some(idemp),
        source_note_ids: vec![obs_input.note.clone()],
        staged_bytes,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope_cl.space_id).await?;
                auth.authorize_space_write(&live_space.space)?;
                let accepted_vault = if let Some((ctx, commit)) = &vault_commit {
                    let (binding, expected) = VaultWrite::prepare_observation_commit(
                        tx,
                        ctx,
                        &live_space,
                        &obs_input,
                        commit,
                    )
                    .await?;
                    Some((binding, expected))
                } else {
                    None
                };
                let head = load_note_head_row_tx(tx, &scope_cl.space_id, &obs_input.note).await?;
                if head.lifecycle != Lifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let (facts, anc) = head
                    .resource_facts_tx(tx, &live_space.space, &live_space.root_folder_id, true)
                    .await?;
                auth.authorize_direct_write(&facts, &facts)?;
                check_ability_scope(&facts, &anc, preconditions.ability_scope.as_ref())?;

                let room = prepare_carrier_room_tx(
                    tx,
                    item_ctx,
                    &room_store.inner.room_fences,
                    reservation_opt,
                    &identity,
                    &obs_input.note,
                )
                .await?;
                if head.head_rev_id != obs_input.base_revision {
                    return Err(DomainError::RevisionConflict {
                        current: head.head_rev_id,
                        lineage: None,
                    }
                    .into());
                }
                check_collab_preconditions_tx(
                    tx,
                    &scope_cl.space_id,
                    &obs_input.note,
                    &preconditions,
                )
                .await?;

                let seq = item_ctx.alloc_next_seq()?;
                let new_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let digest = info.prepared_blob.digest;

                item_ctx.record_staged_ticket(ticket.clone());
                activate_and_bind_blob_ref_tx(
                    tx,
                    &item_ctx.scope,
                    item_ctx.active_epoch,
                    &BlobReferenceClaim {
                        ticket,
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: obs_input.note.as_str().to_owned(),
                        owner_rev_id: new_rev.as_str().to_owned(),
                        resource_key: "carrier".to_owned(),
                    },
                    seq,
                )
                .await?;

                let room_grant =
                    matches!(&room, CarrierRoomCommit::Accepted(_)).then(|| auth.grant().clone());
                room.commit(
                    tx,
                    item_ctx,
                    &room_store,
                    &obs_input.note,
                    &head.head_rev_id,
                    &new_rev,
                    seq,
                )
                .await?;
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = ?, title_fold = ?, head_rev_id = ?, content_blake3 = ?,
                                 byte_size = ?, updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?,
                                 last_actor_id = ?
                             WHERE space_id = ? AND note_id = ?",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(obs_input.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("sqlite_obs_head", err.to_string()))?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE note_heads
                             SET title = $1, title_fold = $2, head_rev_id = $3, content_blake3 = $4,
                                 byte_size = $5, updated_seq = $6, updated_at_sec = $7, updated_at_nsec = $8,
                                 last_actor_id = $9
                             WHERE space_id = $10 AND note_id = $11",
                        )
                        .bind(&info.title)
                        .bind(&info.title_fold)
                        .bind(new_rev.as_str())
                        .bind(digest.as_bytes().as_slice())
                        .bind(info.byte_size as i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .bind(auth.principal().as_str())
                        .bind(scope_cl.space_id.as_str())
                        .bind(obs_input.note.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| internal_not_committed("pg_obs_head", err.to_string()))?;
                    }
                }

                let vault_binding = accepted_vault
                    .as_ref()
                    .map(|(binding, _)| (binding.generation, binding.root_identity));
                if let Some((binding, mut observation)) = accepted_vault {
                    // A merged carrier that has not reached disk cannot be
                    // the base of the next edit, move, or removal. Keep the
                    // previous base and use the fresh file stamp for the
                    // conditional publication of the merge.
                    if digest == obs_input.observed_digest {
                        observation.revision = new_rev.clone();
                        observation.carrier_digest = digest;
                    }
                    upsert_observation_tx(tx, &binding, &observation).await?;
                }
                if info.title_fold != head.title_fold {
                    insert_note_alias_tx(
                        tx,
                        &scope_cl.space_id,
                        &head.parent_folder_id,
                        &head.slug_fold,
                        &head.title_fold,
                        &obs_input.note,
                        seq,
                    )
                    .await?;
                }

                let current_schema = load_current_space_schema_tx(tx, &scope_cl.space_id).await?;
                let eval_fields = if head.doc_class == DocClass::EncryptedNote {
                    BTreeMap::new()
                } else {
                    evaluate_fields_with_schema(
                        info.raw_fields.as_ref(),
                        info.diagnostics.first(),
                        current_schema.as_ref().map(|s| &s.fields),
                    )
                };
                let run_opt = extract_agent_run_from_auth(&auth);
                let changed_fields =
                    changed_revision_fields_tx(tx, &scope_cl, &head.head_rev_id, &eval_fields)
                        .await?;
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        memory_slot: head.memory_slot.clone(),
                        folder_page: anc.cover_note.as_ref() == Some(&obs_input.note),
                        note_id: obs_input.note.clone(),
                        parent_folder_id: head.parent_folder_id,
                        is_root_child: anc.is_root_child,
                        slug: head.slug,
                        slug_fold: head.slug_fold,
                        title: info.title,
                        doc_class: head.doc_class,
                        lifecycle: Lifecycle::Active,
                        visibility_mask: head.visibility_mask,
                        byte_size: info.byte_size,
                        content_digest: Some(digest),
                        schema_revision: current_schema.map(|s| s.schema_revision),
                        raw_fields: info.raw_fields,
                        evaluated_fields: eval_fields,
                        diagnostics: info.diagnostics,
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &new_rev,
                    "note",
                    obs_input.note.as_str(),
                    seq,
                    seq,
                    Some(&head.head_rev_id),
                    None,
                    Some(digest),
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope_cl,
                        run_id,
                        auth.principal(),
                        seq,
                        seq,
                        now_ts,
                    )
                    .await?;
                }

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl.clone(),
                    range,
                    "accept_external_observation",
                    EffectBodyV1::Notes {
                        notes: vec![ChangedNoteSummaryV1 {
                            note_id: obs_input.note.clone(),
                            revision: new_rev.clone(),
                            rank_version: note_rank_version_digest(&new_rev, None),
                            lifecycle: Lifecycle::Active,
                            doc_class: head.doc_class,
                            changed_fields,
                        }],
                    },
                    vec![obs_input.note.clone()],
                )?;

                let receipt = MutationReceiptToken::new(scope_cl.clone(), seq)?;
                let mut stored_resp = StoredExternalObsReceiptV1 {
                    value: NoteRevision {
                        note: obs_input.note.clone(),
                        revision: new_rev.clone(),
                    },
                    receipt,
                    verified_plan,
                    vault_binding,
                    originating_grant: None,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;
                let detail = if room_grant.is_some() || verified_plan.is_some() {
                    Some(CanonicalStore::encode_command_outcome(
                        &StoredExternalObsReceiptV1 {
                            originating_grant: room_grant.clone(),
                            ..stored_resp.clone()
                        },
                    )?)
                } else {
                    None
                };
                let sanitized = if stored_resp.verified_plan.take().is_some() {
                    CanonicalStore::encode_command_outcome(&stored_resp)?
                } else {
                    resp_bytes.clone()
                };

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "accept_external_observation".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "note".to_owned(),
                        entity_id: obs_input.note.as_str().to_owned(),
                        op_kind: "edit".to_owned(),
                        rev_id: new_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: Some(head.doc_class),
                        folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: detail,
                    receipt_sanitized_blob: sanitized,
                    receipt_owner_note_ids: vec![obs_input.note],
                    response_bytes: resp_bytes,
                    receipt_only: false,
                })
            })
        }),
    }
}

/// Convert a revision conflict from an authorized canonical read or write.
fn observation_error(error: PortError) -> Result<ExternalObservationResult, PortError> {
    match error {
        PortError::Domain(DomainError::RevisionConflict { current, .. }) => {
            Ok(ExternalObservationResult::Conflict { current })
        }
        other => Err(other),
    }
}

async fn authorize_schema_placement_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    note: &NoteId,
    destination: &notarium_core::ids::FolderId,
) -> Result<
    (
        Option<crate::domain::common::NoteHeadRow>,
        crate::domain::common::FolderAncestryFacts,
        bool,
    ),
    PortError,
> {
    crate::writer::replay::authorize_schema_space(auth, &space.space)?;
    let (after, anc) = build_resource_facts_tx(
        tx,
        &space.space,
        destination,
        DocClass::UserDoc,
        None,
        None,
        true,
    )
    .await?;
    let head = load_note_head_row_opt_tx(tx, &space.space.id, note).await?;
    let is_cover = if let Some(head) = &head {
        let (before, source) = head
            .resource_facts_tx(tx, &space.space, &space.root_folder_id, true)
            .await?;
        auth.authorize_direct_write(&before, &after)?;
        if head.memory_slot.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        source.cover_note.as_ref() == Some(note)
    } else {
        auth.authorize_direct_write(&after, &after)?;
        false
    };
    Ok((head, anc, is_cover))
}

pub(crate) async fn update_space_schema_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    request: Mutation<UpdateSpaceSchema>,
) -> Result<Committed<SpaceSchemaRevision>, PortError> {
    let deadline =
        crate::domain::common::CommandDeadline::start(&ctx.budget, "update_space_schema");
    validate_mutation_identity(&ctx, &request.identity)?;
    super::common::require_note_room_preconditions(&request.preconditions)?;
    let slug_fold = normalize_slug_key(&request.input.slug)?;
    let (descriptor_msgpack, descriptor_fp) = encode_schema_descriptor(&request.input.schema)?;
    let info = analyze_and_prepare_carrier_async(
        deadline,
        &ctx.budget,
        &request.input.carrier,
        DocClass::UserDoc,
        &request.input.slug,
        store.blob_codec(),
        None,
    )
    .await?;

    let space_rec = deadline
        .prepare(&ctx.budget, || {
            store.read_space_fast_or_pool(&ctx.scope().space_id, Some(&ctx.budget))
        })
        .await?;
    space_rec.scope.check(ctx.scope())?;

    let mut fp_hasher = blake3::Hasher::new();
    fp_hasher.update(request.input.schema_note.as_str().as_bytes());
    fp_hasher.update(&[0]);
    fp_hasher.update(descriptor_fp.as_bytes());
    fp_hasher.update(&[0]);
    fp_hasher.update(info.prepared_blob.digest.as_bytes());
    let idemp = derive_command_identity_spec(
        &ctx,
        &request.identity,
        "update_space_schema",
        fp_hasher.finalize().as_bytes(),
    )
    .with_preconditions(&request.preconditions)
    .with_schema_placement(
        request
            .input
            .parent
            .as_ref()
            .unwrap_or(&space_rec.root_folder_id),
        &request.input.slug,
        request.input.expected_schema_revision.as_ref(),
    )
    .with_policy(
        ctx.auth(),
        crate::writer::replay::ReplayPolicy::Schema(vec![
            crate::writer::replay::ReplayResource::Create(
                request.input.schema_note.clone(),
                request.input.parent.clone(),
                DocClass::UserDoc,
            ),
        ]),
    );

    let admission = ctx.clone();
    let schema_note = request.input.schema_note.clone();
    let destination = request.input.parent.clone();
    let space_rec = match deadline
        .prepare(&ctx.budget, || {
            preflight_or_replay_tx::<StoredCommittedSchemaRevV1, _, _>(
                store,
                &ctx,
                &idemp,
                move |tx, srec| {
                    Box::pin(async move {
                        authorize_schema_placement_tx(
                            tx,
                            &srec,
                            admission.auth(),
                            &schema_note,
                            destination.as_ref().unwrap_or(&srec.root_folder_id),
                        )
                        .await?;
                        Ok(srec)
                    })
                },
            )
        })
        .await?
    {
        PreflightOrReplay::Replayed(replayed) => {
            deadline.remaining(&ctx.budget)?;
            return Ok(replayed.into_committed(true));
        }
        PreflightOrReplay::Proceed(srec) => srec,
    };

    let ticket = deadline
        .prepare(&ctx.budget, || {
            store.stage_blob_for_batch(
                &space_rec.scope,
                space_rec.active_epoch,
                &info.prepared_blob,
                ctx.canonical_effect(),
            )
        })
        .await?;
    let staged_bytes = ticket.compressed_size;

    let scope_cl = space_rec.scope.clone();
    let auth = ctx.auth().clone();
    let preconditions = request.preconditions.clone();
    let input = request.input;

    let room_fences = std::sync::Arc::clone(&store.inner.room_fences);
    let schema_identity = request.identity;
    let intent = PreparedWriteIntent {
        scope: scope_cl.clone(),
        active_epoch: space_rec.active_epoch,
        idempotency: Some(idemp),
        source_note_ids: vec![input.schema_note.clone()],
        staged_bytes,
        required_semantic_cut: None,
        execute: Box::new(move |tx, item_ctx| {
            Box::pin(async move {
                let live_space = load_space_record(tx, &scope_cl.space_id).await?;
                let parent_id = input
                    .parent
                    .clone()
                    .unwrap_or_else(|| item_ctx.root_folder_id.clone());
                let (existing_note, anc, folder_page) = authorize_schema_placement_tx(
                    tx,
                    &live_space,
                    &auth,
                    &input.schema_note,
                    &parent_id,
                )
                .await?;

                if let Some(head) = &existing_note {
                    super::folder_cover::validate_slug_change(
                        &head.slug_fold,
                        &slug_fold,
                        &input.slug,
                        folder_page,
                    )?;
                    if folder_page && head.parent_folder_id != parent_id {
                        return Err(DomainError::validation(
                            ValidationReason::InvalidPathComponent,
                        )
                        .into());
                    }
                } else {
                    super::folder_cover::validate_new_slug(&input.slug, false)?;
                }

                if existing_note.is_none() && preconditions.revision.is_some() {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let (guard, reservation) = room_fences
                    .try_lock_closed_for_rollback(&scope_cl, &input.schema_note, &schema_identity)
                    .await?
                    .ok_or_else(|| {
                        unavailable_retryable(
                            "collab_room_not_closed",
                            "schema note has an active collaborative room",
                            std::time::Duration::from_millis(50),
                        )
                    })?;
                crate::RoomFenceTable::stage_locked_reservation(
                    item_ctx,
                    guard,
                    reservation,
                    &schema_identity,
                )?;
                let has_closed_room = crate::domain::common::durable_note_room_state_tx(
                    tx,
                    &scope_cl.space_id,
                    &input.schema_note,
                )
                .await?
                .require_writable()?;
                check_collab_preconditions_tx(
                    tx,
                    &scope_cl.space_id,
                    &input.schema_note,
                    &preconditions,
                )
                .await?;
                let current_schema = load_current_space_schema_tx(tx, &scope_cl.space_id).await?;
                match (&current_schema, &input.expected_schema_revision) {
                    (Some(cur), exp_opt) if exp_opt.as_ref() != Some(&cur.schema_revision) => {
                        return Err(DomainError::RevisionConflict {
                            current: cur.schema_revision.clone(),
                            lineage: None,
                        }
                        .into());
                    }
                    (None, Some(unexpected)) => {
                        return Err(DomainError::RevisionConflict {
                            current: unexpected.clone(),
                            lineage: None,
                        }
                        .into());
                    }
                    _ => {}
                }

                if let Some(ex) = &existing_note {
                    if ex.lifecycle != Lifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    if ex.doc_class != DocClass::UserDoc {
                        return Err(DomainError::validation(ValidationReason::ClassMismatch).into());
                    }
                    if let Some(prec_rev) = &preconditions.revision
                        && *prec_rev != ex.head_rev_id
                    {
                        return Err(DomainError::RevisionConflict {
                            current: ex.head_rev_id.clone(),
                            lineage: None,
                        }
                        .into());
                    }
                }
                let placement_changed = existing_note
                    .as_ref()
                    .is_none_or(|ex| ex.parent_folder_id != parent_id || ex.slug_fold != slug_fold);
                if placement_changed {
                    super::common::check_note_sibling_collision_tx(
                        tx,
                        &item_ctx.space,
                        &item_ctx.root_folder_id,
                        Some(&auth),
                        &parent_id,
                        &input.slug,
                        &slug_fold,
                        existing_note.as_ref().map(|ex| &ex.note_id),
                        true,
                    )
                    .await?;
                    super::common::check_note_portable_folder_collision_tx(
                        tx,
                        &item_ctx.space,
                        &item_ctx.root_folder_id,
                        Some(&auth),
                        &parent_id,
                        &input.slug,
                        &slug_fold,
                        true,
                    )
                    .await?;
                }

                let seq = item_ctx.alloc_next_seq()?;
                let note_rev = new_revision_id()?;
                let schema_rev = new_revision_id()?;
                let now_ts = now_utc_timestamp()?;
                let (sec, nsec) = encode_timestamp_parts(now_ts);
                let seq_i64 = seq.get() as i64;
                let digest = info.prepared_blob.digest;

                item_ctx.record_staged_ticket(ticket.clone());
                activate_and_bind_blob_ref_tx(
                    tx,
                    &item_ctx.scope,
                    item_ctx.active_epoch,
                    &BlobReferenceClaim {
                        ticket,
                        owner_kind: BlobOwnerKind::NoteRevision,
                        owner_id: input.schema_note.as_str().to_owned(),
                        owner_rev_id: note_rev.as_str().to_owned(),
                        resource_key: "carrier".to_owned(),
                    },
                    seq,
                )
                .await?;

                let op_kind = if let Some(ex) = &existing_note {
                    match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query(
                                "UPDATE note_heads
                                 SET parent_folder_id = ?, slug = ?, slug_fold = ?, title = ?,
                                     title_fold = ?, head_rev_id = ?, content_blake3 = ?, byte_size = ?,
                                     updated_seq = ?, updated_at_sec = ?, updated_at_nsec = ?, last_actor_id = ?
                                 WHERE space_id = ? AND note_id = ?",
                            )
                            .bind(parent_id.as_str())
                            .bind(&input.slug)
                            .bind(&slug_fold)
                            .bind(&info.title)
                            .bind(&info.title_fold)
                            .bind(note_rev.as_str())
                            .bind(digest.as_bytes().as_slice())
                            .bind(info.byte_size as i64)
                            .bind(seq_i64)
                            .bind(sec)
                            .bind(nsec)
                            .bind(auth.principal().as_str())
                            .bind(scope_cl.space_id.as_str())
                            .bind(input.schema_note.as_str())
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_upd_schema_note", err.to_string())
                            })?;
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query(
                                "UPDATE note_heads
                                 SET parent_folder_id = $1, slug = $2, slug_fold = $3, title = $4,
                                     title_fold = $5, head_rev_id = $6, content_blake3 = $7, byte_size = $8,
                                     updated_seq = $9, updated_at_sec = $10, updated_at_nsec = $11, last_actor_id = $12
                                 WHERE space_id = $13 AND note_id = $14",
                            )
                            .bind(parent_id.as_str())
                            .bind(&input.slug)
                            .bind(&slug_fold)
                            .bind(&info.title)
                            .bind(&info.title_fold)
                            .bind(note_rev.as_str())
                            .bind(digest.as_bytes().as_slice())
                            .bind(info.byte_size as i64)
                            .bind(seq_i64)
                            .bind(sec)
                            .bind(nsec)
                            .bind(auth.principal().as_str())
                            .bind(scope_cl.space_id.as_str())
                            .bind(input.schema_note.as_str())
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_upd_schema_note", err.to_string())
                            })?;
                        }
                    }
                    if parent_id != ex.parent_folder_id
                        || slug_fold != ex.slug_fold
                        || info.title_fold != ex.title_fold
                    {
                        insert_note_alias_tx(
                            tx,
                            &scope_cl.space_id,
                            &ex.parent_folder_id,
                            &ex.slug_fold,
                            &ex.title_fold,
                            &input.schema_note,
                            seq,
                        )
                        .await?;
                    }
                    if ex.parent_folder_id != parent_id {
                        "move"
                    } else if ex.slug_fold != slug_fold {
                        "rename"
                    } else {
                        "edit"
                    }
                } else {
                    match tx {
                        BackendConn::Sqlite(conn) => {
                            sqlx::query(
                                "INSERT INTO note_heads (
                                    space_id, note_id, parent_folder_id, slug, slug_fold,
                                    title, title_fold, doc_class, head_rev_id,
                                    content_blake3, byte_size, lifecycle_state, visibility_mask,
                                    settlement_successor_id, created_seq, updated_seq,
                                    created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id
                                 ) VALUES (?, ?, ?, ?, ?, ?, ?, 'user-doc', ?, ?, ?, 'active', 0, NULL, ?, ?, ?, ?, ?, ?, ?)",
                            )
                            .bind(scope_cl.space_id.as_str())
                            .bind(input.schema_note.as_str())
                            .bind(parent_id.as_str())
                            .bind(&input.slug)
                            .bind(&slug_fold)
                            .bind(&info.title)
                            .bind(&info.title_fold)
                            .bind(note_rev.as_str())
                            .bind(digest.as_bytes().as_slice())
                            .bind(info.byte_size as i64)
                            .bind(seq_i64)
                            .bind(seq_i64)
                            .bind(sec)
                            .bind(nsec)
                            .bind(sec)
                            .bind(nsec)
                            .bind(auth.principal().as_str())
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("sqlite_ins_schema_note", err.to_string())
                            })?;
                        }
                        BackendConn::Postgres(conn) => {
                            sqlx::query(
                                "INSERT INTO note_heads (
                                    space_id, note_id, parent_folder_id, slug, slug_fold,
                                    title, title_fold, doc_class, head_rev_id,
                                    content_blake3, byte_size, lifecycle_state, visibility_mask,
                                    settlement_successor_id, created_seq, updated_seq,
                                    created_at_sec, created_at_nsec, updated_at_sec, updated_at_nsec, last_actor_id
                                 ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'user-doc', $8, $9, $10, 'active', 0, NULL, $11, $11, $12, $13, $12, $13, $14)",
                            )
                            .bind(scope_cl.space_id.as_str())
                            .bind(input.schema_note.as_str())
                            .bind(parent_id.as_str())
                            .bind(&input.slug)
                            .bind(&slug_fold)
                            .bind(&info.title)
                            .bind(&info.title_fold)
                            .bind(note_rev.as_str())
                            .bind(digest.as_bytes().as_slice())
                            .bind(info.byte_size as i64)
                            .bind(seq_i64)
                            .bind(sec)
                            .bind(nsec)
                            .bind(auth.principal().as_str())
                            .execute(&mut **conn)
                            .await
                            .map_err(|err| {
                                internal_not_committed("pg_ins_schema_note", err.to_string())
                            })?;
                        }
                    }
                    "create"
                };

                if has_closed_room {
                    crate::domain::common::sync_closed_collab_session_on_direct_write_tx(
                        tx,
                        &scope_cl.space_id,
                        &input.schema_note,
                        &note_rev,
                        seq,
                    )
                    .await?;
                }
                // Atomically flip `space_field_schemas` current head!
                match tx {
                    BackendConn::Sqlite(conn) => {
                        sqlx::query(
                            "UPDATE space_field_schemas SET is_current = 0
                             WHERE space_id = ? AND is_current = 1",
                        )
                        .bind(scope_cl.space_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_clear_cur_schema", err.to_string())
                        })?;

                        sqlx::query(
                            "INSERT INTO space_field_schemas (
                                space_id, schema_rev_id, schema_note_id, is_current,
                                descriptor_msgpack, descriptor_fingerprint, created_seq,
                                visibility_seq, created_at_sec, created_at_nsec
                             ) VALUES (?, ?, ?, 1, ?, ?, ?, ?, ?, ?)",
                        )
                        .bind(scope_cl.space_id.as_str())
                        .bind(schema_rev.as_str())
                        .bind(input.schema_note.as_str())
                        .bind(&descriptor_msgpack)
                        .bind(descriptor_fp.as_bytes().as_slice())
                        .bind(seq_i64)
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("sqlite_ins_space_schema", err.to_string())
                        })?;
                    }
                    BackendConn::Postgres(conn) => {
                        sqlx::query(
                            "UPDATE space_field_schemas SET is_current = 0
                             WHERE space_id = $1 AND is_current = 1",
                        )
                        .bind(scope_cl.space_id.as_str())
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_clear_cur_schema", err.to_string())
                        })?;

                        sqlx::query(
                            "INSERT INTO space_field_schemas (
                                space_id, schema_rev_id, schema_note_id, is_current,
                                descriptor_msgpack, descriptor_fingerprint, created_seq,
                                visibility_seq, created_at_sec, created_at_nsec
                             ) VALUES ($1, $2, $3, 1, $4, $5, $6, $6, $7, $8)",
                        )
                        .bind(scope_cl.space_id.as_str())
                        .bind(schema_rev.as_str())
                        .bind(input.schema_note.as_str())
                        .bind(&descriptor_msgpack)
                        .bind(descriptor_fp.as_bytes().as_slice())
                        .bind(seq_i64)
                        .bind(sec)
                        .bind(nsec)
                        .execute(&mut **conn)
                        .await
                        .map_err(|err| {
                            internal_not_committed("pg_ins_space_schema", err.to_string())
                        })?;
                    }
                }

                let eval_fields = evaluate_fields_with_schema(
                    info.raw_fields.as_ref(),
                    info.diagnostics.first(),
                    Some(&input.schema),
                );
                let run_opt = extract_agent_run_from_auth(&auth);
                let meta = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(
                    NoteRevisionMetadata {
                        memory_slot: None,
                        folder_page,
                        note_id: input.schema_note.clone(),
                        parent_folder_id: parent_id,
                        is_root_child: anc.is_root_child,
                        slug: input.slug,
                        slug_fold,
                        title: info.title,
                        doc_class: DocClass::UserDoc,
                        lifecycle: Lifecycle::Active,
                        visibility_mask: existing_note.as_ref().map_or(0, |ex| ex.visibility_mask),
                        byte_size: info.byte_size,
                        content_digest: Some(digest),
                        schema_revision: Some(schema_rev.clone()),
                        raw_fields: info.raw_fields,
                        evaluated_fields: eval_fields,
                        diagnostics: info.diagnostics,
                        logical_updated_at: None,
                    },
                ))
                .encode()?;

                insert_revision_row(
                    tx,
                    &scope_cl,
                    &note_rev,
                    "note",
                    input.schema_note.as_str(),
                    seq,
                    seq,
                    existing_note.as_ref().map(|e| &e.head_rev_id),
                    None,
                    Some(digest),
                    &meta,
                    auth.principal(),
                    run_opt.as_ref(),
                    now_ts,
                )
                .await?;

                if let Some(run_id) = &run_opt {
                    upsert_agent_run_head_tx(
                        tx,
                        &scope_cl,
                        run_id,
                        auth.principal(),
                        seq,
                        seq,
                        now_ts,
                    )
                    .await?;
                }

                let cmd_id = new_prefixed_hex_id("cmd_")?;
                let payload_id = format!("eff:{cmd_id}");
                let range = notarium_core::ports::CommandSeqRange::new(seq, seq)?;
                let cp = build_effect_payload_draft(
                    payload_id,
                    scope_cl.clone(),
                    range,
                    "update_space_schema",
                    EffectBodyV1::AwaitProjection {
                        reason: StoredAwaitReasonV1::Structural,
                    },
                    vec![input.schema_note.clone()],
                )?;

                let receipt = MutationReceiptToken::new(scope_cl.clone(), seq)?;
                let stored_resp = StoredCommittedSchemaRevV1 {
                    value: SpaceSchemaRevision {
                        schema_revision: schema_rev,
                        schema_note: input.schema_note.clone(),
                        note_revision: note_rev.clone(),
                        descriptor_fingerprint: descriptor_fp,
                    },
                    receipt,
                };
                let resp_bytes = CanonicalStore::encode_command_outcome(&stored_resp)?;

                Ok(ItemCommitArtifacts {
                    command_id: cmd_id,
                    command_kind: "update_space_schema".to_owned(),
                    events: vec![BatchEventDraft {
                        space_seq: seq,
                        entity_type: "note".to_owned(),
                        entity_id: input.schema_note.as_str().to_owned(),
                        op_kind: op_kind.to_owned(),
                        rev_id: note_rev,
                        lifecycle: Lifecycle::Active,
                        doc_class: Some(DocClass::UserDoc),
                        folder_effects: notarium_core::ports::FolderChangeEffects::none(),
                    }],
                    change_payload: Some(cp),
                    receipt_detail_blob: None,
                    receipt_sanitized_blob: resp_bytes.clone(),
                    receipt_owner_note_ids: vec![input.schema_note],
                    response_bytes: resp_bytes,
                    receipt_only: false,
                })
            })
        }),
    };

    let (stored, replayed) = deadline
        .submit_with_replay::<StoredCommittedSchemaRevV1>(store, &ctx.budget, intent)
        .await?;
    Ok(stored.into_committed(replayed))
}

// Keep the schema row from the authorized note snapshot. A large descriptor
// and its generated observations can take longer to decode than the SQL lease.
pub(crate) enum NoteFieldsRead {
    Stored(EvaluatedFields),
    Live {
        schema: Option<super::common::SpaceSchemaRow>,
        raw: Option<BTreeMap<String, YamlValue>>,
        cached: Option<(Option<RevisionId>, EvaluatedFields)>,
    },
}

impl NoteFieldsRead {
    pub(crate) fn evaluate(
        self,
        diagnostic: Option<&Diagnostic>,
    ) -> Result<EvaluatedFields, PortError> {
        match self {
            Self::Stored(fields) => Ok(fields),
            Self::Live {
                schema,
                raw,
                cached,
            } => {
                let schema = schema.map(super::common::decode_space_schema).transpose()?;
                if let Some((revision, fields)) = cached
                    && revision.as_ref() == schema.as_ref().map(|s| &s.schema_revision)
                {
                    return Ok(fields);
                }
                Ok(evaluate_fields_with_schema(
                    raw.as_ref(),
                    diagnostic,
                    schema.as_ref().map(|s| &s.fields),
                ))
            }
        }
    }

    async fn finish(
        self,
        diagnostic: Option<&Diagnostic>,
        deadline: &CommandDeadline,
        budget: &notarium_core::ports::CallBudget,
    ) -> Result<EvaluatedFields, PortError> {
        const ASYNC_SCHEMA_THRESHOLD_BYTES: usize = 64 * 1024;
        if !matches!(
            &self,
            Self::Live { schema: Some((_, _, descriptor, _)), .. }
                if descriptor.len() > ASYNC_SCHEMA_THRESHOLD_BYTES
        ) {
            return self.evaluate(diagnostic);
        }
        let diagnostic = diagnostic.cloned();
        deadline
            .prepare(budget, || async move {
                let mut work = tokio::task::JoinSet::new();
                work.spawn_blocking(move || self.evaluate(diagnostic.as_ref()));
                work.join_next()
                    .await
                    .expect("one field evaluation")
                    .map_err(|err| {
                        internal_not_committed("schema_evaluation_join", err.to_string())
                    })?
            })
            .await
    }
}

/// A folder move or marking a project does not rewrite descendant notes.
/// An explicit read of the current revision therefore uses the same placement
/// as an unversioned read. Older revisions require both placements.
struct AuthorizedRevision {
    current_ability_scope: Option<notarium_core::ports::AbilityScope>,
    fixed_memory: bool,
    revision: RevisionId,
    recorded: ResourceFacts,
    lifecycle: Lifecycle,
    live_if_historical: Option<(ResourceFacts, Lifecycle)>,
    digest: ContentDigest,
    parent: Option<notarium_core::ids::FolderId>,
    provenance: notarium_core::ports::NoteProvenance,
    byte_size: u64,
    slug_fold: String,
    raw_fields: Option<BTreeMap<String, YamlValue>>,
    evaluated_fields: EvaluatedFields,
    diagnostics: Vec<Diagnostic>,
}

async fn authorized_revision_tx(
    tx: &mut BackendConn<'_>,
    space_rec: &crate::SpaceRecord,
    auth: &EngineAuthContext,
    request: &GetNote,
    boundary: &mut PendingTaint,
) -> Result<AuthorizedRevision, PortError> {
    let scope = &space_rec.scope;
    let req_note = &request.note;
    let required_seq = match &request.causal {
        CausalBasis::Exact(receipts) => {
            let mut max_s = SpaceSeq::ZERO;
            for r in receipts.for_scope(scope)? {
                match tx {
                    BackendConn::Postgres(_) => {
                        // The Space scope and last_seq are already in this snapshot.
                        crate::runtime::require_command_end_tx(tx, scope, r.seq()).await?;
                    }
                    BackendConn::Sqlite(_) => {
                        validate_snapshot_cutoff_tx(tx, scope, Some(r.seq())).await?;
                    }
                }
                max_s = max_s.max(r.seq());
            }
            max_s
        }
        CausalBasis::Await(wm) => wm.required(scope)?,
    };
    if required_seq > space_rec.last_seq {
        return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
    }

    if is_note_purge_fenced_tx(tx, &scope.space_id, req_note.as_str()).await? {
        return Err(DomainError::ResourceNotFound.into());
    }

    let live_head = load_note_head_row_tx(tx, &scope.space_id, req_note).await?;
    if live_head.lifecycle == Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }

    let (live_facts, live_ancestry) = live_head
        .resource_facts_tx(tx, &space_rec.space, &space_rec.root_folder_id, false)
        .await?;
    let live_effective_lc =
        super::common::combine_lifecycle(live_head.lifecycle, live_ancestry.folder_lifecycle);
    if live_effective_lc == Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }
    boundary.merge(auth.check_read(&live_facts)?);
    let current_ability_scope = if live_head.doc_class == DocClass::Skill {
        live_ancestry.ability_scope(&space_rec.space)
    } else {
        None
    };

    let target_rev_id = request.revision.as_ref().unwrap_or(&live_head.head_rev_id);
    let historical = target_rev_id != &live_head.head_rev_id;
    const SQL: &str =
        "SELECT metadata_msgpack, visibility_seq, actor_id, created_at_sec, created_at_nsec
           FROM revisions WHERE space_id=$1 AND rev_id=$2 AND entity_type='note' AND entity_key=$3";
    let revision: Option<(Vec<u8>, i64, String, i64, i32)> =
        on_backend!(tx, |conn| sqlx::query_as(SQL)
            .bind(scope.space_id.as_str())
            .bind(target_rev_id.as_str())
            .bind(req_note.as_str())
            .fetch_optional(&mut **conn)
            .await)
        .map_err(|err| crate::runtime::pg_read_error("get_note_revision", err))?;

    let Some((raw_meta, visibility_seq, actor, seconds, nanos)) = revision else {
        return Err(DomainError::ResourceNotFound.into());
    };
    let env = RevisionMetadataEnvelope::decode(&raw_meta)?;
    let RevisionMetadataPayload::Note(nm) = env.payload else {
        return Err(internal_not_committed(
            "corrupt_note_rev_payload",
            "expected Note metadata payload",
        ));
    };
    if nm.lifecycle == Lifecycle::Purged {
        return Err(DomainError::ResourceNotFound.into());
    }
    let digest = nm.content_digest.ok_or_else(|| {
        internal_not_committed("note_rev_missing_digest", "note revision lacks digest")
    })?;
    let (facts, ancestry, lifecycle, live_if_historical) = if historical {
        let cutoff = crate::codec::i64_to_space_seq(visibility_seq)?;
        let mut hist_cache = FolderAncestryCache::at_cut(scope, cutoff);
        let (facts, ancestry) = hist_cache
            .build_resource_facts_tx(
                tx,
                &space_rec.space,
                &nm.parent_folder_id,
                nm.doc_class,
                nm.memory_slot.as_ref(),
                Some(req_note.clone()),
                false,
            )
            .await?;
        let lifecycle = super::common::combine_lifecycle(nm.lifecycle, ancestry.folder_lifecycle);
        if lifecycle == Lifecycle::Purged {
            return Err(DomainError::ResourceNotFound.into());
        }
        boundary.merge(auth.check_read(&facts)?);
        (
            facts,
            ancestry,
            lifecycle,
            Some((live_facts, live_effective_lc)),
        )
    } else {
        (live_facts, live_ancestry, live_effective_lc, None)
    };
    let mut provenance = ancestry.note_provenance(
        req_note,
        &nm.slug,
        nm.title,
        notarium_core::ids::PrincipalId::parse(&actor)?,
        nm.logical_updated_at
            .unwrap_or(crate::codec::decode_timestamp_parts(seconds, nanos)?),
    );
    if !auth.can_access_space_wide(&scope.space_id) {
        provenance.path = auth.visible_note_path(&facts, &provenance.path)?;
    }
    let parent = super::common::note_parent(
        Some(auth),
        &facts,
        nm.parent_folder_id,
        &space_rec.root_folder_id,
    );
    Ok(AuthorizedRevision {
        current_ability_scope,
        fixed_memory: nm.memory_slot.is_some(),
        revision: target_rev_id.clone(),
        recorded: facts,
        lifecycle,
        live_if_historical,
        digest,
        parent,
        provenance,
        byte_size: nm.byte_size,
        slug_fold: nm.slug_fold,
        raw_fields: nm.raw_fields,
        evaluated_fields: nm.evaluated_fields,
        diagnostics: nm.diagnostics,
    })
}

pub(crate) async fn get_note_metadata_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &EngineAuthContext,
    request: &GetNote,
    boundary: &mut PendingTaint,
) -> Result<NoteMetadataSnapshot, PortError> {
    let read = authorized_revision_tx(tx, space, auth, request, boundary).await?;
    let mut metadata = ClassifiedMetadata::from_canonical(
        NoteRef {
            space_id: space.scope.space_id.clone(),
            note_id: request.note.clone(),
        },
        read.revision,
        read.recorded,
        read.lifecycle,
        read.digest,
    )?;
    if let Some((current, lifecycle)) = read.live_if_historical {
        metadata.bind_current(current, lifecycle)?;
    }
    Ok(NoteMetadataSnapshot {
        current_ability_scope: read.current_ability_scope,
        fixed_memory: read.fixed_memory,
        metadata,
        parent: read.parent,
        byte_size: read.byte_size,
        provenance: Some(read.provenance),
    })
}

pub(super) async fn get_note_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: GetNote,
    deadline: &super::common::CommandDeadline,
) -> Result<(NoteSnapshot, notarium_core::auth::PendingTaint), PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let note = request.note.clone();
    let explicit = request.revision.is_some();

    let started = store.is_postgres().then(std::time::Instant::now);
    let record_failure = |phase: &'static str, error: PortError| {
        if let Some(started) = started
            && matches!(error, PortError::DeadlineExceeded(_))
        {
            tracing::warn!(
                phase,
                elapsed_us = started.elapsed().as_micros() as u64,
                "PostgreSQL note read reached its deadline"
            );
        }
        error
    };
    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    let store_in = store.clone();
    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope.space_id).await?;
                space_rec.scope.check(&scope)?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut boundary = auth.check_space_boundary(&space_rec.space)?;

                let inner = async {
                    let read =
                        authorized_revision_tx(tx, &space_rec, &auth, &request, &mut boundary)
                            .await?;
                    let historical = read.live_if_historical.is_some();
                    let current = read
                        .live_if_historical
                        .as_ref()
                        .map_or(&read.recorded, |(facts, _)| facts);
                    let fields = if current.class == DocClass::EncryptedNote {
                        NoteFieldsRead::Stored(BTreeMap::new())
                    } else if historical {
                        NoteFieldsRead::Stored(read.evaluated_fields)
                    } else {
                        NoteFieldsRead::Live {
                            schema: super::common::read_space_schema_tx(tx, &scope.space_id, None)
                                .await?,
                            raw: read.raw_fields,
                            cached: None,
                        }
                    };
                    let fast_local_read = store_in
                        .try_prepare_local_blob_read_in_tx(tx, &scope.space_id, read.digest)
                        .await?;

                    Ok((
                        read.revision,
                        historical,
                        read.recorded,
                        read.lifecycle,
                        read.digest,
                        read.parent,
                        read.byte_size,
                        fields,
                        read.diagnostics,
                        read.provenance,
                        fast_local_read,
                    ))
                }
                .await;

                Ok((inner, boundary))
            })
        })
        .await
        .map_err(|err| record_failure("revision_and_authorization", err))?;

    let (
        rev_id,
        historical,
        recorded_facts,
        lifecycle,
        digest,
        parent_opt,
        byte_size,
        fields,
        diagnostics,
        provenance,
        fast_local_read,
    ) = match tx_result {
        Ok(found) => found,
        Err(err) => {
            if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
                boundary.discard();
                return Err(record_failure("revision_and_authorization", deadline_err));
            }
            return boundary
                .finish_boundary(ctx.auth(), Err(err))
                .map_err(|err| record_failure("revision_and_authorization", err));
        }
    };
    let mut pending_taint = boundary;
    let post_res: Result<(NoteSnapshot, notarium_core::auth::PendingTaint), PortError> = async {
        let fields = fields
            .finish(diagnostics.first(), deadline, &ctx.budget)
            .await?;
        ctx.budget.remaining = deadline
            .remaining(&ctx.budget)
            .map_err(|err| record_failure("blob", err))?;
        let raw_bytes = match fast_local_read {
            Some(plan) => {
                let pub_id = plan.publication_id().to_owned();
                let outcome = deadline
                    .prepare(&ctx.budget, || plan.read_verified_or_not_found_async())
                    .await;
                match outcome {
                    Ok(out) => {
                        ctx.budget.remaining = deadline
                            .remaining(&ctx.budget)
                            .map_err(|err| record_failure("blob", err))?;
                        store
                            .resolve_local_read_outcome(
                                &ctx.scope().space_id,
                                &pub_id,
                                out,
                                Some(&ctx.budget),
                            )
                            .await
                    }
                    Err(err) => Err(err),
                }
            }
            None => {
                store
                    .read_verified_blob_with_budget(ctx.scope(), digest, Some(&ctx.budget))
                    .await
            }
        }
        .map_err(|err| record_failure("blob", err))?;
        let content = String::from_utf8(raw_bytes).map_err(|_| {
            internal_not_committed("get_note_utf8", "note carrier is not valid UTF-8")
        })?;

        ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
        let (live, original, recheck_taint) =
            recheck_note_read(store, &ctx, &note, (!historical).then_some(&rev_id))
                .await
                .map_err(|err| record_failure("current_authorization", err))?;
        // An explicit ID pins the revision across both a folder move and
        // a new head. The selected and current placements are checked above.
        if !explicit
            && (live.facts.class != recorded_facts.class
                || live.facts.project != recorded_facts.project)
        {
            recheck_taint.discard();
            return Err(DomainError::ResourceNotFound.into());
        }

        let mut document = ClassifiedDocument::from_canonical(
            NoteRef {
                space_id: ctx.scope().space_id.clone(),
                note_id: note,
            },
            rev_id,
            recorded_facts,
            lifecycle,
            content,
            digest,
        )?;
        if let Some((facts, lifecycle)) = original {
            document.bind_original(facts, lifecycle)?;
        }
        document.bind_current(live.facts, live.lifecycle)?;

        deadline.remaining(&ctx.budget)?;
        Ok((
            NoteSnapshot {
                current_ability_scope: live.ability_scope,
                document,
                parent: parent_opt,
                byte_size,
                fields,
                diagnostics,
                provenance: Some(provenance),
            },
            recheck_taint,
        ))
    }
    .await;
    match post_res {
        Ok((snapshot, recheck_taint)) => {
            pending_taint.merge(recheck_taint);
            Ok((snapshot, pending_taint))
        }
        Err(err) => {
            if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
                pending_taint.discard();
                return Err(deadline_err);
            }
            pending_taint.finish_boundary(ctx.auth(), Err(err))
        }
    }
}

pub(super) async fn get_note_metadata_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    request: GetNote,
    deadline: &CommandDeadline,
) -> Result<(NoteMetadataSnapshot, PendingTaint), PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope.space_id).await?;
                space_rec.scope.check(&scope)?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut boundary = auth.check_space_boundary(&space_rec.space)?;

                let inner =
                    get_note_metadata_tx(tx, &space_rec, &auth, &request, &mut boundary).await;
                Ok((inner, boundary))
            })
        })
        .await?;
    if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
        boundary.discard();
        return Err(deadline_err);
    }
    match tx_result {
        Ok(snapshot) => Ok((snapshot, boundary)),
        Err(err) => boundary.finish_boundary(ctx.auth(), Err(err)),
    }
}

pub(super) async fn get_note_metadata_batch_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    requests: Vec<GetNote>,
    deadline: &super::common::CommandDeadline,
) -> Result<
    (
        Vec<Option<ClassifiedMetadata>>,
        notarium_core::auth::PendingTaint,
    ),
    PortError,
> {
    const MAX_CATALOG_BATCH: usize = 2048;
    if requests.len() > MAX_CATALOG_BATCH {
        return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
    }
    if requests.is_empty() {
        return Ok((Vec::new(), notarium_core::auth::PendingTaint::CLEAN));
    }
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope.space_id).await?;
                space_rec.scope.check(&scope)?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let boundary = auth.check_space_boundary(&space_rec.space)?;

                let inner: Result<_, PortError> = async {
                    // Validate every causal cut in one batched query across the batch.
                    let mut exact_seqs = std::collections::BTreeSet::new();
                    let mut max_required = SpaceSeq::ZERO;
                    for req in &requests {
                        match &req.causal {
                            CausalBasis::Exact(receipts) => {
                                for r in receipts.for_scope(&scope)? {
                                    exact_seqs.insert(r.seq());
                                    max_required = max_required.max(r.seq());
                                }
                            }
                            CausalBasis::Await(wm) => {
                                let s = wm.required(&scope)?;
                                if s > space_rec.last_seq {
                                    return Err(DomainError::validation(
                                        ValidationReason::InvalidCutoff,
                                    )
                                    .into());
                                }
                                max_required = max_required.max(s);
                            }
                        }
                    }
                    if max_required > space_rec.last_seq {
                        return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
                    }
                    crate::runtime::require_command_ends_batch_tx(
                        tx,
                        &space_rec,
                        &scope,
                        &exact_seqs,
                    )
                    .await?;

                    let mut distinct_notes = Vec::new();
                    let mut seen_notes = std::collections::BTreeSet::new();
                    for req in &requests {
                        if seen_notes.insert(req.note.clone()) {
                            distinct_notes.push(req.note.clone());
                        }
                    }
                    let fenced = super::common::load_purge_fenced_notes_batch_tx(
                        tx,
                        &scope.space_id,
                        &distinct_notes,
                    )
                    .await?;
                    let unfenced_notes: Vec<NoteId> = distinct_notes
                        .into_iter()
                        .filter(|nid| !fenced.contains(nid))
                        .collect();
                    let heads = super::common::load_note_heads_batch_tx(
                        tx,
                        &scope.space_id,
                        &unfenced_notes,
                    )
                    .await?;

                    let mut rev_ids = Vec::new();
                    let mut seen_revs = std::collections::BTreeSet::new();
                    for req in &requests {
                        let Some(head) = heads.get(&req.note) else {
                            continue;
                        };
                        if head.lifecycle == Lifecycle::Purged {
                            continue;
                        }
                        let target_rev = req.revision.as_ref().unwrap_or(&head.head_rev_id);
                        if seen_revs.insert(target_rev.clone()) {
                            rev_ids.push(target_rev.clone());
                        }
                    }
                    let revs = super::common::load_note_revision_facts_batch_tx(
                        tx,
                        &scope.space_id,
                        &rev_ids,
                        None,
                    )
                    .await?;

                    let mut live_cache = FolderAncestryCache::default();
                    let seeds: Vec<notarium_core::ids::FolderId> = heads
                        .values()
                        .filter(|head| head.lifecycle != Lifecycle::Purged)
                        .map(|head| head.parent_folder_id.clone())
                        .collect();
                    live_cache
                        .preload_batch_tx(tx, &scope.space_id, &seeds)
                        .await?;
                    let mut historical_cache = super::common::HistoricalFolderCache::default();
                    let mut hist_parents = Vec::new();
                    let mut max_hist_seq = SpaceSeq::ZERO;
                    for rev in revs.values() {
                        if let Ok(Some(snap)) = rev.snapshot() {
                            hist_parents.push(snap.parent_folder_id.clone());
                            if let Ok(seq) = crate::codec::i64_to_space_seq(rev.visibility_seq) {
                                max_hist_seq = max_hist_seq.max(seq);
                            }
                        }
                    }
                    if !hist_parents.is_empty() {
                        historical_cache
                            .preload_missing_tx(
                                tx,
                                &scope.space_id,
                                &live_cache,
                                &hist_parents,
                                max_hist_seq,
                            )
                            .await?;
                    }
                    let mut out = Vec::with_capacity(requests.len());
                    for req in requests {
                        if fenced.contains(&req.note) {
                            out.push(None);
                            continue;
                        }
                        let Some(live_head) = heads.get(&req.note) else {
                            out.push(None);
                            continue;
                        };
                        if live_head.lifecycle == Lifecycle::Purged {
                            out.push(None);
                            continue;
                        }
                        let (live_facts, live_ancestry) = match live_cache
                            .build_resource_facts_tx(
                                tx,
                                &space_rec.space,
                                &live_head.parent_folder_id,
                                live_head.doc_class,
                                live_head.memory_slot.as_ref(),
                                Some(live_head.note_id.clone()),
                                false,
                            )
                            .await
                        {
                            Ok(found) => found,
                            Err(PortError::Domain(
                                DomainError::ResourceNotFound | DomainError::AccessDenied,
                            )) => {
                                out.push(None);
                                continue;
                            }
                            Err(err) => return Err(err),
                        };
                        let live_effective_lc = super::common::combine_lifecycle(
                            live_head.lifecycle,
                            live_ancestry.folder_lifecycle,
                        );
                        if live_effective_lc == Lifecycle::Purged {
                            out.push(None);
                            continue;
                        }
                        if auth.can_view_resource(&live_facts).is_err() {
                            out.push(None);
                            continue;
                        }
                        let target_rev_id = req
                            .revision
                            .unwrap_or_else(|| live_head.head_rev_id.clone());
                        let historical = target_rev_id != live_head.head_rev_id;
                        let Some(rev_row) = revs.get(&target_rev_id) else {
                            out.push(None);
                            continue;
                        };
                        if rev_row.entity_key != req.note.as_str() {
                            out.push(None);
                            continue;
                        }
                        let Some(nm) = rev_row.snapshot()? else {
                            return Err(internal_not_committed(
                                "corrupt_note_rev_payload",
                                "expected Note metadata payload",
                            ));
                        };
                        if nm.lifecycle == Lifecycle::Purged {
                            out.push(None);
                            continue;
                        }
                        let digest = nm.content_digest.ok_or_else(|| {
                            internal_not_committed(
                                "note_rev_missing_digest",
                                "note revision lacks digest",
                            )
                        })?;
                        let (recorded_facts, effective_lc, live_if_historical) = if historical {
                            let cutoff = crate::codec::i64_to_space_seq(rev_row.visibility_seq)?;
                            let (facts, ancestry) = match historical_cache
                                .build_resource_facts_at_cut_tx(
                                    tx,
                                    &scope,
                                    &space_rec.space,
                                    cutoff,
                                    &live_cache,
                                    &nm.parent_folder_id,
                                    nm.doc_class,
                                    nm.memory_slot.as_ref(),
                                    Some(req.note.clone()),
                                    false,
                                )
                                .await
                            {
                                Ok(found) => found,
                                Err(PortError::Domain(
                                    DomainError::ResourceNotFound | DomainError::AccessDenied,
                                )) => {
                                    out.push(None);
                                    continue;
                                }
                                Err(PortError::Domain(DomainError::ValidationFailed {
                                    ref diagnostic,
                                })) if diagnostic.reason == ValidationReason::CursorStale => {
                                    out.push(None);
                                    continue;
                                }
                                Err(err) => return Err(err),
                            };
                            let lc = super::common::combine_lifecycle(
                                nm.lifecycle,
                                ancestry.folder_lifecycle,
                            );
                            if lc == Lifecycle::Purged {
                                out.push(None);
                                continue;
                            }
                            (facts, lc, Some((live_facts, live_effective_lc)))
                        } else {
                            (live_facts, live_effective_lc, None)
                        };
                        let Ok(mut item_taint) = auth.check_read(&recorded_facts) else {
                            out.push(None);
                            continue;
                        };
                        if let Some((current, _)) = &live_if_historical {
                            let Ok(current_taint) = auth.check_read(current) else {
                                item_taint.discard();
                                out.push(None);
                                continue;
                            };
                            item_taint.merge(current_taint);
                        }
                        out.push(Some((
                            req.note,
                            target_rev_id,
                            recorded_facts,
                            effective_lc,
                            live_if_historical,
                            digest,
                            item_taint,
                        )));
                    }
                    Ok(out)
                }
                .await;

                Ok((inner, boundary))
            })
        })
        .await?;

    let planned = match tx_result {
        Ok(found) => found,
        Err(err) => {
            if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
                boundary.discard();
                return Err(deadline_err);
            }
            return boundary.finish_boundary(ctx.auth(), Err(err));
        }
    };

    let mut pending_taint = boundary;
    let mut snapshots = Vec::with_capacity(planned.len());
    for entry in planned {
        let Some((
            note_id,
            rev_id,
            recorded_facts,
            recorded_lifecycle,
            live_if_historical,
            digest,
            item_taint,
        )) = entry
        else {
            snapshots.push(None);
            continue;
        };
        let mut metadata = ClassifiedMetadata::from_canonical(
            NoteRef {
                space_id: ctx.scope().space_id.clone(),
                note_id,
            },
            rev_id,
            recorded_facts,
            recorded_lifecycle,
            digest,
        )?;
        if let Some((current, lifecycle)) = live_if_historical {
            metadata.bind_current(current, lifecycle)?;
        }
        pending_taint.merge(item_taint);
        snapshots.push(Some(metadata));
    }
    deadline.remaining(&ctx.budget)?;
    Ok((snapshots, pending_taint))
}

/// Authorize the current owner and location after immutable CAS bytes have arrived.
pub(crate) async fn recheck_note_read(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    note: &NoteId,
    expected_head: Option<&RevisionId>,
) -> Result<
    (
        super::common::LiveNoteFacts,
        Option<(ResourceFacts, Lifecycle)>,
        PendingTaint,
    ),
    PortError,
> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let note = note.clone();
    let expected_head = expected_head.cloned();
    store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space = load_space_record(tx, &scope.space_id).await?;
                space.scope.check(&scope)?;
                if space.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let live = FolderAncestryCache::default()
                    .live_note_facts(tx, &space.space, &note, false)
                    .await?
                    .ok_or(DomainError::ResourceNotFound)?;
                let mut taint = auth.check_read(&live.facts)?;
                // A concurrent edit can turn the selected head into a historical
                // revision while the CAS read runs outside the transaction.
                let original =
                    if let Some(revision) = expected_head.filter(|id| id != &live.revision) {
                        let request = GetNote {
                            note,
                            revision: Some(revision),
                            causal: CausalBasis::Await(Default::default()),
                        };
                        let read =
                            authorized_revision_tx(tx, &space, &auth, &request, &mut taint).await?;
                        Some((read.recorded, read.lifecycle))
                    } else {
                        None
                    };
                Ok((live, original, taint))
            })
        })
        .await
}

pub(super) async fn note_claims_authored_link_tx(
    tx: &mut BackendConn<'_>,
    space_id: &SpaceId,
    note_id: &NoteId,
    slug_fold: &str,
    title_fold: &str,
    raw_fields: Option<&BTreeMap<String, YamlValue>>,
    norm: &str,
) -> Result<bool, PortError> {
    if slug_fold == norm || title_fold == norm {
        return Ok(true);
    }
    if let Some(fields) = raw_fields {
        let (fm_slug, fm_aliases) =
            notarium_syntax::extract::authored_frontmatter_link_keys(fields);
        if fm_slug.as_deref() == Some(norm) || fm_aliases.iter().any(|alias| alias == norm) {
            return Ok(true);
        }
    }
    let aliased: Option<i64> = match tx {
        BackendConn::Sqlite(conn) => sqlx::query_scalar(
            "SELECT 1 FROM note_aliases
             WHERE space_id = ? AND target_note_id = ?
               AND (old_slug_fold = ? OR old_title_norm = ?)
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(note_id.as_str())
        .bind(norm)
        .bind(norm)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| internal_not_committed("sqlite_note_claims_alias", err.to_string()))?,
        BackendConn::Postgres(conn) => sqlx::query_scalar(
            "SELECT 1::BIGINT FROM note_aliases
             WHERE space_id = $1 AND target_note_id = $2
               AND (old_slug_fold = $3 OR old_title_norm = $4)
             LIMIT 1",
        )
        .bind(space_id.as_str())
        .bind(note_id.as_str())
        .bind(norm)
        .bind(norm)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|err| crate::runtime::pg_read_error("pg_note_claims_alias", err))?,
    };
    Ok(aliased.is_some())
}

pub(super) async fn note_claims_authored_link_impl(
    store: &CanonicalStore,
    ctx: SpaceContext,
    note: NoteId,
    revision: Option<RevisionId>,
    authored_name: String,
) -> Result<bool, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let (inner_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope.space_id).await?;
                space_rec.scope.check(&scope)?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let mut boundary = auth.check_space_boundary(&space_rec.space)?;

                let inner = async {
                    let request = GetNote {
                        note,
                        revision,
                        causal: CausalBasis::Exact(Default::default()),
                    };
                    let read =
                        authorized_revision_tx(tx, &space_rec, &auth, &request, &mut boundary)
                            .await?;
                    let Some(norm) =
                        notarium_syntax::extract::normalize_wikilink_leaf(&authored_name)
                    else {
                        return Ok(false);
                    };
                    note_claims_authored_link_tx(
                        tx,
                        &scope.space_id,
                        &request.note,
                        &read.slug_fold,
                        &normalize_title_key(&read.provenance.title),
                        read.raw_fields.as_ref(),
                        &norm,
                    )
                    .await
                }
                .await;

                Ok((inner, boundary))
            })
        })
        .await?;
    boundary.finish_boundary(ctx.auth(), inner_result)
}

pub(crate) async fn is_live_visible_impl(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    note: &NoteId,
) -> Result<bool, PortError> {
    let scope = ctx.scope().clone();
    let auth = ctx.auth().clone();
    let note_cl = note.clone();

    let (visible, taint) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope.space_id).await?;
                space_rec.scope.check(&scope)?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Ok((false, notarium_core::auth::PendingTaint::CLEAN));
                }
                let Ok(mut boundary) = auth.check_space_boundary(&space_rec.space) else {
                    return Ok((false, notarium_core::auth::PendingTaint::CLEAN));
                };
                if let Some(read_taint) = crate::domain::folders::is_note_live_readable_tx(
                    tx,
                    &space_rec.space,
                    &auth,
                    &note_cl,
                )
                .await?
                {
                    boundary.merge(read_taint);
                    Ok((true, boundary))
                } else {
                    Ok((false, boundary))
                }
            })
        })
        .await?;
    taint.commit(ctx.auth());
    Ok(visible)
}

pub(crate) async fn hydrate_cards_impl(
    store: &CanonicalStore,
    mut ctx: SpaceContext,
    cut: SnapshotCut,
    notes: Vec<NoteId>,
    deadline: &super::common::CommandDeadline,
    preload_bytes: usize,
    result_bytes: usize,
) -> Result<(Vec<Option<NoteCard>>, notarium_core::auth::PendingTaint), PortError> {
    ctx.scope().check(&cut.scope)?;
    ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
    if notes.is_empty() {
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let cut_seq = cut.canonical_seq;
        let (inner_res, boundary) = store
            .with_read_tx_budget(Some(&ctx.budget), |tx| {
                Box::pin(async move {
                    let space_rec = load_space_record(tx, &scope.space_id).await?;
                    space_rec.scope.check(&scope)?;
                    if space_rec.space.lifecycle != SpaceLifecycle::Active {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let boundary = auth.check_space_boundary(&space_rec.space)?;
                    let inner = validate_snapshot_cutoff_tx(tx, &scope, Some(cut_seq))
                        .await
                        .map(|_| ());
                    Ok((inner, boundary))
                })
            })
            .await?;
        if let Err(err) = inner_res {
            if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
                boundary.discard();
                return Err(deadline_err);
            }
            return boundary.finish_boundary(ctx.auth(), Err(err));
        }
        return Ok((Vec::new(), boundary));
    }

    let (tx_result, boundary) = store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            let scope = ctx.scope().clone();
            let auth = ctx.auth().clone();
            let cut_seq = cut.canonical_seq;
            let notes_in = notes.clone();
            Box::pin(async move {
                let space_rec = load_space_record(tx, &scope.space_id).await?;
                space_rec.scope.check(&scope)?;
                if space_rec.space.lifecycle != SpaceLifecycle::Active {
                    return Err(DomainError::ResourceNotFound.into());
                }
                let boundary = auth.check_space_boundary(&space_rec.space)?;
                let inner: Result<_, PortError> = async {
                    let valid_cut = validate_snapshot_cutoff_tx(tx, &scope, Some(cut_seq)).await?;
                    let mut folder_cache = FolderAncestryCache::default();
                    let mut origins = super::common::HistoricalFolderCache::default();
                    let fenced = super::common::load_purge_fenced_notes_batch_tx(
                        tx,
                        &scope.space_id,
                        &notes_in,
                    )
                    .await?;
                    let mut unfenced: Vec<NoteId> = notes_in
                        .iter()
                        .filter(|nid| !fenced.contains(*nid))
                        .cloned()
                        .collect();
                    unfenced.sort();
                    unfenced.dedup();
                    let live_heads =
                        super::common::load_note_heads_batch_tx(tx, &scope.space_id, &unfenced)
                            .await?;
                    // Keep the historical placement and card fields only. Schema
                    // observations and raw fields can dwarf the card itself.
                    let mut input_remaining = preload_bytes;
                    let mut historical_notes = crate::projection_read::map_notes_at_batch(
                        tx,
                        &scope,
                        valid_cut,
                        &unfenced,
                        |revision| {
                            let meta = revision.metadata;
                            // A speculative read cannot reject a page for a hidden title.
                            let title_len = meta.title.len();
                            let title = charge_metadata(&mut input_remaining, title_len)
                                .is_ok()
                                .then(|| Arc::new(meta.title));
                            CardRevision {
                                recorded_at: revision.visibility_seq,
                                revision_id: revision.revision_id,
                                parent_folder_id: meta.parent_folder_id,
                                lifecycle: meta.lifecycle,
                                doc_class: meta.doc_class,
                                memory_slot: meta.memory_slot,
                                content_digest: meta.content_digest,
                                byte_size: meta.byte_size,
                                title_len,
                                title,
                                slug: meta.slug,
                            }
                        },
                    )
                    .await?;

                    let live_parents: Vec<notarium_core::ids::FolderId> = live_heads
                        .values()
                        .filter(|head| {
                            head.lifecycle == Lifecycle::Active
                                && head.doc_class != DocClass::EncryptedNote
                        })
                        .map(|head| head.parent_folder_id.clone())
                        .collect();
                    folder_cache
                        .preload_batch_tx(tx, &scope.space_id, &live_parents)
                        .await?;
                    let hist_parents: Vec<notarium_core::ids::FolderId> = historical_notes
                        .iter()
                        .filter(|(nid, nm)| {
                            nm.lifecycle == Lifecycle::Active
                                && nm.doc_class != DocClass::EncryptedNote
                                && nm.content_digest.is_some()
                                && live_heads.get(*nid).is_some_and(|head| {
                                    head.lifecycle == Lifecycle::Active
                                        && head.doc_class != DocClass::EncryptedNote
                                })
                        })
                        .map(|(_, nm)| nm.parent_folder_id.clone())
                        .collect();
                    origins
                        .preload_missing_tx(
                            tx,
                            &scope.space_id,
                            &folder_cache,
                            &hist_parents,
                            valid_cut,
                        )
                        .await?;

                    let mut output_remaining = result_bytes;
                    let mut out = Vec::with_capacity(notes_in.len());
                    for nid in notes_in {
                        if fenced.contains(&nid) {
                            out.push(None);
                            continue;
                        }
                        let Some(live_head) = live_heads.get(&nid) else {
                            out.push(None);
                            continue;
                        };
                        if live_head.lifecycle != Lifecycle::Active
                            || live_head.doc_class == DocClass::EncryptedNote
                        {
                            out.push(None);
                            continue;
                        }
                        let (live_facts, _) = match folder_cache
                            .build_resource_facts_tx(
                                tx,
                                &space_rec.space,
                                &live_head.parent_folder_id,
                                live_head.doc_class,
                                live_head.memory_slot.as_ref(),
                                Some(live_head.note_id.clone()),
                                true,
                            )
                            .await
                        {
                            Ok(found) => found,
                            Err(PortError::Domain(
                                DomainError::ResourceNotFound | DomainError::AccessDenied,
                            )) => {
                                out.push(None);
                                continue;
                            }
                            Err(err) => return Err(err),
                        };

                        let Some(nm) = historical_notes.get_mut(&nid) else {
                            out.push(None);
                            continue;
                        };
                        if nm.lifecycle != Lifecycle::Active
                            || nm.doc_class == DocClass::EncryptedNote
                        {
                            out.push(None);
                            continue;
                        }
                        let Some(digest) = nm.content_digest else {
                            out.push(None);
                            continue;
                        };

                        if auth.can_view_resource(&live_facts).is_err() {
                            out.push(None);
                            continue;
                        }
                        let (snap_facts, ancestors) = match origins
                            .build_resource_facts_at_cut_tx(
                                tx,
                                &scope,
                                &space_rec.space,
                                valid_cut,
                                &folder_cache,
                                &nm.parent_folder_id,
                                nm.doc_class,
                                nm.memory_slot.as_ref(),
                                Some(nid.clone()),
                                true,
                            )
                            .await
                        {
                            Ok(found) => found,
                            Err(PortError::Domain(
                                DomainError::ResourceNotFound | DomainError::AccessDenied,
                            )) => {
                                out.push(None);
                                continue;
                            }
                            Err(err) => return Err(err),
                        };
                        if auth.can_view_resource(&snap_facts).is_err() {
                            out.push(None);
                            continue;
                        }
                        let path = if ancestors.folder_path.is_empty() {
                            format!("{}.md", nm.slug)
                        } else {
                            format!("{}/{}.md", ancestors.folder_path, nm.slug)
                        };
                        let path = if auth.can_access_space_wide(&scope.space_id) {
                            path
                        } else {
                            auth.visible_note_path(&snap_facts, &path)?
                        };
                        let access = origins
                            .revision_access_tx(
                                tx,
                                &space_rec,
                                &folder_cache,
                                valid_cut,
                                nm.recorded_at,
                                nm.revision_id == live_head.head_rev_id,
                                &snap_facts,
                                nm.memory_slot.as_ref(),
                                nm.lifecycle,
                            )
                            .await?;
                        if !access.visible_to(&auth) {
                            out.push(None);
                            continue;
                        }
                        let Ok(mut cmeta) = ClassifiedMetadata::from_canonical(
                            NoteRef {
                                space_id: scope.space_id.clone(),
                                note_id: nid.clone(),
                            },
                            nm.revision_id.clone(),
                            snap_facts,
                            Lifecycle::Active,
                            digest,
                        ) else {
                            out.push(None);
                            continue;
                        };
                        let deferred = access.defer(&nm.parent_folder_id, nm.memory_slot.as_ref());
                        if let Some(original) = access.original {
                            let (facts, lifecycle) = *original;
                            cmeta.bind_original(facts, lifecycle)?;
                        }
                        // Count each visible slot, even when titles are shared until delivery.
                        charge_metadata(&mut output_remaining, nm.title_len + path.len())?;
                        // Re-read an uncached title once, after admission, at the same
                        // snapshot. Repeated positions share it until delivery.
                        let title = match &nm.title {
                            Some(title) => Arc::clone(title),
                            None => {
                                let row =
                                    crate::projection_read::note_at(tx, &scope, valid_cut, &nid)
                                        .await?
                                        .ok_or_else(|| {
                                            DomainError::validation(ValidationReason::CursorStale)
                                        })?;
                                Arc::clone(nm.title.insert(Arc::new(row.metadata.title)))
                            }
                        };
                        out.push(Some((
                            nid,
                            SearchMetadataPlan {
                                deferred,
                                metadata: cmeta,
                                title,
                                path,
                                digest,
                                byte_size: nm.byte_size,
                            },
                        )));
                    }
                    Ok((out, output_remaining))
                }
                .await;
                Ok((inner, boundary))
            })
        })
        .await?;

    let (planned_slots, mut output_remaining) = match tx_result {
        Ok(found) => found,
        Err(err) => {
            if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
                boundary.discard();
                return Err(deadline_err);
            }
            return boundary.finish_boundary(ctx.auth(), Err(err));
        }
    };

    let mut pending_taint = boundary;
    let post_res: Result<(Vec<Option<NoteCard>>, notarium_core::auth::PendingTaint), PortError> =
        async {
            use futures_util::stream::{self, StreamExt};
            const HYDRATE_CARD_BLOB_CONCURRENCY: usize = 8;
            const HYDRATE_CARD_MAX_INFLIGHT_KIB: u32 = 32 * 1024;
            const PREVIEW_ASYNC_THRESHOLD_BYTES: usize = 64 * 1024;
            let byte_limiter = Arc::new(tokio::sync::Semaphore::new(
                HYDRATE_CARD_MAX_INFLIGHT_KIB as usize,
            ));
            ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
            let scope_for_blobs = ctx.scope().clone();
            let base_budget = ctx.budget.clone();

            // Deduplicate CAS reads and preview extraction by `(digest, byte_size)`
            // while preserving duplicate slot order and per-slot output byte charging.
            let mut unique_blobs: Vec<(ContentDigest, u64)> = Vec::new();
            let mut seen_blobs = HashSet::new();
            for slot in &planned_slots {
                if let Some((_, plan)) = slot
                    && seen_blobs.insert((plan.digest, plan.byte_size))
                {
                    unique_blobs.push((plan.digest, plan.byte_size));
                }
            }

            let mut fetched = stream::iter(unique_blobs.into_iter().map(|(digest, byte_size)| {
                let scope_cl = scope_for_blobs.clone();
                let base_budget_cl = base_budget.clone();
                let limiter_cl = Arc::clone(&byte_limiter);
                async move {
                    let mut budget_cl = base_budget_cl.clone();
                    budget_cl.remaining = deadline.remaining(&base_budget_cl)?;
                    let permits =
                        (byte_size.div_ceil(1024) as u32).clamp(1, HYDRATE_CARD_MAX_INFLIGHT_KIB);
                    let byte_permit = deadline
                        .wait(&budget_cl, || limiter_cl.acquire_many_owned(permits))
                        .await?
                        .map_err(|err| {
                            internal_not_committed("hydrate_card_byte_sem", err.to_string())
                        })?;
                    budget_cl.remaining = deadline.remaining(&base_budget_cl)?;
                    let raw_bytes = match store
                        .read_verified_blob_bounded(&scope_cl, digest, Some(&budget_cl), byte_size)
                        .await
                    {
                        Ok(bytes) => bytes,
                        Err(PortError::Domain(DomainError::ResourceNotFound)) => {
                            return Ok::<_, PortError>(((digest, byte_size), None));
                        }
                        Err(err) => return Err(err),
                    };
                    let Ok(carrier) = String::from_utf8(raw_bytes) else {
                        return Ok(((digest, byte_size), None));
                    };
                    let preview = if carrier.len() > PREVIEW_ASYNC_THRESHOLD_BYTES {
                        tokio::task::spawn_blocking(move || {
                            let _permit = byte_permit;
                            card_preview(&carrier)
                        })
                        .await
                        .map_err(|err| {
                            internal_not_committed("hydrate_card_preview_join", err.to_string())
                        })?
                    } else {
                        let res = card_preview(&carrier);
                        drop(byte_permit);
                        res
                    }?;
                    Ok(((digest, byte_size), Some(preview)))
                }
            }))
            .buffered(HYDRATE_CARD_BLOB_CONCURRENCY);

            let mut previews: HashMap<(ContentDigest, u64), Option<String>> =
                HashMap::with_capacity(seen_blobs.len());
            while let Some(item) = fetched.next().await {
                let (key, preview) = item?;
                previews.insert(key, preview);
            }

            let mut loaded_slots: Vec<Option<(NoteId, SearchMetadataPlan, String)>> =
                Vec::with_capacity(planned_slots.len());
            for slot in planned_slots {
                let Some((nid, plan)) = slot else {
                    loaded_slots.push(None);
                    continue;
                };
                let Some(preview) = previews
                    .get(&(plan.digest, plan.byte_size))
                    .and_then(|p| p.as_ref())
                    .cloned()
                else {
                    loaded_slots.push(None);
                    continue;
                };
                // The SQL read already reserved the title and path for this slot.
                charge_metadata(&mut output_remaining, preview.len())?;
                loaded_slots.push(Some((nid, plan, preview)));
            }

            // Batch post-blob live authorization recheck in one read transaction.
            let loaded_ids: Vec<NoteId> = loaded_slots
                .iter()
                .filter_map(|slot| slot.as_ref().map(|(nid, _, _)| nid.clone()))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if !loaded_ids.is_empty() {
                ctx.budget.remaining = deadline.remaining(&ctx.budget)?;
                let scope = ctx.scope().clone();
                let auth = ctx.auth().clone();
                loaded_slots = store
                    .with_read_tx_budget(Some(&ctx.budget), |tx| {
                        Box::pin(async move {
                            let space = load_space_record(tx, &scope.space_id).await?;
                            space.scope.check(&scope)?;
                            if space.space.lifecycle != SpaceLifecycle::Active {
                                return Err(DomainError::ResourceNotFound.into());
                            }
                            let mut folders = super::common::FolderAncestryCache::default();
                            let heads = super::common::live_search_batch(
                                tx,
                                &space,
                                &loaded_ids,
                                &mut folders,
                            )
                            .await?;
                            let mut origins = super::common::HistoricalFolderCache::default();
                            for slot in &mut loaded_slots {
                                let Some((id, plan, _)) = slot else { continue };
                                let Some(head) = heads.get(id).filter(|head| {
                                    head.active && auth.can_view_resource(&head.facts).is_ok()
                                }) else {
                                    *slot = None;
                                    continue;
                                };
                                if plan.metadata.revision() != &head.revision
                                    && let Some(origin) = &plan.deferred
                                {
                                    let (facts, lifecycle) = origin
                                        .load(
                                            tx,
                                            &space,
                                            &folders,
                                            &mut origins,
                                            plan.metadata.class(),
                                            id,
                                        )
                                        .await?;
                                    plan.metadata.bind_original(facts, lifecycle)?;
                                }
                                plan.metadata
                                    .bind_current(head.facts.clone(), Lifecycle::Active)?;
                            }
                            Ok(loaded_slots)
                        })
                    })
                    .await?;
            }

            let mut item_taints = notarium_core::auth::PendingTaint::CLEAN;
            let mut hydrated = Vec::with_capacity(loaded_slots.len());
            for slot in loaded_slots {
                let Some((_, plan, preview)) = slot else {
                    hydrated.push(None);
                    continue;
                };
                let Ok((document, item_taint)) =
                    ClassEgressFence::search_metadata_staged(plan.metadata, ctx.auth())
                else {
                    hydrated.push(None);
                    continue;
                };
                item_taints.merge(item_taint);
                hydrated.push(Some(NoteCard {
                    document,
                    title: Arc::unwrap_or_clone(plan.title),
                    path: plan.path,
                    preview,
                }));
            }
            Ok((hydrated, item_taints))
        }
        .await;
    match post_res {
        Ok((hydrated, item_taints)) => {
            pending_taint.merge(item_taints);
            Ok((hydrated, pending_taint))
        }
        Err(err) => {
            if let Err(deadline_err) = deadline.remaining(&ctx.budget) {
                pending_taint.discard();
                return Err(deadline_err);
            }
            pending_taint.finish_boundary(ctx.auth(), Err(err))
        }
    }
}

struct CardRevision {
    recorded_at: SpaceSeq,
    revision_id: RevisionId,
    parent_folder_id: notarium_core::ids::FolderId,
    lifecycle: Lifecycle,
    doc_class: DocClass,
    memory_slot: Option<MemorySlotBinding>,
    content_digest: Option<ContentDigest>,
    byte_size: u64,
    title_len: usize,
    title: Option<Arc<String>>,
    slug: String,
}

struct SearchMetadataPlan {
    deferred: Option<super::common::DeferredOrigin>,
    metadata: ClassifiedMetadata,
    title: Arc<String>,
    path: String,
    digest: ContentDigest,
    byte_size: u64,
}

enum NoteMutationAccess {
    Current,
    Move(Option<notarium_core::ids::FolderId>),
    Link(LinkTarget, bool),
}

async fn authorize_note_source_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    head: &crate::domain::common::NoteHeadRow,
    confirmed: Option<&ConfirmedChatStep>,
    ability_scope: Option<&AbilityScope>,
) -> Result<
    (
        notarium_core::auth::ResourceFacts,
        crate::domain::common::FolderAncestryFacts,
    ),
    PortError,
> {
    let (current, ancestry) = head
        .resource_facts_tx(tx, &space.space, &space.root_folder_id, true)
        .await?;
    auth.authorize_direct_write(&current, &current)?;
    check_confirmed_source(confirmed, head, &current)?;
    check_ability_scope(&current, &ancestry, ability_scope)?;
    Ok((current, ancestry))
}

async fn ensure_fixed_memory_destination_stays_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    head: &crate::domain::common::NoteHeadRow,
    destination: &super::folder_paths::ResolvedNoteDestination,
    has_confirmed_step: bool,
) -> Result<(), PortError> {
    if has_confirmed_step {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let stays = match destination {
        super::folder_paths::ResolvedNoteDestination::Existing(parent) => {
            parent == &head.parent_folder_id
        }
        super::folder_paths::ResolvedNoteDestination::EnsureSuffix { .. } => {
            let mut folders = FolderAncestryCache::default();
            match super::folder_paths::plan_note_destination_tx(
                tx,
                space,
                auth,
                &mut folders,
                destination,
                None,
                None,
                head.doc_class,
                false,
            )
            .await
            {
                Ok(planned) => {
                    planned.missing.is_empty() && planned.nearest_folder == head.parent_folder_id
                }
                Err(PortError::Domain(_)) => false,
                Err(error) => return Err(error),
            }
        }
    };
    if !stays {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

async fn authorize_note_destination_tx(
    tx: &mut BackendConn<'_>,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    head: &crate::domain::common::NoteHeadRow,
    (current, ancestry): (
        &notarium_core::auth::ResourceFacts,
        crate::domain::common::FolderAncestryFacts,
    ),
    (destination, first_missing): (&notarium_core::ids::FolderId, Option<&str>),
    ability_scope: Option<&AbilityScope>,
) -> Result<crate::domain::common::FolderAncestryFacts, PortError> {
    let stays_in_parent = first_missing.is_none() && destination == &head.parent_folder_id;
    if stays_in_parent {
        return Ok(ancestry);
    }
    if head.memory_slot.is_some() {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let (after, after_ancestry) = placement_facts_tx(
        tx,
        space,
        destination,
        first_missing,
        head.doc_class,
        None,
        Some(head.note_id.clone()),
    )
    .await?;
    auth.authorize_direct_write(current, &after)?;
    if first_missing.is_none() {
        check_ability_scope(&after, &after_ancestry, ability_scope)?;
    }
    Ok(after_ancestry)
}

async fn read_active_note_for_mutation_tx(
    tx: &mut BackendConn<'_>,
    srec: crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    nid: &NoteId,
    prec: &Preconditions,
    access: &NoteMutationAccess,
    confirmed: Option<&ConfirmedChatStep>,
) -> Result<(crate::SpaceRecord, crate::domain::common::NoteHeadRow), PortError> {
    auth.authorize_space_write(&srec.space)?;
    if is_note_purge_fenced_tx(tx, &srec.scope.space_id, nid.as_str()).await? {
        return Err(DomainError::ResourceNotFound.into());
    }
    let head = load_note_head_row_tx(tx, &srec.scope.space_id, nid).await?;
    if head.lifecycle != Lifecycle::Active {
        return Err(DomainError::ResourceNotFound.into());
    }
    let (current, source_anc) = authorize_note_source_tx(
        tx,
        &srec,
        auth,
        &head,
        confirmed,
        prec.ability_scope.as_ref(),
    )
    .await?;
    let ancestry = match access {
        NoteMutationAccess::Move(parent) => {
            let dest = parent
                .clone()
                .unwrap_or_else(|| srec.root_folder_id.clone());
            authorize_note_destination_tx(
                tx,
                &srec,
                auth,
                &head,
                (&current, source_anc),
                (&dest, None),
                prec.ability_scope.as_ref(),
            )
            .await?
        }
        _ => source_anc,
    };
    if let NoteMutationAccess::Link(target, has_target_title) = access {
        authorize_link_target_tx(
            tx,
            &srec,
            auth,
            head.doc_class,
            ancestry.project.as_ref(),
            target,
            *has_target_title,
            confirmed,
        )
        .await?;
    }
    if let Some(expected_rev) = &prec.revision
        && *expected_rev != head.head_rev_id
    {
        return Err(DomainError::RevisionConflict {
            current: head.head_rev_id,
            lineage: None,
        }
        .into());
    }
    check_collab_preconditions_tx(tx, &srec.scope.space_id, nid, prec).await?;
    Ok((srec, head))
}

type ActiveNoteMutationPreflight = PreflightOrReplay<
    StoredCommittedNoteRevV1,
    (crate::SpaceRecord, crate::domain::common::NoteHeadRow),
>;

fn read_or_replay_active_note_for_mutation<'a>(
    store: &'a CanonicalStore,
    ctx: &'a SpaceContext,
    idemp: &'a crate::writer::CommandIdentitySpec,
    note_id: &NoteId,
    preconditions: &Preconditions,
    access: NoteMutationAccess,
) -> crate::BoxFuture<'a, Result<ActiveNoteMutationPreflight, PortError>> {
    let ctx_cl = ctx.clone();
    let nid = note_id.clone();
    let prec = preconditions.clone();
    let confirmed = ctx.confirmed_chat_step().cloned();
    preflight_or_replay_tx::<StoredCommittedNoteRevV1, _, _>(store, ctx, idemp, move |tx, srec| {
        Box::pin(async move {
            read_active_note_for_mutation_tx(
                tx,
                srec,
                ctx_cl.auth(),
                &nid,
                &prec,
                &access,
                confirmed.as_deref(),
            )
            .await
        })
    })
}

async fn read_active_note_for_mutation(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    note_id: &NoteId,
    preconditions: &Preconditions,
    access: NoteMutationAccess,
) -> Result<(crate::SpaceRecord, crate::domain::common::NoteHeadRow), PortError> {
    let ctx_cl = ctx.clone();
    let nid = note_id.clone();
    let prec = preconditions.clone();
    let confirmed = ctx.confirmed_chat_step().cloned();

    store
        .with_read_tx_budget(Some(&ctx.budget), |tx| {
            Box::pin(async move {
                let srec = load_space_record(tx, &ctx_cl.scope().space_id).await?;
                srec.scope.check(ctx_cl.scope())?;
                read_active_note_for_mutation_tx(
                    tx,
                    srec,
                    ctx_cl.auth(),
                    &nid,
                    &prec,
                    &access,
                    confirmed.as_deref(),
                )
                .await
            })
        })
        .await
}

pub(crate) fn missing_applied_outcome() -> PortError {
    crate::codec::unknown_commit_outcome(
        "interceptor_receipt_mismatch",
        "the applied receipt lacks a matching retained command outcome",
    )
}

#[allow(clippy::large_enum_variant)]
pub(super) enum PreflightOrReplay<R, P> {
    Replayed(R),
    Proceed(P),
}

/// Atomically check for a completed/reused command receipt and, if none is
/// present, execute the command's read-only preflight in the same snapshot TX.
pub(super) fn preflight_or_replay_tx<'a, R, P, F>(
    store: &'a CanonicalStore,
    ctx: &'a SpaceContext,
    idemp: &'a crate::writer::CommandIdentitySpec,
    preflight: F,
) -> crate::BoxFuture<'a, Result<PreflightOrReplay<R, P>, PortError>>
where
    R: serde::de::DeserializeOwned + Send + 'static,
    P: Send + 'static,
    F: for<'c> FnOnce(
            &'c mut BackendConn<'_>,
            crate::SpaceRecord,
        ) -> crate::BoxFuture<'c, Result<P, PortError>>
        + Send
        + 'static,
{
    Box::pin(async move {
        let scope_cl = ctx.scope().clone();
        let idemp_cl = idemp.clone();
        let inner = std::sync::Arc::clone(&store.inner);
        enum TxOutcome<P> {
            Replayed(Vec<u8>, notarium_core::auth::PendingTaint),
            Proceed(P),
        }
        let outcome = store
            .with_read_tx_budget(Some(&ctx.budget), move |tx| {
                Box::pin(async move {
                    let srec = load_space_record(tx, &scope_cl.space_id).await?;
                    srec.scope.check(&scope_cl)?;
                    inner.check_writer_epoch(&srec.scope.space_id, srec.active_epoch)?;
                    if let Some(existing) =
                        crate::writer::lookup_command_receipt_tx(&inner, tx, &scope_cl, &idemp_cl)
                            .await?
                    {
                        let crate::writer::StoredReceiptRow {
                            status,
                            canonical_seq: _,
                            response_blob,
                            pending_taint,
                        } = existing;
                        if status == "completed" {
                            return Ok(TxOutcome::Replayed(response_blob, pending_taint));
                        }
                        pending_taint.discard();
                    }
                    let prepared = preflight(tx, srec).await?;
                    Ok(TxOutcome::Proceed(prepared))
                })
            })
            .await?;
        match outcome {
            TxOutcome::Replayed(bytes, pending_taint) => {
                match crate::codec::decode_msgpack_bounded::<R>(
                    &bytes,
                    crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
                ) {
                    Ok(decoded) => {
                        if let Some(auth) = idemp.authority_auth() {
                            pending_taint.commit(auth);
                        } else {
                            pending_taint.discard();
                        }
                        Ok(PreflightOrReplay::Replayed(decoded))
                    }
                    Err(err) => {
                        pending_taint.discard();
                        Err(internal_not_committed(
                            "decode_replayed_receipt",
                            err.to_string(),
                        ))
                    }
                }
            }
            TxOutcome::Proceed(prepared) => Ok(PreflightOrReplay::Proceed(prepared)),
        }
    })
}

pub(crate) async fn try_replay_completed_receipt_staged<R: serde::de::DeserializeOwned>(
    store: &CanonicalStore,
    scope: &notarium_core::model::HistoryScope,
    idemp: &crate::writer::CommandIdentitySpec,
    budget: Option<&notarium_core::ports::CallBudget>,
) -> Result<Option<(R, notarium_core::auth::PendingTaint)>, PortError> {
    read_space_and_receipt_staged(store, scope, idemp, budget)
        .await
        .map(|(_, receipt)| receipt)
}

pub(crate) async fn try_replay_completed_receipt<R: serde::de::DeserializeOwned>(
    store: &CanonicalStore,
    scope: &notarium_core::model::HistoryScope,
    idemp: &crate::writer::CommandIdentitySpec,
    budget: Option<&notarium_core::ports::CallBudget>,
) -> Result<Option<R>, PortError> {
    read_space_and_receipt(store, scope, idemp, budget)
        .await
        .map(|(_, receipt)| receipt)
}

pub(super) async fn replay_command<R: serde::de::DeserializeOwned>(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    deadline: CommandDeadline,
    idemp: &crate::writer::CommandIdentitySpec,
) -> Result<Option<R>, PortError> {
    let mut budget = ctx.budget.clone();
    budget.remaining = deadline.remaining(&budget)?;
    let replayed = deadline
        .prepare(&budget, || {
            try_replay_completed_receipt_staged(store, ctx.scope(), idemp, Some(&budget))
        })
        .await?;
    Ok(replayed.map(|(decoded, pending_taint)| {
        if let Some(auth) = idemp.authority_auth() {
            pending_taint.commit(auth);
        } else {
            pending_taint.discard();
        }
        decoded
    }))
}

pub(crate) async fn read_space_and_receipt_staged<R: serde::de::DeserializeOwned>(
    store: &CanonicalStore,
    scope: &notarium_core::model::HistoryScope,
    idemp: &crate::writer::CommandIdentitySpec,
    budget: Option<&notarium_core::ports::CallBudget>,
) -> Result<
    (
        crate::SpaceRecord,
        Option<(R, notarium_core::auth::PendingTaint)>,
    ),
    PortError,
> {
    let scope_cl = scope.clone();
    let idemp_cl = idemp.clone();
    let inner = std::sync::Arc::clone(&store.inner);
    let (space, blob_opt) = store
        .with_read_tx_budget(budget, |tx| {
            Box::pin(async move {
                let srec = load_space_record(tx, &scope_cl.space_id).await?;
                srec.scope.check(&scope_cl)?;
                inner.check_writer_epoch(&srec.scope.space_id, srec.active_epoch)?;
                let Some(existing) =
                    crate::writer::lookup_command_receipt_tx(&inner, tx, &scope_cl, &idemp_cl)
                        .await?
                else {
                    return Ok((srec, None));
                };
                let crate::writer::StoredReceiptRow {
                    status,
                    canonical_seq: _,
                    response_blob,
                    pending_taint,
                } = existing;
                if status == "completed" {
                    Ok((srec, Some((response_blob, pending_taint))))
                } else {
                    pending_taint.discard();
                    Ok((srec, None))
                }
            })
        })
        .await?;

    match blob_opt {
        Some((bytes, pending_taint)) => {
            match crate::codec::decode_msgpack_bounded::<R>(
                &bytes,
                crate::codec::MAX_COMMAND_OUTCOME_DECODE_BYTES,
            ) {
                Ok(decoded) => Ok((space, Some((decoded, pending_taint)))),
                Err(err) => {
                    pending_taint.discard();
                    Err(internal_not_committed(
                        "decode_replayed_receipt",
                        err.to_string(),
                    ))
                }
            }
        }
        None => Ok((space, None)),
    }
}

pub(crate) async fn read_space_and_receipt<R: serde::de::DeserializeOwned>(
    store: &CanonicalStore,
    scope: &notarium_core::model::HistoryScope,
    idemp: &crate::writer::CommandIdentitySpec,
    budget: Option<&notarium_core::ports::CallBudget>,
) -> Result<(crate::SpaceRecord, Option<R>), PortError> {
    let (space, receipt) = read_space_and_receipt_staged(store, scope, idemp, budget).await?;
    match receipt {
        Some((decoded, pending_taint)) => {
            if let Some(auth) = idemp.authority_auth() {
                pending_taint.commit(auth);
            } else {
                pending_taint.discard();
            }
            Ok((space, Some(decoded)))
        }
        None => Ok((space, None)),
    }
}

type PreparsedHeaderTuple = (
    Option<BTreeMap<String, YamlValue>>,
    Option<notarium_core::error::ValidationReason>,
    usize,
);

pub(crate) fn enforce_protected_frontmatter_unchanged_with_header(
    before: &str,
    after: &str,
    class: DocClass,
) -> Result<Option<PreparsedHeaderTuple>, PortError> {
    enforce_unchanged_protected_frontmatter(before, after, class, false)
}

pub(crate) fn enforce_room_frontmatter_unchanged_with_header(
    before: &str,
    after: &str,
    class: DocClass,
) -> Result<Option<PreparsedHeaderTuple>, PortError> {
    enforce_unchanged_protected_frontmatter(before, after, class, true)
}

fn enforce_unchanged_protected_frontmatter(
    before: &str,
    after: &str,
    class: DocClass,
    allow_room_separator: bool,
) -> Result<Option<PreparsedHeaderTuple>, PortError> {
    let header =
        notarium_syntax::frontmatter::analyze_edit(before, after, class, allow_room_separator)?;
    Ok(Some((
        header.fields,
        header.diagnostic,
        header.carrier.body.start(),
    )))
}

#[cfg(test)]
mod protected_frontmatter_tests {
    use super::*;

    #[test]
    fn observed_body_plan_counts_only_the_final_header_at_the_blob_limit() {
        use notarium_core::document::MAX_BLOB_BYTES;

        let before = "---\nstatus: todo\n---\n🚀";
        let header = "---\n---\n";
        let mut after = "x".repeat(MAX_BLOB_BYTES + 1);
        after.replace_range(..header.len(), header);
        let identity = BodyIdentity::from_bytes([7; 16]);
        let exact = &after[..MAX_BLOB_BYTES];
        let plan = observed_body_plan(before, exact, identity.clone()).unwrap();
        assert_eq!(plan.body_identity, identity);
        assert_eq!(plan.base_body_hash, notarium_syntax::content_digest("🚀"));
        assert_eq!(plan.edits.len(), 1);
        let edit = &plan.edits[0];
        assert_eq!(edit.bytes.0, ByteSpan::new(0, "🚀".len()).unwrap());
        assert_eq!(edit.utf16.0.start(), 0);
        assert_eq!(edit.utf16.0.end(), 2);
        assert!(edit.replacement == exact[header.len()..]);

        // The body alone still fits, but the complete observation is one byte over.
        assert_eq!(
            observed_body_plan(before, &after, identity).unwrap_err(),
            PortError::Domain(DomainError::validation(ValidationReason::InvalidRange))
        );
    }

    #[test]
    fn header_analysis_always_describes_the_after_carrier() {
        for (before, after) in [
            ("\u{feff}draft", "\u{feff}---\nstatus: done\n---\ndraft"),
            ("---\n---\ndraft", "---\nstatus: done\n---\ndraft"),
            (
                "---\nstatus: todo\n---\ndraft",
                "---\nstatus: done\n---\ndraft",
            ),
            ("\u{feff}draft", "\u{feff}new draft"),
            ("draft", "---\n---\n\u{feff}draft"),
            (
                "---\nstatus: todo\nstatus: done\n---",
                "---\nstatus: todo\nstatus: done\n---\nbody",
            ),
            (
                "---\r\nstatus: todo\r\nstatus: done\r\n... \r",
                "---\r\nstatus: todo\r\nstatus: done\r\n... \r\n\nbody",
            ),
        ] {
            let got =
                enforce_room_frontmatter_unchanged_with_header(before, after, DocClass::UserDoc)
                    .unwrap()
                    .unwrap();
            let parsed = notarium_syntax::frontmatter::analyze(after, DocClass::UserDoc).unwrap();
            assert_eq!(
                got,
                (
                    parsed.fields,
                    parsed.diagnostic,
                    parsed.carrier.body.start()
                )
            );
        }
    }

    #[test]
    fn opaque_yaml_allows_only_room_generated_separators() {
        let before = "---\nstatus: todo\nstatus: done\n---";
        let after = "---\nstatus: todo\nstatus: done\n---\nbody";
        let changed_yaml = "---\nstatus: active\nstatus: done\n---\nbody";
        let changed_fence = "---\nstatus: todo\nstatus: done\n...\nbody";
        let isolated_separator = "---\nstatus: todo\nstatus: done\n---\n";
        for result in [
            enforce_protected_frontmatter_unchanged_with_header(before, after, DocClass::UserDoc),
            enforce_room_frontmatter_unchanged_with_header(before, changed_yaml, DocClass::UserDoc),
            enforce_room_frontmatter_unchanged_with_header(
                before,
                changed_fence,
                DocClass::UserDoc,
            ),
            enforce_room_frontmatter_unchanged_with_header(
                before,
                isolated_separator,
                DocClass::UserDoc,
            ),
        ] {
            assert!(matches!(
                result,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::FmNotWritable
            ));
        }
    }

    #[test]
    fn matching_prefix_cannot_hide_new_invalid_content() {
        let before = "\u{feff}draft";
        for (after, reason) in [
            (
                "\u{feff}---\nclass: skill\n---\ndraft",
                ValidationReason::ClassMismatch,
            ),
            (
                "\u{feff}---\nstatus: done\ndraft",
                ValidationReason::UnterminatedFrontmatter,
            ),
            ("\u{feff}draft\0", ValidationReason::DisallowedCodePoint),
        ] {
            assert!(matches!(
                enforce_protected_frontmatter_unchanged_with_header(before, after, DocClass::UserDoc),
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == reason
            ));
        }
    }
}
