//! Durable anonymous storage attempts that can be reclaimed after lease loss.

use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{ArtifactId, ContentDigest, HistoryIncarnation, PrincipalId},
    model::HistoryScope,
    ports::{ArchiveRevocationLease, AuthorityGuard, CallBudget, ContentJobKind, SpaceContext},
};

use super::archive_import::{ArchiveAdmission, ArchiveObject, ArchiveObjectKind};
use super::{ArchiveCleanupCursor, job_clock_ms, lock_peer_space, require_active_job_lease_tx};
use crate::{
    CanonicalStore, ClaimedContentJob,
    codec::{MAX_MSGPACK_DECODE_BYTES, encode_msgpack_bounded, internal_not_committed},
    domain::common::CommandDeadline,
    sql_exec::{BackendConn, on_backend},
};

pub struct AbandonedArchiveUpload {
    pub scope: notarium_core::model::HistoryScope,
    pub id: ArtifactId,
    pub kind: ArchiveObjectKind,
    pub bytes: u64,
    pub namespace: ContentDigest,
}

pub struct ArchiveUploadCleanupPage {
    pub uploads: Vec<AbandonedArchiveUpload>,
    pub next: Option<ArchiveCleanupCursor>,
    /// First invalid generation skipped on this page. The journal retains it.
    pub failure: Option<PortError>,
}

const UPLOAD_CLEANUP_PAGE: usize = 16;
const UPLOAD_ABANDONED: &str = "a.state='retiring'
    OR (a.source_deadline_ms<=$1 AND NOT EXISTS (
        SELECT 1 FROM archive_import_sources r
        WHERE r.space_id=a.space_id AND r.artifact_id=a.artifact_id))
    OR EXISTS (
        SELECT 1 FROM spaces s LEFT JOIN content_jobs j ON j.space_id=s.space_id AND j.job_id=a.job_id
        WHERE s.space_id=a.space_id AND (
            a.history_incarnation<>s.history_incarnation OR j.state IN ('failed','succeeded','cancelled')
            OR (a.state='pending' AND a.job_id IS NOT NULL AND (
                j.state<>'running' OR j.lease_epoch<>a.lease_epoch OR j.lease_until_ms<=$1
                OR j.claim_space_epoch<>s.active_epoch))))";

const MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const SOURCE_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

// Read the other end of the same index once. The database clock still
// determines lease and deadline eligibility on every page and at retirement.
async fn last_upload_key(
    tx: &mut BackendConn<'_>,
    namespace: ContentDigest,
    now: i64,
) -> Result<Option<(ArchiveCleanupCursor, Option<PortError>)>, PortError> {
    use sqlx::Row;
    const LAST: &str = "SELECT created_at_ms,space_id,artifact_id
        FROM archive_uploads WHERE object_namespace=$1
        ORDER BY created_at_ms DESC,space_id DESC,artifact_id DESC LIMIT 1";
    let (time, ids) = on_backend!(tx, |conn| {
        let Some(row) = sqlx::query(LAST)
            .bind(namespace.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
            .map_err(sql_error)?
        else {
            return Ok(None);
        };
        // An unreadable SQLite ID still has a time boundary. The forward
        // scan will report it and advance past it like any other bad key.
        let time = row.try_get(0);
        let ids = row
            .try_get(1)
            .and_then(|space| row.try_get(2).map(|id| (space, id)));
        (time, ids)
    });
    let through = match time {
        Ok(time) => time,
        // A nonnumeric timestamp can sort outside the fallback range.
        // Report it even if the forward scan cannot reach it.
        Err(err) => {
            return Ok(Some((
                ArchiveCleanupCursor::start(now),
                Some(sql_error(err)),
            )));
        }
    };
    let mut cursor = ArchiveCleanupCursor::start(through);
    cursor.last_upload = ids.ok();
    Ok(Some((cursor, None)))
}

impl AbandonedArchiveUpload {
    fn decode(
        cursor: &ArchiveCleanupCursor,
        history: Vec<u8>,
        kind: &str,
        bytes: i64,
        namespace: ContentDigest,
    ) -> Result<Self, PortError> {
        let scope = HistoryScope {
            space_id: notarium_core::ids::SpaceId::parse(&cursor.space)?,
            incarnation: HistoryIncarnation::from_bytes(
                history
                    .try_into()
                    .map_err(|_| invalid(ValidationReason::InvalidState))?,
            ),
        };
        let kind = match kind {
            "input" => ArchiveObjectKind::Source,
            "plan" => ArchiveObjectKind::ImportPlan,
            "export" => ArchiveObjectKind::Export,
            _ => return Err(invalid(ValidationReason::InvalidState)),
        };
        let bytes = u64::try_from(bytes).map_err(|_| invalid(ValidationReason::InvalidLimit))?;
        if !(1..=MAX_BYTES).contains(&bytes) {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        Ok(Self {
            scope,
            id: ArtifactId::parse_v1(&cursor.artifact)?,
            kind,
            bytes,
            namespace,
        })
    }
}

impl CanonicalStore {
    pub async fn reserve_archive_source_upload(
        &self,
        ctx: &SpaceContext,
        id: ArtifactId,
        bytes: u64,
        namespace: ContentDigest,
    ) -> Result<(), PortError> {
        if !(1..=MAX_BYTES).contains(&bytes) || ctx.budget.remaining.as_millis() > i64::MAX as u128
        {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let deadline = CommandDeadline::start(&ctx.budget, "reserve_archive_source");
        let budget = ctx.budget.clone();
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let inner = self.inner.clone();
        self.with_standalone_command(scope.space_id.clone(), Some((&ctx.budget, deadline)), Ok, move |tx| {
            Box::pin(async move {
                let space = lock_peer_space(tx, &inner, &scope).await?;
                super::authorize_job_write_on_space(&auth, &space.space, None)?;
                let now = job_clock_ms(tx).await?;
                // Charge the writer queue and clock read to the original request.
                // Round a live fraction up to the database clock's precision.
                let remaining = i64::try_from(deadline.remaining(&budget)?.as_nanos().div_ceil(1_000_000))
                    .map_err(|_| invalid(ValidationReason::InvalidLimit))?;
                let expires = now.checked_add(remaining).ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                const INSERT: &str = "INSERT INTO archive_uploads(space_id,artifact_id,history_incarnation,object_kind,object_bytes,state,created_at_ms,source_deadline_ms,object_namespace,source_owner)
                    VALUES($1,$2,$3,'input',$4,'pending',$5,$6,$7,$8)";
                on_backend!(tx, |conn| {
                    sqlx::query(INSERT)
                        .bind(scope.space_id.as_str())
                        .bind(id.as_str())
                        .bind(scope.incarnation.as_bytes().as_slice())
                        .bind(bytes as i64)
                        .bind(now)
                        .bind(expires)
                        .bind(namespace.as_bytes().as_slice())
                        .bind(auth.principal().as_str())
                        .execute(&mut **conn)
                        .await
                        .map(|_| ())
                })
                .map_err(sql_error)
            })
        }).await
    }

    pub async fn finish_archive_source_upload(
        &self,
        ctx: &SpaceContext,
        object: ArchiveObject,
        registration: Box<dyn ArchiveRevocationLease>,
    ) -> Result<(), PortError> {
        let deadline = CommandDeadline::start(&ctx.budget, "finish_archive_source");
        let scope = ctx.scope().clone();
        object.scope.check(&scope)?;
        if object.installation != *self.installation_id()
            || object.kind != ArchiveObjectKind::Source
            || !(1..=MAX_BYTES).contains(&object.bytes)
        {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        let encoded =
            encode_msgpack_bounded::<MAX_MSGPACK_DECODE_BYTES>(&object, "archive_source")?
                .ok_or_else(|| invalid(ValidationReason::BudgetExceeded))?;
        let auth = ctx.auth().clone();
        let inner = self.inner.clone();
        let admission = ArchiveAdmission::new(registration, ctx, deadline);
        let guard = AuthorityGuard::new(ctx.budget.cancellation.clone(), None, admission.clone());
        self.with_guarded_standalone_command(scope.space_id.clone(), None, Some((&ctx.budget, deadline)), Some(guard), Ok, move |tx, _| {
            Box::pin(async move {
                let space = lock_peer_space(tx, &inner, &scope).await?;
                super::authorize_job_write_on_space(&auth, &space.space, None)?;
                let now = job_clock_ms(tx).await?;
                const READY: &str = "UPDATE archive_uploads SET state='pinned', put_until_ms=NULL, source_deadline_ms=$5, source_object=$6
                    WHERE space_id=$1 AND artifact_id=$2 AND history_incarnation=$3 AND object_kind='input'
                    AND state='pending' AND source_deadline_ms>$4 AND object_namespace=$7
                    AND object_bytes=$8 AND source_owner=$9";
                let changed = on_backend!(tx, |conn| {
                    sqlx::query(READY)
                        .bind(scope.space_id.as_str())
                        .bind(object.id.as_str())
                        .bind(scope.incarnation.as_bytes().as_slice())
                        .bind(now)
                        .bind(now + SOURCE_TTL_MS)
                        .bind(encoded)
                        .bind(object.namespace.as_bytes().as_slice())
                        .bind(object.bytes as i64)
                        .bind(auth.principal().as_str())
                        .execute(&mut **conn)
                        .await
                        .map(|result| result.rows_affected())
                })
                .map_err(sql_error)?;
                if changed != 1 {
                    return Err(invalid(ValidationReason::InvalidAuthority));
                }
                admission.settle(tx).await
            })
        }).await
    }

    /// Journal the private generation before creating the first physical key.
    pub async fn reserve_archive_upload(
        &self,
        ctx: &SpaceContext,
        claim: &ClaimedContentJob,
        id: ArtifactId,
        kind: ArchiveObjectKind,
        bytes: u64,
        namespace: ContentDigest,
    ) -> Result<(), PortError> {
        if !(1..=MAX_BYTES).contains(&bytes) {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let kind = kind_name(&kind);
        let scope = ctx.scope().clone();
        let auth = ctx.auth().clone();
        let inner = self.inner.clone();
        let claim = claim.clone();
        let deadline = CommandDeadline::start(&ctx.budget, "reserve_archive_upload");
        self.with_standalone_command(scope.space_id.clone(), Some((&ctx.budget, deadline)), Ok, move |tx| {
            Box::pin(async move {
                let space = lock_peer_space(tx, &inner, &scope).await?;
                let (job, now, erased, _) = require_active_job_lease_tx(tx, &scope, &claim.job.id, &claim.lease_owner, claim.job.lease).await?;
                super::authorize_job_write_on_space(&auth, &space.space, Some(&job.kind))?;
                let compatible = matches!((&job.kind, kind), (ContentJobKind::Import { .. }, "plan")
                    | (ContentJobKind::Export { .. } | ContentJobKind::ExportSpace { .. }, "export"));
                if erased || !compatible { return Err(invalid(ValidationReason::InvalidAuthority)); }
                const INSERT: &str = "INSERT INTO archive_uploads(space_id,artifact_id,job_id,history_incarnation,lease_epoch,object_kind,object_bytes,state,created_at_ms,object_namespace)
                    VALUES($1,$2,$3,$4,$5,$6,$7,'pending',$8,$9)";
                on_backend!(tx, |conn| {
                    sqlx::query(INSERT)
                        .bind(scope.space_id.as_str())
                        .bind(id.as_str())
                        .bind(job.id.as_str())
                        .bind(scope.incarnation.as_bytes().as_slice())
                        .bind(job.lease.get() as i64)
                        .bind(kind)
                        .bind(bytes as i64)
                        .bind(now)
                        .bind(namespace.as_bytes().as_slice())
                        .execute(&mut **conn)
                        .await
                        .map(|_| ())
                })
                .map_err(sql_error)
            })
        }).await
    }

    /// Protect one conditional PUT and its possible confirmation GET.
    /// Admission and cleanup serialize on the same row. The caller starts
    /// its two-request timer before admission, and retirement leaves another
    /// request interval for a lost reply. No SQL lock spans network I/O.
    pub async fn admit_archive_put(
        &self,
        budget: &CallBudget,
        object: &ArchiveObject,
        timeout: std::time::Duration,
    ) -> Result<(), PortError> {
        let window = i64::try_from(timeout.saturating_mul(3).as_nanos().div_ceil(1_000_000))
            .map_err(|_| invalid(ValidationReason::InvalidLimit))?;
        if window == 0 || object.installation != *self.installation_id() {
            return Err(invalid(ValidationReason::InvalidAuthority));
        }
        let deadline = CommandDeadline::start(budget, "admit_archive_put");
        let scope = object.scope.clone();
        let id = object.id.clone();
        let namespace = object.namespace;
        let kind = kind_name(&object.kind);
        let bytes =
            i64::try_from(object.bytes).map_err(|_| invalid(ValidationReason::InvalidLimit))?;
        let inner = self.inner.clone();
        self.with_standalone_command(
            scope.space_id.clone(),
            Some((budget, deadline)),
            Ok,
            move |tx| {
                Box::pin(async move {
                    lock_peer_space(tx, &inner, &scope).await.map_err(|err| {
                        if matches!(err, PortError::Domain(DomainError::ResourceNotFound))
                            || matches!(
                                &err,
                                PortError::Domain(DomainError::ValidationFailed { diagnostic })
                                    if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
                            )
                        {
                            invalid(ValidationReason::InvalidAuthority)
                        } else {
                            err
                        }
                    })?;
                    let now = job_clock_ms(tx).await?;
                    let until = now
                        .checked_add(window)
                        .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?;
                    let sql = format!(
                        "UPDATE archive_uploads AS a SET put_until_ms=$2
                     WHERE space_id=$3 AND artifact_id=$4 AND history_incarnation=$5
                       AND object_namespace=$6 AND object_kind=$7 AND object_bytes=$8
                       AND state='pending' AND ({UPLOAD_ABANDONED}) IS NOT TRUE"
                    );
                    let changed = on_backend!(tx, |conn| {
                        sqlx::query(sqlx::AssertSqlSafe(sql))
                            .bind(now)
                            .bind(until)
                            .bind(scope.space_id.as_str())
                            .bind(id.as_str())
                            .bind(scope.incarnation.as_bytes().as_slice())
                            .bind(namespace.as_bytes().as_slice())
                            .bind(kind)
                            .bind(bytes)
                            .execute(&mut **conn)
                            .await
                            .map(|result| result.rows_affected())
                    })
                    .map_err(sql_error)?;
                    if changed != 1 {
                        return Err(invalid(ValidationReason::InvalidAuthority));
                    }
                    Ok(())
                })
            },
        )
        .await
    }

    /// Visit a bounded storage page. Take the writer only when that page has
    /// an eligible generation, and recheck those exact keys before marking it.
    pub async fn take_abandoned_archive_uploads(
        &self,
        budget: &CallBudget,
        namespace: ContentDigest,
        after: Option<&ArchiveCleanupCursor>,
    ) -> Result<ArchiveUploadCleanupPage, PortError> {
        use sqlx::{AssertSqlSafe, Row};
        let deadline = CommandDeadline::start(budget, "claim_archive_storage_cleanup");
        let after = after.cloned();
        let (visited, mut failure) = deadline.prepare(budget, || {
            self.with_read_tx_budget(Some(budget), |tx| {
                Box::pin(async move {
                    let now = job_clock_ms(tx).await?;
                    let (mut cursor, failure) = match after {
                        Some(cursor) => (cursor, None),
                        None => match last_upload_key(tx, namespace, now).await? {
                            Some(start) => start,
                            None => return Ok((Vec::new(), None)),
                        },
                    };
                    let upper = if cursor.last_upload.is_some() {
                        "(created_at_ms,space_id,artifact_id)<=($7,$8,$9)"
                    } else {
                        "created_at_ms<=$7"
                    };
                    let scan = format!(
                        "SELECT created_at_ms,space_id,artifact_id,((a.put_until_ms IS NULL OR a.put_until_ms<=$1) AND ({UPLOAD_ABANDONED})) IS TRUE,
                                history_incarnation,object_kind,object_bytes
                         FROM (SELECT * FROM archive_uploads WHERE object_namespace=$2
                               AND (created_at_ms,space_id,artifact_id)>($3,$4,$5) AND {upper}
                               ORDER BY created_at_ms,space_id,artifact_id LIMIT {UPLOAD_CLEANUP_PAGE} OFFSET $6) a
                         ORDER BY created_at_ms,space_id,artifact_id"
                    );
                    let rows = on_backend!(tx, |conn| {
                        let mut query = sqlx::query(AssertSqlSafe(scan))
                            .bind(now)
                            .bind(namespace.as_bytes().as_slice())
                            .bind(cursor.time)
                            .bind(&cursor.space)
                            .bind(&cursor.artifact)
                            .bind(cursor.skipped)
                            .bind(cursor.through_ms);
                        if let Some((space, artifact)) = &cursor.last_upload {
                            query = query.bind(space).bind(artifact);
                        }
                        let rows = query.fetch_all(&mut **conn).await.map_err(sql_error)?;
                        rows.into_iter()
                            .map(|row| {
                                let fields = cursor
                                    .advance(sqlx::FromRow::from_row(&row))
                                    .and_then(|_| {
                                        if !row.try_get::<bool, _>(3)? {
                                            return Ok(None);
                                        }
                                        Ok(Some((
                                            row.try_get(4)?,
                                            row.try_get::<String, _>(5)?,
                                            row.try_get(6)?,
                                        )))
                                    });
                                (cursor.clone(), fields.transpose())
                            })
                            .collect::<Vec<_>>()
                    });
                    Ok((rows, failure))
                })
            })
        }).await?;
        let next = visited
            .last()
            .filter(|_| visited.len() == UPLOAD_CLEANUP_PAGE)
            .map(|(cursor, _)| cursor.clone());
        let mut eligible = Vec::new();
        for (cursor, fields) in visited {
            let Some(fields) = fields else { continue };
            let candidate = fields
                .map_err(sql_error)
                .and_then(|(history, kind, bytes)| {
                    let upload =
                        AbandonedArchiveUpload::decode(&cursor, history, &kind, bytes, namespace)?;
                    Ok((kind, upload))
                });
            match candidate {
                Ok(candidate) => eligible.push(candidate),
                Err(err) => {
                    failure.get_or_insert(err);
                }
            }
        }
        if eligible.is_empty() {
            return Ok(ArchiveUploadCleanupPage {
                uploads: Vec::new(),
                next,
                failure,
            });
        }
        let uploads = self
            .with_cleanup_tx(budget, deadline, move |tx| {
                Box::pin(async move {
                    if let BackendConn::Postgres(conn) = tx {
                        // Heartbeats lock the Space without touching archive_uploads.
                        // Lock candidate Spaces in a separate statement so the
                        // READ COMMITTED update sees any renewal that won first.
                        let spaces: Vec<_> = eligible
                            .iter()
                            .map(|(_, upload)| upload.scope.space_id.as_str())
                            .collect();
                        let locked: Vec<String> = sqlx::query_scalar(
                            "SELECT space_id FROM spaces WHERE space_id = ANY($1)
                             ORDER BY space_id FOR NO KEY UPDATE SKIP LOCKED",
                        )
                        .bind(&spaces)
                        .fetch_all(&mut **conn)
                        .await
                        .map_err(sql_error)?;
                        if locked.is_empty() {
                            return Ok(Vec::new());
                        }
                        eligible.retain(|(_, upload)| {
                            locked.iter().any(|id| id == upload.scope.space_id.as_str())
                        });
                    }
                    let now = job_clock_ms(tx).await?;
                    let take = format!(
                        "UPDATE archive_uploads AS a SET state='retiring'
                     WHERE object_namespace=$2 AND space_id=$3 AND artifact_id=$4
                       AND history_incarnation=$5 AND object_kind=$6 AND object_bytes=$7
                       AND ((a.put_until_ms IS NULL OR a.put_until_ms<=$1) AND ({UPLOAD_ABANDONED}))"
                    );
                    let mut uploads = Vec::new();
                    for (kind, upload) in eligible {
                        let marked = on_backend!(tx, |conn| {
                            sqlx::query(AssertSqlSafe(take.as_str()))
                                .bind(now)
                                .bind(namespace.as_bytes().as_slice())
                                .bind(upload.scope.space_id.as_str())
                                .bind(upload.id.as_str())
                                .bind(upload.scope.incarnation.as_bytes().as_slice())
                                .bind(kind)
                                .bind(upload.bytes as i64)
                                .execute(&mut **conn)
                                .await
                                .map(|result| result.rows_affected())
                        })
                        .map_err(sql_error)?;
                        if marked == 1 {
                            uploads.push(upload);
                        }
                    }
                    Ok(uploads)
                })
            })
            .await?;
        Ok(ArchiveUploadCleanupPage {
            uploads,
            next,
            failure,
        })
    }

    pub async fn finish_archive_upload_cleanup(
        &self,
        budget: &CallBudget,
        upload: AbandonedArchiveUpload,
    ) -> Result<(), PortError> {
        let deadline = CommandDeadline::start(budget, "finish_archive_storage_cleanup");
        self.with_standalone_command(upload.scope.space_id.clone(), Some((budget, deadline)), Ok, move |tx| {
            Box::pin(async move {
                let kind = kind_name(&upload.kind);
                const DELETE: &str = "DELETE FROM archive_uploads
                    WHERE space_id=$1 AND artifact_id=$2 AND history_incarnation=$3
                    AND object_namespace=$4 AND object_kind=$5 AND object_bytes=$6 AND state='retiring'";
                let removed = on_backend!(tx, |conn| {
                    sqlx::query(DELETE)
                        .bind(upload.scope.space_id.as_str())
                        .bind(upload.id.as_str())
                        .bind(upload.scope.incarnation.as_bytes().as_slice())
                        .bind(upload.namespace.as_bytes().as_slice())
                        .bind(kind)
                        .bind(upload.bytes as i64)
                        .execute(&mut **conn)
                        .await
                        .map(|result| result.rows_affected())
                })
                .map_err(sql_error)?;
                if removed == 1 && upload.kind == ArchiveObjectKind::Source {
                    const DROP_LOCATORS: &str = "DELETE FROM archive_import_sources WHERE space_id=$1 AND artifact_id=$2";
                    on_backend!(tx, |conn| {
                        sqlx::query(DROP_LOCATORS)
                            .bind(upload.scope.space_id.as_str())
                            .bind(upload.id.as_str())
                            .execute(&mut **conn)
                            .await
                            .map(|_| ())
                    })
                    .map_err(sql_error)?;
                }
                Ok(())
            })
        }).await
    }
}

pub(super) async fn attach_archive_source_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    id: &ArtifactId,
    owner: &PrincipalId,
) -> Result<Vec<u8>, PortError> {
    let now = job_clock_ms(tx).await?;
    // Renew the journal row in the admission transaction. A janitor whose
    // statement began earlier must recheck its deadline after this row lock.
    const ATTACH: &str = "UPDATE archive_uploads SET source_deadline_ms=$5
        WHERE space_id=$1 AND artifact_id=$2 AND history_incarnation=$3 AND source_owner=$4
          AND object_kind='input' AND state='pinned' AND source_deadline_ms>$6
        RETURNING CASE WHEN length(source_object) <= $7 THEN source_object END";
    let encoded: Option<Option<Vec<u8>>> = on_backend!(tx, |conn| {
        sqlx::query_scalar::<_, Option<Vec<u8>>>(ATTACH)
            .bind(scope.space_id.as_str())
            .bind(id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(owner.as_str())
            .bind(now + SOURCE_TTL_MS)
            .bind(now)
            .bind(MAX_MSGPACK_DECODE_BYTES as i32)
            .fetch_optional(&mut **conn)
            .await
    })
    .map_err(sql_error)?;
    match encoded {
        None => Err(DomainError::ResourceNotFound.into()),
        Some(None) => Err(internal_not_committed(
            "msgpack_size_limit",
            "archive upload source object exceeds msgpack decode cap",
        )),
        Some(Some(bytes)) => Ok(bytes),
    }
}

pub(super) async fn consume_archive_upload_tx(
    tx: &mut BackendConn<'_>,
    object: &ArchiveObject,
    job: &notarium_core::ids::JobId,
    lease: notarium_core::ids::LeaseEpoch,
) -> Result<(), PortError> {
    if object.kind == ArchiveObjectKind::Source {
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    let kind = kind_name(&object.kind);
    const PREDICATE: &str = " WHERE space_id=$1 AND artifact_id=$2 AND job_id=$3 AND history_incarnation=$4
                        AND lease_epoch=$5 AND object_kind=$6 AND object_bytes=$7 AND object_namespace=$8 AND state='pending'";
    let mutation = if object.kind == ArchiveObjectKind::ImportPlan {
        "UPDATE archive_uploads SET state='pinned', put_until_ms=NULL"
    } else {
        "DELETE FROM archive_uploads"
    };
    let sql = sqlx::AssertSqlSafe(format!("{mutation}{PREDICATE}"));
    let changed = on_backend!(tx, |conn| {
        sqlx::query(sql)
            .bind(object.scope.space_id.as_str())
            .bind(object.id.as_str())
            .bind(job.as_str())
            .bind(object.scope.incarnation.as_bytes().as_slice())
            .bind(lease.get() as i64)
            .bind(kind)
            .bind(object.bytes as i64)
            .bind(object.namespace.as_bytes().as_slice())
            .execute(&mut **conn)
            .await
            .map(|result| result.rows_affected())
    })
    .map_err(sql_error)?;
    if changed == 1 {
        Ok(())
    } else {
        Err(invalid(ValidationReason::InvalidAuthority))
    }
}

fn kind_name(kind: &ArchiveObjectKind) -> &'static str {
    match kind {
        ArchiveObjectKind::ImportPlan => "plan",
        ArchiveObjectKind::Export => "export",
        ArchiveObjectKind::Source => "input",
    }
}

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}
fn sql_error(err: sqlx::Error) -> PortError {
    internal_not_committed("archive_upload_registry", err.to_string())
}
