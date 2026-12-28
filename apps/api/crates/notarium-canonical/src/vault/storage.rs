use std::sync::Arc;

use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, SpaceKind},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, HistoryIncarnation, NoteId, RevisionId, SpaceSeq},
    model::{HistoryScope, PathTarget},
    ports::{NoteRevision, SpaceContext},
};
use notarium_syntax::unicode::{PortableFilename, lookup_key};

use super::{VaultBinding, VaultFileStamp, VaultHandoff, VaultObservation, VaultPath};
use crate::{
    BoxFuture, CanonicalStore, SpaceRecord,
    blobs::lock_and_check_space_tx,
    codec::{i64_to_space_seq, internal_not_committed},
    domain::common::{CommandDeadline, NoteRoomDirectWriteState, durable_note_room_state_tx},
    runtime::{load_space_record, lock_and_load_space_outer_tx, require_command_end_tx},
    sql_exec::BackendConn,
    writer::StandaloneCommitCheck,
};

pub(super) const MAX_PAGE: u16 = 256;
pub const MAX_RELATIVE_PATH_BYTES: usize = 32760;

macro_rules! observation_fields {
    () => {
        "note_id, rel_path, path_key, disk_identity, byte_size, mtime_seconds,
         mtime_nanos, disk_digest, observed_revision, carrier_digest, ancestors_json"
    };
}

type BindingRow = (Vec<u8>, Vec<u8>, Vec<u8>, String, i64);

#[derive(sqlx::FromRow)]
struct ObservationRow {
    note_id: String,
    rel_path: String,
    path_key: String,
    disk_identity: Vec<u8>,
    byte_size: i64,
    mtime_seconds: i64,
    mtime_nanos: i32,
    disk_digest: Vec<u8>,
    observed_revision: String,
    carrier_digest: Vec<u8>,
    ancestors_json: String,
}

impl TryFrom<ObservationRow> for VaultObservation {
    type Error = PortError;

    fn try_from(row: ObservationRow) -> Result<Self, PortError> {
        let ancestors = parse_vault_ancestors_json(&row.rel_path, &row.ancestors_json)
            .map_err(|_| corrupt("bad observation ancestors"))?;
        let result = Self {
            note: NoteId::parse(&row.note_id)?,
            revision: RevisionId::parse(&row.observed_revision)?,
            path: VaultPath {
                relative: row.rel_path,
                key: row.path_key,
            },
            ancestors,
            file: VaultFileStamp {
                identity: digest(row.disk_identity)?,
                size: u64::try_from(row.byte_size).map_err(|_| corrupt("negative file size"))?,
                mtime_seconds: row.mtime_seconds,
                mtime_nanos: u32::try_from(row.mtime_nanos)
                    .map_err(|_| corrupt("negative file mtime"))?,
                digest: digest(row.disk_digest)?,
            },
            carrier_digest: digest(row.carrier_digest)?,
        };
        check_path(&result.path)?;
        check_file(&result.file)?;
        Ok(result)
    }
}

#[derive(sqlx::FromRow)]
struct HandoffRow {
    #[sqlx(flatten)]
    observation: ObservationRow,
    successor_note_id: Option<String>,
    successor_revision: Option<String>,
    purge_seq: i64,
}

impl TryFrom<HandoffRow> for VaultHandoff {
    type Error = PortError;

    fn try_from(row: HandoffRow) -> Result<Self, PortError> {
        let observation = VaultObservation::try_from(row.observation)?;
        let new_note = match (row.successor_note_id, row.successor_revision) {
            (Some(note), Some(revision)) => Some(NoteRevision {
                note: NoteId::parse(&note)?,
                revision: RevisionId::parse(&revision)?,
            }),
            (None, None) => None,
            _ => return Err(corrupt("incomplete successor identity")),
        };
        Ok(Self {
            old_note: observation.note.clone(),
            new_note,
            observation,
            purge_seq: i64_to_space_seq(row.purge_seq)?,
        })
    }
}

fn corrupt(reason: &'static str) -> PortError {
    internal_not_committed("vault_state_corrupt", reason)
}

fn digest(raw: Vec<u8>) -> Result<ContentDigest, PortError> {
    let bytes = raw.try_into().map_err(|_| corrupt("bad digest length"))?;
    Ok(ContentDigest::from_bytes(bytes))
}

fn generation_changed() -> PortError {
    DomainError::validation(ValidationReason::GenerationMismatch).into()
}

pub(crate) fn check_actor(
    auth: &EngineAuthContext,
    scope: &HistoryScope,
    space: &SpaceRecord,
) -> Result<(), PortError> {
    space.scope.check(scope)?;
    let grant = auth
        .spaces()
        .get(&space.scope.space_id)
        .ok_or(DomainError::ResourceNotFound)?;
    // Private binding state contains names of publications that can survive
    // domain erasure. Keep it with the original human installation actor.
    if !auth.is_interactive_direct_human()
        || grant.project_root.is_some()
        || grant.read_classes.is_empty()
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    auth.authorize_space_write(&space.space)?;
    auth.can_view_folder(&space.space, None)?;
    Ok(())
}

pub(crate) fn check_write_actor(
    auth: &EngineAuthContext,
    scope: &HistoryScope,
    space: &SpaceRecord,
) -> Result<(), PortError> {
    check_actor(auth, scope, space)?;
    let grant = auth
        .spaces()
        .get(&space.scope.space_id)
        .ok_or(DomainError::ResourceNotFound)?;
    if space.space.kind == notarium_core::auth::SpaceKind::Instance
        || (!grant.write_classes.contains(&DocClass::UserDoc)
            && !grant.write_classes.contains(&DocClass::EncryptedNote))
    {
        return Err(DomainError::SpaceReadOnly.into());
    }
    Ok(())
}

pub(super) fn path_digest(key: &str) -> ContentDigest {
    ContentDigest::from_bytes(*blake3::hash(key.as_bytes()).as_bytes())
}

pub fn validate_vault_path(relative: &str, key: &str) -> Result<(), PortError> {
    let invalid = || DomainError::validation(ValidationReason::InvalidPathComponent);
    if relative.len() > MAX_RELATIVE_PATH_BYTES || key.len() > MAX_RELATIVE_PATH_BYTES {
        return Err(invalid().into());
    }
    let mut keys = key.split('/');
    for component in relative.split('/') {
        PortableFilename::parse(component)?;
        let component_key = keys.next().ok_or_else(invalid)?;
        if component.starts_with('.') || component_key != lookup_key(component) {
            return Err(invalid().into());
        }
    }
    if keys.next().is_some()
        || !relative
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("md"))
    {
        return Err(invalid().into());
    }
    Ok(())
}

pub fn check_vault_ancestors(relative: &str, ancestors: &[FolderId]) -> Result<(), PortError> {
    let depth = relative.matches('/').count();
    if depth > notarium_core::model::MAX_FOLDER_DEPTH || ancestors.len() != depth {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let mut seen = std::collections::HashSet::with_capacity(ancestors.len());
    if !ancestors.iter().all(|id| seen.insert(id)) {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    Ok(())
}

pub fn parse_vault_ancestors_json(relative: &str, raw: &str) -> Result<Vec<FolderId>, PortError> {
    let depth = relative.matches('/').count();
    if depth > notarium_core::model::MAX_FOLDER_DEPTH || raw.len() > 16 + depth * 64 {
        return Err(DomainError::validation(ValidationReason::InvalidState).into());
    }
    let ancestors: Vec<FolderId> = serde_json::from_str(raw)
        .map_err(|_| DomainError::validation(ValidationReason::InvalidState))?;
    check_vault_ancestors(relative, &ancestors)?;
    Ok(ancestors)
}

pub(super) fn check_path(path: &VaultPath) -> Result<(), PortError> {
    validate_vault_path(&path.relative, &path.key)
}

pub(super) fn check_file(file: &VaultFileStamp) -> Result<(), PortError> {
    if file.size > i64::MAX as u64 || file.mtime_nanos >= 1_000_000_000 {
        return Err(DomainError::validation(ValidationReason::InvalidRange).into());
    }
    Ok(())
}

pub(super) fn check_page(limit: u16) -> Result<i64, PortError> {
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(DomainError::validation(ValidationReason::InvalidLimit).into());
    }
    Ok(i64::from(limit))
}

pub(crate) async fn active_binding_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    auth: &EngineAuthContext,
) -> Result<Option<VaultBinding>, PortError> {
    let row: Option<BindingRow> =
        query!(
        tx, query_as,
        "SELECT binding_generation, history_incarnation, root_identity, actor_id, acknowledged_seq
         FROM vault_bindings WHERE space_id = $1 AND active = 1",
        fetch_optional, scope.space_id.as_str()
    )?;
    row.map(|(generation, incarnation, root_identity, actor, cursor)| {
        if actor != auth.principal().as_str() {
            return Err(DomainError::ResourceNotFound.into());
        }
        let incarnation = incarnation
            .try_into()
            .map_err(|_| corrupt("bad incarnation length"))?;
        Ok(VaultBinding {
            scope: HistoryScope {
                space_id: scope.space_id.clone(),
                incarnation: HistoryIncarnation::from_bytes(incarnation),
            },
            generation: digest(generation)?,
            root_identity: digest(root_identity)?,
            cursor: i64_to_space_seq(cursor)?,
        })
    })
    .transpose()
}

pub(super) async fn require_binding_tx(
    tx: &mut BackendConn<'_>,
    ctx: &SpaceContext,
    space: &SpaceRecord,
    expected: &VaultBinding,
) -> Result<VaultBinding, PortError> {
    space.scope.check(ctx.scope())?;
    require_binding_for_actor_tx(tx, ctx.auth(), space, expected).await
}

pub(crate) async fn require_active_binding_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    auth: &EngineAuthContext,
    generation: ContentDigest,
    root_identity: ContentDigest,
) -> Result<VaultBinding, PortError> {
    let current = active_binding_tx(tx, scope, auth)
        .await?
        .ok_or_else(generation_changed)?;
    if current.scope != *scope
        || current.generation != generation
        || current.root_identity != root_identity
    {
        return Err(generation_changed());
    }
    Ok(current)
}

pub(super) async fn require_binding_for_actor_tx(
    tx: &mut BackendConn<'_>,
    auth: &EngineAuthContext,
    space: &SpaceRecord,
    expected: &VaultBinding,
) -> Result<VaultBinding, PortError> {
    check_actor(auth, &expected.scope, space)?;
    require_active_binding_tx(
        tx,
        &space.scope,
        auth,
        expected.generation,
        expected.root_identity,
    )
    .await
}

impl CanonicalStore {
    pub async fn vault_binding(
        &self,
        ctx: &SpaceContext,
    ) -> Result<Option<VaultBinding>, PortError> {
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            let ctx = ctx.clone();
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                check_actor(ctx.auth(), ctx.scope(), &space)?;
                active_binding_tx(tx, &space.scope, ctx.auth()).await
            })
        })
        .await
    }

    /// Reads the active vault binding behind the same writer serialization
    /// barrier used by `bind_vault` so reconciliation cannot outrace an
    /// in-flight `COMMIT` on the writer connection or read a stale WAL cut.
    pub async fn vault_binding_consistent(
        &self,
        ctx: &SpaceContext,
    ) -> Result<Option<VaultBinding>, PortError> {
        let deadline = CommandDeadline::start(&ctx.budget, "vault_binding_consistent");
        deadline.remaining(&ctx.budget)?;
        let ctx_cl = ctx.clone();
        deadline
            .prepare(&ctx.budget, || {
                self.with_write_tx_for_space(Some(ctx.scope().space_id.clone()), |tx| {
                    Box::pin(async move {
                        deadline.remaining(&ctx_cl.budget)?;
                        let space =
                            lock_and_load_space_outer_tx(tx, &ctx_cl.scope().space_id, false)
                                .await?
                                .ok_or(DomainError::ResourceNotFound)?;
                        check_actor(ctx_cl.auth(), ctx_cl.scope(), &space)?;
                        active_binding_tx(tx, &space.scope, ctx_cl.auth()).await
                    })
                })
            })
            .await
    }

    /// Establish a binding on first use or explicitly replace the currently
    /// observed generation. An old incarnation is never silently rebound.
    pub async fn bind_vault(
        &self,
        ctx: SpaceContext,
        root_identity: ContentDigest,
        new_generation: ContentDigest,
        expected_generation: Option<ContentDigest>,
        before_commit: Option<Box<dyn Fn() -> Result<(), PortError> + Send + Sync>>,
    ) -> Result<VaultBinding, PortError> {
        self.write_vault_state(ctx, "bind_vault", before_commit, move |tx, ctx, space| {
            Box::pin(async move {
                let old = active_binding_tx(tx, &space.scope, ctx.auth()).await?;
                if let Some(binding) = &old
                    && binding.generation == new_generation
                    && binding.root_identity == root_identity
                    && binding.scope == space.scope
                {
                    return Ok(binding.clone());
                }
                if old.as_ref().map(|binding| binding.generation) != expected_generation {
                    return Err(generation_changed());
                }
                let generation_used: Option<i64> = query!(
                    tx,
                    query_scalar,
                    "SELECT CAST(1 AS BIGINT) FROM vault_bindings
                     WHERE space_id = $1 AND binding_generation = $2",
                    fetch_optional,
                    space.scope.space_id.as_str(),
                    new_generation.as_bytes().as_slice()
                )?;
                if generation_used.is_some() {
                    return Err(generation_changed());
                }
                execute!(
                    tx,
                    "UPDATE vault_bindings SET active = 0 WHERE space_id = $1 AND active = 1",
                    space.scope.space_id.as_str()
                )?;
                execute!(
                    tx,
                    "INSERT INTO vault_bindings (
                        space_id, binding_generation, history_incarnation, root_identity,
                        actor_id, acknowledged_seq, active
                     ) VALUES ($1, $2, $3, $4, $5, 0, 1)",
                    space.scope.space_id.as_str(),
                    new_generation.as_bytes().as_slice(),
                    space.scope.incarnation.as_bytes().as_slice(),
                    root_identity.as_bytes().as_slice(),
                    ctx.auth().principal().as_str()
                )?;
                Ok(VaultBinding {
                    scope: space.scope,
                    generation: new_generation,
                    root_identity,
                    cursor: SpaceSeq::ZERO,
                })
            })
        })
        .await
    }

    pub async fn advance_vault_cursor(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        expected: SpaceSeq,
        next: SpaceSeq,
    ) -> Result<(), PortError> {
        let binding = binding.clone();
        self.write_vault_state(ctx, "advance_vault_cursor", None, move |tx, ctx, space| {
            Box::pin(async move {
                let current = require_binding_tx(tx, &ctx, &space, &binding).await?;
                if next < expected || next > space.last_seq {
                    return Err(DomainError::validation(ValidationReason::InvalidCutoff).into());
                }
                if current.cursor == next {
                    return Ok(());
                }
                if current.cursor != expected {
                    return Err(DomainError::validation(ValidationReason::CursorStale).into());
                }
                require_command_end_tx(tx, &binding.scope, next).await?;
                execute!(
                    tx,
                    "UPDATE vault_bindings SET acknowledged_seq = $3
                     WHERE space_id = $1 AND binding_generation = $2",
                    binding.scope.space_id.as_str(),
                    binding.generation.as_bytes().as_slice(),
                    next.get() as i64
                )?;
                Ok(())
            })
        })
        .await
    }

    pub async fn vault_observation_at(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        key: &str,
    ) -> Result<Option<VaultObservation>, PortError> {
        let key = key.to_owned();
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(
                async move { observation_for_key_tx(tx, &binding, &key, path_digest(&key)).await },
            )
        })
        .await
    }

    pub async fn vault_observation_for(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        note: &NoteId,
    ) -> Result<Option<VaultObservation>, PortError> {
        let note = note.clone();
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(async move { observation_for_note_tx(tx, &binding, &note).await })
        })
        .await
    }

    /// Check a blocked disk write without loading a room snapshot or its update log.
    pub async fn vault_room_needs_settlement(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        note: &NoteId,
    ) -> Result<bool, PortError> {
        let note = note.clone();
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(async move {
                Ok(
                    durable_note_room_state_tx(tx, &binding.scope.space_id, &note).await?
                        == NoteRoomDirectWriteState::NeedsSettlement,
                )
            })
        })
        .await
    }

    /// Active candidates plus this binding's previous publications, including
    /// those now absent or hidden. Only read_vault_note can authorize content.
    pub async fn vault_publication_ids(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        after: Option<&NoteId>,
        limit: u16,
    ) -> Result<Vec<NoteId>, PortError> {
        let limit = check_page(limit)?;
        let after = after.map_or("", NoteId::as_str).to_owned();
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            let ctx = ctx.clone();
            let binding = binding.clone();
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                require_binding_tx(tx, &ctx, &space, &binding).await?;
                let sid = &space.scope.space_id;
                let classes = ctx.auth().readable_classes_for_project(sid, None);
                let allowed =
                    |class| space.space.kind != SpaceKind::Instance && classes.contains(&class);
                // Seek each readable class separately. When permissions narrow,
                // paging through prior publications must not rescan hidden heads.
                let rows: Vec<String> = query!(
                    tx,
                    query_scalar,
                    "SELECT note_id FROM (
                         SELECT note_id FROM note_heads
                         WHERE space_id = $1 AND note_id > $2
                           AND lifecycle_state = 'active'
                           AND doc_class = 'user-doc' AND $3 = 1
                         ORDER BY note_id LIMIT $6
                     ) AS user_docs
                     UNION ALL
                     SELECT note_id FROM (
                         SELECT note_id FROM note_heads
                         WHERE space_id = $1 AND note_id > $2
                           AND lifecycle_state = 'active'
                           AND doc_class = 'encrypted-note' AND $4 = 1
                         ORDER BY note_id LIMIT $6
                     ) AS encrypted_notes
                     UNION
                     SELECT note_id FROM (
                         SELECT note_id FROM vault_observations
                         WHERE space_id = $1 AND binding_generation = $5 AND note_id > $2
                         ORDER BY note_id LIMIT $6
                     ) AS observed_notes
                     ORDER BY note_id LIMIT $6",
                    fetch_all,
                    sid.as_str(),
                    &after,
                    i32::from(allowed(DocClass::UserDoc)),
                    i32::from(allowed(DocClass::EncryptedNote)),
                    binding.generation.as_bytes().as_slice(),
                    limit
                )?;
                rows.into_iter()
                    .map(|id| NoteId::parse(&id).map_err(Into::into))
                    .collect()
            })
        })
        .await
    }

    /// Page in the volume's comparison order, optionally within a directory.
    pub async fn vault_observations(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        prefix: Option<&str>,
        after: Option<&str>,
        limit: u16,
    ) -> Result<Vec<VaultObservation>, PortError> {
        let limit = check_page(limit)?;
        let after = after.unwrap_or_default().to_owned();
        let descendants = prefix.map(|prefix| (format!("{prefix}/"), format!("{prefix}0")));
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(async move {
                let sid = binding.scope.space_id.as_str();
                let generation = binding.generation.as_bytes().as_slice();
                // PostgreSQL's index starts with a bounded prefix to fit long
                // keys on a B-tree page. Keep equal prefixes in the range and
                // sort ties by the full binary key; the index's digest does not
                // preserve that order. SQLite streams from its full-key index.
                let postgres = matches!(tx, BackendConn::Postgres(_));
                let rows: Vec<ObservationRow> = if let Some((lower, upper)) = descendants {
                    let lower = lower.max(after);
                    let sql = if postgres {
                        concat!(
                            "SELECT ",
                            observation_fields!(),
                            " FROM vault_observations
                             WHERE space_id = $1 AND binding_generation = $2
                               AND path_key > $3 AND path_key < $4
                               AND substr(path_key, 1, 512) >= substr($3, 1, 512)
                               AND substr(path_key, 1, 512) <= substr($4, 1, 512)
                             ORDER BY substr(path_key, 1, 512), path_key LIMIT $5"
                        )
                    } else {
                        concat!(
                            "SELECT ",
                            observation_fields!(),
                            " FROM vault_observations
                             WHERE space_id = $1 AND binding_generation = $2
                               AND path_key > $3 AND path_key < $4 ORDER BY path_key LIMIT $5"
                        )
                    };
                    query!(
                        tx, query_as, sql, fetch_all, sid, generation, lower, upper, limit
                    )?
                } else {
                    let sql = if postgres {
                        concat!(
                            "SELECT ",
                            observation_fields!(),
                            " FROM vault_observations
                             WHERE space_id = $1 AND binding_generation = $2 AND path_key > $3
                               AND substr(path_key, 1, 512) >= substr($3, 1, 512)
                             ORDER BY substr(path_key, 1, 512), path_key LIMIT $4"
                        )
                    } else {
                        concat!(
                            "SELECT ",
                            observation_fields!(),
                            " FROM vault_observations
                             WHERE space_id = $1 AND binding_generation = $2 AND path_key > $3
                             ORDER BY path_key LIMIT $4"
                        )
                    };
                    query!(tx, query_as, sql, fetch_all, sid, generation, &after, limit)?
                };
                rows.into_iter().map(VaultObservation::try_from).collect()
            })
        })
        .await
    }

    pub async fn put_vault_observation(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        expected: Option<VaultObservation>,
        observation: VaultObservation,
        watch_fence: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<(), PortError> {
        check_path(&observation.path)?;
        check_vault_ancestors(&observation.path.relative, &observation.ancestors)?;
        check_file(&observation.file)?;
        if let Some(fence) = &watch_fence
            && !fence()
        {
            return Err(observation_changed());
        }
        let binding = binding.clone();
        let before_commit: Option<StandaloneCommitCheck> = watch_fence.clone().map(|fence| {
            Box::new(move || fence().then_some(()).ok_or_else(observation_changed))
                as StandaloneCommitCheck
        });
        let tx_fence = watch_fence;
        Box::pin(self.write_vault_state(
            ctx,
            "put_vault_observation",
            before_commit,
            move |tx, ctx, space| {
                Box::pin(async move {
                    if let Some(fence) = &tx_fence
                        && !fence()
                    {
                        return Err(observation_changed());
                    }
                    require_binding_tx(tx, &ctx, &space, &binding).await?;
                    super::content::require_vault_publication_tx(tx, &space, &ctx, &observation)
                        .await?;
                    let current = observation_for_note_tx(tx, &binding, &observation.note).await?;
                    if current.as_ref() == Some(&observation) {
                        return Ok(());
                    }
                    if current.as_ref() != expected.as_ref() {
                        return Err(observation_changed());
                    }
                    let digest = path_digest(&observation.path.key);
                    let pending: Option<i64> = query!(
                        tx,
                        query_scalar,
                        "SELECT CAST(1 AS BIGINT) FROM vault_handoffs
                     WHERE space_id = $1 AND binding_generation = $2
                       AND path_key = $3 AND path_key_blake3 = $4
                     UNION ALL
                     SELECT CAST(1 AS BIGINT) FROM vault_handoffs
                     WHERE space_id = $1 AND binding_generation = $2 AND successor_note_id = $5
                     UNION ALL
                     SELECT CAST(1 AS BIGINT) FROM vault_handoffs
                     WHERE space_id = $1 AND disk_identity = $6
                     UNION ALL
                     SELECT CAST(1 AS BIGINT) FROM vault_observations
                     WHERE space_id = $1 AND binding_generation <> $2 AND disk_identity = $6
                     LIMIT 1",
                        fetch_optional,
                        binding.scope.space_id.as_str(),
                        binding.generation.as_bytes().as_slice(),
                        &observation.path.key,
                        digest.as_bytes().as_slice(),
                        observation.note.as_str(),
                        observation.file.identity.as_bytes().as_slice()
                    )?;
                    if pending.is_some() {
                        return Err(observation_changed());
                    }
                    upsert_indexed_observation_tx(tx, &binding, &observation, digest).await
                })
            },
        ))
        .await
    }

    pub async fn remove_vault_observation(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        expected: VaultObservation,
    ) -> Result<(), PortError> {
        let binding = binding.clone();
        self.write_vault_state(
            ctx,
            "remove_vault_observation",
            None,
            move |tx, ctx, space| {
                Box::pin(async move {
                    require_binding_tx(tx, &ctx, &space, &binding).await?;
                    let current = observation_for_note_tx(tx, &binding, &expected.note).await?;
                    if let Some(current) = current {
                        if current != expected {
                            return Err(observation_changed());
                        }
                        delete_observation_tx(tx, &binding, &expected.note).await?;
                    }
                    Ok(())
                })
            },
        )
        .await
    }

    /// New withdrawals and changes of successor share the purge fence's
    /// transaction and sequence. Probe its index before loading pending rows.
    pub async fn vault_purged_since(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        after: SpaceSeq,
    ) -> Result<bool, PortError> {
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(async move {
                let found: Option<i64> = query!(
                    tx,
                    query_scalar,
                    "SELECT purge_seq FROM revision_purge_fences
                     WHERE space_id = $1 AND history_incarnation = $2 AND purge_seq > $3 LIMIT 1",
                    fetch_optional,
                    binding.scope.space_id.as_str(),
                    binding.scope.incarnation.as_bytes().as_slice(),
                    after.get() as i64
                )?;
                Ok(found.is_some())
            })
        })
        .await
    }

    pub async fn vault_handoffs_page(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        after: Option<&NoteId>,
        limit: u16,
    ) -> Result<Vec<VaultHandoff>, PortError> {
        let limit = check_page(limit)?;
        let after = after.map_or("", NoteId::as_str).to_owned();
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(async move {
                let rows: Vec<HandoffRow> = query!(
                    tx,
                    query_as,
                    concat!(
                        "SELECT ",
                        observation_fields!(),
                        ", successor_note_id,
                        successor_revision, purge_seq FROM vault_handoffs
                        WHERE space_id = $1 AND binding_generation = $2 AND note_id > $3
                        ORDER BY note_id LIMIT $4"
                    ),
                    fetch_all,
                    binding.scope.space_id.as_str(),
                    binding.generation.as_bytes().as_slice(),
                    &after,
                    limit
                )?;
                rows.into_iter().map(VaultHandoff::try_from).collect()
            })
        })
        .await
    }

    pub async fn vault_handoff_for(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        note: &NoteId,
    ) -> Result<Option<VaultHandoff>, PortError> {
        let note = note.clone();
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(async move {
                let row: Option<HandoffRow> = query!(
                    tx,
                    query_as,
                    concat!(
                        "SELECT ",
                        observation_fields!(),
                        ", successor_note_id,
                        successor_revision, purge_seq FROM vault_handoffs
                        WHERE space_id = $1 AND binding_generation = $2 AND note_id = $3"
                    ),
                    fetch_optional,
                    binding.scope.space_id.as_str(),
                    binding.generation.as_bytes().as_slice(),
                    note.as_str()
                )?;
                row.map(VaultHandoff::try_from).transpose()
            })
        })
        .await
    }

    /// A successor published in a different directory cannot confirm the
    /// original conversion. Expose only the outstanding work, not old paths.
    pub async fn has_prior_vault_handoff(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        old: &NoteId,
        successor: &NoteId,
    ) -> Result<bool, PortError> {
        let old = old.clone();
        let successor = successor.clone();
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(async move {
                let found: Option<i64> = query!(
                    tx,
                    query_scalar,
                    "WITH witnesses (generation) AS (
                         SELECT binding_generation FROM vault_handoffs WHERE space_id = $1 AND note_id = $4
                         UNION ALL
                         SELECT binding_generation FROM vault_handoffs WHERE space_id = $1 AND successor_note_id = $5
                     )
                     SELECT CAST(1 AS BIGINT) FROM witnesses w CROSS JOIN vault_bindings b
                     WHERE w.generation <> $2 AND b.space_id = $1
                       AND b.binding_generation = w.generation AND b.history_incarnation = $3
                     LIMIT 1",
                    fetch_optional,
                    binding.scope.space_id.as_str(),
                    binding.generation.as_bytes().as_slice(),
                    binding.scope.incarnation.as_bytes().as_slice(),
                    old.as_str(),
                    successor.as_str()
                )?;
                Ok(found.is_some())
            })
        })
        .await
    }

    pub async fn has_prior_vault_bindings(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
    ) -> Result<bool, PortError> {
        self.read_vault_state(ctx, binding, |tx, binding| {
            Box::pin(async move {
                let found: Option<i64> = query!(
                    tx,
                    query_scalar,
                    "SELECT CAST(1 AS BIGINT) FROM vault_bindings
                     WHERE space_id = $1 AND binding_generation <> $2 LIMIT 1",
                    fetch_optional,
                    binding.scope.space_id.as_str(),
                    binding.generation.as_bytes().as_slice()
                )?;
                Ok(found.is_some())
            })
        })
        .await
    }

    pub async fn vault_candidate_is_quarantined(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        path: &VaultPath,
        file: &VaultFileStamp,
        claimed: Option<&NoteId>,
    ) -> Result<bool, PortError> {
        let path = path.clone();
        let file = file.clone();
        let claimed = claimed.cloned();
        self.read_vault_state(ctx, binding, move |tx, binding| {
            Box::pin(async move {
                let digest = path_digest(&path.key);
                match guarded_candidate_tx(
                    tx,
                    &binding,
                    &path,
                    digest,
                    &file,
                    claimed.as_ref(),
                    false,
                )
                .await
                {
                    Ok(()) => Ok(false),
                    Err(PortError::Domain(DomainError::ResourceNotFound)) => Ok(true),
                    Err(error) => Err(error),
                }
            })
        })
        .await
    }

    pub async fn complete_vault_handoff(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        expected: VaultHandoff,
        successor: VaultObservation,
    ) -> Result<(), PortError> {
        check_file(&successor.file)?;
        check_vault_ancestors(&successor.path.relative, &successor.ancestors)?;
        if expected.new_note.as_ref().map(|n| &n.note) != Some(&successor.note)
            || expected.observation.path != successor.path
            || expected.observation.ancestors != successor.ancestors
            || expected.observation.file.identity == successor.file.identity
        {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        self.complete_handoff(ctx, binding, expected, Some(successor), || true)
            .await
    }

    /// Retire an ordinary purge witness only while its observed filesystem
    /// cut is valid. The callback runs inside the write transaction and must
    /// perform a bounded in-process check.
    pub async fn complete_vault_purge(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        expected: VaultHandoff,
        still_safe: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), PortError> {
        if expected.new_note.is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidState).into());
        }
        self.complete_handoff(ctx, binding, expected, None, still_safe)
            .await
    }

    async fn complete_handoff(
        &self,
        ctx: SpaceContext,
        binding: &VaultBinding,
        expected: VaultHandoff,
        successor: Option<VaultObservation>,
        still_safe: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<(), PortError> {
        let binding = binding.clone();
        let still_safe = Arc::new(still_safe);
        let commit_check = {
            let still_safe = Arc::clone(&still_safe);
            Box::new(move || still_safe().then_some(()).ok_or_else(observation_changed))
        };
        self.write_vault_state(
            ctx,
            "complete_vault_handoff",
            Some(commit_check),
            move |tx, ctx, space| {
                Box::pin(async move {
                    require_binding_tx(tx, &ctx, &space, &binding).await?;
                    if !still_safe() {
                        return Err(observation_changed());
                    }
                    let row: Option<HandoffRow> = query!(
                        tx,
                        query_as,
                        concat!(
                            "SELECT ",
                            observation_fields!(),
                            ", successor_note_id,
                            successor_revision, purge_seq FROM vault_handoffs
                            WHERE space_id = $1 AND binding_generation = $2 AND note_id = $3"
                        ),
                        fetch_optional,
                        binding.scope.space_id.as_str(),
                        binding.generation.as_bytes().as_slice(),
                        expected.old_note.as_str()
                    )?;
                    let Some(current) = row.map(VaultHandoff::try_from).transpose()? else {
                        if let Some(stamp) = &successor
                            && observation_for_note_tx(tx, &binding, &stamp.note)
                                .await?
                                .as_ref()
                                != Some(stamp)
                        {
                            return Err(observation_changed());
                        }
                        return Ok(());
                    };
                    if current != expected {
                        return Err(observation_changed());
                    }
                    if let Some(stamp) = &successor {
                        if stamp.file.identity == expected.observation.file.identity {
                            return Err(
                                DomainError::validation(ValidationReason::InvalidState).into()
                            );
                        }
                        super::content::require_vault_publication_tx(tx, &space, &ctx, stamp)
                            .await?;
                        let quarantined: Option<i64> = query!(
                            tx,
                            query_scalar,
                            "SELECT CAST(1 AS BIGINT) FROM vault_handoffs
                             WHERE space_id = $1 AND disk_identity = $3
                             UNION ALL
                             SELECT CAST(1 AS BIGINT) FROM vault_observations
                             WHERE space_id = $1 AND binding_generation <> $2 AND disk_identity = $3
                             LIMIT 1",
                            fetch_optional,
                            binding.scope.space_id.as_str(),
                            binding.generation.as_bytes().as_slice(),
                            stamp.file.identity.as_bytes().as_slice()
                        )?;
                        if quarantined.is_some() {
                            return Err(observation_changed());
                        }
                        upsert_observation_tx(tx, &binding, stamp).await?;
                    }
                    execute!(
                        tx,
                        "DELETE FROM vault_handoffs
                             WHERE space_id = $1 AND binding_generation = $2 AND note_id = $3",
                        binding.scope.space_id.as_str(),
                        binding.generation.as_bytes().as_slice(),
                        expected.old_note.as_str()
                    )?;
                    if !still_safe() {
                        return Err(observation_changed());
                    }
                    Ok(())
                })
            },
        )
        .await
    }

    pub(super) async fn read_vault_state<T, F>(
        &self,
        ctx: &SpaceContext,
        binding: &VaultBinding,
        operation: F,
    ) -> Result<T, PortError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a mut BackendConn<'_>,
                VaultBinding,
            ) -> BoxFuture<'a, Result<T, PortError>>
            + Send
            + 'static,
    {
        let expected = binding.clone();
        self.with_read_tx_budget(Some(&ctx.budget), |tx| {
            let ctx = ctx.clone();
            Box::pin(async move {
                let space = load_space_record(tx, &ctx.scope().space_id).await?;
                let binding = require_binding_tx(tx, &ctx, &space, &expected).await?;
                operation(tx, binding).await
            })
        })
        .await
    }

    async fn write_vault_state<T, F>(
        &self,
        ctx: SpaceContext,
        name: &'static str,
        before_commit: Option<StandaloneCommitCheck>,
        operation: F,
    ) -> Result<T, PortError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a mut BackendConn<'_>,
                SpaceContext,
                SpaceRecord,
            ) -> BoxFuture<'a, Result<T, PortError>>
            + Send
            + 'static,
    {
        if ctx.confirmed_chat_step().is_some() {
            return Err(DomainError::validation(ValidationReason::InvalidAuthority).into());
        }
        let registration = ctx.canonical_effect().cloned();
        if let Some(guard) = &registration {
            guard.check()?;
        }
        let budget = ctx.budget.clone();
        let deadline = CommandDeadline::start(&budget, name);
        let space = deadline
            .prepare(&budget, || {
                self.read_space_fast_or_pool(&ctx.scope().space_id, Some(&budget))
            })
            .await?;
        check_actor(ctx.auth(), ctx.scope(), &space)?;
        self.inner
            .check_writer_epoch(&space.scope.space_id, space.active_epoch)?;
        let inner = std::sync::Arc::clone(&self.inner);
        let commit_inner = std::sync::Arc::clone(&self.inner);
        let commit_space_id = space.scope.space_id.clone();
        let commit_epoch = space.active_epoch;
        let before_commit: Option<StandaloneCommitCheck> = Some(Box::new(move || {
            commit_inner.check_writer_epoch(&commit_space_id, commit_epoch)?;
            if let Some(check) = &before_commit {
                check()?;
            }
            Ok(())
        }));
        self.with_standalone_commit_check(
            space.scope.space_id.clone(),
            None,
            Some((&budget, deadline)),
            registration,
            before_commit,
            Ok,
            move |tx, _| {
                Box::pin(async move {
                    let space =
                        lock_and_check_space_tx(&inner, tx, &space.scope, space.active_epoch)
                            .await?;
                    check_actor(ctx.auth(), ctx.scope(), &space)?;
                    operation(tx, ctx, space).await
                })
            },
        )
        .await
    }
}

pub(crate) fn observation_changed() -> PortError {
    DomainError::validation(ValidationReason::CursorStale).into()
}

pub(super) async fn observation_for_note_tx(
    tx: &mut BackendConn<'_>,
    binding: &VaultBinding,
    note: &NoteId,
) -> Result<Option<VaultObservation>, PortError> {
    let row: Option<ObservationRow> = query!(
        tx,
        query_as,
        concat!(
            "SELECT ",
            observation_fields!(),
            " FROM vault_observations
                 WHERE space_id = $1 AND binding_generation = $2 AND note_id = $3"
        ),
        fetch_optional,
        binding.scope.space_id.as_str(),
        binding.generation.as_bytes().as_slice(),
        note.as_str()
    )?;
    row.map(VaultObservation::try_from).transpose()
}

pub(super) async fn observation_for_key_tx(
    tx: &mut BackendConn<'_>,
    binding: &VaultBinding,
    key: &str,
    digest: ContentDigest,
) -> Result<Option<VaultObservation>, PortError> {
    let row: Option<ObservationRow> = query!(
        tx,
        query_as,
        concat!(
            "SELECT ",
            observation_fields!(),
            " FROM vault_observations
                 WHERE space_id = $1 AND binding_generation = $2 AND path_key = $3
                   AND substr(path_key, 1, 512) = substr($3, 1, 512)
                   AND path_key_blake3 = $4"
        ),
        fetch_optional,
        binding.scope.space_id.as_str(),
        binding.generation.as_bytes().as_slice(),
        key,
        digest.as_bytes().as_slice()
    )?;
    row.map(VaultObservation::try_from).transpose()
}

pub(crate) async fn upsert_observation_tx(
    tx: &mut BackendConn<'_>,
    binding: &VaultBinding,
    observation: &VaultObservation,
) -> Result<(), PortError> {
    let digest = path_digest(&observation.path.key);
    upsert_indexed_observation_tx(tx, binding, observation, digest).await
}

pub(super) async fn upsert_indexed_observation_tx(
    tx: &mut BackendConn<'_>,
    binding: &VaultBinding,
    observation: &VaultObservation,
    digest: ContentDigest,
) -> Result<(), PortError> {
    if observation_for_key_tx(tx, binding, &observation.path.key, digest)
        .await?
        .is_some_and(|existing| existing.note != observation.note)
    {
        return Err(path_conflict(binding, &observation.path));
    }
    check_vault_ancestors(&observation.path.relative, &observation.ancestors)?;
    let ancestors_json = serde_json::to_string(&observation.ancestors)
        .map_err(|err| internal_not_committed("vault_ancestors_encode", err.to_string()))?;
    execute!(
        tx,
        "INSERT INTO vault_observations (
             space_id, binding_generation, note_id, rel_path, path_key, disk_identity,
             byte_size, mtime_seconds, mtime_nanos, disk_digest, observed_revision, carrier_digest,
             ancestors_json, path_key_blake3
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT (space_id, binding_generation, note_id) DO UPDATE SET
            rel_path = excluded.rel_path, path_key = excluded.path_key,
            path_key_blake3 = excluded.path_key_blake3,
            disk_identity = excluded.disk_identity, byte_size = excluded.byte_size,
            mtime_seconds = excluded.mtime_seconds, mtime_nanos = excluded.mtime_nanos,
            disk_digest = excluded.disk_digest, observed_revision = excluded.observed_revision,
            carrier_digest = excluded.carrier_digest,
            ancestors_json = excluded.ancestors_json",
        binding.scope.space_id.as_str(),
        binding.generation.as_bytes().as_slice(),
        observation.note.as_str(),
        &observation.path.relative,
        &observation.path.key,
        observation.file.identity.as_bytes().as_slice(),
        observation.file.size as i64,
        observation.file.mtime_seconds,
        observation.file.mtime_nanos as i32,
        observation.file.digest.as_bytes().as_slice(),
        observation.revision.as_str(),
        observation.carrier_digest.as_bytes().as_slice(),
        &ancestors_json,
        digest.as_bytes().as_slice()
    )?;
    Ok(())
}

pub(super) async fn delete_observation_tx(
    tx: &mut BackendConn<'_>,
    binding: &VaultBinding,
    note: &NoteId,
) -> Result<(), PortError> {
    execute!(
        tx,
        "DELETE FROM vault_observations WHERE space_id = $1 AND binding_generation = $2 AND note_id = $3",
        binding.scope.space_id.as_str(),
        binding.generation.as_bytes().as_slice(),
        note.as_str()
    )?;
    Ok(())
}

pub(super) fn path_conflict(binding: &VaultBinding, path: &VaultPath) -> PortError {
    DomainError::PathConflict {
        target: PathTarget {
            space_id: binding.scope.space_id.clone(),
            parent: None,
            component: path.relative.clone(),
        },
    }
    .into()
}

/// Called inside the same writer savepoint that installs the purge fence.
/// No authority is derived from local state, and only recorded file evidence
/// crosses the SQL erasure boundary.
pub(crate) async fn handoff_purged_note_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    note: &NoteId,
    successor: Option<(&NoteId, &RevisionId)>,
    seq: SpaceSeq,
) -> Result<(), PortError> {
    let sid = scope.space_id.as_str();
    let new_note = successor.map(|(note, _)| note.as_str());
    let new_revision = successor.map(|(_, revision)| revision.as_str());
    execute!(
        tx,
        "UPDATE vault_handoffs SET successor_note_id = $3, successor_revision = $4, purge_seq = $5
         WHERE space_id = $1 AND successor_note_id = $2",
        sid,
        note.as_str(),
        new_note,
        new_revision,
        seq.get() as i64
    )?;
    execute!(
        tx,
        "INSERT INTO vault_handoffs (
            space_id, binding_generation, note_id, rel_path, path_key, path_key_blake3, disk_identity, byte_size,
            mtime_seconds, mtime_nanos, disk_digest, observed_revision, carrier_digest, ancestors_json,
            successor_note_id, successor_revision, purge_seq
         ) SELECT space_id, binding_generation, note_id, rel_path, path_key, path_key_blake3, disk_identity, byte_size,
            mtime_seconds, mtime_nanos, disk_digest, observed_revision, carrier_digest, ancestors_json, $3, $4, $5
         FROM vault_observations WHERE space_id = $1 AND note_id = $2",
        sid, note.as_str(), new_note, new_revision, seq.get() as i64
    )?;
    execute!(
        tx,
        "DELETE FROM vault_observations WHERE space_id = $1 AND note_id = $2",
        sid,
        note.as_str()
    )?;
    Ok(())
}

pub(super) async fn guarded_candidate_tx(
    tx: &mut BackendConn<'_>,
    binding: &VaultBinding,
    path: &VaultPath,
    digest: ContentDigest,
    file: &VaultFileStamp,
    claimed: Option<&NoteId>,
    live_owns_path: bool,
) -> Result<(), PortError> {
    // Stale incarnations and bindings cannot authorize a filesystem mutation.
    // Their surviving witnesses still prohibit automatic import of a match.
    // A confirmed owner can edit its exact path or move its witnessed file
    // back to a name from an older generation. An ID alone proves neither.
    // Old file identities and current handoffs remain independent vetoes.
    let live_owns_candidate = if live_owns_path {
        true
    } else if let Some(note) = claimed {
        observation_for_note_tx(tx, binding, note)
            .await?
            .is_some_and(|live| {
                live.path == *path
                    || (live.file.identity == file.identity && live.file.digest == file.digest)
            })
    } else {
        false
    };
    // Headerless files often share a digest. Probe the digest indexes first,
    // then check only bindings on this root. Joining every matching file to
    // its binding makes repeated imports quadratic.
    let result: Option<i64> = query!(
        tx,
        query_scalar,
        "WITH witnesses (generation, needs_same_root) AS (
             SELECT binding_generation, 0 FROM vault_handoffs
             WHERE space_id = $1 AND disk_identity = $4
             UNION ALL
             SELECT binding_generation, 1 FROM vault_handoffs
             WHERE space_id = $1 AND path_key_blake3 = $9 AND path_key = $3
               AND (binding_generation = $7 OR $8 = 0)
             UNION ALL
             SELECT binding_generation, 0 FROM vault_observations
             WHERE space_id = $1 AND binding_generation <> $7 AND disk_identity = $4
             UNION ALL
             SELECT binding_generation, 1 FROM vault_observations
             WHERE space_id = $1 AND binding_generation <> $7 AND $8 = 0
               AND path_key_blake3 = $9 AND path_key = $3
         )
         SELECT CAST(1 AS BIGINT) FROM witnesses w CROSS JOIN vault_bindings b
         WHERE b.space_id = $1 AND b.binding_generation = w.generation
           AND (w.needs_same_root = 0 OR b.root_identity = $2)
         UNION ALL
         SELECT CAST(1 AS BIGINT)
         WHERE $5 = 1
           AND EXISTS (
               SELECT 1 FROM vault_handoffs
               WHERE space_id = $1 AND disk_digest = $6
           )
           AND EXISTS (
               SELECT 1 FROM vault_bindings b CROSS JOIN vault_handoffs h
               WHERE b.space_id = $1 AND b.root_identity = $2
                 AND h.space_id = $1 AND h.disk_digest = $6 AND h.binding_generation = b.binding_generation
           )
         UNION ALL
         SELECT CAST(1 AS BIGINT)
         WHERE $5 = 1
           AND EXISTS (
               SELECT 1 FROM vault_observations
               WHERE space_id = $1 AND disk_digest = $6 AND binding_generation < $7
               UNION ALL
               SELECT 1 FROM vault_observations
               WHERE space_id = $1 AND disk_digest = $6 AND binding_generation > $7
           )
           AND EXISTS (
               SELECT 1 FROM vault_bindings b CROSS JOIN vault_observations o
               WHERE b.space_id = $1 AND b.root_identity = $2 AND b.binding_generation <> $7
                 AND o.space_id = $1 AND o.disk_digest = $6 AND o.binding_generation = b.binding_generation
           )
         LIMIT 1",
        fetch_optional,
        binding.scope.space_id.as_str(),
        binding.root_identity.as_bytes().as_slice(),
        &path.key,
        file.identity.as_bytes().as_slice(),
        i32::from(claimed.is_none()),
        file.digest.as_bytes().as_slice(),
        binding.generation.as_bytes().as_slice(),
        i32::from(live_owns_candidate),
        digest.as_bytes().as_slice()
    )?;
    if result.is_some() {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(())
}
