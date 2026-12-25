import { lazy, Suspense, useMemo, type ReactElement, type ReactNode } from 'react';
import {
  createBrowserRouter,
  createHashRouter,
  createMemoryRouter,
  Navigate,
  useParams,
  type RouteObject,
} from 'react-router';
import { RouterProvider } from 'react-router/dom';
import type { ThemePreset } from '@docouno/unica';
import { DataPortProvider } from '../data/DataPortProvider.js';
import type { WorkspaceDataPort } from '../data/ports.js';
import { ActivitySurface } from '../features/dashboard/ActivitySurface.js';
import { DashboardLayout } from '../features/dashboard/DashboardLayout.js';
import { HealthSurface } from '../features/dashboard/HealthSurface.js';
import { ProjectsSurface } from '../features/dashboard/ProjectsSurface.js';
import { GraphScreenSeam } from '../features/graph/GraphScreenSeam.js';
import { FavoritesPage } from '../features/reader/FavoritesPage.js';
import { FolderRedirectPage } from '../features/reader/FolderRedirectPage.js';
import { FolderViewPage } from '../features/reader/FolderViewPage.js';
import { NoteReaderPage } from '../features/reader/NoteReaderPage.js';
import { NotariumI18nProvider, type AppLocale } from '../i18n/index.js';
import { WorkspaceShell } from '../shell/WorkspaceShell.js';
import {
  AGENTS_PREFIX,
  AUTH_PREFIX,
  FOLDER_PREFIX,
  MEMORY_PREFIX,
  NOTE_PREFIX,
  SETTINGS_PREFIX,
  settingsRoute,
  SPACE_PREFIX,
  spaceRoute,
} from './routePaths.js';
import { NotariumThemeProvider } from './ThemeContext.js';

const ChatPage = lazy(() =>
  import('../features/chat/Conversation.js').then((m) => ({ default: m.ChatPage })),
);
const FeedPage = lazy(() =>
  import('../features/feed/FeedPage.js').then((m) => ({ default: m.FeedPage })),
);
const TrashPage = lazy(() =>
  import('../features/trash/TrashPage.js').then((m) => ({ default: m.TrashPage })),
);
const UserSettingsPage = lazy(() =>
  import('../features/settings/user/UserSettingsPage.js').then((m) => ({
    default: m.UserSettingsPage,
  })),
);
const SpaceManagementPage = lazy(() =>
  import('../features/settings/management/SpaceManagementPage.js').then((m) => ({
    default: m.SpaceManagementPage,
  })),
);
const LoginPage = lazy(() =>
  import('../features/auth/AuthScreens.js').then((m) => ({ default: m.LoginPage })),
);
const SetupPage = lazy(() =>
  import('../features/auth/AuthScreens.js').then((m) => ({ default: m.SetupPage })),
);
const InvitePage = lazy(() =>
  import('../features/auth/AuthScreens.js').then((m) => ({ default: m.InvitePage })),
);
const SpaceLostScreen = lazy(() =>
  import('../features/auth/AuthScreens.js').then((m) => ({ default: m.SpaceLostScreen })),
);
const ActivityPage = lazy(() =>
  import('../features/agents/ActivityPage.js').then((m) => ({ default: m.ActivityPage })),
);
const ActivityEpisodePage = lazy(() =>
  import('../features/agents/ActivityPage.js').then((m) => ({ default: m.ActivityEpisodePage })),
);
const MemoryNotePage = lazy(() =>
  import('../features/agents/MemoryNotePage.js').then((m) => ({ default: m.MemoryNotePage })),
);
const AgentsIndexRedirect = lazy(() =>
  import('../features/agents/AgentsRoutePages.js').then((m) => ({
    default: m.AgentsIndexRedirect,
  })),
);
const RolesLibraryRoute = lazy(() =>
  import('../features/agents/AgentsRoutePages.js').then((m) => ({ default: m.RolesLibraryRoute })),
);
const SkillsLibraryRoute = lazy(() =>
  import('../features/agents/AgentsRoutePages.js').then((m) => ({
    default: m.SkillsLibraryRoute,
  })),
);
const NewAbilityRoute = lazy(() =>
  import('../features/agents/AgentsRoutePages.js').then((m) => ({ default: m.NewAbilityRoute })),
);
const AbilityDetailRoute = lazy(() =>
  import('../features/agents/AgentsRoutePages.js').then((m) => ({
    default: m.AbilityDetailRoute,
  })),
);
const ContextScopeRoute = lazy(() =>
  import('../features/agents/AgentsRoutePages.js').then((m) => ({ default: m.ContextScopeRoute })),
);

function LazyRoute({ children }: { readonly children: ReactNode }): ReactElement {
  return <Suspense fallback={null}>{children}</Suspense>;
}

function DashboardHomeRedirect(): ReactElement {
  const { space } = useParams<{ space: string }>();
  return <Navigate to={spaceRoute(space ?? 'engineering')} replace />;
}

function createAppRoutes(defaultSpace: string, platform: string): RouteObject[] {
  return [
    {
      path: `${AUTH_PREFIX}/login`,
      element: (
        <LazyRoute>
          <LoginPage />
        </LazyRoute>
      ),
    },
    {
      path: `${AUTH_PREFIX}/setup`,
      element: (
        <LazyRoute>
          <SetupPage />
        </LazyRoute>
      ),
    },
    {
      path: `${AUTH_PREFIX}/invite`,
      element: (
        <LazyRoute>
          <InvitePage />
        </LazyRoute>
      ),
    },
    {
      path: '/invite',
      element: (
        <LazyRoute>
          <InvitePage />
        </LazyRoute>
      ),
    },
    {
      path: `${AUTH_PREFIX}/access-lost`,
      element: (
        <LazyRoute>
          <SpaceLostScreen />
        </LazyRoute>
      ),
    },
    {
      element: <WorkspaceShell platform={platform} />,
      children: [
        { index: true, element: <Navigate to={spaceRoute(defaultSpace)} replace /> },
        {
          path: `${SPACE_PREFIX}/:space`,
          element: <DashboardLayout />,
          children: [
            { index: true, element: <ActivitySurface /> },
            { path: 'dashboard', element: <DashboardHomeRedirect /> },
            { path: 'dashboard/activity', element: <DashboardHomeRedirect /> },
            { path: 'dashboard/projects', element: <ProjectsSurface /> },
            { path: 'dashboard/health', element: <HealthSurface /> },
          ],
        },
        {
          path: `${SPACE_PREFIX}/:space/chats/:thread?`,
          element: (
            <LazyRoute>
              <ChatPage />
            </LazyRoute>
          ),
        },
        {
          path: `${SPACE_PREFIX}/:space/feed`,
          element: (
            <LazyRoute>
              <FeedPage />
            </LazyRoute>
          ),
        },
        {
          path: `${SPACE_PREFIX}/:space/favorites`,
          element: <FavoritesPage />,
        },
        {
          path: `${SPACE_PREFIX}/:space/files`,
          element: <FolderViewPage />,
        },
        {
          path: `${SPACE_PREFIX}/:space/files/*`,
          element: <FolderViewPage />,
        },
        {
          path: `${FOLDER_PREFIX}/:id`,
          element: <FolderRedirectPage />,
        },
        {
          path: `${NOTE_PREFIX}/:id`,
          element: <NoteReaderPage />,
        },
        {
          path: `${NOTE_PREFIX}/:id/*`,
          element: <NoteReaderPage />,
        },
        {
          path: `${SPACE_PREFIX}/:space/graph`,
          element: <GraphScreenSeam />,
        },
        {
          path: `${SPACE_PREFIX}/:space/trash`,
          element: (
            <LazyRoute>
              <TrashPage />
            </LazyRoute>
          ),
        },
        {
          path: `${SPACE_PREFIX}/:space/management`,
          element: (
            <LazyRoute>
              <SpaceManagementPage />
            </LazyRoute>
          ),
        },
        {
          path: `${SPACE_PREFIX}/:space/management/:tab`,
          element: (
            <LazyRoute>
              <SpaceManagementPage />
            </LazyRoute>
          ),
        },
        {
          path: AGENTS_PREFIX,
          element: (
            <LazyRoute>
              <AgentsIndexRedirect />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities`,
          element: (
            <LazyRoute>
              <AgentsIndexRedirect />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/roles`,
          element: (
            <LazyRoute>
              <RolesLibraryRoute />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/skills`,
          element: (
            <LazyRoute>
              <SkillsLibraryRoute />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/roles/new/:draftId`,
          element: (
            <LazyRoute>
              <NewAbilityRoute kind="role" />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/skills/new/:draftId`,
          element: (
            <LazyRoute>
              <NewAbilityRoute kind="skill" />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/roles/owned/:locator`,
          element: (
            <LazyRoute>
              <AbilityDetailRoute kind="role" source="owned" />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/roles/system/:locator`,
          element: (
            <LazyRoute>
              <AbilityDetailRoute kind="role" source="system" />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/roles/catalog/:locator`,
          element: (
            <LazyRoute>
              <AbilityDetailRoute kind="role" source="catalog" />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/skills/owned/:locator`,
          element: (
            <LazyRoute>
              <AbilityDetailRoute kind="skill" source="owned" />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/skills/system/:locator`,
          element: (
            <LazyRoute>
              <AbilityDetailRoute kind="skill" source="system" />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/abilities/skills/catalog/:locator`,
          element: (
            <LazyRoute>
              <AbilityDetailRoute kind="skill" source="catalog" />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/context`,
          element: (
            <LazyRoute>
              <ContextScopeRoute />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/context/:scope`,
          element: (
            <LazyRoute>
              <ContextScopeRoute />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/activity`,
          element: (
            <LazyRoute>
              <ActivityPage />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/activity/:sessionId`,
          element: (
            <LazyRoute>
              <ActivityEpisodePage />
            </LazyRoute>
          ),
        },
        {
          path: `${AGENTS_PREFIX}/sessions`,
          element: <Navigate to={`${AGENTS_PREFIX}/activity`} replace />,
        },
        {
          path: `${AGENTS_PREFIX}/*`,
          element: (
            <LazyRoute>
              <AgentsIndexRedirect />
            </LazyRoute>
          ),
        },
        {
          path: `${MEMORY_PREFIX}/:id`,
          element: (
            <LazyRoute>
              <MemoryNotePage />
            </LazyRoute>
          ),
        },
        {
          path: `${MEMORY_PREFIX}/:id/*`,
          element: (
            <LazyRoute>
              <MemoryNotePage />
            </LazyRoute>
          ),
        },
        {
          path: SETTINGS_PREFIX,
          element: <Navigate to={settingsRoute('appearance')} replace />,
        },
        {
          path: `${SETTINGS_PREFIX}/:tab`,
          element: (
            <LazyRoute>
              <UserSettingsPage />
            </LazyRoute>
          ),
        },
        {
          path: '*',
          element: <Navigate to={spaceRoute(defaultSpace)} replace />,
        },
      ],
    },
  ];
}

export type ClientRoutingMode = 'browser' | 'hash' | 'memory';

export interface NotariumAppProps {
  readonly platform?: string;
  readonly routing?: ClientRoutingMode;
  readonly initialEntries?: readonly string[];
  readonly defaultTheme?: ThemePreset;
  readonly defaultLocale?: AppLocale;
  readonly dataPort: WorkspaceDataPort;
}

export function NotariumApp({
  platform = 'web',
  routing = 'browser',
  initialEntries,
  defaultTheme = 'frost-dark',
  defaultLocale = 'en',
  dataPort,
}: NotariumAppProps): ReactElement {
  const defaultSpace = dataPort.listSpaces()[0]?.slug ?? 'engineering';

  const router = useMemo(() => {
    const routes = createAppRoutes(defaultSpace, platform);
    if (routing === 'memory') {
      return createMemoryRouter(routes, {
        initialEntries: initialEntries ? [...initialEntries] : [spaceRoute(defaultSpace)],
      });
    }
    if (routing === 'hash') {
      return createHashRouter(routes);
    }
    return createBrowserRouter(routes);
  }, [defaultSpace, initialEntries, platform, routing]);

  return (
    <NotariumI18nProvider defaultLocale={defaultLocale}>
      <NotariumThemeProvider defaultPreset={defaultTheme}>
        <DataPortProvider port={dataPort}>
          <RouterProvider router={router} />
        </DataPortProvider>
      </NotariumThemeProvider>
    </NotariumI18nProvider>
  );
}
