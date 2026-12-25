# Development

Use Linux x86_64 or aarch64, a local Docker Engine, Docker Compose **5.0.0+**, Git and GNU
Make. Devkit `0.5.1` pins the container toolchains (`Rust 1.99.1`, `Node 24.22.1`,
static `pnpm 12.21.0`). Host Node/Rust SDKs do not replace them; host Node is only
needed for optional `npx` CLI entry points.

`make setup` downloads images and caches dependencies — including the pinned
`pnpm 12.21.0` binary, shared caches under `DEVKIT_CACHE_DIR` (default
`~/.cache/docouno/devkit`, with hardlinked `pnpm-store` and reusable derived
container images), the digest-pinned PostgreSQL 16 image, the source-built
MinIO Community storage test fixture (`compose.storage-tests.yaml`), and the
SHA-256-pinned ONNX Runtime 1.31 CPU test library (using host `curl`, `unzip`
and `sha256sum`) — and requires networking. Subsequent check/test/build commands
use `--network none`, read-only sources, manifests, lockfiles and
`node_modules/.pnpm`, with writable declared cache/output paths. `make test`
automatically launches and tears down isolated Unix-domain-socket PostgreSQL 16
and MinIO Community fixtures for `apps/api` without network access; integration
tests fail closed if fixtures are absent (see [canonical storage](storage.md)).

On #30, run `make setup-unica` before the first Devkit preflight, including
API-only checkouts. Devkit validates local files across the whole workspace.
Setup also runs this prerequisite and builds a pinned revision on a cache miss.
For a local clone, set `UNICA_REPOSITORY` to its absolute path. The
generated archive is ignored and checked by SHA-256. See the [public beta
migration checklist](../packages/client/vendor/README.md) before merging #30.

| Command | Purpose |
| --- | --- |
| `sh .devkit/runtime/devkit.sh cli doctor .` | Lock-free preflight of host, Docker, Compose, cgroups and checkout (before `make setup`) |
| `make setup` | Prepare all six components, pinned `pnpm`, derived images and API fixtures |
| `make doctor` | Verify prepared images, locks and checkout readiness (after `make setup`) |
| `make info` / `make info json=1` | Inspect checkout readiness, sticky port leases and observed services (`make status` is a quiet alias) |
| `make check` | Formatting, lint and types, including all Cargo targets |
| `make fix` | Apply Prettier, ESLint `--fix` and `rustfmt` explicitly |
| `make test` | All component tests, architecture rules and process smoke tests |
| `make benchmark-search` | Offline release gate on 100,000 notes and 400,000 chunks |
| `make build` | Build all components offline |
| `make check app=api` | Select the Rust app |
| `make test package=api-contract` | Select the contract library |
| `make exec command='...'` | Run a command inside a pinned container (`app=`, `package=`, `component=`, `write=1`, `network=bridge`) |
| `make sync` | Reconcile projections and locks (`preview=1`, `reconcile=1`) |
| `make update to=VERSION` | Update accepted Devkit release (`preview=1` to preview) |
| `make recover` | Recover from an interrupted Devkit update transaction |
| `make contract-sync` | Regenerate OpenAPI from Rust and format with `pnpm exec prettier` |
| `make package-desktop` | Build Rust and package Electron with the sidecar |
| `make up app=web` | Start web and connected API on sticky loopback ports |
| `make up app=desktop headless=1` | Start desktop in a headless environment |
| `make logs` | Inspect this checkout's service logs (`follow=1` streams) |
| `make down` | Stop this checkout's services while preserving sticky port leases |
| `make down cleanup=1` | Verify ownership, stop remnants and release sticky port leases (preserving volumes) |

Use `make test` for process tests: its `test-api: build-api` prerequisite creates
standalone binaries without forbidden Cargo edges. Use `make help` for selectors.

API setup also pulls a pinned PostgreSQL 16 fixture image. API tests start a
disposable database with `--network none`, no published ports and a shared Unix
socket. The pinned test container keeps read-only sources and accesses that
socket through `.artifacts/control-db-fixture/active.json`. Missing fixture
configuration fails the database suite. The project wrapper serializes fixture
runs within one checkout and removes its container and scratch directory on
clean exit; logs remain in `.artifacts/control-db-fixture/` when a run fails.
No host PostgreSQL installation is required.

API setup also prepares the pinned dynamic ONNX Runtime CPU fixture. The search
tests use both canonical storage dialects and exercise the native runtime with
a small embedded test graph. The scale gate needs a writable Cargo target mount
and emits a JSON report to standard output. See [search verification](search.md#verification).

## Dependencies and ownership

`.devkit/manifest.json`, generated projections (including `.devkit/runtime/api.env`
and `.devkit/runtime/pnpm.env`) and `.devkit/runtime/` are managed. Never edit them
or their hashes manually. The root Makefile, `compose.yaml`, `.config/wt.toml`,
sources and ecosystem manifests are product-owned. There is no root Cargo.toml.
Declare external Rust dependencies in `[workspace.dependencies]` and inherit
them through `{ workspace = true }` in owning crates so setup fetches them.

The five Node components share one root `pnpm` workspace (`pnpm-workspace.yaml` and
`pnpm-lock.yaml`, `nodeLinker: isolated`, `packageImportMethod: hardlink`). Internal
`workspace:*` dependencies connect web and desktop to client, client to editor, and
web, desktop and client to api-contract. Every component has independent checks and
builds.

Change dependencies through the pinned container with `make exec`, then run
`make setup` (and `make sync` after direct edits to `package.json`, `Cargo.toml`
or `.npmrc`):

```sh
# Node app or package (use -w at the workspace root when omitting app= / package=)
make exec app=web write=1 network=bridge command='pnpm add <pkg> --lockfile-only --ignore-scripts'
make setup

# Rust workspace
make exec app=api write=1 network=bridge command='cargo update'
make setup
```

`contract-sync` emits into `.artifacts/contract-sync` before formatting with
`pnpm exec prettier` and atomically replacing `packages/api-contract/openapi.v1.json`
after successful generation. Both producer and formatter run offline with read-only
sources. Check the generated JSON with `make check`; contract tests detect
structural drift.

## Development stands and preview URLs

Development services allocate checkout-owned sticky loopback host ports from
`DEVKIT_PORT_RANGE` (`10000-19999` by default), tracked in a shared lease registry
under `DEVKIT_CACHE_DIR`. Managed `.devkit/runtime/api.env` provides `HOST=0.0.0.0`
and `PORT=8080` in Compose so the web proxy targets `api:8080`, while standalone
`notariumd` continues to default to `PORT=3000`. Managed `depends_on` in
`.devkit/compose.apps.yaml` starts `api` automatically when running `make up app=web`
or `make dev app=web`. Aggregate `make up` / `make dev` without `DISPLAY` (and
`headless=0`) skips Electron with a warning; explicit `app=desktop` requires
`DISPLAY` or `headless=1`.

To expose stands through a reverse proxy, set `DEVKIT_PREVIEW_URL_TEMPLATE`
(for example `https://{port}-{branch}.example.test`) in the process environment or
the checkout's `.env`. To inherit a template from a named worktree once per clone,
run `git config --local devkit.previewSourceBranch <branch>` (an empty
`DEVKIT_PREVIEW_URL_TEMPLATE=` disables inheritance). `make info` reports applied
URLs, retained leases and whether changed preview settings require a restart.

`make down` stops this checkout's services while retaining its sticky leases and
volumes. `make down cleanup=1` verifies ownership and releases leases while
preserving volumes. On an existing checkout upgraded from Devkit `0.4.x` that
already has a `.devkit/state/` directory, run a one-time `make down` on `0.5.1`
before invoking cold `sh .devkit/runtime/devkit.sh cli stand reserve .`.

## Branches, worktrees and evidence

Keep released v0 `main` frozen; base new branches on `v1`. The initial `v1` root
is an orphan commit without v0 implementation. Nested worktrees under `/.worktrees/`
are ignored by Git and Docker.

The repository includes project-owned Worktrunk hooks in `.config/wt.toml`
(`pre-start` reserves sticky ports, opt-in `post-start` runs with
`DEVKIT_WT_AUTOSTART=1`, and `pre-remove` cleans up stand resources and leases):

```sh
# Interactive shell
wt switch -c <branch> -b v1
wt remove <branch>

# Non-interactive shells and automation (avoids hook-approval prompts)
wt switch -c <branch> -b v1 --yes
wt remove --foreground --yes <branch>
# Or pre-approve hooks once for the repository:
wt config approvals add --yes
```

When removing older `0.4.1` linked worktrees from a `0.5.1` checkout with
`.config/wt.toml`, either rebase them onto `v1` first or run `make down` inside the
old worktree and remove it with `wt remove --no-hooks <branch>`, because `0.4.1`'s
`.devkit/runtime/devkit.sh` does not implement `worktree-hook`.

Use `umask 022` so container mounts can read new source files. Keep temporary
evidence in ignored `.artifacts/<task>/`, respect real cgroup quotas and run heavy
checks sequentially. Stop only this checkout's services.

## Continuous integration

Pull requests against `v1` and pushes to `v1` run public documentation and shard
configuration checks first. For a verified docs-only PR, the workflow skips
the code jobs. The allowlist covers `docs/**`, `README.md`, `AGENTS.md`, and
`LICENSE`. Every push and every other PR runs the full workflow.

- `node` checks, tests and builds the five Node components in their workspace.
- `api-check` checks Rust formatting, lints all targets and runs
  `make build app=api`.
- `api-discovery` enumerates tests across the Cargo workspace and rejects
  ignored tests. It runs independently of lint and the build.
- Five `api-test` shards run the offline Rust tests with isolated fixture
  stacks. Each workspace crate belongs to exactly one shard. The platform
  shard also runs all workspace doc tests. [Shard manifest](../scripts/ci-api-shards.json)
- The required `verify` job passes only when the planning job and all required
  jobs succeed, or when planning confirms a docs-only PR and all code jobs
  were skipped. For a code run, it also checks the latest result of each shard
  through the GitHub Actions jobs API.

CI caches Node and Rust tooling separately. Only `api-check` saves the pruned
Cargo dependency artifacts, which the shards can restore. The desktop image, storage fixture images and ONNX Runtime test library have
separate recipe-keyed caches. The Rust check and discovery jobs set
`NOTARIUM_SKIP_API_FIXTURES=1` on `make setup app=api` to omit fixture images
and the ONNX Runtime test library. Test runs require the regular setup.

Shard builds include the storage and search test-support features enabled by
the full workspace. When changing Cargo features or shard membership, compare
the test executables with those selected by `cargo test --workspace --no-run`.

After making changes, run `make setup`, `make check`, `make test`, and
`make build` locally. To reproduce one CI shard after setup, run
`sh scripts/ci-run-api-shard.sh canonical` with Python 3.11 or newer on the host.

## Core and syntax gates

`make test` includes the domain, authorization, receipt, port-protocol and document
tests. `generated_documents` enforces a floor of 10,000 successful generated
documents across twenty-four scenario families, even when `PROPTEST_CASES=1`. It reports
the effective case count, RNG seed and family counts. Failures shrink and persist
replay seeds in the writable Cargo target directory. Fixed adversarial fixtures
remain in the source tree; the normal offline gate needs no external corpus.

For an isolated reproduction after setup:

```sh
sh .devkit/runtime/devkit.sh cli exec --component apps/api --network none -- \
  env PROPTEST_CASES=1 cargo test --locked --offline -p notarium-syntax --test generated_documents
```

Set `PROPTEST_RNG_SEED` to replay a reported seed or explore another deterministic
corpus; values above the case floor increase the run. Root `make check`, `make test`
and `make build` remain the integration gates. Contract doubles demonstrate typed
ownership and cleanup; they do not certify future runtime durability or latency.

## Delivery smoke checks

```sh
docker build -f docker/Dockerfile -t notarium:local .
docker run --rm -p 127.0.0.1:3000:3000 notarium:local
```

The server runs as UID 1000, defaults to `PORT=3000` and serves `/health`. Override
`PORT` explicitly to change its listener. Managed `.devkit/runtime/api.env` sets
`PORT=8080` for the Compose web proxy.

Desktop output lives in `apps/desktop/release/`. The executable
`resources/notarium-sidecar` sits beside `app.asar`. The unpackaged Compose
desktop development path connects to `DEVKIT_API_TARGET` through its platform
bridge. Packaged Electron ignores `DEVKIT_API_TARGET` and always starts the
bundled local sidecar, as does native development when `DEVKIT_API_TARGET` is
unset. The launcher
expects the sidecar readiness frame on stdout and keeps its stdin pipe open
for the lifetime of the session. The current packaged executable reports a
startup failure until the application composition is wired. The sidecar and migrator
expose `--help` and exit 2 for normal invocation. Archive operations can start
the sidecar as an internal [SQLite verification process](archive-jobs.md).

The `notarium-vault` test composition runs the same protected listener and
shutdown path with live canonical SQLite and CAS. Run the tests with
`make test app=api`. Its standalone fixture can also be built with
`make exec app=api command='cargo build --locked --offline -p notarium-vault --example sidecar_fixture'`.
Use an isolated private data root when running that example. It creates test
notes and serves fixture-only endpoints.

To exercise the packaged renderer on Linux x86_64, use a graphical session
with the Electron runtime libraries and Chromium sandbox support. After
`make setup`, run the following from the repository root. Only the staged
copy uses the test child. Keep the fixture data under a physical, private
path. Each ancestor must belong to you or root. A group- or world-writable
ancestor must have the sticky bit. The example uses a standard sticky
`/tmp` so checkout permissions do not affect the data directory.

```sh
make package-desktop
make exec app=api command='cargo build --locked --offline -p notarium-vault --example sidecar_fixture'
(
  set -eu
  mkdir -p .artifacts/desktop
  stage=$(mktemp -d "$PWD/.artifacts/desktop/fixture-XXXXXX")
  cp -a apps/desktop/release/linux-unpacked "$stage/app"
  install -m 755 apps/api/target/debug/examples/sidecar_fixture \
    "$stage/app/resources/notarium-sidecar"
  data=$(mktemp -d /tmp/notarium-fixture-XXXXXX)
  export NOTARIUM_SIDECAR_FIXTURE_DATA_ROOT="$data"
  printf 'Fixture data directory %s\n' "$data"
  "$stage/app/notarium" --user-data-dir="$stage/profile"
)
```

Confirm that the packaged workspace client loads over `app://local`, close the
window and check that the launcher exits successfully. Remove the printed data
directory and staged copy after inspection. On the `#30` workspace branch, the
renderer runs against offline mock fixtures, so this manual launch covers
packaged `sidecar_fixture` startup, the readiness handshake, `app://local`
loading, `desktop:capabilities` IPC and clean shutdown; direct sidecar HTTP and
WebSocket authentication remain verified by
`apps/desktop/src/renderer/src/api.test.ts` until live API transport wiring
lands.

Native data defaults to `$XDG_DATA_HOME/notarium` (or
`$HOME/.local/share/notarium`) on Linux, `~/Library/Application Support/ai.notarium.desktop`
on macOS, and `%LOCALAPPDATA%\Notarium` on Windows. The startup adapter checks
the owner and permissions of an existing private root before opening storage.
The host can read the saved vault selection from the private root before
validating and reopening the pair. Packaged distribution and the full runtime
still require target-OS checks.

macOS uses the same vault journal and publication model as Linux. Verification
on APFS is pending target-OS checks. On Windows, private directory creation,
atomic replacement, conversion, and Job lifecycle attachment fail closed with
`Unsupported` until native Windows support is implemented.

On macOS, run the isolated vault suites with the repository's pinned Rust
toolchain, local compiler, and a local APFS test directory:

```sh
cd apps/api
TMPDIR=/path/to/apfs/test-dir cargo test --locked -p notarium-vault --lib --test vault_sync --test sidecar_process
```

Record the OS, architecture, filesystem, and tested Git tree. Exercise the
packaged Electron launcher with the production sidecar before declaring
platform support.
