use fitness_gates::unsafe_quarantine::{AuditedLeaf, CrateQuarantine, verify_crate_quarantine};
use std::{fs, path::Path};

#[test]
fn vault_unsafe_operations_are_confined_to_audited_filesystem_leaves() {
    let crate_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../notarium-vault");
    verify_crate_quarantine(&CrateQuarantine {
        crate_dir: &crate_root,
        leaves: &[
            AuditedLeaf {
                path: "src/filesystem/unix.rs",
                exact_unsafe_tokens: Some(9),
                exact_safety_comments: Some(9),
                require_mmap_options: false,
                forbid_map_mut: true,
                required_token_pairs: &[["allow", "unsafe_code"]],
            },
            AuditedLeaf {
                path: "src/filesystem/windows.rs",
                exact_unsafe_tokens: Some(22),
                exact_safety_comments: Some(21),
                require_mmap_options: false,
                forbid_map_mut: true,
                required_token_pairs: &[["allow", "unsafe_code"]],
            },
        ],
        allowed_external_test_paths: &[],
    });

    // Every safe top-level module in notarium-vault must forbid unsafe overrides explicitly.
    assert_modules_forbid_unsafe(
        &crate_root.join("src/lib.rs"),
        "notarium-vault/src/lib.rs",
        &[
            "carrier",
            "journal",
            "materials",
            "paths",
            "publication",
            "sidecar",
            "sync",
            "watch",
        ],
    );

    assert_modules_forbid_unsafe(
        &crate_root.join("src/filesystem.rs"),
        "notarium-vault/src/filesystem.rs",
        &["recovery", "roots", "tests"],
    );

    for crate_entry in [
        "tests/vault_sync.rs",
        "tests/sidecar_process.rs",
        "examples/sidecar_fixture.rs",
    ] {
        let source = fs::read_to_string(crate_root.join(crate_entry))
            .unwrap_or_else(|err| panic!("read notarium-vault/{crate_entry}: {err}"));
        assert!(
            source
                .lines()
                .take(10)
                .any(|line| line.trim() == "#![forbid(unsafe_code)]"),
            "notarium-vault/{crate_entry} must declare #![forbid(unsafe_code)]"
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
                trimmed == format!("mod {module};")
                    || trimmed == format!("pub mod {module};")
                    || trimmed == format!("pub(crate) mod {module};")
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
