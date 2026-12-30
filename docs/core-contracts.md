# Core contracts

`notarium-core` implements pure domain values, authorization checks and the port
interfaces below. Canonical SQL and CAS persistence lives in
[canonical storage](storage.md); control, projections, search, live collaboration
and transports belong to their respective runtime owners. The
[crate dependency matrix](architecture.md) stays in force.

## Values and admission

ID brands preserve their exact spelling and accept strictly native v1 IDs: a
type prefix followed by 32 lowercase hexadecimal digits (`<prefix><32hex>`).
Legacy v0 identifier parsing and v0-to-v1 remapping belong exclusively to the
offline `notarium-migrate` tool and never appear in the v1 runtime. Constructors
take caller-supplied entropy. Sequence newtypes reject values above signed
64-bit storage limits and checked increments never wrap. Dates validate the
calendar; timestamps normalize RFC 3339 offsets without dropping nanosecond
precision. The domain accepts UTC years 0000–9999 and at most nine fractional
digits. Out-of-range UTC conversions and leap seconds return `InvalidTimestamp`;
they are never clamped to a different instant.

Credential key IDs (`ck_` followed by 24 lowercase hexadecimal digits) and
credential token IDs (12 lowercase hexadecimal digits) keep their dedicated
native grammars outside the generic entity ID macro.

`StorageEpochFacts` describes observations made by the runtime. The pure
classifier distinguishes an evidenced empty root, ready v1, migration in progress,
incompatible and damaged states. Missing, invalid and unreadable observations
remain different; an I/O error cannot authorize initialization. `DataRoot` only
constructs the shared layout from a supplied path.

Trusted owners attest verified authority in process. Delegation intersects role,
class and project grants. Interactive ability authoring requires a separate
attestation alongside `human_management`. The authentication owner builds a PAT
or OAuth context from live credential and membership evidence. A bearer can carry
`Cap::AbilityWrite` when its write scope, durable opt-in and live write grant
agree. Account management requires interactive human authority. Agent and Keeper
contexts carry zero ability-authoring and human-management authority.

### Project selection and authority

Each `SpaceGrant` is Space-wide (`project_root = None`) or names one exact
project (`Some(folder_id)`). A root project has its own pin. Folder and note
access use the nearest marked folder, including archived projects. Direct writes
check both source and destination under current authority. A run also pins its
write Space.

For example, consider projects at the root, `Team` and `Team/Docs`. A Space-wide
reader selecting `Team` can find a note in `Team/Docs` through the structural
subtree filter. The note's project is `Docs`. A grant, provider consent or chat
restricted to `Team` excludes this note. A chat with no project remains separate
from a chat pinned to the root project. Shared chat limits reads to its Space
and excludes the sender's profile.

The root's `.abilities/` tree, profiles, user memory and unbound
`AgentMemory` notes directly at the root belong to the Space. These retain
`ResourceFacts.project = None` even after marking the root. The root project's
own bound memory and `.project-abilities/` belong to that project.
`check_space_wide_read` requires a whole-Space grant for Space metadata and
the Space project inventory. A project pin can still read its own project.
Authorizing a write to the entire physical root subtree requires a Space-wide
grant, including when rechecking a settled command.

Paths in storage, indexes and origin digests are relative to the Space. The
delivery boundary clips paths and leaf-first ancestor IDs and revisions at the
recipient's project. A reader pinned to `Docs` sees `Docs/api/note.md` and
no parent on `Docs`. A reader pinned to the root sees an empty root path.
Folder depth always counts edges from the physical Space root.

### Project ports

Use `list_projects` across Spaces or `projects` within one Space. Keep the
same `ProjectVisibility` when following a cursor. A page may need several
short reads to skip projects under trashed ancestors. If the Space changes
between reads, restart the listing on `CursorStale`. A `ProjectInfo` identifies the project by `FolderRef`, carries the current
folder revision, and formats the public address with `handle(space_slug)`.
Resolve an explicit root address with `root_project` and a logical slug with
`project_by_slug`. Both accept archived projects. A folder's
`FolderSnapshot.project_meta` (`Option<FolderProjectMeta>`) carries its own
project slug and archive flag, while `FolderSnapshot.project` identifies the
nearest project that contains it. Confirmed chat steps record explicit
`ConfirmedProject` assignments and are fingerprinted with the command identity.
`NoteWritePort` receipt-only replay uses `replay_create_note_at` with
`CreateNoteAtProof`, `replay_note_placement_parent` with `NotePlacementReplayProof`,
and `replay_note_write` with `NoteWriteProof` (`Edit`, `Rename`, `Move`, `Link`).
Reusing a key returns `IdempotencyKeyReused` if the command fingerprint
changes, including when a precondition bound to it differs.
See [project mutations](storage.md#projects-in-the-folder-tree) for revision,
rename and archive rules.

`project_bootstrap_snapshot` reads the project, folder, child page and cover
metadata together. Its child page uses `ChildFolderContent::Project`, excluding
Space service folders. `list_child_folders` opens a `ChildFoldersRequest` with
an explicit `All` or `Project` selection. Continue with the returned
`ChildFoldersCursor`, which retains the folder, selection, history and cut.
The page limit may change between calls. Project selection
also excludes direct reads inside Space service folders.
`children = None` signals a metadata budget limit. Use its
`cut_seq` as the expected folder cut for `project_note_counts`. A later
folder change or edit to this project's cover returns `CursorStale` so
clients can omit counts or refresh the snapshot. Counts report each active
readable note once per document class (including encrypted note identities when
readable) and omit active folder pages and Space services. Search can still find
folder pages. Set `SearchQuery.exclude_space_service` for a project subtree to
remove service documents before ranking.

### Read authorization and taint

`can_view_resource` and `can_view_folder` filter listings and references
without changing branch taint. Canonical, projection, event and search reads
first validate membership, active lifecycle, history incarnation and pure
filter syntax. They then stage `check_space_boundary` and finalize the result
with `PendingTaint::finish_boundary`. Success and post-boundary domain errors
commit the monotonic `BranchTaint` bits. Cancellation, deadline, availability
and internal errors discard the staged taint, as do `AuthenticationFailed`,
`RateLimited`, and resync errors (`HistoryIncarnationMismatch`, `NotReady`,
`GenerationMismatch`).
`PendingTaint::commits_on_error` defines the rule. Content-bearing `check_read`
and `check_folder_read` return a linear `#[must_use]` `PendingTaint` that
callers stage in `TaintScope` and commit on delivery or discard on rejection.
A multi-transaction seed stages the Space boundary across all batches,
including batches that produce no visible rows.
A scheduled credential binds its own Keeper log. Nested Keeper runs can retain
or drop approved ability read exceptions within their parent's authority.

Explicit proposal confirmation uses two independently revalidated interactive
contexts with fresh taint latches. The proposal reader has read authority and
cannot derive a run or perform management or document writes. The write context
retains the original credential, project and membership ceilings while
restricting `write_classes` to `{DocClass::UserDoc, DocClass::AgentMemory}`
(excluding `Profile`, `Skill`, and `EncryptedNote`). A typed
confirmation witness binds each approved mutation step to its source chat entry.

### Disclosure

Canonical owners create classified documents. `ClassEgressFence` creates private
projection/search/provider wrappers only after read, lifecycle and class checks.
The current head uses live project placement, even on an explicit read by
revision ID. Moving a folder or marking it as a project changes placement
without editing descendant notes. Historical revisions and change events
require access both at the recorded cut and now. Metadata and derived content
inherit these restrictions.
Encrypted documents have no secondary egress. Provider wrappers also bind the
selected provider and consent audience. Completion messages distinguish document
content from committed chat entries; chat has its own provenance and taint check.
These constructors are trusted in-process boundaries, not isolation from malicious
Rust code that controls the canonical/admission owner. Adapters must recheck live
visibility and revocation at use time.

Provider dispatch uses `ProviderEgressCatalogPort` to verify current metadata for
every origin and the selected active project under a short read-only snapshot,
while isolating scheduled Keeper `ApprovedAbilitiesPin` liveness checks
(`ProviderEgressRequest::resolve_approved_abilities`) from disclosure origins at
the type level (`DisclosureSpaces` vs `AbilitySpaces`). On
local SQLite, its in-memory disclosure pin excludes local canonical mutations to
participating Spaces until `mark_dispatched` / release; on Cloud PostgreSQL, the
read-only snapshot returns its connection immediately after verification so
upstream network I/O never holds database locks or exhausts the pool, while
Control authority, consent, membership, credential and run revocations cancel
in-flight calls immediately through `SessionRevocationPort`
(`CancellationRegistry` with per-selector monotonic `authority_version`).
Note origins bind the class and nearest project at disclosure. Chat origins
include their canonical digest and optional project. Current taint remains
authoritative. Folder and Space metadata carry their own canonical revision
or digest. A folder digest can match across two different grants. Each derived
chat entry records its branch's monotonic 4-field `BranchEgressScope`
(`class_scopes`, `folder_scopes`, `disclosed_notes`, `system_ability`) alongside
`compacts_through` on compaction summaries and temporal redaction checks
comparing `chat_entries.redacted_at_seq` against each derived entry's
`created_space_seq`.
`class_scopes` and `folder_scopes` keep explicit `(space, project_or_wide)`
tuples without absorbing `Some(project)` into `None`, so trashing or purging a
referenced project remains detectable. Keepers never record `DocClass::Skill` in
`class_scopes`; disclosed skills are always recorded as exact `NoteRef`s in
`disclosed_notes` (or `system_ability`).
In `acquire_egress`, Canonical verifies each active `class_scope`,
`folder_scope`, and `disclosed_note` (`Lifecycle::Active` and active ancestry,
preserving archived projects as discovery-only), stages read taint via
`EngineAuthContext::check_read`, and populates
`ProviderEgressLease::verified_disclosed_notes()` with live
`ResolvedDisclosedNote { class, project, space_ability }` facts so Control
revalidates `allowed_classes`, `project_only`, `Profile` restrictions, and
`space_ability` against the exact live placement before dispatch. Exceeding
scope bounds (`MAX_CLASS_SCOPES`, `MAX_FOLDER_SCOPES`, `MAX_DISCLOSED_NOTES`,
or `MAX_BYTES`) fails closed with `BudgetExceeded` before irreversible writes
without silently widening scope.
`ClassEgressFence::revalidate` checks the exact source and current provider
disclosure before dispatch. Folder change events carry explicit
`FolderChangeEffects` (`physical_path_changed`, `project_boundary_changed`,
`project_metadata_changed`) so Search and Vault react only to relevant folder
mutations. The metadata port carries identities, placement, lifecycle and
proofs.

Completion messages retain roles, classified parts and ordered tool-call/result
associations. `ProviderInstruction` carries trusted orchestration text on `System`,
`User` (such as scheduled `init_prompt`) or `Tool` (control-plane tool outputs and
structured validation errors); copied note text still needs classified provenance.
Tool schemas are a bounded closed subset, and `ProviderToolCallId` accepts standard
alphanumeric, `_`, `-`, `.` and `:` characters. `ProviderUsage::Unknown` is distinct
from exact zero; interrupted streams cannot claim measured usage from an estimate.
Provider selection and preferences distinguish `PreferenceModelKind::Completion`
from `Embedding` and retain the explicit project, and embedding requests carry it
through the same boundary.

Explicit snapshots expose lifecycle. Listings select active, trashed or both
through `LifecycleMask` and return `NoteListCard` metadata, including encrypted
identities, without a content capability. Purged documents cannot be read/listed.
Search, graph and view cards use active-only `SearchMetadata`, admitted through
the same class, lifecycle and read fences. `ClassifiedMetadata` carries canonical
identity, revision, digest and resource facts without carrier bytes. Narrow card
hydration and explicit listings therefore need no whole-document load or dummy
content under a real revision. Full reads, indexing and provider parts retain
their distinct content capabilities.

Structural snapshots own their immutable generation and history cut. Neighbor
and subtree traversal returns `DenseNodeIter`, binding compact `u32` indices to
that generation lazily, while `note_id` resolves an owned `NoteId` directly from
the immutable backing without retaining a heap table of all IDs. CSR slices
require no allocation or expanded edge array; compressed sets may supply a boxed
lazy iterator without materializing members. Each yielded `DenseNodeId` still
rejects use in another generation. The iterator borrows its snapshot; current
visibility remains a separate canonical fence, and async card hydration preserves
requested ordering and absent entries.
Search recall uses the asynchronous `neighbor_page` method to read up to its
requested number of visible neighbors in each direction under the live fence.
Projection admission uses the entry folder covered by the caller's Space grant.
The current Space owner checks lifecycle and authority before delivery. A caller
cannot use a retained handle to read through a revoked owner or a replaced
history. Unconfirmed owner admission returns a typed `not_ready` reason.

Roles and skills use `DocClass::Skill` Markdown notes. A non-root project
uses `.abilities/` directly inside its folder, at any valid depth. The Space
and root project use distinct directories as described above. The singleton
Instance Space uses its own `.abilities/`. Resolution checks the selected
project, the permitted Space, Instance and System in order. Parent projects
do not contribute fallback roles or skills. Note-backed abilities follow the
same read, lifecycle and provider checks as other documents. Embedded system
abilities pass through `ClassEgressFence::system_ability`.

A project-confined in-app provider sees its consented project plus permitted
Instance and System abilities when `Skill` is consented. Under Space-wide
consent a project-scoped Keeper can also read its explicitly approved Space
role and skills at their pinned revisions. This exception grants no access to
other Space-level data.

`for_in_app_provider` and multi-Space provider reconciliation require
Space-wide consent for secondary Shared Spaces and drop project-pinned
secondary grants. Applying `restrict_to_project` locally to a consented
secondary Space drops the primary Space. Access to the singleton Instance
Space stays read-only and unpinned while the primary Space admits `Skill`.

`ContentPart` binds an extracted chunk to the original shared canonical document,
source digest, body ranges and source heading context. It verifies that the exact
selected text can be reconstructed from those ranges with fixed separators;
foreign text and stale source identities are rejected. `SearchPart` and
`ProviderPart` retain the same lifecycle/class/authority/consent fences. Embedding
and recall use these parts without relabelling a fragment as a whole document.
The tokenizer owner attests the model, token count and cache key; provider owners
validate model/provider bindings, declared totals and the actual serving budget.

## History and causal reads

`HistoryIncarnation` is an opaque 128-bit identity owned by each canonical Space.
It survives normal restarts and changes before serving a restored history.
It is distinct from the storage schema version, installation ID and lease epoch.
Core validates supplied bytes and facts without clocks, entropy or I/O.

Receipts carry `(SpaceId, HistoryIncarnation, committed SpaceSeq)` with `seq > 0`.
Change cursors allow `seq = 0`. External change/SSE cursors, acknowledgements,
keysets, RYOW requests and mutations carry the expected history. Authorization
and history checks precede sequence comparisons, snapshot lookup and idempotency
lookup. A mismatch returns a typed `history_incarnation_mismatch` validation
reason requiring resynchronization. It never silently restarts pagination.

Canonical rebind accepts the exact head of each materialized Space, including
zero. Each nonzero head must match a durable command boundary. A cutoff
mismatch leaves every requested Space unchanged.
After restoring a backup at sequence 100, a client's old token for 101 stays
invalid even when a different mutation reaches 101. Restore invalidates old
snapshot handles, streams and idempotency namespaces; external old tokens never
become valid across restored histories. Mutations retried with stale history must
not become new writes. Idempotency is scoped by history, Space, actor and command
key; a reused key with a different command hash is rejected.

`ReceiptSet` retains up to eight exact unique receipts, including different
sequences from the same Space. Only exact duplicates are removed. A receipt can
be discarded after confirmed projector catch-up in its history. A separate
`AwaitWatermarks` type takes the maximum sequence per history scope solely for
waiting for full catch-up; it cannot select individual mutations for an overlay.

Example: move card X at 101, import 50,000 unrelated changes, then move Y at
50,102. An overlay over snapshot 100 needs both receipts to show both moves and
correct group counts. Keeping only 50,102 loses X. More than eight receipts is
an explicit request error or a wait-only catch-up path, never silent truncation.
A committed mutation always returns its receipt even if a client buffer is full.

The trusted projection planner also checks the effect budget: at most eight
distinct affected notes and a bounded payload with exact versions applicable to
the chosen cut. Several receipts for one note must not double-count its groups.
Each overlaid note uses the exact carrier and rank state selected by its trusted
receipt at the command boundary. Later rank-only edits stay outside that read
unless their receipt is selected or already part of the base cut.
Bulk rollback, project marks, structural folder moves and unrepresentable effects
use wait-only catch-up for the entire causal read. One receipt changing 100 notes
cannot use a `LIMIT + 8` candidate window. The result is a caught-up snapshot or
an explicit deadline/stale error, never a partial result labelled causal success.
Consumers of folder events check `Change.folder_effects` (`physical_path_changed`,
`project_boundary_changed`, and `project_metadata_changed`).
`project_boundary_changed` signals project marks, cross-project moves, and
project folder lifecycle transitions, including events without a payload. A
rollback that updates a cover leaves the assignment unchanged. Neither
operation revises the project's descendant notes to record their assignment.

Pagination binds an `EffectiveReadId` to the immutable base cut and exact overlay
row/rank versions. `ReadRequest::Open` accepts the causal basis; `ReadRequest::Continue` uses that
same effective read regardless of SDK receipt eviction or projector catch-up.
New receipts start a new read. Retention expiry or missing versions returns
`cursor_stale`; continuation never silently refreshes its overlay. Rows, counts
and sort tuples use the same versions, with the current lifecycle fence applied.

For example, base A=1, B=2, C=3 plus an overlay C=0 returns C on page one.
Dropping the overlay on continuation would return A, B, C and duplicate C.
The effective-read identity prevents that change of basis.

Keysets carry the paginated entity's branded identity: note reads use NoteId,
job reads use JobId. Cold change seeds enumerate notes before chat threads with
a typed `SeedPosition`. `ContinueSeed` retains the original history, cutoff and
page limit, including when the snapshot contains only threads. Completion returns
the cutoff from which durable change-log consumption resumes. Each note must be
visible at the cutoff and at delivery. If the selected revision has become
historical, its project at recording time must also be visible. A move alone
does not turn a live head into history. If a head changes during hydration
and needs that additional check, the reader must restart the seed. Cards,
search candidates and search results enforce the same three placements.
Classified documents and metadata retain those boundaries on subsequent
reads, including when a Space-wide caller hands a result to a project reader.
Projector acknowledgements advance only through complete, durable applied
commands within the current subscription's delivered ceiling. Interrupted pages
resume from the last applied command boundary.

## Field ordering and errors

Fields retain `Ok(value)`, `Bad` and `Absent`; null, empty string and empty list
are distinct. Field sorting has this total order:

1. Non-null sortable scalar values.
2. Valid null values in a nullable schema.
3. Bad values.
4. Absent values.

Descending order reverses only scalar values. The final `NoteId` tie-breaker
always stays ascending. Strings compare original Unicode scalar values without
locale or case folding; booleans use false before true. Numbers compare exact
represented values without lossy integer-to-float casts. The pinned JSON
configuration preserves finite float values across cursor serialization and
deserialization, including adjacent values and subnormals. Dates and timestamps
are separate types. A sort key has one schema type; incompatible observations
are Bad. Lists and maps, including empty lists, produce `unsupported_sort_type`;
there is no implicit minimum, first-item or string conversion. Keysets bind the
history, query, schema, class/scope, generation/cut and complete last sort tuple.

Pure helpers return `DomainError`. Async ports and stream operations return
`PortError`: `Domain(DomainError)`, `Cancelled`, `DeadlineExceeded`, `Unavailable`
or `Internal`. Operational errors carry a safe diagnostic reference, commit
effect (`NotCommitted` or `Unknown`) and explicit retry advice. A timeout does
not promise rollback. Confirmed commit returns success with its receipt.

Retry advice permits a mutation retry only with the same idempotent command key,
hash and authority scope, including history for canonical Space operations.
Unknown outcomes for non-idempotent operations require
reconciliation. Provider errors and secrets never become arbitrary error text.
Transport-specific error mapping belongs to the HTTP/MCP owner.

## Call contexts match their authority scope

Only request identity, cancellation and deadline budgets are universal.
Context types distinguish these cases instead of optional auth or dummy IDs:

| Context | Operations | Required authority |
| --- | --- | --- |
| PreAuth | Resolve credentials | Evidence and budget; verified auth is the result |
| Account | Whoami, accessible Spaces, account episodes and preferences | Verified account principal/grants; each scoped reference is checked separately |
| ExistingSpace | Engine mutations/reads and scoped control/content requests | Verified auth, Space and expected history |
| Maintenance | Internal change workers, event publication, revocation, paired backup | Trusted service authority admitted by the owning runtime; scoped payloads still retain their history |

CreateSpace uses Account authority. Account commands use owner/actor/key/hash and
control preconditions, without a fake Space receipt; their owner must explicitly
provide any idempotency guarantee before retry is allowed. Service authority is
not deserializable from external requests and grants no human content capability.
Public subscriptions and revocations first pass verified scope/admission checks.

## Mutation preconditions

The `Mutation<T>` envelope can qualify the current entity revision and the
lease and lineage of a note's collaborative room. Each producer accepts the
following fields, in addition to its command-specific input.

| Operation | Accepted envelope fields |
| --- | --- |
| Edit an existing note | `revision`, `lease`, `lineage` and an optional `schema_revision` on the edit |
| Trash, restore, purge, mint-and-purge, move or rename an existing note, append memory, link, accept an external observation, move a board card, update the Space schema note | `revision`, `lease`, `lineage` on the target or source note |
| Move or rename a folder, rename a project, fork or append to a chat, consume pending input, redact a chat entry | `revision` on the folder or thread |
| Mark a folder as a project or change its archive state | Required `revision` on the existing folder |
| Create a note (including atomic folder creation) or chat, roll back an agent run, create or cancel a content job | Empty envelope |

Memory appends that require an absent note take an empty envelope.
Ability authoring also binds the observed `ability_scope` to the command.
The writer checks that scope on both execution and replay. A versioned mute
uses `AbilityVersion` to bind scope and revision together.

Batch note and link items follow the corresponding single-operation rule.
An unsupported field produces `InvalidState` after checking command identity
and before using a receipt. It needs no knowledge of resource existence.
Supported conditions are checked under current resource authority. A schema
update that supplies a note revision requires an existing note. `submit_user_chat_input`
carries its `expected_leaf` on `SubmitUserChatInput` outside `Mutation<T>`, and the
job cancellation lease belongs to its typed input.

`rollback_agent_run_by_id` is the sole canonical rollback command and resolves
run provenance directly inside the canonical owner. Its command identity binds
the run ID independently of note revisions, so a retry reaches the original
receipt even after revisions advance. When a Space has no live collaboration
rooms or fences, rollback executes directly in a single writer transaction on
both SQLite and PostgreSQL; when live rooms or fences are present, it reserves
closed rooms in deterministic `NoteId` order before submitting the same writer
transaction. Before replay, Canonical checks current access to the run's
sources and to every note named in the stored result.

## Complete mutation intent across live rooms

The live interceptor receives a typed mutation with the original authorization,
history, command identity and preconditions. `MoveBoardCard` preserves its view
identity, target group, neighbour rank references, field changes and expected
note/view/rank revisions. The command rejects ability and schema preconditions
before receipt lookup. Equal field changes with different neighbours remain
different commands.

A room can settle accepted peer edits while handling a command. After this
checkpoint the room checks the command's remaining budget, current folder
assignment and write grant again before returning a revision conflict.
A change of access during the checkpoint preserves the accepted peer edits.

`RoomCommandSettlement` (and `CollabCarrierSettlement` on room close/checkpoint) lets an active room owner accept an edit or external observation
and supply its lease, lineage and checkpoint or close details. The canonical
writer checks the original grant and records its ID in the note-owned receipt
detail. The same transaction records the agent provenance, typed result,
canonical history and room revision. An ordinary external observation carries
only its `disk_identity` and does not touch vault state; a vault-bound external
observation (`VaultObservationCommit`) additionally validates the active vault
binding and updates the note's `vault_observations` path and file stamp in that
transaction. A lost response can be retried with the original key after
subsequent edits. The owner's snapshot covers the outstanding room updates. A
room with neither a snapshot nor pending updates can accept a carrier while
closing without a final snapshot.

A note edit uses one caller deadline for the base read, room dispatch, CAS
staging and writer acknowledgement. If the room receives the edit and its answer
is lost, the caller receives an unknown commit outcome and can retry with
the same command key. Historical note reads share one deadline across the
revision lookup, object read and final authorization check.

An external observation checks that its full carrier or applied patch produces
the declared content digest before returning `NoChange` or a committed receipt.
A replay first checks current write authority. A committed patch observation
keeps its validated plan fingerprint in note-owned receipt detail until purge.
For older receipts and equivalent alternative plans, verification applies the
plan to the original revision of the same note and rechecks the receipt after
reading storage. A missing original or a mismatched plan fails verification.
A valid replay returns the original receipt without exposing historical bytes. The
original caller deadline and cancellation cover the historical object read and
the receipt check afterward. A cancelled replay submits no new mutation. A
timeout after a live room receives a new observation can have an unknown commit
outcome. Retry the same command key to resolve it.

`Applied(receipt)` identifies the retained typed outcome of the original command.
A Board move includes the complete field and rank change. Standalone room
checkpoints and closes record their own room operations.
Closed-room writes consume a reservation under a commit fence, avoiding the
race between checking whether a room is open and writing directly.

Live text uses a body-relative plan and verifies the authoritative body identity
and hash; a canonical revision alone may lag the room. Raw header changes retain
their own checked plan, including comment-only changes that semantic field
overrides cannot express. See [syntax](syntax.md).

## Backup snapshot lifetime

Backup preparation and copying occur outside the paired writer pause. The pause
pins both control and canonical database snapshots before resuming writers.
In SQLite, `BEGIN DEFERRED; SELECT 1` does not pin a database snapshot; an actual
database read is required. Both snapshots must retain the same original cut.

The ordinary read-transaction budget remains below 250 ms. PostgreSQL starts its
240 ms snapshot budget after pool checkout and applies the configured statement
timeout to each SQL statement. The caller deadline includes pool admission, SQL,
external blob reads and the final access check for a note. Backup source
snapshots have a bounded exception until a stable local database spool exists
or the backup aborts. Incremental backup steps do not shorten this lifetime or
eliminate its WAL checkpoint impact. Budgets specify a deadline, spool bytes and
backend-specific retention: pinned WAL bytes for SQLite or snapshot age for
PostgreSQL. A budget/progress backend mismatch fails closed. PostgreSQL does not
report a synthetic WAL metric. Exceeding a budget aborts the backup with cleanup;
interactive writes are not automatically throttled to preserve a backup.

Resume releases the writer pause, not snapshots or the CAS hold. Source snapshots
close after the stable database spool; the reference-counted CAS hold lasts
through blob copying. Uploading a spool does not retain source snapshots.
Cancellation or failure of either participant releases all pauses, snapshots
and holds. Incomplete artifacts fail verification. Storage integration tests
verify numeric budgets, adapter compatibility, crash recovery and the
confirmed pause limit for each backend and hardware class.
[Canonical storage](storage.md)

`BackupWitness` carries installation and schema version, canonical history cursors
when owned by that participant, and key ID/generation/active/readable/canary-digest
metadata. `BackupSpool` adds a typed artifact ID, explicit `SqliteSnapshotV1` or
`PostgresSpoolV1` kind, byte count and complete-file digest. These DTOs contain no
database handles, raw keys or arbitrary filesystem paths. The implemented control
adapter and its qualification limits are documented in [control backups](control-backup.md).

## Port operation coverage

Control inventory uses explicit pages of 1–200 items. Continuations belong to
the producer and must remain bound to authorization scope, filters and relevant
revisions. `ControlCatalogPort` provides canonical metadata and idempotent
lifecycle coordination without exposing note bodies or database handles.

`AuthPort` owns bootstrap, password login, native bearer resolution, trusted-none
perimeter admission, account changes, one-time credentials and PATs. Raw secrets
use a non-serializable, redacted zeroizing wrapper. Verified contexts retain
credential lineage, and revalidation can only narrow existing delegation.
Interactive human management requires explicit admission. Membership and lifecycle
changes carry stable command keys; removing a member returns an optional role.
Owner management admission can target an archived Space without granting content
read/write access. Revocation callbacks receive the durable event request ID for
idempotent delivery; a committed mutation cannot return success before their ACK.

Control computes the next schedule slot authoritatively from the schedule
calendar and Control clock inside the claim transaction. A committed claim
advances the slot or records calendar exhaustion atomically. Repeated claims
return an inspection receipt. A fresh winning claim authorizes dispatch. Terminal run results are typed and do not
carry a next slot. Only a new winning claim returns a non-deserializable
ScheduledRun/Keeper context. Scheduler maintenance authority owns claims and
terminal audit; human schedule edits use account commands and configuration CAS.
Run limits are separate from per-call completion budgets. The ticker and tool loop
remain consumer responsibilities.

`ContextAdminPort` owns reference preferences and typed Note/Folder favorites.
`AgentTelemetryPort` accepts finite enums, typed references and counters, with no
raw content fields. Canonical catalog lookups distinguish immutable ability refs
from current tips and provide note/folder authorization facts without bodies.

Owner boundaries use object-safe traits and `Send` futures. Streams expose
typed `next` calls. No runtime channel, database transaction, model session or
collaboration document occurs in a signature. `EnginePort` composes note read/write,
chat, view/graph, search and content-job subports; `LinkReadPort` exposes
resolved note links and cross-Space chat backlinks across crate boundaries.
Control owns authentication, account episodes, abilities, schedules and provider
requests. The other boundaries are structural snapshots, change broadcast,
embedding, live interception, events, revocation and backup participants.

`SearchQuery` combines text, folder and field filters, class selection, causal
basis, and optional chat hits. `RecallQuery` adds a graph depth and a token
budget. The `StructuralReadPort` supplies a pinned generation, live visibility,
and ordered card hydration. Folder ancestry and field predicates resolve
asynchronously on that generation within the caller's deadline. Predicates
that produce ambiguous index matches are verified against retained fields.
Exact mutation receipts can name a bounded set of
canonical revisions for immediate search. Wait watermarks require an indexed cut.
Results carry a `SnapshotCut`, a truncation flag, and any embedding degradation.
See [search and recall](search.md).

The [agent tool registry](agents.md#tool-registry) maps these 27 names to core
ports.

| Consumer tools | Typed operations |
| --- | --- |
| `start_session` | Start/resume flat session, bootstrap context, visible abilities and optional `abilitiesNextCursor` |
| `list_abilities` | Discover visible note-backed and system abilities (filtered by `ability_mutes`) with server-side opaque pagination cursors |
| `use_role`, `use_skill` | Resolve exact ability; only role selection updates the session |
| `whoami`, `get_my_projects` | Principal read, accessible project listing |
| `list_notes` | Folder and note listing with server-side opaque pagination cursors |
| `search`, `recall` | Search/recall and structural snapshots |
| `get_note`, `get_ability` | Note snapshot/view query, ability Markdown note/system read |
| `create_ability`, `edit_ability`, `delete_ability` | Create, edit, mute or delete `DocClass::Skill` notes in the exact ability scope |
| `create_note`, `create_notes`, `edit_note` | Atomic create (with intermediate folders), ordered batch outcomes, edit |
| `remember_about_user`, `remember_about_project` | Resolve fixed memory target, append memory |
| `link`, `link_many` | Typed link and bounded batch |
| `delete_note`, `move_note`, `rename_note` | Note lifecycle and atomic location commands |
| `move_folder`, `rename_folder`, `rename_project` | Stable folder/project mutations |

Chat create/fork/append/submit/consume/redact, board moves, graph tiers, content jobs,
rollback and external file observations have additional typed interfaces. A full
pending-input queue returns `Full` without a mutation receipt. Successful queueing
returns `SubmitUserChatOutcome::Queued(QueuedChatInput)` backed by a durable
idempotency record for retry and `lookup_user_chat_input`, while immediate appends
return `SubmitUserChatOutcome::Appended` with a mutation receipt. Limits and authority must also be enforced
by each runtime owner before performing effects; port declarations are not adapters.

Graph nodes and edge endpoints distinguish `GraphNodeId::Note(NoteId)` from
`GraphNodeId::Cluster(ClusterId)`. The projection owner assigns opaque 128-bit
CSPRNG cluster identities and matches them across generations within a history
scope; representative notes and generation-local dense indices do not serve as
cluster identities, and isolated degree-0 notes remain unclustered.
`GraphTier::Superclusters` and cluster-selected `GraphTier::Lens` queries
require full plain-note access across the Space (`AccessDenied` for
project-pinned or class-narrowed `SpaceGrant` ceilings) so hidden cluster
topology cannot be inferred. Requests carry that scope through `SpaceContext`,
and results retain it in `SnapshotCut`. Cluster supernodes have no fabricated
note card. A `Lens` may select a cluster, intersecting its members with the
existing project, tag and field filters; for callers with full plain-note
access, an unknown or empty-authorized cluster returns `ResourceNotFound`,
without widening the query to the whole Space.
`GraphResult.hidden_count` counts active non-encrypted notes excluded by filters
or node caps, never unauthorized notes. `GraphQuery` also accepts an optional
`causal` basis so callers such as `get_note` can wait briefly for recent
canonical edits before reading graph neighbors. Clustering, identity matching and
membership lookup remain projection owner responsibilities. The existing
500/2000 node caps and 1–2 hop bound remain. `Personal` chat thread reads,
backlinks, and event delivery share one centralized authorization rule enforcing
both thread ownership and `ChatAudience::Shared` isolation.

## Verification boundary

Core tests exercise stale history, exact receipts versus
watermarks, nullable keysets, effect/retry errors, complete board intent and
backup cleanup transitions. Compilation of object-safe ports does not certify
runtime latency, durability, WAL limits or concurrency behavior of future adapters.
