import { useMemo, type ReactElement } from 'react';
import { Link, useLocation } from 'react-router';
import {
  AppShellLeftRail,
  AppShellRailItem,
  Avatar,
  Badge,
  Button,
  Divider,
  Icon,
  Popover,
  PopoverBody,
  PopoverContent,
  PopoverTrigger,
  Text,
} from '@docouno/unica';
import {
  Bot,
  MessagesSquare,
  Layers,
  LayoutGrid,
  Network,
  Search,
  Settings,
  SlidersHorizontal,
  Star,
  Trash2,
} from 'lucide-react';
import {
  agentsRoute,
  chatsRoute,
  favoritesRoute,
  feedRoute,
  graphRoute,
  parseAppPath,
  settingsRoute,
  spaceRoute,
  trashRoute,
  workspaceManagementRoute,
} from '../app/routePaths.js';
import { useDataPort } from '../data/ports.js';
import { useSpotlight } from '../features/spotlight/spotlightContext.js';
import { useI18n } from '../i18n/index.js';
import { useWorkspace } from './WorkspaceContext.js';
import styles from './WorkspaceLeftRail.module.css';

function initialsForName(name: string): string {
  const parts = name.trim().split(/\s+/).filter(Boolean);
  if (parts.length === 0) {
    return 'U';
  }
  if (parts.length === 1) {
    return parts[0]!.slice(0, 2).toUpperCase();
  }
  return `${parts[0]![0] ?? ''}${parts[parts.length - 1]![0] ?? ''}`.toUpperCase();
}

export function WorkspaceLeftRail(): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const port = useDataPort();
  const { openSpotlight } = useSpotlight();
  const { t } = useI18n();
  const location = useLocation();
  const parsed = parseAppPath(location.pathname);
  const thread =
    parsed.kind === 'note'
      ? (new URLSearchParams(location.search).get('chat') ?? undefined)
      : undefined;

  const profile = useMemo(() => {
    void dataVersion;
    return port.getUserSettings().profile;
  }, [dataVersion, port]);
  const displayName = profile.displayName || profile.username || 'User';
  const initials = initialsForName(displayName);

  // Every rail destination maps to a disjoint route set so two items can never be active at once.
  const onHome = parsed.kind === 'home' || parsed.kind === 'dashboard';
  const onFiles = parsed.kind === 'feed' || parsed.kind === 'files' || parsed.kind === 'note';
  const onFavorites = parsed.kind === 'favorites';
  const onAgents = parsed.kind === 'agents' || parsed.kind === 'memory';
  const onGraph = parsed.kind === 'graph';
  const onTrash = parsed.kind === 'trash';
  const onSettings = parsed.kind === 'settings';

  const roleLabel =
    activeSpace.role === 'owner'
      ? t('common.roles.owner')
      : activeSpace.role === 'editor'
        ? t('common.roles.editor')
        : t('common.roles.reader');

  return (
    <AppShellLeftRail
      aria-label={t('shell.leftRail.sectionsAria')}
      footer={(mode) => {
        const inNavigation = mode === 'navigation';

        return (
          <>
            <AppShellRailItem
              asChild
              mode={mode}
              leading={<Icon usage="slot" size="m" icon={Settings} />}
              label={t('shell.leftRail.settings')}
              active={onSettings}
              data-testid="rail-settings"
            >
              <Link to={settingsRoute()} />
            </AppShellRailItem>
            <Popover>
              <PopoverTrigger asChild>
                <AppShellRailItem
                  mode={mode}
                  leading={<Avatar name={displayName} fallback={initials} alt="" size="xs" />}
                  label={inNavigation ? displayName : t('shell.leftRail.account')}
                  data-testid="rail-account"
                />
              </PopoverTrigger>
              <PopoverContent
                size="s"
                width="s"
                side={inNavigation ? 'bottom' : 'end'}
                align="end"
                aria-label={t('shell.leftRail.accountSummaryAria')}
              >
                <PopoverBody>
                  <div className={styles.accountPopover}>
                    <div className={styles.accountIdentity}>
                      <Avatar name={displayName} fallback={initials} alt="" size="s" />
                      <div className={styles.accountCopy}>
                        <Text as="div" size="body-s" weight="semibold">
                          {displayName}
                        </Text>
                        <Text as="div" size="caption-l" color="muted">
                          {activeSpace.name} · {roleLabel}
                        </Text>
                      </div>
                    </div>
                    <Divider />
                    <div className={styles.accountMeta}>
                      <Badge size="s" status="neutral">
                        {activeSpace.personal
                          ? t('shell.leftRail.personalSpace')
                          : t('shell.leftRail.membersCount', { count: activeSpace.memberCount })}
                      </Badge>
                    </div>
                    <Button
                      asChild
                      size="s"
                      variant="ghost"
                      width="full"
                      iconLeft={SlidersHorizontal}
                    >
                      <Link to={workspaceManagementRoute(space)}>
                        {t('shell.leftRail.workspaceManagement')}
                      </Link>
                    </Button>
                  </div>
                </PopoverBody>
              </PopoverContent>
            </Popover>
          </>
        );
      }}
    >
      {(mode) => (
        <>
          <AppShellRailItem
            asChild
            mode={mode}
            leading={<Icon usage="slot" size="m" icon={LayoutGrid} />}
            label={t('shell.leftRail.dashboard')}
            active={onHome}
            data-testid="rail-dashboard"
          >
            <Link to={spaceRoute(space)} />
          </AppShellRailItem>
          <AppShellRailItem
            asChild
            mode={mode}
            leading={<Icon usage="slot" size="m" icon={Layers} />}
            label={t('shell.leftRail.files')}
            active={onFiles}
            data-testid="rail-files"
          >
            <Link to={feedRoute(space)} />
          </AppShellRailItem>
          <AppShellRailItem
            asChild
            mode={mode}
            leading={<Icon usage="slot" size="m" icon={Star} />}
            label={t('shell.leftRail.favorites')}
            active={onFavorites}
            data-testid="rail-favorites"
          >
            <Link to={favoritesRoute(space)} />
          </AppShellRailItem>
          <AppShellRailItem
            asChild
            mode={mode}
            leading={<Icon usage="slot" size="m" icon={MessagesSquare} />}
            label={t('chat.section')}
            active={parsed.kind === 'chats'}
            data-testid="rail-chats"
          >
            <Link to={chatsRoute(space, thread)} />
          </AppShellRailItem>
          <AppShellRailItem
            asChild
            mode={mode}
            leading={<Icon usage="slot" size="m" icon={Bot} />}
            label={t('shell.leftRail.agents')}
            active={onAgents}
            data-testid="rail-agents"
          >
            <Link to={agentsRoute()} state={{ revealNatural: 'roles' }} />
          </AppShellRailItem>
          <AppShellRailItem
            asChild
            mode={mode}
            leading={<Icon usage="slot" size="m" icon={Network} />}
            label={t('shell.leftRail.graph')}
            active={onGraph}
            data-testid="rail-graph"
          >
            <Link to={graphRoute(space)} />
          </AppShellRailItem>
          <AppShellRailItem
            mode={mode}
            leading={<Icon usage="slot" size="m" icon={Search} />}
            label={t('shell.leftRail.search')}
            shortcut="⌘P"
            onClick={openSpotlight}
            data-testid="rail-search"
          />
          <AppShellRailItem
            asChild
            mode={mode}
            leading={<Icon usage="slot" size="m" icon={Trash2} />}
            label={t('shell.leftRail.trash')}
            active={onTrash}
            data-testid="rail-trash"
          >
            <Link to={trashRoute(space)} />
          </AppShellRailItem>
        </>
      )}
    </AppShellLeftRail>
  );
}
