use std::io;

use notarium_core::classes::DocClass;
use notarium_projections::measurement::ReadWork;
use serde::{Deserialize, Serialize};

pub(crate) const REPORT_VERSION: u8 = 6;
pub(crate) const MICROPROFILE_SCOPE: &str =
    "synthetic_checkpoint_planner_and_50_row_sqlite_hydration";
pub(crate) const CORPUS_NOTES: usize = 100_000;
pub(crate) const CORPUS_FOLDERS: usize = 10;
pub(crate) const LINKS_PER_NOTE: usize = 5;
pub(crate) const FIELDS_PER_NOTE: usize = 5;
pub(crate) const TAIL_NOTES: usize = 1_000;
pub(crate) const LAGGED_BATCH_NOTES: usize = 10_000;
pub(crate) const MICROPROFILE_NOTES: usize = 1_000_000;
pub(crate) const MINIMUM_SAMPLES: usize = 40;
const MS: u64 = 1_000_000;
const MIB: u64 = 1_048_576;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectionReport {
    pub version: u8,
    pub environment: Environment,
    pub process_vm_hwm_bytes: u64,
    pub backends: [BackendMeasurements; 2],
    pub microprofile: Microprofile,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Environment {
    pub head_commit: String,
    pub head_tree: String,
    pub source_tree: String,
    pub rust_profile: String,
    pub allocator: String,
    pub filesystem: String,
    pub mount_point: String,
    pub caller_cpu_max: String,
    pub caller_memory_max: String,
    pub cpu_max: CgroupValue,
    pub memory_max: CgroupValue,
    pub generated_at_unix_s: u64,
    pub kernel_release: String,
    pub postgres_version: String,
    pub postgres_unix_socket: bool,
    pub postgres_fsync: bool,
    pub postgres_synchronous_commit: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CgroupValue {
    pub value: String,
    pub source: CgroupSource,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CgroupSource {
    Container,
    CallerFallback,
}

impl CgroupValue {
    pub fn from_read(contents: io::Result<String>, caller: &str) -> io::Result<Self> {
        match contents {
            Ok(contents) => Ok(Self {
                value: contents.trim().to_owned(),
                source: CgroupSource::Container,
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self {
                value: caller.to_owned(),
                source: CgroupSource::CallerFallback,
            }),
            Err(error) => Err(error),
        }
    }

    fn validates(&self, caller: &str, check: fn(&str) -> bool) -> bool {
        check(caller)
            && check(&self.value)
            && (self.source == CgroupSource::Container || self.value == caller)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BackendMeasurements {
    pub backend: Backend,
    pub corpus_notes: usize,
    pub corpus_links: usize,
    pub fields_per_note: usize,
    pub cold_checkpoint_open: Timing,
    pub warm_board: Timing,
    pub cold_board: Timing,
    pub warm_ranked_board: Timing,
    pub cold_ranked_board: Timing,
    pub neighborhood: Timing,
    pub replayed_tail_notes: usize,
    pub tail_replay_ns: u64,
    pub lagged_batch_notes: usize,
    pub ryow_frames: usize,
    pub stale_frames: usize,
    pub rebuild_ns: u64,
    pub max_rebuild_read_ns: u64,
    pub rebuild_read_transactions: u64,
    pub failed_rebuild_reads: u64,
    pub rebuild_sqlite_busy: u64,
    pub identical_rebuild: bool,
    pub projects: ProjectMeasurements,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectMeasurements {
    pub single_note: CountProfile,
    pub full_subtree: CountProfile,
    pub exact_grant: CountProfile,
    pub single_lookup: ReadWork,
    pub traversal_control: ReadWork,
    pub ordinary_move: StructuralChange,
    pub mark_project: StructuralChange,
    pub project_move: StructuralChange,
    pub non_structural_refreshed_folders: usize,
    pub seeded_documents: usize,
    pub tantivy_additions: usize,
    pub unqualified_move_rewrites: usize,
    pub candidate_move_rewrites: usize,
    pub control_tantivy_additions: usize,
    pub control_link_rewrites: usize,
    pub control_candidate_rewrites: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StructuralChange {
    pub command_ns: u64,
    pub projected_after_commit_ns: u64,
    pub refreshed_folders: usize,
    pub refresh_paths_ns: u64,
    pub updated_folder_paths: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CountProfile {
    pub notes: usize,
    pub aggregate: ReadWork,
    pub dictionary: ReadWork,
    pub total_time: Timing,
    pub aggregate_time: Timing,
    pub dictionary_time: Timing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Backend {
    Sqlite,
    Postgres,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Microprofile {
    pub scope: String,
    pub indexed_notes: usize,
    pub hydration_table_rows: usize,
    pub checkpoint_bytes: u64,
    pub cold_checkpoint_open: Timing,
    pub warm_board: Timing,
    pub l0_sequential_edit: Timing,
    pub high_cardinality_tag_probe: Timing,
    pub fence: [FenceSample; 4],
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FenceSample {
    pub phase: FencePhase,
    pub private_steady_bytes: u64,
    pub private_peak_bytes: u64,
    pub shared_file_bytes: u64,
    pub shared_overlay_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FencePhase {
    Hydrated,
    Lagged,
    Compacted,
    Evicted,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Timing {
    pub samples: usize,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
}

impl Timing {
    pub fn from_samples(mut observations_ns: Vec<u64>) -> Self {
        assert!(!observations_ns.is_empty(), "empty duration sample");
        observations_ns.sort_unstable();
        let quantile =
            |percent: usize| observations_ns[(percent * observations_ns.len()).div_ceil(100) - 1];
        Self {
            samples: observations_ns.len(),
            p50_ns: quantile(50),
            p95_ns: quantile(95),
            p99_ns: quantile(99),
        }
    }

    fn valid(&self) -> bool {
        self.samples >= MINIMUM_SAMPLES
            && self.p50_ns > 0
            && self.p50_ns <= self.p95_ns
            && self.p95_ns <= self.p99_ns
    }

    fn check(
        &self,
        name: &str,
        p95_limit_ns: u64,
        p99_limit_ns: u64,
        inclusive: bool,
        failures: &mut Vec<String>,
    ) {
        if !self.valid() {
            failures.push(format!(
                "{name} has malformed or insufficient samples: {self:?}"
            ));
        }
        if self.p95_ns > p95_limit_ns || (!inclusive && self.p95_ns == p95_limit_ns) {
            let inequality = if inclusive { "<=" } else { "<" };
            failures.push(format!(
                "{name} p95 {} ns must be {inequality} {p95_limit_ns} ns",
                self.p95_ns
            ));
        }
        if self.p99_ns > p99_limit_ns {
            failures.push(format!(
                "{name} p99 {} ns must be <= {p99_limit_ns} ns",
                self.p99_ns
            ));
        }
    }
}

fn expect(condition: bool, failures: &mut Vec<String>, reason: String) {
    if !condition {
        failures.push(reason);
    }
}

impl ProjectionReport {
    pub fn failures(&self, expected_git: (&str, &str, &str)) -> Vec<String> {
        let mut failures = Vec::new();
        let env = &self.environment;
        let actual_git = (
            env.head_commit.as_str(),
            env.head_tree.as_str(),
            env.source_tree.as_str(),
        );
        expect(
            self.version == REPORT_VERSION
                && expected_git == actual_git
                && is_git_id(actual_git.0)
                && is_git_id(actual_git.1)
                && is_git_id(actual_git.2),
            &mut failures,
            format!(
                "report is for {actual_git:?}; expected {expected_git:?} and schema {REPORT_VERSION}"
            ),
        );
        expect(
            env.rust_profile == "release"
                && env.allocator == "mimalloc"
                && !matches!(env.filesystem.as_str(), "" | "tmpfs" | "ramfs")
                && env.mount_point.starts_with('/')
                && !env.kernel_release.is_empty()
                && env.generated_at_unix_s > 0
                && env.postgres_unix_socket
                && env.postgres_version.starts_with("16.")
                && env.postgres_fsync
                && env.postgres_synchronous_commit,
            &mut failures,
            "release environment, on-disk filesystem and PostgreSQL 16 Unix socket are required"
                .into(),
        );
        expect(
            env.cpu_max.validates(&env.caller_cpu_max, valid_cpu_limit),
            &mut failures,
            "invalid cpu.max measurement or caller fallback".into(),
        );
        expect(
            env.memory_max
                .validates(&env.caller_memory_max, valid_cgroup_amount),
            &mut failures,
            "invalid memory.max measurement or caller fallback".into(),
        );
        expect(
            self.process_vm_hwm_bytes > 0,
            &mut failures,
            "report must record positive process VmHWM bytes".into(),
        );
        let [sqlite, postgres] = &self.backends;
        expect(
            sqlite.backend == Backend::Sqlite && postgres.backend == Backend::Postgres,
            &mut failures,
            "report must contain SQLite and PostgreSQL profiles in order".into(),
        );
        for profile in &self.backends {
            profile.check(&mut failures);
        }
        self.microprofile.check(&mut failures);
        failures
    }
}

fn valid_cgroup_amount(value: &str) -> bool {
    value == "max" || value.parse::<u64>().is_ok_and(|amount| amount > 0)
}

fn valid_cpu_limit(value: &str) -> bool {
    let mut fields = value.split_whitespace();
    let (Some(quota), Some(period), None) = (fields.next(), fields.next(), fields.next()) else {
        return false;
    };
    valid_cgroup_amount(quota) && period.parse::<u64>().is_ok_and(|amount| amount > 0)
}

fn is_git_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

impl BackendMeasurements {
    fn check(&self, failures: &mut Vec<String>) {
        let label = match self.backend {
            Backend::Sqlite => "SQLite",
            Backend::Postgres => "PostgreSQL",
        };
        let cohort = self.corpus_notes == CORPUS_NOTES
            && self.corpus_links == CORPUS_NOTES * LINKS_PER_NOTE
            && self.fields_per_note == FIELDS_PER_NOTE;
        expect(
            cohort,
            failures,
            format!("{label} measured the wrong corpus"),
        );
        for (operation, timing, limit, p99_limit, inclusive) in [
            (
                "cold checkpoint open",
                &self.cold_checkpoint_open,
                5 * MS,
                15 * MS,
                false,
            ),
            ("warm board", &self.warm_board, 5 * MS, 15 * MS, false),
            ("cold board", &self.cold_board, 15 * MS, 45 * MS, true),
            (
                "warm rank-materialized board",
                &self.warm_ranked_board,
                5 * MS,
                15 * MS,
                false,
            ),
            (
                "cold rank-materialized board",
                &self.cold_ranked_board,
                15 * MS,
                45 * MS,
                true,
            ),
            (
                "two-hop neighborhood",
                &self.neighborhood,
                MS,
                3 * MS,
                false,
            ),
        ] {
            timing.check(
                &format!("{label} {operation}"),
                limit,
                p99_limit,
                inclusive,
                failures,
            );
        }
        expect(
            self.replayed_tail_notes == TAIL_NOTES && (1..65 * MS).contains(&self.tail_replay_ns),
            failures,
            format!(
                "{label} durable tail replay: {} edits in {} ns",
                self.replayed_tail_notes, self.tail_replay_ns
            ),
        );
        expect(
            self.lagged_batch_notes == LAGGED_BATCH_NOTES
                && self.ryow_frames > 0
                && self.stale_frames == 0,
            failures,
            format!(
                "{label} board race: {} import notes, {} stale frames out of {}",
                self.lagged_batch_notes, self.stale_frames, self.ryow_frames
            ),
        );
        expect(
            (1..=120_000 * MS).contains(&self.rebuild_ns)
                && (1..250 * MS).contains(&self.max_rebuild_read_ns)
                && self.rebuild_read_transactions > 0
                && self.failed_rebuild_reads == 0
                && self.rebuild_sqlite_busy == 0
                && self.identical_rebuild,
            failures,
            format!(
                "{label} rebuild: {} ns elapsed (budget <= 120s), {} ns maximum read, {}/{} failed reads, {} busy, equivalent={}",
                self.rebuild_ns,
                self.max_rebuild_read_ns,
                self.failed_rebuild_reads,
                self.rebuild_read_transactions,
                self.rebuild_sqlite_busy,
                self.identical_rebuild
            ),
        );
        self.projects.check(label, failures);
    }
}

// Only work/other (residues 5 and 6) belongs to work under an exact grant.
pub(crate) fn direct_notes(notes: usize) -> usize {
    (0..notes).filter(|n| n % 7 >= 5).count()
}

impl ProjectMeasurements {
    fn check(&self, label: &str, failures: &mut Vec<String>) {
        for (profile, expected) in [
            (&self.single_note, 1),
            (&self.full_subtree, CORPUS_NOTES),
            (&self.exact_grant, direct_notes(CORPUS_NOTES)),
        ] {
            expect(
                profile.notes == expected
                    && profile.total_time.valid()
                    && profile.aggregate_time.valid()
                    && profile.dictionary_time.valid()
                    && profile.aggregate.bitmap_lookups > 0
                    && profile.dictionary.bitmap_lookups > 0
                    && profile.aggregate.class_intersections == DocClass::all().len()
                    && profile.dictionary.class_intersections == 0
                    && profile.aggregate.selects == self.single_lookup.selects
                    && profile.aggregate.rows == self.single_lookup.rows
                    && profile.dictionary.selects == 0
                    && profile.dictionary.rows == 0,
                failures,
                format!("{label} project count for {expected} notes: {profile:?}"),
            );
        }
        expect(
            self.single_lookup.selects > 0
                && self.single_lookup.rows > 0
                && self.traversal_control.selects > self.single_lookup.selects
                && self.traversal_control.rows > self.single_lookup.rows
                && self.single_note.aggregate == self.full_subtree.aggregate,
            failures,
            format!("{label} project count failed the single-lookup comparison"),
        );
        for (change, paths) in [
            (&self.ordinary_move, 4),
            (&self.mark_project, 0),
            (&self.project_move, 4),
        ] {
            expect(
                change.updated_folder_paths == paths
                    && change.command_ns > 0
                    && change.refreshed_folders == 4
                    && change.refreshed_folders < CORPUS_FOLDERS
                    && change.refresh_paths_ns > 0
                    && change.projected_after_commit_ns > 0,
                failures,
                format!("{label} expected {paths} changed folder paths: {change:?}"),
            );
        }
        expect(
            self.non_structural_refreshed_folders == 0,
            failures,
            format!(
                "{label} non-structural archive toggle refreshed {} folders (expected 0)",
                self.non_structural_refreshed_folders
            ),
        );
        expect(
            self.seeded_documents >= CORPUS_NOTES
                && self.tantivy_additions == 0
                && self.unqualified_move_rewrites == 0
                && self.candidate_move_rewrites == 0
                && self.control_tantivy_additions > 0
                && self.control_link_rewrites > 0
                && self.control_candidate_rewrites > 0,
            failures,
            format!("{label} folder changes or text control failed write checks: {self:?}"),
        );
    }
}

impl Microprofile {
    fn check(&self, failures: &mut Vec<String>) {
        expect(
            self.scope == MICROPROFILE_SCOPE && self.hydration_table_rows == 50,
            failures,
            format!(
                "million-note microprofile metadata mismatch: scope={}, hydration_table_rows={}",
                self.scope, self.hydration_table_rows
            ),
        );
        expect(
            self.indexed_notes == MICROPROFILE_NOTES
                && (120 * MIB..=180 * MIB).contains(&self.checkpoint_bytes),
            failures,
            format!(
                "million-note checkpoint: {} notes, {} bytes (expected 120–180 MiB)",
                self.indexed_notes, self.checkpoint_bytes
            ),
        );
        self.cold_checkpoint_open.check(
            "million-note cold checkpoint open",
            500 * MS,
            1_000 * MS,
            true,
            failures,
        );
        self.warm_board
            .check("million-note warm board", 5 * MS, 15 * MS, false, failures);
        self.l0_sequential_edit.check(
            "sequential CoW L0 single-note edit",
            5 * MS,
            15 * MS,
            false,
            failures,
        );
        self.high_cardinality_tag_probe.check(
            "high-cardinality tag bucket probe",
            5 * MS,
            15 * MS,
            false,
            failures,
        );
        for (phase, sample) in [
            FencePhase::Hydrated,
            FencePhase::Lagged,
            FencePhase::Compacted,
            FencePhase::Evicted,
        ]
        .into_iter()
        .zip(&self.fence)
        {
            expect(
                sample.phase == phase
                    && (1..=8 * MIB).contains(&sample.private_steady_bytes)
                    && sample.private_peak_bytes >= sample.private_steady_bytes,
                failures,
                format!(
                    "million-note fence {phase:?}: invalid or over-budget private usage {sample:?}"
                ),
            );
        }
    }
}
