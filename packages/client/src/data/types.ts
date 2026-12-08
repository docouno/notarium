export interface SpaceSummary {
  readonly slug: string;
  readonly name: string;
  readonly monogram: string;
  readonly description: string;
  readonly personal: boolean;
  readonly role: 'owner' | 'editor' | 'reader';
  readonly memberCount: number;
}

export interface FolderEntry {
  readonly id?: string;
  readonly path: string;
  readonly name: string;
  readonly parentPath: string;
  readonly isProject: boolean;
  readonly projectSlug?: string;
  readonly pageNoteId?: string;
  readonly noteCount: number;
}

export type NoteCoverArt = 'storage' | 'search' | 'shell' | 'failover' | 'collab';

export interface NoteViewSummary {
  readonly columns: number;
  readonly cards: number;
  readonly viewCount?: number;
}

export interface NoteSummary {
  readonly id: string;
  readonly space: string;
  readonly title: string;
  readonly slug: string;
  readonly folderPath: string;
  readonly filePath: string;
  readonly isFolderPage?: boolean;
  readonly noteType?: string;
  readonly tags: readonly string[];
  readonly fields?: Readonly<Record<string, string>>;
  readonly coverArt?: NoteCoverArt;
  readonly viewSummary?: NoteViewSummary;
  readonly createdAt: string;
  readonly modifiedAt: string;
  readonly excerpt: string;
  readonly inboundLinks: number;
  readonly outboundLinks: number;
}

export type NoteLinkRelation = 'links-to' | 'mentions' | 'depends-on' | 'supersedes';

export interface NoteLinkRef {
  readonly id: string;
  readonly title: string;
  readonly relation?: NoteLinkRelation;
  readonly ghost?: boolean;
  readonly creatable?: boolean;
}

export type NoteStorageClass = 'user' | 'folder-page' | 'agent-memory' | 'skill';

export type TrashRestoreAvailability = 'full' | 'partial' | 'opaque' | 'gap';

export interface NoteDocument extends NoteSummary {
  readonly body: readonly NoteBodyBlock[];
  readonly markdown: string;
  readonly noteClass?: NoteStorageClass;
  readonly pinnedToAgent?: boolean;
  readonly deleted?: boolean;
  readonly deletedAt?: string;
  readonly deletedBy?: ActivityAuthor | null;
  readonly deletedExternal?: boolean;
  readonly restoreAvailability?: TrashRestoreAvailability;
  readonly deletedSource?: string;
  readonly linksOut: readonly NoteLinkRef[];
  readonly backlinks: readonly NoteLinkRef[];
}

export interface ArchivedSpaceRecord {
  readonly slug: string;
  readonly name: string;
  readonly monogram: string;
  readonly description: string;
  readonly archivedAt: string;
  readonly archivedBy: ActivityAuthor | null;
  readonly noteCount: number;
}

export interface SaveNoteInput {
  readonly id?: string;
  readonly space: string;
  readonly folderPath?: string;
  readonly title: string;
  readonly slug?: string;
  readonly noteType?: string;
  readonly markdown: string;
  readonly tags: readonly string[];
  readonly fields: Readonly<Record<string, string | null>>;
  readonly createdAt?: string;
}

export type NoteBodyBlock =
  | { readonly kind: 'heading'; readonly level: 2 | 3; readonly text: string }
  | { readonly kind: 'paragraph'; readonly text: string }
  | {
      readonly kind: 'callout';
      readonly tone: 'info' | 'warning';
      readonly title: string;
      readonly text: string;
    }
  | { readonly kind: 'list'; readonly items: readonly string[] }
  | { readonly kind: 'quote'; readonly text: string; readonly attribution?: string };

export interface SpaceTree {
  readonly space: string;
  readonly folders: readonly FolderEntry[];
  readonly notes: readonly NoteSummary[];
  readonly stats: {
    readonly totalNotes: number;
    readonly weekNotes: number;
    readonly tagCount: number;
    readonly linkCount: number;
  };
}

export interface ProjectActivityRow {
  readonly id: string;
  readonly slug: string;
  readonly displayName: string;
  readonly path: string;
  readonly summary: string;
  readonly noteCount: number;
  readonly recentEvents: number;
  readonly lastAt: string;
}

export type ActivityScope = 'all' | 'mine';
export type ActivityGroupMode = 'note' | 'folder' | 'events';
export type ActivityEventKind = 'created' | 'edited' | 'restored' | 'deleted';

export interface ActivityAuthor {
  readonly id: string;
  readonly displayName: string;
  readonly mine: boolean;
  readonly agent: boolean;
}

export interface ActivityDayBucket {
  readonly date: string; // YYYY-MM-DD in local calendar
  readonly total: number;
  readonly created: number;
  readonly edited: number;
  readonly restored: number;
  readonly deleted: number;
}

export interface ActivityEvent {
  readonly id: string;
  readonly space: string;
  readonly noteId: string;
  readonly title: string;
  readonly slug: string;
  readonly folderPath: string | null;
  readonly kind: ActivityEventKind;
  readonly at: string;
  readonly day: string; // YYYY-MM-DD
  readonly charsAdded: number | null;
  readonly charsRemoved: number | null;
  readonly author: ActivityAuthor;
}

export interface SpaceActivity {
  readonly space: string;
  readonly from: string;
  readonly to: string;
  readonly hasOtherAuthors: boolean;
  readonly days: readonly ActivityDayBucket[];
  readonly events: readonly ActivityEvent[];
}

export interface GhostLink {
  readonly id: string;
  readonly target: string;
  readonly refCount: number;
  readonly sources: readonly { readonly id: string; readonly title: string }[];
}

export interface StaleAliasEdge {
  readonly id: string;
  readonly sourceId: string;
  readonly sourceTitle: string;
  readonly targetId: string;
  readonly targetTitle: string;
  readonly previousLabel: string;
  readonly via: 'note-alias' | 'folder-alias';
}

export interface OrphanNote {
  readonly id: string;
  readonly title: string;
  readonly slug: string;
  readonly folderPath: string;
  readonly modifiedAt: string;
}

export interface SpaceHealth {
  readonly space: string;
  readonly ghosts: readonly GhostLink[];
  readonly staleAliases: readonly StaleAliasEdge[];
  readonly orphans: readonly OrphanNote[];
}

export interface SearchHit {
  readonly id: string;
  readonly space: string;
  readonly title: string;
  readonly slug: string;
  readonly folderPath: string;
  readonly filePath: string;
  readonly createdAt: string;
  readonly modifiedAt: string;
  readonly noteType?: string;
  readonly snippet: string;
}

export interface RecentNoteEntry {
  readonly id: string;
  readonly space: string;
  readonly title: string;
  readonly slug: string;
  readonly folderPath: string;
  readonly filePath: string;
  readonly createdAt: string;
  readonly modifiedAt: string;
  readonly noteType?: string;
}

export interface SpaceDashboardSnapshot {
  readonly space: SpaceSummary;
  readonly tree: SpaceTree;
  readonly activity: SpaceActivity;
  readonly projects: readonly ProjectActivityRow[];
  readonly health: SpaceHealth;
}

export type ReadingSize = 's' | 'm' | 'l' | 'xl';
export type ReadingFont = 'inter' | 'system' | 'serif' | 'mono';
export type EditorMode = 'source' | 'wysiwym';
export type CodeTheme = 'frost' | 'soft' | 'github' | 'one-dark';
export type KeyboardPresetId = 'notarium' | 'vscode' | 'obsidian';

export interface UserPreferences {
  readonly readingSize: ReadingSize;
  readonly readingFont: ReadingFont;
  readonly editorMode: EditorMode;
  readonly codeTheme: CodeTheme;
  readonly keyboardPreset: KeyboardPresetId;
}

export interface UserProfile {
  readonly displayName: string;
  readonly username: string;
  readonly email: string;
  readonly admin: boolean;
  readonly aboutMarkdown: string;
}

export type TokenScope = 'read' | 'write' | 'admin';

export interface PersonalAccessToken {
  readonly id: string;
  readonly name: string;
  readonly prefix: string;
  readonly scope: TokenScope;
  readonly createdAt: string;
  readonly lastUsedAt: string | null;
  readonly expiresAt: string | null;
}

export interface ModelProviderConfig {
  readonly id: string;
  readonly name: string;
  readonly kind: 'cloud' | 'local';
  readonly configured: boolean;
  readonly enabled: boolean;
  readonly defaultModel: string;
  readonly endpoint?: string;
}

export interface TelemetrySettings {
  readonly detailedEnabled: boolean;
  readonly compactRetentionDays: 30 | 90 | 180 | 365;
  readonly detailedRetentionDays: 7 | 30 | 90;
}

export interface SpaceMember {
  readonly id: string;
  readonly name: string;
  readonly username: string;
  readonly email: string;
  readonly role: 'owner' | 'editor' | 'reader';
  readonly joinedAt: string;
  readonly isSelf?: boolean;
}

export type DeclaredFieldType = 'enum' | 'text' | 'date' | 'user';
export type FieldOptionTone = 'neutral' | 'info' | 'success' | 'warning' | 'danger';

export interface DeclaredField {
  readonly id: string;
  readonly key: string;
  readonly label: string;
  readonly type: DeclaredFieldType;
  readonly values?: readonly string[];
  readonly optionTones?: Readonly<Record<string, FieldOptionTone>>;
  readonly card?: boolean;
  readonly required: boolean;
}

export type FeedSort = 'created' | 'modified';
export type FeedViewMode = 'list' | 'grid';
export type FeedCols = 1 | 3 | 5;
export type FeedGroup = 'off' | 'day' | 'week' | 'month';

export interface TagFacetEntry {
  readonly tag: string;
  readonly label: string;
  readonly count: number;
  readonly direct: number;
}

export interface FieldFacetValue {
  readonly value: string;
  readonly count: number;
}

export interface FieldFacetEntry {
  readonly key: string;
  readonly notes: number;
  readonly values: readonly FieldFacetValue[];
}

export interface FeedQuery {
  readonly sort: FeedSort;
  readonly group: FeedGroup;
  readonly folders: readonly string[];
  readonly tags: readonly string[];
  readonly fields: Readonly<Record<string, readonly string[]>>;
  readonly favorite: boolean;
  readonly q: string;
  readonly dateFrom: string;
  readonly dateTo: string;
}

export interface FeedGroupBucket {
  readonly key: string;
  readonly items: readonly NoteSummary[];
}

export interface FeedResult {
  readonly total: number;
  readonly items: readonly NoteSummary[];
  readonly groups: readonly FeedGroupBucket[];
}

export interface FolderChildrenResult {
  readonly folders: readonly FolderEntry[];
  readonly notes: readonly NoteSummary[];
}

export interface SpaceSettingsSnapshot {
  readonly space: SpaceSummary;
  readonly aliases: readonly string[];
  readonly members: readonly SpaceMember[];
  readonly fields: readonly DeclaredField[];
  readonly projects: readonly ProjectActivityRow[];
}

export interface UserSettingsSnapshot {
  readonly preferences: UserPreferences;
  readonly profile: UserProfile;
  readonly tokens: readonly PersonalAccessToken[];
  readonly providers: readonly ModelProviderConfig[];
  readonly activeChatModel: string;
  readonly activeEmbeddingModel: string;
  readonly telemetry: TelemetrySettings;
}

export type RevisionKind = 'write' | 'external' | 'restore' | 'merge' | 'delete';
export type RevisionRestoreAvailability =
  'full' | 'partial' | 'opaque' | 'gap' | 'blocked' | 'unknown' | 'capability-unavailable';
export type RevisionContentMode = 'markdown' | 'source' | 'gap';

export interface NoteRevision {
  readonly revisionId: string;
  readonly noteId: string;
  readonly version: number;
  readonly name?: string;
  readonly kind: RevisionKind;
  readonly createdAt: string;
  readonly author: ActivityAuthor | null;
  readonly title: string;
  readonly charsAdded: number | null;
  readonly charsRemoved: number | null;
  readonly baseRevisionId: string | null;
  readonly sourceRevisionId?: string | null;
  readonly contentHash: string | null;
  readonly stateFormat: 'markdown-v2' | 'markdown-v1' | 'opaque-v1' | null;
  readonly restoreAvailability: RevisionRestoreAvailability;
  readonly unavailableReason?: string | null;
}

export interface NoteRevisionDetail extends NoteRevision {
  readonly contentMode: RevisionContentMode;
  readonly content: string;
  readonly snapshot?: string;
  readonly source?: { readonly encoding: 'utf8' | 'base64'; readonly data: string };
}

export interface NoteRevisionList {
  readonly total: number;
  readonly revisions: readonly NoteRevision[];
}

export interface LocalGraphNode {
  readonly id: string;
  readonly title: string;
  readonly folderPath: string;
  readonly hop: 0 | 1 | 2;
  readonly ghost?: boolean;
  readonly creatable?: boolean;
  readonly degree: number;
}

export interface LocalGraphEdge {
  readonly source: string;
  readonly target: string;
  readonly relation: NoteLinkRelation;
}

export interface LocalGraphSlice {
  readonly centerId: string;
  readonly depth: 1 | 2;
  readonly nodes: readonly LocalGraphNode[];
  readonly edges: readonly LocalGraphEdge[];
}

// ---------------------------------------------------------------------------
// Agents: Abilities, Context, Memory, and Activity / Sessions
// ---------------------------------------------------------------------------

export type AbilityKind = 'role' | 'skill';
export type AbilitySource = 'owned' | 'system' | 'catalog';
export type AbilityHome = 'personal' | 'space' | 'project';
export type AbilityOrigin = 'custom' | 'catalog';
export type AbilityAttachmentHealthStatus = 'ok' | 'disabled' | 'unavailable';

export interface AbilityAttachmentHealth {
  readonly skillId: string;
  readonly title: string;
  readonly status: AbilityAttachmentHealthStatus;
}

export interface AbilityRecord {
  readonly id: string;
  readonly locator: string;
  readonly kind: AbilityKind;
  readonly source: AbilitySource;
  readonly home: AbilityHome;
  readonly space?: string;
  readonly projectSlug?: string;
  readonly allProjects: boolean;
  readonly projectSlugs: readonly string[];
  readonly title: string;
  readonly description: string;
  readonly bodyMarkdown: string;
  readonly enabled: boolean;
  readonly origin: AbilityOrigin;
  readonly catalogPackageId?: string;
  readonly overridesId?: string;
  readonly attachedSkillIds: readonly string[];
  readonly updatedAt: string;
}

export interface AbilitySaveInput {
  readonly id?: string;
  readonly kind: AbilityKind;
  readonly title: string;
  readonly description: string;
  readonly bodyMarkdown: string;
  readonly home: AbilityHome;
  readonly space?: string;
  readonly projectSlug?: string;
  readonly allProjects: boolean;
  readonly projectSlugs: readonly string[];
  readonly attachedSkillIds: readonly string[];
  readonly enabled?: boolean;
}

export interface ContextPinItem {
  readonly id: string;
  readonly noteId: string;
  readonly space: string;
  readonly title: string;
  readonly slug: string;
  readonly folderPath: string;
  readonly isFolderPage?: boolean;
  readonly excerpt: string;
  readonly wordCount: number;
  readonly tokens: number;
  readonly tags: readonly string[];
  readonly trimmed?: boolean;
}

export interface ContextSetNoteEntry {
  readonly noteId: string;
  readonly space: string;
  readonly title: string;
  readonly slug: string;
  readonly folderPath: string;
  readonly tokens: number;
  readonly available: boolean;
}

export interface ContextSetItem {
  readonly id: string;
  readonly name: string;
  readonly items: readonly ContextSetNoteEntry[];
  readonly tokens: number;
  readonly loadedCount: number;
  readonly trimmed?: boolean;
}

export type ContextEntry =
  | { readonly kind: 'pin'; readonly pin: ContextPinItem }
  | { readonly kind: 'set'; readonly set: ContextSetItem };

export interface AgentMemoryNote {
  readonly id: string;
  readonly slug: string;
  readonly scope: string;
  readonly space: string;
  readonly category: string;
  readonly title: string;
  readonly summary: string;
  readonly bodyMarkdown: string;
  readonly tokens: number;
  readonly muted: boolean;
  readonly trimmed?: boolean;
  readonly recordedBy: string;
  readonly updatedAt: string;
}

export interface ContextLayerSnapshot {
  readonly id: 'role' | 'project' | 'personal';
  readonly label: string;
  readonly roleId?: string;
  readonly roleDisabled?: boolean;
  readonly tokens: number;
  readonly trimmedTokens: number;
  readonly entries: readonly ContextEntry[];
  readonly memories: readonly AgentMemoryNote[];
  readonly editable: boolean;
}

export interface ContextScopeSnapshot {
  readonly scope: string;
  readonly space: string;
  readonly projectName?: string;
  readonly budgetTokens: number;
  readonly loadedTokens: number;
  readonly trimmedTokens: number;
  readonly effectiveRole: AbilityRecord | null;
  readonly availableRoles: readonly {
    readonly group: 'project' | 'space' | 'personal';
    readonly role: AbilityRecord;
  }[];
  readonly layers: readonly ContextLayerSnapshot[];
  readonly autoSummary?: {
    readonly notes: number;
    readonly folders: number;
  };
}

export type AgentSessionStatus = 'active' | 'recent' | 'archived';

export interface AgentSessionRecord {
  readonly id: string;
  readonly name: string;
  readonly status: AgentSessionStatus;
  readonly automatic?: boolean;
  readonly forkedFromId?: string;
  readonly forkedFromName?: string;
  readonly agentName: string;
  readonly space: string;
  readonly projectSlug?: string;
  readonly startedAt: string;
  readonly updatedAt: string;
  readonly callCount: number;
  readonly readCount: number;
  readonly writeCount: number;
  readonly errorCount: number;
}

export type AgentEventKind = 'call' | 'audit' | 'write';
export type AgentEventOutcome = 'success' | 'error';

export interface AgentAuditHit {
  readonly noteId: string;
  readonly title: string;
  readonly isMemory?: boolean;
  readonly score: number;
}

export interface AgentActivityEvent {
  readonly id: string;
  readonly kind: AgentEventKind;
  readonly sessionId: string | null;
  readonly timestamp: string;
  readonly agentName: string;
  readonly outcome: AgentEventOutcome;
  readonly tool?: string;
  readonly category?: 'read' | 'mutation' | 'control';
  readonly target?: string;
  readonly durationMs?: number;
  readonly transport?: 'mcp' | 'in-process';
  readonly argsJson?: string;
  readonly resultJson?: string;
  readonly errorMessage?: string;
  readonly auditKind?: 'search' | 'recall' | 'open';
  readonly query?: string;
  readonly hits?: readonly AgentAuditHit[];
  readonly writeAction?: 'wrote' | 'deleted' | 'restored' | 'changed';
  readonly noteId?: string;
  readonly noteTitle?: string;
  readonly isMemory?: boolean;
  readonly space?: string;
  readonly projectSlug?: string;
}

export interface AgentDiagnosticsSnapshot {
  readonly recurringProblems: readonly {
    readonly id: string;
    readonly tool: string;
    readonly summary: string;
    readonly count: number;
  }[];
  readonly blindSpots: readonly {
    readonly id: string;
    readonly tool: string;
    readonly query: string;
    readonly misses: number;
  }[];
  readonly frequentQueries: readonly {
    readonly id: string;
    readonly tool: string;
    readonly query: string;
    readonly count: number;
  }[];
}
