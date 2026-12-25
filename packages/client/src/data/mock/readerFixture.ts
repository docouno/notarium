import type {
  ActivityAuthor,
  NoteBodyBlock,
  NoteDocument,
  NoteLinkRef,
  NoteRevisionDetail,
} from '../types.js';
import { FIXTURE_NOW_MS } from './studioFixture.js';

const DAY_MS = 24 * 60 * 60 * 1000;

function isoAgo(daysAgo: number, hourUtc = 14, minuteUtc = 20): string {
  const d = new Date(FIXTURE_NOW_MS - daysAgo * DAY_MS);
  d.setUTCHours(hourUtc, minuteUtc, 0, 0);
  return d.toISOString();
}

const AUTHOR_ALEX: ActivityAuthor = {
  id: 'usr-me',
  displayName: 'Alex Rivera',
  mine: true,
  agent: false,
};

const AUTHOR_ELENA: ActivityAuthor = {
  id: 'usr-elena',
  displayName: 'Elena Kovacs',
  mine: false,
  agent: false,
};

const AUTHOR_AGENT: ActivityAuthor = {
  id: 'agt-archivist',
  displayName: 'Archivist',
  mine: false,
  agent: true,
};

export function bodyBlocksToMarkdown(blocks: readonly NoteBodyBlock[]): string {
  const sections: string[] = [];
  for (const block of blocks) {
    if (block.kind === 'heading') {
      sections.push(`${'#'.repeat(block.level)} ${block.text}`);
    } else if (block.kind === 'paragraph') {
      sections.push(block.text);
    } else if (block.kind === 'list') {
      sections.push(block.items.map((item) => `- ${item}`).join('\n'));
    } else if (block.kind === 'callout') {
      const marker = block.tone === 'warning' ? '[!WARNING]' : '[!NOTE]';
      sections.push(`> ${marker} ${block.title}\n> ${block.text}`);
    } else if (block.kind === 'quote') {
      const suffix = block.attribution ? `\n> — ${block.attribution}` : '';
      sections.push(`> ${block.text}${suffix}`);
    }
  }
  return sections.join('\n\n');
}

export function getNoteMarkdown(note: NoteDocument): string {
  return note.markdown ?? bodyBlocksToMarkdown(note.body);
}

const BACKUP_V1_MD = [
  'The drill, top to bottom. Run it against a scratch directory once a quarter: an untested restore is [[Canonical storage and Zstd CAS layout]]’s hypothesis, not a backup.',
  '',
  '## 1. Check the snapshot is real',
  '',
  '```bash',
  'restic snapshots --tag nightly --latest 1',
  'restic stats latest',
  '```',
  '',
  'If the size looks wrong for the data set, stop here — verify the archive checksums before touching any live volume.',
  '',
  '## 2. Restore to a scratch path',
  '',
  '```bash',
  'restic restore latest:/srv --target /tmp/restore-drill',
  '```',
  '',
  'The `:/srv` matters. Without it restic recreates the whole path from the snapshot root and the dumps land in `/tmp/restore-drill/srv/dumps`.',
].join('\n');

const BACKUP_V2_MD = [
  BACKUP_V1_MD,
  '',
  '## 3. Rebind control and canonical cursors',
  '',
  '```bash',
  'notarium-ctl verify --canonical /tmp/restore-drill/canonical.sqlite',
  'notarium-ctl rebuild-derived --source /tmp/restore-drill/canonical.sqlite',
  '```',
  '',
  '> [!NOTE] Sequence watermarks',
  '> Control and canonical snapshots carry pinned sequence watermarks so restored instances converge without duplicate journal entries.',
].join('\n');

const BACKUP_V3_MD = [
  'The drill, top to bottom. Run it against a scratch directory once a quarter: an untested restore is [[Canonical storage and Zstd CAS layout]]’s hypothesis, not a backup.',
  '',
  '## 1. Check the snapshot is real',
  '',
  '```bash',
  'restic snapshots --tag nightly --latest 1',
  'restic stats latest --mode raw-data',
  '```',
  '',
  'If the size looks wrong for the data set, stop here — that is the failure mode from [[Silent WAL growth on staging node]].',
  '',
  '## 2. Restore to a scratch path',
  '',
  '```bash',
  'restic restore latest:/srv --target /tmp/restore-drill',
  '```',
  '',
  'The `:/srv` matters. Without it restic recreates the whole path from the snapshot root and the dumps land in `/tmp/restore-drill/srv/dumps` — which is where we lost twenty minutes the first time.',
  '',
  '## 3. Rebind control and canonical cursors',
  '',
  '```bash',
  'notarium-ctl verify --canonical /tmp/restore-drill/canonical.sqlite --checksum',
  'notarium-ctl rebuild-derived --source /tmp/restore-drill/canonical.sqlite',
  '```',
  '',
  '> [!NOTE] Sequence watermarks',
  '> Control and canonical snapshots carry pinned sequence watermarks so restored instances converge without duplicate journal entries. See also [[Zero-downtime PostgreSQL failover]].',
].join('\n');

const BACKUP_V4_MD = [
  BACKUP_V3_MD,
  '',
  '## 4. Verification matrix',
  '',
  '| Plane | Verification command | Expected outcome |',
  '| --- | --- | --- |',
  '| `control.sqlite` | `PRAGMA integrity_check;` | `ok` in < 200ms |',
  '| `canonical.sqlite` | `notarium-ctl cas-audit` | `0` missing Zstd blobs |',
  '| `derived_gen_NNN` | `notarium-ctl search-probe "wal"` | Top-5 parity with production |',
  '',
  '### Drill sign-off',
  '',
  '- [x] Verify SHA-256 manifest against offsite bucket',
  '- [x] Confirm `fast_index.mmap` swaps atomically via `ArcSwap`',
  '- [ ] Document S3 lifecycle rules in [[WAL archive verification]]',
].join('\n');

const CAS_V1_MD = [
  'Local deployments isolate control state, canonical note history, and rebuildable derived projections into independent SQLite files without `ATTACH DATABASE`.',
  '',
  '## Storage planes',
  '',
  '| Database | Ownership | Rebuildable |',
  '| --- | --- | --- |',
  '| `control.sqlite` | Users, spaces, tokens, ACLs | No |',
  '| `canonical.sqlite` | Note headers, revision journal, Zstd CAS | No |',
  '| `derived_gen_NNN.sqlite` | FTS, graph edges, facet caches | Yes |',
].join('\n');

const CAS_V2_MD = [
  CAS_V1_MD,
  '',
  '## Write path guarantees',
  '',
  '- Every revision payload is hashed with SHA-256 and compressed into the Zstd CAS before commit.',
  '- `WriteBatchActor` serializes canonical mutations and publishes monotonically increasing sequence numbers.',
  '- Derived indexes subscribe asynchronously and swap live generations atomically via `ArcSwap`.',
].join('\n');

const CAS_V3_MD = [
  CAS_V2_MD,
  '',
  '```rust',
  'pub struct WriteBatchActor {',
  '    canonical: SqlitePool,',
  '    cas: ZstdCasStore,',
  '    seq: AtomicU64,',
  '}',
  '',
  'impl WriteBatchActor {',
  '    pub async fn commit_revision(&self, doc: DocumentBytes) -> Result<SeqNo> {',
  '        let hash = self.cas.put_zstd(&doc.bytes).await?;',
  '        let next_seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;',
  '        self.canonical.append_journal(next_seq, &hash, doc.meta).await?;',
  '        Ok(next_seq)',
  '    }',
  '}',
  '```',
  '',
  '> [!NOTE] Rebuildability invariant',
  '> Deleting `derived_gen_NNN.sqlite` and `fast_index.mmap` must remain safe at any time; both rebuild deterministically from canonical state. See [[Hybrid search and mmap CSR-HNSW]] and [[Restore from snapshot backup]].',
  '',
  'Related decisions: [[ADR-014 Pure-Rust TLS and zero C++ FFI]] · [[S3 CAS garbage collector]].',
].join('\n');

const FAILOVER_V1_MD = [
  '> [!WARNING] Pre-flight quorum check',
  '> Confirm synchronous replication lag is zero and pause schema migrations before fencing the writer VIP.',
  '',
  '## Failover drill steps',
  '',
  '- [x] Pause PgBouncer writer pools and verify zero active DDL locks.',
  '- [x] Promote standby replica and validate `pg_is_in_recovery()` returns `false`.',
  '- [ ] Switch VIP and monitor query latency across all shards.',
].join('\n');

const FAILOVER_V3_MD = [
  '> [!WARNING] Pre-flight quorum check',
  '> Confirm synchronous replication lag is zero (`replay_lag = 00:00:00`) and pause schema migrations before fencing the writer VIP.',
  '',
  '## 1. Drain writer pool',
  '',
  '```sql',
  'SELECT pid, state, wait_event_type, left(query, 64)',
  'FROM pg_stat_activity',
  "WHERE datname = 'notarium_cloud' AND state <> 'idle';",
  '```',
  '',
  '## 2. Promote standby & verify advisory locks',
  '',
  '- [x] Pause PgBouncer writer pools and verify zero active DDL locks.',
  '- [x] Promote standby replica and validate `pg_is_in_recovery()` returns `false`.',
  '- [x] Verify `change_log(global_seq)` advances monotonically under `pg_try_advisory_xact_lock`.',
  '- [ ] Run post-switchover verification from [[Restore from snapshot backup]].',
  '',
  'Architecture context: [[ADR-017 Dual-dialect SQLite and PostgreSQL]] and [[WAL archive verification]].',
].join('\n');

const HYBRID_SEARCH_MD = [
  'Search runs as an independent subscriber over [[Canonical storage and Zstd CAS layout|canonical changes]], combining lexical recall from **Tantivy** with quantized `i8` vector segments memory-mapped directly from disk.',
  '',
  '## Two-tier index layout',
  '',
  '| Tier | Backing structure | Target p99 |',
  '| --- | --- | --- |',
  '| Lexical | Tantivy BM25 segment | `< 8ms` |',
  '| Vector | Pure-Rust `i8` CSR-HNSW (`mmap`) | `< 14ms` |',
  '| Fusion | Reciprocal Rank Fusion (`k = 60`) | `< 22ms` |',
  '',
  '## Latency and memory targets',
  '',
  '- Cold reopen stays under **250ms** for `100k` notes / `400k` chunks.',
  '- Physical erasure removes tombstoned chunks during segment compaction.',
  '- Optional ONNX CPU embeddings load dynamically via `ort` (`load-dynamic`) without linking C++ toolchains into the default build.',
  '',
  '```rust',
  '#[cfg(target_arch = "x86_64")]',
  'pub fn dot_i8_avx2(a: &[i8], b: &[i8]) -> i32 {',
  '    // Dispatched at runtime via is_x86_feature_detected!("avx2")',
  '    scalar_dot_i8(a, b)',
  '}',
  '```',
  '',
  '> [!NOTE] Pure-Rust toolchain invariant',
  '> Zero `cmake`, `cxx`, or `usearch` dependencies — enforced by `fitness-gates` on every `make test` run (see [[ADR-014 Pure-Rust TLS and zero C++ FFI]]).',
].join('\n');

const WEB_SHELL_MD = [
  'Shared React UI lives in `packages/client` and targets both web and Electron desktop hosts. Components express **semantic roles** rather than theme-specific material switches.',
  '',
  '> Theme presets own surface physics, corner geometry, elevation, and typography. Switching between Frost and Soft requires zero JSX forks.',
  '> — Unica Role Contract',
  '',
  '## Shell regions',
  '',
  '1. **Top rail** — brand mark, `CommandTrigger` (`⌘P`), and reserved space for post-v1 `DocumentTabs`.',
  '2. **Left rail** — compact icon navigation (`Dashboard`, `Files`, `Favorites`, `Agents`, `Graph`, `Search`, `Trash`) + footer `Settings` / `Account`.',
  '3. **Stage** — resizable `navigation` aside, scroll-progressive floating glass header, main column, and resizable `inspector` dock.',
  '',
  'See [[ADR-019 Desktop sidecar boundary]] for how Electron privileges stay isolated behind platform adapters.',
].join('\n');

const ARCH_INDEX_MD = [
  'This section collects the authoritative architecture notes for the pure-Rust Notarium v1 server, its local/cloud dual-dialect storage layer, and the shared React client package powering web and Electron desktop.',
  '',
  '## Core planes',
  '',
  '- Control & canonical storage split cleanly into independent databases without `ATTACH DATABASE`.',
  '- Derived projections and mmap CSR-HNSW search segments remain 100% rebuildable from canonical state.',
  '- Shared `@notarium/package-client` powers both `apps/web` and Electron `apps/desktop`.',
  '',
  '## Architecture specs',
  '',
  '```nota',
  'version: 1',
  'source:',
  '  kind: notes',
  '  scope: space',
  '  filter:',
  '    folder: architecture',
  'views:',
  '  - name: Specs table',
  '    type: table',
  '    fields: [status, area, owner, review_by]',
  '  - name: Status board',
  '    type: board',
  '    groupBy: status',
  '    fields: [area, owner]',
  '```',
].join('\n');

const RELEASE_CHECKLIST_MD = [
  '```nota',
  'version: 1',
  'source:',
  '  kind: notes',
  '  scope: space',
  'views:',
  '  - name: Board',
  '    type: board',
  '    groupBy: status',
  '    fields: [area, owner, review_by]',
  '  - name: Table',
  '    type: table',
  '    fields: [status, area, owner, review_by]',
  '```',
].join('\n');

export const NOTE_MARKDOWN_OVERRIDES: Readonly<Record<string, string>> = {
  'n-arch-index': ARCH_INDEX_MD,
  'n-backup-restore': BACKUP_V4_MD,
  'n-canon-cas': CAS_V3_MD,
  'n-pg-failover': FAILOVER_V3_MD,
  'n-hybrid-search': HYBRID_SEARCH_MD,
  'n-web-shell': WEB_SHELL_MD,
  'n-release-checklist': RELEASE_CHECKLIST_MD,
};

export const NOTE_LINK_ENRICHMENTS: Readonly<
  Record<
    string,
    {
      readonly linksOut?: readonly NoteLinkRef[];
      readonly backlinks?: readonly NoteLinkRef[];
      readonly pinnedToAgent?: boolean;
    }
  >
> = {
  'n-backup-restore': {
    linksOut: [
      {
        id: 'n-canon-cas',
        title: 'Canonical storage and Zstd CAS layout',
        relation: 'depends-on',
      },
      {
        id: 'n-inc-disk',
        title: 'Silent WAL growth on staging node',
        relation: 'mentions',
      },
      {
        id: 'n-pg-failover',
        title: 'Zero-downtime PostgreSQL failover',
        relation: 'links-to',
      },
      {
        id: 'ghost-wal-archive',
        title: 'WAL archive verification',
        relation: 'links-to',
        ghost: true,
        creatable: true,
      },
    ],
    backlinks: [
      {
        id: 'n-canon-cas',
        title: 'Canonical storage and Zstd CAS layout',
        relation: 'links-to',
      },
      {
        id: 'n-pg-failover',
        title: 'Zero-downtime PostgreSQL failover',
        relation: 'depends-on',
      },
      {
        id: 'n-release-checklist',
        title: 'v1.0 release readiness checklist',
        relation: 'mentions',
      },
    ],
  },
  'n-canon-cas': {
    pinnedToAgent: true,
    linksOut: [
      {
        id: 'n-adr-rustls',
        title: 'ADR-014 Pure-Rust TLS and zero C++ FFI',
        relation: 'depends-on',
      },
      {
        id: 'n-hybrid-search',
        title: 'Hybrid search and mmap CSR-HNSW',
        relation: 'links-to',
      },
      {
        id: 'n-backup-restore',
        title: 'Restore from snapshot backup',
        relation: 'links-to',
      },
      {
        id: 'ghost-s3-gc',
        title: 'S3 CAS garbage collector',
        relation: 'links-to',
        ghost: true,
        creatable: true,
      },
    ],
    backlinks: [
      {
        id: 'n-arch-index',
        title: 'Architecture',
        relation: 'links-to',
      },
      {
        id: 'n-hybrid-search',
        title: 'Hybrid search and mmap CSR-HNSW',
        relation: 'depends-on',
      },
      {
        id: 'n-sync-protocol',
        title: 'Yrs live collaboration rooms',
        relation: 'depends-on',
      },
      {
        id: 'n-adr-postgres',
        title: 'ADR-017 Dual-dialect SQLite and PostgreSQL',
        relation: 'links-to',
      },
      {
        id: 'n-backup-restore',
        title: 'Restore from snapshot backup',
        relation: 'depends-on',
      },
      {
        id: 'n-inc-disk',
        title: 'Silent WAL growth on staging node',
        relation: 'mentions',
      },
    ],
  },
  'n-pg-failover': {
    linksOut: [
      {
        id: 'n-adr-postgres',
        title: 'ADR-017 Dual-dialect SQLite and PostgreSQL',
        relation: 'depends-on',
      },
      {
        id: 'n-backup-restore',
        title: 'Restore from snapshot backup',
        relation: 'links-to',
      },
      {
        id: 'ghost-wal-archive',
        title: 'WAL archive verification',
        relation: 'links-to',
        ghost: true,
        creatable: true,
      },
    ],
    backlinks: [
      {
        id: 'n-networking',
        title: 'Reverse proxy and preview host routing',
        relation: 'mentions',
      },
      {
        id: 'n-backup-restore',
        title: 'Restore from snapshot backup',
        relation: 'links-to',
      },
    ],
  },
  'n-web-shell': {
    pinnedToAgent: true,
  },
};

export const INITIAL_REVISION_DETAILS: Readonly<Record<string, readonly NoteRevisionDetail[]>> = {
  'n-backup-restore': [
    {
      revisionId: 'rev-backup-4',
      noteId: 'n-backup-restore',
      version: 4,
      kind: 'write',
      createdAt: isoAgo(5, 17, 40),
      author: AUTHOR_AGENT,
      title: 'Restore from snapshot backup',
      charsAdded: 432,
      charsRemoved: 0,
      baseRevisionId: 'rev-backup-3',
      contentHash: 'sha256:bk04f9a1c3',
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: BACKUP_V4_MD,
      snapshot: BACKUP_V4_MD,
    },
    {
      revisionId: 'rev-backup-3',
      noteId: 'n-backup-restore',
      version: 3,
      kind: 'write',
      createdAt: isoAgo(19, 14, 15),
      author: AUTHOR_ALEX,
      title: 'Restore from snapshot backup',
      charsAdded: 219,
      charsRemoved: 42,
      baseRevisionId: 'rev-backup-2',
      contentHash: 'sha256:bk03c81e04',
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: BACKUP_V3_MD,
      snapshot: BACKUP_V3_MD,
    },
    {
      revisionId: 'rev-backup-2',
      noteId: 'n-backup-restore',
      version: 2,
      kind: 'external',
      createdAt: isoAgo(47, 10, 5),
      author: null,
      title: 'Restore from snapshot backup',
      charsAdded: 296,
      charsRemoved: 0,
      baseRevisionId: 'rev-backup-1',
      contentHash: 'sha256:bk028b1477',
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: BACKUP_V2_MD,
      snapshot: BACKUP_V2_MD,
    },
    {
      revisionId: 'rev-backup-1',
      noteId: 'n-backup-restore',
      version: 1,
      kind: 'write',
      createdAt: isoAgo(88, 14, 20),
      author: AUTHOR_ALEX,
      title: 'Restore from snapshot backup',
      charsAdded: 584,
      charsRemoved: 0,
      baseRevisionId: null,
      contentHash: 'sha256:bk0130a9e2',
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: BACKUP_V1_MD,
      snapshot: BACKUP_V1_MD,
    },
  ],
  'n-canon-cas': [
    {
      revisionId: 'rev-cas-4',
      noteId: 'n-canon-cas',
      version: 4,
      kind: 'write',
      createdAt: isoAgo(0, 1, 40),
      author: AUTHOR_ALEX,
      title: 'Canonical storage and Zstd CAS layout',
      charsAdded: 382,
      charsRemoved: 24,
      baseRevisionId: 'rev-cas-3',
      contentHash: 'sha256:cas04a7d2e',
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: CAS_V3_MD,
      snapshot: CAS_V3_MD,
    },
    {
      revisionId: 'rev-cas-3',
      noteId: 'n-canon-cas',
      version: 3,
      kind: 'restore',
      createdAt: isoAgo(9, 16, 20),
      author: AUTHOR_ELENA,
      title: 'Canonical storage and Zstd CAS layout',
      charsAdded: 0,
      charsRemoved: 0,
      baseRevisionId: 'rev-cas-2',
      sourceRevisionId: 'rev-cas-2',
      contentHash: 'sha256:cas02c41e1',
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: CAS_V2_MD,
      snapshot: CAS_V2_MD,
    },
    {
      revisionId: 'rev-cas-2',
      noteId: 'n-canon-cas',
      version: 2,
      kind: 'write',
      createdAt: isoAgo(24, 11, 30),
      author: AUTHOR_ALEX,
      title: 'Canonical storage and Zstd CAS layout',
      charsAdded: 248,
      charsRemoved: 0,
      baseRevisionId: 'rev-cas-1',
      contentHash: 'sha256:cas02c41e1',
      stateFormat: 'markdown-v1',
      restoreAvailability: 'partial',
      contentMode: 'markdown',
      content: CAS_V2_MD,
    },
    {
      revisionId: 'rev-cas-1',
      noteId: 'n-canon-cas',
      version: 1,
      kind: 'write',
      createdAt: isoAgo(46, 14, 20),
      author: AUTHOR_ALEX,
      title: 'Canonical storage and Zstd CAS layout',
      charsAdded: 356,
      charsRemoved: 0,
      baseRevisionId: null,
      contentHash: 'sha256:cas0199310',
      stateFormat: 'markdown-v1',
      restoreAvailability: 'partial',
      contentMode: 'markdown',
      content: CAS_V1_MD,
    },
  ],
  'n-pg-failover': [
    {
      revisionId: 'rev-pg-3',
      noteId: 'n-pg-failover',
      version: 3,
      kind: 'write',
      createdAt: isoAgo(1, 9, 25),
      author: AUTHOR_ELENA,
      title: 'Zero-downtime PostgreSQL failover',
      charsAdded: 318,
      charsRemoved: 36,
      baseRevisionId: 'rev-pg-1',
      contentHash: 'sha256:pg03b92f01',
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: FAILOVER_V3_MD,
      snapshot: FAILOVER_V3_MD,
    },
    {
      revisionId: 'rev-pg-2',
      noteId: 'n-pg-failover',
      version: 2,
      kind: 'external',
      createdAt: isoAgo(28, 19, 10),
      author: null,
      title: 'Zero-downtime PostgreSQL failover',
      charsAdded: null,
      charsRemoved: null,
      baseRevisionId: 'rev-pg-1',
      contentHash: null,
      stateFormat: null,
      restoreAvailability: 'gap',
      unavailableReason: null,
      contentMode: 'gap',
      content: '',
    },
    {
      revisionId: 'rev-pg-1',
      noteId: 'n-pg-failover',
      version: 1,
      kind: 'write',
      createdAt: isoAgo(64, 14, 20),
      author: AUTHOR_ALEX,
      title: 'Zero-downtime PostgreSQL failover',
      charsAdded: 334,
      charsRemoved: 0,
      baseRevisionId: null,
      contentHash: 'sha256:pg0182a44c',
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: FAILOVER_V1_MD,
      snapshot: FAILOVER_V1_MD,
    },
  ],
  // Explicitly empty history so empty state can be inspected on an orphan scratch note.
  'n-orphan-bench': [],
};

export function createFallbackRevisions(note: NoteDocument): readonly NoteRevisionDetail[] {
  const md = getNoteMarkdown(note);
  const firstParagraph = md.split(/\n{2,}/)[0] ?? note.excerpt;
  if (note.createdAt === note.modifiedAt || firstParagraph === md) {
    return [
      {
        revisionId: `rev-${note.id}-1`,
        noteId: note.id,
        version: 1,
        kind: 'write',
        createdAt: note.modifiedAt,
        author: AUTHOR_ALEX,
        title: note.title,
        charsAdded: md.length,
        charsRemoved: 0,
        baseRevisionId: null,
        contentHash: `sha256:${note.id}-v1`,
        stateFormat: 'markdown-v2',
        restoreAvailability: 'full',
        contentMode: 'markdown',
        content: md,
        snapshot: md,
      },
    ];
  }

  return [
    {
      revisionId: `rev-${note.id}-2`,
      noteId: note.id,
      version: 2,
      kind: 'write',
      createdAt: note.modifiedAt,
      author: AUTHOR_ALEX,
      title: note.title,
      charsAdded: Math.max(0, md.length - firstParagraph.length),
      charsRemoved: 0,
      baseRevisionId: `rev-${note.id}-1`,
      contentHash: `sha256:${note.id}-v2`,
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: md,
      snapshot: md,
    },
    {
      revisionId: `rev-${note.id}-1`,
      noteId: note.id,
      version: 1,
      kind: 'write',
      createdAt: note.createdAt,
      author: AUTHOR_ELENA,
      title: note.title,
      charsAdded: firstParagraph.length,
      charsRemoved: 0,
      baseRevisionId: null,
      contentHash: `sha256:${note.id}-v1`,
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: firstParagraph,
      snapshot: firstParagraph,
    },
  ];
}
