//! Shared budget thresholds, error accounting, and metric types for `d3_benchmarks`.

use std::collections::BTreeMap;

use notarium_core::{error::PortError, ids::SpaceSeq};
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
#[allow(
    dead_code,
    reason = "constructed by d3_benchmarks and referenced by WriterRunMetrics in tests"
)]
pub(crate) struct PercentilesUs {
    pub(crate) samples: usize,
    pub(crate) min_us: f64,
    pub(crate) p50_us: f64,
    pub(crate) p95_us: f64,
    pub(crate) p99_us: f64,
    pub(crate) max_us: f64,
    pub(crate) mean_us: f64,
}

// Each operation and error code has one counter per start/finish phase. The workload
// only transitions from warmup (0) to measurement (1) to drain (2).
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct WriterErrors {
    pub(crate) total: u64,
    pub(crate) counts_by_code_and_phase: BTreeMap<&'static str, [[u64; 3]; 3]>,
    pub(crate) examples: Vec<WriterErrorExample>,
}

#[derive(Clone, Debug, Serialize)]
#[allow(
    dead_code,
    reason = "populated by d3_benchmarks and serialized in WriterErrors"
)]
pub(crate) struct WriterErrorExample {
    pub(crate) worker: usize,
    pub(crate) start_phase: usize,
    pub(crate) finish_phase: usize,
    pub(crate) elapsed_ns: u64,
    pub(crate) code: &'static str,
    pub(crate) detail: String,
}

impl WriterErrors {
    #[allow(dead_code, reason = "used by d3_benchmarks example")]
    const EXAMPLE_LIMIT: usize = 8;

    #[allow(dead_code, reason = "used by d3_benchmarks example")]
    pub(crate) fn record(
        &mut self,
        worker: usize,
        start: u64,
        finish: u64,
        elapsed_ns: u64,
        error: PortError,
    ) {
        let start_phase = start as usize;
        let finish_phase = finish as usize;
        let code = error.code();
        self.total += 1;
        self.counts_by_code_and_phase.entry(code).or_default()[start_phase][finish_phase] += 1;
        if self.examples.len() < Self::EXAMPLE_LIMIT {
            self.examples.push(WriterErrorExample {
                worker,
                start_phase,
                finish_phase,
                elapsed_ns,
                code,
                detail: MoveFailure::port("writer_profile", None, None, error).detail,
            });
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct WriterRunMetrics {
    pub(crate) run_index: usize,
    pub(crate) concurrent_writers: usize,
    pub(crate) concurrent_readers: usize,
    pub(crate) warmup_secs: u64,
    pub(crate) measured_secs: f64,
    pub(crate) measured_mutations: u64,
    pub(crate) unique_carrier_digests: usize,
    pub(crate) measured_reads_completed: u64,
    pub(crate) sqlite_writer_synchronous: i64,
    pub(crate) sqlite_writer_journal_limit_before: i64,
    pub(crate) sqlite_writer_journal_limit_after: i64,
    pub(crate) sqlite_read_timeouts: u64,
    pub(crate) max_reset_reader_gate_ns: u64,
    pub(crate) reset_gate_overruns: u64,
    pub(crate) throughput_mut_per_sec: f64,
    pub(crate) leaked_sqlite_busy: u64,
    pub(crate) writer_errors: u64,
    pub(crate) reader_errors: u64,
    pub(crate) failed_reads: WriterErrors,
    pub(crate) failed_edits: WriterErrors,
    pub(crate) admission_to_receipt: Option<PercentilesUs>,
    pub(crate) all_measured_edit_attempts: Option<PercentilesUs>,
    pub(crate) phase2_batch_commit: Option<PercentilesUs>,
    pub(crate) phase2_batch_count: usize,
    pub(crate) mean_batch_items: f64,
}

impl WriterRunMetrics {
    pub(crate) fn met_targets(&self, writer_floor: u32) -> bool {
        self.throughput_mut_per_sec > f64::from(writer_floor)
            && self.reader_errors == 0
            && self.writer_errors == 0
            && self.leaked_sqlite_busy == 0
            && self.measured_mutations > 0
            && self.unique_carrier_digests as u64 == self.measured_mutations
            && self.phase2_batch_count > 0
            && (self.concurrent_readers == 0 || self.measured_reads_completed > 0)
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct D3Budgets {
    #[serde(skip)]
    pub(crate) tier: &'static str,
    #[serde(rename = "sqlite_rollback_p95_limit_us")]
    pub(crate) sqlite_us: u32,
    #[serde(rename = "postgres_rollback_p95_limit_us")]
    pub(crate) postgres_us: Option<u32>,
    pub(crate) writer_throughput_floor_mut_per_sec: u32,
    pub(crate) chat_read_p95_limit_us: u32,
    pub(crate) sqlite_confirmed_pause_p95_limit_us: u32,
    pub(crate) postgres_confirmed_pause_p95_limit_us: u32,
}

impl D3Budgets {
    pub(crate) fn from_args(args: &[String]) -> Self {
        let mut flags = args.iter().enumerate().filter(|(_, arg)| *arg == "--tier");
        let selected = flags.next().map(|(index, _)| {
            assert!(
                flags.next().is_none()
                    && !args.iter().any(|arg| matches!(
                        arg.as_str(),
                        "--smoke" | "--paired-only" | "--interactions" | "--interaction-series"
                    )),
                "--tier selects a full D3 series"
            );
            args.get(index + 1).expect("missing --tier value").as_str()
        });
        let default = Self {
            tier: "default",
            sqlite_us: 25_000,
            postgres_us: None,
            writer_throughput_floor_mut_per_sec: 500,
            chat_read_p95_limit_us: 1_000,
            sqlite_confirmed_pause_p95_limit_us: 1_000,
            postgres_confirmed_pause_p95_limit_us: 3_500,
        };
        match selected {
            None => default,
            Some("high") => Self {
                tier: "high",
                sqlite_us: 15_000,
                chat_read_p95_limit_us: 500,
                postgres_confirmed_pause_p95_limit_us: 2_000,
                ..default
            },
            Some("medium") => Self {
                tier: "medium",
                sqlite_us: 25_000,
                postgres_us: None,
                writer_throughput_floor_mut_per_sec: 400,
                postgres_confirmed_pause_p95_limit_us: 3_500,
                ..default
            },
            Some(_) => panic!("--tier expects high or medium"),
        }
    }

    pub(crate) fn chat_read_passes(&self, p95_us: f64) -> bool {
        p95_us < f64::from(self.chat_read_p95_limit_us)
    }

    pub(crate) fn confirmed_pause_passes(&self, backend: &str, p95_us: f64) -> bool {
        let limit = match backend {
            "sqlite_control_canonical" => self.sqlite_confirmed_pause_p95_limit_us,
            "postgres16_control_canonical" => self.postgres_confirmed_pause_p95_limit_us,
            _ => return false,
        };
        p95_us < f64::from(limit)
    }
}

pub(crate) fn within_rollback_limit(p95_us: f64, limit_us: Option<u32>) -> bool {
    limit_us.is_none_or(|limit| p95_us < f64::from(limit))
}

#[derive(Clone, Debug, Serialize)]
#[allow(dead_code, reason = "used by d3_benchmarks example")]
pub(crate) struct MoveFailure {
    pub(crate) stage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) move_number: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) receipt_seq: Option<SpaceSeq>,
    pub(crate) detail: String,
}

impl MoveFailure {
    #[allow(dead_code, reason = "used by d3_benchmarks example")]
    pub(crate) fn new(
        stage: &'static str,
        move_number: Option<usize>,
        receipt_seq: Option<SpaceSeq>,
        detail: String,
    ) -> Self {
        Self {
            stage,
            move_number,
            receipt_seq,
            detail,
        }
    }

    #[allow(dead_code, reason = "used by d3_benchmarks example")]
    pub(crate) fn port(
        stage: &'static str,
        move_number: Option<usize>,
        receipt_seq: Option<SpaceSeq>,
        err: PortError,
    ) -> Self {
        let code = err.code();
        let detail = match err {
            PortError::Domain(err) => format!("{code}: {err:?}"),
            PortError::DeadlineExceeded(failure)
            | PortError::Internal(failure)
            | PortError::Unavailable(failure)
            | PortError::Cancelled(failure) => {
                format!(
                    "{code}: {} ({:?}, {:?})",
                    failure.diagnostic_ref().to_hex(),
                    failure.effect(),
                    failure.retry()
                )
            }
        };
        Self::new(stage, move_number, receipt_seq, detail)
    }
}
