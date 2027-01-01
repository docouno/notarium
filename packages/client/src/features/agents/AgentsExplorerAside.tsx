import { useMemo, useState, type ReactElement } from 'react';
import { useLocation, useNavigate } from 'react-router';
import {
  AppShellAside,
  Empty,
  EmptyDescription,
  Icon,
  IconButton,
  Menu,
  MenuContent,
  MenuRadioGroup,
  MenuRadioItem,
  MenuTrigger,
  Tooltip,
  TreeItem,
  TreeView,
} from '@docouno/unica';
import {
  Archive,
  Award,
  Box,
  Brain,
  ChevronDown,
  Clock,
  Drama,
  FolderKanban,
  History,
  Plus,
  Sparkles,
  User,
} from 'lucide-react';
import {
  abilityDetailRoute,
  activityEpisodeRoute,
  memoryNoteRoute,
  newAbilityRoute,
  parseAppPath,
} from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { AbilityRecord, AgentMemoryNote, AgentSessionRecord } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import { SpaceSwitcher } from '../../shell/SpaceSwitcher.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { useAgentsState, type AgentsExplorerDataset } from './agentsContext.js';
import styles from './AgentsExplorerAside.module.css';

interface TreeGroup<T> {
  readonly id: string;
  readonly label: string;
  readonly icon: typeof User;
  readonly items: readonly T[];
  readonly collapsedByDefault?: boolean;
}

export function AgentsExplorerAside({
  onNavigateComplete,
}: {
  readonly onNavigateComplete?: () => void;
}): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const { explorerDataset, setManualDataset } = useAgentsState();
  const port = useDataPort();
  const { t } = useI18n();
  const navigate = useNavigate();
  const location = useLocation();

  const parsed = parseAppPath(location.pathname);

  const tree = useMemo(() => {
    void dataVersion;
    return port.getSpaceTree(space);
  }, [dataVersion, port, space]);

  const projects = useMemo(
    () => (tree?.folders ?? []).filter((f) => f.isProject && f.projectSlug),
    [tree],
  );

  const abilities = useMemo(() => {
    void dataVersion;
    return port.listAbilities();
  }, [dataVersion, port]);

  const memories = useMemo(() => {
    void dataVersion;
    return port.listMemoryNotes(space);
  }, [dataVersion, port, space]);

  const sessions = useMemo(() => {
    void dataVersion;
    return port.listAgentSessions();
  }, [dataVersion, port]);

  const [collapsedOverrides, setCollapsedOverrides] = useState<Readonly<Record<string, boolean>>>(
    {},
  );

  const abilityGroups = useMemo<readonly TreeGroup<AbilityRecord>[]>(() => {
    if (explorerDataset !== 'roles' && explorerDataset !== 'skills') {
      return [];
    }
    const kind = explorerDataset === 'roles' ? 'role' : 'skill';
    const matching = abilities.filter((item) => item.kind === kind);
    const groups: TreeGroup<AbilityRecord>[] = [];

    const personal = matching.filter((item) => item.source === 'owned' && item.home === 'personal');
    if (personal.length > 0) {
      groups.push({
        id: `${explorerDataset}:personal`,
        label: t('agents.explorer.groupPersonal'),
        icon: User,
        items: personal,
      });
    }

    const spaceItems = matching.filter(
      (item) => item.source === 'owned' && item.home === 'space' && item.space === space,
    );
    if (spaceItems.length > 0) {
      groups.push({
        id: `${explorerDataset}:space:${space}`,
        label: activeSpace.name,
        icon: Box,
        items: spaceItems,
      });
    }

    // Only Roles have project-owned instances; Skills keep a single Space identity.
    if (kind === 'role') {
      for (const proj of projects) {
        const projItems = matching.filter(
          (item) =>
            item.source === 'owned' &&
            item.home === 'project' &&
            item.projectSlug === proj.projectSlug,
        );
        if (projItems.length > 0) {
          groups.push({
            id: `${explorerDataset}:project:${proj.projectSlug}`,
            label: proj.name,
            icon: FolderKanban,
            items: projItems,
          });
        }
      }
    }

    const systemItems = matching.filter((item) => item.source === 'system');
    if (systemItems.length > 0) {
      groups.push({
        id: `${explorerDataset}:system`,
        label: t('agents.explorer.groupSystem'),
        icon: Sparkles,
        items: systemItems,
      });
    }

    const catalogItems = matching.filter((item) => item.source === 'catalog');
    if (catalogItems.length > 0) {
      groups.push({
        id: `${explorerDataset}:catalog`,
        label: t('agents.explorer.groupCatalog'),
        icon: Archive,
        items: catalogItems,
        collapsedByDefault: true,
      });
    }

    return groups;
  }, [abilities, activeSpace.name, explorerDataset, projects, space, t]);

  const memoryGroups = useMemo<readonly TreeGroup<AgentMemoryNote>[]>(() => {
    if (explorerDataset !== 'memory') {
      return [];
    }
    const groups: TreeGroup<AgentMemoryNote>[] = [];
    const personal = memories.filter((m) => m.scope === 'personal');
    if (personal.length > 0) {
      groups.push({
        id: 'memory:personal',
        label: t('agents.explorer.groupPersonal'),
        icon: User,
        items: personal,
      });
    }
    for (const proj of projects) {
      const items = memories.filter((m) => m.scope === proj.projectSlug);
      if (items.length > 0) {
        groups.push({
          id: `memory:project:${proj.projectSlug}`,
          label: proj.name,
          icon: FolderKanban,
          items,
        });
      }
    }
    return groups;
  }, [explorerDataset, memories, projects, t]);

  const sessionGroups = useMemo<readonly TreeGroup<AgentSessionRecord>[]>(() => {
    if (explorerDataset !== 'sessions') {
      return [];
    }
    const groups: TreeGroup<AgentSessionRecord>[] = [];
    const active = sessions.filter((s) => s.status === 'active');
    const recent = sessions.filter((s) => s.status === 'recent');
    const archived = sessions.filter((s) => s.status === 'archived');
    if (active.length > 0) {
      groups.push({
        id: 'sessions:active',
        label: t('agents.explorer.groupActive'),
        icon: Clock,
        items: active,
      });
    }
    if (recent.length > 0) {
      groups.push({
        id: 'sessions:recent',
        label: t('agents.explorer.groupRecent'),
        icon: Clock,
        items: recent,
      });
    }
    if (archived.length > 0) {
      groups.push({
        id: 'sessions:archived',
        label: t('agents.explorer.groupArchived'),
        icon: Archive,
        items: archived,
        collapsedByDefault: true,
      });
    }
    return groups;
  }, [explorerDataset, sessions, t]);

  const activeGroups =
    explorerDataset === 'memory'
      ? memoryGroups
      : explorerDataset === 'sessions'
        ? sessionGroups
        : abilityGroups;

  const expandedValues = useMemo(() => {
    const out: string[] = [];
    for (const group of activeGroups) {
      const override = collapsedOverrides[group.id];
      const open = override !== undefined ? !override : !group.collapsedByDefault;
      if (open) {
        out.push(`grp:${group.id}`);
      }
    }
    return out;
  }, [activeGroups, collapsedOverrides]);

  const selectedValue = useMemo(() => {
    if (parsed.kind === 'memory') {
      return `mem:${parsed.id}`;
    }
    if (parsed.kind === 'agents') {
      if (parsed.sub.section === 'abilities' && parsed.sub.mode === 'detail') {
        return `ab:${parsed.sub.kind}:${parsed.sub.source}:${parsed.sub.locator}`;
      }
      if (parsed.sub.section === 'activity' && parsed.sub.sessionId) {
        return `ses:${parsed.sub.sessionId}`;
      }
    }
    return null;
  }, [parsed]);

  const datasetLabel =
    explorerDataset === 'roles'
      ? t('agents.nav.roles')
      : explorerDataset === 'skills'
        ? t('agents.nav.skills')
        : explorerDataset === 'memory'
          ? t('agents.nav.memory')
          : t('agents.nav.sessions');

  const canCreate = explorerDataset === 'roles' || explorerDataset === 'skills';

  const handleActivate = (value: string): void => {
    if (value.startsWith('grp:')) {
      const grpId = value.slice(4);
      const grp = activeGroups.find((g) => g.id === grpId);
      if (grp) {
        const currentCollapsed =
          collapsedOverrides[grpId] !== undefined
            ? collapsedOverrides[grpId]
            : Boolean(grp.collapsedByDefault);
        setCollapsedOverrides((prev) => ({ ...prev, [grpId]: !currentCollapsed }));
      }
      return;
    }
    if (value.startsWith('ab:')) {
      const [, kind, source, ...locParts] = value.split(':');
      const locator = locParts.join(':');
      if (
        (kind === 'role' || kind === 'skill') &&
        (source === 'owned' || source === 'system' || source === 'catalog') &&
        locator
      ) {
        Promise.resolve(navigate(abilityDetailRoute(kind, source, locator))).catch(() => undefined);
        onNavigateComplete?.();
      }
      return;
    }
    if (value.startsWith('mem:')) {
      const memId = value.slice(4);
      const mem = memories.find((m) => m.id === memId);
      if (mem) {
        Promise.resolve(navigate(memoryNoteRoute(mem.id, mem.slug, mem.scope))).catch(
          () => undefined,
        );
        onNavigateComplete?.();
      }
      return;
    }
    if (value.startsWith('ses:')) {
      const sesId = value.slice(4);
      Promise.resolve(navigate(activityEpisodeRoute(sesId))).catch(() => undefined);
      onNavigateComplete?.();
    }
  };

  const handleExpandedChange = (nextExpanded: readonly string[]): void => {
    const nextSet = new Set(nextExpanded);
    const updates: Record<string, boolean> = {};
    for (const grp of activeGroups) {
      updates[grp.id] = !nextSet.has(`grp:${grp.id}`);
    }
    setCollapsedOverrides((prev) => ({ ...prev, ...updates }));
  };

  const spaceSwitcher = (
    <SpaceSwitcher
      {...(onNavigateComplete ? { onNavigateComplete } : {})}
      testId="agents-space-switcher"
    />
  );

  const datasetPicker = (
    <Menu>
      <MenuTrigger asChild>
        <button
          type="button"
          className={styles.scopeButton}
          aria-label={t('agents.explorer.pickerAria')}
          data-testid="agents-explorer-picker"
        >
          <span>{datasetLabel}</span>
          <Icon icon={ChevronDown} size="s" usage="slot" />
        </button>
      </MenuTrigger>
      <MenuContent align="start">
        <MenuRadioGroup
          value={explorerDataset}
          onValueChange={(val) => setManualDataset(val as AgentsExplorerDataset)}
        >
          <MenuRadioItem value="roles" data-testid="agents-explorer-opt-roles">
            {t('agents.nav.roles')}
          </MenuRadioItem>
          <MenuRadioItem value="skills" data-testid="agents-explorer-opt-skills">
            {t('agents.nav.skills')}
          </MenuRadioItem>
          <MenuRadioItem value="memory" data-testid="agents-explorer-opt-memory">
            {t('agents.nav.memory')}
          </MenuRadioItem>
          <MenuRadioItem value="sessions" data-testid="agents-explorer-opt-sessions">
            {t('agents.nav.sessions')}
          </MenuRadioItem>
        </MenuRadioGroup>
      </MenuContent>
    </Menu>
  );

  const treeActions = canCreate ? (
    <Tooltip
      label={t('agents.explorer.newAbilityAria', {
        kind: explorerDataset === 'roles' ? t('agents.nav.roles') : t('agents.nav.skills'),
      })}
    >
      <IconButton
        size="s"
        variant="ghost"
        icon={Plus}
        aria-label={t('agents.explorer.newAbilityAria', {
          kind: explorerDataset === 'roles' ? t('agents.nav.roles') : t('agents.nav.skills'),
        })}
        onClick={() => {
          const kind = explorerDataset === 'roles' ? 'role' : 'skill';
          const draftId = `draft-${Date.now()}`;
          Promise.resolve(navigate(newAbilityRoute(kind, draftId))).catch(() => undefined);
          onNavigateComplete?.();
        }}
        data-testid="agents-explorer-new"
      />
    </Tooltip>
  ) : undefined;

  const emptyMessage =
    explorerDataset === 'roles'
      ? t('agents.explorer.emptyRoles')
      : explorerDataset === 'skills'
        ? t('agents.explorer.emptySkills')
        : explorerDataset === 'memory'
          ? t('agents.explorer.emptyMemory')
          : t('agents.explorer.emptySessions');

  return (
    <AppShellAside floatingHeader title={spaceSwitcher} data-testid="agents-explorer-aside">
      <TreeView
        truncate
        aria-label={t('agents.breadcrumbs.agentsAria')}
        label={datasetPicker}
        actions={treeActions}
        value={selectedValue}
        expandedValues={expandedValues}
        onExpandedValuesChange={handleExpandedChange}
        onActivate={handleActivate}
      >
        {activeGroups.length === 0 ? (
          <div className={styles.emptyTree}>
            <Empty size="s" align="start">
              <EmptyDescription>{emptyMessage}</EmptyDescription>
            </Empty>
          </div>
        ) : explorerDataset === 'memory' ? (
          memoryGroups.map((group) => (
            <TreeItem
              key={`grp:${group.id}`}
              value={`grp:${group.id}`}
              label={group.label}
              icon={group.icon}
            >
              {group.items.map((mem) => (
                <TreeItem
                  key={`mem:${mem.id}`}
                  value={`mem:${mem.id}`}
                  label={mem.title}
                  icon={Brain}
                />
              ))}
            </TreeItem>
          ))
        ) : explorerDataset === 'sessions' ? (
          sessionGroups.map((group) => (
            <TreeItem
              key={`grp:${group.id}`}
              value={`grp:${group.id}`}
              label={group.label}
              icon={group.icon}
            >
              {group.items.map((ses) => (
                <TreeItem
                  key={`ses:${ses.id}`}
                  value={`ses:${ses.id}`}
                  label={ses.name}
                  icon={History}
                />
              ))}
            </TreeItem>
          ))
        ) : (
          abilityGroups.map((group) => (
            <TreeItem
              key={`grp:${group.id}`}
              value={`grp:${group.id}`}
              label={group.label}
              icon={group.icon}
            >
              {group.items.map((ability) => (
                <TreeItem
                  key={`ab:${ability.kind}:${ability.source}:${ability.locator}`}
                  value={`ab:${ability.kind}:${ability.source}:${ability.locator}`}
                  label={ability.title}
                  icon={ability.kind === 'role' ? Drama : Award}
                />
              ))}
            </TreeItem>
          ))
        )}
      </TreeView>
    </AppShellAside>
  );
}
