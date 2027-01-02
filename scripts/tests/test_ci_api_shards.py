import copy
import importlib.util
import json
import os
from pathlib import Path, PurePosixPath
import shlex
import stat
import subprocess
import tempfile
import tomllib
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/ci-api-shards.py"
MANIFEST = ROOT / "scripts/ci-api-shards.json"


def load_module():
    spec = importlib.util.spec_from_file_location("ci_api_shards", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SHARDS = load_module()


def make_executable(path: Path, content: str) -> Path:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


class ShardManifestTests(unittest.TestCase):
    def setUp(self):
        self.members = SHARDS.read_members(ROOT)
        self.manifest = json.loads(
            MANIFEST.read_text(encoding="utf-8"),
            object_pairs_hook=SHARDS.unique_object,
        )

    def test_repo_manifest_is_valid_six_shard_cover(self):
        SHARDS.validate_manifest(self.manifest, self.members)
        ids = [shard["id"] for shard in self.manifest["shards"]]
        self.assertEqual(
            ids,
            ["control", "canonical", "projections", "engine", "platform", "fitness"],
        )

    def test_derived_test_support_features_match_workspace_manifests(self):
        derived = SHARDS.read_test_support_features(ROOT, self.members)
        declared = []
        api_root = ROOT / "apps/api"
        workspace = tomllib.loads((api_root / "Cargo.toml").read_text(encoding="utf-8"))
        for rel in workspace["workspace"]["members"]:
            crate = tomllib.loads((api_root / rel / "Cargo.toml").read_text(encoding="utf-8"))
            if "test-support" in crate.get("features", {}):
                declared.append(f"{crate['package']['name']}/test-support")
        self.assertEqual(list(derived), sorted(declared))
        self.assertTrue(derived)

    def test_read_test_support_features_tracks_only_dev_dependency_activations(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            api = root / "apps/api"
            (api / "crates/a").mkdir(parents=True)
            (api / "crates/b").mkdir(parents=True)
            (api / "crates/c").mkdir(parents=True)
            (api / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/a", "crates/b", "crates/c"]\n',
                encoding="utf-8",
            )
            # Declared in [features] AND activated in [dev-dependencies]
            (api / "crates/a/Cargo.toml").write_text(
                '[package]\nname = "crate-a"\n'
                '[features]\ntest-support = []\n'
                '[dev-dependencies]\ncrate-a = { path = ".", features = ["test-support"] }\n',
                encoding="utf-8",
            )
            # Declared in [features] AND activated via renamed target dev-dependency
            (api / "crates/b/Cargo.toml").write_text(
                '[package]\nname = "crate-b"\n'
                '[features]\ntest-support = []\n'
                '[target.\'cfg(unix)\'.dev-dependencies]\n'
                'b_alias = { package = "crate-b", path = ".", features = ["test-support"] }\n',
                encoding="utf-8",
            )
            # Declared in [features] ONLY (never activated in [dev-dependencies]): must NOT be included
            (api / "crates/c/Cargo.toml").write_text(
                '[package]\nname = "crate-c"\n'
                '[features]\ntest-support = []\n',
                encoding="utf-8",
            )
            members = SHARDS.read_members(root)
            self.assertEqual(
                SHARDS.read_test_support_features(root, members),
                ("crate-a/test-support", "crate-b/test-support"),
            )

            # Activating undeclared test-support fails closed
            (api / "crates/c/Cargo.toml").write_text(
                '[package]\nname = "crate-c"\n'
                '[dev-dependencies]\ncrate-c = { path = ".", features = ["test-support"] }\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, r"undeclared crate-c/test-support"):
                SHARDS.read_test_support_features(root, members)

    def test_read_members_handles_symlink_root_and_rejects_invalid_workspaces(self):
        with tempfile.TemporaryDirectory() as tmp:
            real_root = Path(tmp) / "real"
            link_root = Path(tmp) / "link"
            (real_root / "apps/api/crates/ok").mkdir(parents=True)
            (real_root / "apps/api/Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/ok"]\n',
                encoding="utf-8",
            )
            (real_root / "apps/api/crates/ok/Cargo.toml").write_text(
                '[package]\nname = "ok-crate"\n',
                encoding="utf-8",
            )
            link_root.symlink_to(real_root)
            members = SHARDS.read_members(link_root)
            self.assertEqual(
                members,
                {"ok-crate": PurePosixPath("/workspace/apps/api/crates/ok/Cargo.toml")},
            )

            # Member escaping apps/api
            outside = real_root / "outside"
            outside.mkdir()
            (outside / "Cargo.toml").write_text('[package]\nname = "escape"\n', encoding="utf-8")
            (real_root / "apps/api/Cargo.toml").write_text(
                '[workspace]\nmembers = ["../../outside"]\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, r"escapes apps/api"):
                SHARDS.read_members(real_root)

            # Duplicate package name
            (real_root / "apps/api/crates/ok2").mkdir(parents=True)
            (real_root / "apps/api/crates/ok2/Cargo.toml").write_text(
                '[package]\nname = "ok-crate"\n',
                encoding="utf-8",
            )
            (real_root / "apps/api/Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/ok", "crates/ok2"]\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, r"duplicate workspace package"):
                SHARDS.read_members(real_root)

            # Empty members list
            (real_root / "apps/api/Cargo.toml").write_text(
                "[workspace]\nmembers = []\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, r"no Cargo workspace members"):
                SHARDS.read_members(real_root)

            # Invalid package name
            (real_root / "apps/api/crates/ok2/Cargo.toml").write_text(
                '[package]\nname = "-bad-name"\n',
                encoding="utf-8",
            )
            (real_root / "apps/api/Cargo.toml").write_text(
                '[workspace]\nmembers = ["crates/ok2"]\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, r"invalid package name"):
                SHARDS.read_members(real_root)

    def test_unique_object_rejects_duplicate_json_keys(self):
        with self.assertRaisesRegex(ValueError, r"repeated JSON field: id"):
            json.loads('{"id": "a", "id": "b"}', object_pairs_hook=SHARDS.unique_object)

    def test_rejects_invalid_manifests(self):
        cases = []

        missing_crate = copy.deepcopy(self.manifest)
        missing_crate["shards"][4]["crates"].remove("notarium-migrate")
        cases.append(("missing crate", missing_crate, r"unassigned packages"))

        duplicate_crate = copy.deepcopy(self.manifest)
        duplicate_crate["shards"][0]["crates"].append("notarium-canonical")
        cases.append(("duplicate crate", duplicate_crate, r"assigned more than once"))

        unknown_crate = copy.deepcopy(self.manifest)
        unknown_crate["shards"][0]["crates"].append("notarium-ghost")
        cases.append(("unknown crate", unknown_crate, r"unknown workspace package"))

        empty_crates = copy.deepcopy(self.manifest)
        empty_crates["shards"][0]["crates"] = []
        cases.append(("empty crates", empty_crates, r"has no crates"))

        empty_shards = copy.deepcopy(self.manifest)
        empty_shards["shards"] = []
        cases.append(("empty shards", empty_shards, r"at least one shard"))

        fitness_no_build = copy.deepcopy(self.manifest)
        fitness_no_build["shards"][5]["needs_build_api"] = False
        cases.append(("fitness without build-api", fitness_no_build, r"requires build-api"))

        zero_cache_writers = copy.deepcopy(self.manifest)
        zero_cache_writers["shards"][1]["saves_fixture_cache"] = False
        cases.append(("zero fixture cache writers", zero_cache_writers, r"saves_fixture_cache"))

        two_cache_writers = copy.deepcopy(self.manifest)
        two_cache_writers["shards"][0]["saves_fixture_cache"] = True
        cases.append(("two fixture cache writers", two_cache_writers, r"saves_fixture_cache"))

        zero_doc_runners = copy.deepcopy(self.manifest)
        zero_doc_runners["shards"][5]["runs_doc_tests"] = False
        cases.append(("zero doc test runners", zero_doc_runners, r"runs_doc_tests"))

        two_doc_runners = copy.deepcopy(self.manifest)
        two_doc_runners["shards"][4]["runs_doc_tests"] = True
        cases.append(("two doc test runners", two_doc_runners, r"runs_doc_tests"))

        bad_id = copy.deepcopy(self.manifest)
        bad_id["shards"][0]["id"] = "../control"
        cases.append(("invalid shard id", bad_id, r"invalid shard id"))

        duplicate_id = copy.deepcopy(self.manifest)
        duplicate_id["shards"][0]["id"] = "fitness"
        cases.append(("duplicate shard id", duplicate_id, r"duplicate shard id"))

        bad_schema = copy.deepcopy(self.manifest)
        bad_schema["schema_version"] = 2
        cases.append(("unsupported schema version", bad_schema, r"schema_version"))

        bool_schema = copy.deepcopy(self.manifest)
        bool_schema["schema_version"] = True
        cases.append(("boolean schema version", bool_schema, r"schema_version"))

        int_flag = copy.deepcopy(self.manifest)
        int_flag["shards"][5]["runs_doc_tests"] = 1
        cases.append(("integer boolean flag", int_flag, r"must be a boolean"))

        str_flag = copy.deepcopy(self.manifest)
        str_flag["shards"][5]["needs_build_api"] = "true"
        cases.append(("string boolean flag", str_flag, r"must be a boolean"))

        missing_anchor = copy.deepcopy(self.manifest)
        missing_anchor["feature_anchor_crates"] = ["notarium-core"]
        cases.append(("missing notarium-bin anchor", missing_anchor, r"notarium-bin must be"))

        unknown_anchor = copy.deepcopy(self.manifest)
        unknown_anchor["feature_anchor_crates"] = ["notarium-bin", "notarium-ghost"]
        cases.append(("unknown feature anchor", unknown_anchor, r"must name workspace packages"))

        duplicate_anchor = copy.deepcopy(self.manifest)
        duplicate_anchor["feature_anchor_crates"] = ["notarium-bin", "notarium-bin"]
        cases.append(("duplicate feature anchor", duplicate_anchor, r"duplicate feature anchor"))

        extra_top_field = copy.deepcopy(self.manifest)
        extra_top_field["unexpected"] = True
        cases.append(("extra top-level field", extra_top_field, r"unexpected fields in shard manifest"))

        extra_shard_field = copy.deepcopy(self.manifest)
        extra_shard_field["shards"][0]["extra"] = 1
        cases.append(("extra shard field", extra_shard_field, r"unexpected fields in shard"))

        for label, invalid, pattern in cases:
            with self.subTest(label=label):
                with self.assertRaisesRegex(ValueError, pattern):
                    SHARDS.validate_manifest(invalid, self.members)


class SelectBinariesTests(unittest.TestCase):
    def setUp(self):
        self.selected = {
            "pkg-a": PurePosixPath("/workspace/apps/api/crates/a/Cargo.toml"),
            "pkg-b": PurePosixPath("/workspace/apps/api/crates/b/Cargo.toml"),
        }

    def ndjson(self, *events: dict) -> str:
        return "\n".join(json.dumps(event) for event in events) + "\n"

    def artifact(
        self,
        package_id: str,
        manifest_path: str,
        executable: str | None,
        *,
        is_test: bool = True,
    ) -> dict:
        return {
            "reason": "compiler-artifact",
            "package_id": package_id,
            "manifest_path": manifest_path,
            "profile": {"test": is_test},
            "executable": executable,
        }

    def test_selects_matching_test_binaries_and_filters_anchor_and_linked_paths(self):
        events = self.ndjson(
            {
                "reason": "build-script-executed",
                "linked_paths": [
                    "native=/workspace/apps/api/target/debug/build/foo/out",
                    "all=/workspace/apps/api/target/debug/deps",
                    "native=/usr/lib/x86_64-linux-gnu",
                    "native=/workspace/apps/api/target/debug/../release",
                ],
            },
            # Anchor crate binary must be ignored when not in selected
            self.artifact(
                "pkg-anchor",
                "/workspace/apps/api/crates/notarium-bin/Cargo.toml",
                "/workspace/apps/api/target/debug/deps/notarium_bin-111",
            ),
            # Non-test binary and library (executable=None) must be ignored
            self.artifact(
                "pkg-a",
                "/workspace/apps/api/crates/a/Cargo.toml",
                "/workspace/apps/api/target/debug/a-bin",
                is_test=False,
            ),
            self.artifact(
                "pkg-a",
                "/workspace/apps/api/crates/a/Cargo.toml",
                None,
                is_test=True,
            ),
            # Selected test binaries (including a duplicate event to check dedup)
            self.artifact(
                "pkg-a",
                "/workspace/apps/api/crates/a/Cargo.toml",
                "/workspace/apps/api/target/debug/deps/a_lib-111",
            ),
            self.artifact(
                "pkg-a",
                "/workspace/apps/api/crates/a/Cargo.toml",
                "/workspace/apps/api/target/debug/deps/a_lib-111",
            ),
            self.artifact(
                "pkg-b",
                "/workspace/apps/api/crates/b/Cargo.toml",
                "/workspace/apps/api/target/debug/deps/b_it-222",
            ),
            {"reason": "build-finished", "success": True},
        )
        tests, linked_dirs = SHARDS.select_binaries(events, self.selected)
        self.assertEqual(
            list(tests.keys()),
            [
                ("/workspace/apps/api/crates/a", "/workspace/apps/api/target/debug/deps/a_lib-111"),
                ("/workspace/apps/api/crates/b", "/workspace/apps/api/target/debug/deps/b_it-222"),
            ],
        )
        self.assertEqual(
            linked_dirs,
            [
                "/workspace/apps/api/target/debug/build/foo/out",
                "/workspace/apps/api/target/debug/deps",
            ],
        )

    def test_rejects_incomplete_or_tampered_cargo_events(self):
        ok_a = self.artifact(
            "pkg-a",
            "/workspace/apps/api/crates/a/Cargo.toml",
            "/workspace/apps/api/target/debug/deps/a-1",
        )
        ok_b = self.artifact(
            "pkg-b",
            "/workspace/apps/api/crates/b/Cargo.toml",
            "/workspace/apps/api/target/debug/deps/b-1",
        )
        done = {"reason": "build-finished", "success": True}

        cases = [
            ("missing build-finished", self.ndjson(ok_a, ok_b), r"did not finish"),
            (
                "failed build-finished",
                self.ndjson(ok_a, ok_b, {"reason": "build-finished", "success": False}),
                r"did not finish",
            ),
            ("duplicate build-finished", self.ndjson(ok_a, ok_b, done, done), r"did not finish"),
            ("missing selected crate binary", self.ndjson(ok_a, done), r"no test executables reported"),
            (
                "unexpected manifest path",
                self.ndjson(
                    self.artifact(
                        "pkg-a",
                        "/workspace/apps/api/crates/other/Cargo.toml",
                        "/workspace/apps/api/target/debug/deps/a-1",
                    ),
                    ok_b,
                    done,
                ),
                r"unexpected manifest",
            ),
            (
                "executable outside debug",
                self.ndjson(
                    self.artifact(
                        "pkg-a",
                        "/workspace/apps/api/crates/a/Cargo.toml",
                        "/workspace/apps/api/target/release/deps/a-1",
                    ),
                    ok_b,
                    done,
                ),
                r"outside /workspace/apps/api/target/debug",
            ),
            (
                "executable equals debug dir",
                self.ndjson(
                    self.artifact(
                        "pkg-a",
                        "/workspace/apps/api/crates/a/Cargo.toml",
                        "/workspace/apps/api/target/debug",
                    ),
                    ok_b,
                    done,
                ),
                r"outside /workspace/apps/api/target/debug",
            ),
            (
                "executable traversal with dotdot",
                self.ndjson(
                    self.artifact(
                        "pkg-a",
                        "/workspace/apps/api/crates/a/Cargo.toml",
                        "/workspace/apps/api/target/debug/deps/../../evil",
                    ),
                    ok_b,
                    done,
                ),
                r"outside /workspace/apps/api/target/debug",
            ),
        ]
        for label, payload, pattern in cases:
            with self.subTest(label=label):
                with self.assertRaisesRegex(ValueError, pattern):
                    SHARDS.select_binaries(payload, self.selected)


class PublishPlanTests(unittest.TestCase):
    def test_publish_plan_writes_github_output_and_summary(self):
        manifest = json.loads(
            MANIFEST.read_text(encoding="utf-8"),
            object_pairs_hook=SHARDS.unique_object,
        )
        for run_code, reason in [
            (True, "Full checks are required outside pull requests."),
            (False, "Documentation-only PR. Public documentation checks ran in this job."),
        ]:
            with self.subTest(run_code=run_code):
                with tempfile.TemporaryDirectory() as tmp:
                    summary = Path(tmp) / "summary.md"
                    output = Path(tmp) / "output.txt"
                    env = {
                        "EVENT_NAME": "pull_request",
                        "PR_HEAD_SHA": "a" * 40,
                        "GITHUB_STEP_SUMMARY": str(summary),
                        "GITHUB_OUTPUT": str(output),
                    }
                    with (
                        mock.patch.dict(os.environ, env, clear=True),
                        mock.patch.object(SHARDS, "code_checks", return_value=(run_code, reason)),
                    ):
                        SHARDS.publish_plan(manifest)
                    self.assertEqual(summary.read_text(encoding="utf-8"), f"{reason}\n")
                    lines = dict(
                        line.split("=", 1)
                        for line in output.read_text(encoding="utf-8").splitlines()
                    )
                    self.assertEqual(lines["run_code"], str(run_code).lower())
                    matrix = json.loads(lines["shards_matrix"])
                    self.assertEqual(
                        matrix,
                        [
                            {"id": "control", "saves_fixture_cache": False},
                            {"id": "canonical", "saves_fixture_cache": True},
                            {"id": "projections", "saves_fixture_cache": False},
                            {"id": "engine", "saves_fixture_cache": False},
                            {"id": "platform", "saves_fixture_cache": False},
                            {"id": "fitness", "saves_fixture_cache": False},
                        ],
                    )


class RunTestsShellTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.bin_dir = self.root / "bin"
        self.bin_dir.mkdir()
        self.target_dir = self.root / "target"
        (self.target_dir / "debug/deps").mkdir(parents=True)
        self.sysroot_lib = self.root / "sysroot-lib"
        self.linked_dir = self.root / "linked-native"
        self.inherited_ld = self.root / "inherited-ld"
        self.work_dir = self.root / "crate_a"
        self.work_dir.mkdir()
        self.work_dir_b = self.root / "crate_b"
        self.work_dir_b.mkdir()
        self.exec_log = self.root / "executed.log"
        self.bin_events = self.root / "bin_events.tsv"
        self.cargo_events = self.root / "cargo_events.tsv"

        make_executable(
            self.bin_dir / "rustc",
            "#!/bin/sh\n"
            'if [ "${1:-}" = "--print" ] && [ "${2:-}" = "target-libdir" ]; then\n'
            f"  printf '%s\\n' {shlex.quote(str(self.sysroot_lib))}\n"
            "  exit 0\n"
            "fi\n"
            "exit 2\n",
        )

    def expected_ld_library_path(self, *, linked_paths: str, inherited_ld: str) -> str:
        parts = [
            f"{self.target_dir}/debug/deps",
            f"{self.target_dir}/debug",
            str(self.sysroot_lib),
        ]
        if linked_paths:
            parts.append(linked_paths)
        if inherited_ld:
            parts.append(inherited_ld)
        return ":".join(parts)

    def read_events(self, path: Path) -> list[dict[str, str]]:
        if not path.exists():
            return []
        records = []
        for line in path.read_text(encoding="utf-8").splitlines():
            name, phase, pwd, ld_path, color, args = line.split("\t", 5)
            records.append(
                {
                    "name": name,
                    "phase": phase,
                    "pwd": pwd,
                    "ld_library_path": ld_path,
                    "cargo_term_color": color,
                    "args": args,
                }
            )
        return records

    def write_mock_cargo(self, *, doc_output: str, run_rc: int = 0):
        make_executable(
            self.bin_dir / "cargo",
            "#!/bin/sh\n"
            "set -eu\n"
            f'printf "cargo\\trun\\t%s\\t%s\\t%s\\t%s\\n" "$PWD" "${{LD_LIBRARY_PATH:-}}" "${{CARGO_TERM_COLOR:-}}" "$*" >> {shlex.quote(str(self.cargo_events))}\n'
            f"printf '%s' {shlex.quote(doc_output)}\n"
            f"exit {run_rc}\n",
        )

    def write_mock_test_bin(
        self,
        name: str,
        *,
        listed: str,
        ignored: str = "",
        list_rc: int = 0,
        ignored_rc: int = 0,
        run_rc: int = 0,
    ) -> Path:
        return make_executable(
            self.target_dir / "debug/deps" / name,
            "#!/bin/sh\n"
            "set -eu\n"
            'case " $* " in\n'
            '  *" --ignored "*)\n'
            f'    printf "%s\\tignored\\t%s\\t%s\\t%s\\t%s\\n" {shlex.quote(name)} "$PWD" "${{LD_LIBRARY_PATH:-}}" "${{CARGO_TERM_COLOR:-}}" "$*" >> {shlex.quote(str(self.bin_events))}\n'
            f"    printf '%s' {shlex.quote(ignored)}\n"
            f"    exit {ignored_rc}\n"
            "    ;;\n"
            '  *" --list "*)\n'
            f'    printf "%s\\tlist\\t%s\\t%s\\t%s\\t%s\\n" {shlex.quote(name)} "$PWD" "${{LD_LIBRARY_PATH:-}}" "${{CARGO_TERM_COLOR:-}}" "$*" >> {shlex.quote(str(self.bin_events))}\n'
            f"    printf '%s' {shlex.quote(listed)}\n"
            f"    exit {list_rc}\n"
            "    ;;\n"
            "  *)\n"
            f'    printf "%s\\trun\\t%s\\t%s\\t%s\\t%s\\n" {shlex.quote(name)} "$PWD" "${{LD_LIBRARY_PATH:-}}" "${{CARGO_TERM_COLOR:-}}" "$*" >> {shlex.quote(str(self.bin_events))}\n'
            f'    printf "%s\\n" {shlex.quote(name)} >> {shlex.quote(str(self.exec_log))}\n'
            f"    exit {run_rc}\n"
            "    ;;\n"
            "esac\n",
        )

    def invoke_runner(
        self,
        run_doc_tests: bool | str,
        *args: str,
        linked_paths: str = "",
        inherited_ld: str = "",
    ):
        env = os.environ.copy()
        env["PATH"] = f"{self.bin_dir}:{env.get('PATH', '')}"
        env["CARGO_TARGET_DIR"] = str(self.target_dir)
        env.pop("CARGO_TERM_COLOR", None)
        if inherited_ld:
            env["LD_LIBRARY_PATH"] = inherited_ld
        else:
            env.pop("LD_LIBRARY_PATH", None)
        doc_flag = str(run_doc_tests).lower() if isinstance(run_doc_tests, bool) else run_doc_tests
        return subprocess.run(
            [
                "sh",
                "-eu",
                "-c",
                SHARDS.RUN_TESTS,
                "sh",
                doc_flag,
                linked_paths,
                *args,
            ],
            env=env,
            capture_output=True,
            text=True,
        )

    def test_valid_multibinary_shard_verifies_env_filtering_and_workdirs(self):
        self.write_mock_cargo(doc_output="")
        empty_exe = self.write_mock_test_bin(
            "suite_empty_lib",
            listed="running 0 tests\n\n0 tests, 0 benchmarks\n",
        )
        real_exe = self.write_mock_test_bin(
            "suite_real",
            listed="running 2 tests\nalpha: test\nbeta: test\ngamma: benchmark\n\n2 tests, 1 benchmark\n",
        )
        linked = str(self.linked_dir)
        inherited = str(self.inherited_ld)
        result = self.invoke_runner(
            False,
            str(self.work_dir_b),
            str(real_exe),
            str(self.work_dir),
            str(empty_exe),
            linked_paths=linked,
            inherited_ld=inherited,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Shard verified 2 non-ignored test cases (0 ignored)", result.stdout)
        self.assertEqual(
            self.exec_log.read_text(encoding="utf-8").splitlines(),
            ["suite_real", "suite_empty_lib"],
        )
        self.assertEqual(self.read_events(self.cargo_events), [])

        expected_ld = self.expected_ld_library_path(linked_paths=linked, inherited_ld=inherited)
        events = self.read_events(self.bin_events)
        self.assertEqual(len(events), 6)
        for event in events:
            self.assertEqual(event["ld_library_path"], expected_ld)
            self.assertEqual(event["cargo_term_color"], "never")
        list_events = [e for e in events if e["phase"] == "list"]
        ignored_events = [e for e in events if e["phase"] == "ignored"]
        run_events = [e for e in events if e["phase"] == "run"]
        self.assertEqual([e["args"] for e in list_events], ["--list --format=terse --color never"] * 2)
        self.assertEqual(
            [e["args"] for e in ignored_events],
            ["--list --ignored --format=terse --color never"] * 2,
        )
        self.assertEqual(
            [(e["name"], Path(e["pwd"]).resolve()) for e in run_events],
            [
                ("suite_real", self.work_dir_b.resolve()),
                ("suite_empty_lib", self.work_dir.resolve()),
            ],
        )

    def test_ld_library_path_omits_empty_segments_for_empty_linked_or_inherited(self):
        self.write_mock_cargo(doc_output="")
        exe = self.write_mock_test_bin("suite_ld", listed="alpha: test\n")
        for linked_paths, inherited_ld in [
            ("", ""),
            ("", str(self.inherited_ld)),
            (str(self.linked_dir), ""),
            (str(self.linked_dir), str(self.inherited_ld)),
        ]:
            with self.subTest(linked_paths=linked_paths, inherited_ld=inherited_ld):
                self.bin_events.unlink(missing_ok=True)
                self.exec_log.unlink(missing_ok=True)
                result = self.invoke_runner(
                    False,
                    str(self.work_dir),
                    str(exe),
                    linked_paths=linked_paths,
                    inherited_ld=inherited_ld,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                expected_ld = self.expected_ld_library_path(
                    linked_paths=linked_paths,
                    inherited_ld=inherited_ld,
                )
                events = self.read_events(self.bin_events)
                self.assertEqual([e["phase"] for e in events], ["list", "ignored", "run"])
                for event in events:
                    actual_ld = event["ld_library_path"]
                    self.assertEqual(actual_ld, expected_ld)
                    self.assertNotIn("::", actual_ld)
                    self.assertFalse(actual_ld.startswith(":"))
                    self.assertFalse(actual_ld.endswith(":"))
                    self.assertEqual(event["cargo_term_color"], "never")

    def test_rejects_ignored_test_in_second_binary_before_executing_first(self):
        self.write_mock_cargo(doc_output="")
        ok_exe = self.write_mock_test_bin("suite_ok", listed="alpha: test\n")
        ignored_exe = self.write_mock_test_bin(
            "suite_ignored",
            listed="beta: test\nskipped_case: test\n",
            ignored="skipped_case: test\n",
        )
        result = self.invoke_runner(
            False,
            str(self.work_dir),
            str(ok_exe),
            str(self.work_dir_b),
            str(ignored_exe),
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("skipped_case: test", result.stderr)
        self.assertFalse(self.exec_log.exists())

    def test_rejects_zero_shard_tests_before_execution(self):
        self.write_mock_cargo(doc_output="")
        exe = self.write_mock_test_bin(
            "suite_empty",
            listed="running 0 tests\nbench_only: benchmark\n",
        )
        result = self.invoke_runner(False, str(self.work_dir), str(exe))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("found no test cases", result.stderr)
        self.assertFalse(self.exec_log.exists())

    def test_rejects_empty_binary_list_before_doc_tests(self):
        self.write_mock_cargo(
            doc_output="test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
        )
        result = self.invoke_runner(True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("found no test cases", result.stderr)
        self.assertEqual(self.read_events(self.cargo_events), [])

    def test_propagates_list_and_ignored_command_failures_under_set_e(self):
        self.write_mock_cargo(doc_output="")
        broken_list = self.write_mock_test_bin("suite_broken_list", listed="", list_rc=42)
        result = self.invoke_runner(False, str(self.work_dir), str(broken_list))
        self.assertEqual(result.returncode, 42)
        self.assertFalse(self.exec_log.exists())

        broken_ignored = self.write_mock_test_bin(
            "suite_broken_ignored",
            listed="alpha: test\n",
            ignored="",
            list_rc=0,
            ignored_rc=45,
        )
        result = self.invoke_runner(False, str(self.work_dir), str(broken_ignored))
        self.assertEqual(result.returncode, 45)
        self.assertFalse(self.exec_log.exists())

    def test_propagates_binary_execution_failure_and_stops_before_second_binary(self):
        self.write_mock_cargo(doc_output="")
        failing_exe = self.write_mock_test_bin("suite_fail", listed="alpha: test\n", run_rc=29)
        second_exe = self.write_mock_test_bin("suite_after", listed="beta: test\n", run_rc=0)
        result = self.invoke_runner(
            False,
            str(self.work_dir),
            str(failing_exe),
            str(self.work_dir_b),
            str(second_exe),
        )
        self.assertEqual(result.returncode, 29)
        self.assertEqual(self.exec_log.read_text(encoding="utf-8").splitlines(), ["suite_fail"])

    def test_valid_doc_tests_run_once_outside_shard_ld_library_path_before_shard_binaries(self):
        self.write_mock_cargo(
            doc_output=(
                "running 1 test\n"
                "test crates/notarium-core/src/lib.rs - foo (line 1) ... ok\n\n"
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.05s\n\n"
                "running 2 tests\n"
                "test crates/notarium-http/src/lib.rs - bar (line 2) ... ok\n"
                "test crates/notarium-http/src/lib.rs - baz (line 3) ... ok\n\n"
                "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.13s\n\n"
                "running 0 tests\n"
                "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"
            )
        )
        exe = self.write_mock_test_bin("suite_fitness", listed="arch_case: test\n")
        linked = str(self.linked_dir)
        inherited = str(self.inherited_ld)
        result = self.invoke_runner(
            True,
            str(self.work_dir),
            str(exe),
            linked_paths=linked,
            inherited_ld=inherited,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Shard verified 1 non-ignored test cases (0 ignored)", result.stdout)
        self.assertIn("Verified and ran 3 workspace doc-tests (0 ignored)", result.stdout)
        self.assertEqual(self.exec_log.read_text(encoding="utf-8").splitlines(), ["suite_fitness"])

        cargo_events = self.read_events(self.cargo_events)
        self.assertEqual([e["phase"] for e in cargo_events], ["run"])
        self.assertEqual(
            cargo_events[0]["args"],
            "test --locked --offline --workspace --doc -- --color never",
        )
        # Cargo manages LD_LIBRARY_PATH itself; RUN_TESTS must not inject shard paths into it.
        self.assertEqual(cargo_events[0]["ld_library_path"], inherited)
        self.assertEqual(cargo_events[0]["cargo_term_color"], "never")

        expected_ld = self.expected_ld_library_path(linked_paths=linked, inherited_ld=inherited)
        for event in self.read_events(self.bin_events):
            self.assertEqual(event["ld_library_path"], expected_ld)

    def test_rejects_ignored_doc_test_before_running_shard_binaries(self):
        self.write_mock_cargo(
            doc_output=(
                "running 2 tests\n"
                "test crates/notarium-core/src/lib.rs - ok_doc (line 1) ... ok\n"
                "test crates/notarium-core/src/lib.rs - ignored_doc (line 9) ... ignored\n"
                "test result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.02s\n\n"
                "running 0 tests\n"
                "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"
            )
        )
        exe = self.write_mock_test_bin("suite_fitness", listed="arch_case: test\n")
        result = self.invoke_runner(True, str(self.work_dir), str(exe))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("contained 1 ignored test(s)", result.stderr)
        self.assertIn("ignored_doc", result.stdout)
        self.assertFalse(self.exec_log.exists())
        self.assertEqual([e["phase"] for e in self.read_events(self.cargo_events)], ["run"])

    def test_rejects_zero_or_missing_or_failed_doc_test_summaries_before_shard_binaries(self):
        exe = self.write_mock_test_bin("suite_fitness", listed="arch_case: test\n")
        cases = [
            (
                "zero passed",
                "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
                0,
                "executed no test cases",
            ),
            ("missing summary", "no test result line\n", 0, "valid passing summary"),
            (
                "mixed ok and failed summary with zero exit",
                "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
                "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n",
                0,
                "valid passing summary",
            ),
            (
                "ok summary with non-zero failed count",
                "test result: ok. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
                "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
                0,
                "valid passing summary",
            ),
        ]
        for label, output, rc, expected_stderr in cases:
            with self.subTest(label=label):
                self.cargo_events.unlink(missing_ok=True)
                self.exec_log.unlink(missing_ok=True)
                self.write_mock_cargo(doc_output=output, run_rc=rc)
                result = self.invoke_runner(True, str(self.work_dir), str(exe))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(expected_stderr, result.stderr)
                self.assertFalse(self.exec_log.exists())

    def test_propagates_doc_test_command_failure_and_prints_output_before_shard_binaries(self):
        exe = self.write_mock_test_bin("suite_fitness", listed="arch_case: test\n")
        self.write_mock_cargo(
            doc_output="test crates/notarium-core/src/lib.rs - broken ... FAILED\n",
            run_rc=101,
        )
        result = self.invoke_runner(True, str(self.work_dir), str(exe))
        self.assertEqual(result.returncode, 101)
        self.assertIn("broken ... FAILED", result.stdout)
        self.assertFalse(self.exec_log.exists())

    def test_rejects_odd_argument_count_and_invalid_run_doc_tests_flag(self):
        self.write_mock_cargo(doc_output="")
        result = self.invoke_runner(False, str(self.work_dir))
        self.assertEqual(result.returncode, 2)
        self.assertIn("argument pairs", result.stderr)

        for bad_flag in ["True", "yes", ""]:
            with self.subTest(flag=bad_flag):
                bad = self.invoke_runner(bad_flag, str(self.work_dir), str(self.work_dir / "fake"))
                self.assertEqual(bad.returncode, 2)
                self.assertIn("true or false", bad.stderr)


class CodeChecksPlanTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.repo = Path(scratch.name)
        self.git_env = {
            "PATH": os.environ.get("PATH", ""),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": "/dev/null",
        }
        self.git("init", "-b", "v1")
        self.write_and_commit({"README.md": "hello\n", "src/lib.rs": "pub fn f() {}\n"}, "base")

    def git(self, *args: str) -> str:
        return subprocess.check_output(
            [
                "git",
                "-c",
                "user.name=CI",
                "-c",
                "user.email=ci@example.invalid",
                "-c",
                "commit.gpgsign=false",
                *args,
            ],
            cwd=self.repo,
            env=self.git_env,
            stderr=subprocess.DEVNULL,
            text=True,
        ).strip()

    def check_code(self, event: str, pr_head: str):
        with mock.patch.dict(os.environ, self.git_env, clear=True):
            return SHARDS.code_checks(self.repo, event, pr_head)

    def write_and_commit(self, files: dict[str, str], message: str) -> str:
        for rel, body in files.items():
            path = self.repo / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(body, encoding="utf-8")
        self.git("add", "-A")
        self.git("commit", "-m", message)
        return self.git("rev-parse", "HEAD")

    def make_pr_merge(self, branch_name: str, mutate, *, allow_empty: bool = False) -> str:
        self.git("checkout", "-b", branch_name, "v1")
        mutate()
        self.git("add", "-A")
        commit_args = ["commit", "-m", f"change {branch_name}"]
        if allow_empty:
            commit_args.append("--allow-empty")
        self.git(*commit_args)
        pr_head = self.git("rev-parse", "HEAD")
        self.git("checkout", "v1")
        self.git("merge", "--no-ff", "--no-edit", branch_name)
        return pr_head

    def test_push_event_always_requires_code_checks(self):
        head = self.git("rev-parse", "HEAD")
        run_code, _ = self.check_code("push", head)
        self.assertTrue(run_code)

    def test_docs_only_two_parent_pr_skips_code_checks(self):
        def edit_docs():
            (self.repo / "docs").mkdir(exist_ok=True)
            (self.repo / "docs/guide.md").write_text("# Guide\n", encoding="utf-8")
            (self.repo / "README.md").write_text("updated\n", encoding="utf-8")
            (self.repo / "AGENTS.md").write_text("# Agents\n", encoding="utf-8")
            (self.repo / "LICENSE").write_text("AGPL-3.0\n", encoding="utf-8")

        pr_head = self.make_pr_merge("docs-only", edit_docs)
        run_code, _ = self.check_code("pull_request", pr_head)
        self.assertFalse(run_code)

    def test_code_change_pr_requires_code_checks(self):
        def edit_code():
            (self.repo / "src/lib.rs").write_text("pub fn g() {}\n", encoding="utf-8")

        pr_head = self.make_pr_merge("code-change", edit_code)
        run_code, _ = self.check_code("pull_request", pr_head)
        self.assertTrue(run_code)

    def test_move_from_code_to_docs_requires_code_checks(self):
        def move_code_to_docs():
            (self.repo / "docs").mkdir(exist_ok=True)
            self.git("mv", "src/lib.rs", "docs/lib.md")

        pr_head = self.make_pr_merge("mv-code-docs", move_code_to_docs)
        run_code, _ = self.check_code("pull_request", pr_head)
        self.assertTrue(run_code)

    def test_empty_two_parent_merge_requires_code_checks(self):
        pr_head = self.make_pr_merge("empty-pr", lambda: None, allow_empty=True)
        run_code, _ = self.check_code("pull_request", pr_head)
        self.assertTrue(run_code)

    def test_doc_prefix_lookalikes_require_code_checks(self):
        for branch, rel_path in [
            ("docs-extra-prefix", "docs-extra/guide.md"),
            ("readme-bak-suffix", "README.md.bak"),
        ]:
            with self.subTest(path=rel_path):
                def write_lookalike():
                    target = self.repo / rel_path
                    target.parent.mkdir(parents=True, exist_ok=True)
                    target.write_text("not in allowlist\n", encoding="utf-8")

                pr_head = self.make_pr_merge(branch, write_lookalike)
                run_code, _ = self.check_code("pull_request", pr_head)
                self.assertTrue(run_code)

    def test_three_parent_octopus_merge_requires_code_checks(self):
        self.git("checkout", "-b", "branch-a", "v1")
        self.write_and_commit({"docs/a.md": "a\n"}, "doc a")
        pr_head = self.git("rev-parse", "HEAD")

        self.git("checkout", "-b", "branch-b", "v1")
        self.write_and_commit({"docs/b.md": "b\n"}, "doc b")

        self.git("checkout", "v1")
        self.git("merge", "--no-ff", "--no-edit", "branch-a", "branch-b")
        run_code, _ = self.check_code("pull_request", pr_head)
        self.assertTrue(run_code)

    def test_rejects_dotdot_cr_and_git_or_utf8_failures(self):
        pr_head = "b" * 40
        headers = f"tree {'a' * 40}\nparent {'c' * 40}\nparent {pr_head}\n\nmsg\n".encode()

        for label, side_effect in [
            ("dotdot path", [headers, b"ok\n", b"docs/../secret.md\0"]),
            ("carriage return path", [headers, b"ok\n", b"docs/guide\r.md\0"]),
            ("invalid utf8 path", [headers, b"ok\n", b"docs/\xff.md\0"]),
            ("git subprocess failure", subprocess.CalledProcessError(128, ["git"])),
        ]:
            with self.subTest(label=label):
                with mock.patch.object(SHARDS, "git_bytes", side_effect=side_effect):
                    run_code, _ = SHARDS.code_checks(self.repo, "pull_request", pr_head)
                    self.assertTrue(run_code)

    def test_non_merge_or_mismatched_head_requires_code_checks(self):
        head = self.git("rev-parse", "HEAD")
        run_code, _ = self.check_code("pull_request", head)
        self.assertTrue(run_code)

        def edit_docs():
            (self.repo / "README.md").write_text("again\n", encoding="utf-8")

        self.make_pr_merge("docs-mismatch", edit_docs)
        run_code, _ = self.check_code("pull_request", "0" * 40)
        self.assertTrue(run_code)


if __name__ == "__main__":
    unittest.main()
