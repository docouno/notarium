export const SPACE_PREFIX = '/s';
export const NOTE_PREFIX = '/n';
export const MEMORY_PREFIX = '/m';
export const FOLDER_PREFIX = '/folder';
export const AGENTS_PREFIX = '/agents';
export const SETTINGS_PREFIX = '/settings';
export const AUTH_PREFIX = '/auth';

export type DashboardView = 'activity' | 'projects' | 'health';

export type UserSettingsTab =
  'appearance' | 'keyboard' | 'profile' | 'account' | 'providers' | 'telemetry' | 'about';

export type SpaceManagementTab = 'general' | 'members' | 'projects' | 'fields' | 'import-export';

const USER_SETTINGS_TABS = new Set<string>([
  'appearance',
  'keyboard',
  'profile',
  'account',
  'providers',
  'telemetry',
  'about',
]);

const SPACE_MANAGEMENT_TABS = new Set<string>([
  'general',
  'members',
  'projects',
  'fields',
  'import-export',
]);

export function parseUserSettingsTab(raw: string | undefined): UserSettingsTab {
  return raw && USER_SETTINGS_TABS.has(raw) ? (raw as UserSettingsTab) : 'appearance';
}

export function parseSpaceManagementTab(raw: string | undefined): SpaceManagementTab {
  return raw && SPACE_MANAGEMENT_TABS.has(raw) ? (raw as SpaceManagementTab) : 'general';
}

export function effectiveSlug(slug: string | undefined, title: string): string {
  const raw = (slug?.trim() || title.trim() || 'untitled').toLowerCase();
  return (
    raw
      .replace(/[^a-z0-9]+/g, '-')
      .replace(/^-+|-+$/g, '')
      .slice(0, 80) || 'untitled'
  );
}

export function spaceRoute(space: string): string {
  return `${SPACE_PREFIX}/${encodeURIComponent(space)}`;
}

export function dashboardRoute(space: string, view: DashboardView): string {
  if (view === 'activity') {
    return spaceRoute(space);
  }
  return `${spaceRoute(space)}/dashboard/${view}`;
}

export function chatsRoute(space: string, thread?: string): string {
  return `${spaceRoute(space)}/chats${thread ? '/' + encodeURIComponent(thread) : ''}`;
}

export function feedRoute(space: string): string {
  return `${spaceRoute(space)}/feed`;
}

export function favoritesRoute(space: string): string {
  return `${spaceRoute(space)}/favorites`;
}

export function folderRoute(space: string, folderPath: string): string {
  const clean = folderPath.replace(/^\/+|\/+$/g, '');
  if (!clean) {
    return `${spaceRoute(space)}/files`;
  }
  const encoded = clean
    .split('/')
    .map((segment) => encodeURIComponent(segment))
    .join('/');
  return `${spaceRoute(space)}/files/${encoded}`;
}

export function folderIdRoute(id: string): string {
  return `${FOLDER_PREFIX}/${encodeURIComponent(id)}`;
}

export function folderPageHref(
  space: string,
  folder: { readonly id?: string; readonly path: string },
): string {
  return folder.id ? folderIdRoute(folder.id) : folderRoute(space, folder.path);
}

export function noteRoute(id: string, slug?: string): string {
  const base = `${NOTE_PREFIX}/${encodeURIComponent(id)}`;
  return slug ? `${base}/${encodeURIComponent(slug)}` : base;
}

export function graphRoute(space: string): string {
  return `${spaceRoute(space)}/graph`;
}

export function trashRoute(space: string): string {
  return `${spaceRoute(space)}/trash`;
}

export function workspaceManagementRoute(space: string, tab?: SpaceManagementTab): string {
  const base = `${spaceRoute(space)}/management`;
  return tab ? `${base}/${tab}` : base;
}

export function agentsRoute(): string {
  return `${AGENTS_PREFIX}/abilities/roles`;
}

export function abilitiesRoute(kind: 'role' | 'skill'): string {
  return `${AGENTS_PREFIX}/abilities/${kind === 'role' ? 'roles' : 'skills'}`;
}

export function abilityDetailRoute(
  kind: 'role' | 'skill',
  source: 'owned' | 'system' | 'catalog',
  locator: string,
): string {
  return `${abilitiesRoute(kind)}/${source}/${encodeURIComponent(locator)}`;
}

export function newAbilityRoute(kind: 'role' | 'skill', draftId: string): string {
  return `${abilitiesRoute(kind)}/new/${encodeURIComponent(draftId)}`;
}

export function contextRoute(scope = 'personal', roleLocator?: string): string {
  const base =
    scope === 'personal'
      ? `${AGENTS_PREFIX}/context`
      : `${AGENTS_PREFIX}/context/${encodeURIComponent(scope)}`;
  return roleLocator ? `${base}?role=${encodeURIComponent(roleLocator)}` : base;
}

export function activityRoute(): string {
  return `${AGENTS_PREFIX}/activity`;
}

export function activityEpisodeRoute(sessionId: string): string {
  return `${AGENTS_PREFIX}/activity/${encodeURIComponent(sessionId)}`;
}

export function memoryNoteRoute(id: string, slug?: string, contextScope?: string): string {
  const base = slug
    ? `${MEMORY_PREFIX}/${encodeURIComponent(id)}/${encodeURIComponent(slug)}`
    : `${MEMORY_PREFIX}/${encodeURIComponent(id)}`;
  return contextScope ? `${base}?context=${encodeURIComponent(contextScope)}` : base;
}

export function settingsRoute(tab: UserSettingsTab = 'appearance'): string {
  return `${SETTINGS_PREFIX}/${tab}`;
}

export function authLoginRoute(): string {
  return `${AUTH_PREFIX}/login`;
}

export function authSetupRoute(): string {
  return `${AUTH_PREFIX}/setup`;
}

export function authInviteRoute(hash?: string): string {
  return hash ? `${AUTH_PREFIX}/invite#${encodeURIComponent(hash)}` : `${AUTH_PREFIX}/invite`;
}

export function authAccessLostRoute(): string {
  return `${AUTH_PREFIX}/access-lost`;
}

export interface FolderCrumb {
  readonly name: string;
  readonly path: string;
}

export function folderCrumbs(folderPath: string): readonly FolderCrumb[] {
  const clean = folderPath.replace(/^\/+|\/+$/g, '');
  if (!clean) {
    return [];
  }
  const parts = clean.split('/');
  return parts.map((name, index) => ({
    name,
    path: parts.slice(0, index + 1).join('/'),
  }));
}

export type AgentsSubRoute =
  | { readonly section: 'abilities'; readonly kind: 'role' | 'skill'; readonly mode: 'list' }
  | {
      readonly section: 'abilities';
      readonly kind: 'role' | 'skill';
      readonly mode: 'new';
      readonly draftId: string;
    }
  | {
      readonly section: 'abilities';
      readonly kind: 'role' | 'skill';
      readonly mode: 'detail';
      readonly source: 'owned' | 'system' | 'catalog';
      readonly locator: string;
    }
  | { readonly section: 'context'; readonly scope: string }
  | { readonly section: 'activity'; readonly sessionId?: string };

export type ParsedAppRoute =
  | { readonly kind: 'chats'; readonly space: string; readonly thread: string }
  | { readonly kind: 'home'; readonly space: string }
  | { readonly kind: 'dashboard'; readonly space: string; readonly view: DashboardView }
  | { readonly kind: 'feed'; readonly space: string }
  | { readonly kind: 'favorites'; readonly space: string }
  | { readonly kind: 'files'; readonly space: string; readonly path: string }
  | { readonly kind: 'folder-id'; readonly id: string }
  | { readonly kind: 'note'; readonly id: string }
  | { readonly kind: 'memory'; readonly id: string }
  | { readonly kind: 'graph'; readonly space: string }
  | { readonly kind: 'trash'; readonly space: string }
  | { readonly kind: 'management'; readonly space: string; readonly tab: SpaceManagementTab }
  | { readonly kind: 'agents'; readonly sub: AgentsSubRoute }
  | { readonly kind: 'settings'; readonly tab: UserSettingsTab }
  | { readonly kind: 'unknown' };

function safeDecodeURIComponent(raw: string): string {
  try {
    return decodeURIComponent(raw);
  } catch {
    return raw;
  }
}

function parseAgentsSegments(rest: readonly string[]): AgentsSubRoute {
  if (rest[0] === 'context') {
    const rawScope = rest[1] ? safeDecodeURIComponent(rest[1]) : 'personal';
    return { section: 'context', scope: rawScope === 'personal' ? 'personal' : rawScope };
  }
  if (rest[0] === 'activity' || rest[0] === 'sessions') {
    const rawId = rest[1] ? safeDecodeURIComponent(rest[1]) : undefined;
    return rawId && rawId !== 'all'
      ? { section: 'activity', sessionId: rawId }
      : { section: 'activity' };
  }
  const kind: 'role' | 'skill' = rest[1] === 'skills' ? 'skill' : 'role';
  if (rest[0] === 'abilities' && rest[2] === 'new' && rest[3]) {
    return {
      section: 'abilities',
      kind,
      mode: 'new',
      draftId: safeDecodeURIComponent(rest[3]),
    };
  }
  if (
    rest[0] === 'abilities' &&
    (rest[2] === 'owned' || rest[2] === 'system' || rest[2] === 'catalog') &&
    rest[3]
  ) {
    return {
      section: 'abilities',
      kind,
      mode: 'detail',
      source: rest[2],
      locator: safeDecodeURIComponent(rest[3]),
    };
  }
  return { section: 'abilities', kind, mode: 'list' };
}

export function parseAppPath(pathname: string): ParsedAppRoute {
  const normalized = pathname.replace(/\/+$/, '') || '/';
  const segments = normalized.split('/').filter(Boolean);

  if (segments[0] === 'n' && segments[1]) {
    return { kind: 'note', id: safeDecodeURIComponent(segments[1]) };
  }
  if (segments[0] === 'm' && segments[1]) {
    return { kind: 'memory', id: safeDecodeURIComponent(segments[1]) };
  }
  if (segments[0] === 'folder' && segments[1]) {
    return { kind: 'folder-id', id: safeDecodeURIComponent(segments[1]) };
  }
  if (segments[0] === 'agents') {
    return { kind: 'agents', sub: parseAgentsSegments(segments.slice(1)) };
  }
  if (segments[0] === 'settings') {
    return { kind: 'settings', tab: parseUserSettingsTab(segments[1]) };
  }
  if (segments[0] === 's' && segments[1]) {
    const space = safeDecodeURIComponent(segments[1]);
    const rest = segments.slice(2);
    if (rest.length === 0) {
      return { kind: 'home', space };
    }
    if (rest[0] === 'dashboard') {
      if (rest[1] === 'projects') {
        return { kind: 'dashboard', space, view: 'projects' };
      }
      if (rest[1] === 'health') {
        return { kind: 'dashboard', space, view: 'health' };
      }
      return { kind: 'home', space };
    }
    if (rest[0] === 'chats') {
      return { kind: 'chats', space, thread: safeDecodeURIComponent(rest[1] ?? '') };
    }
    if (rest[0] === 'feed') {
      return { kind: 'feed', space };
    }
    if (rest[0] === 'favorites') {
      return { kind: 'favorites', space };
    }
    if (rest[0] === 'files') {
      const folderPath = rest
        .slice(1)
        .map((segment) => safeDecodeURIComponent(segment))
        .join('/');
      return { kind: 'files', space, path: folderPath };
    }
    if (rest[0] === 'graph') {
      return { kind: 'graph', space };
    }
    if (rest[0] === 'trash') {
      return { kind: 'trash', space };
    }
    if (rest[0] === 'management') {
      return { kind: 'management', space, tab: parseSpaceManagementTab(rest[1]) };
    }
  }
  return { kind: 'unknown' };
}
