# Notarium

Notarium is a knowledge workspace for people and AI agents. Version 1.0 is being
built from scratch on `v1` with a Rust backend, React web client and Electron
desktop client. The `main` branch remains the released v0 showcase.

This branch contains domain contracts, byte-preserving document syntax,
dual-dialect canonical storage with CAS, control storage and rebuildable
structural projections. The engine ports support declarative Markdown views,
board reads and knowledge graphs. Control services cover transport-independent
authentication, Space access, OAuth issuance, OIDC identity, provider services,
account context, schedule claims and content-free telemetry.
The archive library provides ZIP jobs, paired backup, restore and verification for
SQLite and PostgreSQL with S3-compatible CAS.
The hybrid search library provides search and recall. Transport-independent Yrs rooms support live Markdown editing. The agent library shares one MCP tool registry across external clients,
supervised chat runs and scheduled Keepers. The web and desktop apps render the
v1 React workspace client backed by offline mock fixtures until live API
transport wiring lands; the runnable API still serves development examples.

## Start developing

Use Linux x86_64, local Docker Engine, Docker Compose **5.0.0+**, Git, GNU Make,
`curl`, `unzip` and `sha256sum`.
Host Node **24.22.1** is optional and only needed for `npx` CLI entry points.
Development tools run in pinned containers; no private services or additional agent
tooling are needed.

```sh
git clone --branch v1 git@github.com:docouno/notarium.git
cd notarium
# On the #30 feature branch, run make setup-unica before preflight.
sh .devkit/runtime/devkit.sh cli doctor .
make setup
make doctor
make check
make test
make build
```

Setup downloads images and dependencies (including pinned static `pnpm 12.21.0`)
and needs networking. Later gates use `--network none`, read-only sources and
writable cache/output mounts. The accepted environment is `@docouno/devkit@0.5.1`,
Rust 1.99.1 (edition 2024), Node 24.22.1, `pnpm 12.21.0`, React 19.3.1 and
Electron 45.0.0. Inspect checkout readiness and leases with `make info` (or
`make info json=1`).

```sh
make up app=web
make info
# Open the reported web URL to inspect the v1 workspace client.
make down
# Release sticky port leases when finished with this checkout:
make down cleanup=1
```

Development host ports use checkout-owned sticky loopback leases (`10000-19999`
by default). Managed `.devkit/runtime/api.env` sets `HOST=0.0.0.0` and `PORT=8080`
on the API for the web proxy; the standalone daemon defaults to `PORT=3000`.

## Workspace

| Path | Responsibility |
| --- | --- |
| `apps/api` | Cargo workspace: 12 runtime crates, offline migrator and fitness gates |
| `packages/api-contract` | `@notarium/package-api-contract`: TypeScript starter contract and OpenAPI 3.1 |
| `packages/editor` | `@notarium/package-editor`: standalone domain-agnostic Markdown editor package |
| `packages/client` | `@notarium/package-client`: shared React workspace UI and portable interfaces |
| `apps/web` | `@notarium/app-web`: browser entry point and HTTP adapter |
| `apps/desktop` | `@notarium/app-desktop`: Electron main/preload/renderer and platform adapters |
| `docker/Dockerfile` | Rust-only, non-root server image |

Five Node components share one root `pnpm` workspace (`pnpm-workspace.yaml` and
`pnpm-lock.yaml`) linked via `workspace:*`. Web and desktop consume the client
library, client consumes the editor library, and web, desktop and client consume
api-contract. Each app owns its lifecycle.

The backend targets separate control, canonical and rebuildable derived storage.
HTTP and agents consume core ports instead of directly importing engine storage
or search. Native tests enforce the [crate matrix](docs/architecture.md).
See [development commands and ownership](docs/development.md) for details.
The implemented library boundaries are documented in [core contracts](docs/core-contracts.md),
[document syntax](docs/syntax.md), [canonical storage](docs/storage.md) and
[live collaboration](docs/collab.md).
See [control storage](docs/control.md) for the control-plane primitives and
[MCP tools, chat runs and Keepers](docs/agents.md) for the agent services.
See [hybrid search](docs/search.md) for search and recall, model setup, and the
offline scale gate.
The [projections guide](docs/projections.md) covers note views, graph queries
and the SQLite and PostgreSQL acceptance workload.
See [archive jobs and recovery](docs/archive-jobs.md) for library entry points.

## Contract and delivery

```sh
make contract-sync
make package-desktop
docker build -f docker/Dockerfile -t notarium:local .
docker run --rm -p 127.0.0.1:3000:3000 notarium:local
```

The contract comes from actual `notarium-http` declarations; a test detects drift
in `packages/api-contract/openapi.v1.json`. Desktop packaging builds Rust first
and includes the executable sidecar outside `app.asar`. Separate integration
tests run vault synchronization and the loopback sidecar against canonical storage.
The sidecar and migrator expose `--help` and reject normal startup until their application
lifecycles are available. The sidecar also runs the internal SQLite verification
process for archive operations. The server image runs as UID 1000 without a
Node runtime.

## License

Notarium is available under [AGPL-3.0-only](LICENSE) or a commercial license.
Vendored development tooling retains its own licenses and notices.
