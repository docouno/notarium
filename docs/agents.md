# MCP tools, chat runs and Keepers

`notarium-agents` implements the tool registry, chat supervisor and Keeper
scheduler as Rust library services. They consume core ports for control,
canonical storage, projections and search. Product MCP, HTTP and SSE routing,
browser permission checks and application startup belong to the transport and
composition layers.

## Tool registry

`ToolRegistry` uses one set of input schemas for discovery, validation and
provider tools. An external read PAT or OAuth token discovers 11 of the 27
names, including full inspection of visible abilities. A write token
discovers all 27. Invocation by name uses the same scope check. Authoring,
editing and deleting ability notes (`DocClass::Skill`) also
require live `Cap::AbilityWrite`.
That capability requires a separate interactive attestation or a durable
write-token opt-in, and is unavailable to chat runs and Keepers. See the
[tool name and port mapping](core-contracts.md#port-operation-coverage).

Use the same command key when retrying a logical request within the seven-day
tool journal window. The registry binds it to the credential and normalized
arguments. Invocation keys stay `committed` to enforce `IdempotencyKeyReused` on
mismatched payloads, while compound actions journal tentative content-free plans
(`tentative -> shared`) that are aborted by their owning call on deterministic
pre-commit domain rejections and promoted to `shared` once observed by a retry;
canonical command receipts witness individual committed effects. Each
external corpus mutation registers its
credential and target Space with Control, including intermediate folder creation
inside atomic `create_note_at` and `move_note_to` commands.
The canonical writer checks the synchronous `AuthorityGuard` (covering live
cancellation and the earlier of the call deadline and credential expiry) at
mailbox admission, receipt replay, savepoints and immediately before outer SQL
commit without holding cross-service revocation locks. External results use
the caller's remaining budget through the final delivery decision, including
the wait for the Control writer. The transaction records a successful call
and its retrieval together. A cancellation before that decision rolls back
the retrieval and leaves a separate budget to record the failure.
Tool telemetry records typed operations, references and counters. Each result
includes self-contained Markdown in `content[0].text` and machine-readable
fields in `structuredContent`. The text contains the revision and cursor
values needed for the next call and escapes untrusted control tags. Explicit
role and skill activation preserves the selected instruction bodies.

The detailed `get_note` response includes the first 1024 headings in
`outline` and sets `outlineTruncated` to `true` if more headings follow.
The complete Markdown remains available in `structuredContent.content`.
Concise responses omit the outline and its flag.
The detailed response allows 128 MiB of compact JSON for the entire
`views` array. Repeated rows and escaped characters count each time they
appear. If the array exceeds the budget, the call fails with
`BudgetExceeded`. Use a concise read to retrieve the original Markdown
without expanding the rows.
If the optional neighborhood query exceeds its own card budget, the
response still includes the note and reports `links.status=incomplete`
with an empty edge list.

List cards and ability catalogs each have a 128 MiB budget for batched
metadata. Cards count the encoded title, slug, tags, raw fields and view
blocks. Bucketed tag lookups also check the candidate scan before loading
each page, counting only tag and raw-field payloads and skipping card
fields during tag verification. Ability catalog
scans count the revision snapshots they load. A small `limit` can still
require scanning a large set of candidates. If a batch exceeds its budget,
the call fails with `BudgetExceeded` and returns no partial page. Narrow the
scope before retrying.

Folder and project listings check batched names and descriptions as they
read them. Folder disclosures count the encoded JSON for each requested
occurrence. `get_my_projects` checks each Space's project list and the
combined JSON result across Spaces against the same 128 MiB limit.

Each committed link returns the source note ID and the exact revision
created by that command. A retry reads the same result from the command
receipt, even if a project change has since hidden the original log entry.
Provider checks retain only the fields needed to verify each source.
Checking a search candidate for provider access does not load the note body.

When linking by stable ID, `link` and `link_many` can add the target title
as a display label. Titles must fit the current 64 KiB limit. If a title
contains invalid label markup, the link uses the ID alone. Retries preserve
the original decision.

`create_note` creates missing intermediate folders atomically with the note in
one canonical command (`create_note_at`). The destination must be unused.
Creation rejects `versionToken`. `create_notes` commits each item
independently and returns outcomes in input order. Creation checks every
generated link in the complete Markdown document. If a reference definition
hides a generated wikilink, validation fails before that note commits.
Personal chat validates this syntax before resolving a proposal's project.
A batch with valid siblings still reports failures per item.
A `toTitle` link becomes a
stable ID when exactly one other committed item matches the title (a
self-reference to the note being created remains authored by title). Otherwise,
the link remains authored by title. The tool journals each item's link decision
before the edit, so retries recover the same receipt even when another item
later succeeds. After a project boundary changes, external callers can
retrieve the separate creation and link receipts with current write access
to the recorded targets. New writes remain bound to the selected project.
Operational or rate-limit failures during link upgrades
propagate with `CommitEffect::Unknown` and `RetryAdvice::RetrySameCommand` so
callers retry with the same key; a `linkError` on a successful item reports a
deterministic domain failure of the link upgrade. This includes a replacement
that Markdown would hide, in which case the original title links remain.
Confirmed creation proposals persist the title links shown during review.
Explicit note targets also retain their observed project assignments. Preview
shows these as `linkTargets`. Each new write verifies the assignments and
checks the caller's access to the targets. Receipt replay checks current
readability without rewriting the approved content.
Creation and move proposals check the full destination depth. The 256-folder
limit includes the project and its ancestors below the Space root. For
creation, a live relative path takes precedence over a pasted project prefix
under the caller's read grant. The destination must also pass the write check.
For a project-scoped provider, `move_note` requires the visible project prefix
and strips it before resolving the destination. A Space-wide provider uses
a Space-relative path. The direct move journal keeps the starting folder ID
and prefix length alongside the original slug digest. If the grant changes,
the same command can retrieve its receipt after current authorization of the
live note, destination and addressed path. It cannot start a new move under a
different base. A fixed memory slot cannot be moved directly or offered as a move proposal.

`project` accepts a Space slug for a marked root, or
`<space>/<project-slug>` for any project in that Space. The project slug is
unique across the Space regardless of folder depth. For example, a project
at `Team/Docs` can have the handle `library/team-docs`. A bare Space slug
fails if the root is unmarked. Omitting `project` leaves the session or chat
binding in effect. An unbound session stays unbound when the root becomes a
project. `get_my_projects` returns the short handle for the root and hides
archived projects. Archive status leaves direct access, saved bindings,
descendants and access checks unchanged. `rename_project` requires Space-wide
write authority and accepts `slug`, `displayName`, or both. On the root it
changes the logical name and slug while the folder keeps its empty path.
`rename_folder` permits spelling-only leaf updates on non-root projects under
Space-wide write authority and rejects folded-key changes.

`start_session` resumes an existing flat session by `session.id`, finds or
creates a session by unique `(owner, session.name)` (requiring an unnarrowed
account-wide credential), or opens a fresh unnamed session when no selector (or
only `task`) is supplied, and returns profile, project/context pointers, up to
50 visible abilities, `abilitiesTruncated` (degrading cleanly to an empty list
with `abilitiesTruncated: true` if inventory bounds are exceeded after session
commit), and an optional opaque server-side `abilitiesNextCursor` when
additional abilities can be paged through `list_abilities`. Pass the returned
`session.id` on subsequent calls to reuse the session's bound project and role.
Folder listing, moves and renames resolve relative paths using the explicit
project, then the project bound to the session. A missing cover's
`folderPage.createWith` identifies the nearest writable project by its
current handle and supplies a path relative to it. This hint is omitted when
that project-relative path exceeds the tool input limit of 4096 UTF-8 bytes.

Opening the selected project with `list_notes` lists its immediate folders
and user documents across its visible subtree. Project searches and counts
follow the same structural boundary. Search checks current membership before
counting a hit toward the requested limit. For example, a Space-wide reader
selecting `Team` can see notes in the nested project `Team/Docs`. A grant,
provider or chat pinned to `Team` stops at that project's boundary. A reader
pinned to `Docs` sees paths starting at `Docs` with the parent hidden.
Ordinary folder browsing lists direct children. Project listings and
counts omit folder covers, which have a separate `folderPage` entry. Covers
remain searchable. Profile notes belong to the Space wherever they live.
Root project queries also exclude personal memory, unbound root memory and
Space abilities, even for a Space-wide reader. The folder selection excludes
Space abilities on every page and when an explicit path names that service
directory or one of its descendants. Ordinary Space browsing keeps those folders.

`list_notes` and `list_abilities` share bounded per-instance server-side opaque
continuation stores with per-principal quotas inside the global cap
(`cursor_stale` on expiry, failover, or non-canonical tokens). `list_notes`
binds caller authority, folder, filter criteria and projection cut. Moving
the selected folder or revising its visible ancestors invalidates the cursor
even when all child folders have already been returned. The first page
checks the direct children against the selected note page's cut. A concurrent
rename or move can return `cursor_stale` even when the parent stays in place.
Reopen the directory in that case.
`list_abilities` binds caller authority, effective Space grants, egress target,
resolved target Space/project, filter criteria, and Space `HistoryIncarnation`
over live catalog reads. Both return `cursor_scope_mismatch` on same-Space
scope or filter mismatches and `ResourceNotFound` (with zero branch taint) when
an explicit target resolves in a different Space. Multi-instance MCP
deployments should use sticky session routing for paged `list_notes` and
`list_abilities` calls; when a cursor misses after failover or expiry, callers
receive `cursor_stale` and restart from the page start.
Read-scoped
bearer tokens (`BearerScope::Read`) passing `role` to `start_session` render
the role inline without persisting a session role binding, and `use_role` with
`session` returns `AccessDenied`.
Tools return `versionToken` for optimistic-concurrency preconditions on
subsequent mutations (`edit_note`, `edit_ability`, `remember_*`), while
read-only provenance records (`start_session` profile)
report the observed `revision`.
When a replacement changes the raw header, `edit_note` checks that the
original and resulting headers support structured edits before offering a
preview. Explicit null and tagged roots fail this check. Body edits can
preserve an opaque header, including the separator added by the room.
`edit_note.view` accepts nested YAML mappings such as `nota` filter trees.
It checks the patch before looking up the note. For example, a patch cannot
remove the required `type`. A partial edit can inherit fields from the
existing block. Sorting a custom field without an explicit type requires
a scalar declaration. The patch cannot also use `contains` on that field,
which requires a list. The merged view must satisfy the Space schema before
commit.

`SystemAbilityCatalog` exposes the shipped `research` and `grooming` roles and
their supporting skills. Supply the same decorated catalog to control inventory
and provider disclosure. User-authored roles and skills are ordinary Markdown
notes under `.abilities/*.md` (`DocClass::Skill`) in a non-root project folder,
a Space root (Personal or Shared), or the singleton instance-wide Space
(`SpaceKind::Instance`). A project on the root has its own
`.project-abilities/*.md` directory. Space abilities stay in `.abilities/`.
Per-user suppression lives in `ability_mutes`. The public mute list includes
only visible identities. Runtime selection checks the account's mute filter on
each admitted ability, including skills that moved into scope during the read.
Each ability directory enforces a 512-ability active cap
atomically on write, `edit_ability` separates canonical content edits from
per-user `muted` toggles and applies combined rename-plus-edit updates in one
atomic canonical `RenameNote` command, and `start_session` validates role
activation budgets and persists `active_role` atomically inside `StartEpisode`.
A retry of a content edit checks the canonical receipt using a digest of
the planned patch. For a committed edit the response uses the authorized
result revision. The caller needs no access to the previous project's
history, and the control journal stores no copy of the skill text.
After `start_session` commits, a batch budget failure in an optional
section preserves the session ID. The response identifies the affected
section through `profile.truncated`, `role_unavailable`, `abilitiesTruncated`,
`project.index.truncated` for child folders or
`project.index.countsAvailable=false` for counts. A later call can load
the section again. Project identity, folder, children and cover come from a
single canonical snapshot. Counts can use a later projection cut after
ordinary note writes. If a folder change such as a new project boundary or
cover replacement intervenes, the response omits counts and `knownValues`
and sets `countsAvailable=false`. A credential revocation prevents delivery.

Project memory binds to the exact project folder ID and category. A new
root-project slot uses `project-memory-<category>` so it can coexist with
personal `memory-<category>` in the same folder. A root-project grant alone
cannot access personal memory.

An external caller can replay a committed `use_role` binding even if the
catalog has grown too large to look up attached skills. The response includes
the pinned role instructions and sets `skillsUnavailable=true`. The two
skill lists are empty. Initial activation still checks the budget before
binding the role.

Effective precedence is the selected project, Space, Instance, then System.
Resolution skips ancestor projects. Runtime activation pins exact canonical
note revisions. Under in-app provider execution,
project-confined providers stay strictly inside their consented project (plus
`Instance` and `System` abilities when `Skill` is consented) without reading
Space-root `.abilities/`, unscoped `list_abilities` and bare-name or bare-ID
lookups stay local to the primary Space, `Instance`, and `System`, and explicit
foreign `space`, `project`, or `note:<space>:<id>` targets (and episodes
carrying a foreign `project_hint`, inspected via Control-only
`episode_project_hint` before any foreign catalog lookup) require Space-wide
`Skill` consent and record branch taint plus coarse `class_scopes(Skill)` /
`folder_scopes` post-admission (keeping them on `Ok` or `commits_on_error` and
discarding them on uncommitted transient or authentication failures). Directory
browsing uses canonical folder paths and cover notes, and `ViewResult` carries
`source_folder` and `source_project` (rejected fail-closed on lagging cuts when
a `project_root`-pinned caller's recorded folder does not match the pin) so
project drift records coarse `folder_scopes`.
Unscoped `search` and `recall` (without `project` or an episode `project_hint`)
stay scoped to the caller's single default Space (pinned Space for runs/Keepers,
Personal Space or sole project-pinned Space for external callers), matching
`list_notes`, folder operations, and `list_abilities`;
explicitly targeting a consented foreign `project` crosses the Space boundary
and commits branch taint. Search, recall and detailed note views
delegate to the injected ports. Recall budgets apply to approved chunks, with
a per-source token cap that defaults to half the requested budget.
External results use the current class and read fences and revalidate live
credential and Space visibility before returning results. Provider results also
require consent for the actual source and its project placement; reading
instance-level abilities from `SpaceKind::Instance` is exempt from cross-space
branch taint while still enforcing `DocClass::Skill` egress consent. Under
`InAppProvider`, `ToolRegistry::call` enforces a single conservative exit
chokepoint: hidden disclosure/consent failures (`ClassEgressForbidden`,
`ProviderConsentRequired`, `AccessDenied`, `Provider::Unavailable`) collapse to
`ResourceNotFound` via `corpus::provider_hidden` (preserving `SpaceReadOnly`
where non-hidden). Preflight candidate filtering isolates untainted probes via
`with_preflight_taint()`; coarse `class_scopes` and `folder_scopes` are recorded
strictly post-admission, and exact `disclosed_notes` are recorded only on `Ok`
content disclosures (`get_note`, `search`, `recall`, `preview_proposal`, prompt
references, `get_ability`, `use_role`, `use_skill`). Directory and view
listings (`list_notes`, `query_view`) record coarse `class_scopes` and
`folder_scopes` without inserting every listed card into `disclosed_notes`.
A monotonic `ToolEffectState` lattice (`None < PlanCached < ReplayedCommitted <
CommittedNew`) distinguishes cached journal plans from committed canonical
mutations. On `Err`, uncommitted transient and authentication errors discard
pending egress and taint; `PendingTaint::commits_on_error` domain errors or
committed mutations keep conservative post-admission `class_scopes` and
`folder_scopes`, clear `disclosed_notes`, and commit admitted taint with zero
post-error RPC settlement. `get_note` accepts an optional `space` selector for
unambiguous lookup when the same `NoteId` appears across Spaces. Tool display
text is rendered header-first (`noteId`, `spaceId`, `folderId`, `projectId`,
`versionToken`, `nextCursor`, `abilitiesNextCursor`, `truncated`, plus fixed-size
atomic identifiers/tokens of nested `folderPage` and `activeRole`) before
variable-length metadata (`path`, `title`, `degraded`, `nextAction`), content,
or item tails; display budgeting truncates only free-text string fields (while
keeping generated `[nota view]` and `## <noteId>` lines atomic), shrinks
structured collections (`items`, `notes`, `abilities`, `results`, `projects`,
`sources`, `skills`, `folders`) by whole elements, and budgets JSON tool error
replies atomically so truncation never emits malformed JSON, severs atomic
tokens, or skips unseen paginated items.
`DomainError::AuthenticationFailed` is excluded from
`PendingTaint::commits_on_error`, and both `AgentRunSupervisor` and
`KeeperTurn` abort immediately instead of returning a tool error reply to the
model. Scope overflow fails closed with `BudgetExceeded`. Encrypted notes are
excluded from both surfaces.

Search and recall use the configured embedding provider for clean query text
within a run's pinned Space under the same provider, project and class consent
as external MCP calls, with an additional disclosure ceiling for model-authored
queries: for in-app chat runs and Keepers, the remote embedding provider must
also be consented for every non-encrypted `DocClass` previously disclosed to
that run (recorded on its provider call log) and for every class allowed to its
active completion provider, and a project-only remote embedder also requires
that every prior non-query disclosure in the run (and its active completion
provider) stayed confined to that same project; otherwise remote query embedding
degrades cleanly to lexical search with `provider_unavailable` (and direct
embedding calls fail with `ClassEgressForbidden`). Direct `SearchEngine`,
projection and canonical reads enforce the unified Two-Phase Space Boundary
Gate: Space membership, active lifecycle, history incarnation and pure filter
syntax are validated before tainting, and entering a foreign Active Space
commits branch taint regardless of hit count, recipient filtering, recall
packing, lookahead chat overflow truncation witnesses, or post-boundary domain
errors (`InvalidCutoff`, `ResourceNotFound`),
while remote query embedding remains confined to the run's pinned Space
(`authorize_remote_embedding_query`). An unavailable remote embedding leaves
full-text matches available and reports `provider_unavailable`. A scheduled
Keeper's approved role and skills must still be current at dispatch. The
embedding request carries only the query text.

## Chat runs and confirmation

`AgentRunSupervisor` drives completion and tool calls for a canonical branch.
A Personal run pins writes to its thread's Space (Personal or Shared). External
Space reads (`TAINT_EXTERNAL_SPACE`) and secret-content reads
(`TAINT_SECRET_CONTENT`) taint the thread monotonically via distinct bits in
`chat_threads.ext_space_tainted_mask` (secret-only proposals persist bit 1
without fabricating external-Space bit 0), and run settlement retires exact
run-cancelled pending credentials via `cancelled_by_run_id` across `Cleared` and
`Changed` retries (including closing/archived Space retries) using explicit
`PendingStage` lifecycle tracking and `pending_watermark` reconciliation. In a
Personal chat anchored in a Personal Space (`SpaceKind::Personal`), a
reversible note or memory action with a tainted thread or an out-of-Space
target can produce a proposal when the interactive owner has permission on the
target; Personal threads anchored in a Shared Space reject tainted or
out-of-Space writes directly rather than emitting proposals. The tool entry
records the proposed action and observed revision or expected absence without
applying the write.

The owner inspects and applies the proposal with current interactive authority
through typed `ProposedDiffPreview` and `ConfirmedDiffOutcome` responses.
Before offering an edit, the tool checks the resulting frontmatter against
the same protected-field rules used for the write. New content must meet
the [note title limit](syntax.md#note-titles) and the
[frontmatter limits](syntax.md#yaml-surgery). The preview skips unchanged
prefixes and suffixes when locating changes. If the combined diff exceeds
20 KiB, it reduces the context and the excerpts around individual edits.
It shows both ends of a large replacement and marks omissions. A `\ Bare CR` marker
distinguishes a lone carriage return from a newline.

Confirmation applies the original plan and checks the current room
state. For example, a room can retain a deletion marker for a field that is
absent from the document. Replacing it with a value the shared map cannot
represent returns `FmNotWritable` and preserves the deletion intent.
When an edit introduces frontmatter, connected editors receive only the
prose in the shared body.
Creating or moving a folder cover into a folder with a different cover
returns `PathConflict`.

For `link` and `link_many`, the preview identifies the source revision and
the intended target from metadata. Preparing a batch does not require
parsing up to 100 source documents for link placement. If a ready step no
longer matches its source revision or project assignments, the whole preview
fails. Only items rejected while preparing the plan appear as rejected items.
Previews check all stable endpoints together per Space, including links inside
creation proposals. A move or creation preview requires the same Space
sequence across its source, destination and link checks. Previewing a
changed source revision returns a revision conflict.
After a folder transfer, retries of note edits, moves, renames and links
can recover a completed receipt under current authorization even if the
caller cannot read an earlier revision. A patch, file name or link title
digest can identify an existing command but cannot supply new content.
At confirmation, Canonical checks that the inserted link would be visible in
the Markdown.
For example, an unclosed code fence can cause `validation_failed` and leave
the source unchanged. A batch reports this failure on the affected item.

Proposal payloads live in the typed `chat_proposals` SQL table without
sentinel framing inside message text, are read via `ChatPort::read_chat_proposal`
under interactive `DirectHuman` personal-owner authority (separate from
`ChatPort::read_chat`, which reads chat entries), and are verified at commit by
canonical storage.
For a create or move, preview and confirmation check the destination path
and the entire ancestor chain recorded by the proposal. A reviewer whose
access has narrowed to part of that chain must request a new proposal.
Both checks reject a previously missing path component created independently.
A later step may reuse an unchanged prefix created by the same proposal.
The displayed destination for a create remains relative to its project.
Confirmation identifies its thread, entry and digest, and enforces the typed
canonical effect kind recorded on the proposal row. Control revalidates
the credential independently for read and write, so reading the tainted
branch cannot taint the write context. Under `InAppProvider`, proposal preparation verifies live provider consent
before reading target bodies or titles, records disclosed edit previews in
`disclosed_notes`, stages admitted taint (including external taint when a
foreign Space was targeted or observed) on the per-call auth context so the
single `ToolRegistry::call` exit commits admitted scope and taint on `Ok` or
`commits_on_error` domain rejections while discarding cleanly on transient and
authentication failures, and validates previews and proposal envelope size
before returning. Canonical storage checks the exact
proposal and its model turn before applying each step. The observed revision
or absence guards the effect and a repeated confirmation returns its receipt.
Applying a proposal requires no provider call. Revocation covers the
credential and both the proposal source and destination Spaces through a
synchronous `AuthorityGuard` checked at mailbox admission, receipt replay,
savepoints and immediately before outer SQL commit.

A SpaceGroup run is confined to its shared Space. The queue admits up to 16
pending inputs per thread. Enqueue and run completion serialize on the current
run, so an accepted input remains reachable during handoff. The supervisor
revalidates the queued sender and preserves their selected run options. If the
first append to an idle thread loses its acknowledgement, a retry with the same
identity can start the reply once while the original sender registration is
live. Completed submissions return their original receipt. A
queued input after an intervening peer message is materialized as an ordinary
Human entry from its sender. Starting a new run requires a separate activation.
Redaction erases the peer body and retains the minimum author and turn
classification needed for this rule. If a redaction loses its commit
acknowledgement, the supervisor preserves the unknown outcome and invalidates
potentially stale viewer history. Retry with the same command identity.
Repeating a committed redaction preserves streams opened against the updated
history. Peer messages reach the model with their
canonical author and an untrusted-content marker. The initiating principal
can stop its run. Stopping another participant's run requires current Owner
or Editor access to the Space. `stop` checks the caller's `AuthorityGuard`
before cancelling that specific run, while `rollback_run` performs
stop-and-drain for an authorized local active run.

Provider dispatch rechecks every canonical source referenced by the prompt
alongside the branch's monotonic 4-field `BranchEgressScope` (`class_scopes`,
`folder_scopes`, `disclosed_notes`, `system_ability`).
Admission uses current membership, document classes, live note/project
placements (via `ProviderEgressLease::verified_disclosed_notes()`), `Active`
lifecycle, and the selected provider's consent. Moving a disclosed note from
project `P1` to `P2` blocks dispatch under a `project_only(P1)` provider while
remaining valid under an authorized Space-wide provider; moving, renaming, or
deleting unrelated notes or folders never invalidates the branch. If admission
fails, choose an authorized provider, start a new thread, or fork from an
earlier clean entry (compaction inherits `BranchEgressScope` monotonically).
Redaction stamps `chat_entries.redacted_at_seq` and invalidates all descendant
`Compaction` summaries on the branch, while provider egress verifies that no
derived entry has an ancestor redacted after its `created_space_seq` rather
than traversing per-edge provenance proofs.
Automatic compaction records `compacts_through` on the `Compaction` entry and
keeps newer turns in the next prompt using a pure `select_compaction_cut`
selector that preserves tool-call/result groups and skips prior checkpoints.
When a group accumulates more than 200 entries between AI activations, the
supervisor summarizes the oldest remaining prefix in bounded windows before
answering the latest message. Tombstones contribute no content to a summary,
and retained entries keep their canonical `BranchEgressScope` and
`chat_entry_note_refs` witnesses across compaction.
If a run stops between tool results, the next prompt replays only calls with
recorded responses and includes unpaired tool output as labelled historical
data. The full parent chain remains available through `read_chat`.

Chats and Keepers stop loading role and skill documents as soon as the
combined text alone exceeds the 8 MiB provider request limit. The final
request must still fit after encoding and pass the model's token checks.

Run rollback uses canonical mutation provenance to undo eligible note effects
while preserving later manual edits. Retrying the same run and command key
returns the original rollback receipt under current authorization. The writer checks every
note named in the stored response against current access, including
notes skipped because of manual edits or an active room. This check reads
current access data without collecting note titles. Purging a referenced
note erases new receipt details. The remaining envelope contains the receipt
token and empty result lists.

Rollback allows 128 MiB for encoded note snapshots, the previous normalized
titles needed for aliases and the group keys of removed board ranks.
A separate 128 MiB covers the resulting note revisions, rank removals and
the run record. Each rank counts once even if both endpoints
are affected. The current schema can make the output larger than the input.
If either budget is exceeded, the entire rollback fails with `BudgetExceeded` and no changes commit.
This means a sufficiently large run can have no automatic rollback.

PostgreSQL restores large runs in batches within one transaction. It frees
all affected names before restoring any of them, so a name swap can cross
batch boundaries. A failure in any batch rolls back the entire operation.

## Stream replay and runtime ownership

Each active run publishes canonical progress through a `tokio::sync::watch`
channel backed by `StreamSnapshot` (`run`, `committed_leaf`, `revision`,
`redacted`, `incomplete_step`, `terminal`) and a bounded `EphemeralStep` buffer
(`256 KiB` per step, with `TextDelta` chunks capped at `16 KiB` and each
`ToolCall` buffered whole within the `256 KiB` step budget).
Viewers resume with `StreamCursor { run, committed_leaf, revision }`. When a
viewer lags behind, reconnects, or observes a thread redaction via the
`ThreadRedactionState` watch channel, the stream emits a `StreamRead::Snapshot`
carrying the latest committed leaf, `redacted` flag and any `incomplete_step`
to discard before consuming subsequent live deltas or terminal status. Use
canonical entry sequence numbers to reconcile committed events.
Disconnecting a viewer releases its subscription while the admitted run
continues. A viewer's own credential expiry or revocation closes both catch-up
and live delivery, including while waiting for the next update. A provider
token limit or content filter preserves the partial model text and the
interruption reason in the model entry and ends the run with a failure event.

Local composition supplies an exclusive open data-root writer and shares a
`RevocationHub` (backed by `CancellationRegistry` and a monotonic
`pending_watermark` across staged pending revocation states) across the
supervisor and control/provider services. Post-commit revocations cancel
matching admissions, active provider calls and viewer subscriptions immediately
without blocking cross-service fences.

Clustered composition supplies `ClusterRunAuthority` tied to the active
Space writer. Enroll each serving instance's local hub in the shared
`SessionRevocationPort` (`CancellationRegistry`), and use that same registry
for control's post-commit revocations.
`RunOwnershipRequest.transition` distinguishes `Vacant` admission from
`Handoff` to a successor under the current writer and `Recover` after
`LiveRunOwner::prior_owner_fenced` confirms the predecessor is fenced during
`register_owner`. When human chat input arrives for an orphaned `active_run`,
`ClusterRunAuthority::fence_orphan` returns positive ownership evidence and
blocks replacement ownership while the orphan is cleared before recording the
input. When a local run exits without clearing its canonical claim (for example
after a transient queue-check failure), the supervisor keeps no in-memory
abandoned sidecar: the next `start` or `enqueue_input` detects that the claim
is no longer live in `RevocationHub` and atomically reclaims it through
`ChatPort::reclaim_local_abandoned_run` (guarded by
`ServicePurpose::ChatRecovery` and current writer generation/epoch, falling back
to `Recover` for prior-writer orphans). Losing the writer lease cancels the run and closes the writer's viewer
subscriptions. `ClusterRunAuthority::admit_chat_write` checks the active run
owner or the idle Space writer before looking up an existing input receipt or
committing human chat input (`ChatInput`) or redaction (`ChatRedaction`), and
losing the route cancels the command. Active chat runs and scheduled Keepers
fence their runtime chat and corpus writes with `AgentRuntimeWrite`.

## Scheduled Keepers

`KeeperScheduler` polls durable due slots and runs with an admitted
`ScheduledRun` credential. Applications drive `poll` with their clock and
cancellation token. Polling admits newly due schedules while earlier runs are
active, up to the shared worker limit. `tick(now)` waits for the runs from one
due scan. Each scan admits a schedule at most once, even if a clock change
makes its next slot visible on a later page. Each slot has one winner.
When the provider truncates or filters a
reply, the log retains the partial model text and its interruption reason, and
the receipt records failure.
Reconciliation records expired unfinished runs as `Unknown` after ownership
checks. Clustered composition supplies `ClusterKeeperAuthority` for slot
leases and positive evidence that an expired run has no live owner.

A missed series of slots results in one catch-up run. The cron calendar uses
IANA timezones and chooses the earlier UTC instant of a repeated local time.
A skipped local time has no slot. A finite calendar issues its final run and
records exhaustion.

The schedule pins an approved role and its nested skill revisions. A mismatch
detected when claiming a due slot pauses the schedule with `RoleChanged` before
starting a run; if the approved role or a pinned skill drifts after a run has
already been claimed and before provider dispatch, the run is rejected and
recorded as `Failed` (the schedule pauses with `RoleChanged` on the next due
slot claim if the calendar remains active). The owner reviews the new
references before re-approval. The run has no browser session
or episode. It uses the owner's provider budget, can write AgentMemory in its
admitted scope and appends only to the Keeper log bound to its schedule and
exact Space/project. Changing that scope chooses a separate log.

See [control schedule authority](control.md#schedule-persistence-and-run-authority)
for the durable claim and credential contracts.

## Verification

`make test` runs unit tests for tool schemas, cursor boundaries, stream framing,
permission fences and calendar behavior. The
`fitness-gates` integration suite in `tests/agents_runtime.rs` composes the
registry and runtimes with SQLite and PostgreSQL 16 storage and offline
loopback providers. The project-scoped MCP tests run the projection and
search engines against SQLite and PostgreSQL 16, then check listing, inline
views, search and recall after canonical writes. Session tests pause between
the canonical snapshot and the projection read, and check the messages sent
to a loopback provider by bound and unbound chats. Fault-injection fixtures exercise retries
and lost acknowledgements. Canonical and control tests cover database receipts,
storage schemas and recovery. HTTP transport and production cluster authority have separate
integration requirements.

### First Keeper rollback

The release integration test times the first public supervisor rollback of nine
changed memory notes. It includes live authorization, the registered collaboration
hub and the durable commit. Each test also verifies all nine restored digests
and the receipt returned by a retry after the timer stops.

The limits apply to **each** release series of 20 fresh calls. A single
slow call can leave p95 unchanged, so both p95 and the maximum must pass.
Choose the [High or Medium reference](storage-performance.md#storage-acceptance-by-hardware-class)
before testing. All times below are in milliseconds.

| Reference | SQLite p95 | SQLite max | PostgreSQL p95 | PostgreSQL max |
| --- | ---: | ---: | ---: | ---: |
| High | <6 | <25 | <10 | <35 |
| Medium | <13 | <19 | <24 | <50 |

The isolated references each use ext4, 8 vCPUs and 16 GiB RAM. Both databases
ran on each reference. These measurements cover the `apps/api` tree
`897acf5b446fb388ff94a0e4701ae1368bb6553e`. Each cell reports median / p95 / max.
The first call of each series warmed the fixture and is excluded. Rows are in
run order within each reference.

| Reference | Series | SQLite | PostgreSQL | Result |
| --- | ---: | ---: | ---: | --- |
| High | 1 | 4.2055 / 4.714 / 4.716 | 6.3525 / 7.206 / 7.966 | Pass |
| High | 2 | 4.2725 / 10.746 / 11.495 | 6.4 / 12.719 / 12.776 | SQLite p95 exceeded, PostgreSQL p95 exceeded |
| High | 3 | 4.225 / 5.398 / 11.169 | 6.392 / 11.221 / 13.469 | PostgreSQL p95 exceeded |
| High | 4 | 4.158 / 5.031 / 5.355 | 6.4565 / 7.238 / 7.343 | Pass |
| High | 5 | 4.1955 / 5.553 / 5.756 | 6.2895 / 6.837 / 8.342 | Pass |
| High | 6 | 4.1035 / 4.618 / 4.821 | 6.3165 / 6.942 / 7.114 | Pass |
| Medium | 1 | 9.3275 / 11.651 / 12.722 | 14.7755 / 20.154 / 26.218 | Pass |
| Medium | 2 | 9.104 / 10.59 / 98.789 | 14.9595 / 27.374 / 85.101 | SQLite max exceeded, PostgreSQL p95 exceeded, PostgreSQL max exceeded |
| Medium | 3 | 9.362 / 10.776 / 12.977 | 13.983 / 15.869 / 18.53 | Pass |
| Medium | 4 | 9.576 / 11.713 / 11.818 | 14.8095 / 21.609 / 23.019 | Pass |
| Medium | 5 | 10.0895 / 12.529 / 13.673 | 15.4455 / 23.615 / 38.336 | Pass |
| Medium | 6 | 9.2675 / 11.237 / 11.318 | 14.6705 / 17.727 / 20.41 | Pass |

The first attempt had misses on both references. On High, a cluster
of slow calls spanned series 2 and 3 and coincided with increased I/O pressure.
On Medium, the largest outliers occurred on separate calls in series 2.
These observations do not establish a cause. All calls restored the nine
digests and replayed the receipt. A full repeat on the same build and hosts
(series 4–6) passed every limit. The earlier misses remain relevant when
assessing tail latency.

<details>
<summary>Earlier measurements before the batch and Markdown fixes</summary>

On the earlier build, all six isolated series passed.

| Reference | Series | SQLite | PostgreSQL | Result |
| --- | ---: | ---: | ---: | --- |
| High | 1 | 4.1175 / 4.695 / 5.081 | 6.305 / 7.295 / 7.516 | Pass |
| High | 2 | 4.209 / 4.906 / 4.979 | 6.32 / 6.616 / 7.61 | Pass |
| High | 3 | 4.1945 / 4.36 / 4.779 | 6.3165 / 7.831 / 8.344 | Pass |
| Medium | 1 | 9.196 / 11.157 / 12.232 | 15.049 / 18.353 / 19.626 | Pass |
| Medium | 2 | 9.8435 / 12.411 / 12.432 | 14.347 / 21.318 / 26.733 | Pass |
| Medium | 3 | 8.5785 / 9.859 / 9.962 | 14.529 / 18.424 / 19.786 | Pass |

An existing Medium development environment with the same CPU and memory
limits and filesystem type showed more variable PostgreSQL latency on the
same code. Five of nine series exceeded the maximum and one of those also
exceeded p95. All calls restored the nine digests and replayed the receipt.
The cause of the outliers remains undetermined. Keep failed observations
when repeating a measurement on a quiet reference system.

Additional runs in the development environment

| Reference | Series | SQLite | PostgreSQL | Result |
| --- | ---: | ---: | ---: | --- |
| Medium | 1 | 9.99 / 11.971 / 12.668 | 14.9865 / 18.226 / 26.812 | Pass |
| Medium | 2 | 9.4035 / 10.184 / 10.976 | 14.7575 / 21.361 / 55.863 | PostgreSQL max exceeded |
| Medium | 3 | 9.9465 / 11.385 / 11.859 | 15.4875 / 23.803 / 148.295 | PostgreSQL max exceeded |
| Medium | 4 | 8.7035 / 11.696 / 15.078 | 14.493 / 16.684 / 38.02 | Pass |
| Medium | 5 | 9.833 / 11.151 / 14.652 | 15.0675 / 17.658 / 81.488 | PostgreSQL max exceeded |
| Medium | 6 | 9.7145 / 10.482 / 10.685 | 15.228 / 21.547 / 22.668 | Pass |
| Medium | 7 | 9.7705 / 12.466 / 12.53 | 15.0685 / 18.338 / 21.207 | Pass |
| Medium | 8 | 9.201 / 9.839 / 11.376 | 16.058 / 24.009 / 53.896 | PostgreSQL p95 and max exceeded |
| Medium | 9 | 9.0385 / 11.605 / 15.326 | 14.364 / 18.311 / 324.648 | PostgreSQL max exceeded |

</details>

The component benchmark measures 1,000 canonical storage commands separately.

Run the following command from the checkout root on a quiet reference system.
Use a disk-backed Cargo target for SQLite WAL with `synchronous=FULL` and a
disk-backed Docker data volume for PostgreSQL 16 with `fsync`, `full_page_writes`
and `synchronous_commit` enabled. Each invocation starts a new PostgreSQL volume
and runs both backends sequentially. Sample 0 warms the fixture. Samples 1–20
use fresh state; each 20-sample series must stay strictly below both the `p95`
(19th fastest of 20) and `max` limits for its database. Qualify a reference with
three complete invocations, retaining all individual timings and test outcomes.

```sh
sh docker/storage-fixtures/with-storage-fixtures.sh exec-custom \
  sh scripts/control-db-fixture.sh run-durable sh .devkit/runtime/devkit.sh cli exec \
  --component apps/api --network none -- sh -ec '
    for sample in $(seq 0 20); do
      echo "ROLLBACK_SAMPLE $sample"
      cargo test --release --locked --offline -p fitness-gates --test agents_runtime \
        keeper_turn_cases:: -- --nocapture --test-threads=1
    done'
```

Each sample must report two passing tests and a `Product rollback sample` in
microseconds for each database with nine restored memories. Cargo checks the
restored state and replay. Compare the reported times with the selected row.
