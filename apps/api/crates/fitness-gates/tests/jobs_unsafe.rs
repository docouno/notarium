use fitness_gates::unsafe_quarantine::{AuditedLeaf, CrateQuarantine, verify_crate_quarantine};
use std::{fs, path::Path};

#[test]
fn jobs_unsafe_operations_are_confined_to_audited_sqlite_vfs_leaf() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../notarium-jobs");
    verify_crate_quarantine(&CrateQuarantine {
        crate_dir: &crate_root,
        leaves: &[AuditedLeaf {
            path: "src/sqlite_range.rs",
            exact_unsafe_tokens: Some(35),
            exact_safety_comments: Some(17),
            require_mmap_options: false,
            forbid_map_mut: true,
            required_token_pairs: &[["allow", "unsafe_code"]],
        }],
        allowed_external_test_paths: &[],
    });

    // Every safe top-level module in notarium-jobs must forbid unsafe overrides explicitly.
    assert_modules_forbid_unsafe(
        &crate_root.join("src/lib.rs"),
        "notarium-jobs/src/lib.rs",
        &[
            "archive_jobs",
            "artifacts",
            "backup",
            "backup_format",
            "db_integrity",
            "download",
            "export",
            "fsck",
            "import",
            "maintenance",
            "range_source",
            "request_deadline",
            "restore",
            "sqlite_process",
            "worker",
            "zip_layout",
        ],
    );

    // Integration test binaries must also forbid unsafe code at the crate root.
    for test_root in ["tests/archive_jobs.rs", "tests/maintenance.rs"] {
        let source = fs::read_to_string(crate_root.join(test_root))
            .unwrap_or_else(|err| panic!("read notarium-jobs/{test_root}: {err}"));
        assert!(
            source
                .lines()
                .take(10)
                .any(|line| line.trim() == "#![forbid(unsafe_code)]"),
            "notarium-jobs/{test_root} must declare #![forbid(unsafe_code)]"
        );
    }
}

fn assert_modules_forbid_unsafe(path: &Path, label: &str, modules: &[&str]) {
    let source = fs::read_to_string(path).unwrap_or_else(|err| panic!("read {label}: {err}"));
    let lines: Vec<&str> = source.lines().collect();
    for module in modules {
        let decl_indices: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                let trimmed = line.trim();
                trimmed == format!("mod {module};") || trimmed == format!("pub mod {module};")
            })
            .map(|(index, _)| index)
            .collect();
        assert!(
            !decl_indices.is_empty(),
            "{label} missing module declaration `{module}`"
        );
        for index in decl_indices {
            assert!(
                index > 0 && lines[index - 1].trim() == "#[forbid(unsafe_code)]",
                "{label} must mark module `{module}` (line {}) with #[forbid(unsafe_code)]",
                index + 1
            );
        }
    }
}
