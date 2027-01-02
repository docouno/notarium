import copy
import importlib.util
import json
import os
from pathlib import Path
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

    def test_test_support_features_match_workspace_manifests(self):
        declared = []
        api_root = ROOT / "apps/api"
        workspace = tomllib.loads((api_root / "Cargo.toml").read_text(encoding="utf-8"))
        for rel in workspace["workspace"]["members"]:
            crate = tomllib.loads((api_root / rel / "Cargo.toml").read_text(encoding="utf-8"))
            if "test-support" in crate.get("features", {}):
                declared.append(f"{crate['package']['name']}/test-support")
        self.assertEqual(sorted(SHARDS.TEST_SUPPORT_FEATURES), sorted(declared))
        self.assertEqual(len(SHARDS.TEST_SUPPORT_FEATURES), len(set(SHARDS.TEST_SUPPORT_FEATURES)))

    def test_unique_object_rejects_duplicate_json_keys(self):
        with self.assertRaises(ValueError):
            json.loads('{"id": "a", "id": "b"}', object_pairs_hook=SHARDS.unique_object)

    def test_rejects_invalid_manifests(self):
        cases = []

        missing_crate = copy.deepcopy(self.manifest)
        missing_crate["shards"][4]["crates"].remove("notarium-migrate")
        cases.append(("missing crate", missing_crate))

        duplicate_crate = copy.deepcopy(self.manifest)
        duplicate_crate["shards"][0]["crates"].append("notarium-canonical")
        cases.append(("duplicate crate", duplicate_crate))

        fitness_no_build = copy.deepcopy(self.manifest)
        fitness_no_build["shards"][5]["needs_build_api"] = False
        cases.append(("fitness without build-api", fitness_no_build))

        zero_cache_writers = copy.deepcopy(self.manifest)
        zero_cache_writers["shards"][1]["saves_fixture_cache"] = False
        cases.append(("zero fixture cache writers", zero_cache_writers))

        two_cache_writers = copy.deepcopy(self.manifest)
        two_cache_writers["shards"][0]["saves_fixture_cache"] = True
        cases.append(("two fixture cache writers", two_cache_writers))

        zero_doc_runners = copy.deepcopy(self.manifest)
        zero_doc_runners["shards"][5]["runs_doc_tests"] = False
        cases.append(("zero doc test runners", zero_doc_runners))

        two_doc_runners = copy.deepcopy(self.manifest)
        two_doc_runners["shards"][4]["runs_doc_tests"] = True
        cases.append(("two doc test runners", two_doc_runners))

        bad_id = copy.deepcopy(self.manifest)
        bad_id["shards"][0]["id"] = "../control"
        cases.append(("invalid shard id", bad_id))

        duplicate_id = copy.deepcopy(self.manifest)
        duplicate_id["shards"][0]["id"] = "fitness"
        cases.append(("duplicate shard id", duplicate_id))

        bad_schema = copy.deepcopy(self.manifest)
        bad_schema["schema_version"] = 2
        cases.append(("unsupported schema version", bad_schema))

        missing_anchor = copy.deepcopy(self.manifest)
        missing_anchor["feature_anchor_crates"] = ["notarium-core"]
        cases.append(("missing notarium-bin anchor", missing_anchor))

        for label, invalid in cases:
            with self.subTest(label=label):
                with self.assertRaises(ValueError):
                    SHARDS.validate_manifest(invalid, self.members)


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

    def write_mock_cargo(
        self,
        *,
        doc_listed: str,
        doc_ignored: str,
        list_rc: int = 0,
        ignored_rc: int = 0,
    ):
        make_executable(
            self.bin_dir / "cargo",
            "#!/bin/sh\n"
            "set -eu\n"
            'case " $* " in\n'
            '  *" --ignored "*)\n'
            f'    printf "cargo\\tignored\\t%s\\t%s\\t%s\\t%s\\n" "$PWD" "${{LD_LIBRARY_PATH:-}}" "${{CARGO_TERM_COLOR:-}}" "$*" >> {shlex.quote(str(self.cargo_events))}\n'
            f"    printf '%s' {shlex.quote(doc_ignored)}\n"
            f"    exit {ignored_rc}\n"
            "    ;;\n"
            '  *" --list "*)\n'
            f'    printf "cargo\\tlist\\t%s\\t%s\\t%s\\t%s\\n" "$PWD" "${{LD_LIBRARY_PATH:-}}" "${{CARGO_TERM_COLOR:-}}" "$*" >> {shlex.quote(str(self.cargo_events))}\n'
            f"    printf '%s' {shlex.quote(doc_listed)}\n"
            f"    exit {list_rc}\n"
            "    ;;\n"
            "  *)\n"
            f'    printf "cargo\\trun\\t%s\\t%s\\t%s\\t%s\\n" "$PWD" "${{LD_LIBRARY_PATH:-}}" "${{CARGO_TERM_COLOR:-}}" "$*" >> {shlex.quote(str(self.cargo_events))}\n'
            '    printf "running doc tests\\n"\n'
            "    exit 0\n"
            "    ;;\n"
            "esac\n",
        )

    def write_mock_test_bin(
        self,
        name: str,
        *,
        listed: str,
        ignored: str = "",
        list_rc: int = 0,
        ignored_rc: int = 0,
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
            "    exit 0\n"
            "    ;;\n"
            "esac\n",
        )

    def invoke_runner(
        self,
        run_doc_tests: bool,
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
        return subprocess.run(
            [
                "sh",
                "-eu",
                "-c",
                SHARDS.RUN_TESTS,
                "sh",
                str(run_doc_tests).lower(),
                linked_paths,
                *args,
            ],
            env=env,
            capture_output=True,
            text=True,
        )

    def test_valid_multibinary_shard_verifies_env_filtering_and_workdirs(self):
        self.write_mock_cargo(doc_listed="", doc_ignored="")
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
            str(self.work_dir),
            str(empty_exe),
            str(self.work_dir_b),
            str(real_exe),
            linked_paths=linked,
            inherited_ld=inherited,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Shard verified 2 non-ignored test cases (0 ignored)", result.stdout)
        self.assertEqual(
            self.exec_log.read_text(encoding="utf-8").splitlines(),
            ["suite_empty_lib", "suite_real"],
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
                ("suite_empty_lib", self.work_dir.resolve()),
                ("suite_real", self.work_dir_b.resolve()),
            ],
        )

    def test_ld_library_path_omits_empty_segments_for_empty_linked_or_inherited(self):
        self.write_mock_cargo(doc_listed="", doc_ignored="")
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
        self.write_mock_cargo(doc_listed="", doc_ignored="")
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
        self.write_mock_cargo(doc_listed="", doc_ignored="")
        exe = self.write_mock_test_bin(
            "suite_empty",
            listed="running 0 tests\nbench_only: benchmark\n",
        )
        result = self.invoke_runner(False, str(self.work_dir), str(exe))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("found no test cases", result.stderr)
        self.assertFalse(self.exec_log.exists())

    def test_propagates_list_and_ignored_command_failures_under_set_e(self):
        self.write_mock_cargo(doc_listed="", doc_ignored="")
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

    def test_valid_doc_tests_verify_env_before_running_and_execute_doc_suite(self):
        self.write_mock_cargo(
            doc_listed="   Doc-tests notarium_core\n"
            "running 2 tests\n"
            "crates/notarium-core/src/lib.rs - foo (line 1): test\n"
            "crates/notarium-core/src/lib.rs - bar (line 2): test\n"
            "crates/notarium-core/src/lib.rs - bench (line 3): benchmark\n",
            doc_ignored="",
        )
        exe = self.write_mock_test_bin("suite_fitness", listed="arch_case: test\n")
        linked = str(self.linked_dir)
        result = self.invoke_runner(
            True,
            str(self.work_dir),
            str(exe),
            linked_paths=linked,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Shard verified 1 non-ignored test cases (0 ignored)", result.stdout)
        self.assertIn("Verified 2 workspace doc-tests (0 ignored)", result.stdout)
        self.assertEqual(self.exec_log.read_text(encoding="utf-8").splitlines(), ["suite_fitness"])

        expected_ld = self.expected_ld_library_path(linked_paths=linked, inherited_ld="")
        cargo_events = self.read_events(self.cargo_events)
        self.assertEqual([e["phase"] for e in cargo_events], ["list", "ignored", "run"])
        self.assertEqual(
            cargo_events[0]["args"],
            "test --locked --offline --workspace --doc -- --list --format=terse --color never",
        )
        self.assertEqual(
            cargo_events[1]["args"],
            "test --locked --offline --workspace --doc -- --list --ignored --format=terse --color never",
        )
        self.assertEqual(cargo_events[2]["args"], "test --locked --offline --workspace --doc")
        for event in cargo_events[:2]:
            self.assertEqual(event["ld_library_path"], expected_ld)
            self.assertEqual(event["cargo_term_color"], "never")
        self.assertEqual(cargo_events[2]["cargo_term_color"], "never")

    def test_rejects_ignored_doc_test_before_running_shard_or_doc_tests(self):
        self.write_mock_cargo(
            doc_listed="crates/notarium-core/src/lib.rs - ignored_doc (line 9): test\n",
            doc_ignored="crates/notarium-core/src/lib.rs - ignored_doc (line 9): test\n",
        )
        exe = self.write_mock_test_bin("suite_fitness", listed="arch_case: test\n")
        result = self.invoke_runner(True, str(self.work_dir), str(exe))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("ignored_doc", result.stderr)
        self.assertFalse(self.exec_log.exists())
        self.assertEqual([e["phase"] for e in self.read_events(self.cargo_events)], ["list", "ignored"])

    def test_rejects_zero_doc_tests_before_running_shard_or_doc_tests(self):
        self.write_mock_cargo(doc_listed="   Doc-tests notarium_core\nrunning 0 tests\n", doc_ignored="")
        exe = self.write_mock_test_bin("suite_fitness", listed="arch_case: test\n")
        result = self.invoke_runner(True, str(self.work_dir), str(exe))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("doc-test discovery found no test cases", result.stderr)
        self.assertFalse(self.exec_log.exists())
        self.assertEqual([e["phase"] for e in self.read_events(self.cargo_events)], ["list", "ignored"])

    def test_propagates_doc_test_discovery_command_failures(self):
        exe = self.write_mock_test_bin("suite_fitness", listed="arch_case: test\n")

        self.write_mock_cargo(doc_listed="", doc_ignored="", list_rc=43)
        result = self.invoke_runner(True, str(self.work_dir), str(exe))
        self.assertEqual(result.returncode, 43)
        self.assertFalse(self.exec_log.exists())

        self.cargo_events.unlink(missing_ok=True)
        self.write_mock_cargo(
            doc_listed="crates/notarium-core/src/lib.rs - ok_doc (line 1): test\n",
            doc_ignored="",
            list_rc=0,
            ignored_rc=44,
        )
        result = self.invoke_runner(True, str(self.work_dir), str(exe))
        self.assertEqual(result.returncode, 44)
        self.assertFalse(self.exec_log.exists())

    def test_rejects_odd_argument_count(self):
        self.write_mock_cargo(doc_listed="", doc_ignored="")
        result = self.invoke_runner(False, str(self.work_dir))
        self.assertEqual(result.returncode, 2)
        self.assertIn("argument pairs", result.stderr)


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
