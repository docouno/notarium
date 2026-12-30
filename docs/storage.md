# Canonical storage and CAS

`notarium-canonical` (`#![forbid(unsafe_code)]`) owns durable canonical SQL state,
content-addressed blobs, atomic batch mutations, crash-safe erasure, change
streaming and database backup participation. It depends only on `notarium-core`
and `notarium-syntax` within the workspace.

## Runtime profiles and ownership boundary

Two closed runtime storage profiles execute the same typed domain logic and pass
the same behavioral parity suites (`CanonicalRuntime::open` rejects hybrid
combinations such as PostgreSQL with local CAS or SQLite with S3):

- **Local profile (`LocalSqlite`):** `SQLite` (`journal_mode = WAL`, `synchronous = FULL`,
  `secure_delete = ON`, `wal_autocheckpoint = 0`, `foreign_keys = ON`,
  `journal_size_limit = 64 MiB` at idle, zero `ATTACH DATABASE` statements and
  zero FTS/virtual shadow tables) paired with `LocalZstdV1` content-addressed
  files inside `DataRoot`.
  SQLite writers and checkpoint connections set `synchronous=FULL` and
  `fullfsync=ON`. On macOS this requests `F_FULLFSYNC` from the filesystem
  for both WAL commits and checkpoints. SQLite falls back to `fsync` if the
  filesystem does not support that request.
- **Cloud profile (`CloudPostgresS3`):** `PostgreSQL 16` (`synchronous_commit = on`, `fsync = on`,
  `LC_COLLATE = C` / UTF-8 bytewise collation parity, `fillfactor = 70` on
  `spaces` and `fillfactor = 80` on `note_heads` to preserve PostgreSQL HOT
  updates without indexing `last_seq` or `updated_seq`) paired with
  `S3ChunkedV1` over `rustls` (`ring`) and pure-Rust `AWS4-HMAC-SHA256`.
  Startup requires server-wide `fsync=on` before creating or migrating the canonical
  schema. Keep it enabled while the store is running. Every pooled session sets
  `synchronous_commit=on`. The D3 report records both observed settings.
  PostgreSQL TCP connections verify the server certificate against WebPKI trust
  roots and match its identity to the configured host, including loopback.
  Set the TCP transport's `root_cert` field to a PEM CA file to trust a private
  issuer. Local PostgreSQL fixtures connect through a Unix socket.
  Guarded writes check their synchronous `AuthorityGuard` at mailbox admission,
  receipt replay, savepoints and immediately before outer SQL commit without
  holding cross-service revocation barriers across PostgreSQL connections.
  If a late revocation rolls back the batch, revoked commands receive their
  guard errors. Peers receive a retryable `NotCommitted` result, including
  peers whose conflicts depended on writes that just rolled back.
  If the commit outcome is unknown, a successful savepoint may have taken
  effect. A failed savepoint did not. A single command that failed after a
  successful peer gets a retryable `NotCommitted` result instead of a conflict
  based on provisional data. Its own guard refusal still takes precedence.

`CanonicalRuntime::open` acquires lifetime `DataRootOwnerLock` guards where
local storage is used, verifies local SQLite/CAS pairing (`blobs/.pairing.json`,
failing closed if a populated local CAS is missing its pairing identity)
before bootstrapping or running orphan cleanup, verifies or bootstraps the
schema transactionally and reconciles interrupted collaboration room fences.
SQLite resumes pending blob retirements and sweeps only local CAS publications
carrying positive crash-intent markers (`blobs/.staging/pub.<space>.<pub>.inflight`)
before removing leftover `.tmp` staging files (leaving unmarked committed blobs
untouched). Online snapshots against a live local CAS must use `BackupParticipantPort`
(which clears `open_session_id = NULL`) rather than raw mid-session external
copies of `canonical.sqlite`. Shutdown
drains in three phases (stop writers, drain active backup/retirement cleanups,
stop WAL background checkpoints, close SQL pools, wait for any in-flight local
CAS blocking operations, and release `DataRootOwnerLock`),
so retained staging tickets never deadlock shutdown. Erasure visibility in
projections is gated through `LiveLifecycleFence`'s O(1) `required_erasure_seq`
rather than blocking canonical purge on synchronous derived cleanup callbacks.
In the Cloud profile, lease takeover reclaims
unbound S3 uploads left by a previous process. Online recovery protects uploads
owned by a live writer.
If recovery fails, opening cancels its workers and releases local ownership
before returning the error. Dropping an opening future schedules the same
shutdown on its Tokio runtime. The DataRoot stays locked until the workers and
connections close. Once shutdown starts, the store completes this cleanup even
if the caller stops waiting. The next opener resumes pending durable recovery.
A retained canonical backup handle can outlive shutdown. The store closes its
SQLite files or dedicated PostgreSQL sessions and releases its temporary spool
files and publication lock before handing over the DataRoot. The backup's
witness remains available through the snapshot handle.
The Tokio runtime that opens the store owns PostgreSQL pool returns, native
SQLite blocking reads and interrupted SQLite snapshot cleanup. Shutdown closes
native reader admission and waits for outstanding connections before releasing
the DataRoot lock. A cancelled SQLite reader holds its WAL registration and
pool permit through connection close. Keep the runtime
running through shutdown. Callers on other runtimes can release their
handles or stop their runtimes while the store continues serving requests.
`CanonicalStore` is a cloneable handle that never exposes raw SQL pools or
connections. Integration tests use a development dependency on their own package
to enable the `test-support` Cargo feature for raw diagnostics and fault injection.
The store implements
`NoteWritePort`, `ChatPort`, `ContentJobPort`,
`ChangeBroadcast` and `BackupParticipantPort`, alongside canonical point reads
(`get_note`, `get_note_metadata`, `get_note_metadata_batch`, `hydrate_cards`,
`read_changes`, `recent_activity`, `note_claims_authored_link`,
`resolve_folder_path`, `list_child_folders`, `project_bootstrap_snapshot`,
`space_schema_snapshot`),
`move_board_card`,
`rollback_agent_run_by_id`,
`accept_external_observation`, and peer session/job persistence. Full query
planning (`NoteReadPort::list_notes`), `ViewGraphPort` and `SearchPort` remain
owned by downstream projection and search crates.

`get_note_metadata_batch` returns classified revision facts in input order,
including repeated requests. Missing and inaccessible entries produce empty
slots. The batch reads neither note bodies nor a list of display titles.
Use `get_note_metadata` for the full provenance, parent and byte size of a
single revision.

Path creation admits an authorized parent and commits missing components
together. Replaying a creation command returns its folder within the original
base subject to current visibility. Reads resolve exact active paths before
historical aliases and retain the current project boundary.

### Projects in the folder tree

A new Personal or Shared Space starts with one ordinary root folder. Use
`resolve_folder_path` to obtain the target folder and revision, then
`mark_project` with that revision, its existing ID and a unique project slug.
A direct human Space owner (`SpaceRole::Owner`) with Space-wide write access
can mark any eligible folder, including the root. The operation retains the
folder's path, cover and descendants. The mark is permanent. Archive
verification matches each non-initial folder revision to its journal event and
command boundary.
Only creation or a single mark can introduce a project. No later revision
can mark it again or turn it back into an ordinary folder.
An Instance Space cannot have projects. Folder moves stay
inside one Space and must keep every descendant within 256 edges of the root.
The physical root always has path `""`, display name `/` and no parent.

Use the short handle `space` for a marked root. Both the root and a nested
project accept `space/project-slug`. Display names and path components can
repeat across branches. The root project's own display name defaults to
the current Space slug. Explicit root project names can use up to 256 UTF-8
bytes. Non-root project names can use up to 4096 UTF-8 bytes. A rename over
the applicable limit returns `InvalidRange` without consuming the revision
or command key. Renaming the root project changes only logical metadata. `rename_project`
accepts an optional `project_slug` and optional `display_name` (at least one
is required). A non-root project follows a change of logical slug with a
physical rename only when its previous slug matched the folder leaf. A
display-only edit omits `project_slug` and leaves the leaf unchanged. On a
non-root project, `rename_folder` allows spelling-only updates that preserve
the folded leaf key (under Space-wide write authority, without recording an
alias and while preserving any custom `display_name`), and rejects key changes.
`project_aliases` records previous logical keys separately from physical
`folder_aliases`. A current key wins even when hidden.
An alias resolves only to one live, authorized project. Large alias sets,
project reference batches and disclosure lists use short reads. Canonical
checks for intervening folder events before combining batches, including
under the provider disclosure pin. A conflicting folder change invalidates
the scan. Unrelated note edits can proceed. When a batch of note or folder
references spans several snapshots, the reader checks for folder changes
and edits to requested notes between snapshots. A conflicting change or
a gap above 1,024 events requires a fresh read.

The `set_project_archived` command requires the same Space-owner management
authority (`SpaceRole::Owner`) and an expected folder revision. It changes only
that project's list visibility.
The default `ActiveOnly` list omits archived projects. `ArchivedOnly` and
`IncludeArchived` select the other list modes. Direct lookups, grants, note
labels, project slugs and independent child projects survive archival.

For `Team/Docs/guide.md` where both folders are projects, a Space-wide
reader counts the note once under Team and once under Docs. A grant to Team
alone excludes it. A reader pinned to Docs sees `Docs/guide.md`, with no
ancestor IDs or revisions above Docs. Moving Docs preserves its ID and updates
the visible paths and access checks without revising the contained notes.

### Folder pages and change reads

The filename stem `index` is reserved for explicit folder pages. Creating,
moving, trashing, restoring, purging or rolling back a folder page updates
both the covering note and the relevant folder revisions at the same command
boundary. Renaming its title keeps the reserved stem. Visible note snapshots
and recent activity carry the title, path, project, actor and timestamp from
the admitted revision and folder placement. Schema updates preserve a folder
page at its current folder and reserved stem. Activity omits erased note
metadata and can still report other changes in the same window. Delta
consumers crossing an erased command payload must resync.

The Rust `recent_activity` reader allows 128 MiB for titles and paths
across the returned changes. The ordinary change log skips those strings.
When visibility checks need deep paths, a log page can end early. Its
cursor advances through the last examined event, including hidden events.
Consumers use the continuation even when the visible page is empty.
Each `ChangeRead::Seed` page shares a 128 MiB allowance for encoded revision
metadata across visible notes and chat threads. The extra row used to detect
another page is excluded. The scan can cross several short read transactions
under the same cutoff and caller deadline. Its private position advances
over hidden rows. A public cursor points to the last delivered item and
requires another visible item. After loading the blobs, the reader checks
the extra item's current eligibility along with the page's placements.
An item that was visible only as the head must still be the head.

A direct `CanonicalStore::hydrate_cards` call
allows 128 MiB for titles, paths and previews combined. A structural read
applies the same limit across all of its pages. Visible cards count at
each requested position. Missing and hidden cards leave empty slots.
If a selected revision becomes historical during blob loading, the card
retains its selected path and also requires access at the time of writing.
When the estimate for loading a page from the index exceeds the budget,
the reader checks visibility at the same cut in Canonical before charging
the result.
Both paths use the first 320 Unicode scalar values of the trimmed Markdown
body for the card preview, preserving internal line breaks and markup.
Exceeding a budget returns `BudgetExceeded` without a partial result.

The Rust `ChatThread`, `ProjectionChatHead` and `ChatBacklink` types
share the thread title as an `Arc<str>`. Repeated references to the same
thread in a batch can reuse the string. Stored titles remain UTF-8 strings.

Search uses read-only carriers for paged seeds, complete-command increments,
exact receipt revisions, and current authorized hydration. Chat search reads
the active reachable branch and hydrates ranked candidates against live facts.
An independent `ChangeBroadcast` acknowledgement advances only after the
derived cut is durable. Purge and redaction also retire old derived index
files before acknowledgement. See [search index storage](search.md#storage).

Direct `CanonicalStore::create_space` initializes only canonical storage.
In an installation paired with Control, use [Control provisioning](control.md#space-coordination-and-revocation)
so each Space has matching admission and ownership records. A direct insert
can reserve an ID or slug without registering it in Control.

In PostgreSQL, creating a Space grants its initial writer epoch to the
provisioning runtime when storage receives the commit acknowledgement, even if
the caller has already left. If the database acknowledgement itself is lost,
direct creation reports an unknown outcome with no automatic retry. The
catalog command can replay its durable receipt. Replaying the receipt does
not issue a writer grant. Opening an existing database permits reads. To take over
writes after a restart or failover, the trusted lease owner calls
`advance_space_lease` with `ServicePurpose::Revocation` and an epoch greater
than the persisted one. The successful transition grants that epoch to the
calling runtime and resumes pending storage erasure for the Space. Cancellation
or deadline expiry before commit leaves the epoch unchanged. During commit the
outcome can be unknown. The initiating runtime publishes the grant only after
acknowledgement. Retrying the same epoch is safe on that runtime. A runtime
without a confirmed grant must request a higher epoch if the database already
contains the requested value. After acknowledgement, expiry or cancellation
returns the granted epoch while the store continues recovery. Concurrent retries
on the owning runtime share one recovery. A permanent recovery failure ends the
worker and is logged; callers still waiting receive a non-retryable failure for
the combined operation. The confirmed epoch stays in force. A failed physical retirement keeps
its durable ID. If a filesystem entry blocks deletion, its worker retries with
backoff while other restored Spaces continue. Invalid stored retirement metadata
stops the worker. After repairing the metadata, the owning runtime can retry
recovery by submitting the same epoch. A restore
grants the epoch of the new history to its restoring runtime. A process that
lost its grant must obtain a new one before writing again. Local SQLite
recovers writes under its exclusive DataRoot owner lock.

## Dual-dialect schema and history model

Both SQL dialects materialize the same ordinary B-tree tables in a single clean
schema version `1` baseline (`SQLITE_BASELINE_DDL` / `POSTGRES_BASELINE_DDL`)
and verify live database catalogs (`sqlite_master` / `pg_catalog`) against a
shared typed manifest checksum (`schema_meta`) on every startup. Unknown schema
versions, mismatched manifest checksums or unfinished bootstrap states fail
closed. Incompatible development databases and backups cannot be opened
or restored with this baseline. Use a fresh data root for a new installation.

Key schema invariants enforced directly in the v1 baseline:

- `blob_catalog` (`WITHOUT ROWID` on SQLite) tracks per-Space active publication
  IDs, ref counts and admission state. `blob_references` indexes owners by
  `(space_id, content_blake3)` and `(space_id, owner_kind, owner_id)`.
  Recovery uses partial indexes on `pending_purges (space_id)` for incomplete
  purges and `blob_retirements (space_id, retirement_id)` for pending
  retirements. SQLite startup can find affected Spaces and page through their
  retirements without scanning completed work.
  Backup uses a separate partial index on `space_id` for pending retirements
  that can affect live CAS data. A new retirement skips earlier plans while
  digest admission is open. Retries look up `blob_retirement_targets` by Space and digest,
  excluding private upload discards, and check the matching plans for pending
  work in the current history even after the last part has been deleted.
  Before local unlink, the worker rechecks the exact retirement and publication
  by primary key so earlier uploads of the same content do not slow deletion.
- `payload_owners` (`WITHOUT ROWID` on SQLite) keys erasable overlays by
  `(space_id, note_id, payload_kind, payload_id)` with a partial job index for
  job-to-note lookups.
- `chat_entries` and `chat_pending_inputs` store payloads up to `32 KiB` inline
  in SQL (while the CAS runtime enforces the `64 MiB` verified decode cap and
  `16 MiB` aggregate hydration bounds for chat content and search reads);
  `chat_entries` also stores `compacts_through` for compaction cuts,
  `branch_egress_json` and `egress_anchor_seq` for monotonic branch disclosure
  scopes (loaded in O(1) by anchor sequence at append time, decoded under a
  shared `8 MiB` cross-Space aggregate anchor cap in `acquire_egress`, and
  checked for semantic monotonic containment and `human_origin = 0` on
  untrusted archives, restore, and `fsck`), partial index
  `idx_chat_entries_compaction`
  (`WHERE kind = 'compaction' AND checkpoint_stale = 0`) for branch compaction
  lookup by `entry_seq` alongside `idx_chat_entries_thread_compaction_created`
  for creation-sequence scans, and `redacted_at_seq` (indexed per-thread by
  `idx_chat_entries_thread_redacted` and Space-wide by
  `idx_chat_entries_redacted_change`) for temporal redaction checks;
  `chat_pending_inputs` records `cancelled_by_run_id` (indexed by
  `idx_chat_pending_inputs_cancelled_by_run`) to return exact run-cancelled
  pending IDs across handoffs and `Cleared`/`Changed` retries while excluding
  dismissed inputs; `chat_proposals` stores typed tool proposals in SQL rather
  than sentinel-framed message text; `chat_threads` records `active_run_epoch`
  and `active_run_generation`; `chat_entry_note_refs` indexes each note
  reference's source creation sequence for fixed-cut scans; `COLLATE "C"` aligns
  keyset pagination across SQLite and PostgreSQL.
- `collab_checkpoints` tracks per-note collaboration watermarks alongside
  `collab_sessions`, and `backup_holds` carries `owner_generation` fencing.
- Singleton `SpaceKind::Instance` uniqueness is enforced in the schema;
  abilities live as ordinary `DocClass::Skill` Markdown notes under
  their own catalog folders. The partial index `idx_note_heads_active_skills`
  supports bounded active-skill counts and catalog scans.
- When opening a local SQLite database during schema bootstrap, the runtime uses
  file-backed temporary storage and switches the serving writer back to
  in-memory temporary storage once bootstrap commits.

The canonical store implements `ControlCatalogPort`. Account provisioning and
lifecycle changes store a compact receipt keyed by owner, actor and command key
in the transaction that changes the Space. Control derives this internal key
from its durable operation ID, independently of client key retention.
Receipts retain the request digest
and resulting Space identity, history and cutoff, including after restart.
The caller can replay a pending control operation after losing the canonical
response. Reusing the key with a different payload is rejected. Rebinding a
Space's history invalidates receipts issued for its earlier incarnation.

The baseline includes private Desktop binding generations, path-indexed
observations, and durable purge handoffs. The writer checks the current
history, binding, canonical revision, and observed path while accepting a
filesystem mutation. A purge records its pending filesystem work in the same
transaction as the permanent purge fence. A restored history invalidates the
authority of old path stamps. The binding keeps its original history until
the desktop explicitly rebinds the directory.
A worker holds an exclusive lock in the private data root from before
binding selection through shutdown. Stop it before changing vaults.

The private journal groups binding generations by Space. It tracks the
original owner and both file identities through a move or replacement,
including any pending withdrawal. If a file matches an unresolved operation,
the worker checks each matching owner's purge fence. The import transaction
rechecks these owners alongside the file's claimed ID and the new note ID.
This also protects displaced plaintext after a rebind or a save that removes
the identity header. Only the current generation can resume file operations.
Opening the journal discards unfinished temporary writes. A full seed
reclaims move and conversion names once their owners are absent from
observations, active conversions and pending operations.
The last operation for a path remains in the journal until its conflict
has been cleared durably. A failed cleanup that retains a displaced file
cannot turn a later disappearance into proof of deletion.

SQLite indexes the complete portable path key. PostgreSQL uses a bounded
prefix and a BLAKE3 digest to keep long keys within the B-tree entry limit.
Both backends compare the complete key for ownership and page ordering.

The vault reads individual Markdown files up to the canonical 64 MiB limit,
including the projected identity header. Imports and edits that cannot fit
the identity within the YAML or document limits produce a local conflict.
The file stays on disk and the previous revision remains current until a
valid save. Other notes keep syncing. When several files claim the identity of a
missing note, the original binding stays in place until the move is unambiguous.
An active collaboration room holds the published filename. The synchronizer
checks the pin on startup. If a room blocks a disk edit, move or deletion
before commit, the worker retries that path after release while other notes
continue syncing. A closed room can still have edits awaiting settlement.
The worker checks the room state and checkpoint flag for the blocked note
without loading its snapshot or update log.

For a file without an identity header, a sequence of paired rename events
must lead back to the same file identity and the current database binding.
An intermediate name can be temporary or already reused. If a later watcher
window has pending changes to a path or its parent, the worker waits for
those events before importing the file or editing the note bound there.
A rename over another note's path must preserve both revisions.
The canonical writer resolves or creates each folder under that binding in
one command. The vault reuses resolved folders during the current pass.
If the original directory cannot be inspected, the worker defers the
possible move until it can distinguish a move from a copy.
The private journal also keeps a rename pair across restarts if the
destination cannot be read yet. If several moves reuse a destination,
the worker checks the file identity against each possible source before
admitting a headerless move. It retires obsolete intermediate names once
the continuation has been recorded.
When a folder's spelling changes on Linux, each confirmed file moves
individually. The previous directory and unrelated files stay in place.
If canonical renames exchange multiple occupied names while offline, the
worker checks all bindings and file stamps before freeing one name through
the withdrawal journal. An external edit or a room pin pauses the exchange.

An unreadable or nonportable Markdown name or folder makes the inventory
incomplete. The worker continues syncing accessible files and waits for
complete coverage before inferring deletions. A blocked conversion retries
when the affected path or canonical state changes, or on reconciliation.
The worker reuses the pending file evidence between polls. A new purge fence,
a change to the affected path or successor, and a full reconciliation refresh
that evidence. The writer validates each admission against current SQL state.
During reconciliation the worker merges bounded ID pages from each readable
class and the binding's prior publications. The class index lets a worker
withdraw previously published files without repeatedly scanning hidden notes.
It reads one current, authorized carrier at a time
and replays changes from the sequence recorded before the scan.

Desktop publishes ordinary and encrypted notes as Markdown. The accepted
field schema at `.notarium/fields/schema.yaml` and explicitly bound, readable
Skill notes in `.abilities/<slug>.md` (Space or non-root project at any valid
depth) and `.project-abilities/<slug>.md` (root project) are one-way
outputs. Manual edits to these files remain on disk and surface as conflicts.
They cannot modify the schema or authorize a Skill write. Moving a manual
edit aside frees its name for a newer authorized revision, including
on the first sync after an offline change. A blocked rename keeps the
former publication under observation.

The materializer publishes new files exclusively and uses an atomic namespace
operation for replacements. Each new name requires a fresh check for case and
Unicode aliases in its parent directory. The chosen Markdown vault and private data root
remain separate. A displaced file with uncertain ownership or stability stays
available for recovery without holding the live path open. On Linux and macOS,
the adapter parks it in private recovery when the roots support an atomic
same-volume move. Windows private directory creation, existing-file replacement
and conversion fail closed with `Unsupported` until native Windows support is
implemented. When an earlier
shared capture can no longer be found at its exact path, the vault retains its
recovery record and reports the capture without a confirmed location. On macOS,
an atomic exchange publishes the replacement while the private archive
retains the displaced inode. Ordinary replacements report retained captures in
vault status. Conversions return
`CleanupPending` while disposal is unconfirmed, including when a displaced
file disappears during recovery. If an intermediate conversion reappears
after its successor was planned, recovery records the verified file identity
in that plan before retiring the earlier operation. The archive writes no
plaintext copy.
`Complete` requires safe retirement of the displaced inode.
Rebinding does not certify publication or cleanup in the previous directory.
A replay reports outstanding work there without touching that directory.
Before submitting an uncommitted conversion, the worker probes the recovery
volume again, including on restart. In a sticky Unix directory the
worker requires ownership of the directory or the target entry.
On Linux the worker also checks the source, target and private recovery
directory for immutable or append-only flags and incompatible inherited
project IDs. An encrypted fscrypt recovery directory requires the same
encryption policy on the displaced file. Conversion requires a filesystem
that exposes these attributes and permits renames between the two directories.
The journal preserves a request with an unknown commit outcome for replay.
The replay carrier is stored alongside its record in the private data root.
Portable paths are limited to 32,760 UTF-8 bytes and the local filesystem
limit also applies. Journal records and reserved material records are
both bounded to 128 KiB to cover nested project paths.
A definitive rejection ends the request, even if a conflicting name later
becomes available.

After a backend event loss, the worker reinstalls its recursive watch before
reconciling. Linux also refreshes the watch on a changed directory before
scanning it, since it may have been inaccessible at creation time.
If watch limits or an inaccessible subtree prevent coverage, the worker
polls through the vault root until it restores the native watch. Each pass
checks accessible Markdown files, pending destinations, published Skills
and the field schema, even when size and modification time are unchanged.
Inferred Trash and ordinary purge acknowledgement
wait for a complete inventory with native notifications. Imports and
publications at accessible paths continue.

Catalog reads use current grants and canonical folder ancestry. Keyset cursors
bind the catalog revision and filters. Account and project memory categories
identify stable AgentMemory notes in the personal root or project folder.
The writer records the immutable target and category in the note head and
revision. Account memory and root-project memory can share a parent. Their
default file stems are `memory-<category>` and `project-memory-<category>`,
respectively. Renaming a file preserves the binding. Moving a bound note
to another folder is rejected. Hard purge clears the slot fields and leaves
the stable ID fenced against recreation. The purge fence records one bit
indicating whether the note held project memory. This lets a retried purge
check the current project grant without retaining the slot owner or category.
Inspecting a memory category returns its current revision when the caller holds
`AgentMemory` read consent and an active slot exists, or `None` when the slot is
absent/undone or the caller only holds blind `AgentMemory` write permission (in
which case writes must use unconditional `CreateIfMissing`).
Appending an observation can create the category and set its optional summary
in the same canonical command. An append that omits the summary preserves it.
After rollback undoes the creation of a category, the next observation starts
a fresh carrier at its stable note ID. Manually trashed categories require
an explicit restore.
The writer checks explicit revision or absence predicates and replays its
receipt only while the memory slot remains authorized.

Abilities are ordinary Markdown notes (`DocClass::Skill`) with YAML frontmatter
for kind (`role` or `skill`), description and linked skills. Each catalog admits
up to 512 active skills and roles combined.

| Scope | Catalog path |
| --- | --- |
| Space or Instance | `.abilities/<slug>.md` at the Space root |
| Root project | `.project-abilities/<slug>.md` at the Space root |
| Non-root project | `<project path>/.abilities/<slug>.md` |

The root name `.project-abilities` is reserved even before the root is marked.
Only ability authoring can create that catalog. Folder moves and renames
cannot transfer contents across the two root catalog boundaries.
Catalog helpers (`list_space_abilities`, `ability_summary`,
`pin_schedule_abilities`) inspect live ability notes and pin exact
note revisions for runtime activation and scheduled Keepers without mutating
branch taint on metadata lookups. A project Keeper with an explicit grant
to a Space skill can read it without obtaining the containing folder ID.
Note snapshots, metadata and seed pages omit that parent.

Mutation conflicts carry a current revision or room details only after the
store checks the caller's access to that resource. Batch items use the same
rule under their writer savepoints.

- **Scoped history:** Every Space owns `(SpaceId, HistoryIncarnation)` and a
  stable root `FolderId` (`parent = None` normalizes to `root_folder_id`).
  `SpaceSeq` is checked against signed 64-bit bounds without wrapping.
- **Immutable revisions and command-end cuts:** `revisions` stores complete
  immutable MessagePack metadata snapshots (`RevisionMetadataEnvelope`) for
  notes, folders, schemas, view rank overlays and chat threads.
  All revision metadata envelopes (`RevisionMetadataEnvelope`) have a uniform
  4 MiB limit on both write and read, and note titles enforce the
  [64 KiB note title limit](syntax.md#note-titles) on both encode and decode.
  Chat creation reserves room inside that limit for the largest encoded
  entry sequence and taint mask so later appends can advance the head.
  Other MessagePack messages keep the 4 MiB default or their own smaller limits.
  Every row written by an atomic command shares `visibility_seq` equal
  to that command's `CommandSeqRange::end()`. Historical reads select
  `visibility_seq <= cutoff` via `(space_id, entity_type, entity_key, visibility_seq DESC)`
  after verifying that `cutoff` is `0`, `spaces.last_seq` or a committed
  `change_commands.last_seq`; mid-command cutoffs return `InvalidCutoff`.
- **Gapless change log, folder effects, and erasable payloads:** `change_log`
  records gapless ID-only envelopes across `[1, last_seq]`, storing a 1-byte
  `folder_effects` bitmask (`physical_path_changed = 1`,
  `project_boundary_changed = 2`, `project_metadata_changed = 4`) on folder
  events so Search and Vault distinguish metadata-only project renames and
  intra-project moves from physical path or project-boundary changes.
  Unchanged folder `move`, `rename`, and `rename_project` commands commit a
  receipt-only `command_receipts` row at `current_effective_cut` without
  allocating a synthetic `change_log` event. Active sibling paths enforce the
  portable physical namespace across all canonical write paths and archive
  verification: an active note `guide` (serialized as `guide.md`) cannot
  coexist with an active folder `guide.md` in the same parent. Bounded semantic
  overlays (`EffectEnvelopeV1`, at most 8 notes and `<= 64 KiB`) live in
  erasable `change_payloads` indexed by `payload_owners (space_id, note_id, payload_kind, payload_id)`.
- A scoped change feed checks current authority and the command-end location
  and class of each resource. A Board rank also requires access to its View.
  Scoped subscribers receive `AwaitProjection` for a multi-note overlay. Their
  cursors and safe acknowledgments still advance across all scanned events.
- Historical carriers and hydrated cards retain both the recorded and current
  access facts. Search, projection and provider egress require an active
  document at both boundaries. An authorized explicit read can still open a
  retained revision after the note moves to Trash.
- PostgreSQL subscribers check their Space's durable head once per second while
  waiting for a notice. Local commits still wake subscribers immediately. A
  changed incarnation or erased payload directs the subscriber to resynchronize.
- **Trailing large BLOBs:** `collab_sessions` places `yrs_snapshot_blob` as the
  final column so room-state and lease precondition checks read inline tuple
  headers without traversing overflow pages.

Projection readers use purpose-scoped canonical pagination and the current
Space owner's `LiveLifecycleFence` (which enforces an O(1)
`required_erasure_seq <= projected_seq` visibility gate after any `Purge` or
`RedactChatEntry`). PostgreSQL installations additionally maintain a
non-portable `projection_space_owners` runtime coordination table excluded from
backups for single-Space writer ownership and draining. Chat
thread reads enforce a single unified `Personal`-thread owner and
`ChatAudience::Shared` policy across `ChatPort::read_chat`, change visibility,
and projection backlinks. They maintain a separate derived database and
checkpoint cache. See [structural projections](projections.md).

## Content-addressed storage and crash-safe purge

Logical blob identities are 32-byte `BLAKE3` digests over raw uncompressed
bytes, compressed with Zstd level `3` and tracked per Space in `blob_catalog`,
`blob_publications`, `blob_parts` and `blob_references`.
Each retained owner that refers to a publication contributes a reference row.
Multiple revisions can therefore share one stored blob. The writer updates the
catalog count and its references in one transaction. Purge can release the
erased owner's references by key, and recovery can check the count against
the surviving references. The reference index grows with retained ownership.

In a physical sizing fixture with 50,000 notes in 64 Spaces, 20 retained
revisions per note produced one million owner rows. The table and its three
indexes occupied 537.7 MiB on SQLite 3.51.3 and 585.5 MiB on PostgreSQL
16.16. The indexes accounted for 331.6 and 348.5 MiB, respectively.
Both engines used the owner index to release one note's 20 references and
the digest index to count the surviving references. Blob data, other
relations, WAL and backups require additional disk space.

### `LocalZstdV1`

Local blobs mirror the cloud publication model by keying immutable files by
unique `publication_id` under `blobs/<space_id>/<shard>/<publication_id>.zst`
(where `<shard>` is the two-hex-digit FNV-1a-32 fold of `publication_id`),
accessed strictly through capability-confined `cap-std` directory handles
(`O_NOFOLLOW` / symlink rejection on every component):

1. Stage each compressed frame in a same-filesystem `blobs/.staging/*.tmp`
   file and flush its data (`fdatasync` / `F_FULLFSYNC`). For bulk writes,
   the writer opens deferred files in groups of up to 128 and closes them
   after each flush. Publication waits for every group to finish.
2. Create a session-scoped crash-intent marker
   `blobs/.staging/pub.<space_id>.<publication_id>.inflight` recording the
   opened SQLite database's `schema_meta.open_session_id`. Sync the marker file
   and, on Unix, the staging directory before publishing. Hard-link the
   synced inode to `blobs/<space_id>/<shard>/<publication_id>.zst` without
   replacing an existing file, then remove the temporary name. If that
   removal fails, abort publication and undo the new link. Keep the crash
   marker until removal of the new link is confirmed. The local CAS
   filesystem must support hard links.
3. Coalesce and `fsync` modified shard/staging directories before SQL `COMMIT`.

Because each publication uses a unique immutable path, concurrent staging and
retirement never collide on the same filename without requiring an in-process
digest lock table or `.quarantine` directory. Reads resolve the active
`current_publication_id` from `blob_catalog` and verify regular-file metadata,
compressed frame integrity, uncompressed byte length and full `BLAKE3` digest
(failing closed on corruption or missing active files). Security `Purge` and
explicit zero-ref retirement immediately unlink retired publication files and
sync their shard directory. Newly published, uncommitted files from rolled-back
batches or late revocations are unlinked immediately after SQL rollback, and
committed publications clear their `.inflight` marker best-effort after commit.
At startup under `DataRootOwnerLock`, orphan GC inspects only `.inflight`-marked
publications: committed publications retain their `.zst` blob and clear their
marker, while an uncatalogued marked publication is unlinked only when its
recorded `open_session_id` matches the opened SQLite database's
`schema_meta.open_session_id` (leaving unmarked, empty, backup-snapshot, or
foreign-session blobs and markers intact). An unlink or synchronization
failure stops startup so the next open can retry under the same session.
After a successful sweep, startup rotates
`schema_meta.open_session_id` before opening writes (and hot SQLite backups
clear `open_session_id` to `NULL`). A directory enters the shard cache only
after its parent directory has been synced, and shutdown drains and permanently
closes the local CAS operation gate before dropping cached descriptors and
releasing `DataRootOwnerLock`.

### `S3ChunkedV1`

Cloud blobs decouple logical `ContentDigest` from physical object keys so
retirements and re-uploads never collide:

- Raw payloads are split into independently Zstd-3-compressed chunks of at most
  `4 MiB` raw bytes (an empty payload produces one valid 0-byte Zstd frame).
- Each publication receives a unique `publication_id` and registers immutable
  part keys (`<prefix>spaces/<space_id>/cas-v1/<publication_id>/<part_index>`) in
  PostgreSQL *before* issuing external `PUT` requests.
- Every data `PUT` requires `If-None-Match: *` with signed `Content-Length` and
  `x-amz-content-sha256`. Multipart upload APIs and `CopyObject` are never used.
  On `412 Precondition Failed` or ambiguous transport EOF, the adapter performs
  an origin `GET` and cryptographically verifies the stored frame before sealing.
  In an `Enabled` bucket a new part needs an exact non-null version ID from the
  write response or a verified origin read.
- Two immutable v1 bucket modes are supported (`NeverVersioned` and `Enabled`);
  `Suspended` bucket versioning and live `NeverVersioned -> Enabled` mode drift
  are rejected fail-closed (explicit `versionId=null` object deletes are never
  issued), and startup runs a conditional write conformance probe
  (`If-None-Match: *` duplicate `PUT` must reject).
  Startup and part reconciliation send each conditional write once. If the
  following origin read encounters a transient transport error, the adapter
  can repeat that GET once within the original timeout. A received status or
  payload is evaluated immediately.
- During retirement, the publication transitions to `Retiring`, blocking new
  part registrations or reference binds, writes a permanent nonsecret normal
  object (`NOTARIUM_RETIRED_BLOB_V1`) over every registered part key (including
  registered-but-unsent keys) instead of relying on S3 `DeleteMarker`s, and—on
  `Enabled` buckets—enumerates `ListObjectVersions` to issue exact non-null
  `versionId` `DELETE` calls for prior data versions while preserving the
  terminal marker.
  A retry in a versioned bucket reuses an existing current marker for the
  same Space, publication and part, even across retirement plans. If recovery
  and a command replay overlap, a data version can disappear between
  listing and reading it. The writer skips a missing version only after a fresh
  listing of that key confirms its absence. Before confirming retirement, the
  writer verifies that every remaining version is a terminal marker, including
  the latest version.

Bucket versioning mode is fixed for the lifetime of a v1 bucket. If a bucket's
versioning state drifts mid-flight (such as enabling versioning over existing
unversioned `versionId=null` objects or suspending versioning), retirement fails
closed rather than issuing ambiguous `DELETE ?versionId=null` calls.
An explicit never-versioned policy likewise rejects a bucket that has enabled
versioning.

### `Purge` and `MintAndPurge`

Irreversible erasure executes as a crash-recoverable 3-phase protocol:

1. Commit durable `revision_purge_fences` and `pending_purges` (plus the atomic
   encrypted replacement note in `MintAndPurge`) while rejecting active backup
   holds in the same Space lock, and immediately advance `LiveLifecycleFence`'s
   `required_erasure_seq` so derived readers wait for asynchronous catch-up.
   On restart, replay before projection admission can only establish a lower
   bound from the receipt. Admission loads the durable batch tail from
   `spaces.erasure_batch_seq` before permitting delivery.
2. Physically erase owned rows and blobs across `revisions`, `note_aliases`,
   `collab_sessions`, `collab_update_log`, note-derived `content_jobs`,
   `change_payloads` (`erased_by_purge = 1`, which surfaces `PurgeResync` to
   lagging consumers without breaking `change_log` continuity), move any
   `vault_observations` witnesses for the purged note into `vault_handoffs`
   (preserving only the minimal file/path evidence and `ancestors_json TEXT NOT NULL`
   folder chain needed for withdrawal, stale-move validation, or
   encrypted-successor handoff without retaining carrier bytes; folder renames
   and stale-move observation confirmations guard commit under a synchronous
   `watch_fence` checked before SQL commit), sanitize
   `command_receipts`, and complete local unlink + `secure_delete = ON`
   overwrite or S3 retirement fencing.
3. Mark `pending_purges` completed (`revision_purge_fences` remain permanently
   enforced ahead of historical reads, cold seeds and card hydration).
   SQLite startup resumes pending purges and standalone blob retirements. For an
   existing PostgreSQL Space, the incoming writer must acquire a higher epoch
   with `advance_space_lease`.
   Recovery reads pending commands in bounded batches and checks out a new
   read transaction for each batch. A caller that loses the acknowledgement
   can retry with the original key.

Shared blobs that remain referenced by independent live notes or chat entries
retain their active references, and historical external backups created prior to
purge remain outside online storage erasure.

## S3 compatibility matrix and release acceptance

A single pure-Rust S3 adapter supports configurable endpoint, region, bucket,
path-style or virtual-hosted addressing, static or session-token credentials and
custom root CAs without per-provider forks.

| Tier | Services | Status and protocol notes |
| --- | --- | --- |
| Mandatory release targets | Amazon S3 (general-purpose), MinIO Community (`RELEASE.2025-10-15T17-29-55Z`, commit `9e49d5e7a648f00e26f2246f4dc28e6b07f8c84a`), Yandex Object Storage | Offline CI runs against the source-built MinIO Community fixture and deterministic delayed-I/O fault doubles. Upstream `minio/minio` was archived on 2026-04-25; commercial MinIO AIStor is a distinct edition and does not substitute for CE verification. Live cloud release claims for AWS S3 and Yandex Object Storage require running `live_s3_acceptance` against disposable buckets. |
| Primary self-hosted & cloud research candidates | Ceph RGW, SeaweedFS, Garage, RustFS, Cloudflare R2, Backblaze B2, Wasabi, DigitalOcean Spaces, Hetzner Object Storage, OVHcloud Object Storage, Scaleway Object Storage, Selectel S3, VK Cloud Object Storage, Timeweb Cloud S3, Akamai/Linode Object Storage, Tigris, Vultr Object Storage, IDrive e2 | Research coverage motivating `S3ChunkedV1` design (for example, Garage and R2 motivate first-class `NeverVersioned` support; Hetzner documents that conditional writes are unsupported on versioned buckets; Scaleway's non-conditional multipart parts motivate single-`PUT` chunking). Each candidate requires release-pinned runtime verification before claiming production support. |
| Extended enterprise & gateway inventory | IBM COS, Oracle OCI, Alibaba OSS, Tencent COS, Huawei OBS, Storj, IONOS, Cloudian HyperStore, Scality RING/ARTESCA, NetApp StorageGRID/ONTAP S3, Dell ECS/ObjectScale, Pure FlashBlade, OpenStack Swift+s3api, Apache Ozone S3 Gateway, Supabase Storage S3 API | Tracked in compatibility architecture; gateway layers (Ozone, Supabase, Swift+s3api) require independent verification from underlying object stores. Google Cloud Storage XML interoperability and Azure Blob are separate non-generic profiles. |

Without live credentials, `live_s3_acceptance` never reports `PASS`; it prints a
structured JSON report with `"status": "UNVERIFIED"` and exits with code `2`:

```sh
sh .devkit/runtime/devkit.sh cli exec --component apps/api --network none -- \
  cargo run --locked --offline -p notarium-canonical --example live_s3_acceptance
```

To execute live disposable-bucket certification against the real Cloud
PostgreSQL + S3 profile (with `--network bridge` and dedicated non-production
`NOTARIUM_LIVE_S3_PROVIDER`, `NOTARIUM_LIVE_S3_ENDPOINT`,
`NOTARIUM_LIVE_S3_REGION`, `NOTARIUM_LIVE_S3_BUCKET`,
`NOTARIUM_LIVE_S3_BUCKET_MODE`, `NOTARIUM_LIVE_S3_ACCESS_KEY_ID`,
`NOTARIUM_LIVE_S3_SECRET_ACCESS_KEY`, `NOTARIUM_LIVE_S3_PG_URL`, and optional
`NOTARIUM_LIVE_S3_PREFIX` / `NOTARIUM_LIVE_S3_SESSION_TOKEN` /
`NOTARIUM_LIVE_S3_ADDRESSING` / `NOTARIUM_LIVE_S3_UNIX_SOCKET`), run the same
example against an isolated bucket prefix; it creates a disposable
`test_live_s3_*` PostgreSQL schema for the run, drops it on clean completion or
pre-upload failure, and preserves it if `create_note` or `delete_note(Purge)`
fails so pending S3 staging or purge recovery journals remain inspectable and
recoverable.

## Batch writer, WAL coordinator, domain invariants and backup

- **`WriteBatchActor`:** Bounded mailbox (`4,096` commands / `256 MiB` staged
  bytes) flushes every `2 ms` or `64` items without waiting for a minimum batch
  at low load. Phase 1 performs parallel syntax parsing, patch application,
  Zstd-3 compression and CAS staging. Phase 2 executes through a single `sqlx`
  writer path on both backends—one SQLite writer transaction (or per-Space
  serialized PostgreSQL batch transactions under `SELECT ... FOR UPDATE` on
  `spaces` and `active_epoch` lease checks) with per-item `SAVEPOINT` isolation
  so domain conflicts roll back only the failing item without creating `SpaceSeq`
  gaps. Unsequenced administrative writes and collaboration room transitions
  serialize through the same actor as standalone entries rather than a separate
  auxiliary writer queue. Preceding items in the same batch advance a virtual
  per-Space `effective_cut` immediately, preventing intra-batch semantic
  phantoms.
  A filename pin reported by the registered room owner defers the same fresh
  note move through either entry point. A retained move receipt can still be
  replayed. Metadata-only moves preserve an unpinned room's carrier lineage.
  For accepted mutation shapes the writer binds applicable predicates and
  canonical input to the caller's command hash. Single and batch forms share
  that fingerprint. Reusing the key with different supported predicates returns
  `IdempotencyKeyReused`. See the mutation preconditions in
  [Core contracts](core-contracts.md#mutation-preconditions).
  A batch note edit uses its requested base digest and the head visible at its
  savepoint. Link appends derive their base from the current source. `link_many`
  submits distinct sources together and starts a new transaction when a source
  repeats. An admitted item or group stays with the actor when cancellation or
  a deadline ends the caller's wait for its acknowledgement. An unavailable
  reply has an unknown commit outcome. A group can be retried by key when
  every item has an idempotent identity. Link, memory append, schema publication and
  room carrier settlement share a caller deadline across lookup, payload
  preparation and writer acknowledgement. A purge interrupted after its
  logical deletion retains its recovery record for retry.
  Standalone room transitions accept commit permission once, after their
  transactional checks and immediately before SQL commit. Expiry, cancellation
  or caller drop before that point rolls back the transition. After that point
  the runtime owns commit and fence synchronization. A caller that loses the
  reply reconciles the session or lease before issuing another command. If a batch encounters an operational
  error after any successful item, or an item's commit outcome is unknown,
  retry with the same command keys.
  The returned commit effect is `Unknown` in both cases.
- On Linux, canonical SQLite requests the no-access-time inode flag on the
  managed `v1/` database directory before opening the database. On ext4,
  newly created files inherit it, including WAL and shared-memory sidecars.
  Existing files keep their individual timestamp policy. Filesystems that
  decline the request use their normal timestamps. To inspect the deployed
  policy on ext4, run `lsattr -d` on the directory and its database files.
- **`SqliteWalCoordinator` and `SqliteFastReadPool`:** Ordinary SQLite reads
  enter through a bounded reader gate with a monotonic `< 250 ms`
  progress-handler deadline (`248 ms` default) and guaranteed worker-snapshot
  rollback/close if a caller drops its future. Native reads use the caller
  budget while waiting for a worker and while verifying local CAS publication
  files after closing or outside contention, without a digest lock table.
  Returning the connection to the pool revokes that checkout's interrupt handle.
  A background loop runs `PASSIVE` checkpoints during idle ticks (`15 ms` cadence)
  and uses a 250 ms budget to drain readers and acquire the writer for a
  `RESTART`/`TRUNCATE` checkpoint (512 MiB soft / 896 MiB high watermarks).
  An explicit caller deadline includes admission, checkout, and the read itself.
  Without one, the default allows one configured reset interval plus one read
  interval (498 ms by default). Once admitted, the no-budget path allows at most
  one read interval for checkout and SQL. The active snapshot retains its own cap.
  Reader admission reopens when the checkpoint finishes or the reset budget
  expires. A slow checkpoint retains its writer connection and safe point until
  SQLite returns. The store finishes an admitted manual checkpoint even if the
  requesting task is cancelled. SQLite coordinates new readers with the
  active checkpoint.
  `WalTelemetrySnapshot.max_reset_reader_gate_ns` records the actual admission
  pause and `reset_gate_overruns` counts closures over budget.
- **Hierarchy, boards and semantic rollback:** `MoveFolder` updates only the
  moved folder row (`0` descendant row writes) under cycle checks and per-Space
  serialization. Authorization inspects the subtree for folder locks and
  project boundaries. Space-wide writers with every document class and
  `AbilityWrite` skip the note check. For other writers, the store checks
  `idx_note_heads_non_user_docs` for every class except `UserDoc` in the
  branch, including trashed notes. A profile still belongs to the Space,
  and a skill requires `AbilityWrite`. If the writer cannot edit `UserDoc`,
  the store also checks for the first such note in the subtree. Both drivers
  look up children by parent at each depth. The lock check also computes
  subtree height. A move adds that height to the new depth and rejects any
  path beyond 256 levels, including paths in the trash. A restore separately
  probes indexed children up to the first forbidden depth. `move_board_card`
  is restricted to non-agent callers (humans and bearer tokens) and maintains
  `<= 16`-byte `sort_rank_lexo`
  keys via windowed Packed Memory Array (PMA) rebalancing that updates physical
  `rank_rev_id` without overwriting semantic `placement_revision` provenance.
  Agent runs move cards across columns by editing note frontmatter directly, so
  shared manual board ordering stays human-owned.
  `rollback_agent_run_by_id` spends one caller budget across optional room
  reservations (when live collaboration rooms or fences are present in the
  Space), retries and writer admission. Cancellation before writer admission
  leaves the command uncommitted. A queued command can finish after its caller
  stops waiting. An ambiguous acknowledgement returns `Unknown`; retrying with
  the same command identity recovers the durable outcome. Inside a single writer
  transaction, `rollback_agent_run_by_id` verifies live authorization on touched
  notes and their pre-run destinations. Both execution and receipt replay
  require active ancestor folders. Rollback skips notes with later manual edits or
  active rooms, locks closed-room fences, applies `Trash`-first slug
  deconfliction atomically, removes rank overlays for retired notes/views,
  synchronizes folder covers, and restores pre-run
  content and timestamps. Restoring a note to a different folder requires write
  access to both its current and restored placement and document class.
- **Collaboration room ownership.** A PostgreSQL writer takeover fences active
  rooms in the same transaction that advances the Space writer epoch. The
  successor recovers the stored snapshot and durable updates under the room
  fence. A new room installs its initial snapshot when opening its lease.
  The batch writer checks the active lease, lineage and writer authority
  when adding peer updates to `collab_update_log`. The room waits for a
  known durable append before publishing the update and ACK. Retrying an
  uncertain append uses the same scope, lease, sequences and bytes.
  Checkpoint and close compact the log when given a snapshot and inclusive
  `compacted_through_update_seq`. The watermark advances in lease and update
  sequence order. Sequence zero in the new lease can cover earlier leases
  after their tail has been replayed. An ordinary checkpoint at an equal
  watermark accepts the same snapshot bytes. A room-owned canonical command
  may commit a changed snapshot with its revision at the existing watermark.
  Direct carrier changes, including schema-note changes, wait for an
  authorized settlement covering the pending updates. A clean close permits
  direct changes to advance the lineage. The storage executor owns admitted
  work and reconciles ambiguous room transitions under the Space lock.
  [Live collaboration](collab.md#carrier-and-durability)
- **Job pagination, claiming, and visibility.** `content_jobs` stores a 5-bit
  `required_classes_mask` (including `EncryptedNote` whenever plaintext
  `Export` touches an encrypted note) backed by seven generic access indexes:
  `idx_content_jobs_created_seq` and `idx_content_jobs_state_created_seq` for
  full-access `list_jobs`,
  `idx_content_jobs_mask_created_seq` and `idx_content_jobs_state_mask_created_seq`
  so restricted callers union covering per-submask key seeks (materialized and
  PK-joined for at most `limit + 1` winners) without scanning hidden rows, plus
  partial indexes `idx_content_jobs_queued`,
  `idx_content_jobs_running_lease` (keyed by `(space_id, lease_until_ms, created_seq, job_id)`),
  and `idx_content_jobs_running_created` (keyed by `(space_id, created_seq, job_id, lease_until_ms)`)
  so `claim_next_job` probes up to 65 expired running leases via
  `idx_content_jobs_running_lease` without scanning live leases and falls back to
  an exact FIFO seek on `idx_content_jobs_running_created` bounded by
  `created_seq <= max_seq` only on large outage backlogs (when no earlier queued
  job caps `max_seq`, this fallback scans earlier active running leases linearly
  until the first expired lease). Compact table `space_job_progress_versions` (at most 32 mask rows
  per Space, bumped on heartbeat progress changes) backs `job_progress_digest` in
  O(1) without scanning `content_jobs`.
  Archive workers use class-specific partial indexes for queued and reclaimable
  jobs. Workers compare the first lease in index order from each reclaimable
  range with the oldest queued job by creation sequence and job ID. PostgreSQL
  skips locked rows within each range. The stored Space epoch fences a worker after takeover, even before
  its original lease expires. Export downloads use a separate partial index for
  successful jobs whose payload is still readable. See [archive jobs](archive-jobs.md).
  `list_jobs` filters caller-readable jobs in a single keyset query with no
  unbounded scan, and cursor continuations fail closed (`CursorStale`) if the cut
  advances, caller `read_classes` changes, or a heartbeat changes progress
  visible to the query. Consumers can open a new read at the current cut.
- **Chat DAG and pending queue:** `chat_entries` enforces a `256 KiB` UTF-8
  per-entry payload cap, stores `<= 32 KiB` messages inline, and transparently
  stages `> 32 KiB` payloads into verified CAS inside `append_chat` and
  `submit_user_chat_input` without a separate client staging protocol. Verified CAS
  enforces a `64 MiB` hard raw-size ceiling on write, during S3 manifest
  pre-checks and before Zstd decompression, and chat hydration checks per-read
  byte budgets before decompressing each blob.
  A leaf window follows at most one parent per returned entry and issues
  zero writes. For a distant `before` cursor, ancestry validation first walks
  fixed jumps of 256 levels, then 16 levels, then individual parents. For a
  depth difference `d`, this takes up to `d / 256` full jumps plus at most 30
  shorter hops before reading the requested window. `chat_pending_inputs`
  enforces a 16-item per-thread queue (`Full` without a mutation receipt on the 17th item). Queue admission checks the
  thread, write authority and available space before staging a large body and
  again at commit. Local publication follows admission. For S3, each new upload
  records its own cleanup intent before the first conditional PUT. The winning
  bind removes that intent atomically. The store's executor cleans up abandoned
  uploads even when a caller closes its executor. A lease takeover adopts
  older private uploads. Retrying the same lease leaves that generation's
  active uploads with their owners.
  Tool proposals are stored in the typed `chat_proposals` SQL table and read
  via `ChatPort::read_chat_proposal` under interactive `DirectHuman`
  personal-owner authority (separate from `ChatPort::read_chat`, which reads
  chat entries). Proposal
  application rechecks the matching model/tool records and proposal row in the
  target writer transaction. A queued input keeps its original author. If a peer intervened
  on the selected branch, the transaction records that fact along with the
  consumed entry. Log and seed listings apply live and historical thread
  visibility, including owner and Keeper log checks.
  `redact_chat_entry` applies the same thread and taint checks on first execution
  and replay. It erases target entry content, preserves DAG ancestry, stamps
  `chat_entries.redacted_at_seq`, and invalidates and clears the stored bodies
  and CAS references of all descendant `Compaction` entries.
  Direct reads, history windows and command replay suppress stale summaries.
  An independent entry that owns the same digest keeps its content. Removing the
  last owner closes peer reads and records retirement in the redaction transaction.
  An active backup hold can retain the physical bytes.
  The committed receipt remains available within the caller's remaining budget.
  Retries share the same retirement worker for a given history, lease epoch and
  retirement ID. The store recovers outstanding work after restart or takeover.
  `chat_threads.ext_space_tainted_mask` is the single monotonic 32-bit
  thread-level taint bitmask separating `TAINT_EXTERNAL_SPACE = 1 << 0` and
  `TAINT_SECRET_CONTENT = 1 << 1` (secret-only proposals persist
  `TAINT_SECRET_CONTENT` without fabricating bit 0, while explicit
  `AppendChat { tainted: true }` adds `TAINT_EXTERNAL_SPACE`). Every persisted
  `ThreadRevisionMetadata` stores the exact `taint_mask` so recovery and
  batched `ChangeRead::Seed` replay restore the exact bitmask. Once a thread acquires any taint bit, every subsequent read,
  fork, append, claim, queued-input replay, post-admission state-disclosing
  error, and direct-write gate on that thread inherits the exact monotonic mask
  through a unified `BoundaryTaint` guard; clean autonomous writes start a new
  thread. `ChatPort::reclaim_local_abandoned_run` (gated by
  `ServicePurpose::ChatRecovery` and current writer generation/epoch) clears a
  local abandoned active run claim and its pending inputs atomically in one
  canonical transaction, stamping `cancelled_by_run_id` so retries across
  `Cleared`/`Changed` outcomes return the exact run-cancelled pending IDs
  without returning dismissed inputs.
- **Paired backup (`BackupParticipantPort`).** Prepare both participants and acquire
  their holds before pausing control, then canonical. PostgreSQL uses a dedicated
  connection to fence writers across runtimes sharing the canonical schema. Pin
  both snapshots before resuming either writer. A Space created between hold
  acquisition and pin requires a new backup attempt. Keep the canonical hold
  through the CAS copy and await successful hold release before committing the
  paired backup. Losing the PostgreSQL hold session invalidates the attempt,
  including an external CAS copy already in progress. Each acquisition uses
  a new generation, so a disconnected owner cannot release its successor.
  Each canonical Space holds its own history cursor. The artifact records the
  combined witness once. Source-local holds expire with their owner and are
  omitted from restored data. SQLite copies 16 pages per step and releases an
  idle cut when its deadline or logical WAL retention budget expires. Reusing
  already allocated WAL space still consumes that budget. PostgreSQL streams cursor
  rows in slices of up to 64 KiB. It stores room checkpoints without TOAST
  compression so each slice can be read directly. After flushing the complete
  stream, Canonical confirms the PostgreSQL rollback before synchronizing the
  spool file and publishing it as a private `TemporaryBackupSpool`. Calling
  `TemporaryBackupSpool::close` reclaims the temporary spool file and its
  `.pending` lease asynchronously off the caller's blocking pool; dropping the
  last lease runs best-effort cleanup.
  Startup reconciles abandoned holds and `.pending` local artifacts. PostgreSQL
  maintenance also reaps holds whose ownership lock was lost. An unacknowledged
  hold commit is reconciled using its exact generation once the old session ends.
  A Local hold whose release timed out waiting for a writer retains ownership
  while the runtime retries cleanup of its exact generation.
  The offline `notarium_canonical::backup::decode_postgres_spool_v1_bounded`
  API verifies the trailer and validates the clean `v1` baseline manifest
  checksum (`schema::POSTGRES_BASELINE_DDL`). It returns typed rows in table
  and column order within the caller's byte budget. To materialize a spool,
  create an empty target with `schema::POSTGRES_BASELINE_DDL`, call
  `decoded.import_rows(&mut transaction)` and commit the transaction. The
  importer writes decoded rows into their target tables, staging folder heads
  and chat entries through temporary tables so foreign keys resolve parents
  that appear later in the archive. Opening the target with the original
  installation ID validates the schema witness before serving.
  For installation recovery use [`run_restore`](archive-jobs.md). It rotates
  the history incarnation and writer epoch as part of recovery. Only callers
  applying `import_rows` directly need to call `restore_cursors` before serving
  the target. Supply each original cutoff and a fresh history incarnation.
  The transaction rotates the writer epoch and fences active rooms, retaining their snapshots,
  lineages and unapplied updates for explicit recovery. An interruption before
  COMMIT has effect `NotCommitted`. During COMMIT it has effect `Unknown`. Always
  inspect the persisted incarnation before deciding whether to retry. The
  runtime publishes its new writer grants and room fences after the database
  acknowledges the commit, including when the requesting future was dropped.

## Offline fixture lifecycle and attributed benchmarks

`make setup` pulls the digest-pinned `postgres:16-bookworm` image, builds the
pinned MinIO Community image from source (`RELEASE.2025-10-15T17-29-55Z`, commit
`9e49d5e7a648f00e26f2246f4dc28e6b07f8c84a`) and builds the `#![forbid(unsafe_code)]`
Unix-socket-to-loopback S3 bridge (`compose.storage-tests.yaml`). Setup reuses
an image by recipe hash. The hash covers the Compose file, the Dockerfile, its
local source inputs and the effective Docker ignore file. Each recipe has its
own tag, so checkouts with different recipes can share a Docker daemon.
Setup checks the `io.notarium.fixture-recipe-sha256` label before reuse.
Pass `--force` to request both builds.

```sh
sh docker/storage-fixtures/with-storage-fixtures.sh setup-images --force
```

`make test` starts an isolated per-run fixture stack (`--network none` / internal namespace)
mounted over `.artifacts/storage-tests/<run>/` Unix domain sockets and tears it
down automatically via signal/exit traps. The offline runner rejects missing
or stale fixture images and starts services by their verified image IDs. Run
`make setup app=api` to prepare the current recipes.

The test and benchmark commands hold one checkout-wide fixture lock from startup
through cleanup. Other checkouts can run independently.

### Reproduce the storage measurements

Run the full release suite with

```sh
sh docker/storage-fixtures/with-storage-fixtures.sh benchmark
```

For full-note storage interaction timings, run

```sh
sh docker/storage-fixtures/with-storage-fixtures.sh benchmark --interactions
```

Each series uses SQLite with local CAS or local PostgreSQL 16 with S3
(`S3ChunkedV1` over local UDS). One
unpaced worker or eight workers with independent 4 KiB Markdown notes and a
100 ms think time open the latest note, edit with its revision precondition,
and verify the complete carrier with the new receipt. The save includes patch
preparation, CAS staging and durable acknowledgment. Three fresh series per
combination have a 3 s warmup and 30 s measured window. Cycles admitted before
the window closes may finish afterwards. A failed worker stops, surviving
workers continue, and every later series starts independently. Each series also
closes and reopens storage to verify every confirmed head outside the timers.
The report in `.artifacts/storage-interactions/` links raw per-cycle timings
and faults, and reports nearest-rank p95/p99 for all attempted and successful
stages. Compare the same executable hash across stands. These measurements
cover the canonical storage ports on the local machine.

The command builds `fitness-gates` with the `storage-bench` feature and the
same `mimalloc` allocator as both runtime binaries. It checks the source tree
before and after measurement and writes
`.artifacts/3-storage-cas/d3-benchmarks-<tree>.json`. Use
`benchmark --smoke` for a shorter diagnostic run or `benchmark --paired-only`
to measure just the paired backup participants. A run with uncommitted source
records the exact Git tree and base commit. Its `git_commit` is null.
To qualify one reference system, choose its tier explicitly. Run three full
release series on that system with the same source tree and configuration.
Keep the launcher log and exit code for every attempt.

```sh
tier=medium
mkdir -p .artifacts/3-storage-cas
campaign=$(mktemp -d ".artifacts/3-storage-cas/${tier}-campaign.XXXXXXXX") || exit 1
printf 'Logs: %s\n' "$campaign"
failed=0
for series in 1 2 3; do
  rc=0
  sh docker/storage-fixtures/with-storage-fixtures.sh benchmark --tier "$tier" \
    >"$campaign/series-$series.log" 2>&1 || rc=$?
  printf '%s\n' "$rc" >"$campaign/series-$series.exit"
  if [ "$rc" -ne 0 ]; then failed=1; fi
done
test "$failed" -eq 0
```

Use `tier=high` for the High reference. Each completed tier run retains
`.artifacts/3-storage-cas/d3-benchmarks-<tier>-<tree>-<fixture_run_id>.json`.
Compare the same `environment.git_tree`, `rollback_tier` and three distinct
`environment.fixture_run_id` values. All three full reports must pass to
qualify the complete suite. For rollback acceptance inspect each of the three
reports individually, including its completed sample counts, room restorations,
cutoff read deadlines and the strict p95 limit for the local SQLite CAS profile.
The full report records the selected rollback, writer, chat and confirmed-pause
thresholds in `applied_limits`. Every profile contributes to the full suite status.
A launcher failure before the final report leaves the attempt incomplete.
Keep its log and exit code and run another full series to obtain three
complete measurements. Retain every completed numerical failure.

The JSON records launcher and
benchmark-container cgroup limits separately, alongside observed PostgreSQL
socket round-trip latency, filesystem, database settings, cardinalities and
p50/p95/p99. An unavailable controller is recorded as `unknown`. A completed measurement that misses a target writes a report
with `FAIL` and returns a nonzero status. A board or folder storage error
ends that profile and later profiles still run. Its `failure` records the
stage, the one-based move number when applicable, and the storage diagnostic.
A board verification failure after commit also records the receipt sequence.
Board and folder latency includes verified successful moves. Empty writer,
board and folder latency distributions serialize as null.

For the SQLite writer, `measured_mutations` counts successful edits that both
start and return during the measurement window. Throughput divides that count
by `measured_secs`. The latency distributions follow every edit started
during the window until it returns, including edits that finish during drain.
`admission_to_receipt` includes successful edits. `all_measured_edit_attempts`
also includes failed edits. Warmup admissions belong to neither distribution,
even when they finish during measurement. The counts for a latency distribution
and for throughput can therefore differ. Any reader or writer error in any
phase fails the profile. The report counts every error by code and start/end
phase and retains up to eight detailed examples per operation type.

| Workload | Release profile and target |
| --- | --- |
| SQLite writer | 50 writers with either 0 or 200 readers, unique 4 KiB edits, 10 s warmup + 30 s measurement, 3 runs each. Every run must exceed 400 confirmed mutations/s on Medium or 500/s on High and default (8–10x above the 50 writes/s product target), with zero reader, writer or busy errors. Each mixed run also requires completed reads. The report samples the active batch writer's synchronous setting and journal size limit and records reader gate dwell. |
| Rollback | Fresh run, history and revisions for every sample. The Space also has an unrelated folder. Seed 18 edited notes, 2 creations, 1 deletion with a slug collision and 1 subsequent manual edit through the public ports before starting the timer. Open and cleanly close a room on each of the 17 edited notes eligible for restoration. After timing, verify that every room retains its lease, advances exactly one lineage and points at its returned restore revision. Require a new rollback receipt above the pre-call Space sequence. At that receipt, verify that each revision references its original revision and content digest, then read and hash the original carrier through the note API. The `verified_closed_room_restores` counter includes successful checks for measured samples and excludes the warmup. Across 1,000 samples the default and Medium tiers require p95 below 25 ms for SQLite with local CAS (High requires <15 ms). Each profile records its exact `p95_limit_us`. The separate 200-sample PostgreSQL/S3 profile reports local UDS latency and has a null limit. |
| Chat window | 10,000 reads of 50 entries on each 10,000-turn thread, p95 below 0.5 ms on High or 1 ms on Medium and default. After 50 shared turns, the branched thread appends 16 turns at a time to each of nine branches in rotation. All nine measured windows cross at least two parent gaps containing 128 or more off-branch turns. For a nonzero leaf without a pagination cursor, PostgreSQL returns a window without note references from one statement snapshot. When references need filtering, it rereads the window, note heads and folder paths in a single repeatable-read transaction within the remaining budget. Every timed read compares its full ordered sequence of 50 entries against append receipts. The smoke run uses the same topology with 512 turns and 200 reads per profile. Row triggers count writes across the canonical tables. |
| Board and folder | 10,000 first-slot board moves with ranks at most 16 bytes. After each move, compare its receipt result to the first ranked overlay and check every rank length. Each of three [folder topologies](storage-performance.md#folder-moves) alternates 1,000 moves over 100,000 descendants. After timing, verify the receipt, durable parent, revision chain, aliases, project assignments and zero writes to descendant heads and revisions. Only verified moves enter the distribution. A no-op update and a text edit verify the write counter. |
| Paired backup | The control and canonical participants share an installation. Test 1 and 64 canonical Spaces separately on SQLite and PostgreSQL. For each profile, prepare both participants, acquire both holds, pause control then canonical, pin both snapshots, and resume both writers. Report prepare/holds, safe-point acquisition, confirmed pause after control acknowledges its safe point, and the inclusive interval from the first pause call through the last resume. Across 1,000 captures per profile, confirmed pause must reach p95 below 1 ms on SQLite, below 2 ms on High PostgreSQL, and below 3.5 ms on Medium and default PostgreSQL. |

For reference machine results, candidate targets and the metrics that follow a
user action through the next component, see [Storage performance and integration targets](storage-performance.md).

### Proof boundaries

- **Process crash vs. power loss:** Automated `SIGKILL` tests prove process-crash
  recovery of `DataRootOwnerLock`, WAL replay, collaboration room fencing and
  interrupted `pending_purges`, alongside ordered `fdatasync` / directory `fsync`
  barriers. They do not substitute for physical power-cut hardware testing across
  filesystems or host operating systems.
- **Local UDS fixtures vs. remote cloud SLOs:** Offline UDS PostgreSQL 16 and
  MinIO Community fixtures certify protocol semantics, conditional-write fencing
  and local storage overhead without network flakiness; end-to-end cloud latency
  and provider certification require live runs against target cloud regions.
