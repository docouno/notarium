# Storage performance and integration targets

Use the release storage suite to qualify database operations. Measure a user
action again at the first layer that can observe its completion. A successful
save has a durable receipt. A board move becomes visible when the next frame
shows the correct order and counts for that receipt.
[Run the storage suite](storage.md#reproduce-the-storage-measurements)

## Product targets and architecture tradeoffs

The product workload target is **50 writes/s and 500 reads/s** with ordinary
note save latency at **p95 < 12 ms** on local NVMe SQLite and **< 25 ms** on
PostgreSQL (alongside a 50,000-note import).

`notarium-canonical` runs a single `sqlx` write engine across both SQLite and
PostgreSQL, paired with `SqliteFastReadPool` for bounded `< 250 ms` interruptible
local reads and publication-ID-keyed local CAS (`blobs/<space>/<shard>/<pub_id>.zst`).
`ControlStore` executes ordinary `BEGIN`/`COMMIT`/`ROLLBACK` inline without
per-operation worker spawns. This design keeps a generous 8–13x headroom above
the 50 writes/s product target without maintaining a duplicate native `rusqlite`
write engine or a 64-shard local CAS lock table.

## Observed smoke baseline (Medium VPS reference)

The table below records observed single-`sqlx` measurements from
`sh docker/storage-fixtures/with-storage-fixtures.sh benchmark --smoke` on a
Medium 8-vCPU / 16-GiB cgroup ext4 volume (SQLite WAL with `synchronous=FULL` +
local `LocalZstdV1` CAS, PostgreSQL 16 with `fsync=on` and
`synchronous_commit=on` + local UDS MinIO `S3ChunkedV1`):

| Workload (smoke fixture) | Observed result |
| --- | ---: |
| SQLite, 50 writers, 0 readers (4 s measured, unique 4 KiB edits) | 622.1 mut/s (0 errors, 0 busy) |
| SQLite, 50 writers, 200 readers (4 s measured, 5,973 reads) | 606.5 mut/s (0 errors, 0 busy) |
| SQLite chat window, 512-turn linear / branched DAG (200 reads) | p95 0.249 ms / 0.252 ms (0 writes) |
| PostgreSQL chat window, 512-turn linear / branched DAG (200 reads) | p95 0.657 ms / 0.779 ms (0 writes) |
| SQLite rollback, 100 fresh commands (17 closed rooms each) | p50 10.94 ms / p95 16.92 ms |
| PostgreSQL rollback, 10 fresh commands (17 closed rooms each) | p50 12.52 ms / p95 18.84 ms |
| SQLite / PostgreSQL board first-slot moves (200 moves, max 12 B rank) | p95 8.93 ms / 16.29 ms |
| SQLite / PostgreSQL `MoveFolder` over 1,000 descendants (50 moves, 0 descendant writes) | p95 7.60 ms / 4.47 ms |
| Paired backup confirmed pause, SQLite (1 / 64 Spaces, 50 cuts) | p95 0.560 ms / 0.920 ms |
| Paired backup confirmed pause, PostgreSQL (1 / 64 Spaces, 50 cuts) | p95 1.727 ms / 1.587 ms |

Smoke fixtures qualify architectural sanity, not full three-series release
certification. Run three independent full `--tier <high|medium>` series on the
target hardware before publishing full release-tier numbers.

### Storage acceptance by hardware class

Select the hardware class before running the release suite. Keep the data
volume, CPU/disk calibration, resource limits and build identity with the
reports. Qualify each class with three independent full series on the same
runtime and reference system. Check each latency limit and writer floor.
Keep every failed and incomplete attempt with its exit status.

| Profile | High | Medium |
| --- | ---: | ---: |
| SQLite rollback, local CAS, 1,000 fresh commands | p95 < 15 ms | p95 < 25 ms |
| SQLite, 50 writers with zero or 200 readers | > 500 confirmed mutations/s in each run | > 400 confirmed mutations/s in each run |
| Chat window, 10,000 reads of 50 turns per topology | p95 < 0.5 ms | p95 < 1 ms |
| Confirmed paired backup pause on SQLite, 1 and 64 Spaces | p95 < 1 ms | p95 < 1 ms |
| Confirmed paired backup pause on PostgreSQL, 1 and 64 Spaces | p95 < 2 ms | p95 < 3.5 ms |

Every class checks receipts, rights, resulting state and zero errors. The
ordinary command without a tier uses the `< 25 ms` local rollback limit, the
`> 500 mutations/s` writer floor, `< 1 ms` chat and SQLite pause limits, and
`< 3.5 ms` PostgreSQL pause limit. The PostgreSQL/S3 Unix-socket rollback
profile reports its own latency without a hard cross-machine cutoff.
The writer report includes internal SQLite read timeouts and all returned
reader and writer errors, including warmup. A note edit may restart its
read-only preparation once if a short SQLite snapshot expires. Both attempts
share the original command deadline. The latency includes both attempts and
the durable write. Chat append checks the Space and its existing receipt in one
read transaction. If that snapshot expires, the service can repeat those checks
once within the original command deadline, before admitting a write. Each
snapshot retains its own time limit.

### Pending CAS retirements

Backup checks each Space when acquiring a hold and the entire installation
before accepting a cut. Both databases index pending retirements that can
affect live CAS data by `space_id`. The partial index excludes completed
records and private upload discards. SQLite uses `INDEXED BY` for both probes
so statistics from `ANALYZE` cannot switch them to a scan of unrelated rows.
The regression test limits each probe to fewer than 100 SQLite VM steps
before and after `ANALYZE` with 100,000 completed retirements and up to 10,000
pending private discards. The SQLite backup participant also prepares its
schema, history and retirement queries on the source connection with zero lock
wait before pausing writers.

### Ordinary edits and interaction measurements

Reproduce single-worker and eight-worker 4 KiB open/edit/readback cycles on
both SQLite and PostgreSQL with the release fixture:

```sh
sh docker/storage-fixtures/with-storage-fixtures.sh benchmark --interactions
```

Track eight-worker p99 alongside single-worker p95. These series cover a
4 KiB note and local database access; HTTP, rendering and the 50,000-note
import enter the system budgets in their respective integration tests.

### Folder moves

The [storage suite](storage.md#reproduce-the-storage-measurements) reports
three `folder_move_profiles` per database. Each uses a fresh tree with 1,000
folders and 99,000 notes below the moving folder and 1,000 alternating moves.
The smoke profile uses 100 folders, 900 notes and 50 moves.

| Topology | Moved folder | Destination and authority |
| --- | --- | --- |
| `plain` | Ordinary tree without projects | Two sibling folders. All write classes, no `AbilityWrite`. |
| `branch_with_project` | Ordinary folder containing a project | Projects `A` and `A/B` under a root project. All write classes and `AbilityWrite`. |
| `nested_project` | The same branch promoted with `mark_project` after seeding | Same destinations and authority as `branch_with_project`. |

The report separates end-to-end move latency from the elapsed time of the
subtree checks. `folder_checks` measures a single query for locks, project
boundaries and height on every move. `separate_depth_queries` must stay zero
even when the destination is deeper. The `note_class_checks` probe runs on
every plain move and zero times on the two fully authorized profiles.
A separate preflight grants `AbilityWrite` and
limits writes to `UserDoc`. Both this preflight and the plain move must probe
the partial index of active and trashed notes outside `UserDoc`. The index
is empty on this fixture. A missing timing distribution means that guard
never ran on a verified move.

Row triggers count all inserts, updates and deletes on note heads, folder
heads and revisions except for the moved folder itself. The promotion and
each move must yield zero such writes. Outside the timer, the suite checks
two original note revisions under their current grants. One follows the
nearest project and the other stays with the inner project. A no-op head
update must register one write. A subsequent text edit must register two
more writes, one head and one revision.

This storage fixture bulk-loads the other heads to exercise the writer.
Use the [projection workload](projections.md) for a complete command journal,
derived paths and search indexing.

## Repeatable comparison

Characterize the host independently of application latency. After `make setup`,
build the release codec example once on Linux. From the repository root run

```sh
sh .devkit/runtime/devkit.sh cli exec --component apps/api --network none -- \
  cargo build --offline --locked --release -p fitness-gates --example storage_codec_probe
```

Copy that executable and `scripts/storage-calibration.py` to both compatible
Linux hosts. Use Python 3.9+ and supply an existing writable directory on the
same filesystem as the database. For example, from the original checkout run

```sh
python3 scripts/storage-calibration.py apps/api/target/release/examples/storage_codec_probe \
  /path/on/database-volume > storage-calibration.json
```

Record the release commit/tree, database settings, filesystem mount, effective
CPU and memory limits, cache state and competing work. The JSON records the
binary and driver SHA-256, target directory and device number. Check that
`codec.corpus_blake3` is
`dfd19ddf972050fc6f758933718a5b3e0a36c5d31a2f113f35720e8487d3c43c`.
This covers the concatenated 512 documents in order, each 4,096 bytes.
The probe measures the production LocalZstdV1 codec in 32 single-thread
batches after four warmup batches. Disk samples use one growing temporary
file (about 90 MiB), one append followed by fdatasync, alternating the order
of 4 KiB and 256 KiB appends over 32 warmup and 320 measured rounds. The
report includes the SHA-256 of each input block and the individual timings.
The reference values above are historical measurements. Compare new runs
using identical executable, driver and input hashes.

Run three independent release series per configuration. Match input sizes,
corpus topology, concurrency, warmup and operation mix. When a workload
supports a fixed seed, record and reuse it. Fresh commands need distinct
identities to exercise writes. Start the timer before the public operation,
stop it at durable acknowledgement, and verify the receipt and resulting
state. For user-facing reads, stop at the first correct visible result. Keep
timeouts, errors, retries, and incomplete profiles in the report alongside
successful latency distributions and sample counts. Report p95 and p99 per
run and backend. With 1,000 observations, roughly ten fall in the slowest
one percent.

Promote tighter targets after the slowest comparable run leaves room for
run-to-run variation and the downstream latency budget. If Medium misses a
target, measure queue delay, SQL and commit time, CAS work, CPU throttling,
I/O waits and WAL volume during the operation. Test increasing offered load
to locate the point where throughput flattens while queues and tail latency
grow. Record the reason for each failed read. Keep class permissions, causal
visibility and acknowledgement durability in every comparison.

On a Medium ext4 volume, a diagnostic SQLite snapshot spent 955 ms in a
revision lookup under the 50-writer, 200-reader workload. Thread samples
caught its file read waiting for space in the ext4 journal. In a separate
comparison on that volume, six mixed runs with default access timestamps
reported three read failures. All six runs with access timestamps suppressed
on fresh fixture files completed without read failures. A separate set of
24 mixed runs compared the database and blob directories on the same volume.
Six runs in each configuration produced five read errors with ordinary
timestamps, five with timestamps suppressed only for blobs, and zero when
suppressed for database files, with or without the blob setting. With the
database directory alone changed, the six runs completed 181,835 reads and
350,877 mutations versus 163,700 reads and 357,302 mutations in the control.
Record filesystem and timestamp settings when comparing tails. Run
acceptance with the settings used by the deployment.

## Measures for the next integration

| User action | Owning component and next observable result |
| --- | --- |
| Open a board or move a card | Projections measure the four-filter, top-50 view at p95 <5 ms warm and ≤15 ms cold. After a move, check the first result for its receipt while a projection backlog exists. Track card order, group counts and visible frame time. [Projections](https://github.com/docouno/notarium/issues/5) |
| Search a Space | Search measures lexical p95 <40 ms and hybrid p95 <95 ms on its specified corpus. Verify authorized results and lexical fallback at the 150 ms embedding deadline. Time the first useful visible results through the client separately. [Search](https://github.com/docouno/notarium/issues/6) |
| Type together or save an open note | Collaboration measures local echo, durable update acknowledgement and delivery to the second editor separately. The <3 ms coalesced checkpoint applies to the intercepted path. Verify that acknowledged edits survive restart. [Collaboration](https://github.com/docouno/notarium/issues/7) |
| Switch chat branch or undo a Keeper run | Chats and Keepers measure the correct 50-entry window, command receipt and visibility of restored notes. Measure time to the first provider token separately. Keep the selected tier’s chat-window and rollback p95 limits as component checks. Apply the [Keeper per-call limits](agents.md#first-keeper-rollback) to the public supervisor rollback. [Chats and Keepers](https://github.com/docouno/notarium/issues/8) |
| Edit while an import or backup runs | Jobs measure foreground read/save tails during background work, the export SQL cut <50 ms, the applicable backend and tier’s confirmed paired pause, archive completion and verified restore. [Jobs and backup](https://github.com/docouno/notarium/issues/9) |
| Save from an external editor or switch branches | Vault measures filesystem change to durable receipt and visible revision. Track convergence and ID preservation across the 300-file checkout. The <500 ms sidecar shutdown check times the flush and release after parent exit. [Vault and sidecar](https://github.com/docouno/notarium/issues/10) |

For ordinary note saves the scale suite specifies p95 <12 ms on local NVMe
SQLite and <25 ms on PostgreSQL, under 50 writes/s and 500 reads/s with a
50,000-note import. The storage saturation suite uses 50 concurrent writers.
Time request-to-receipt through the API and action-to-visible-result in the
product client as those entry points become available.
[API integration](https://github.com/docouno/notarium/issues/11) ·
[System workload and acceptance](https://github.com/docouno/notarium/issues/13)
