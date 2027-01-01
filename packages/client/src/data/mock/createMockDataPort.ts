import {
  isStandaloneWorkspaceViewMarkdown,
  parseNotaBlock,
} from '../../features/views/parseNotaBlock.js';
import type { WorkspaceDataPort } from '../ports.js';
import { getOwnString, isSafeFieldKey } from '../safeRecord.js';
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
  ContextEntry,
  ContextLayerSnapshot,
  ContextPinItem,
  ContextScopeSnapshot,
  ContextSetItem,
  DeclaredField,
  FeedGroupBucket,
  FeedQuery,
  FeedResult,
  FieldFacetEntry,
  FolderChildrenResult,
  FolderEntry,
  LocalGraphEdge,
  LocalGraphNode,
  LocalGraphSlice,
  ModelProviderConfig,
  NoteDocument,
  NoteLinkRelation,
  NoteRevisionDetail,
  NoteRevisionList,
  PersonalAccessToken,
  ProjectActivityRow,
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
} from '../types.js';
import {
  INITIAL_ABILITIES,
  INITIAL_AGENT_EVENTS,
  INITIAL_AGENT_SESSIONS,
  INITIAL_CONTEXT_PINS,
  INITIAL_MEMORY_NOTES,
} from './agentsFixture.js';
import {
  createFallbackRevisions,
  getNoteMarkdown,
  INITIAL_REVISION_DETAILS,
  NOTE_LINK_ENRICHMENTS,
  NOTE_MARKDOWN_OVERRIDES,
} from './readerFixture.js';
import {
  INITIAL_DECLARED_FIELDS,
  INITIAL_PROVIDERS,
  INITIAL_SPACE_ALIASES,
  INITIAL_SPACE_MEMBERS,
  INITIAL_TELEMETRY,
  INITIAL_TOKENS,
  INITIAL_USER_PREFERENCES,
  INITIAL_USER_PROFILE,
} from './settingsFixture.js';
import {
  buildFixtureHeatmapDays,
  FIXTURE_EVENTS,
  FIXTURE_FOLDERS,
  FIXTURE_HEALTH,
  FIXTURE_NOTES,
  FIXTURE_NOW_MS,
  FIXTURE_PROJECTS,
  FIXTURE_SPACES,
} from './studioFixture.js';
import { INITIAL_ARCHIVED_SPACES, INITIAL_TRASHED_NOTES } from './trashFixture.js';

const MAX_RECENTS = 12;

function toRecent(note: NoteDocument): RecentNoteEntry {
  return {
    id: note.id,
    space: note.space,
    title: note.title,
    slug: note.slug,
    folderPath: note.folderPath,
    filePath: note.filePath,
    createdAt: note.createdAt,
    modifiedAt: note.modifiedAt,
    ...(note.noteType ? { noteType: note.noteType } : {}),
  };
}

export function createMockDataPort(): WorkspaceDataPort {
  const listeners = new Set<() => void>();
  const recentBySpace = new Map<string, RecentNoteEntry[]>();
  const favoritesBySpace = new Map<string, Set<string>>([
    ['engineering', new Set(['n-canon-cas', 'n-web-shell', 'n-pg-failover'])],
    ['personal', new Set(['n-pers-week'])],
  ]);

  const aliasesBySpace = new Map<string, string[]>(
    Object.entries(INITIAL_SPACE_ALIASES).map(([k, v]) => [k, [...v]]),
  );
  const membersBySpace = new Map<string, SpaceMember[]>(
    Object.entries(INITIAL_SPACE_MEMBERS).map(([k, v]) => [k, [...v]]),
  );
  let spaces: SpaceSummary[] = FIXTURE_SPACES.map((space) => {
    const members = membersBySpace.get(space.slug);
    return members ? { ...space, memberCount: members.length } : { ...space };
  });
  const fieldsBySpace = new Map<string, DeclaredField[]>(
    Object.entries(INITIAL_DECLARED_FIELDS).map(([k, v]) => [k, [...v]]),
  );
  const projectsBySpace = new Map<string, ProjectActivityRow[]>(
    Object.entries(FIXTURE_PROJECTS).map(([k, v]) => [k, [...v]]),
  );

  let preferences: UserPreferences = { ...INITIAL_USER_PREFERENCES };
  let profile: UserProfile = { ...INITIAL_USER_PROFILE };
  let tokens: PersonalAccessToken[] = [...INITIAL_TOKENS];
  let providers: ModelProviderConfig[] = [...INITIAL_PROVIDERS];
  let activeChatModel = 'claude-sonnet-4-5';
  let activeEmbeddingModel = 'bge-small-en-v1.5-int8';
  let telemetry: TelemetrySettings = { ...INITIAL_TELEMETRY };
  let nextIdCounter = 1;

  const notify = (): void => {
    for (const listener of listeners) {
      listener();
    }
  };

  const foldersBySpace = new Map<string, FolderEntry[]>(
    Object.entries(FIXTURE_FOLDERS).map(([k, v]) => [k, v.map((folder) => ({ ...folder }))]),
  );
  let notesList: NoteDocument[] = [
    ...FIXTURE_NOTES.map((note) => {
      const markdown = NOTE_MARKDOWN_OVERRIDES[note.id] ?? getNoteMarkdown(note);
      const enrichment = NOTE_LINK_ENRICHMENTS[note.id];
      const linksOut = enrichment?.linksOut ?? note.linksOut;
      const backlinks = enrichment?.backlinks ?? note.backlinks;
      return {
        ...note,
        noteClass: note.noteClass ?? (note.isFolderPage ? 'folder-page' : 'user'),
        markdown,
        ...(enrichment?.pinnedToAgent !== undefined
          ? { pinnedToAgent: enrichment.pinnedToAgent }
          : {}),
        linksOut,
        backlinks,
        outboundLinks: linksOut.length,
        inboundLinks: backlinks.length,
      };
    }),
    ...INITIAL_TRASHED_NOTES.map((note) => ({ ...note })),
  ];
  let archivedSpaces: ArchivedSpaceRecord[] = INITIAL_ARCHIVED_SPACES.map((s) => ({ ...s }));
  const noteMap = new Map<string, NoteDocument>(notesList.map((n) => [n.id, n]));
  const revisionsByNote = new Map<string, NoteRevisionDetail[]>();
  for (const note of notesList) {
    const preset = INITIAL_REVISION_DETAILS[note.id];
    revisionsByNote.set(note.id, preset ? [...preset] : [...createFallbackRevisions(note)]);
  }

  function replaceNote(updated: NoteDocument): void {
    noteMap.set(updated.id, updated);
    notesList = notesList.map((entry) => (entry.id === updated.id ? updated : entry));
  }

  function getSpace(slug: string): SpaceSummary | null {
    return spaces.find((s) => s.slug === slug) ?? null;
  }

  function countFolderNotes(space: string, folderPath: string): number {
    const prefix = `${folderPath}/`;
    let count = 0;
    for (const n of notesList) {
      if (
        n.space === space &&
        !n.isFolderPage &&
        !n.deleted &&
        (n.folderPath === folderPath || n.folderPath.startsWith(prefix))
      ) {
        count += 1;
      }
    }
    return count;
  }

  function getSpaceTree(space: string): SpaceTree | null {
    if (!getSpace(space)) {
      return null;
    }
    const rawFolders = foldersBySpace.get(space) ?? [];
    const notes = notesList.filter((n) => n.space === space && !n.isFolderPage && !n.deleted);
    const folders = rawFolders.map((folder) => ({
      ...folder,
      noteCount: countFolderNotes(space, folder.path),
    }));
    const uniqueTags = new Set<string>();
    let linkCount = 0;
    for (const n of notes) {
      for (const tag of n.tags) {
        uniqueTags.add(tag);
      }
      linkCount += n.outboundLinks;
    }
    const events = FIXTURE_EVENTS[space] ?? [];
    const weekNoteIds = new Set(events.slice(0, 13).map((e) => e.noteId));
    return {
      space,
      folders,
      notes,
      stats: {
        totalNotes: notes.length,
        weekNotes: weekNoteIds.size,
        tagCount: uniqueTags.size,
        linkCount,
      },
    };
  }

  function getActivity(space: string, scope: ActivityScope): SpaceActivity | null {
    if (!getSpace(space)) {
      return null;
    }
    const allEvents = FIXTURE_EVENTS[space] ?? [];
    const hasOtherAuthors = allEvents.some((ev) => !ev.author.mine);
    const mineOnly = scope === 'mine' && hasOtherAuthors;
    const events = mineOnly ? allEvents.filter((ev) => ev.author.mine) : allEvents;
    const { from, to, days } = buildFixtureHeatmapDays(space, mineOnly);
    return {
      space,
      from,
      to,
      hasOtherAuthors,
      days,
      events,
    };
  }

  function projectRows(space: string): readonly ProjectActivityRow[] {
    return (projectsBySpace.get(space) ?? []).map((project) => ({
      ...project,
      noteCount: countFolderNotes(space, project.path),
    }));
  }

  function getDashboard(space: string): SpaceDashboardSnapshot | null {
    const meta = getSpace(space);
    const tree = getSpaceTree(space);
    const activity = getActivity(space, 'all');
    if (!meta || !tree || !activity) {
      return null;
    }
    return {
      space: meta,
      tree,
      activity,
      projects: projectRows(space),
      health: FIXTURE_HEALTH[space] ?? { space, ghosts: [], staleAliases: [], orphans: [] },
    };
  }

  function searchNotes(space: string, query: string): readonly SearchHit[] {
    const trimmed = query.trim().toLowerCase();
    if (!trimmed) {
      return [];
    }
    const terms = trimmed.split(/\s+/).filter(Boolean);
    const notes = notesList.filter((n) => n.space === space && !n.deleted);

    const scored: Array<{ score: number; hit: SearchHit }> = [];
    for (const note of notes) {
      const titleLower = note.title.toLowerCase();
      const pathLower = note.filePath.toLowerCase();
      const excerptLower = note.excerpt.toLowerCase();
      const tagsLower = note.tags.join(' ').toLowerCase();
      const bodyText = getNoteMarkdown(note).toLowerCase();

      const haystack = `${titleLower} ${pathLower} ${tagsLower} ${excerptLower} ${bodyText}`;
      if (!terms.every((t) => haystack.includes(t))) {
        continue;
      }

      let score = 0;
      for (const term of terms) {
        if (titleLower.startsWith(term)) {
          score += 50;
        } else if (titleLower.includes(term)) {
          score += 30;
        }
        if (pathLower.includes(term)) {
          score += 12;
        }
        if (tagsLower.includes(term)) {
          score += 10;
        }
        if (excerptLower.includes(term) || bodyText.includes(term)) {
          score += 6;
        }
      }

      scored.push({
        score,
        hit: {
          id: note.id,
          space: note.space,
          title: note.title,
          slug: note.slug,
          folderPath: note.folderPath,
          filePath: note.filePath,
          createdAt: note.createdAt,
          modifiedAt: note.modifiedAt,
          ...(note.noteType ? { noteType: note.noteType } : {}),
          snippet: note.excerpt,
        },
      });
    }

    scored.sort((a, b) => b.score - a.score || b.hit.modifiedAt.localeCompare(a.hit.modifiedAt));
    return scored.map((entry) => entry.hit);
  }

  function getRecentNotes(space: string): readonly RecentNoteEntry[] {
    const mru = (recentBySpace.get(space) ?? []).filter((item) => {
      const live = noteMap.get(item.id);
      return live !== undefined && !live.deleted;
    });
    const seen = new Set(mru.map((item) => item.id));
    const backfill = notesList
      .filter((n) => n.space === space && !n.isFolderPage && !n.deleted && !seen.has(n.id))
      .sort((a, b) => b.modifiedAt.localeCompare(a.modifiedAt))
      .map(toRecent);
    return [...mru, ...backfill].slice(0, MAX_RECENTS);
  }

  function recordNoteVisit(entry: RecentNoteEntry): void {
    const current = recentBySpace.get(entry.space) ?? [];
    const next = [entry, ...current.filter((item) => item.id !== entry.id)].slice(0, MAX_RECENTS);
    recentBySpace.set(entry.space, next);
    notify();
  }

  function getFavoriteIds(space: string): ReadonlySet<string> {
    return favoritesBySpace.get(space) ?? new Set<string>();
  }

  function toggleFavorite(space: string, noteId: string): boolean {
    const next = new Set(favoritesBySpace.get(space) ?? []);
    const added = !next.has(noteId);
    if (added) {
      next.add(noteId);
    } else {
      next.delete(noteId);
    }
    favoritesBySpace.set(space, next);
    notify();
    return added;
  }

  function getUserSettings(): UserSettingsSnapshot {
    return {
      preferences,
      profile,
      tokens,
      providers,
      activeChatModel,
      activeEmbeddingModel,
      telemetry,
    };
  }

  function updatePreferences(patch: Partial<UserPreferences>): UserPreferences {
    preferences = { ...preferences, ...patch };
    notify();
    return preferences;
  }

  function updateProfile(patch: Partial<UserProfile>): UserProfile {
    profile = { ...profile, ...patch };
    notify();
    return profile;
  }

  function createToken(input: {
    readonly name: string;
    readonly scope: TokenScope;
    readonly expiresInDays: number | null;
  }): { readonly token: PersonalAccessToken; readonly secret: string } {
    const suffix = String(nextIdCounter++).padStart(4, '0');
    const prefix = `ntrm_${suffix}`;
    const createdAt = new Date(FIXTURE_NOW_MS).toISOString();
    const expiresAt =
      input.expiresInDays !== null
        ? new Date(FIXTURE_NOW_MS + input.expiresInDays * 24 * 60 * 60 * 1000).toISOString()
        : null;
    const token: PersonalAccessToken = {
      id: `pat-${suffix}`,
      name: input.name.trim(),
      prefix,
      scope: input.scope,
      createdAt,
      lastUsedAt: null,
      expiresAt,
    };
    tokens = [token, ...tokens];
    notify();
    return { token, secret: `${prefix}_fixture_demo_secret_${suffix}` };
  }

  function revokeToken(id: string): void {
    tokens = tokens.filter((t) => t.id !== id);
    notify();
  }

  function toggleProvider(id: string, enabled: boolean): void {
    providers = providers.map((p) => (p.id === id ? { ...p, enabled } : p));
    notify();
  }

  function configureProviderKey(id: string, endpoint?: string): void {
    providers = providers.map((p) =>
      p.id === id
        ? {
            ...p,
            configured: true,
            enabled: true,
            ...(endpoint ? { endpoint } : {}),
          }
        : p,
    );
    notify();
  }

  function updateActiveModels(patch: {
    readonly chatModel?: string;
    readonly embeddingModel?: string;
  }): void {
    if (patch.chatModel) {
      activeChatModel = patch.chatModel;
    }
    if (patch.embeddingModel) {
      activeEmbeddingModel = patch.embeddingModel;
    }
    notify();
  }

  function updateTelemetry(patch: Partial<TelemetrySettings>): TelemetrySettings {
    telemetry = { ...telemetry, ...patch };
    notify();
    return telemetry;
  }

  function getSpaceSettings(space: string): SpaceSettingsSnapshot | null {
    const meta = getSpace(space);
    if (!meta) {
      return null;
    }
    return {
      space: meta,
      aliases: aliasesBySpace.get(space) ?? [],
      members: membersBySpace.get(space) ?? [],
      fields: fieldsBySpace.get(space) ?? [],
      projects: projectRows(space),
    };
  }

  function updateSpaceIdentity(
    space: string,
    patch: { readonly name?: string; readonly description?: string; readonly slug?: string },
  ): SpaceSummary | null {
    const current = getSpace(space);
    if (!current) {
      return null;
    }
    const nextName = patch.name?.trim() || current.name;
    const nextDescription = patch.description?.trim() ?? current.description;
    const updated: SpaceSummary = {
      ...current,
      name: nextName,
      description: nextDescription,
    };
    spaces = spaces.map((s) => (s.slug === space ? updated : s));
    notify();
    return updated;
  }

  function updateMemberRole(space: string, memberId: string, role: SpaceMember['role']): void {
    const current = membersBySpace.get(space) ?? [];
    membersBySpace.set(
      space,
      current.map((m) => (m.id === memberId ? { ...m, role } : m)),
    );
    notify();
  }

  function inviteMember(
    space: string,
    input: { readonly name: string; readonly email: string; readonly role: SpaceMember['role'] },
  ): void {
    const current = membersBySpace.get(space) ?? [];
    const id = `mem-${nextIdCounter++}`;
    const handle = input.email.split('@')[0]?.replace(/[^a-z0-9_-]/gi, '') || 'member';
    const next: SpaceMember = {
      id,
      name: input.name.trim() || handle,
      username: handle.toLowerCase(),
      email: input.email.trim(),
      role: input.role,
      joinedAt: new Date(FIXTURE_NOW_MS).toISOString(),
    };
    membersBySpace.set(space, [...current, next]);
    spaces = spaces.map((s) => (s.slug === space ? { ...s, memberCount: current.length + 1 } : s));
    notify();
  }

  function removeMember(space: string, memberId: string): void {
    const current = membersBySpace.get(space) ?? [];
    const next = current.filter((m) => m.id !== memberId);
    membersBySpace.set(space, next);
    spaces = spaces.map((s) => (s.slug === space ? { ...s, memberCount: next.length } : s));
    notify();
  }

  function addDeclaredField(space: string, field: Omit<DeclaredField, 'id'>): void {
    if (!isSafeFieldKey(field.key)) {
      return;
    }
    const current = fieldsBySpace.get(space) ?? [];
    const next: DeclaredField = { ...field, id: `fld-${nextIdCounter++}` };
    fieldsBySpace.set(space, [...current, next]);
    notify();
  }

  function removeDeclaredField(space: string, fieldId: string): void {
    const current = fieldsBySpace.get(space) ?? [];
    fieldsBySpace.set(
      space,
      current.filter((f) => f.id !== fieldId),
    );
    notify();
  }

  function unmarkProject(space: string, projectId: string): void {
    const current = projectsBySpace.get(space) ?? [];
    projectsBySpace.set(
      space,
      current.filter((p) => p.id !== projectId),
    );
    notify();
  }

  function getFolderById(
    id: string,
  ): { readonly space: string; readonly folder: FolderEntry } | null {
    for (const [spaceSlug, folders] of foldersBySpace.entries()) {
      const folder = folders.find((entry) => entry.id === id);
      if (folder) {
        return { space: spaceSlug, folder };
      }
    }
    return null;
  }

  function getFolderChildren(space: string, folderPath: string): FolderChildrenResult {
    const clean = folderPath.replace(/^\/+|\/+$/g, '');
    const folders = (foldersBySpace.get(space) ?? [])
      .filter((folder) => folder.parentPath === clean)
      .map((folder) => ({ ...folder, noteCount: countFolderNotes(space, folder.path) }))
      .sort((a, b) => a.name.localeCompare(b.name));
    const notes = notesList
      .filter(
        (note) =>
          note.space === space && !note.isFolderPage && !note.deleted && note.folderPath === clean,
      )
      .sort((a, b) => a.title.localeCompare(b.title));
    return { folders, notes };
  }

  function saveFolderPage(
    space: string,
    folderPath: string,
    input: { readonly title: string; readonly summary: string },
  ): NoteDocument | null {
    const clean = folderPath.replace(/^\/+|\/+$/g, '');
    const folders = foldersBySpace.get(space);
    if (!folders || !clean) {
      return null;
    }
    const targetIndex = folders.findIndex((folder) => folder.path === clean);
    if (targetIndex < 0) {
      return null;
    }
    const target = folders[targetIndex];
    if (!target) {
      return null;
    }
    const existing = target.pageNoteId ? noteMap.get(target.pageNoteId) : undefined;
    const title = input.title.trim() || target.name;
    const summaryText = input.summary.trim();
    const paragraphs = summaryText
      .split(/\n{2,}/)
      .map((part) => part.trim())
      .filter(Boolean);
    const nowIso = new Date(FIXTURE_NOW_MS).toISOString();

    if (existing) {
      const updated: NoteDocument = {
        ...existing,
        title,
        modifiedAt: nowIso,
        excerpt: paragraphs[0] ?? existing.excerpt,
        markdown: summaryText || existing.markdown,
        body:
          paragraphs.length > 0
            ? paragraphs.map((text) => ({ kind: 'paragraph' as const, text }))
            : existing.body,
      };
      noteMap.set(updated.id, updated);
      notesList = notesList.map((entry) => (entry.id === updated.id ? updated : entry));
      notify();
      return updated;
    }

    const suffix = String(nextIdCounter++);
    const pageNoteId = `n-folder-${suffix}`;
    const created: NoteDocument = {
      id: pageNoteId,
      space,
      title,
      slug: target.name.toLowerCase().replace(/[^a-z0-9]+/g, '-') || 'folder',
      folderPath: clean,
      filePath: `${clean}/index.md`,
      isFolderPage: true,
      noteType: 'note',
      tags: [],
      createdAt: nowIso,
      modifiedAt: nowIso,
      excerpt: paragraphs[0] ?? title,
      inboundLinks: 0,
      outboundLinks: 0,
      markdown: summaryText || title,
      body:
        paragraphs.length > 0
          ? paragraphs.map((text) => ({ kind: 'paragraph' as const, text }))
          : [{ kind: 'paragraph', text: title }],
      linksOut: [],
      backlinks: [],
    };
    const nextFolders = folders.map((entry, idx) =>
      idx === targetIndex ? { ...entry, pageNoteId } : entry,
    );
    foldersBySpace.set(space, nextFolders);
    noteMap.set(created.id, created);
    notesList = [created, ...notesList];
    notify();
    return created;
  }

  function getSpaceTags(space: string): readonly TagFacetEntry[] {
    const notes = notesList.filter(
      (note) => note.space === space && !note.isFolderPage && !note.deleted,
    );
    const directCounts = new Map<string, number>();
    const totalSets = new Map<string, Set<string>>();
    const labels = new Map<string, string>();

    for (const note of notes) {
      for (const rawTag of note.tags) {
        const folded = rawTag.trim().toLowerCase();
        if (!folded) {
          continue;
        }
        directCounts.set(folded, (directCounts.get(folded) ?? 0) + 1);
        const parts = folded.split('/');
        let acc = '';
        for (const segment of parts) {
          acc = acc ? `${acc}/${segment}` : segment;
          let set = totalSets.get(acc);
          if (!set) {
            set = new Set<string>();
            totalSets.set(acc, set);
          }
          set.add(note.id);
          if (!labels.has(acc)) {
            labels.set(acc, segment);
          }
        }
      }
    }

    return [...totalSets.entries()]
      .map(([tag, set]) => ({
        tag,
        label: labels.get(tag) ?? tag,
        count: set.size,
        direct: directCounts.get(tag) ?? 0,
      }))
      .sort((a, b) => a.tag.localeCompare(b.tag));
  }

  function getSpaceFieldFacets(space: string): readonly FieldFacetEntry[] {
    const notes = notesList.filter(
      (note) => note.space === space && !note.isFolderPage && !note.deleted,
    );
    const declarations = fieldsBySpace.get(space) ?? [];
    const out: FieldFacetEntry[] = [];

    for (const declaration of declarations) {
      const counts = new Map<string, number>();
      let noteCount = 0;
      for (const note of notes) {
        const value = getOwnString(note.fields, declaration.key);
        if (!value) {
          continue;
        }
        noteCount += 1;
        counts.set(value, (counts.get(value) ?? 0) + 1);
      }

      const orderedValues: Array<{ readonly value: string; readonly count: number }> = [];
      const seen = new Set<string>();
      if (declaration.values) {
        for (const option of declaration.values) {
          seen.add(option);
          orderedValues.push({ value: option, count: counts.get(option) ?? 0 });
        }
      }
      const extras = [...counts.entries()]
        .filter(([value]) => !seen.has(value))
        .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
        .map(([value, count]) => ({ value, count }));

      const values = [...orderedValues, ...extras].filter(
        (entry) => entry.count > 0 || declaration.values,
      );
      if (values.length > 0 || noteCount > 0) {
        out.push({ key: declaration.key, notes: noteCount, values });
      }
    }

    return out;
  }

  function isoWeekKey(dayIso: string): string {
    const ts = Date.parse(`${dayIso}T00:00:00Z`);
    if (Number.isNaN(ts)) {
      return '';
    }
    const date = new Date(ts);
    const dayNum = date.getUTCDay() || 7;
    date.setUTCDate(date.getUTCDate() + 4 - dayNum);
    const yearStart = new Date(Date.UTC(date.getUTCFullYear(), 0, 1));
    const week = Math.ceil(((date.getTime() - yearStart.getTime()) / 86_400_000 + 1) / 7);
    return `${date.getUTCFullYear()}-W${String(week).padStart(2, '0')}`;
  }

  function queryFeed(space: string, query: FeedQuery): FeedResult {
    const favorites = favoritesBySpace.get(space) ?? new Set<string>();
    const trimmedQ = query.q.trim().toLowerCase();
    const terms = trimmedQ ? trimmedQ.split(/\s+/).filter(Boolean) : [];
    const foldedTags = query.tags.map((tag) => tag.trim().toLowerCase()).filter(Boolean);
    const fieldEntries = Object.entries(query.fields).filter(([, vals]) => vals.length > 0);

    const filtered = notesList.filter((note) => {
      if (note.space !== space || note.isFolderPage || note.deleted) {
        return false;
      }
      if (query.favorite && !favorites.has(note.id)) {
        return false;
      }
      if (query.folders.length > 0) {
        const matchesFolder = query.folders.some(
          (folder) => note.folderPath === folder || note.folderPath.startsWith(`${folder}/`),
        );
        if (!matchesFolder) {
          return false;
        }
      }
      if (foldedTags.length > 0) {
        const noteTags = note.tags.map((tag) => tag.toLowerCase());
        const matchesTag = foldedTags.some((target) =>
          noteTags.some((tag) => tag === target || tag.startsWith(`${target}/`)),
        );
        if (!matchesTag) {
          return false;
        }
      }
      if (fieldEntries.length > 0) {
        const matchesFields = fieldEntries.every(([key, allowed]) => {
          const actual = getOwnString(note.fields, key);
          return actual !== undefined && allowed.includes(actual);
        });
        if (!matchesFields) {
          return false;
        }
      }
      if (terms.length > 0) {
        const bodyText = getNoteMarkdown(note).toLowerCase();
        const haystack =
          `${note.title} ${note.filePath} ${note.tags.join(' ')} ${note.excerpt} ${bodyText}`.toLowerCase();
        if (!terms.every((term) => haystack.includes(term))) {
          return false;
        }
      }
      const dateStr = (query.sort === 'created' ? note.createdAt : note.modifiedAt).slice(0, 10);
      if (query.dateFrom && dateStr < query.dateFrom) {
        return false;
      }
      if (query.dateTo && dateStr > query.dateTo) {
        return false;
      }
      return true;
    });

    const sorted = [...filtered].sort((a, b) => {
      const aDate = query.sort === 'created' ? a.createdAt : a.modifiedAt;
      const bDate = query.sort === 'created' ? b.createdAt : b.modifiedAt;
      return bDate.localeCompare(aDate) || a.title.localeCompare(b.title);
    });

    const groups: FeedGroupBucket[] = [];
    if (query.group === 'off') {
      if (sorted.length > 0) {
        groups.push({ key: '', items: sorted });
      }
    } else {
      for (const item of sorted) {
        const day = (query.sort === 'created' ? item.createdAt : item.modifiedAt).slice(0, 10);
        const bucketKey =
          query.group === 'day' ? day : query.group === 'month' ? day.slice(0, 7) : isoWeekKey(day);
        const last = groups[groups.length - 1];
        if (last && last.key === bucketKey) {
          (last.items as NoteDocument[]).push(item);
        } else {
          groups.push({ key: bucketKey, items: [item] });
        }
      }
    }

    return {
      total: sorted.length,
      items: sorted,
      groups,
    };
  }

  function getNoteRevisions(
    noteId: string,
    opts?: { readonly offset?: number; readonly limit?: number },
  ): NoteRevisionList {
    const list = revisionsByNote.get(noteId) ?? [];
    const offset = opts?.offset ?? 0;
    const limit = opts?.limit ?? 50;
    return {
      total: list.length,
      revisions: list.slice(offset, offset + limit),
    };
  }

  function getNoteRevisionDetail(noteId: string, revisionId: string): NoteRevisionDetail | null {
    const list = revisionsByNote.get(noteId) ?? [];
    return list.find((entry) => entry.revisionId === revisionId) ?? null;
  }

  function restoreNoteRevision(noteId: string, revisionId: string): NoteDocument | null {
    const note = noteMap.get(noteId);
    const list = revisionsByNote.get(noteId);
    if (!note || !list) {
      return null;
    }
    const target = list.find((entry) => entry.revisionId === revisionId);
    if (
      !target ||
      target.contentMode !== 'markdown' ||
      (target.restoreAvailability !== 'full' && target.restoreAvailability !== 'partial')
    ) {
      return null;
    }

    const previousMd = getNoteMarkdown(note);
    const restoredMd = target.snapshot ?? target.content;
    const nowIso = new Date(FIXTURE_NOW_MS + nextIdCounter * 1000).toISOString();
    const nextVersion = (list[0]?.version ?? 0) + 1;
    const nextRevisionId = `rev-${noteId}-${nextVersion}-${nextIdCounter++}`;
    const added = Math.max(0, restoredMd.length - previousMd.length);
    const removed = Math.max(0, previousMd.length - restoredMd.length);
    const restoredExcerpt =
      restoredMd
        .split(/\n{2,}/)
        .map((line) => line.replace(/^[#>\-\s*`]+/, '').trim())
        .find(Boolean) ?? note.excerpt;

    const newRev: NoteRevisionDetail = {
      revisionId: nextRevisionId,
      noteId,
      version: nextVersion,
      kind: 'restore',
      createdAt: nowIso,
      author: {
        id: 'usr-me',
        displayName: profile.displayName,
        mine: true,
        agent: false,
      },
      title: note.title,
      charsAdded: added,
      charsRemoved: removed,
      baseRevisionId: list[0]?.revisionId ?? null,
      sourceRevisionId: target.revisionId,
      contentHash: target.contentHash,
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: restoredMd,
      snapshot: restoredMd,
    };

    revisionsByNote.set(noteId, [newRev, ...list]);
    const updated: NoteDocument = {
      ...note,
      markdown: restoredMd,
      modifiedAt: nowIso,
      excerpt: restoredExcerpt.slice(0, 180),
      deleted: false,
    };
    replaceNote(updated);
    notify();
    return updated;
  }

  function getNoteLocalGraph(noteId: string, depth: 1 | 2): LocalGraphSlice | null {
    const center = noteMap.get(noteId);
    if (!center) {
      return null;
    }

    const spaceNotes = notesList.filter((n) => n.space === center.space && !n.deleted);
    const byId = new Map<string, NoteDocument>(spaceNotes.map((n) => [n.id, n]));
    const adjacency = new Map<
      string,
      Array<{
        readonly neighborId: string;
        readonly title: string;
        readonly relation: NoteLinkRelation;
        readonly direction: 'out' | 'in';
        readonly ghost?: boolean;
        readonly creatable?: boolean;
      }>
    >();

    const addAdj = (
      from: string,
      entry: {
        readonly neighborId: string;
        readonly title: string;
        readonly relation: NoteLinkRelation;
        readonly direction: 'out' | 'in';
        readonly ghost?: boolean;
        readonly creatable?: boolean;
      },
    ): void => {
      let arr = adjacency.get(from);
      if (!arr) {
        arr = [];
        adjacency.set(from, arr);
      }
      arr.push(entry);
    };

    for (const note of spaceNotes) {
      for (const link of note.linksOut) {
        const rel: NoteLinkRelation = link.relation ?? 'links-to';
        addAdj(note.id, {
          neighborId: link.id,
          title: link.title,
          relation: rel,
          direction: 'out',
          ...(link.ghost ? { ghost: true } : {}),
          ...(link.creatable ? { creatable: true } : {}),
        });
        addAdj(link.id, {
          neighborId: note.id,
          title: note.title,
          relation: rel,
          direction: 'in',
        });
      }
      for (const back of note.backlinks) {
        const rel: NoteLinkRelation = back.relation ?? 'links-to';
        addAdj(note.id, {
          neighborId: back.id,
          title: back.title,
          relation: rel,
          direction: 'in',
        });
        addAdj(back.id, {
          neighborId: note.id,
          title: note.title,
          relation: rel,
          direction: 'out',
        });
      }
    }

    const nodeHop = new Map<string, 0 | 1 | 2>([[center.id, 0]]);
    const nodeMeta = new Map<
      string,
      {
        readonly title: string;
        readonly folderPath: string;
        readonly ghost?: boolean;
        readonly creatable?: boolean;
      }
    >([[center.id, { title: center.title, folderPath: center.folderPath }]]);

    const frontier: Array<{ readonly id: string; readonly hop: 0 | 1 }> = [
      { id: center.id, hop: 0 },
    ];
    while (frontier.length > 0) {
      const current = frontier.shift();
      if (!current || current.hop >= depth) {
        continue;
      }
      const nextHop = (current.hop + 1) as 1 | 2;
      for (const edge of adjacency.get(current.id) ?? []) {
        if (!nodeHop.has(edge.neighborId)) {
          nodeHop.set(edge.neighborId, nextHop);
          const resolved = byId.get(edge.neighborId);
          nodeMeta.set(edge.neighborId, {
            title: resolved?.title ?? edge.title,
            folderPath: resolved?.folderPath ?? '',
            ...(edge.ghost ? { ghost: true } : {}),
            ...(edge.creatable ? { creatable: true } : {}),
          });
          if (nextHop < depth && !edge.ghost) {
            frontier.push({ id: edge.neighborId, hop: 1 });
          }
        }
      }
    }

    const edgeKeys = new Set<string>();
    const edges: LocalGraphEdge[] = [];
    for (const [id] of nodeHop) {
      for (const adj of adjacency.get(id) ?? []) {
        if (!nodeHop.has(adj.neighborId)) {
          continue;
        }
        const source = adj.direction === 'out' ? id : adj.neighborId;
        const target = adj.direction === 'out' ? adj.neighborId : id;
        const key = `${source}->${target}`;
        if (edgeKeys.has(key)) {
          continue;
        }
        edgeKeys.add(key);
        edges.push({ source, target, relation: adj.relation });
      }
    }

    const nodes: LocalGraphNode[] = [...nodeHop.entries()].map(([id, hop]) => {
      const meta = nodeMeta.get(id);
      const resolved = byId.get(id);
      const degree = resolved
        ? resolved.linksOut.length + resolved.backlinks.length
        : (adjacency.get(id)?.length ?? 1);
      return {
        id,
        title: meta?.title ?? id,
        folderPath: meta?.folderPath ?? '',
        hop,
        ...(meta?.ghost ? { ghost: true } : {}),
        ...(meta?.creatable ? { creatable: true } : {}),
        degree: Math.max(1, degree),
      };
    });

    return {
      centerId: center.id,
      depth,
      nodes,
      edges,
    };
  }

  function moveFolder(space: string, id: string, parentId: string | null): FolderEntry | null {
    const folders = foldersBySpace.get(space);
    const folder = folders?.find((entry) => entry.id === id);
    const parent = folders?.find((entry) => entry.id === parentId);
    if (!folders || !folder || (parentId !== null && !parent)) {
      return null;
    }
    const parentPath = parent?.path ?? '';
    const path = parentPath ? parentPath + '/' + folder.name : folder.name;
    const contains = (value: string) =>
      value === folder.path || value.startsWith(folder.path + '/');
    if (contains(parentPath) || folders.some((entry) => entry.path === path)) {
      return null;
    }

    // Rebase the whole branch before publishing a single workspace update.
    const rebase = (value: string) =>
      contains(value) ? path + value.slice(folder.path.length) : value;
    const moved = { ...folder, parentPath, path };
    foldersBySpace.set(
      space,
      folders.map((entry) => {
        if (entry === folder) {
          return moved;
        }
        return contains(entry.path)
          ? { ...entry, path: rebase(entry.path), parentPath: rebase(entry.parentPath) }
          : entry;
      }),
    );
    notesList = notesList.map((note) => {
      if (note.space !== space || !contains(note.folderPath)) {
        return note;
      }
      const updated = {
        ...note,
        folderPath: rebase(note.folderPath),
        filePath: rebase(note.filePath),
      };
      noteMap.set(note.id, updated);
      return updated;
    });
    const projects = projectsBySpace.get(space) ?? [];
    projectsBySpace.set(
      space,
      projects.map((project) => ({ ...project, path: rebase(project.path) })),
    );
    notify();
    return moved;
  }

  function moveNoteToFolder(noteId: string, folderPath: string): NoteDocument | null {
    const note = noteMap.get(noteId);
    if (
      !note ||
      note.deleted ||
      note.isFolderPage ||
      note.folderPath === folderPath ||
      (folderPath && !foldersBySpace.get(note.space)?.some((folder) => folder.path === folderPath))
    ) {
      return null;
    }
    const slug = dedupeSlug(note.space, folderPath, note.slug, note.id);
    const updated = {
      ...note,
      folderPath,
      slug,
      filePath: (folderPath ? folderPath + '/' : '') + slug + '.md',
      modifiedAt: new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString(),
    };
    replaceNote(updated);
    notify();
    return updated;
  }

  function updateNoteField(noteId: string, key: string, value: string | null): NoteDocument | null {
    const note = noteMap.get(noteId);
    if (!note || note.deleted || !isSafeFieldKey(key)) {
      return null;
    }
    const nextFields: Record<string, string> = { ...(note.fields ?? {}) };
    const trimmed = value?.trim() ?? '';
    if (!trimmed) {
      delete nextFields[key];
    } else {
      nextFields[key] = trimmed;
    }
    const updated: NoteDocument = {
      ...note,
      fields: nextFields,
      modifiedAt: new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString(),
    };
    replaceNote(updated);
    notify();
    return updated;
  }

  function updateNoteTags(noteId: string, tags: readonly string[]): NoteDocument | null {
    const note = noteMap.get(noteId);
    if (!note || note.deleted) {
      return null;
    }
    const normalized: string[] = [];
    const seen = new Set<string>();
    for (const raw of tags) {
      const clean = raw.trim().replace(/^#+/, '');
      const folded = clean.toLowerCase();
      if (!clean || seen.has(folded)) {
        continue;
      }
      seen.add(folded);
      normalized.push(clean);
    }
    const updated: NoteDocument = {
      ...note,
      tags: normalized,
      modifiedAt: new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString(),
    };
    replaceNote(updated);
    notify();
    return updated;
  }

  function toggleNoteAgentPin(noteId: string): boolean {
    const note = noteMap.get(noteId);
    if (!note || note.deleted) {
      return false;
    }
    const nextPinned = !note.pinnedToAgent;
    replaceNote({ ...note, pinnedToAgent: nextPinned });
    notify();
    return nextPinned;
  }

  function createNoteFromGhost(
    space: string,
    targetTitle: string,
    sourceNoteId?: string,
  ): NoteDocument | null {
    const cleanTitle = targetTitle.trim();
    if (!cleanTitle || !getSpace(space)) {
      return null;
    }
    const existing = notesList.find(
      (n) => n.space === space && !n.deleted && n.title.toLowerCase() === cleanTitle.toLowerCase(),
    );
    if (existing) {
      return existing;
    }
    const slug =
      cleanTitle
        .toLowerCase()
        .replace(/[^a-z0-9а-яё]+/gi, '-')
        .replace(/^-+|-+$/g, '') || `note-${nextIdCounter}`;
    const id = `n-created-${nextIdCounter++}`;
    const nowIso = new Date(FIXTURE_NOW_MS + nextIdCounter * 1000).toISOString();
    const sourceNote = sourceNoteId ? noteMap.get(sourceNoteId) : undefined;
    const folderPath =
      sourceNote?.folderPath ??
      foldersBySpace.get(space)?.find((item) => item.name === 'notes')?.path ??
      '';
    const initialMarkdown = sourceNote
      ? `Created from a link in [[${sourceNote.title}]].\n\n## Overview\n\nDocument the scope, invariants, and verification steps for **${cleanTitle}**.`
      : `## Overview\n\nDocument the scope, invariants, and verification steps for **${cleanTitle}**.`;

    const backlinks = sourceNote
      ? [{ id: sourceNote.id, title: sourceNote.title, relation: 'links-to' as const }]
      : [];

    const created: NoteDocument = {
      id,
      space,
      title: cleanTitle,
      slug,
      folderPath,
      filePath: folderPath ? `${folderPath}/${slug}.md` : `${slug}.md`,
      noteType: 'note',
      noteClass: 'user',
      tags: sourceNote ? sourceNote.tags.slice(0, 2) : [],
      fields: { status: 'draft' },
      createdAt: nowIso,
      modifiedAt: nowIso,
      excerpt: `Created from a link to ${cleanTitle}.`,
      inboundLinks: backlinks.length,
      outboundLinks: sourceNote ? 1 : 0,
      body: [{ kind: 'paragraph', text: initialMarkdown }],
      markdown: initialMarkdown,
      linksOut: sourceNote
        ? [{ id: sourceNote.id, title: sourceNote.title, relation: 'mentions' }]
        : [],
      backlinks,
    };

    noteMap.set(created.id, created);
    notesList = [created, ...notesList];
    revisionsByNote.set(created.id, [
      {
        revisionId: `rev-${created.id}-1`,
        noteId: created.id,
        version: 1,
        kind: 'write',
        createdAt: nowIso,
        author: {
          id: 'usr-me',
          displayName: profile.displayName,
          mine: true,
          agent: false,
        },
        title: created.title,
        charsAdded: initialMarkdown.length,
        charsRemoved: 0,
        baseRevisionId: null,
        contentHash: `sha256:${created.id}-v1`,
        stateFormat: 'markdown-v2',
        restoreAvailability: 'full',
        contentMode: 'markdown',
        content: initialMarkdown,
        snapshot: initialMarkdown,
      },
    ]);

    // Resolve matching ghost references across notes in this space.
    for (const note of notesList) {
      if (note.space !== space || note.id === created.id) {
        continue;
      }
      const hasGhostMatch = note.linksOut.some(
        (link) => link.ghost && link.title.toLowerCase() === cleanTitle.toLowerCase(),
      );
      if (!hasGhostMatch) {
        continue;
      }
      const nextLinks = note.linksOut.map((link) =>
        link.ghost && link.title.toLowerCase() === cleanTitle.toLowerCase()
          ? {
              id: created.id,
              title: created.title,
              relation: link.relation ?? 'links-to',
            }
          : link,
      );
      replaceNote({ ...note, linksOut: nextLinks, outboundLinks: nextLinks.length });
    }

    notify();
    return created;
  }

  function detachFolderPage(space: string, noteId: string): void {
    const folders = foldersBySpace.get(space);
    if (!folders) {
      return;
    }
    let changed = false;
    const nextFolders = folders.map((folder) => {
      if (folder.pageNoteId !== noteId) {
        return folder;
      }
      changed = true;
      const { pageNoteId: _removed, ...rest } = folder;
      void _removed;
      return rest;
    });
    if (changed) {
      foldersBySpace.set(space, nextFolders);
    }
  }

  function attachFolderPageIfFree(space: string, folderPath: string, noteId: string): void {
    const folders = foldersBySpace.get(space);
    if (!folders) {
      return;
    }
    let changed = false;
    const nextFolders = folders.map((folder) => {
      if (folder.path === folderPath && !folder.pageNoteId) {
        changed = true;
        return { ...folder, pageNoteId: noteId };
      }
      return folder;
    });
    if (changed) {
      foldersBySpace.set(space, nextFolders);
    }
  }

  function computeNotaViewSummary(
    space: string,
    markdown: string,
    excludeNoteId?: string,
  ): NoteDocument['viewSummary'] {
    if (!isStandaloneWorkspaceViewMarkdown(markdown)) {
      return undefined;
    }
    const normalized = markdown.replace(/\r\n/g, '\n').trim();
    const lines = normalized.split('\n');
    const parsed = parseNotaBlock(lines.slice(1, -1).join('\n'));
    if (!parsed.ok) {
      return undefined;
    }
    const primary = parsed.views[0];
    if (!primary || (primary.type !== 'board' && primary.type !== 'table')) {
      return undefined;
    }
    const liveNotes = notesList.filter(
      (n) => n.space === space && !n.deleted && !n.isFolderPage && n.id !== excludeNoteId,
    );
    const declFields = fieldsBySpace.get(space) ?? [];
    const groupField = primary.groupBy
      ? declFields.find((f) => f.key === primary.groupBy)
      : undefined;
    return {
      columns: groupField?.values?.length ?? Math.max(1, primary.fields.length),
      cards: liveNotes.length,
      viewCount: parsed.views.length,
    };
  }

  function dedupeSlug(
    space: string,
    folderPath: string,
    baseSlug: string,
    excludeNoteId?: string,
  ): string {
    const taken = new Set(
      notesList
        .filter(
          (n) =>
            n.space === space &&
            !n.deleted &&
            n.folderPath === folderPath &&
            n.id !== excludeNoteId,
        )
        .map((n) => n.slug.toLowerCase()),
    );
    if (!taken.has(baseSlug.toLowerCase())) {
      return baseSlug;
    }
    let suffix = 2;
    while (taken.has(`${baseSlug}-${suffix}`.toLowerCase())) {
      suffix += 1;
    }
    return `${baseSlug}-${suffix}`;
  }

  function trashNote(noteId: string): NoteDocument | null {
    const note = noteMap.get(noteId);
    if (!note || note.deleted) {
      return null;
    }
    const nowIso = new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString();
    const list = revisionsByNote.get(noteId) ?? [];
    const nextVersion = (list[0]?.version ?? 0) + 1;
    const deleteRev: NoteRevisionDetail = {
      revisionId: `rev-${noteId}-del-${nextIdCounter++}`,
      noteId,
      version: nextVersion,
      kind: 'delete',
      createdAt: nowIso,
      author: {
        id: 'usr-me',
        displayName: profile.displayName,
        mine: true,
        agent: false,
      },
      title: note.title,
      charsAdded: 0,
      charsRemoved: note.markdown.length,
      baseRevisionId: list[0]?.revisionId ?? null,
      contentHash: null,
      stateFormat: null,
      restoreAvailability: 'gap',
      contentMode: 'gap',
      content: '',
    };
    revisionsByNote.set(noteId, [deleteRev, ...list]);
    const updated: NoteDocument = {
      ...note,
      deleted: true,
      deletedAt: nowIso,
      deletedBy: {
        id: 'usr-me',
        displayName: profile.displayName,
        mine: true,
        agent: false,
      },
      restoreAvailability: 'full',
    };
    replaceNote(updated);
    if (note.isFolderPage) {
      detachFolderPage(note.space, note.id);
    }
    notify();
    return updated;
  }

  function restoreDeletedNote(noteId: string): NoteDocument | null {
    const note = noteMap.get(noteId);
    if (
      !note ||
      !note.deleted ||
      note.restoreAvailability === 'opaque' ||
      note.restoreAvailability === 'gap'
    ) {
      return null;
    }
    const nowIso = new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString();
    const list = revisionsByNote.get(noteId) ?? [];
    const prevLive = list.find((entry) => entry.contentMode === 'markdown');
    const md = note.markdown;
    const nextVersion = (list[0]?.version ?? 0) + 1;
    const restoreRev: NoteRevisionDetail = {
      revisionId: `rev-${noteId}-res-${nextIdCounter++}`,
      noteId,
      version: nextVersion,
      kind: 'restore',
      createdAt: nowIso,
      author: {
        id: 'usr-me',
        displayName: profile.displayName,
        mine: true,
        agent: false,
      },
      title: note.title,
      charsAdded: md.length,
      charsRemoved: 0,
      baseRevisionId: list[0]?.revisionId ?? null,
      sourceRevisionId: prevLive?.revisionId ?? null,
      contentHash: prevLive?.contentHash ?? `sha256:${noteId}-restored`,
      stateFormat: 'markdown-v2',
      restoreAvailability: 'full',
      contentMode: 'markdown',
      content: md,
      snapshot: md,
    };
    revisionsByNote.set(noteId, [restoreRev, ...list]);
    const {
      deletedAt: _removedDeletedAt,
      deletedBy: _removedDeletedBy,
      deletedExternal: _removedDeletedExternal,
      restoreAvailability: _removedAvailability,
      deletedSource: _removedSource,
      ...rest
    } = note;
    void _removedDeletedAt;
    void _removedDeletedBy;
    void _removedDeletedExternal;
    void _removedAvailability;
    void _removedSource;
    const updated: NoteDocument = {
      ...rest,
      deleted: false,
      modifiedAt: nowIso,
    };
    replaceNote(updated);
    if (updated.isFolderPage) {
      attachFolderPageIfFree(updated.space, updated.folderPath, updated.id);
    }
    notify();
    return updated;
  }

  function purgeNote(noteId: string): boolean {
    const existing = noteMap.get(noteId);
    if (!existing) {
      return false;
    }
    detachFolderPage(existing.space, noteId);
    noteMap.delete(noteId);
    notesList = notesList.filter((entry) => entry.id !== noteId);
    revisionsByNote.delete(noteId);
    notify();
    return true;
  }

  function saveNote(input: SaveNoteInput): NoteDocument {
    const cleanTitle = input.title.trim() || 'Untitled note';
    const rawSlug =
      (input.slug?.trim() || cleanTitle)
        .toLowerCase()
        .replace(/[^a-z0-9а-яё]+/gi, '-')
        .replace(/^-+|-+$/g, '')
        .slice(0, 80) || `note-${nextIdCounter}`;
    const nowIso = new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString();
    const cleanTags: string[] = [];
    const seenTags = new Set<string>();
    for (const raw of input.tags) {
      const cleaned = raw.trim().replace(/^#+/, '');
      const folded = cleaned.toLowerCase();
      if (!cleaned || seenTags.has(folded)) {
        continue;
      }
      seenTags.add(folded);
      cleanTags.push(cleaned);
    }
    const cleanFields: Record<string, string> = {};
    for (const [k, v] of Object.entries(input.fields)) {
      if (isSafeFieldKey(k) && v && v.trim()) {
        cleanFields[k] = v.trim();
      }
    }
    const excerpt =
      input.markdown
        .split(/\n{2,}/)
        .map((block) =>
          block
            .replace(/^```[\s\S]*?```$/g, '')
            .replace(/^[#>\-\s*`]+/, '')
            .trim(),
        )
        .find(Boolean)
        ?.slice(0, 180) ?? cleanTitle;

    const existing = input.id ? noteMap.get(input.id) : undefined;
    if (existing) {
      const prevMd = existing.markdown;
      const list = revisionsByNote.get(existing.id) ?? [];
      const nextVersion = (list[0]?.version ?? 0) + 1;
      const newRev: NoteRevisionDetail = {
        revisionId: `rev-${existing.id}-${nextVersion}-${nextIdCounter++}`,
        noteId: existing.id,
        version: nextVersion,
        kind: 'write',
        createdAt: nowIso,
        author: {
          id: 'usr-me',
          displayName: profile.displayName,
          mine: true,
          agent: false,
        },
        title: cleanTitle,
        charsAdded: Math.max(0, input.markdown.length - prevMd.length),
        charsRemoved: Math.max(0, prevMd.length - input.markdown.length),
        baseRevisionId: list[0]?.revisionId ?? null,
        contentHash: `sha256:${existing.id}-v${nextVersion}`,
        stateFormat: 'markdown-v2',
        restoreAvailability: 'full',
        contentMode: 'markdown',
        content: input.markdown,
        snapshot: input.markdown,
      };
      revisionsByNote.set(existing.id, [newRev, ...list]);
      const uniqueSlug = dedupeSlug(existing.space, existing.folderPath, rawSlug, existing.id);
      const nextFilePath = existing.isFolderPage
        ? existing.filePath
        : existing.folderPath
          ? `${existing.folderPath}/${uniqueSlug}.md`
          : `${uniqueSlug}.md`;
      const nextViewSummary = computeNotaViewSummary(existing.space, input.markdown, existing.id);
      const { viewSummary: _prevViewSummary, ...existingWithoutView } = existing;
      void _prevViewSummary;
      const updated: NoteDocument = {
        ...existingWithoutView,
        title: cleanTitle,
        slug: uniqueSlug,
        filePath: nextFilePath,
        noteType: input.noteType?.trim() || existing.noteType || 'note',
        markdown: input.markdown,
        tags: cleanTags,
        fields: cleanFields,
        ...(nextViewSummary ? { viewSummary: nextViewSummary } : {}),
        excerpt,
        createdAt: input.createdAt || existing.createdAt,
        modifiedAt: nowIso,
      };
      replaceNote(updated);
      notify();
      return updated;
    }

    const id = `n-draft-${nextIdCounter++}`;
    const spaceFolders = foldersBySpace.get(input.space) ?? [];
    const fallbackFolder = spaceFolders[0]?.path ?? 'notes';
    const folderPath = input.folderPath?.replace(/^\/+|\/+$/g, '') || fallbackFolder;
    const uniqueSlug = dedupeSlug(input.space, folderPath, rawSlug);
    const viewSummary = computeNotaViewSummary(input.space, input.markdown, id);
    const created: NoteDocument = {
      id,
      space: input.space,
      title: cleanTitle,
      slug: uniqueSlug,
      folderPath,
      filePath: `${folderPath}/${uniqueSlug}.md`,
      noteType: input.noteType?.trim() || 'note',
      noteClass: 'user',
      tags: cleanTags,
      fields: cleanFields,
      ...(viewSummary ? { viewSummary } : {}),
      createdAt: input.createdAt || nowIso,
      modifiedAt: nowIso,
      excerpt,
      inboundLinks: 0,
      outboundLinks: 0,
      body: [],
      markdown: input.markdown,
      linksOut: [],
      backlinks: [],
    };
    noteMap.set(created.id, created);
    notesList = [created, ...notesList];
    revisionsByNote.set(created.id, [
      {
        revisionId: `rev-${created.id}-1`,
        noteId: created.id,
        version: 1,
        kind: 'write',
        createdAt: nowIso,
        author: {
          id: 'usr-me',
          displayName: profile.displayName,
          mine: true,
          agent: false,
        },
        title: created.title,
        charsAdded: input.markdown.length,
        charsRemoved: 0,
        baseRevisionId: null,
        contentHash: `sha256:${created.id}-v1`,
        stateFormat: 'markdown-v2',
        restoreAvailability: 'full',
        contentMode: 'markdown',
        content: input.markdown,
        snapshot: input.markdown,
      },
    ]);
    notify();
    return created;
  }

  function listTrashedNotes(space: string): readonly NoteDocument[] {
    return notesList
      .filter((note) => note.space === space && note.deleted)
      .sort((a, b) => (b.deletedAt ?? b.modifiedAt).localeCompare(a.deletedAt ?? a.modifiedAt));
  }

  function listArchivedSpaces(): readonly ArchivedSpaceRecord[] {
    return [...archivedSpaces].sort((a, b) => b.archivedAt.localeCompare(a.archivedAt));
  }

  function restoreArchivedSpace(slug: string): SpaceSummary | null {
    const target = archivedSpaces.find((entry) => entry.slug === slug);
    if (!target) {
      return null;
    }
    archivedSpaces = archivedSpaces.filter((entry) => entry.slug !== slug);
    const restored: SpaceSummary = {
      slug: target.slug,
      name: target.name,
      monogram: target.monogram,
      description: target.description,
      personal: false,
      role: 'owner',
      memberCount: 1,
    };
    if (!spaces.some((s) => s.slug === restored.slug)) {
      spaces = [...spaces, restored];
      foldersBySpace.set(restored.slug, [
        {
          id: 'fld-restored-' + restored.slug,
          path: 'notes',
          name: 'notes',
          parentPath: '',
          isProject: false,
          noteCount: 0,
        },
      ]);
      membersBySpace.set(restored.slug, [
        {
          id: 'usr-me',
          name: profile.displayName,
          username: profile.username,
          email: profile.email,
          role: 'owner',
          joinedAt: target.archivedAt,
          isSelf: true,
        },
      ]);
      fieldsBySpace.set(restored.slug, []);
      projectsBySpace.set(restored.slug, []);
    }
    notify();
    return restored;
  }

  function purgeArchivedSpace(slug: string): boolean {
    const exists = archivedSpaces.some((entry) => entry.slug === slug);
    if (!exists) {
      return false;
    }
    archivedSpaces = archivedSpaces.filter((entry) => entry.slug !== slug);
    notify();
    return true;
  }

  // ---- Agents state ----
  let abilitiesList: AbilityRecord[] = INITIAL_ABILITIES.map((entry) => ({
    ...entry,
    projectSlugs: [...entry.projectSlugs],
    attachedSkillIds: [...entry.attachedSkillIds],
  }));
  let memoryNotesList: AgentMemoryNote[] = INITIAL_MEMORY_NOTES.map((entry) => ({ ...entry }));
  let sessionsList: AgentSessionRecord[] = INITIAL_AGENT_SESSIONS.map((entry) => ({ ...entry }));
  let agentEventsList: AgentActivityEvent[] = INITIAL_AGENT_EVENTS.map((entry) => ({ ...entry }));

  type MutableContextEntryRef =
    | { readonly kind: 'pin'; readonly id: string; readonly noteId: string }
    | { readonly kind: 'set'; readonly id: string; name: string; noteIds: string[] };

  const contextLayerStore = new Map<string, MutableContextEntryRef[]>();
  for (const [key, cfg] of Object.entries(INITIAL_CONTEXT_PINS)) {
    const list: MutableContextEntryRef[] = [];
    for (const noteId of cfg.pins) {
      list.push({ kind: 'pin', id: `pin-${key}-${noteId}`, noteId });
    }
    for (const setDef of cfg.sets) {
      list.push({ kind: 'set', id: setDef.id, name: setDef.name, noteIds: [...setDef.noteIds] });
    }
    contextLayerStore.set(key, list);
  }

  function estimateNoteTokens(note: NoteDocument): number {
    const md = getNoteMarkdown(note);
    return Math.max(180, Math.round(md.length / 2.2));
  }

  function listAbilities(kind?: AbilityKind): readonly AbilityRecord[] {
    return kind ? abilitiesList.filter((entry) => entry.kind === kind) : abilitiesList;
  }

  function getAbility(
    kind: AbilityKind,
    source: AbilityRecord['source'],
    locator: string,
  ): AbilityRecord | null {
    return (
      abilitiesList.find(
        (entry) => entry.kind === kind && entry.source === source && entry.locator === locator,
      ) ?? null
    );
  }

  function getAbilityAttachmentHealth(ability: AbilityRecord): readonly AbilityAttachmentHealth[] {
    if (ability.kind !== 'role') {
      return [];
    }
    return ability.attachedSkillIds.map((skillId) => {
      const skill = abilitiesList.find((entry) => entry.id === skillId && entry.kind === 'skill');
      if (!skill) {
        return { skillId, title: skillId, status: 'unavailable' as const };
      }
      if (!skill.enabled) {
        return { skillId: skill.id, title: skill.title, status: 'disabled' as const };
      }
      if (
        ability.home === 'project' &&
        ability.projectSlug &&
        skill.home === 'space' &&
        !skill.allProjects &&
        !skill.projectSlugs.includes(ability.projectSlug)
      ) {
        return { skillId: skill.id, title: skill.title, status: 'unavailable' as const };
      }
      return { skillId: skill.id, title: skill.title, status: 'ok' as const };
    });
  }

  function toggleAbilityEnabled(id: string): AbilityRecord | null {
    const idx = abilitiesList.findIndex((entry) => entry.id === id);
    if (idx < 0) {
      return null;
    }
    const existing = abilitiesList[idx]!;
    if (existing.source === 'catalog') {
      return existing;
    }
    const updated: AbilityRecord = {
      ...existing,
      enabled: !existing.enabled,
      updatedAt: new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString(),
    };
    abilitiesList = abilitiesList.map((entry, i) => (i === idx ? updated : entry));
    notify();
    return updated;
  }

  function saveAbility(input: AbilitySaveInput): AbilityRecord {
    const nowIso = new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString();
    const cleanTitle =
      input.title.trim() || (input.kind === 'role' ? 'Untitled role' : 'Untitled skill');
    if (input.id) {
      const idx = abilitiesList.findIndex((entry) => entry.id === input.id);
      if (idx >= 0) {
        const prev = abilitiesList[idx]!;
        const updated: AbilityRecord = {
          ...prev,
          title: cleanTitle,
          description: input.description.trim(),
          bodyMarkdown: input.bodyMarkdown,
          home: input.home,
          ...(input.space ? { space: input.space } : {}),
          ...(input.home === 'project' && input.projectSlug
            ? { projectSlug: input.projectSlug }
            : {}),
          allProjects: input.allProjects,
          projectSlugs: [...input.projectSlugs],
          attachedSkillIds: [...input.attachedSkillIds],
          enabled: input.enabled ?? prev.enabled,
          updatedAt: nowIso,
        };
        abilitiesList = abilitiesList.map((entry, i) => (i === idx ? updated : entry));
        notify();
        return updated;
      }
    }
    const slugBase =
      cleanTitle
        .toLowerCase()
        .replace(/[^a-z0-9]+/g, '-')
        .replace(/^-+|-+$/g, '')
        .slice(0, 40) || input.kind;
    const id = `${input.kind}-${slugBase}-${nextIdCounter++}`;
    const created: AbilityRecord = {
      id,
      locator: id,
      kind: input.kind,
      source: 'owned',
      home: input.home,
      ...(input.home !== 'personal' && input.space ? { space: input.space } : {}),
      ...(input.home === 'project' && input.projectSlug ? { projectSlug: input.projectSlug } : {}),
      allProjects: input.allProjects,
      projectSlugs: [...input.projectSlugs],
      title: cleanTitle,
      description: input.description.trim(),
      bodyMarkdown: input.bodyMarkdown,
      enabled: input.enabled ?? true,
      origin: 'custom',
      attachedSkillIds: [...input.attachedSkillIds],
      updatedAt: nowIso,
    };
    abilitiesList = [created, ...abilitiesList];
    notify();
    return created;
  }

  function installCatalogAbility(input: {
    readonly packageId: string;
    readonly home: AbilityHome;
    readonly space?: string;
    readonly projectSlug?: string;
    readonly allProjects: boolean;
    readonly projectSlugs: readonly string[];
  }): AbilityRecord | null {
    const tpl = abilitiesList.find(
      (entry) => entry.source === 'catalog' && entry.locator === input.packageId,
    );
    if (!tpl) {
      return null;
    }
    const nowIso = new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString();
    const id = `${tpl.kind}-inst-${nextIdCounter++}`;
    const installed: AbilityRecord = {
      ...tpl,
      id,
      locator: id,
      source: 'owned',
      home: input.home,
      ...(input.home !== 'personal' && input.space ? { space: input.space } : {}),
      ...(input.home === 'project' && input.projectSlug ? { projectSlug: input.projectSlug } : {}),
      allProjects: input.allProjects,
      projectSlugs: [...input.projectSlugs],
      enabled: true,
      origin: 'catalog',
      catalogPackageId: tpl.locator,
      updatedAt: nowIso,
    };
    abilitiesList = [installed, ...abilitiesList];
    notify();
    return installed;
  }

  function deleteAbility(id: string): boolean {
    const target = abilitiesList.find((entry) => entry.id === id);
    if (!target || target.source !== 'owned') {
      return false;
    }
    abilitiesList = abilitiesList
      .filter((entry) => entry.id !== id)
      .map((entry) =>
        entry.attachedSkillIds.includes(id)
          ? { ...entry, attachedSkillIds: entry.attachedSkillIds.filter((s) => s !== id) }
          : entry,
      );
    contextLayerStore.delete(`role:${id}`);
    notify();
    return true;
  }

  function contextNote(id: string): NoteDocument | undefined {
    const note = noteMap.get(id);
    return note?.deleted ? undefined : note;
  }

  function materializeLayerEntries(
    layerKey: string,
    remainingBudget: { value: number },
  ): {
    readonly entries: readonly ContextEntry[];
    readonly loaded: number;
    readonly trimmed: number;
  } {
    const rawRefs = contextLayerStore.get(layerKey) ?? [];
    const entries: ContextEntry[] = [];
    let loaded = 0;
    let trimmed = 0;

    for (const ref of rawRefs) {
      if (ref.kind === 'pin') {
        const note = contextNote(ref.noteId);
        if (!note) {
          continue;
        }
        const tokens = estimateNoteTokens(note);
        const isTrimmed = remainingBudget.value < tokens;
        if (isTrimmed) {
          trimmed += tokens;
        } else {
          remainingBudget.value -= tokens;
          loaded += tokens;
        }
        const pin: ContextPinItem = {
          id: ref.id,
          noteId: note.id,
          space: note.space,
          title: note.title,
          slug: note.slug,
          folderPath: note.folderPath,
          ...(note.isFolderPage ? { isFolderPage: true } : {}),
          excerpt: note.excerpt,
          wordCount: Math.max(40, Math.round(getNoteMarkdown(note).split(/\s+/).length)),
          tokens,
          tags: note.tags,
          ...(isTrimmed ? { trimmed: true } : {}),
        };
        entries.push({ kind: 'pin', pin });
      } else {
        const items = ref.noteIds.map((nid) => {
          const note = contextNote(nid);
          if (!note) {
            return {
              noteId: nid,
              space: '',
              title: 'Unavailable note',
              slug: '',
              folderPath: '',
              tokens: 0,
              available: false,
            };
          }
          return {
            noteId: note.id,
            space: note.space,
            title: note.title,
            slug: note.slug,
            folderPath: note.folderPath,
            tokens: estimateNoteTokens(note),
            available: true,
          };
        });
        const totalTokens = items.reduce((acc, item) => acc + item.tokens, 0);
        const isTrimmed = remainingBudget.value < totalTokens && totalTokens > 0;
        let loadedCount = 0;
        if (isTrimmed) {
          trimmed += totalTokens;
        } else {
          remainingBudget.value -= totalTokens;
          loaded += totalTokens;
          loadedCount = items.filter((item) => item.available).length;
        }
        const setItem: ContextSetItem = {
          id: ref.id,
          name: ref.name,
          items,
          tokens: totalTokens,
          loadedCount,
          ...(isTrimmed ? { trimmed: true } : {}),
        };
        entries.push({ kind: 'set', set: setItem });
      }
    }

    return { entries, loaded, trimmed };
  }

  function getContextScope(
    space: string,
    scope: string,
    roleId?: string | null,
  ): ContextScopeSnapshot {
    const budgetTokens = 5600;
    const isPersonal = scope === 'personal';
    const spaceFolders = foldersBySpace.get(space) ?? [];
    const projectFolder = isPersonal
      ? null
      : (spaceFolders.find((f) => f.isProject && (f.projectSlug === scope || f.path === scope)) ??
        null);

    const ownedRoles = abilitiesList.filter(
      (entry) => entry.kind === 'role' && entry.source === 'owned',
    );
    const availableRoles: Array<{
      readonly group: 'project' | 'space' | 'personal';
      readonly role: AbilityRecord;
    }> = [];
    if (!isPersonal) {
      for (const r of ownedRoles) {
        if (r.home === 'project' && r.projectSlug === scope) {
          availableRoles.push({ group: 'project', role: r });
        }
      }
      for (const r of ownedRoles) {
        if (r.home === 'space' && r.space === space) {
          availableRoles.push({ group: 'space', role: r });
        }
      }
    }
    for (const r of ownedRoles) {
      if (r.home === 'personal') {
        availableRoles.push({ group: 'personal', role: r });
      }
    }

    const effectiveRole = roleId
      ? (abilitiesList.find((entry) => entry.kind === 'role' && entry.locator === roleId) ?? null)
      : null;

    const remaining = { value: budgetTokens };
    const layers: ContextLayerSnapshot[] = [];

    if (effectiveRole) {
      const roleDisabled = !effectiveRole.enabled;
      const roleBudget = roleDisabled ? { value: 0 } : remaining;
      const mat = materializeLayerEntries(`role:${effectiveRole.id}`, roleBudget);
      layers.push({
        id: 'role',
        label: effectiveRole.title,
        roleId: effectiveRole.id,
        roleDisabled,
        tokens: roleDisabled ? 0 : mat.loaded,
        trimmedTokens: roleDisabled ? 0 : mat.trimmed,
        entries: mat.entries,
        memories: [],
        editable: effectiveRole.source === 'owned',
      });
    }

    if (!isPersonal) {
      const mat = materializeLayerEntries(`project:${scope}`, remaining);
      const projMemories = memoryNotesList.filter((m) => m.scope === scope);
      layers.push({
        id: 'project',
        label: projectFolder ? projectFolder.name : scope,
        tokens: mat.loaded,
        trimmedTokens: mat.trimmed,
        entries: mat.entries,
        memories: projMemories,
        editable: true,
      });
    }

    const persMat = materializeLayerEntries('personal', remaining);
    const persMemoriesRaw = memoryNotesList.filter((m) => m.scope === 'personal');
    let persMemLoaded = 0;
    let persMemTrimmed = 0;
    const persMemories: AgentMemoryNote[] = persMemoriesRaw.map((m) => {
      if (m.muted) {
        return { ...m, trimmed: false };
      }
      if (remaining.value < m.tokens) {
        persMemTrimmed += m.tokens;
        return { ...m, trimmed: true };
      }
      remaining.value -= m.tokens;
      persMemLoaded += m.tokens;
      return { ...m, trimmed: false };
    });

    layers.push({
      id: 'personal',
      label: 'Personal',
      tokens: persMat.loaded + persMemLoaded,
      trimmedTokens: persMat.trimmed + persMemTrimmed,
      entries: persMat.entries,
      memories: persMemories,
      editable: true,
    });

    const loadedTokens = layers.reduce((acc, layer) => acc + layer.tokens, 0);
    const trimmedTokens = layers.reduce((acc, layer) => acc + layer.trimmedTokens, 0);

    return {
      scope,
      space,
      ...(projectFolder ? { projectName: projectFolder.name } : {}),
      budgetTokens,
      loadedTokens,
      trimmedTokens,
      effectiveRole,
      availableRoles,
      layers,
      ...(!isPersonal && projectFolder
        ? {
            autoSummary: {
              notes: countFolderNotes(space, projectFolder.path),
              folders:
                1 + spaceFolders.filter((f) => f.path.startsWith(`${projectFolder.path}/`)).length,
            },
          }
        : {}),
    };
  }

  function pinNoteToContext(layerKey: string, noteId: string): boolean {
    if (!noteMap.has(noteId)) {
      return false;
    }
    const list = contextLayerStore.get(layerKey) ?? [];
    if (list.some((item) => item.kind === 'pin' && item.noteId === noteId)) {
      return false;
    }
    const next: MutableContextEntryRef[] = [
      ...list,
      { kind: 'pin', id: `pin-${layerKey}-${noteId}-${nextIdCounter++}`, noteId },
    ];
    contextLayerStore.set(layerKey, next);
    notify();
    return true;
  }

  function unpinFromContext(layerKey: string, entryKind: 'pin' | 'set', entryId: string): boolean {
    const list = contextLayerStore.get(layerKey);
    if (!list) {
      return false;
    }
    const next = list.filter((item) => !(item.kind === entryKind && item.id === entryId));
    if (next.length === list.length) {
      return false;
    }
    contextLayerStore.set(layerKey, next);
    notify();
    return true;
  }

  function createContextSet(
    layerKey: string,
    name: string,
    noteIds: readonly string[],
  ): string | null {
    const cleanName = name.trim();
    if (!cleanName || noteIds.length === 0) {
      return null;
    }
    const id = `cset-${nextIdCounter++}`;
    const list = contextLayerStore.get(layerKey) ?? [];
    contextLayerStore.set(layerKey, [
      ...list,
      { kind: 'set', id, name: cleanName, noteIds: [...new Set(noteIds)] },
    ]);
    notify();
    return id;
  }

  function addNotesToContextSet(
    layerKey: string,
    setId: string,
    noteIds: readonly string[],
  ): boolean {
    const list = contextLayerStore.get(layerKey);
    if (!list) {
      return false;
    }
    const target = list.find((item) => item.kind === 'set' && item.id === setId);
    if (!target || target.kind !== 'set') {
      return false;
    }
    target.noteIds = [...new Set([...target.noteIds, ...noteIds])];
    notify();
    return true;
  }

  function removeNoteFromContextSet(layerKey: string, setId: string, noteId: string): boolean {
    const list = contextLayerStore.get(layerKey);
    if (!list) {
      return false;
    }
    const target = list.find((item) => item.kind === 'set' && item.id === setId);
    if (!target || target.kind !== 'set') {
      return false;
    }
    target.noteIds = target.noteIds.filter((id) => id !== noteId);
    notify();
    return true;
  }

  function deleteContextSet(layerKey: string, setId: string): boolean {
    return unpinFromContext(layerKey, 'set', setId);
  }

  function reorderContextEntry(
    layerKey: string,
    id: string,
    beforeId: string | null,
    setId?: string,
  ): { readonly position: number; readonly total: number } | null {
    const list = contextLayerStore.get(layerKey);
    if (!list || id === beforeId) {
      return null;
    }
    const set = setId === undefined ? undefined : list.find((entry) => entry.id === setId);
    if (setId !== undefined && set?.kind !== 'set') {
      return null;
    }
    // Removed pins disappear from the layer. Unavailable set members keep their row.
    const order =
      set?.kind === 'set'
        ? [...set.noteIds]
        : list
            .filter((entry) => entry.kind === 'set' || contextNote(entry.noteId))
            .map((entry) => entry.id);
    const total = order.length;
    const from = order.indexOf(id);
    if (from < 0) {
      return null;
    }
    order.splice(from, 1);
    const to = beforeId === null ? order.length : order.indexOf(beforeId);
    if (to < 0 || from === to) {
      return null;
    }
    if (set?.kind === 'set') {
      order.splice(to, 0, id);
      set.noteIds = order;
    } else {
      // Keep hidden pins in storage, using the visible sibling as the insertion anchor.
      const [moved] = list.splice(
        list.findIndex((entry) => entry.id === id),
        1,
      );
      const anchor =
        beforeId === null ? list.length : list.findIndex((entry) => entry.id === beforeId);
      list.splice(anchor, 0, moved!);
    }
    notify();
    return { position: to + 1, total };
  }

  function listMemoryNotes(space?: string): readonly AgentMemoryNote[] {
    return space
      ? memoryNotesList.filter((m) => m.scope === 'personal' || m.space === space)
      : memoryNotesList;
  }

  function getMemoryNote(id: string): AgentMemoryNote | null {
    return memoryNotesList.find((m) => m.id === id) ?? null;
  }

  function toggleMemoryMuted(id: string): AgentMemoryNote | null {
    const idx = memoryNotesList.findIndex((m) => m.id === id);
    if (idx < 0) {
      return null;
    }
    const updated: AgentMemoryNote = {
      ...memoryNotesList[idx]!,
      muted: !memoryNotesList[idx]!.muted,
    };
    memoryNotesList = memoryNotesList.map((m, i) => (i === idx ? updated : m));
    notify();
    return updated;
  }

  function saveMemoryNote(
    id: string,
    patch: { readonly title: string; readonly summary: string; readonly bodyMarkdown: string },
  ): AgentMemoryNote | null {
    const idx = memoryNotesList.findIndex((m) => m.id === id);
    if (idx < 0) {
      return null;
    }
    const prev = memoryNotesList[idx]!;
    const updated: AgentMemoryNote = {
      ...prev,
      title: patch.title.trim() || prev.title,
      summary: patch.summary.trim() || prev.summary,
      bodyMarkdown: patch.bodyMarkdown,
      tokens: Math.max(120, Math.round(patch.bodyMarkdown.length / 2.2)),
      updatedAt: new Date(FIXTURE_NOW_MS + nextIdCounter++ * 1000).toISOString(),
    };
    memoryNotesList = memoryNotesList.map((m, i) => (i === idx ? updated : m));
    notify();
    return updated;
  }

  function listAgentSessions(): readonly AgentSessionRecord[] {
    return sessionsList;
  }

  function getAgentSession(id: string): AgentSessionRecord | null {
    return sessionsList.find((s) => s.id === id) ?? null;
  }

  function listAgentEvents(sessionId?: string | null): readonly AgentActivityEvent[] {
    if (sessionId === undefined) {
      return agentEventsList;
    }
    if (sessionId === 'outside' || sessionId === null) {
      return agentEventsList.filter((e) => e.sessionId === null);
    }
    return agentEventsList.filter((e) => e.sessionId === sessionId);
  }

  function getAgentDiagnostics(): AgentDiagnosticsSnapshot {
    const errorCounts = new Map<string, { tool: string; summary: string; count: number }>();
    const missCounts = new Map<string, { tool: string; query: string; misses: number }>();
    const queryCounts = new Map<string, { tool: string; query: string; count: number }>();

    for (const ev of agentEventsList) {
      if (ev.outcome === 'error' && ev.tool && ev.errorMessage) {
        const key = `${ev.tool}::${ev.errorMessage}`;
        const prev = errorCounts.get(key);
        errorCounts.set(key, {
          tool: ev.tool,
          summary: ev.errorMessage,
          count: (prev?.count ?? 0) + 1,
        });
      }
      if (ev.kind === 'audit' && ev.query && ev.tool && ev.auditKind !== 'open') {
        const qKey = `${ev.tool}::${ev.query.toLowerCase()}`;
        const qPrev = queryCounts.get(qKey);
        queryCounts.set(qKey, {
          tool: ev.tool,
          query: ev.query,
          count: (qPrev?.count ?? 0) + 1,
        });
        if (!ev.hits || ev.hits.length === 0) {
          const mPrev = missCounts.get(qKey);
          missCounts.set(qKey, {
            tool: ev.tool,
            query: ev.query,
            misses: (mPrev?.misses ?? 0) + 1,
          });
        }
      }
    }

    return {
      recurringProblems: [...errorCounts.entries()]
        .filter(([, v]) => v.count >= 2)
        .map(([id, v]) => ({ id, ...v }))
        .sort((a, b) => b.count - a.count),
      blindSpots: [...missCounts.entries()]
        .filter(([, v]) => v.misses >= 2)
        .map(([id, v]) => ({ id, ...v }))
        .sort((a, b) => b.misses - a.misses),
      frequentQueries: [...queryCounts.entries()]
        .map(([id, v]) => ({ id, ...v }))
        .sort((a, b) => b.count - a.count)
        .slice(0, 6),
    };
  }

  function deleteAgentSession(id: string): boolean {
    if (!sessionsList.some((s) => s.id === id)) {
      return false;
    }
    sessionsList = sessionsList.filter((s) => s.id !== id);
    agentEventsList = agentEventsList.filter((e) => e.sessionId !== id);
    notify();
    return true;
  }

  return {
    sourceKind: 'fixture',
    nowMs: () => FIXTURE_NOW_MS,
    listSpaces: () => spaces,
    getSpace,
    getSpaceTree,
    getDashboard,
    getActivity,
    getNote: (id) => noteMap.get(id) ?? null,
    searchNotes,
    getRecentNotes,
    recordNoteVisit,
    getFavoriteIds,
    toggleFavorite,
    getNoteRevisions,
    getNoteRevisionDetail,
    restoreNoteRevision,
    getNoteLocalGraph,
    moveFolder,
    moveNoteToFolder,
    updateNoteField,
    updateNoteTags,
    toggleNoteAgentPin,
    createNoteFromGhost,
    trashNote,
    restoreDeletedNote,
    purgeNote,
    saveNote,
    listTrashedNotes,
    listArchivedSpaces,
    restoreArchivedSpace,
    purgeArchivedSpace,
    getFolderById,
    getFolderChildren,
    saveFolderPage,
    getSpaceTags,
    getSpaceFieldFacets,
    queryFeed,
    getUserSettings,
    updatePreferences,
    updateProfile,
    createToken,
    revokeToken,
    toggleProvider,
    configureProviderKey,
    updateActiveModels,
    updateTelemetry,
    getSpaceSettings,
    updateSpaceIdentity,
    updateMemberRole,
    inviteMember,
    removeMember,
    addDeclaredField,
    removeDeclaredField,
    unmarkProject,
    listAbilities,
    getAbility,
    getAbilityAttachmentHealth,
    toggleAbilityEnabled,
    saveAbility,
    installCatalogAbility,
    deleteAbility,
    getContextScope,
    pinNoteToContext,
    unpinFromContext,
    createContextSet,
    addNotesToContextSet,
    removeNoteFromContextSet,
    deleteContextSet,
    reorderContextEntry,
    listMemoryNotes,
    getMemoryNote,
    toggleMemoryMuted,
    saveMemoryNote,
    listAgentSessions,
    getAgentSession,
    listAgentEvents,
    getAgentDiagnostics,
    deleteAgentSession,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}
