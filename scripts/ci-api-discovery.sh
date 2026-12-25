#!/bin/sh
# Run from apps/api inside the pinned Rust container.
set -eu
export CARGO_TERM_COLOR=never

list_workspace_tests() {
  # Use the same workspace selection and libtest arguments as Devkit's check.
  cargo test --workspace --locked --offline -- --list --format=terse --color never "$@"
}

list_bench_tests() {
  # Mirror the `fitness-gates` shard's feature-gated `d3_benchmarks` test target
  # so `#[ignore]` on D3 benchmark tests cannot go undetected by CI discovery.
  cargo test --locked --offline --package fitness-gates --example d3_benchmarks --features storage-bench -- --list --format=terse --color never "$@"
}

count_tests() {
  awk '/: test$/ { count++ } END { print count+0 }'
}

all_workspace=$(list_workspace_tests)
ignored_workspace=$(list_workspace_tests --ignored)
all_bench=$(list_bench_tests)
ignored_bench=$(list_bench_tests --ignored)
workspace_count=$(printf '%s\n' "$all_workspace" | count_tests)
bench_count=$(printf '%s\n' "$all_bench" | count_tests)
ignored_workspace_count=$(printf '%s\n' "$ignored_workspace" | count_tests)
ignored_bench_count=$(printf '%s\n' "$ignored_bench" | count_tests)
if [ "$workspace_count" -eq 0 ]; then
  echo 'Rust test discovery found no workspace tests' >&2
  exit 1
fi
if [ "$bench_count" -eq 0 ]; then
  echo 'Rust test discovery found no d3_benchmarks tests (--features storage-bench)' >&2
  exit 1
fi
if [ "$ignored_workspace_count" -ne 0 ] || [ "$ignored_bench_count" -ne 0 ]; then
  echo 'Rust test discovery found ignored tests' >&2
  printf '%s\n' "$ignored_workspace" >&2
  printf '%s\n' "$ignored_bench" >&2
  exit 1
fi
total=$((workspace_count + bench_count))
printf 'Discovered %s Rust test cases (%s workspace + %s d3_benchmarks, including compile-only doctests), 0 ignored\n' "$total" "$workspace_count" "$bench_count"
