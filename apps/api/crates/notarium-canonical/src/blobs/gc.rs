use std::time::Duration;

use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, LeaseEpoch, SpaceId},
    model::HistoryScope,
    ports::CallBudget,
};

use crate::{
    CanonicalStore,
    codec::internal_not_committed,
    domain::common::CommandDeadline,
    peers::job_clock_ms,
    sql_exec::{BackendConn, on_backend, on_backend_sql},
};

use super::{
    BlobBackendDriver, RetirementReason, count_reachable_refs_tx, ensure_no_backup_holds_tx,
    initiate_digest_retirement_tx, lock_and_check_space_tx,
};

pub const GC_QUARANTINE: Duration = Duration::from_secs(24 * 3600 + 5 * 60);
const PAGE: i64 = 128;

fn is_quarantine_mature(stamp: i64, now: i64) -> bool {
    now >= stamp.saturating_add(GC_QUARANTINE.as_millis() as i64)
}
/// Maximum number of sweep retirements admitted across all Spaces of a store.
pub const MAX_GC_RETIREMENTS: usize = 4;

#[derive(Clone, Debug)]
pub struct GcCursor {
    touched: i64,
    digest: ContentDigest,
    max_touched: i64,
    max_digest: ContentDigest,
}

#[derive(Debug)]
pub struct GcPage {
    pub next: Option<GcCursor>,
    pub inspected: usize,
    pub quarantined: usize,
    pub retirements: usize,
    pub failure: Option<PortError>,
}

struct Candidate {
    cursor: GcCursor,
    publication: Option<String>,
    mature: bool,
}

enum Decision {
    Skip,
    Quarantine,
    Retire(String),
}

impl CanonicalStore {
    /// Plan at most one indexed page. Existing retirement workers own physical
    /// deletion and recovery; the sweep retains no read transaction or hold.
    pub async fn sweep_blob_gc(
        &self,
        budget: &CallBudget,
        scope: &HistoryScope,
        epoch: LeaseEpoch,
        after: Option<GcCursor>,
    ) -> Result<GcPage, PortError> {
        self.inner.check_writer_epoch(&scope.space_id, epoch)?;
        let deadline = CommandDeadline::start(budget, "sweep_blob_gc");
        let (candidates, next) = self
            .with_read_tx_budget(Some(budget), |tx| {
                let scope = scope.clone();
                Box::pin(async move {
                    let space = crate::runtime::load_space_record(tx, &scope.space_id).await?;
                    space.scope.check(&scope)?;
                    if space.active_epoch != epoch {
                        return Err(
                            DomainError::validation(ValidationReason::InvalidAuthority).into()
                        );
                    }
                    candidates(tx, &scope.space_id, after.as_ref()).await
                })
            })
            .await?;
        let mut page = GcPage {
            next,
            inspected: 0,
            quarantined: 0,
            retirements: 0,
            failure: None,
        };
        if let BlobBackendDriver::S3(remote) = &self.inner.blobs
            && !candidates.is_empty()
        {
            deadline
                .prepare(budget, || remote.verify_runtime_bucket_mode())
                .await?;
        }
        let mut last = None;
        for candidate in candidates {
            if let Err(error) = deadline.remaining(budget) {
                let Some(last) = last else { return Err(error) };
                page.next = Some(last);
                page.failure.get_or_insert(error);
                break;
            }
            page.inspected += 1;
            last = Some(candidate.cursor.clone());
            // A local writer always stages a fresh publication_id. Admission and
            // deduplication are serialized with retirement by the Space writer.
            // A delayed unlink can only remove its immutable retirement target.
            let owner = scope.clone();
            let worker = self.clone();
            let slot = self.inner.gc_retirements.clone().try_acquire_owned().ok();
            if candidate.mature && slot.is_none() {
                continue;
            }
            let decision = self
                .with_standalone_command(
                    scope.space_id.clone(),
                    Some((budget, deadline)),
                    |(result, _handoff)| Ok(result),
                    move |tx| {
                        Box::pin(async move {
                            lock_and_check_space_tx(&worker.inner, tx, &owner, epoch).await?;
                            let now = job_clock_ms(tx).await?;
                            let result = plan_candidate_tx(
                                tx,
                                &owner,
                                epoch,
                                candidate,
                                now,
                                slot.is_some(),
                                &worker.inner.reused_publications,
                            )
                            .await?;
                            // A lost COMMIT acknowledgement drops the same durable handoff.
                            let handoff = match (&result, slot) {
                                (Decision::Retire(id), Some(slot)) => {
                                    super::gc_retry::enqueue_tx(tx, &owner.space_id, id, now)
                                        .await?;
                                    let mut handoff = worker.retirement_handoff(
                                        &owner,
                                        epoch,
                                        vec![id.clone()],
                                        None,
                                    );
                                    handoff.sweep_slot = Some(slot);
                                    Some(handoff)
                                }
                                _ => None,
                            };
                            Ok((result, handoff))
                        })
                    },
                )
                .await;
            match decision {
                Ok(Decision::Skip) => {}
                Ok(Decision::Quarantine) => page.quarantined += 1,
                Ok(Decision::Retire(_)) => page.retirements += 1,
                Err(error) => {
                    if matches!(
                        &error,
                        PortError::Domain(DomainError::ValidationFailed { diagnostic })
                            if diagnostic.reason == ValidationReason::InvalidAuthority
                    ) {
                        return Err(error);
                    }
                    page.failure.get_or_insert(error);
                }
            }
            tokio::task::yield_now().await;
        }
        Ok(page)
    }
}

macro_rules! zero_ref_upper {
    ($index:literal) => {
        concat!(
            "SELECT touched_at_ms, content_blake3
               FROM blob_catalog ",
            $index,
            " WHERE space_id=$1
                AND ref_count=0 AND admission_state='open' AND blob_state='active'
              ORDER BY touched_at_ms DESC, content_blake3 DESC LIMIT 1",
        )
    };
}

macro_rules! zero_ref_page {
    ($index:literal) => {
        concat!(
            "SELECT touched_at_ms, content_blake3, current_publication_id, quarantined_at_ms
               FROM blob_catalog ",
            $index,
            " WHERE space_id=$1
                AND (touched_at_ms,content_blake3)>($2,$3)
                AND (touched_at_ms,content_blake3)<=($4,$5)
                AND ref_count=0 AND admission_state='open' AND blob_state='active'
              ORDER BY touched_at_ms,content_blake3 LIMIT $6",
        )
    };
}

pub(super) const SQLITE_ZERO_REF_UPPER: &str =
    zero_ref_upper!("INDEXED BY idx_blob_catalog_zero_ref");
const PG_ZERO_REF_UPPER: &str = zero_ref_upper!("");
pub(super) const SQLITE_ZERO_REF_PAGE: &str =
    zero_ref_page!("INDEXED BY idx_blob_catalog_zero_ref");
const PG_ZERO_REF_PAGE: &str = zero_ref_page!("");

async fn candidates(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
    after: Option<&GcCursor>,
) -> Result<(Vec<Candidate>, Option<GcCursor>), PortError> {
    // Pin the Space's upper zero-ref key on the first page so continuous new
    // zero-ref writes cannot starve other Spaces or maintenance cleanup.
    let (max_touched, max_digest) = match after {
        Some(cursor) => (cursor.max_touched, cursor.max_digest),
        None => {
            let upper: Option<(i64, Vec<u8>)> = on_backend_sql!(
                tx,
                sqlite: SQLITE_ZERO_REF_UPPER,
                postgres: PG_ZERO_REF_UPPER,
                |conn, sql| {
                    sqlx::query_as(sql)
                        .bind(space.as_str())
                        .fetch_optional(&mut **conn)
                        .await
                }
            )
            .map_err(gc_sql)?;
            let Some((max_touched, max_digest)) = upper else {
                return Ok((Vec::new(), None));
            };
            let max_digest = ContentDigest::from_bytes(max_digest.try_into().map_err(|_| {
                internal_not_committed("gc_catalog_digest", "invalid content digest")
            })?);
            (max_touched, max_digest)
        }
    };
    let touched = after.map_or(i64::MIN, |cursor| cursor.touched);
    let digest = after.map_or(&[][..], |cursor| cursor.digest.as_bytes().as_slice());
    type Row = (i64, Vec<u8>, Option<String>, Option<i64>);
    let rows: Vec<Row> = on_backend_sql!(
        tx,
        sqlite: SQLITE_ZERO_REF_PAGE,
        postgres: PG_ZERO_REF_PAGE,
        |conn, sql| {
            sqlx::query_as(sql)
                .bind(space.as_str())
                .bind(touched)
                .bind(digest)
                .bind(max_touched)
                .bind(max_digest.as_bytes().as_slice())
                .bind(PAGE)
                .fetch_all(&mut **conn)
                .await
        }
    )
    .map_err(gc_sql)?;
    // Limit the index scan first. Filtering a long run of young entries
    // inside WHERE would otherwise make one page scan the entire catalog.
    // These entries need neither writer admission nor an S3 probe.
    let now = if rows.iter().any(|row| row.3.is_some()) {
        Some(job_clock_ms(tx).await?)
    } else {
        None
    };
    let mut next = None;
    let mut eligible = Vec::with_capacity(rows.len());
    for (index, (touched, digest, publication, stamp)) in rows.into_iter().enumerate() {
        let digest =
            ContentDigest::from_bytes(digest.try_into().map_err(|_| {
                internal_not_committed("gc_catalog_digest", "invalid content digest")
            })?);
        let cursor = GcCursor {
            touched,
            digest,
            max_touched,
            max_digest,
        };
        if index + 1 == PAGE as usize
            && (touched, digest.as_bytes()) < (max_touched, max_digest.as_bytes())
        {
            next = Some(cursor.clone());
        }
        if stamp.is_none_or(|stamp| now.is_some_and(|now| is_quarantine_mature(stamp, now))) {
            eligible.push(Candidate {
                cursor,
                publication,
                mature: stamp.is_some(),
            });
        }
    }
    Ok((eligible, next))
}

// Split the phase range so SQLite can skip completed purges even after
// ANALYZE observes a Space where every historical purge is completed.
const CHECK: &str = "SELECT current_publication_id, quarantined_at_ms
        FROM blob_catalog c WHERE space_id=$1 AND content_blake3=$2
          AND ref_count=0 AND admission_state='open' AND blob_state='active'
          AND NOT EXISTS(SELECT 1 FROM blob_publications p
              WHERE p.space_id=c.space_id AND p.content_blake3=c.content_blake3
                AND p.state <> 'active' AND p.state <> 'retired'
                AND p.state IN ('staging','retiring'))
          AND NOT EXISTS(SELECT 1 FROM pending_purges x
              WHERE x.space_id=c.space_id AND x.phase < 'completed')
          AND NOT EXISTS(SELECT 1 FROM pending_purges x
              WHERE x.space_id=c.space_id AND x.phase > 'completed')";

async fn plan_candidate_tx(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
    epoch: LeaseEpoch,
    candidate: Candidate,
    now: i64,
    can_retire: bool,
    reused: &super::ReusedPublications,
) -> Result<Decision, PortError> {
    let space = &scope.space_id;
    let digest = candidate.cursor.digest;
    let row: Option<(Option<String>, Option<i64>)> = on_backend!(tx, |conn| {
        sqlx::query_as(CHECK)
            .bind(space.as_str())
            .bind(digest.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
    })
    .map_err(gc_sql)?;
    let Some((Some(publication), stamp)) = row else {
        return Ok(Decision::Skip);
    };
    if candidate.publication.as_ref() != Some(&publication)
        || (tx.is_postgres() && reused.contains(scope, epoch, publication))
        || count_reachable_refs_tx(tx, space, digest).await? != 0
    {
        return Ok(Decision::Skip);
    }
    let Some(stamp) = stamp else {
        const MARK: &str = "UPDATE blob_catalog SET quarantined_at_ms=$1 WHERE space_id=$2
                AND content_blake3=$3 AND quarantined_at_ms IS NULL";
        on_backend!(tx, |conn| {
            sqlx::query(MARK)
                .bind(now)
                .bind(space.as_str())
                .bind(digest.as_bytes().as_slice())
                .execute(&mut **conn)
                .await
                .map(|_| ())
        })
        .map_err(gc_sql)?;
        return Ok(Decision::Quarantine);
    };
    if !is_quarantine_mature(stamp, now) {
        return Ok(Decision::Skip);
    }
    // A full physical queue leaves this mature publication durably eligible.
    // No task or closed digest waits for an unbounded number of earlier deletes.
    if !can_retire {
        return Ok(Decision::Skip);
    }
    match ensure_no_backup_holds_tx(tx, space, RetirementReason::Gc).await {
        Ok(()) => {}
        Err(err) if err == super::held_retirement() => return Ok(Decision::Skip),
        Err(err) => return Err(err),
    }
    Ok(
        initiate_digest_retirement_tx(tx, scope, epoch, digest, RetirementReason::Gc, None)
            .await?
            .map_or(Decision::Skip, Decision::Retire),
    )
}

fn gc_sql(err: sqlx::Error) -> PortError {
    internal_not_committed("cas_gc_catalog", err.to_string())
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, StatementStatus, params};

    #[test]
    fn quarantine_cutoff_requires_full_24h_plus_5m_grace() {
        const EXPECTED_GRACE_MS: i64 = 86_700_000;
        let stamp = 1_700_000_000_000_i64;
        assert!(!super::is_quarantine_mature(stamp, stamp));
        assert!(!super::is_quarantine_mature(stamp, stamp - 1));
        assert!(!super::is_quarantine_mature(stamp, stamp + 86_400_000));
        assert!(!super::is_quarantine_mature(
            stamp,
            stamp + EXPECTED_GRACE_MS - 1
        ));
        assert!(super::is_quarantine_mature(
            stamp,
            stamp + EXPECTED_GRACE_MS
        ));
    }

    #[test]
    fn candidate_recheck_skips_historical_publications_and_completed_purges() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
            .unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO blob_catalog(space_id,content_blake3,raw_size,compressed_size,ref_count,
                 current_publication_id,admission_state,blob_state,touched_at_ms)
                 VALUES ('s',zeroblob(32),1,1,0,'p','open','active',0);
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<10000)
             INSERT INTO blob_publications SELECT 's',printf('p%d',n),randomblob(32),1,'local_zstd_v1',
                 'active',1,1,1,1,0,0 FROM seq;
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<10000)
             INSERT INTO blob_publications SELECT 's',printf('old%d',n),zeroblob(32),1,'local_zstd_v1',
                 'retired',1,1,1,1,0,0 FROM seq;
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<10000)
             INSERT INTO pending_purges SELECT 's',printf('purge%d',n),zeroblob(16),'owner','key',
                 zeroblob(32),'old',NULL,NULL,1,'completed','[]',X'',NULL,0,0 FROM seq;",
        ).unwrap();
        for analyze in [false, true] {
            if analyze {
                db.execute_batch("ANALYZE").unwrap();
            }
            let mut stmt = db.prepare(super::CHECK).unwrap();
            assert_eq!(
                stmt.query_row(params!["s", [0u8; 32].as_slice()], |r| r
                    .get::<_, String>(0))
                    .unwrap(),
                "p"
            );
            assert!(stmt.get_status(StatementStatus::VmStep) < 200);
        }
    }
}
