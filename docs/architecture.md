# Architecture

The only Cargo workspace root is `apps/api/Cargo.toml`. Its 14 explicit members
use edition 2024 and Rust 1.99.1, with unsafe code denied in first-party crates
and narrowly quarantined to audited leaf modules where required.
The default member is `notarium-bin`; its default binary is `notariumd`.
`notariumd` and `notarium-sidecar` use `mimalloc::MiMalloc`.

The backend separates control, canonical and rebuildable derived state. Local
delivery uses independent SQLite files without `ATTACH DATABASE`: control data,
canonical data with a batch writer and Zstd CAS, and derived generations
published through ArcSwap. Cloud delivery pairs PostgreSQL 16 with S3-compatible
CAS. Search combines Tantivy with a pure Rust i8 mmap CSR-HNSW index and
`std::arch` SIMD. The optional ONNX backend loads the CPU runtime dynamically
through `ort`. Offline builds use cached dependencies.

The core, syntax, canonical and control libraries implement [domain contracts](core-contracts.md),
[document syntax](syntax.md) and [control-plane services](control.md), including
authority/egress checks, typed ports, history-scoped receipts, exact comparisons,
byte-preserving edits, SQLite/PostgreSQL control storage, authentication, OAuth/OIDC,
the native keyring, guarded outbound HTTP, the AI provider gateway and the
[control backup participant](control-backup.md). [Canonical storage](storage.md)
provides SQLite and PostgreSQL persistence, CAS, chat history and a backup
participant. [Structural projections](projections.md) consume canonical
commands to provide structural snapshots, note lists, declarative note views
and graph reads. The [search engine](search.md) subscribes independently
to canonical changes and consumes the structural read port.
[Live collaboration](collab.md) provides transport-independent Yrs rooms, durable peer updates and live canonical command interception.
The [agent library](agents.md) shares one in-process registry across external MCP,
supervised chats and scheduled Keepers through the engine and control ports.

Projects are [explicit marks on folders](storage.md#projects-in-the-folder-tree)
in a Personal or Shared Space, including the root. Canonical storage owns
project identity and resolves each document's current assignment. Structural
projections index both the folder subtree and that assignment. This lets a
Space-wide reader browse nested projects together while a
[project grant](core-contracts.md#project-selection-and-authority) restricts
reads and writes to one project.

## Trust and verification boundaries

Verification belongs at untrusted ingress, write-path constraints, and archive
or filesystem boundaries — not in redundant cross-table runtime re-audits of
live ACID databases written by this server.

| Boundary | Trust level | Mandatory runtime verification | Out of scope at runtime |
| --- | --- | --- | --- |
| External inputs (HTTP, MCP arguments, WebSocket frames, CLI, OAuth/OIDC tokens, cursors) | Untrusted | Closed DTO parsing (`deny_unknown_fields`), strict native v1 ID parsing at type boundaries, size/depth/rate limits, live authn/authz (`EngineAuthContext`), `HistoryIncarnation`, `CommandIdentity` fingerprints. | Downstream re-checking of type-level ID formats after deserialization. |
| External provider wire (LLM and embedding HTTP responses, tool calls) | Untrusted | SSRF/IP guards, `rustls`, response bounds and timeouts, `CancellationRegistry` abort, output sanitization, strict `ProviderToolCall` parsing. | — |
| Archives, ZIP import, restore, `fsck`, external Vault filesystem | Untrusted | Full structural, relational, hash, symlink, portable-namespace, `folder_effects`, and monotonic `branch_egress_json` containment (`child.covers(parent)` and `human_origin = 0`) verification in `notarium-jobs/src/db_integrity` (SQLite and PostgreSQL), `notarium-control/src/store/import.rs`, and `notarium-vault/src/filesystem/**`. | Weakening archive, restore, or filesystem checks. |
| PostgreSQL `LISTEN/NOTIFY` | Semi-trusted (lossy signal) | Frame validation, deduplication, fallback polling, fail-closed `mark_authority_lost` on malformed frames. | Relying on delivery without durable outbox state. |
| Live ACID databases (`canonical.sqlite`, `control.sqlite`, PostgreSQL) | Trusted ACID state | Only dynamically changing facts: live authz, membership, roles, provider consent, `AuthorityGuard`, live lifecycle/purge fences/redactions, `BranchTaint`, `command_hash` match (`IdempotencyKeyReused`), `HistoryIncarnation`/`LeaseEpoch`, and legitimate crash-recovery states (`pending_purges`, `control_operations`, undelivered `revocation_events`). | Runtime cross-table SQL re-audits defending against manual out-of-band `SQL UPDATE` on live internal tables (`command_receipts`, `chat_entries`, `control_commands`, `mcp_dedup`). Those invariants belong to write-path constraints, restore, and `fsck`. |

### Provider disclosure scope and lifecycle rules

Chat and Keeper branches accumulate a monotonic 4-field `BranchEgressScope`:
coarse `(space, project_or_wide, class)` entries (`class_scopes`), coarse
`(space, project_or_wide)` structural entries (`folder_scopes`), exact
`disclosed_notes` (`NoteRef`s whose body, diff, snippet, or ability content was
disclosed), and `system_ability`. Directory and view metadata listings
(`list_notes`, `query_view`) are tracked coarsely via `class_scopes` and
`folder_scopes`; exact `disclosed_notes` tracks content-bearing disclosures
(`get_note`, `search`, `recall`, `preview_proposal`, prompt references, and
ability reads).

- Moving, renaming, trashing, or purging **unrelated** notes or folders never
  invalidates a branch.
- Moving a disclosed note from project `P1` to `P2` blocks dispatch under a
  `project_only(P1)` provider (enforced via live `ResolvedDisclosedNote` facts
  on `ProviderEgressLease`) and remains allowed under an authorized Space-wide
  provider.
- Trashing or purging a disclosed note or a referenced project blocks provider
  egress (`Active` lifecycle required); restoring it to `Active` allows dispatch
  again. Archiving a project changes discovery only and keeps egress allowed.
- Keepers never record `DocClass::Skill` in `class_scopes`; every disclosed
  ability is pinned by exact `NoteRef` in `disclosed_notes` (or
  `system_ability`).
- Exceeding `BranchEgressScope` bounds fails closed with `BudgetExceeded`
  instead of silently widening scope to Space-wide.

## Internal dependency allowlist

Every name except `fitness-gates` has the prefix `notarium-`. Allowed edges are
an upper bound; they do not imply implemented integrations.

| Crate | Allowed internal dependencies |
| --- | --- |
| core | none |
| syntax | core |
| control | core |
| canonical | core, syntax |
| projections | core, syntax, canonical |
| search | core, syntax, canonical |
| collab | core, syntax, canonical |
| vault | core, syntax, canonical |
| jobs | core, syntax, canonical, control |
| agents | core, syntax, control |
| http | core, control, agents, collab, vault |
| bin | core, syntax, control, canonical, projections, search, collab, jobs, vault, agents, http |
| migrate | core, syntax, canonical, control |
| fitness-gates | core, syntax, control, canonical, projections, search, collab, jobs, vault, agents, http |

No crate imports `notarium-bin`, `notarium-migrate` or `fitness-gates`. Fitness
tests invoke compiled binaries as external processes. HTTP cannot directly import
canonical/projections/search/jobs. Agents cannot directly depend on `tantivy`,
`ort` or `yrs`. Core has no internal dependencies or I/O behavior. A separate
native gate rejects parser, storage and runtime dependencies in core, including
renamed, optional, target, development and build declarations. Core, syntax, control, canonical, collab and agents all use `forbid(unsafe_code)` so inner modules cannot
override the workspace rule.

Native tests inspect `cargo metadata --no-deps` using package identities and paths,
including aliases, development/build dependencies, optional and target-specific
declarations. All workspace dependencies must be inherited by an owning crate and
locked for offline setup. `Cargo.lock` must contain none of `openssl-sys`,
`native-tls`, `aws-lc-sys`, `cmake`, `cxx`, `usearch` or `tikv-jemalloc-sys`.

TLS uses rustls 0.23 with ring (via hyper 1, tokio-rustls 0.26, and
rustls-platform-verifier 0.7 in `notarium-control`), reqwest 0.13 with
`rustls-no-provider`, and tonic 0.14 with `tls-ring`. Dependencies build in the pinned Rust image without adding
C++/OpenSSL tools. Core and syntax tests exercise domain and document behavior.
Canonical tests exercise dual-dialect storage and CAS. Control storage tests its
SQL schema, target import/export, authentication, Space authority and crash
recovery. Projection tests include the trusted mmap loader and both SQL
fixtures. The loader is the projection crate's sole narrow unsafe-code scope.
Search tests exercise lexical analysis, CSR-HNSW, SIMD, dynamic ONNX loading,
causal alignment and physical erasure. An offline scale gate uses 100,000 notes
and 400,000 chunks, reporting query latency, recall, warm reopen, compaction
and resident memory bounds. Search confines unsafe code to the mmap segment and
SIMD modules (`mmap_segment.rs` and `simd.rs`), forbids unsafe overrides across
its remaining modules and safe vector submodules, and gates internal test
helpers behind `test-support` enforced by `fitness-gates`.
Collaboration tests cover wire framing, CRDT policy, carrier round-trips and dual-dialect room recovery.
Agent tests cover tool schemas, stream replay and calendar rules. Fitness tests
exercise agent services with SQLite, PostgreSQL and offline provider fixtures.
Archive jobs confine unsafe code to the read-only SQLite range VFS module
(`sqlite_range.rs`), forbid unsafe overrides across the remaining 16 modules
and integration tests, and verify that quarantine through `fitness-gates`.
Vault sync (`notarium-vault`) confines unsafe code to its audited platform
filesystem leaves (`apps/api/crates/notarium-vault/src/filesystem/{unix.rs,windows.rs}`),
applies `#[forbid(unsafe_code)]` across its remaining modules, safe filesystem
submodules, integration tests and examples, verifies that quarantine in
`fitness-gates` (`tests/vault_unsafe.rs`), and gates internal test helpers
behind `test-support` enforced by `fitness-gates/tests/architecture.rs`.

`notarium-control` owns the same baseline tables in SQLite and the PostgreSQL
`v1_control` schema. Its typed target records support offline import and paged
export from a retained read snapshot. `ControlService` implements `AuthPort` and
Space membership/lifecycle operations with durable revocation and canonical
coordination. Its native keyring and guarded HTTP transport provide credential
storage and bounded network primitives. `OAuthService` implements the local
authorization server, and `OidcService` verifies external identity and issues
native sessions through explicit account bindings. `ProviderService` implements
encrypted provider configuration, current disclosure admission, bounded completion
and embedding calls, and durable spending reservations. `ControlPlane` composes that provider with
its matching account-state service. Control owns episodes, reference contexts,
per-user ability mutes, schedule claims and
content-free telemetry. Agents owns the
tool loop and ticker. `ControlBackup` implements the control participant's writer fence,
pinned snapshots and private temporary spools. [Archive jobs](archive-jobs.md)
coordinate the two storage participants for online backup and offline restore,
implement `ContentJobPort` over canonical storage, and provide verification,
ZIP import and export, and CAS quarantine. See
[control services](control.md).

## Client and delivery boundaries

`notarium-http` owns code-first OpenAPI 3.1 declarations, emitted into
`packages/api-contract`. Starter TypeScript interfaces are consumed through that
package. Because `notarium-http` cannot directly depend on `notarium-jobs`,
the planned streaming upload and download routes will define narrow transport
traits in `notarium-http`. The composition root in `notarium-bin` will connect
them to `ArchiveJobs`. These routes and product SDK generation are pending.

The shared React client (`packages/client`) has no Electron privileges and consumes the
standalone, domain-agnostic Markdown editor package (`packages/editor`). Main/preload/renderer
belong to one desktop app, which packages the Rust sidecar as an external resource.
The target desktop separates user Markdown files from private SQLite/CAS/index
data. `notarium-vault` implements the capability-scoped Markdown reconciler,
the loopback perimeter, and the sidecar startup and shutdown protocol.
The reconciler consumes canonical changes and uses writer-owned path stamps
and purge handoffs to recover across filesystem and database commits.
Its OS-specific filesystem calls stay quarantined in
`src/filesystem/{unix.rs,windows.rs}` under `fitness-gates`
(`tests/vault_unsafe.rs`), with all other modules, tests and examples under
`#[forbid(unsafe_code)]` and fixture helpers gated behind `test-support`
(`fitness-gates/tests/architecture.rs`).
The Electron supervisor holds the launch capability in main and delivers it
over stdin. It consumes one readiness frame and grants the renderer access
to the bound endpoint in a dedicated Chromium session.

The sidecar process tests run the loopback listener with canonical SQLite
and CAS. On shutdown the listener stops admitting requests. Dispatched
HTTP handlers have two seconds to finish. A timeout fails shutdown and
the host still runs its checkpoint and storage close steps. After handlers
finish, stalled connections have up to 250 ms to close. The host owns
upgraded connections and must drain accepted mutations before checkpointing.
The tests measure shutdown without a running vault watcher. Separate
integration tests drive the watcher against the same storage implementation.
The production binary still needs application composition and a
production WebSocket ticket issuer. Compose desktop uses its separately
configured API connection.

The server container runs as UID/GID 1000 without Node and defaults to port 3000.
Dev Compose uses port 8080 behind the web proxy. `/health` and `/api/greeting`
are infrastructure/starter routes, not the product API.
