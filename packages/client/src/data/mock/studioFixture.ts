import type {
  ActivityAuthor,
  ActivityDayBucket,
  ActivityEvent,
  FolderEntry,
  NoteDocument,
  ProjectActivityRow,
  SpaceHealth,
  SpaceSummary,
} from '../types.js';

export const FIXTURE_NOW_ISO = '2026-12-06T03:00:00Z';
export const FIXTURE_NOW_MS = Date.parse(FIXTURE_NOW_ISO);

const DAY_MS = 24 * 60 * 60 * 1000;

function isoDaysAgo(daysAgo: number, hourUtc = 14, minuteUtc = 20): string {
  const d = new Date(FIXTURE_NOW_MS - daysAgo * DAY_MS);
  d.setUTCHours(hourUtc, minuteUtc, 0, 0);
  return d.toISOString();
}

function dayString(daysAgo: number): string {
  return isoDaysAgo(daysAgo, 12, 0).slice(0, 10);
}

const AUTHOR_ME: ActivityAuthor = {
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

const AUTHOR_MARCUS: ActivityAuthor = {
  id: 'usr-marcus',
  displayName: 'Marcus Chen',
  mine: false,
  agent: false,
};

const AUTHOR_AGENT: ActivityAuthor = {
  id: 'agt-archivist',
  displayName: 'Archivist',
  mine: false,
  agent: true,
};

export const FIXTURE_SPACES: readonly SpaceSummary[] = [
  {
    slug: 'engineering',
    name: 'Engineering',
    monogram: 'EN',
    description: 'Architecture decisions, storage internals, runbooks, and incident postmortems.',
    personal: false,
    role: 'owner',
    memberCount: 4,
  },
  {
    slug: 'personal',
    name: 'Personal',
    monogram: 'PR',
    description: 'Private scratchpad, reading notes, and weekly planning.',
    personal: true,
    role: 'owner',
    memberCount: 1,
  },
];

export const FIXTURE_FOLDERS: Record<string, readonly FolderEntry[]> = {
  engineering: [
    {
      id: 'fld-arch',
      path: 'architecture',
      name: 'architecture',
      parentPath: '',
      isProject: true,
      projectSlug: 'core-architecture',
      pageNoteId: 'n-arch-index',
      noteCount: 5,
    },
    {
      id: 'fld-storage',
      path: 'architecture/storage',
      name: 'storage',
      parentPath: 'architecture',
      isProject: false,
      noteCount: 2,
    },
    {
      id: 'fld-dec',
      path: 'decisions',
      name: 'decisions',
      parentPath: '',
      isProject: true,
      projectSlug: 'adr-registry',
      noteCount: 3,
    },
    {
      id: 'fld-run',
      path: 'runbooks',
      name: 'runbooks',
      parentPath: '',
      isProject: true,
      projectSlug: 'ops-runbooks',
      noteCount: 4,
    },
    {
      id: 'fld-incidents',
      path: 'incidents',
      name: 'incidents',
      parentPath: '',
      isProject: false,
      noteCount: 2,
    },
    {
      id: 'fld-notes',
      path: 'notes',
      name: 'notes',
      parentPath: '',
      isProject: false,
      noteCount: 3,
    },
  ],
  personal: [
    {
      id: 'fld-journal',
      path: 'journal',
      name: 'journal',
      parentPath: '',
      isProject: false,
      noteCount: 2,
    },
    {
      id: 'fld-read',
      path: 'reading',
      name: 'reading',
      parentPath: '',
      isProject: true,
      projectSlug: 'reading-shelf',
      noteCount: 2,
    },
  ],
};

type FixtureNoteSeed = Omit<NoteDocument, 'markdown'> & { readonly markdown?: string };

function seedBlocksToMarkdown(blocks: NoteDocument['body']): string {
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

const BASE_FIXTURE_NOTES: readonly FixtureNoteSeed[] = [
  {
    id: 'n-arch-index',
    space: 'engineering',
    title: 'Architecture',
    slug: 'architecture',
    folderPath: 'architecture',
    filePath: 'architecture/index.md',
    isFolderPage: true,
    noteType: 'spec',
    tags: ['architecture', 'rust'],
    fields: { status: 'accepted', owner: '@alex', area: 'storage' },
    createdAt: isoDaysAgo(80),
    modifiedAt: isoDaysAgo(1, 11, 20),
    excerpt:
      'System boundaries, storage planes, hybrid search segments, live collaboration rooms, and shared client architecture for Notarium v1.',
    inboundLinks: 4,
    outboundLinks: 3,
    body: [
      {
        kind: 'paragraph',
        text: 'This section collects the authoritative architecture notes for the pure-Rust Notarium v1 server, its local/cloud dual-dialect storage layer, and the shared React client package powering web and Electron desktop.',
      },
      {
        kind: 'heading',
        level: 2,
        text: 'Core planes',
      },
      {
        kind: 'list',
        items: [
          'Control & canonical storage split cleanly into independent databases without ATTACH DATABASE.',
          'Derived projections and mmap CSR-HNSW search segments remain 100% rebuildable from canonical state.',
          'Transport-independent Yrs collaboration rooms reconcile with external edits and agent tool calls.',
        ],
      },
    ],
    linksOut: [
      { id: 'n-canon-cas', title: 'Canonical storage and Zstd CAS layout' },
      { id: 'n-hybrid-search', title: 'Hybrid search and mmap CSR-HNSW' },
      { id: 'n-web-shell', title: 'Workspace shell and Unica role contract' },
    ],
    backlinks: [{ id: 'n-release-checklist', title: 'v1.0 release readiness checklist' }],
  },
  {
    id: 'n-canon-cas',
    space: 'engineering',
    title: 'Canonical storage and Zstd CAS layout',
    slug: 'canonical-storage-and-zstd-cas-layout',
    folderPath: 'architecture/storage',
    filePath: 'architecture/storage/canonical-storage-and-zstd-cas-layout.md',
    noteType: 'spec',
    tags: ['storage', 'cas', 'sqlite'],
    createdAt: isoDaysAgo(46),
    modifiedAt: isoDaysAgo(0, 1, 40),
    excerpt:
      'Separating control, canonical, and rebuildable derived SQLite databases with a single writer batch actor and content-addressed Zstd blobs.',
    inboundLinks: 5,
    outboundLinks: 3,
    body: [
      {
        kind: 'paragraph',
        text: 'Local deployments isolate control state, canonical note history, and rebuildable derived projections into independent SQLite files without ATTACH DATABASE.',
      },
      {
        kind: 'heading',
        level: 2,
        text: 'Write path guarantees',
      },
      {
        kind: 'list',
        items: [
          'Every revision payload is hashed and compressed into the Zstd CAS before commit.',
          'WriteBatchActor serializes canonical mutations and publishes monotonically increasing sequence numbers.',
          'Derived indexes subscribe asynchronously and swap live generations atomically via ArcSwap.',
        ],
      },
      {
        kind: 'callout',
        tone: 'info',
        title: 'Rebuildability invariant',
        text: 'Deleting derived_gen_NNN.sqlite and fast_index.mmap must remain safe at any time; both rebuild deterministically from canonical state.',
      },
    ],
    linksOut: [
      { id: 'n-adr-rustls', title: 'ADR-014 Pure-Rust TLS and zero C++ FFI' },
      { id: 'n-hybrid-search', title: 'Hybrid search and mmap CSR-HNSW' },
      { id: 'n-backup-restore', title: 'Restore from snapshot backup' },
    ],
    backlinks: [
      { id: 'n-hybrid-search', title: 'Hybrid search and mmap CSR-HNSW' },
      { id: 'n-pg-failover', title: 'Zero-downtime PostgreSQL failover' },
    ],
  },
  {
    id: 'n-hybrid-search',
    space: 'engineering',
    title: 'Hybrid search and mmap CSR-HNSW',
    slug: 'hybrid-search-and-mmap-csr-hnsw',
    folderPath: 'architecture/storage',
    filePath: 'architecture/storage/hybrid-search-and-mmap-csr-hnsw.md',
    noteType: 'spec',
    tags: ['search', 'simd', 'rust'],
    createdAt: isoDaysAgo(34),
    modifiedAt: isoDaysAgo(0, 2, 15),
    excerpt:
      'Combining Tantivy lexical scoring with a pure-Rust i8 mmap CSR-HNSW vector segment and std::arch SIMD distance kernels.',
    inboundLinks: 4,
    outboundLinks: 2,
    body: [
      {
        kind: 'paragraph',
        text: 'Search runs as an independent subscriber over canonical changes, combining lexical recall from Tantivy with quantized i8 vector segments memory-mapped directly from disk.',
      },
      {
        kind: 'heading',
        level: 2,
        text: 'Latency and memory targets',
      },
      {
        kind: 'list',
        items: [
          'Cold reopen stays under 250ms for 100k notes / 400k chunks.',
          'Physical erasure removes tombstoned chunks during segment compaction.',
          'Optional ONNX CPU embeddings load dynamically via ort without linking C++ toolchains into the default build.',
        ],
      },
    ],
    linksOut: [{ id: 'n-canon-cas', title: 'Canonical storage and Zstd CAS layout' }],
    backlinks: [{ id: 'n-canon-cas', title: 'Canonical storage and Zstd CAS layout' }],
  },
  {
    id: 'n-web-shell',
    space: 'engineering',
    title: 'Workspace shell and Unica role contract',
    slug: 'workspace-shell-and-unica-role-contract',
    folderPath: 'architecture',
    filePath: 'architecture/workspace-shell-and-unica-role-contract.md',
    noteType: 'spec',
    tags: ['web', 'unica', 'ui'],
    createdAt: isoDaysAgo(18),
    modifiedAt: isoDaysAgo(1, 16, 10),
    excerpt:
      'L-shaped AppShell frame, role-based Unica components with zero decorative props, and strict isolation of temporary shims.',
    inboundLinks: 3,
    outboundLinks: 2,
    body: [
      {
        kind: 'paragraph',
        text: 'Shared React UI lives in packages/client and targets both web and desktop hosts. Components express semantic roles rather than theme-specific material switches.',
      },
      {
        kind: 'quote',
        text: 'Theme presets own surface physics, corner geometry, elevation, and typography. Switching between Soft, Frost, and Pixel requires zero JSX forks.',
        attribution: 'Unica Role Contract',
      },
    ],
    linksOut: [{ id: 'n-adr-desktop', title: 'ADR-019 Desktop sidecar boundary' }],
    backlinks: [{ id: 'n-release-checklist', title: 'v1.0 release readiness checklist' }],
  },
  {
    id: 'n-networking',
    space: 'engineering',
    title: 'Reverse proxy and preview host routing',
    slug: 'reverse-proxy-and-preview-host-routing',
    folderPath: 'architecture',
    filePath: 'architecture/reverse-proxy-and-preview-host-routing.md',
    noteType: 'note',
    tags: ['networking', 'proxy', 'devkit'],
    createdAt: isoDaysAgo(72),
    modifiedAt: isoDaysAgo(4, 11, 5),
    excerpt:
      'Checkout-owned sticky loopback ports paired with vendor-neutral preview URL templates and strict Host validation.',
    inboundLinks: 2,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Development stands lease sticky loopback ports from a shared local range so multiple worktrees run side by side without collisions.',
      },
    ],
    linksOut: [{ id: 'n-pg-failover', title: 'Zero-downtime PostgreSQL failover' }],
    backlinks: [{ id: 'n-inc-proxy', title: 'Stale WebSocket upgrade during proxy reload' }],
  },
  {
    id: 'n-sync-protocol',
    space: 'engineering',
    title: 'Yrs live collaboration rooms',
    slug: 'yrs-live-collaboration-rooms',
    folderPath: 'architecture',
    filePath: 'architecture/yrs-live-collaboration-rooms.md',
    noteType: 'spec',
    tags: ['collab', 'crdt', 'rust'],
    createdAt: isoDaysAgo(29),
    modifiedAt: isoDaysAgo(2, 18, 45),
    excerpt:
      'Transport-independent Yrs rooms intercepting canonical commands while preserving byte-exact Markdown round-trips.',
    inboundLinks: 2,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Live collaboration rooms keep peer updates durable and reconcile cleanly with out-of-band canonical writes from agents or local vault edits.',
      },
    ],
    linksOut: [{ id: 'n-canon-cas', title: 'Canonical storage and Zstd CAS layout' }],
    backlinks: [{ id: 'n-release-checklist', title: 'v1.0 release readiness checklist' }],
  },
  {
    id: 'n-adr-rustls',
    space: 'engineering',
    title: 'ADR-014 Pure-Rust TLS and zero C++ FFI',
    slug: 'adr-014-pure-rust-tls-and-zero-cpp-ffi',
    folderPath: 'decisions',
    filePath: 'decisions/adr-014-pure-rust-tls-and-zero-cpp-ffi.md',
    noteType: 'adr',
    tags: ['adr', 'rust', 'security'],
    createdAt: isoDaysAgo(95),
    modifiedAt: isoDaysAgo(6, 9, 30),
    excerpt:
      'Standardize outbound HTTP and gRPC on rustls 0.23 (ring) and ban openssl-sys, native-tls, cmake, and cxx in Cargo.lock.',
    inboundLinks: 4,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Banning C++ and OpenSSL system toolchains keeps offline builds deterministic and removes cross-compilation friction for the desktop sidecar.',
      },
    ],
    linksOut: [{ id: 'n-adr-desktop', title: 'ADR-019 Desktop sidecar boundary' }],
    backlinks: [{ id: 'n-canon-cas', title: 'Canonical storage and Zstd CAS layout' }],
  },
  {
    id: 'n-adr-postgres',
    space: 'engineering',
    title: 'ADR-017 Dual-dialect SQLite and PostgreSQL',
    slug: 'adr-017-dual-dialect-sqlite-and-postgresql',
    folderPath: 'decisions',
    filePath: 'decisions/adr-017-dual-dialect-sqlite-and-postgresql.md',
    noteType: 'adr',
    tags: ['adr', 'storage', 'postgres'],
    createdAt: isoDaysAgo(82),
    modifiedAt: isoDaysAgo(9, 15, 0),
    excerpt:
      'Run SQLite + local CAS for self-host and desktop, and PostgreSQL 16 + S3 CAS for cloud without diverging domain logic.',
    inboundLinks: 2,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Both storage backends pass the same canonical acceptance suite using isolated offline fixtures.',
      },
    ],
    linksOut: [{ id: 'n-canon-cas', title: 'Canonical storage and Zstd CAS layout' }],
    backlinks: [{ id: 'n-pg-failover', title: 'Zero-downtime PostgreSQL failover' }],
  },
  {
    id: 'n-adr-desktop',
    space: 'engineering',
    title: 'ADR-019 Desktop sidecar boundary',
    slug: 'adr-019-desktop-sidecar-boundary',
    folderPath: 'decisions',
    filePath: 'decisions/adr-019-desktop-sidecar-boundary.md',
    noteType: 'adr',
    tags: ['adr', 'desktop', 'electron'],
    createdAt: isoDaysAgo(51),
    modifiedAt: isoDaysAgo(3, 13, 12),
    excerpt:
      'Keep Electron privileges behind typed preload adapters while packaging notarium-sidecar outside app.asar.',
    inboundLinks: 3,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Shared UI code in packages/client never imports Electron modules directly. Platform capabilities are injected at the app root.',
      },
    ],
    linksOut: [{ id: 'n-web-shell', title: 'Workspace shell and Unica role contract' }],
    backlinks: [
      { id: 'n-web-shell', title: 'Workspace shell and Unica role contract' },
      { id: 'n-adr-rustls', title: 'ADR-014 Pure-Rust TLS and zero C++ FFI' },
    ],
  },
  {
    id: 'n-pg-failover',
    space: 'engineering',
    title: 'Zero-downtime PostgreSQL failover',
    slug: 'zero-downtime-postgresql-failover',
    folderPath: 'runbooks',
    filePath: 'runbooks/zero-downtime-postgresql-failover.md',
    noteType: 'runbook',
    tags: ['runbook', 'postgres', 'ops'],
    createdAt: isoDaysAgo(64),
    modifiedAt: isoDaysAgo(1, 9, 25),
    excerpt:
      'Step-by-step VIP fencing, synchronous WAL drain verification, and standby promotion checklist.',
    inboundLinks: 2,
    outboundLinks: 2,
    body: [
      {
        kind: 'callout',
        tone: 'warning',
        title: 'Pre-flight quorum check',
        text: 'Confirm synchronous replication lag is zero and pause schema migrations before fencing the writer VIP.',
      },
      {
        kind: 'list',
        items: [
          'Pause PgBouncer writer pools and verify zero active DDL locks.',
          'Promote standby replica and validate pg_is_in_recovery() returns false.',
          'Switch VIP and monitor query latency across all shards.',
        ],
      },
    ],
    linksOut: [
      { id: 'n-adr-postgres', title: 'ADR-017 Dual-dialect SQLite and PostgreSQL' },
      { id: 'n-backup-restore', title: 'Restore from snapshot backup' },
    ],
    backlinks: [{ id: 'n-networking', title: 'Reverse proxy and preview host routing' }],
  },
  {
    id: 'n-backup-restore',
    space: 'engineering',
    title: 'Restore from snapshot backup',
    slug: 'restore-from-snapshot-backup',
    folderPath: 'runbooks',
    filePath: 'runbooks/restore-from-snapshot-backup.md',
    noteType: 'runbook',
    tags: ['runbook', 'backup', 'ops'],
    createdAt: isoDaysAgo(88),
    modifiedAt: isoDaysAgo(5, 17, 40),
    excerpt:
      'Verify archive checksums, rebind control and canonical cursors, and warm rebuildable derived projections.',
    inboundLinks: 2,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Control and canonical backup snapshots carry pinned sequence watermarks so restored instances converge without duplicate journal entries.',
      },
    ],
    linksOut: [{ id: 'n-canon-cas', title: 'Canonical storage and Zstd CAS layout' }],
    backlinks: [
      { id: 'n-canon-cas', title: 'Canonical storage and Zstd CAS layout' },
      { id: 'n-pg-failover', title: 'Zero-downtime PostgreSQL failover' },
    ],
  },
  {
    id: 'n-tls-rotation',
    space: 'engineering',
    title: 'Edge TLS certificate rotation',
    slug: 'edge-tls-certificate-rotation',
    folderPath: 'runbooks',
    filePath: 'runbooks/edge-tls-certificate-rotation.md',
    noteType: 'runbook',
    tags: ['runbook', 'security'],
    createdAt: isoDaysAgo(40),
    modifiedAt: isoDaysAgo(8, 12, 0),
    excerpt:
      'Dual-certificate rollout and DNS-01 ACME validation checks for zero-downtime edge renewals.',
    inboundLinks: 1,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Rotate edge certificates 30 days ahead of expiry and verify OCSP stapling from two external probes.',
      },
    ],
    linksOut: [{ id: 'n-networking', title: 'Reverse proxy and preview host routing' }],
    backlinks: [{ id: 'n-inc-proxy', title: 'Stale WebSocket upgrade during proxy reload' }],
  },
  {
    id: 'n-ci-shards',
    space: 'engineering',
    title: 'CI shard tuning and cache eviction',
    slug: 'ci-shard-tuning-and-cache-eviction',
    folderPath: 'runbooks',
    filePath: 'runbooks/ci-shard-tuning-and-cache-eviction.md',
    noteType: 'runbook',
    tags: ['ci', 'ops'],
    createdAt: isoDaysAgo(23),
    modifiedAt: isoDaysAgo(3, 8, 50),
    excerpt:
      'Balancing the five offline Rust test shards and pruning target caches without invalidating fixture layers.',
    inboundLinks: 1,
    outboundLinks: 0,
    body: [
      {
        kind: 'paragraph',
        text: 'Each crate belongs to exactly one CI shard in scripts/ci-api-shards.json; api-check warms the pruned dependency cache.',
      },
    ],
    linksOut: [],
    backlinks: [{ id: 'n-release-checklist', title: 'v1.0 release readiness checklist' }],
  },
  {
    id: 'n-inc-proxy',
    space: 'engineering',
    title: 'Stale WebSocket upgrade during proxy reload',
    slug: 'stale-websocket-upgrade-during-proxy-reload',
    folderPath: 'incidents',
    filePath: 'incidents/stale-websocket-upgrade-during-proxy-reload.md',
    noteType: 'incident',
    tags: ['incident', 'networking'],
    createdAt: isoDaysAgo(14),
    modifiedAt: isoDaysAgo(2, 11, 20),
    excerpt:
      'Postmortem covering HMR and collaboration WebSocket reconnect storms after an ungraceful proxy reload.',
    inboundLinks: 1,
    outboundLinks: 2,
    body: [
      {
        kind: 'paragraph',
        text: 'Bounding the initial handshake retry budget eliminated reconnect loops while keeping normal live restarts fast.',
      },
    ],
    linksOut: [
      { id: 'n-networking', title: 'Reverse proxy and preview host routing' },
      { id: 'n-tls-rotation', title: 'Edge TLS certificate rotation' },
    ],
    backlinks: [{ id: 'n-release-checklist', title: 'v1.0 release readiness checklist' }],
  },
  {
    id: 'n-inc-disk',
    space: 'engineering',
    title: 'Silent WAL growth on staging node',
    slug: 'silent-wal-growth-on-staging-node',
    folderPath: 'incidents',
    filePath: 'incidents/silent-wal-growth-on-staging-node.md',
    noteType: 'incident',
    tags: ['incident', 'storage'],
    createdAt: isoDaysAgo(37),
    modifiedAt: isoDaysAgo(12, 19, 10),
    excerpt:
      'Long-lived read transaction pinned WAL checkpoints until idle-in-transaction timeout was enforced.',
    inboundLinks: 0,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Enforcing explicit read snapshot bounds and surfacing active snapshot age in health diagnostics prevented recurrence.',
      },
    ],
    linksOut: [{ id: 'n-canon-cas', title: 'Canonical storage and Zstd CAS layout' }],
    backlinks: [],
  },
  {
    id: 'n-release-checklist',
    space: 'engineering',
    title: 'v1.0 release readiness checklist',
    slug: 'v1-0-release-readiness-checklist',
    folderPath: 'notes',
    filePath: 'notes/v1-0-release-readiness-checklist.md',
    noteType: 'note',
    tags: ['release', 'web', 'unica'],
    createdAt: isoDaysAgo(11),
    modifiedAt: isoDaysAgo(0, 0, 50),
    excerpt:
      'Tracking Unica calibration, screen-by-screen web parity, desktop sidecar packaging, and final storage benchmarks.',
    inboundLinks: 0,
    outboundLinks: 4,
    body: [
      {
        kind: 'paragraph',
        text: 'Before cutting 1.0, every core web screen must be verified across Unica presets and connected cleanly to the Rust API.',
      },
      {
        kind: 'list',
        items: [
          'Finalize Unica components and token calibration through real Notarium screens.',
          'Wire packages/client data ports to the generated OpenAPI client.',
          'Run full 100k-note search scale gate and backup restore drill.',
        ],
      },
    ],
    linksOut: [
      { id: 'n-web-shell', title: 'Workspace shell and Unica role contract' },
      { id: 'n-sync-protocol', title: 'Yrs live collaboration rooms' },
      { id: 'n-ci-shards', title: 'CI shard tuning and cache eviction' },
      { id: 'n-inc-proxy', title: 'Stale WebSocket upgrade during proxy reload' },
    ],
    backlinks: [],
  },
  {
    id: 'n-orphan-bench',
    space: 'engineering',
    title: 'NVMe queue depth scratch notes',
    slug: 'nvme-queue-depth-scratch-notes',
    folderPath: 'notes',
    filePath: 'notes/nvme-queue-depth-scratch-notes.md',
    noteType: 'note',
    tags: ['benchmark'],
    createdAt: isoDaysAgo(42),
    modifiedAt: isoDaysAgo(21, 10, 0),
    excerpt: 'Raw fio numbers from comparing ext4 vs xfs on the test VPS.',
    inboundLinks: 0,
    outboundLinks: 0,
    body: [
      {
        kind: 'paragraph',
        text: 'Quick scratch log comparing random 4k sync writes across ext4 and xfs mount options.',
      },
    ],
    linksOut: [],
    backlinks: [],
  },
  {
    id: 'n-orphan-fonts',
    space: 'engineering',
    title: 'Font hinting notes on Linux HiDPI',
    slug: 'font-hinting-notes-on-linux-hidpi',
    folderPath: 'notes',
    filePath: 'notes/font-hinting-notes-on-linux-hidpi.md',
    noteType: 'note',
    tags: ['typography'],
    createdAt: isoDaysAgo(27),
    modifiedAt: isoDaysAgo(16, 14, 30),
    excerpt: 'Comparing Inter Variable optical weight steps at 125% and 150% fractional scaling.',
    inboundLinks: 0,
    outboundLinks: 0,
    body: [
      {
        kind: 'paragraph',
        text: 'Notes on subpixel rounding and monospace grid alignment under fractional display scaling.',
      },
    ],
    linksOut: [],
    backlinks: [],
  },
  // Personal space notes (clean solo space, healthy graph)
  {
    id: 'n-pers-week',
    space: 'personal',
    title: 'Weekly priorities — December W1',
    slug: 'weekly-priorities-december-w1',
    folderPath: 'journal',
    filePath: 'journal/weekly-priorities-december-w1.md',
    noteType: 'note',
    tags: ['planning'],
    createdAt: isoDaysAgo(4),
    modifiedAt: isoDaysAgo(0, 1, 10),
    excerpt:
      'Focus blocks for Unica calibration, Space Dashboard jam, and reviewing graph library prototypes.',
    inboundLinks: 1,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Ship the clean client foundation on Unica and review real screen density across Frost Dark and Soft Dark.',
      },
    ],
    linksOut: [{ id: 'n-pers-design', title: 'Notes on calm interface contrast' }],
    backlinks: [{ id: 'n-pers-retro', title: 'November retrospective' }],
  },
  {
    id: 'n-pers-retro',
    space: 'personal',
    title: 'November retrospective',
    slug: 'november-retrospective',
    folderPath: 'journal',
    filePath: 'journal/november-retrospective.md',
    noteType: 'note',
    tags: ['planning'],
    createdAt: isoDaysAgo(12),
    modifiedAt: isoDaysAgo(7, 18, 0),
    excerpt: 'Finished the core Unica component library and Rust search/collab engines.',
    inboundLinks: 1,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Unica now exports 53+ component families; the next milestone is validating them against real Notarium workflows.',
      },
    ],
    linksOut: [{ id: 'n-pers-week', title: 'Weekly priorities — December W1' }],
    backlinks: [{ id: 'n-pers-book', title: 'The Elements of Typographic Style' }],
  },
  {
    id: 'n-pers-design',
    space: 'personal',
    title: 'Notes on calm interface contrast',
    slug: 'notes-on-calm-interface-contrast',
    folderPath: 'reading',
    filePath: 'reading/notes-on-calm-interface-contrast.md',
    noteType: 'note',
    tags: ['design', 'typography'],
    createdAt: isoDaysAgo(20),
    modifiedAt: isoDaysAgo(2, 20, 0),
    excerpt:
      'Why luminance stepping between shell, aside, canvas, and cards beats heavy 1px borders.',
    inboundLinks: 1,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Interfaces feel effortless when borders whisper and ink hierarchy carries structure instead of competing outlines.',
      },
    ],
    linksOut: [{ id: 'n-pers-book', title: 'The Elements of Typographic Style' }],
    backlinks: [{ id: 'n-pers-week', title: 'Weekly priorities — December W1' }],
  },
  {
    id: 'n-pers-book',
    space: 'personal',
    title: 'The Elements of Typographic Style',
    slug: 'the-elements-of-typographic-style',
    folderPath: 'reading',
    filePath: 'reading/the-elements-of-typographic-style.md',
    noteType: 'note',
    tags: ['reading', 'typography'],
    createdAt: isoDaysAgo(35),
    modifiedAt: isoDaysAgo(10, 21, 15),
    excerpt: 'Highlights on rhythm, measure, tabular numerals, and quiet metadata.',
    inboundLinks: 1,
    outboundLinks: 1,
    body: [
      {
        kind: 'paragraph',
        text: 'Keep prose measures comfortable and align tabular numbers wherever counts or diffs stack vertically.',
      },
    ],
    linksOut: [{ id: 'n-pers-retro', title: 'November retrospective' }],
    backlinks: [{ id: 'n-pers-design', title: 'Notes on calm interface contrast' }],
  },
];

interface FixtureFeedEnrichment {
  readonly tags?: readonly string[];
  readonly fields?: Readonly<Record<string, string>>;
  readonly coverArt?: NoteDocument['coverArt'];
  readonly viewSummary?: NoteDocument['viewSummary'];
}

const NOTE_FEED_ENRICHMENT: Readonly<Record<string, FixtureFeedEnrichment>> = {
  'n-canon-cas': {
    tags: ['storage/cas', 'storage/sqlite', 'rust'],
    fields: { status: 'accepted', owner: '@alex', area: 'storage', review_by: '2026-12-20' },
    coverArt: 'storage',
  },
  'n-hybrid-search': {
    tags: ['search/hnsw', 'search/tantivy', 'rust'],
    fields: { status: 'in-review', owner: '@alex', area: 'search', review_by: '2026-12-15' },
    coverArt: 'search',
  },
  'n-web-shell': {
    tags: ['ui/unica', 'ui/shell', 'web'],
    fields: { status: 'accepted', owner: '@elena', area: 'web' },
    coverArt: 'shell',
  },
  'n-networking': {
    tags: ['ops/proxy', 'devkit'],
    fields: { status: 'accepted', owner: '@marcus', area: 'web' },
  },
  'n-sync-protocol': {
    tags: ['collab/yrs', 'rust'],
    fields: { status: 'in-review', owner: '@elena', area: 'collab', review_by: '2026-12-18' },
    coverArt: 'collab',
  },
  'n-adr-rustls': {
    tags: ['adr', 'rust', 'ops/security'],
    fields: { status: 'accepted', owner: '@alex', area: 'storage' },
  },
  'n-adr-postgres': {
    tags: ['adr', 'storage/postgres', 'storage/sqlite'],
    fields: { status: 'accepted', owner: '@alex', area: 'storage' },
  },
  'n-adr-desktop': {
    tags: ['adr', 'ui/shell', 'desktop'],
    fields: { status: 'accepted', owner: '@elena', area: 'desktop' },
  },
  'n-pg-failover': {
    tags: ['ops/postgres', 'ops/failover'],
    fields: { status: 'accepted', owner: '@marcus', area: 'storage' },
    coverArt: 'failover',
  },
  'n-backup-restore': {
    tags: ['ops/backup', 'storage/cas'],
    fields: { status: 'accepted', owner: '@marcus', area: 'storage' },
  },
  'n-tls-rotation': {
    tags: ['ops/tls', 'ops/security'],
    fields: { status: 'accepted', owner: '@marcus', area: 'web' },
  },
  'n-ci-shards': {
    tags: ['ops/ci', 'devkit'],
    fields: { status: 'draft', owner: '@marcus', area: 'desktop' },
  },
  'n-inc-proxy': {
    tags: ['incident', 'ops/proxy'],
    fields: { status: 'accepted', owner: '@marcus', area: 'web' },
  },
  'n-inc-disk': {
    tags: ['incident', 'storage/sqlite'],
    fields: { status: 'in-review', owner: '@alex', area: 'storage' },
  },
  'n-release-checklist': {
    tags: ['release', 'ui/unica', 'web'],
    fields: { status: 'in-review', owner: '@alex', area: 'web', review_by: '2026-12-12' },
    viewSummary: { columns: 4, cards: 14 },
  },
  'n-orphan-bench': {
    tags: ['search/hnsw', 'benchmark'],
    fields: { status: 'draft', owner: '@alex', area: 'search' },
  },
  'n-orphan-fonts': {
    tags: ['ui/unica', 'typography'],
    fields: { status: 'draft', owner: '@elena', area: 'web' },
  },
  'n-pers-week': {
    tags: ['planning/weekly'],
    fields: { kind: 'journal' },
  },
  'n-pers-retro': {
    tags: ['planning/monthly'],
    fields: { kind: 'journal' },
  },
  'n-pers-design': {
    tags: ['design/contrast', 'typography'],
    fields: { kind: 'idea' },
  },
  'n-pers-book': {
    tags: ['reading/design', 'typography'],
    fields: { kind: 'reading' },
  },
};

export const FIXTURE_NOTES: readonly NoteDocument[] = BASE_FIXTURE_NOTES.map((note) => {
  const extra = NOTE_FEED_ENRICHMENT[note.id];
  const markdown = note.markdown ?? seedBlocksToMarkdown(note.body);
  if (!extra) {
    return { ...note, markdown };
  }
  return {
    ...note,
    markdown,
    ...(extra.tags ? { tags: extra.tags } : {}),
    ...(extra.fields ? { fields: extra.fields } : {}),
    ...(extra.coverArt ? { coverArt: extra.coverArt } : {}),
    ...(extra.viewSummary ? { viewSummary: extra.viewSummary } : {}),
  };
});

export const FIXTURE_PROJECTS: Record<string, readonly ProjectActivityRow[]> = {
  engineering: [
    {
      id: 'proj-core-arch',
      slug: 'core-architecture',
      displayName: 'Core Architecture',
      path: 'architecture',
      summary: 'Storage engine, hybrid search, live Yrs rooms, and Unica client shell.',
      noteCount: 5,
      recentEvents: 29,
      lastAt: isoDaysAgo(0, 1, 40),
    },
    {
      id: 'proj-ops-runbooks',
      slug: 'ops-runbooks',
      displayName: 'Ops Runbooks',
      path: 'runbooks',
      summary: 'PostgreSQL failover, snapshot recovery, edge TLS, and CI shard playbooks.',
      noteCount: 4,
      recentEvents: 14,
      lastAt: isoDaysAgo(1, 9, 25),
    },
    {
      id: 'proj-adr-registry',
      slug: 'adr-registry',
      displayName: 'ADR Registry',
      path: 'decisions',
      summary: 'Accepted architecture decision records across Rust core and Electron desktop.',
      noteCount: 3,
      recentEvents: 9,
      lastAt: isoDaysAgo(3, 13, 12),
    },
  ],
  personal: [
    {
      id: 'proj-reading-shelf',
      slug: 'reading-shelf',
      displayName: 'Reading Shelf',
      path: 'reading',
      summary: 'Book highlights, typography studies, and interface craft notes.',
      noteCount: 2,
      recentEvents: 6,
      lastAt: isoDaysAgo(2, 20, 0),
    },
  ],
};

export const FIXTURE_HEALTH: Record<string, SpaceHealth> = {
  engineering: {
    space: 'engineering',
    ghosts: [
      {
        id: 'ghost-1',
        target: 'ONNX Runtime Dynamic Loader Policy',
        refCount: 2,
        sources: [
          { id: 'n-hybrid-search', title: 'Hybrid search and mmap CSR-HNSW' },
          { id: 'n-release-checklist', title: 'v1.0 release readiness checklist' },
        ],
      },
      {
        id: 'ghost-2',
        target: 'Graph Engine Benchmarks',
        refCount: 1,
        sources: [{ id: 'n-release-checklist', title: 'v1.0 release readiness checklist' }],
      },
    ],
    staleAliases: [
      {
        id: 'alias-1',
        sourceId: 'n-pg-failover',
        sourceTitle: 'Zero-downtime PostgreSQL failover',
        targetId: 'n-backup-restore',
        targetTitle: 'Restore from snapshot backup',
        previousLabel: 'Backup recovery guide',
        via: 'note-alias',
      },
      {
        id: 'alias-2',
        sourceId: 'n-inc-proxy',
        sourceTitle: 'Stale WebSocket upgrade during proxy reload',
        targetId: 'n-networking',
        targetTitle: 'Reverse proxy and preview host routing',
        previousLabel: 'infra/caddy-routing',
        via: 'folder-alias',
      },
    ],
    orphans: [
      {
        id: 'n-orphan-bench',
        title: 'NVMe queue depth scratch notes',
        slug: 'nvme-queue-depth-scratch-notes',
        folderPath: 'notes',
        modifiedAt: isoDaysAgo(21, 10, 0),
      },
      {
        id: 'n-orphan-fonts',
        title: 'Font hinting notes on Linux HiDPI',
        slug: 'font-hinting-notes-on-linux-hidpi',
        folderPath: 'notes',
        modifiedAt: isoDaysAgo(16, 14, 30),
      },
    ],
  },
  personal: {
    space: 'personal',
    ghosts: [],
    staleAliases: [],
    orphans: [],
  },
};

export const FIXTURE_EVENTS: Record<string, readonly ActivityEvent[]> = {
  engineering: [
    {
      id: 'ev-1',
      space: 'engineering',
      noteId: 'n-release-checklist',
      title: 'v1.0 release readiness checklist',
      slug: 'v1-0-release-readiness-checklist',
      folderPath: 'notes',
      kind: 'edited',
      at: isoDaysAgo(0, 2, 15),
      day: dayString(0),
      charsAdded: 142,
      charsRemoved: 24,
      author: AUTHOR_ME,
    },
    {
      id: 'ev-2',
      space: 'engineering',
      noteId: 'n-hybrid-search',
      title: 'Hybrid search and mmap CSR-HNSW',
      slug: 'hybrid-search-and-mmap-csr-hnsw',
      folderPath: 'architecture/storage',
      kind: 'edited',
      at: isoDaysAgo(0, 1, 55),
      day: dayString(0),
      charsAdded: 86,
      charsRemoved: 12,
      author: AUTHOR_AGENT,
    },
    {
      id: 'ev-3',
      space: 'engineering',
      noteId: 'n-canon-cas',
      title: 'Canonical storage and Zstd CAS layout',
      slug: 'canonical-storage-and-zstd-cas-layout',
      folderPath: 'architecture/storage',
      kind: 'edited',
      at: isoDaysAgo(0, 1, 40),
      day: dayString(0),
      charsAdded: 215,
      charsRemoved: 48,
      author: AUTHOR_ME,
    },
    {
      id: 'ev-4',
      space: 'engineering',
      noteId: 'n-canon-cas',
      title: 'Canonical storage and Zstd CAS layout',
      slug: 'canonical-storage-and-zstd-cas-layout',
      folderPath: 'architecture/storage',
      kind: 'edited',
      at: isoDaysAgo(1, 17, 30),
      day: dayString(1),
      charsAdded: 64,
      charsRemoved: 19,
      author: AUTHOR_ELENA,
    },
    {
      id: 'ev-5',
      space: 'engineering',
      noteId: 'n-web-shell',
      title: 'Workspace shell and Unica role contract',
      slug: 'workspace-shell-and-unica-role-contract',
      folderPath: 'architecture',
      kind: 'edited',
      at: isoDaysAgo(1, 16, 10),
      day: dayString(1),
      charsAdded: 318,
      charsRemoved: 42,
      author: AUTHOR_ME,
    },
    {
      id: 'ev-6',
      space: 'engineering',
      noteId: 'n-pg-failover',
      title: 'Zero-downtime PostgreSQL failover',
      slug: 'zero-downtime-postgresql-failover',
      folderPath: 'runbooks',
      kind: 'edited',
      at: isoDaysAgo(1, 9, 25),
      day: dayString(1),
      charsAdded: 94,
      charsRemoved: 11,
      author: AUTHOR_MARCUS,
    },
    {
      id: 'ev-7',
      space: 'engineering',
      noteId: 'n-sync-protocol',
      title: 'Yrs live collaboration rooms',
      slug: 'yrs-live-collaboration-rooms',
      folderPath: 'architecture',
      kind: 'edited',
      at: isoDaysAgo(2, 18, 45),
      day: dayString(2),
      charsAdded: 175,
      charsRemoved: 30,
      author: AUTHOR_ELENA,
    },
    {
      id: 'ev-8',
      space: 'engineering',
      noteId: 'n-inc-proxy',
      title: 'Stale WebSocket upgrade during proxy reload',
      slug: 'stale-websocket-upgrade-during-proxy-reload',
      folderPath: 'incidents',
      kind: 'created',
      at: isoDaysAgo(2, 11, 20),
      day: dayString(2),
      charsAdded: 612,
      charsRemoved: 0,
      author: AUTHOR_ME,
    },
    {
      id: 'ev-9',
      space: 'engineering',
      noteId: 'n-adr-desktop',
      title: 'ADR-019 Desktop sidecar boundary',
      slug: 'adr-019-desktop-sidecar-boundary',
      folderPath: 'decisions',
      kind: 'edited',
      at: isoDaysAgo(3, 13, 12),
      day: dayString(3),
      charsAdded: 128,
      charsRemoved: 15,
      author: AUTHOR_ME,
    },
    {
      id: 'ev-10',
      space: 'engineering',
      noteId: 'n-ci-shards',
      title: 'CI shard tuning and cache eviction',
      slug: 'ci-shard-tuning-and-cache-eviction',
      folderPath: 'runbooks',
      kind: 'restored',
      at: isoDaysAgo(3, 8, 50),
      day: dayString(3),
      charsAdded: 45,
      charsRemoved: 9,
      author: AUTHOR_MARCUS,
    },
    {
      id: 'ev-11',
      space: 'engineering',
      noteId: 'n-networking',
      title: 'Reverse proxy and preview host routing',
      slug: 'reverse-proxy-and-preview-host-routing',
      folderPath: 'architecture',
      kind: 'edited',
      at: isoDaysAgo(4, 11, 5),
      day: dayString(4),
      charsAdded: 77,
      charsRemoved: 8,
      author: AUTHOR_AGENT,
    },
    {
      id: 'ev-12',
      space: 'engineering',
      noteId: 'n-backup-restore',
      title: 'Restore from snapshot backup',
      slug: 'restore-from-snapshot-backup',
      folderPath: 'runbooks',
      kind: 'edited',
      at: isoDaysAgo(5, 17, 40),
      day: dayString(5),
      charsAdded: 204,
      charsRemoved: 61,
      author: AUTHOR_ME,
    },
    {
      id: 'ev-13',
      space: 'engineering',
      noteId: 'n-adr-rustls',
      title: 'ADR-014 Pure-Rust TLS and zero C++ FFI',
      slug: 'adr-014-pure-rust-tls-and-zero-cpp-ffi',
      folderPath: 'decisions',
      kind: 'edited',
      at: isoDaysAgo(6, 9, 30),
      day: dayString(6),
      charsAdded: 53,
      charsRemoved: 4,
      author: AUTHOR_ELENA,
    },
    {
      id: 'ev-14',
      space: 'engineering',
      noteId: 'n-tls-rotation',
      title: 'Edge TLS certificate rotation',
      slug: 'edge-tls-certificate-rotation',
      folderPath: 'runbooks',
      kind: 'created',
      at: isoDaysAgo(8, 12, 0),
      day: dayString(8),
      charsAdded: 488,
      charsRemoved: 0,
      author: AUTHOR_MARCUS,
    },
    {
      id: 'ev-15',
      space: 'engineering',
      noteId: 'n-adr-postgres',
      title: 'ADR-017 Dual-dialect SQLite and PostgreSQL',
      slug: 'adr-017-dual-dialect-sqlite-and-postgresql',
      folderPath: 'decisions',
      kind: 'edited',
      at: isoDaysAgo(9, 15, 0),
      day: dayString(9),
      charsAdded: 112,
      charsRemoved: 27,
      author: AUTHOR_ME,
    },
    {
      id: 'ev-16',
      space: 'engineering',
      noteId: 'n-deprecated-draft',
      title: 'Old Node engine migration scratch',
      slug: 'old-node-engine-migration-scratch',
      folderPath: null,
      kind: 'deleted',
      at: isoDaysAgo(11, 10, 15),
      day: dayString(11),
      charsAdded: 0,
      charsRemoved: 390,
      author: AUTHOR_ME,
    },
  ],
  personal: [
    {
      id: 'pev-1',
      space: 'personal',
      noteId: 'n-pers-week',
      title: 'Weekly priorities — December W1',
      slug: 'weekly-priorities-december-w1',
      folderPath: 'journal',
      kind: 'edited',
      at: isoDaysAgo(0, 1, 10),
      day: dayString(0),
      charsAdded: 95,
      charsRemoved: 14,
      author: AUTHOR_ME,
    },
    {
      id: 'pev-2',
      space: 'personal',
      noteId: 'n-pers-design',
      title: 'Notes on calm interface contrast',
      slug: 'notes-on-calm-interface-contrast',
      folderPath: 'reading',
      kind: 'edited',
      at: isoDaysAgo(2, 20, 0),
      day: dayString(2),
      charsAdded: 184,
      charsRemoved: 22,
      author: AUTHOR_ME,
    },
    {
      id: 'pev-3',
      space: 'personal',
      noteId: 'n-pers-week',
      title: 'Weekly priorities — December W1',
      slug: 'weekly-priorities-december-w1',
      folderPath: 'journal',
      kind: 'created',
      at: isoDaysAgo(4, 9, 0),
      day: dayString(4),
      charsAdded: 240,
      charsRemoved: 0,
      author: AUTHOR_ME,
    },
    {
      id: 'pev-4',
      space: 'personal',
      noteId: 'n-pers-retro',
      title: 'November retrospective',
      slug: 'november-retrospective',
      folderPath: 'journal',
      kind: 'edited',
      at: isoDaysAgo(7, 18, 0),
      day: dayString(7),
      charsAdded: 310,
      charsRemoved: 45,
      author: AUTHOR_ME,
    },
  ],
};

/**
 * Deterministic 365-day activity series so the rolling year heatmap shows
 * organic project cadence and reacts honestly to the Everyone / Mine filter.
 */
export function buildFixtureHeatmapDays(
  space: string,
  mineOnly: boolean,
): { readonly from: string; readonly to: string; readonly days: readonly ActivityDayBucket[] } {
  const to = dayString(0);
  const from = dayString(364);
  const seedOffset = space === 'personal' ? 17 : 3;
  const buckets = new Map<string, ActivityDayBucket>();

  // Synthesize historical cadence over the rolling year (older than the explicit events window).
  for (let offset = 12; offset <= 364; offset += 1) {
    const hash = ((offset * 37 + seedOffset * 131) ^ (offset * 17)) & 0xff;
    // Higher activity density in recent months (mirrors a growing active workspace).
    const recencyBoost = offset < 75 ? 42 : offset < 160 ? 22 : 0;
    const threshold = space === 'personal' ? 205 : 172;
    if (hash + recencyBoost < threshold) {
      continue;
    }
    const rawTotal = 1 + ((hash >> 2) % (offset < 60 ? 6 : 4));
    const total = mineOnly ? Math.max(0, Math.floor(rawTotal * 0.65)) : rawTotal;
    if (total === 0) {
      continue;
    }
    const created = hash % 5 === 0 ? 1 : 0;
    const deleted = hash % 19 === 0 && total > 1 ? 1 : 0;
    const edited = Math.max(0, total - created - deleted);
    const date = dayString(offset);
    buckets.set(date, {
      date,
      total: created + edited + deleted,
      created,
      edited,
      restored: 0,
      deleted,
    });
  }

  // Fold the explicit recent revision events into their exact days so heatmap + feed agree.
  const events = FIXTURE_EVENTS[space] ?? [];
  for (const ev of events) {
    if (mineOnly && !ev.author.mine) {
      continue;
    }
    const prev = buckets.get(ev.day) ?? {
      date: ev.day,
      total: 0,
      created: 0,
      edited: 0,
      restored: 0,
      deleted: 0,
    };
    buckets.set(ev.day, {
      date: ev.day,
      total: prev.total + 1,
      created: prev.created + (ev.kind === 'created' ? 1 : 0),
      edited: prev.edited + (ev.kind === 'edited' ? 1 : 0),
      restored: prev.restored + (ev.kind === 'restored' ? 1 : 0),
      deleted: prev.deleted + (ev.kind === 'deleted' ? 1 : 0),
    });
  }

  return {
    from,
    to,
    days: Array.from(buckets.values()).sort((a, b) => a.date.localeCompare(b.date)),
  };
}
