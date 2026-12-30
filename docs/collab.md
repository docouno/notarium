# Live collaboration

`notarium-collab` provides transport-independent rooms for `UserDoc` notes.
A room serializes commands for one note in one Space. It uses two UTF-16 Yrs
documents so validation and pending writes can stay isolated from the state
visible to peers. Editors can modify notes. Viewers can read the current state
and share presence. The shared types are `Y.Text("body")` for plain Markdown
and `Y.Map("fm_overrides")` for frontmatter changes.

## Session integration

Create a `CollabHub` for a canonical runtime inside Tokio and call `register`
to install the live command interceptor. Keep the hub for the runtime's lifetime,
stop transport ingress and call `hub.shutdown(&budget)` to settle and close
active rooms cleanly before shutting down the canonical runtime. If the wait
expires, retry shutdown with a fresh budget. After a crash
or lease takeover, room admission or maintenance replays any acknowledged tail
left to checkpoint. At composition time, register the hub on the shared
`SessionRevocationPort` (`CancellationRegistry`) with
`hub.subscribe_revocations(registry)` for post-commit versioned revocation
and room settlement. An authenticated
transport calls `hub.connect` with its `SpaceContext`, the note ID and a
`CollabSessionAuth`. The latter carries the same registration lease,
cancellation signal and optional absolute expiry issued by the authentication
owner. Initial admission reads the room and its history in one snapshot
within the caller's budget. After handoff, the peer has its own handshake
timeout. Autonomous agent and keeper edits enter through canonical commands.

Room admission and durable updates use the note's current nearest project.
Moving a folder or marking it as a project can change that assignment while
the note revision stays the same. A peer who loses access receives a policy
close (1008). The room processes pending membership changes before queued
frames and checks existing peers against the placement used for a new
arrival's presence snapshot. It also checks the sender's current access
before applying an awareness update, even if the notification of a move
has yet to arrive. The writer rechecks queued updates before admission.
Recovery can settle the already acknowledged log prefix under its original lease and
lineage when the former editor no longer has access. An editor admitted in
the new project sees those edits on joining. Archiving a project alone
does not change access.

Send binary payloads with `CollabPeerSession::send` and read authorized events
with `recv`, or call `CollabPeerSession::split` to obtain independent
`(CollabPeerSender, CollabPeerReceiver)` halves for full-duplex adapters without
cancelling in-flight delivery checks. Call `recv` when the transport is ready
for the next event, since this call checks the recipient's current access before
releasing data (using a linearizable authorization commit-generation cache with
single-CTE re-certification on SQLite, and a single-statement autocommit CTE on
PostgreSQL). Flow control stays
at this boundary. `SessionEvent::Close` carries the transport close code and
reason (`1000` disconnect, `1001` shutdown, `1002` protocol error, `1008`
policy/revocation, `1009` oversize, `1011` internal/storage unavailable,
authorization timeout, or `NotReady`, `1013`
slow consumer or room/peer capacity limit, `4409` lineage mismatch).
The HTTP layer supplies the WebSocket upgrade and admission credentials.

## Binary protocol

The inbound payload limit is 2 MiB and at most 128 concatenated messages per
frame. The first payload contains exactly one `LineageHello`. After
`LineageReady`, payloads can concatenate standard y-sync v1 sync and awareness
messages. Joining a resident room on its current lineage checks the durable lease and
current note permissions without reloading the Markdown or CRDT snapshot.
The server sends its initial `SyncStep1` after `LineageReady`. The
protocol decoder discards Viewer `SyncStep2` and `Update` messages while
preserving other messages in the same payload, caps `SyncStep1` client counts
and decodes only clients already known to the live document. Peer updates are
bounded per message (clients, blocks, delete ranges) and per room lineage
before Yrs decoding. Empty `[0, 0]` updates advance `peer_write_seq` and ACK at
the current durable watermark without writing no-op WAL rows. The server can
concatenate updates and an author's acknowledgement in one binary payload and
chunks outbound batches to stay within 2 MiB. Presence lives in memory and belongs to the connection that published it, and
awareness updates are broadcast to the other peers in the room without echoing
back to the sender. Each peer can own up to eight awareness client IDs in a room
(up to 1024 entries and 256 KiB of awareness JSON room-wide), and duplicate
client IDs in one awareness message are rejected.

Each custom message uses a lib0 unsigned tag followed by a length-prefixed byte
buffer. All custom buffers start with the version byte `1`. The following
table lists the remaining fields in wire order. Integers are lib0 unsigned
varints unless marked `u8`. Strings are length-prefixed UTF-8. An optional
revision uses a `u8` presence flag followed by the string when the flag is 1.

| Tag | Message | Direction | Remaining fields |
| --- | --- | --- | --- |
| 100 | `LineageHello` | Client to server | Mode `u8`. Fresh is 0. Reconnect is 1 followed by history incarnation, lineage epoch, optional base revision. |
| 101 | `LineageReady` | Server to client | History incarnation, lineage epoch, current revision, lease epoch, role `u8` (Viewer 0, Editor 1), frontmatter writable flag `u8` (0 or 1). |
| 102 | `LineageMismatch` | Server to client | Current history incarnation, current revision, current lineage epoch, optional verified base revision. |
| 103 | `ServerAckWatermark` | Server to Editor | Lease epoch, peer write sequence, room update sequence. |
| 104 | `PolicyRejected` | Server to Editor | Policy reason `u8`, safe message string. |

An incarnation occupies 16 raw bytes. A Fresh peer starts with an empty
Y.Doc. Reconnect ties the persisted Y.Doc to the Space, note, history
incarnation and lineage epoch received with `LineageReady`. On a mismatch
the server sends tag 102 and closes with 4409 before state-vector sync. The
client can use the current Markdown and a verified base revision, when
available, for a three-way merge. The server verifies the base against the
same note and Space in the same history. A historical base is confirmed
only when the reader can see both the recorded and current placements.
If the advertised head becomes historical while a Ready or Mismatch frame
is queued, delivery applies the same check to that revision.
Restore can change the incarnation even when a note retains the same
numerical lineage.

The peer write sequence starts at 1 and counts accepted write messages on one
connection. The room update sequence is scoped to the lease. An Editor that
violates document policy receives tag 104 followed by 1008. Reason values
from 1 through 8 respectively mean malformed update, missing causal
dependencies, forbidden shared type, invalid body content, frontmatter not
writable, deleted map key, protected key and invalid frontmatter value.
The room settles any accepted prefix and delivers the authorized Update and
ACK before the terminal event. The session stops accepting input as soon as
the room rejects a message. The registration remains available for revocation
through the last frame. Each frame requires current session and note permissions,
and room updates also require the current lease. Idle unload can invalidate a
lease while a stalled transport waits to receive the next frame.
Revocation, expiry and loss of required access also close a session with
1008. The initial Hello timeout is 10 seconds by default.

## Carrier and durability

Frontmatter overrides take strings, finite numbers that round-trip through a
JavaScript number, booleans, lists of strings, or the exact object
`{"$unset": true}`. Use that marker to remove a field from the YAML and
retain deletion intent in the shared map. Deleting a map key violates the
protocol. The room protects `id`, `class`, `space_id`, `folder_id`,
`revision_id`, `ability_id`, `__proto__`, `notarium-id`, `notarium-created`,
`notarium-source`, `slug`, `title` and `view`.
The server advertises body-only editing for headers with anchors, aliases,
duplicate keys or other YAML constructs the byte-preserving editor cannot
edit. A prose-only checkpoint reuses the original header bytes. A field
checkpoint applies only the changed intents and preserves comments and
untouched entries. The carrier preserves the exact body even when it begins
with a byte-order-mark character or a literal Markdown fence.

A new lineage installs its initial CRDT snapshot before the first Ready.
Each peer update is validated in staging, committed to `collab_update_log`
under the active lease and published to live state before the durable ACK.
Before the log append, the room checks that the projected Markdown fits
the 64 MiB uncompressed blob limit, including pending fields and generated
view IDs. The selected [note title](syntax.md#note-titles) must also fit
64 KiB before the room accepts a peer edit. The room validates the
[resulting frontmatter](syntax.md#yaml-surgery) with pending field edits
included. A reference in the first H1 can depend on the length of the
document, so edits elsewhere can also require the room to recheck the title.
Local edits update a conservative byte count. The room checks
the exact projection when that count cannot establish that the update fits.
An oversized update leaves the earlier accepted updates intact.
The writer checks each author's current session registration after waiting
for queue capacity. It checks cancellation and expiry for the whole batch
before the mailbox send while those registrations are held.
The write transaction checks the room lease and canonical write authority again.
Closing a valid `nota` block in a peer update can assign its ID as part of
that same staged update. A prepared command applies its planned body edits
without generating IDs for other blocks. The room checks the complete
proposed header, including fields outside the shared map.
A checkpoint projects the committed CRDT state into Markdown,
persists the snapshot and compacts the covered log prefix in one transaction.
A durable peer ACK does not advance the canonical change feed. A checkpoint
that changes the Markdown publishes the revision consumed by projections and search.
The defaults checkpoint after 3 seconds idle, 60 seconds periodic, or 128
updates, with up to 512 opening or active rooms per hub, 128 rooms per Space,
and 4096 total connected peers (`CollabConfig` is `#[non_exhaustive]`). An empty
room unloads after 30 seconds.
The actor budgets 2 milliseconds (`wal_coalesce`) by default to group pending
peer updates when multiple editors are connected; a single active editor flushes
immediately after draining any already-queued mailbox frames.
A queued canonical command ends that window and settles the accepted batch
before the command runs. Durable acknowledgements also include writer queue
time and storage commit time.

Recovery reads the carrier and snapshot first to identify the field intents
already applied to YAML, then replays the durable tail. Admission can recover
a fenced room on demand. Maintenance can call
`recover_fenced_rooms` with `CollabRecovery` authority for a Space history.
The hub resolves a lost open reply against durable state under its room slot.
Direct commands can also recover an orphaned lease. Space closure settles
active rooms and durable fenced tails before archiving.
A tail without an initial snapshot remains available for diagnosis and
cannot admit sync.

The live command interceptor routes note edits, verified external observations
and board moves through the room, returning their typed canonical outcome
directly on commit without extra receipt round-trips. Raw header mutations may
edit non-collab YAML keys (such as `title` or `slug`) just as on closed notes
without mirroring protected keys into `fm_overrides`. Lease precondition
mismatches return `ValidationReason::InvalidAuthority` in both open and closed
rooms. When an intercepted command races idle room unload, the room returns it
before closing so the interceptor falls back cleanly to the closed-room path.
The interceptor pins the current filename across both local and unhosted active
room leases, preserves direct closed-room writes for closed notes, and
keeps peer work separate from autonomous revisions so rollback can preserve the
peer checkpoint. If live edits have changed a board card's persisted carrier,
the room checkpoints it and returns the current revision so the caller can
replan the move against the updated view. Rollback skips active rooms.
For SQLite and PostgreSQL details, see
[canonical storage](storage.md#batch-writer-wal-coordinator-domain-invariants-and-backup).

Run `make test app=api` for the API suite and its disposable dual-dialect
storage fixtures. Follow the [development setup](development.md) to provision
the pinned container toolchain.

Run the opt-in release measurements from the repository root after `make setup`.
The first command reports CRDT guard cost and verifies the optimized path
against a full parse. The second reports durable ACK latency and room RSS on
Linux with SQLite `FULL` and mimalloc.

```sh
sh .devkit/runtime/devkit.sh cli exec --component apps/api --network none -- \
  cargo test --locked --offline --release -p notarium-collab --features collab-bench --lib guard_campaign -- --nocapture
sh .devkit/runtime/devkit.sh cli exec --component apps/api --network none -- \
  cargo test --locked --offline --release -p notarium-collab --features collab-bench --test collab_cost -- --nocapture
```
