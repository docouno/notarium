# Archive jobs and recovery

`notarium-jobs` exposes Rust library entry points for background ZIP import and
export and for installation maintenance. The composition owner supplies the
canonical store, control service and revocation registry. Transport adapters can
use job IDs and artifact IDs without exposing storage paths or object keys.

## Content jobs

Only direct human sessions with Space-wide write access can admit archive jobs.
Staging checks that authority before reading the first byte. Use
`ArchiveJobs::stage_import` to seal an upload, then `ArchiveJobs::enqueue`
(or `ContentJobPort::create_job` on `ArchiveJobs`, which routes archive job
kinds through `enqueue` and delegates reads and cancellation to
`CanonicalStore`) to submit the returned artifact. Upload and enqueue each use one caller deadline
across authority checks, storage and canonical admission. The writer checks
the caller's session again before sealing the upload, admitting a job or
returning a previous admission. Refreshing access preserves the execution
context's restrictions, including chat and cross-Space taint. A confirmed
chat step or a permit for another operation cannot admit an archive request
or open a download. The base job port refuses delegated archive work without
registration. The writer checks for cancellation before admission and between
pages of note ownership records, including on replay.
Each `ArchiveJobs` instance admits two concurrent uploads. Further uploads receive
`BudgetExceeded` before allocating scratch space. Enqueue accepts an explicit
note selection or a whole-Space export. A job's encoded input fits within 4 MiB
and its delegation envelope fits within 64 KiB. Enqueue returns `BudgetExceeded`
before creating a job when an input exceeds this limit. The worker revalidates the submitting credential and Space grant at
claim and during execution. The default runner admits one import and one export
with a bounded blocking pool.
Large-note preparation and S3 reconciliation during import share the worker
limit. Network transfers do not hold a blocking slot. For a Local import
the writer creates the temporary blob file only after admitting the batch.
Local staging, publication and cleanup run on blocking threads so that file
operations do not stop the job from renewing its lease. A cancelled upload
retains its slot and scratch files until the outstanding file operation
ends. Maintenance reclaims abandoned scratch directories. Cleanup removes
the owner marker last so it can resume after an interruption. Before writing
payloads, the worker syncs the marker file. On Unix it also syncs directory
entries after creating the marker and after deleting all payloads, before
removing the marker.
Each worker polls its class for Spaces with queued jobs or reclaimable leases.
After a claim it continues with the next Space and wraps to the beginning before
applying the idle interval. A single busy Space can therefore drain continuously.
The canonical writer fences job progress and terminal results by lease owner,
both the job and Space epochs, and lease expiry. It checks the original lease
deadline after the final credential check, before admitting the commit.
If credential admission fails, the worker can record a sanitized failure while
its lease is current. The writer retains the registration until an admitted
write commits or rolls back. In Cloud, the control and canonical schemas must
share the same primary PostgreSQL database.
Their transaction lock keeps revocation delivery ordered with archive writes
even when a worker loses its commit response. While holding the shared lock,
the worker rechecks current Control authority so a delayed notification cannot
keep an expired or revoked session alive. A stale registration cannot commit.
If a membership change affects another user, a fresh claim can finish the job
from its durable progress. A denied registration fails the job. Shut down
the runner by cancelling its token and awaiting it.

Import validates ZIP layout (Stored, Deflate and Zstd method 93 with a bounded
window log of at most 23), portable paths, size and compression limits, and
carrier syntax before writing notes or folders. The expansion ratio uses the
full compressed byte range occupied by each ZIP entry, including any bytes
after the end of its compressed stream. The reader also checks the actual output
length and CRC-32 and enforces independent per-carrier and total output limits.
The importer creates ordinary folders and accepts ordinary and encrypted
notes. Encrypted notes occupy their paths but cannot be link targets by name.
Preflight rejects folder pages (`index.md`), Skill, AgentMemory and Profile
carriers. It rejects `.abilities/` at every depth and `.project-abilities/`
and `.notarium/` directly under the Space root, including case variants.
It rejects non-Markdown files such as exported chat transcripts before
applying the note size limit or decoding the file. A carrier can have
up to 4,096 internal link candidates. Exceeding that limit fails the whole
preflight. The byte limits apply independently to the original files and
the final files after link replacement. Link and file order do not affect
the available budget. A bare folder ID remains a folder reference even if a
note has the same name. A path to that note still resolves by name. For
links within the archive, the importer checks the target folder for a
filename, title and authored slug in that order. Unqualified links can
then match globally by the same keys or an authored alias. A tie at the first
matching level fails preflight. Links starting with `//` or a URI scheme
followed by a nonempty, whitespace-free value remain external. Titles such as
`Release: v1` and paths such as `P/Version:2` still resolve inside the archive.
The SQLite plan file has a 12 GiB page budget throughout preflight. Exceeding
it returns `BudgetExceeded` before any content is written.
The importer seals the path and link plan and
pins that plan to the job before its first content mutation. Successive
leases resume directly from the pinned plan without re-materializing the source
ZIP, using the plan's original IDs and committed ordinal. A concurrent write
that claims a planned path can cause a conflict after a valid prefix has been
committed. A rejected preflight commits zero content items. An I/O failure
while reading the staged ZIP leaves the source available for a retry.
In Cloud, a missing segment during materialization of a pinned source
or plan leaves the job eligible to retry with the same object and progress.
A malformed ZIP or a CRC mismatch fails validation. The submitting
credential can read the validation reason and normalized relative entry path
through `get_job` once ZIP layout validation has established a file name.
Invalid names, archive-wide failures and layout errors such as unsupported
compression methods omit the path. Job
lists and change notifications carry only the shared job summary.
The worker reads at most 200 notes from the plan at a time. It yields between
writer groups of at most four notes on Local and 32 on Cloud. The smaller
Local groups limit how long a foreground edit waits for the shared SQLite
writer. A smaller configured writer limit takes precedence. On a confirmed
timeout the worker reads the durable ordinal and halves the group size.
If the writer acknowledgement is lost, the worker leaves recovery to a
fresh claim. Each subsequent claim halves the initial group limit down to
one note and resumes from the pinned plan's durable ordinal.
When staging a single Cloud note, the worker allows one
request timeout for the bucket check and two per part for the PUT and a
possible verification GET. SQL registration, part confirmation and the final
write keep their short command deadlines. Lease renewal continues during staging.

Accepted inputs expire after seven days. Admitting another import with the
same input extends its retention. A queued or running job retains its input
until it reaches a terminal state. Finishing the job releases its source
reference while leaving the upload available through its retention window.
Unsealed uploads become eligible for cleanup at their request deadline
or when their Space history changes. Waiting for the writer consumes part
of the original request budget. Cleanup scans bounded pages and
rechecks eligible generations before taking ownership. PostgreSQL cleanup
skips Spaces with an ongoing write and checks the latest committed lease
before retiring a plan or export. Local replay verifies
and copies the sealed plan into private scratch in one pass, checking for
cancellation every 128 KiB.

Export cuts record one history, Space sequence and privacy generation. The
compact cut has a 50 ms SQL transaction budget. It captures paths, the active
field schema's immutable carrier revision, Skill notes under `.abilities/`
and `.project-abilities/`, and chat metadata before reading CAS. Each UTF-8
path must fit the ZIP name field.
Export allows 64 MiB in total for paths and chat titles and a separate 64 MiB
for normalized file and directory keys. JSONL chat entries preserve
model text, tool calls, tool result IDs, interruptions and compaction boundaries
when present. Explicit selections resolve paths from the
selected heads and their authorized ancestors. A selection that exceeds the
compact cut budget finishes with a budget error.
Larger whole-Space exports register a cut, record the installed schema and
read keyset pages. The runner allows five minutes for the entire manifest,
including the compact attempt and fallback. Before any page reads, if
registration times out or loses its commit acknowledgement, the reader
releases the hold and its cut. It can register once more with a new hold,
checking the current lease and permissions within the original time limit.
The export can contain up to 200,000 files. Its folder map has a
separate limit of 200,000 records. Superseded schemas and deleted notes do
not consume file slots. Each page limits live and historical keys before
choosing the row at the cut. If a
45 ms page transaction times out, the reader can retry that unconsumed page
once within the caller's remaining budget. Both attempts check the same cut.
Schema lookups use the Space history and installation sequence. The writer
preserves a row's first pre-image while the cut is active. Chat pages account
for up to 1 MiB of visible title bytes or one larger title before loading
the rows. Hidden threads advance the cursor without consuming that budget.
The ZIP writer escapes titles and messages as it writes each JSONL record.
It caps individual writes at 64 KiB and never queues expanded JSON lines.
The writer reads large chat threads one page at a time. When the current
schema note has a different revision, the ZIP preserves both the installed
schema and the live note at its public path. This includes renames that
leave the file contents unchanged. Trashing the current
schema carrier preserves the installed schema. Purging the carrier clears its
descriptor and invalidates exports that captured it.
An encrypted note requires explicit ciphertext opt-in. Exports use an owned CAS
hold and bounded buffers. The runner opens `export.zip` before the first CAS
read, then awaits chunks asynchronously and writes bounded non-blocking ZIP
slices on the blocking pool so blocking permits are never held across S3 or CAS
I/O latency.
The runner limits blob transfer separately from SQL. A Cloud export reserves
the expected compressed frame size before reading a part, so a frame just
over 4 MiB fits alongside the decoder and output buffers. The 8 MiB limit
applies to the adapter's I/O buffers. Account separately for the manifest,
the ZIP directory, the decoded fields of one model turn and process RSS.
It allows three seconds of processing per 4 MiB of raw content plus one S3
request timeout per remote part. Lease loss or shutdown cancels the transfer.
A privacy mutation invalidates the export generation
while paired installation backups protect their captured cut. The final ZIP
becomes visible after its immutable
storage generation is sealed and its canonical pointer commits. The artifact ID
names that committed pointer. ETag is the BLAKE3 digest of the ZIP bytes.
Local and Cloud exports also record a digest per 4 MiB segment. A range read
checks its segment and can reuse it for subsequent chunks from the same reader.
The writer journals plan and export generations before storage writes. It
retains the winning import plan across lease changes and retires abandoned
generations in their own namespace.

`ArchiveJobs::open_export` returns an authorized reader with bounded
`read_chunk` and `read_chunk_into` methods (capped at
`ArchiveDownload::MAX_CHUNK_BYTES`, with `read_chunk_into` returning the exact
number of bytes handed off). Its metadata includes content length and expiry.
The reader loads the immutable segment descriptors and the job policy once at
open and registers the caller and original exporter together in one shared
revocation lease reused across chunks. Each chunk checks the publication and
job state. For selected exports the reader reuses document classes and active
ancestry while the history, privacy generation and Space sequence match. SQLite
resolves changed selections through covering indexes. The caller and original
exporter both need current access. An encrypted export requires ciphertext
access even if every selected note is ordinary. Reading a private chat carries
its content and cross-Space taint into the reader's branch. At handoff inside
the canonical privacy fence, the reader checks that shared registration, then
compares the earliest credential expiry with the Control clock.
PostgreSQL write transactions use explicit `READ COMMITTED` isolation.
The reader waits for the Space and revocation locks within its deadline.
After acquiring the shared locks, the reader observes commits that
completed while it was waiting for admission, even on a connection whose
default isolation is `REPEATABLE READ`.
The reader checks the ZIP's remaining lifetime against the database clock and
enforces that deadline when it hands off the bytes.
A successful enqueue into a reserved transport slot is the receipt for that
chunk. Archive bytes already handed off belong to the caller. An artifact
expires seven days after publication. The maintenance loop retires its sealed
storage generation and then removes the pointer.

Local content job inputs, plans and outputs use the installation's private
`staging/archives/` area. The runtime verifies that the local archive root
is the same directory as the canonical data root. On Unix, opening an existing archive directory
requires owner-only permissions. Cloud uses private, create-only object generations
with unique per-attempt keys and saves exact non-null S3 version IDs when
versioning is enabled. Bucket versioning mode is fixed for v1 (mid-flight mode
drift fails closed). Because archive artifacts are ephemeral and addressed by
unique attempt keys, cleanup deletes expired or abandoned objects directly
without writing terminal retirement markers.
Configure an archive bucket or prefix disjoint from content CAS.
Each Cloud worker uses its own
local scratch directory. No client supplies bucket names or object keys.

## CAS maintenance

The runner reclaims holds, expired exports and uploads and sweeps Spaces
independently. If a stage fails, it runs the remaining stages unless
cancelled and returns the first error. Each pass fixes the expiry cutoff
for exports and the end of the upload queue when it reads the first page.
Cleanup still rechecks the current lease before claiming an upload.
Local cleanup retains the journal entry until the attempt directory is gone.
This covers a queued hard link that outlives its caller. Before each Cloud
segment write, the worker verifies the pending attempt in a short transaction.
It allows two request timeouts for the conditional PUT and a confirmation
GET. Cleanup waits one additional request timeout for a lost reply. The
storage service must settle accepted writes within this window. A subsequent
segment needs a fresh admission. Sealing the generation clears the wait.
Before deleting an expired export,
cleanup matches its descriptor against the registry Space, artifact ID and
namespace. Both cleanup queues continue past malformed records and leave
them for inspection. Stopping a worker can interrupt bucket-mode checks as
well as the object requests that follow.

The runner scans zero-reference catalog entries in indexed pages, including
outstanding work in archived Spaces. It allows one S3 request timeout for
the bucket check outside the page's SQL budget. Direct callers of
`sweep_blob_gc` retain one deadline across both phases. The first
pass stamps the current publication's quarantine age. The second can schedule
retirement after 24 hours and 5 minutes. The canonical transaction checks the
publication identity, active writer epoch, staged tickets, references and holds
again. When staging reuses an active S3 publication, the current writer
protects it from GC until each ticket is bound or its last clone is dropped.
A new writer epoch fences the old tickets. Reacquisition of a reference
resets its quarantine. Canonical retirement
workers own the physical operation and recover durable work after interruption.
Each store admits up to four physical sweep attempts at once. When all four
slots are in use, mature entries stay eligible for the next sweep. A failed
attempt releases its slot and records the next retry time in SQL for
transient failures. One dispatcher
visits the pending retirements in bounded pages across Spaces. Startup and
lease recovery resume sealed work. Local files belong to immutable publication
IDs. Reusing the same content digest after retirement creates a new file.
An outstanding installation backup can read a retiring publication until the
hold is released. If the internal read deadline expires or a transient SQL
error interrupts a progress update during physical cleanup, the worker
retries the recorded deletion with backoff.

## Backup, verification and restore

- `run_backup` takes the paired canonical and control cut while both writers are
  paused. The Canonical preparation task coordinates both pins and resumes with
  the Control worker. Both writers acknowledge resume before materialization
  of the database spools and CAS bytes. Each owner confirms resource cleanup on
  close, including during shutdown. The PostgreSQL snapshot age limit covers
  the last flush and source rollback. A missing PostgreSQL rollback acknowledgement
  ends the operation with an error. The ZIP64 archive contains `manifest.json`,
  `db/control`, `db/canonical`,
  `cas/index` and `cas/data`. Keep the external keyring separately. The archive
  contains encrypted canary witnesses and credential envelopes. Before publishing,
  online backup checks Control creation receipts against the captured canonical
  histories, validates the backup witnesses, schema checksums, SQLite integrity
  and foreign keys, and verifies that retained CAS counts match actual owners
  and that the decoded CAS fits the verifier's total size budget. Full offline
  domain-invariant verification runs in `run_fsck` and pre-restore without
  holding live backup resources. Control snapshots preserve the Control
  schema's index-key budget, and PostgreSQL enforces physical index limits on
  the hidden restore target before publication.
- `run_fsck` accepts a live installation or an owned, immutable `Read + Seek +
  Send` archive source. A remote adapter must pin the object version before
  opening the source. Use `ArchiveInput::with_length` when the pinned version
  already supplies the exact byte count. Archive verification checks ZIP metadata and digests,
  database structure and references, decoded CAS bytes, and external keyring
  readability. For retained note revisions it matches the reader's metadata
  against the note ID, carrier digest and uncompressed carrier size.
  Each retained revision must decode as its declared entity and owner within
  the Space's captured history and sequence ceiling. A retained note revision's
  parent and restore source, when present, must be earlier revisions of
  that same note. Board placements must match the latest rank revision.
  A removed rank must have no current placement. The verifier checks
  timestamps and revision pointers for folders, notes and threads, including
  Skill notes. A retained note's title and update sequence must match
  its current revision and visibility cutoff. Title and slug lookup keys
  must match the keys used by the writer. A folder's lifecycle, creation
  sequence (`created_seq`), project mark sequence (`project_marked_seq` against
  the first revision with `is_project = 1`), project slug, archive status and
  root project display name must agree with its revisions.
  Each retained note or thread revision and each folder revision after sequence zero
  must match its change event and become visible at the end of that command.
  A recorded parent folder must have a revision visible by the child's
  own visibility cutoff, even after a later move. For a project memory
  slot or project chat the folder must already be a project at that cutoff.
  The owner, kind and project of a thread must agree across all revisions. A folder must have an acyclic path to its Space
  root within the depth limit throughout each visibility interval. An ancestor
  move can change that path even when no descendant has a new revision.
  Vault observation and handoff rows (`vault_observations`, `vault_handoffs`)
  must carry an acyclic `ancestors_json` chain whose depth matches `rel_path`
  and whose JSON payload stays within bounded size.
  Verification splits the interval at parent changes and rejects historical
  projects under reserved folders. Siblings can share verified intervals.
  The PostgreSQL verifier indexes unordered historical edges in a temporary
  SQLite database using hashed identities, sequence numbers and structural
  flags. It reuses that index across partitions and drops it on close.
  Both readers share verified path intervals and depth bounds across branches.
  Folder events require the corresponding revision. A rollback with no
  document changes can use a root edit event to publish the run revision.
  The root starts as an ordinary folder at sequence zero. Personal and shared
  Spaces can later mark it and folders at any depth as projects outside
  reserved paths. The verifier checks physical folder names separately from
  logical project slugs. Each project alias needs a valid folded slug, a
  project in the same Space and a creation sequence within the cut.
  The Space's `.abilities/` and the root project's `.project-abilities/`
  can each hold up to 512 active skills. Each nested project has its own
  limit in `.abilities/`. PostgreSQL replays folder ancestry from
  the spool when the bounded parent cache fills.
  A fixed memory slot must match its AgentMemory revision, category and
  deterministic note ID. A user slot belongs to the owner of the personal
  Space and lives at its root. A project slot lives directly in its project.
  Purged heads cannot retain a slot.
  Each chat entry must resolve to the thread event
  and revision that supply its timestamp at export. Stored chat bodies
  and pending inputs must fit the message limit and contain valid UTF-8.
  Structured model replies and recorded branch scopes must decode within
  their respective limits. Pending inputs can refer to an older branch.
  The verifier checks the base entry number and the stored state of
  consumed and cancelled inputs. A message added by consuming an input
  must have exactly one matching consumed row. An entry without a new
  branch scope inherits its parent's anchor. A new Keeper run can reset it.
  Archive verification, live verification and recovery use the captured body format
  when checking the CAS bytes. They buffer at most one chat body at a time
  (up to 256 KiB). A PostgreSQL spool with chat bodies uses two bits per
  CAS record (up to 5,000,000 bytes) to track the required checks.
  The verifier checks the chat tip, consecutive entry numbers across
  branches and the exact ancestors at distances 16 and 256. A compaction
  must refer to an ancestor on its own branch. The verifier caches the
  last 4,096 entries of the current thread. For earlier links SQLite uses
  indexed lookups. PostgreSQL revisits the spool only for unfinished
  walks in a partition. Each pass finishes a walk or moves it back by at
  least 4,096 entries. The verifier also checks folder-tree acyclicity and
  depth (`MAX_FOLDER_DEPTH`), root/project placement rules, bidirectional
  folder-cover bindings, active and closed collaboration room carriers
  (`user-doc`, non-purged, active-owner pairing and checkpoint lease/snapshot
  bounds), chat proposals against their non-redacted tool/model entries and
  Space cutoffs, and the owners of retained collaboration snapshots.
  An archive must leave room to advance active room leases and privacy
  generations on restore. Backup checks this requirement before publishing
  the archive. A fenced or closed room must have no live owner.
  A purged note cannot retain a
  content revision. Space field descriptors must decode and match both the
  canonical encoding and the stored fingerprint. Each schema must reference
  its installation revision. The current schema must agree with the latest
  installation and clear events. Head timestamps and creation sequences must
  be readable at the cut. Thread heads retain the accumulated taint of
  their entries. A nonzero Space cutoff must end on a recorded command.
  The change log must cover every sequence through that cutoff and match
  the command ranges. Event identifiers must decode using the same rules as
  the change feed. Referenced effects must exist, including the markers
  left by a purge. Each retained note summary must still have a matching
  owner so a later purge can erase its data. Each note in a readable
  export selection also needs a job owner. A purged job input must be NULL.
  The stored visibility mask must include the classes required by the
  recorded kind of export. In Control, every active non-instance Space
  needs a member. Permanent Control tables (`space_admission`, `instance_space`
  and `users.personal_space_id`) cross-check directly against Canonical Space
  histories and kinds independently of whether `control_operations` rows have
  expired. A retained Space operation must also agree with the Space kind
  and personal owner in both databases. The Instance Space can have at most
  one retained creation receipt. The verifier matches retained commands
  to the corresponding operation and checks their replay data. A command
  can expire before its operation. Both storage profiles use the Control
  record decoder and check schedule slots, attachment scope and telemetry
  ownership before installation.
  Before decoding, both backends enforce the uniform 4 MiB MessagePack limit
  (including note titles bounded by `MAX_NOTE_TITLE_BYTES`) and a maximum
  nesting depth of 144 containers. The default node limit is 131,072.
  A `content_job` may use up to 322,766 nodes to accommodate the selected
  note IDs in an export. Map keys and values count separately. In a tagged
  note, generated entries for missing fields and copies of the same
  invalid-header diagnostic can use a separate allowance bounded by the
  4 MiB field descriptor.
  SQLite verification reads the stored database slices through a
  read-only range VFS in a separate process. The default worker caps SQLite's
  native heap at 80 MiB and reports the measured native high-water mark.
  The verifier operates under a caller deadline. Both Notarium binaries
  dispatch the internal verifier argument before opening storage. An embedding
  application can supply its own launcher using `SqliteVerifier::with_command`
  and dispatch to `run_sqlite_verifier` in that process.
- `run_restore` verifies the complete archive before it creates a target
  generation. Supply a fresh target of the same backend type and the separately
  saved keyring. Local restore can keep an external keyring or provision the
  default keyring directory from the separately saved files. Local restore
  relies on atomic rename without replacement. It supports Linux, Android,
  Apple platforms and Redox. Other targets, including Windows, return
  `UnsupportedContainer` for Local restore. Cloud restore
  requires a dedicated, empty PostgreSQL database and a fresh S3 prefix. A
  durable marker ties readiness to the database installation and S3 namespace.
  Empty-prefix checks require complete S3 responses. On a versioned bucket,
  even an old version or a delete marker makes the prefix ineligible.
  Before loading either store, restore reserves the prefix with a create-only
  `.notarium-restore-owner` object containing the target database's restore
  generation ID. Keep this object with the restored CAS. A retry checks the
  same ID before resuming. HTTP 408, 429 and 5xx responses while listing
  the prefix or reading or creating its owner allow a retry on the same target.
  Concurrent restores into different databases that select the same empty
  prefix can publish at most one installation. A ready
  installation retains its namespace owner. On replay, missing installation
  state in PostgreSQL produces `InvalidState`. Both stores check the same
  persistent readiness table and require a 16-byte namespace owner before
  opening a restored installation. Both check the names, types and nullability
  of the columns used to verify the epoch, schema, histories, migration ledger,
  active keys and creation receipts. A retry checks the structure of each
  initialized store, even if the other has yet to load. Publication requires
  both stores to pass that check. A missing S3 owner object produces
  `InvalidAuthority`. Use a fresh database and prefix for another restore.

Paired backup and live verification use private temporary database spools. The
coordinator releases them when their last reader finishes, including cancelled
and failed operations. An abandoned pending marker lets each participant
recover its own spool after a process exits. Packing uses a private, installation-specific work directory beside the destination.
A subsequent backup to the same parent reclaims marked packing attempts whose
owner has exited. On Unix the published ZIP is created with mode `0600`.
The paired archive format supports up to 65,536 Spaces within the configured
time and storage budgets. Each SQLite image is limited to 10 GiB. Backup
and verification stream inline collaboration snapshots through incremental
SQLite BLOB reads in 64 KiB chunks. This supports values above the verifier’s
32 MiB limit on materialized SQL values. The PostgreSQL
canonical spool streams large Yrs checkpoints in 64 KiB slices and bounds the
history witness and table descriptors separately from individual rows.
The maximum buffered PostgreSQL
row and SQLite materialized value are each 32 MiB. A larger ordinary value can
prevent backup or verification even when canonical storage accepts it. Both
profiles require the current schema witness.
SQLite verifier reports and Local and Cloud restore journals allow up to
32 MiB of JSON metadata. A truncated SQLite image fails validation. File
I/O errors and lock contention while reading a spool or writing and checking
a local installation are operational failures.
Paired backup reserves capacity before creating its working directory.
The same reservation covers publication and cleanup. The scanner checks
the spool digests and reclaims the two database files after their last use.
Canonical prepares its directory and writes PostgreSQL snapshots on a
bounded set of file workers. CAS scanning, packing and live verification use
native workers. The scanner and writer can run together even when the caller's
blocking pool is occupied. A cancellation before publication leaves the
destination untouched. Once publication starts, the coordinator waits for
its outcome. Each worker retains its capacity and temporary files until
its work returns. External archive reads use a separate
bounded set of threads. A cancelled call can return while its source is
blocked. That source keeps its slot until the read exits, leaving the
runtime's blocking pool available for snapshot cleanup.
Before requesting either writer pause, the coordinator can wait up to 20 ms
within the backup deadline for active canonical writes. Both writers remain
available during this wait. Sustained write traffic falls through to ordinary
safe-point acquisition after the wait budget expires.

Restore assigns a new incarnation to every Space at its captured cutoff
and advances its writer epoch exactly once. Recovery checks the epoch against
the source archive before publication. After publication it accepts later
epochs from subsequent writer changes.
Clients with a cursor from the old history must re-seed. Control validates
the supplied cut and rebinds creation receipts without storing client cursor
rows. Verification compares creation receipts with the corresponding
canonical histories and cutoffs, including on an interrupted Local restore.
Before publication both stores must agree and the number of retained
canonical revisions (`FsckReport.revisions`) must match the verified archive.
A restart with the same archive and target can recover the pending generation.
Before publishing an interrupted installation, restore rechecks the target
databases, keys and CAS, even after an interruption between loading Control
and loading Canonical. Local restore assigns fresh publication IDs and updates
all references, pairing each database with its own blob directory. Each
restored ID binds the record position to the Space and the new generation.
This lets cleanup recognize its files even if the database transaction
was interrupted. Restore checks
the staged components and exact installation manifest before publication.
Unexpected files inside the pending generation stop publication. Recovery
leaves those files and the journal in place. If a journal remains after
the root was published, recovery checks the identities of the installed
components and the identity, epoch and readiness of both databases. Both
backends verify the Canonical catalog, schema version and Control migration
records. Cloud restore checks that the required Canonical and Control
tables and the readiness journal are permanent before publication and
on subsequent retries. Before acknowledging recovery, both backends
check the current Control witnesses against the installed or external
keyring. New files and writes from normal use may remain in place.
In Cloud, normal schema bootstrap
and restore coordinate through a PostgreSQL advisory lock. Opening a restored
database requires both schemas to belong to the ready installation.
A reserved restore schema with missing readiness metadata cannot bootstrap
as a fresh database.
Previously queued and running archive attempts require fresh admission against
restored storage. Derived indexes rebuild from the new history.

Run the Local and Cloud integration tests through `make test app=api` with the
pinned PostgreSQL 16 and MinIO fixtures. The tests exercise backup, archive
verification and restore on both storage profiles. The large linked-note
workload is available as an opt-in test in `notarium-jobs`.

The maintenance integration test can run the full paired backup under
continuous concurrent Control and Canonical foreground writes with
`NOTARIUM_PAIRED_ARCHIVE_CAPTURES=1000`.
It reports the wait before pausing, confirmed pause, pause including drain,
overlapping Control/Canonical commit counts, and
complete backup latency for 1 and 64 Spaces. The confirmed timer starts when
Control acknowledges its safe point. The inclusive pause timer starts with the
first pause request. Both stop after the two resume acknowledgements. Select
`NOTARIUM_ARCHIVE_BENCH_TIER=high` or `medium` on the
matching hardware from [Storage performance](storage-performance.md). The full
`run_backup` workload requires a confirmed pause p95 below 1 ms on SQLite
on both tiers and below 1 ms on High or 2.5 ms on Medium for PostgreSQL.
The [participant benchmark](storage.md) measures coordination separately
and uses PostgreSQL limits of 2 ms on High and 3.5 ms on Medium.
Omit the tier for a diagnostic run without a latency verdict.

```sh
sh docker/storage-fixtures/with-storage-fixtures.sh exec-custom \
  sh .devkit/runtime/devkit.sh cli exec --component apps/api --network none -- \
  env TMPDIR=/workspace/apps/api/target \
  NOTARIUM_PAIRED_ARCHIVE_CAPTURES=1000 NOTARIUM_ARCHIVE_BENCH_TIER=high \
  cargo test --release --locked --offline -p notarium-jobs --test maintenance \
  archive_verification -- --test-threads=1 --nocapture
```

Keep the release build identity, volume calibration and the printed mount
information with each series. Rated runs require ext4 for the SQLite, spool and
PostgreSQL data directories. The work directory in this command uses the
bind-mounted Cargo target volume.

Set `NOTARIUM_CLOUD_ARCHIVE_TAKEOVER=10000`
to kill the first Cloud worker after one folder and 200 notes have committed,
remove its local staging directory, and finish the import in a separate process.
The fixture also reads a selected note's ZIP from another node, checking
both ends of the file, its length, ETag and seven-day lifetime. Pass these
variables to the pinned container with `env` under the storage fixture wrapper.
Run the maintenance test with `-- --test-threads=1 --nocapture` for isolated
samples. `NOTARIUM_SQLITE_FSCK_LARGE=1` verifies SQLite images larger than
160 MiB at both 512-byte and 64 KiB page sizes and prints the native peak.

The `archive_jobs` integration test runs the Local worker with 201 entries by
default. Set `NOTARIUM_LOCAL_ARCHIVE_ENTRIES=10000` for the linked-note import
and export workload. Set it to `50000` to compare foreground save and verified
read latency before and during Local import and record memory and checkpoint
observations. The test verifies that the import is running and advances
across the 1,000 foreground pairs. It records elapsed time when the job
finishes, before the checkpoint. Pass the variable to the same container with
`cargo test --locked --offline -p notarium-jobs --test archive_jobs -- --test-threads=1 --nocapture`.
