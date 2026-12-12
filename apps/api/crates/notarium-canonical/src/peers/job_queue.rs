use std::sync::LazyLock;

use super::ArchiveJobClass;

pub(super) const RUNNABLE_ARCHIVE_SCOPES: &str = include_str!("job_scopes.sql");

const ALL_KINDS: &[&str] = &[
    "import", "export", "backup", "restore", "reindex", "reembed",
];

pub(super) fn candidate_sql(
    class: Option<ArchiveJobClass>,
    sqlite: bool,
    lock: bool,
) -> &'static str {
    static QUERIES: LazyLock<[[String; 3]; 3]> = LazyLock::new(|| {
        [(true, false), (false, false), (false, true)].map(|(sqlite, lock)| {
            [
                None,
                Some(ArchiveJobClass::Import),
                Some(ArchiveJobClass::Export),
            ]
            .map(|class| build_candidate_sql(class, sqlite, lock))
        })
    });
    let class_index = match class {
        None => 0,
        Some(ArchiveJobClass::Import) => 1,
        Some(ArchiveJobClass::Export) => 2,
    };
    let mode = match (sqlite, lock, class) {
        (true, _, _) => 0,
        (false, true, Some(_)) => 2,
        (false, _, _) => 1,
    };
    &QUERIES[mode][class_index]
}

fn build_candidate_sql(class: Option<ArchiveJobClass>, sqlite: bool, lock: bool) -> String {
    let kinds: &[&str] = match class {
        None => ALL_KINDS,
        Some(ArchiveJobClass::Import) => &["import"],
        Some(ArchiveJobClass::Export) => &["export"],
    };
    let fifo_index = if sqlite {
        " INDEXED BY idx_content_jobs_claim"
    } else {
        ""
    };
    let lease_index = reclaim_index(sqlite);
    // Lock at most one head from each range. Skipping a locked lease in its
    // own order keeps a different creation order from hiding viable jobs.
    let lock_head = if lock && class.is_some() {
        " FOR UPDATE SKIP LOCKED"
    } else {
        ""
    };
    let mut heads = Vec::new();
    // A generic claimant needs at most six FIFO heads regardless of queue depth.
    for kind in kinds {
        heads.push(format!(
            "SELECT * FROM (SELECT job_id,created_seq FROM content_jobs{fifo_index}
             WHERE state='queued' AND job_kind='{kind}'
               AND space_id=$1 AND (created_seq,job_id)>($3,$4)
             ORDER BY created_seq,job_id LIMIT 1{lock_head}) AS queued"
        ));
    }
    let kinds = sql_kinds(kinds);
    let reclaim_order = if class.is_some() {
        "claim_space_epoch,lease_until_ms,created_seq,job_id"
    } else {
        "created_seq,job_id"
    };
    // Every archive range can seek its first eligible lease in index order.
    for eligibility in [
        "claim_space_epoch IS NULL",
        "claim_space_epoch<$5",
        "claim_space_epoch>$5",
        "claim_space_epoch=$5 AND lease_until_ms<=$2",
    ] {
        heads.push(format!(
            "SELECT * FROM (SELECT job_id,created_seq FROM content_jobs{lease_index}
             WHERE state='running' AND job_kind IN ({kinds}) AND space_id=$1
               AND {eligibility} AND (created_seq,job_id)>($3,$4)
             ORDER BY {reclaim_order} LIMIT 1{lock_head}) AS reclaimable"
        ));
    }
    format!(
        "{} ORDER BY created_seq,job_id LIMIT 1",
        heads.join(" UNION ALL ")
    )
}

fn reclaim_index(sqlite: bool) -> &'static str {
    if sqlite {
        " INDEXED BY idx_content_jobs_reclaim"
    } else {
        ""
    }
}

fn sql_kinds(kinds: &[&str]) -> String {
    kinds
        .iter()
        .map(|kind| format!("'{kind}'"))
        .collect::<Vec<_>>()
        .join(",")
}

// The generic deadline probe cannot see leases from another Space epoch
// until they expire. Keep this probe on epoch ranges alone: an additional
// deadline predicate can make SQLite skip-scan all healthy leases after ANALYZE.
pub(super) fn stale_epoch_sql(sqlite: bool) -> &'static str {
    static QUERIES: LazyLock<[String; 2]> = LazyLock::new(|| {
        [false, true].map(|sqlite| {
            let index = reclaim_index(sqlite);
            let kinds = sql_kinds(ALL_KINDS);
            let ranges = ["IS NULL", "<$2", ">$2"].map(|predicate| {
                format!(
                    "SELECT job_id, created_seq FROM content_jobs{index}
                 WHERE state='running' AND job_kind IN ({kinds})
                   AND space_id=$1 AND claim_space_epoch {predicate}"
                )
            });
            format!(
                "{} ORDER BY created_seq, job_id LIMIT 1",
                ranges.join(" UNION ALL ")
            )
        })
    });
    &QUERIES[usize::from(sqlite)]
}
