import { createContext, use } from 'react';
import type {
  AbilityAttachmentHealth,
  AbilityHome,
  AbilityKind,
  AbilityRecord,
  AbilitySaveInput,
  ActivityScope,
  AgentActivityEvent,
  AgentDiagnosticsSnapshot,
  AgentMemoryNote,
  AgentSessionRecord,
  ArchivedSpaceRecord,
  ContextScopeSnapshot,
  DeclaredField,
  FeedQuery,
  FeedResult,
  FieldFacetEntry,
  FolderChildrenResult,
  FolderEntry,
  LocalGraphSlice,
  NoteDocument,
  NoteRevisionDetail,
  NoteRevisionList,
  PersonalAccessToken,
  RecentNoteEntry,
  SaveNoteInput,
  SearchHit,
  SpaceActivity,
  SpaceDashboardSnapshot,
  SpaceMember,
  SpaceSettingsSnapshot,
  SpaceSummary,
  SpaceTree,
  TagFacetEntry,
  TelemetrySettings,
  TokenScope,
  UserPreferences,
  UserProfile,
  UserSettingsSnapshot,
} from './types.js';

/**
 * Transport-independent data port for the Notarium client.
 * Local fixtures implement this interface during UI iteration; the live Rust
 * API adapter replaces only this boundary in a later task.
 */
export interface WorkspaceDataPort {
  readonly sourceKind: 'fixture' | 'api';
  /** Reference epoch in milliseconds for relative timestamps (live clock in API, deterministic anchor in fixtures). */
  nowMs(): number;
  listSpaces(): readonly SpaceSummary[];
  getSpace(slug: string): SpaceSummary | null;
  getSpaceTree(space: string): SpaceTree | null;
  getDashboard(space: string): SpaceDashboardSnapshot | null;
  getActivity(space: string, scope: ActivityScope): SpaceActivity | null;
  getNote(id: string): NoteDocument | null;
  searchNotes(space: string, query: string): readonly SearchHit[];
  getRecentNotes(space: string): readonly RecentNoteEntry[];
  recordNoteVisit(note: RecentNoteEntry): void;
  getFavoriteIds(space: string): ReadonlySet<string>;
  toggleFavorite(space: string, noteId: string): boolean;

  // Note Reader, Inspector & Revision History
  getNoteRevisions(
    noteId: string,
    opts?: { readonly offset?: number; readonly limit?: number },
  ): NoteRevisionList;
  getNoteRevisionDetail(noteId: string, revisionId: string): NoteRevisionDetail | null;
  restoreNoteRevision(noteId: string, revisionId: string): NoteDocument | null;
  getNoteLocalGraph(noteId: string, depth: 1 | 2): LocalGraphSlice | null;
  moveNoteToFolder(noteId: string, folderPath: string): NoteDocument | null;
  updateNoteField(noteId: string, key: string, value: string | null): NoteDocument | null;
  updateNoteTags(noteId: string, tags: readonly string[]): NoteDocument | null;
  toggleNoteAgentPin(noteId: string): boolean;
  createNoteFromGhost(
    space: string,
    targetTitle: string,
    sourceNoteId?: string,
  ): NoteDocument | null;
  trashNote(noteId: string): NoteDocument | null;
  restoreDeletedNote(noteId: string): NoteDocument | null;
  purgeNote(noteId: string): boolean;
  saveNote(input: SaveNoteInput): NoteDocument;
  listTrashedNotes(space: string): readonly NoteDocument[];
  listArchivedSpaces(): readonly ArchivedSpaceRecord[];
  restoreArchivedSpace(slug: string): SpaceSummary | null;
  purgeArchivedSpace(slug: string): boolean;

  // Files Feed & Folder Page
  getFolderById(id: string): { readonly space: string; readonly folder: FolderEntry } | null;
  moveFolder(space: string, id: string, parentId: string | null): FolderEntry | null;
  getFolderChildren(space: string, folderPath: string): FolderChildrenResult;
  saveFolderPage(
    space: string,
    folderPath: string,
    input: { readonly title: string; readonly summary: string },
  ): NoteDocument | null;
  getSpaceTags(space: string): readonly TagFacetEntry[];
  getSpaceFieldFacets(space: string): readonly FieldFacetEntry[];
  queryFeed(space: string, query: FeedQuery): FeedResult;

  // User Settings
  getUserSettings(): UserSettingsSnapshot;
  updatePreferences(patch: Partial<UserPreferences>): UserPreferences;
  updateProfile(patch: Partial<UserProfile>): UserProfile;
  createToken(input: {
    readonly name: string;
    readonly scope: TokenScope;
    readonly expiresInDays: number | null;
  }): { readonly token: PersonalAccessToken; readonly secret: string };
  revokeToken(id: string): void;
  toggleProvider(id: string, enabled: boolean): void;
  configureProviderKey(id: string, endpoint?: string): void;
  updateActiveModels(patch: {
    readonly chatModel?: string;
    readonly embeddingModel?: string;
  }): void;
  updateTelemetry(patch: Partial<TelemetrySettings>): TelemetrySettings;

  // Space Management
  getSpaceSettings(space: string): SpaceSettingsSnapshot | null;
  updateSpaceIdentity(
    space: string,
    patch: { readonly name?: string; readonly description?: string; readonly slug?: string },
  ): SpaceSummary | null;
  updateMemberRole(space: string, memberId: string, role: SpaceMember['role']): void;
  inviteMember(
    space: string,
    input: { readonly name: string; readonly email: string; readonly role: SpaceMember['role'] },
  ): void;
  removeMember(space: string, memberId: string): void;
  addDeclaredField(space: string, field: Omit<DeclaredField, 'id'>): void;
  removeDeclaredField(space: string, fieldId: string): void;
  unmarkProject(space: string, projectId: string): void;

  // Agents: Abilities, Context, Memory & Activity
  listAbilities(kind?: AbilityKind): readonly AbilityRecord[];
  getAbility(
    kind: AbilityKind,
    source: AbilityRecord['source'],
    locator: string,
  ): AbilityRecord | null;
  getAbilityAttachmentHealth(ability: AbilityRecord): readonly AbilityAttachmentHealth[];
  toggleAbilityEnabled(id: string): AbilityRecord | null;
  saveAbility(input: AbilitySaveInput): AbilityRecord;
  installCatalogAbility(input: {
    readonly packageId: string;
    readonly home: AbilityHome;
    readonly space?: string;
    readonly projectSlug?: string;
    readonly allProjects: boolean;
    readonly projectSlugs: readonly string[];
  }): AbilityRecord | null;
  deleteAbility(id: string): boolean;

  getContextScope(space: string, scope: string, roleId?: string | null): ContextScopeSnapshot;
  pinNoteToContext(layerKey: string, noteId: string): boolean;
  unpinFromContext(layerKey: string, entryKind: 'pin' | 'set', entryId: string): boolean;
  createContextSet(layerKey: string, name: string, noteIds: readonly string[]): string | null;
  addNotesToContextSet(layerKey: string, setId: string, noteIds: readonly string[]): boolean;
  removeNoteFromContextSet(layerKey: string, setId: string, noteId: string): boolean;
  deleteContextSet(layerKey: string, setId: string): boolean;
  reorderContextEntry(
    layerKey: string,
    id: string,
    beforeId: string | null,
    setId?: string,
  ): { readonly position: number; readonly total: number } | null;

  listMemoryNotes(space?: string): readonly AgentMemoryNote[];
  getMemoryNote(id: string): AgentMemoryNote | null;
  toggleMemoryMuted(id: string): AgentMemoryNote | null;
  saveMemoryNote(
    id: string,
    patch: { readonly title: string; readonly summary: string; readonly bodyMarkdown: string },
  ): AgentMemoryNote | null;

  listAgentSessions(): readonly AgentSessionRecord[];
  getAgentSession(id: string): AgentSessionRecord | null;
  listAgentEvents(sessionId?: string | null): readonly AgentActivityEvent[];
  getAgentDiagnostics(): AgentDiagnosticsSnapshot;
  deleteAgentSession(id: string): boolean;

  subscribe(listener: () => void): () => void;
}

export const DataPortContext = createContext<WorkspaceDataPort | null>(null);

export function useDataPort(): WorkspaceDataPort {
  const port = use(DataPortContext);
  if (!port) {
    throw new Error('useDataPort must be used inside DataPortProvider.');
  }
  return port;
}
