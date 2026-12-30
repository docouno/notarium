# Structural projections

`notarium-projections` serves structural snapshots, note listings, declarative
Markdown views, link queries and Space graphs over data built from the canonical
change stream. The engine exposes `StructuralReadPort`, `ViewGraphPort` and
`LinkReadPort`. Applications compose `ProjectedNoteReadPort` for note listings
(including visible folder cover notes) and canonical point reads. The projector
provides board facts to the canonical writer, which commits card fields and rank
changes together. The service crates can compose these ports directly.

## Storage and lifecycle

Each generation has a dedicated SQLite database at
`v1/derived_gen_<N>/derived.sqlite`. A PostgreSQL deployment uses a derived schema
and keeps the mmap cache on the serving node. Both backends maintain the same
20-table current-state layout covering watermarks, folders, notes, view
descriptors, view ranks, link candidates, resolved links, aliases, chat threads
and references, graph clusters, trusted checkpoints, guards, staging pages and
replay journals. Reads are lock-free over `Arc<PublishedCut>` (`mmap + L0`) and
issue zero SQL writes. The local database uses WAL and secure deletion. Field
filters use bitmaps and bit-sliced numeric, date and timestamp indexes.

Each Space's immutable
`v1/derived_gen_<N>/spaces/<space_id>/fast_index_<seq>_<nonce>.mmap` (using a
128-bit CSPRNG publication nonce so replacement builds never collide with
retired readers) contains the dense-ID lookup, 24-byte packed ordering headers,
filter indexes (with 4,096-bucket tag partitioning for high-cardinality tag
sets), forward and reverse graph edges and community assignments. The writer
synchronizes the file before publishing its trusted digest and nonce. Opening
checks the format (`v3`), locked CRoaring ABI, Space and history, section bounds
and alignment, and single-pass BLAKE3 digest before using aligned bitmap views.
Resident mappings have a bounded least-recently-used pool with defaults of 64
Spaces on Desktop and 256 on Server and Cloud. On Unix, hard purges immediately
fence reads of stale cuts across derived and canonical paths; physical unlinking
of obsolete `.mmap` checkpoint files for the active history happens as the
projector catches up past the purge, while active mappings remain valid until
released.

The projector consumes complete canonical commands and advances durable
watermarks at command boundaries. Ordinary incremental commands apply directly
in a single write transaction; unusually large commands spill to bounded staging
pages before atomic publication. Large link-resolution commands and cold seeds
spill their temporary lookup keys into a private `0700` `v1/scratch/` directory
under the projection cache root (`0600` files opened with `O_NOFOLLOW`,
`secure_delete = ON`, offloaded to blocking threads, and swept on startup).
Pure live `Purge` steps recover incrementally by re-resolving affected links and
rebuilding the `.mmap` directly from `DerivedStore` without re-reading surviving
canonical CAS carriers. An in-memory CoW delta carries structural changes since
the last checkpoint, and a durable slot journal reopens that delta from derived
rows. Missing or corrupt mmap files can be rebuilt from valid derived rows.
Recovery also retires obsolete local checkpoints left by an interrupted
publication. Missing derived state is seeded from bounded canonical keysets at a
fixed cut, then caught up from the durable change stream. Recovery applies
canonical purge and chat redaction markers before publishing a cut. When erasure
requires a reseed or a checkpoint requires repair, existing subscriptions receive
a resync after the replacement cut can serve reads. The resync repeats the
subscriber's last delivered cursor, and restricted subscribers never receive an
unauthorized global `projected_seq`. A retained cursor identifies its original
history, generation and cut; when derived state advances past a cursor's cut in
the same generation, continuation returns `CursorStale` so callers reopen on the
current cut, while `StructuralReadPort::hydrate` can fall back to canonical
storage at the requested cut unless `snapshot.projected_seq < required_erasure_seq`
(in which case both derived and canonical fallback paths fail closed with
`CursorStale` so reads never cross a hard-purge erasure fence). Cursor expiry releases the retained checkpoint
even when the Space receives no further reads or changes. A restored history gets
a new identity and requires clients to reopen their reads. Canonical storage
and CAS are the authoritative recovery inputs. See [canonical storage](storage.md).

The active generation serves reads while its successor catches up under
single-owner Blue-Green rotation. Pass the next generation number to
`ProjectorRuntime::rotate`. The runtime opens the candidate in the active
installation. SQLite publishes a durable local descriptor. PostgreSQL scopes
the rotation lock to the installation's control schema and holds it through
candidate recovery or activation. A concurrent PostgreSQL startup or rotation
that needs the same lock returns `NotReady` and can be retried after the first
operation completes. Each Space binds its visibility lookup independently before
admitting new reads in the new generation. The prior lookup keeps its local
file available until that Space rebinds. Previously opened cursors at the final
cut of the retired generation remain readable across rotation while checking the
owner's current visibility state. PostgreSQL records single-Space ownership
state outside the portable backup; ownership handoffs require a completed drain
or explicit evidence that the previous owner process has terminated. Cluster-wide
multi-peer generation handoff is deferred to the horizontal transport wave.

If a write has an uncertain outcome or a visibility refresh fails, canonical
storage invalidates the lookup and wakes its projection worker. The worker
rebinds a usable checkpoint or recovers from storage, even if the write rolled
back and no change event follows. A revoked admission cannot acknowledge a
projected sequence. A running PostgreSQL worker can rebind after a drain and
a new grant without waiting for a write, even if the old lookup was suspended.
Suspension releases the current gate. A running publisher can readmit it.
During event stream recovery, the
projector checks the erasure floor again under the final owner permit.
Shutdown interrupts waits for both publication and history verification.

Startup can build a fresh generation under the same single-owner control
descriptor. Obsolete schemas and cache files are reclaimed once open handles
release. Cache files are reclaimed on the node that owns them.
Give each PostgreSQL serving process its own cache root. A runtime restart within
the same process can reuse the root while a detached canonical writer or a
retained snapshot holds it.

## Project reads

The Space root and any eligible folder below it can be projects. Each note
belongs to its nearest enclosing project, even when that project is archived.
The checkpoint stores separate bitmaps for each nearest project, ordinary
notes outside projects and Space services. Profiles, user memory, unbound
memory directly in the root and the root's `.abilities` tree stay at Space
scope. A confirmed project memory slot and the root's `.project-abilities`
tree belong to the root project. An explicit Keeper grant for a Space skill
allows that skill to be read separately.

A project filter selects a subtree within the reader's authority. For example,
given projects `team` and `team/docs`, a Space-wide reader selecting `team`
can see both. A grant for `team` stops before `team/docs`. A grant for
`team/docs` receives paths such as `docs/api/plan.md`. These boundaries apply
to folder traversal, note cards, project views and graph lenses. Folder reads
check the assignment at the snapshot cut and again at delivery. Project
queries exclude Space services even for a Space-wide reader. Recursive
listings apply this rule as soon as the folder becomes a project, including
when the published cut still precedes the mark.

An explicit folder path in a stored `nota` source starts at the Space root
for every reader. A reader pinned to a nested project cannot resolve a
source path that uses hidden ancestor names. Use the canonical folder ID
to address that folder across grants, or a project source for the view's
own project. A missing path never falls back to an ID lookup.

When publication lags, the bounded journal identifies revisions that may
have changed. A writer batch can span several published cuts. The reader
compares revision IDs before requiring access at write time for a superseded
revision. It checks this access before counting, paging or graph traversal.
A page of links checks the requested note and the endpoints on that page. A rank change alone keeps the same note revision. An
exact receipt for that rank still needs access to the selected text if a
later edit supersedes it. The same rule applies to link sources and the
view definition on each page. When the bounded live revision journal has a gap
(e.g., after a restart or more than 4,096 edits to existing notes), the reader
falls back to bounded Canonical queries (`read_projection_superseded_notes_page`
and `read_projection_revision_origins`) instead of failing with `CursorStale`,
while pure brand-new note creates never evict prior edits from the journal.
A retained project snapshot hides newly superseded entries until it is
reopened. The journal indexes the last edit per note so each edge lookup
can check for changes without scanning the journal.

`project_note_counts` excludes folder covers from active counts, while
recursive listings of a selected project exclude only active folder covers
from child notes and preserve trashed covers under `Trashed` and
`ActiveAndTrashed`. The selected folder's visible cover has a separate page. Its path, project and fields follow the children's cut
even if a more recent folder move left the cover revision unchanged.
A dedicated cover bitmap follows confirmed cover links
through edits, moves and recovery. The in-memory delta keeps these links
separate from note replacements. After a cover change or a bulk membership
change, recovery rebuilds from the durable SQL cut because the `L0S1` journal
only records changed slot IDs.

Counts intersect the active, readable membership bitmap with each document
class. The caller can supply the folder cut from `project_bootstrap_snapshot`,
which reads the project, folder, direct children and cover in one canonical
transaction. A folder change or an edit to the selected project's cover
between the two cuts returns `CursorStale`. Unrelated note writes leave
this check valid.

The project vocabulary uses the same membership without encrypted notes and
returns up to 50 distinct values per list in lexical order. Exact tag postings
cover the entire selection. For bucketed tags, the reader checks at most
1,000 memory notes and 1,000 other notes in dense ID order under one metadata
byte budget. Categories use the memory scan even with exact tag postings.
A confirmed slot supplies its category. For unbound memory the reader uses
the nonempty suffix of `memory-<category>`.

## Authoring a view

A fenced `nota` block defines a table, list, board or calendar. Its stable `id`
identifies the view within its note. The source selects the scope, classes and
tags. Its filter and sort control membership and row order. A board also
selects a scalar group field. A calendar selects a date or timestamp field.

```nota
id: v_0123456789abcdef0123456789abcdef
type: board
source:
  scope: space
  tags: [planning]
filter:
  eq: {key: priority, value: high}
sort:
  - {field: updated_at, direction: desc}
group_by: status
options:
  columns: [todo, doing, done]
```

The compiler validates filters against declared field types and evaluates
undeclared fields from their observed values. A scalar value and a list element
use different indexes. Null, missing, invalid and empty-list values retain their
own meanings. A pending or invalid block returns a typed view error, so an editor
can keep an incomplete block while the author repairs it. Declared field schema
changes trigger recompilation.

Board reads return column counts and bounded card pages from one read cut.
Canonical rank overlays order cards within a column. Timestamp-ordered boards
seek eligible ranked cards by column, rank and note ID. Sparse selections and
custom field sorts can fetch placements for candidate notes. When only a few
cards in a column have ranks, continuation reads those placements through the
column index and selects the unranked page from the checkpoint. A continuation
can verify its leading candidates in one batch. If that yields too few cards, it
continues the rank scan until it has covered the group or checked as many
placements as there are remaining candidates. The query keeps its
exact receipt replacements separate until the final window is merged. `options.columns` applies
to grouped and board views (up to 256 columns) without interfering with
table/list presentation options, and contradictory `scope: space` or
`scope: project` sources with an explicit `folder` are rejected. An exact read
can apply the specific note and rank revisions selected by up to eight mutation
receipts when no intervening schema or folder mutation invalidated the base cut.
When a mutation cannot be represented in the bounded overlay, the read waits
for projection through its command boundary. A deadline or cancellation ends
that wait. A continuation keeps its opened cut while derived state stays at that
cut (or across rotation on the retired generation's final cut) and still checks
current lifecycle and authority through the unified `admit_delivery` /
`finalize_delivery` gate (`LiveSpaceHandle -> publication` lock order, failing
closed when admissions are permanently closed while permitting Blue-Green
generation rotation); once derived advances in the same generation,
continuation returns `CursorStale`. Each Space uses its own event broadcast channel so bursts in one Space do not
lag subscribers in another. Canonical `Purge`, `MintAndPurge`, and
`RedactChatEntry` advance `required_erasure_seq` synchronously at commit so
projection reads and subscribers refuse stale pre-erasure cuts immediately; the
asynchronous Space projector then scrubs queued `SpaceEvent` and `BoardDelta`
payloads in memory and applies derived SQL cleanup during catch-up. The Space worker records
lightweight board source and affected-card facts; full-audience subscribers
compute `BoardDelta` group counts and ranks lazily on delivery when the cut is
still current, while older cuts deliver a resync after re-checking authority.
When a command exceeds the notification budget, a restricted subscription
receives a resync only after a paginated canonical read confirms a visible
change. Interactive board moves read directly from the projected cut (plus a
bounded delta replay) and retry on `CursorStale` without scanning all canonical
note carriers; full canonical reconstruction is reserved for explicit historical
cutoffs.

The board planner checks the source folder and declared classes before
evaluating filters. A move changes the shared order and requires access to
the entire source. When a recursive source includes a nested project, an
actor confined to its parent can still read the visible subset. Subscribers
with a project grant receive a resync for visible changes on recursive boards.
Hidden cards trigger no signal and shared counts and ranks remain private.

After an uncertain board move, retry the same command key and payload.
If another invocation commits the move while this one is checking its card or
view, the writer can return the recorded result within the original deadline.
Replay checks the caller's current permissions on the card and view.
See [history and causal reads](core-contracts.md#history-and-causal-reads).

## Links and graph

External URI targets create no link candidates or graph edges.

A stable note ID in the native v1 format (`nt_<32hex>`) resolves only to that
identity. A bare folder ID (`fld_<32hex>`) never creates a note edge or
backlink; qualify the name with a path such as `./<id>.md` to link to a note
named after a folder ID. Every non-v1 target name — including 12-character
authored words — resolves strictly by human-name rules. An unqualified name
tries its source folder, then the Space's
filenames, titles, frontmatter slugs, authored aliases and historical note
aliases. Explicit paths preserve their directory qualification. They check
filenames, titles and frontmatter slugs within the live folder, then historical
note aliases scoped to that folder. If a directory segment no longer exists,
the folder-move aliases can resolve it when each segment and the final note are
unambiguous. Active candidates tie-break by creation time and then note ID.

Derived schema 8 stores each note's sorted set of link candidates by dense
note ID and position within the set, and indexes active project folders with
a partial covering index (`projected_folder_project`) alongside
`projected_folder_paths`. PostgreSQL indexes the first 256
characters of long titles, link names and directory paths. Lookups compare
the complete text, so names with a common prefix remain distinct. When a
folder moves, the projector checks the full path for subtree membership.
It resumes the internal scan by indexed prefix, source ID and link ordinal.
SQLite uses the full strings in its indexes.

During a cold build, note and alias pages have byte budgets in addition to
row limits. A single oversized record can advance the cursor. The projector
stages each card before preparing the next one and flushes link keys by
size. Checkpoint construction also reads note pages by size.

If a short snapshot expires while opening a note body, the projector can
repeat that read once within the caller's original deadline. The retry
uses the same revision and checks the Space incarnation and purge fence
before delivery. The rebuild benchmark still counts expired transactions.

During replay and purge recovery, the projector measures link rows before
reading their targets. A page can hold 16 MiB or one larger row. The next
page starts after the last returned link, even when the page is short.

A folder move rechecks matching path references. The projector checks source
eligibility in one query per page of up to 200 links. Resolving each path
can require additional lookups of candidates and aliases. For a subtree
moving between active ancestors, the projector
shifts the subtree membership bitmap and active note count across the affected
ancestor chains. The projector also updates nearest-project membership when a
folder moves or becomes a project. Nested projects retain their own membership.
These operations preserve note rows and unqualified title candidates.

Supercluster queries require full plain-note access across the Space (callers
narrowed by `project_root` or missing plain `DocClass` grants receive
`AccessDenied` so hidden cluster topology is not inferred) and return up to 500
stable community nodes and weighted inter-community edges. Isolated degree-0
notes remain unclustered rather than forming singleton clusters. Fresh clusters
mint opaque 128-bit CSPRNG `ClusterId` values (independent of any note ID), and
identities are preserved by matching successive community memberships. A focal
community or project lens returns a ranked, bounded window of up to 2,000 nodes.
A neighborhood returns incoming and outgoing edges around one note for one or
two hops (capped at the same edge bound). `GraphResult.hidden_count` counts
active non-encrypted notes hidden by query filters or node caps and excludes
unauthorized (`HiddenByAuth`) notes so cross-project or cross-class cardinality
is never disclosed. During rotation the candidate adopts the serving partition
at the shared cut, matching members by note ID across the two dense indexes. If
adjacency is already on disk when clustering finishes, durable memberships
advance independently of the immutable checkpoint. `LinkReadPort` exposes note
link pages (authored targets and resolved backlinks) and chat backlink pages
after checking visibility at the projected cut and at delivery (with `Personal`
chat isolation and `ChatAudience::Shared` enforcement shared across chat reads,
backlinks, and event delivery).
Graph settlement events go to subscribers with whole-Space access to all
document classes. Restricted subscribers still receive authorized entity changes.

Listings can return authorized encrypted note identities as metadata. Encrypted
carriers, fields and edges are excluded from views and graph reads. An active
Space owner checks lifecycle and authorization when returning data, including
after a concurrent purge or owner handoff. If a folder move invalidates the
visibility change journal, readers verify the old cut in short batches and
release the Space read lock between them. A change to the canonical head
invalidates that scan. For chat backlinks across owners,
applications can register a `BacklinkOwnerResolver` with in-process owner
endpoints. To avoid holding owner read permits across canonical database awaits,
the read captures each source and target owner's `(scope, head)` under short
permits acquired in deterministic `SpaceId` order, releases them while querying
canonical storage, then re-acquires permits briefly to verify every checked
Space stayed at its captured head (retrying up to a bounded limit on concurrent
advance) and holds those final permits across response assembly. Redaction removes source references and invalidated context entries from
eligible results. Erasure visibility across both SQLite and PostgreSQL is gated
through `LiveLifecycleFence`'s O(1) `required_erasure_seq`: when canonical
storage commits a `Purge`, `MintAndPurge`, or `RedactChatEntry`, it advances
`required_erasure_seq` for that history scope without blocking on synchronous
derived cleanup callbacks. Projection reads, continuations, causal waits and
backlink checks refuse any derived cut with `projected_seq < required_erasure_seq`
until asynchronous catch-up applies the erasure, scrubs derived rows and
in-memory event queues, and (for note `Purge`/`MintAndPurge`) unlinks obsolete
local `.mmap` checkpoints. Cleanup covers the same history in current, candidate
and retained generations, including generations pinned by another Space.
Recovery also applies offline erasures. Incompatible tables stay unavailable
until their generation can be reclaimed after the last handle closes. Portable
backups carry canonical data and exclude installation-local projection cache
bindings.

A batch with a purge or redaction records its last sequence in
`spaces.erasure_batch_seq` alongside the head update. Delivery waits for
that sequence even after an ownership transfer or restart. Before admission,
a replayed receipt establishes a lower bound in the local fence. Admission
loads the durable batch tail before a reader can use the fence. Recovery can
bind a replacement checkpoint at the last purge and apply the remaining
commands from there. Later ordinary writes leave the delivery barrier intact.
A delayed receipt from an older history cannot replace the restored history's
erasure barriers.

For each new PostgreSQL node using a persistent local mmap volume, call
`PostgresProjectionCache::provision(root)` once on its intended cache volume.
Save the returned `expected_id` in durable node configuration outside that
volume before starting the projector. Pass
`PostgresProjectionCache { root, expected_id }` to
`ProjectorRuntime::start_postgres` on every start. Stateless nodes backed by an
ephemeral local cache directory (such as a pod `emptyDir`) can instead call
`ProjectorRuntime::start_postgres_ephemeral`, which clears leftover local files
under the exclusive directory lock on boot. Only one active `ProjectorRuntime`
may serve a given PostgreSQL cache root at a time, while sequential restarts in
the same process remain allowed even while retained snapshots hold the prior
owner lease. Each peer keeps its own configured ID. If a persistent mount is
missing, empty or belongs to another peer, restore the intended volume and
retry startup.

When the projector catches up past a note `Purge` or `MintAndPurge`, it verifies
the current canonical history while holding the same cache lock used for
checkpoint publication, removes obsolete `.mmap` checkpoints below the erasure
cut in the current history incarnation, and publishes the replacement cut once
derived state reaches or passes `required_erasure_seq`. Standalone
`RedactChatEntry` scrubs derived SQL rows and queued events and reuses the
structural `.mmap` checkpoint (which contains no chat text). Checkpoints from
retired history incarnations are excluded by `HistoryIncarnation` scoping rather
than deleted during online purge catch-up; retire or clear the local projection
cache volume offline when physical removal of retired incarnations is required.
If `derived.sqlite` is missing or empty while its WAL
or rollback journal remains, startup preserves those files rather than
silently reinitializing; stop all users of that derived cache, then restore the
matching SQLite database and journal set or discard the affected disposable
projection generation offline. Canonical databases and blob storage are outside
this recovery operation. SQLite checkpoint writers verify the generation
descriptor and the floor in the current database before publication.
Worker recovery uses only the exact history being built.

## Verification

`make test` uses the offline SQLite and socket-only PostgreSQL 16 fixtures and
runs the mmap loader quarantine gate. After setup, the release benchmark can be
run from the checkout root.

```sh
sh docker/storage-fixtures/with-storage-fixtures.sh projection-benchmark
```

The launcher attributes measurements to the exact source tree, checks the work
mount, and writes `.artifacts/5-projections-graph/metrics.json`. The launcher
validates the report against the same tree. The report records the source of
each CPU and memory limit, using the launcher's cgroup when the nested
container cannot see the controller. The fixture runs both SQL drivers end-to-end with
100,000 Markdown cards and 500,000 authored links per driver. Its board uses a
folder subtree, tag, enum and indexed date range. The cold cases evict each
checkpoint from the resident pool and advise the Linux kernel to discard its
cached pages before opening or querying; for SQLite cold board queries the
benchmark also runs `PRAGMA shrink_memory` across pooled SQLite reader and
writer connections (evicting SQLite's user-space page cache without tearing
down the connection pool) and advises `POSIX_FADV_DONTNEED` on the derived
SQLite database and WAL files. For PostgreSQL cold board queries, the local
mmap checkpoint is evicted from RAM and OS page cache while PostgreSQL
`shared_buffers` remains warm across samples in the same fixture instance. The
PostgreSQL profile uses a local Unix socket and S3 (`S3ChunkedV1` over local
UDS). Its results describe
the storage and projection workload under that setup. Both drivers also measure
the warm and cold 50-row read after a canonical drag materializes the
destination column. Every sample checks column counts, note order and the
presence of physical ranks. The report records process peak memory (`VmHWM`),
enforces explicit `p95` and `p99` guardrails, and includes microprofile timings
for sequential single-note CoW `L0Delta` edits and high-cardinality
(70,000-tag) bucketed tag probes.

The project workload compares a single note, a 100,000-note subtree and a
grant confined to its nearest project. It times aggregation and vocabulary
separately, recording derived SQL reads and rows, checkpoint bitmap lookups
and class intersections. Aggregation must match a single folder lookup with
its watermark. An extra folder traversal serves as a control. This corpus has
direct tag postings and no memory notes, so the vocabulary requires no SQL.

The same workload starts lexical search alongside the projector, marks the
root, moves a branch containing two nested projects, marks the branch and
moves it again. It checks search visibility after each change and records
command latency, projection catch-up and folder path refresh work. Structural
changes must preserve the Tantivy commit and directory, insert no lexical
documents and leave unqualified title links and candidate keys untouched.
A content edit changes the title, text and a link to verify the write counters.

The report records p50, p95 and p99 for the read workloads, plus durable tail
replay, board receipt and import observations, and cold rebuild. The replay
timer starts after 1,000 body edits are durably projected over an older
checkpoint and after the benchmark evicts the resident mapping. The same
recovery routine used at startup must return that checkpoint and the exact
newer cut. The benchmark then checks all 1,000 edits through their new tag and
reads forward and reverse adjacency from the recovered index. The million-note
microprofile is explicitly scoped as a synthetic scale exercise separate from
the end-to-end 100k runtime profiles: it builds the production checkpoint from
synthetic note and graph metadata, measures cold 1M checkpoint open after
`POSIX_FADV_DONTNEED`, runs the production board planner directly against the
mapped index, and hydrates the planned top 50 cards from a synthetic 50-row
SQLite table. Its isolated visibility backing uses the same layout as a live
owner. The report separates private allocation capacity, shared index bytes
and shared delta bytes through hydration, lag, compaction and eviction.

| Workload | Acceptance threshold |
| --- | --- |
| Cold trusted checkpoint open | p95 below 5 ms |
| Warm board with 50 hydrated cards | p95 below 5 ms |
| Cold checkpoint board with 50 hydrated cards | p95 at most 15 ms |
| Two-hop neighborhood | p95 below 1 ms |
| Recovery of 1,000 durably projected edits over an older checkpoint | Below 65 ms |
| Exact board reads during a 10,000-note import | Zero stale frames |
| Rebuild from watermark zero | Equivalent logical rows, links and ranks, total rebuild at most 120 s, canonical reads below 250 ms and zero SQLite busy errors |
| Folder move | Zero candidate rewrites and zero rewrites of unqualified title links |
| Million-note microprofile (synthetic checkpoint + 50-row hydration table) | 120–180 MiB checkpoint, cold checkpoint open p95 at most 500 ms, warm board planner p95 below 5 ms and at most 8 MiB of steady private fence allocation |
