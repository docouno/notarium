import { Fragment, useMemo, type ReactElement, type ReactNode } from 'react';
import { Link, useLocation, useNavigate, useSearchParams } from 'react-router';
import {
  Divider,
  Icon,
  NavItem,
  NavList,
  NavTile,
  NavTileGroup,
  SectionLayout,
  type NavItemProps,
} from '@docouno/unica';
import { Award, Drama, FolderKanban, History, ScrollText, Sparkles, User } from 'lucide-react';
import { abilitiesRoute, activityRoute, contextRoute, parseAppPath } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { useAgentsState } from './agentsContext.js';
import styles from './AgentsLayout.module.css';

interface AgentsNavGroup {
  readonly id: string;
  readonly ariaLabel: string;
  readonly items: readonly {
    readonly id: string;
    readonly label: string;
    readonly icon?: NavItemProps['icon'];
    readonly count?: number;
  }[];
}

function formatCompactTokens(tokens: number): string {
  if (tokens >= 1000) {
    return `${(tokens / 1000).toFixed(1)}k`;
  }
  return String(tokens);
}

export function AgentsLayout({ children }: { readonly children: ReactNode }): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const { revealNatural } = useAgentsState();
  const port = useDataPort();
  const { t } = useI18n();
  const location = useLocation();
  const [searchParams] = useSearchParams();
  const navigate = useNavigate();

  const parsed = parseAppPath(location.pathname);

  const activeSection: 'abilities' | 'context' | 'activity' =
    parsed.kind === 'memory'
      ? 'context'
      : parsed.kind === 'agents'
        ? parsed.sub.section
        : 'abilities';

  const currentScope =
    parsed.kind === 'agents' && parsed.sub.section === 'context' ? parsed.sub.scope : 'personal';
  const role = activeSection === 'context' ? searchParams.get('role') : null;
  const metrics = useMemo(() => {
    void dataVersion;
    const allAbilities = port.listAbilities();
    const rolesCount = allAbilities.filter((a) => a.kind === 'role').length;
    const skillsCount = allAbilities.filter((a) => a.kind === 'skill').length;

    const ctx = port.getContextScope(space, currentScope, role);
    const sessions = port.listAgentSessions();
    const activeSessions = sessions.filter((s) => s.status === 'active').length;

    const tree = port.getSpaceTree(space);
    const projects = (tree?.folders ?? []).filter((f) => f.isProject && f.projectSlug);

    return {
      rolesCount,
      skillsCount,
      loadedTokens: ctx.loadedTokens,
      pinsCount: ctx.layers.reduce((acc, l) => acc + l.entries.length, 0),
      memoryCount: ctx.layers.reduce((acc, l) => acc + l.memories.length, 0),
      activeSessions,
      totalSessions: sessions.length,
      projects,
    };
  }, [currentScope, dataVersion, port, role, space]);

  const contextMetric =
    metrics.loadedTokens > 0
      ? t('agents.nav.contextMetricTokens', { tokens: formatCompactTokens(metrics.loadedTokens) })
      : t('agents.nav.contextMetricEmpty', {
          pins: metrics.pinsCount,
          memory: metrics.memoryCount,
        });

  const activityMetric =
    metrics.totalSessions === 0
      ? t('agents.nav.activityMetricEmpty')
      : metrics.activeSessions > 0
        ? t('agents.nav.activityMetricActive', {
            active: metrics.activeSessions,
            total: metrics.totalSessions,
          })
        : t('agents.nav.activityMetricTotal', { count: metrics.totalSessions });

  const railGroups = useMemo<readonly AgentsNavGroup[]>(() => {
    if (activeSection === 'abilities') {
      return [
        {
          id: 'abilities-kind',
          ariaLabel: t('agents.nav.abilities'),
          items: [
            {
              id: 'roles',
              label: t('agents.nav.roles'),
              icon: Drama,
              count: metrics.rolesCount,
            },
            {
              id: 'skills',
              label: t('agents.nav.skills'),
              icon: Award,
              count: metrics.skillsCount,
            },
          ],
        },
      ];
    }

    if (activeSection === 'context') {
      return [
        {
          id: 'context-personal',
          ariaLabel: t('agents.nav.personal'),
          items: [
            {
              id: 'personal',
              label: t('agents.nav.personal'),
              icon: User,
            },
          ],
        },
        ...(metrics.projects.length > 0
          ? [
              {
                id: 'context-projects',
                ariaLabel: t('agents.abilities.fieldProjects'),
                items: metrics.projects.map((proj) => ({
                  id: proj.projectSlug!,
                  label: proj.name,
                  icon: FolderKanban,
                })),
              },
            ]
          : []),
      ];
    }

    return [];
  }, [activeSection, metrics.projects, metrics.rolesCount, metrics.skillsCount, t]);

  const activeRailId = useMemo(() => {
    if (activeSection === 'abilities') {
      return parsed.kind === 'agents' &&
        parsed.sub.section === 'abilities' &&
        parsed.sub.kind === 'skill'
        ? 'skills'
        : 'roles';
    }
    if (activeSection === 'context') {
      if (parsed.kind === 'memory') {
        return searchParams.get('context') || 'personal';
      }
      if (parsed.kind === 'agents' && parsed.sub.section === 'context') {
        return parsed.sub.scope;
      }
      return 'personal';
    }
    return undefined;
  }, [activeSection, parsed, searchParams]);

  const handleRailSelect = (id: string, close: () => void): void => {
    close();
    if (activeSection === 'abilities') {
      const kind = id === 'skills' ? 'skill' : 'role';
      revealNatural(kind === 'skill' ? 'skills' : 'roles');
      // Preserve library filters when switching Roles <-> Skills on index.
      const qs =
        parsed.kind === 'agents' && parsed.sub.section === 'abilities' && parsed.sub.mode === 'list'
          ? location.search
          : '';
      Promise.resolve(navigate(`${abilitiesRoute(kind)}${qs}`)).catch(() => undefined);
      return;
    }
    if (activeSection === 'context') {
      revealNatural('memory');
      Promise.resolve(navigate(contextRoute(id))).catch(() => undefined);
    }
  };

  return (
    <div className={styles.stage}>
      <NavTileGroup
        label={t('agents.nav.sectionAria')}
        compact="detail"
        data-testid="agents-top-pills"
      >
        <NavTile
          asChild
          title={t('agents.nav.abilities')}
          leading={<Icon icon={Sparkles} size="l" usage="slot" />}
          detail={t('agents.nav.abilitiesMetric', {
            roles: metrics.rolesCount,
            skills: metrics.skillsCount,
          })}
          aria-current={activeSection === 'abilities' ? 'page' : undefined}
          onClick={() => revealNatural('roles')}
          data-testid="agents-pill-abilities"
        >
          <Link to={abilitiesRoute('role')} />
        </NavTile>
        <NavTile
          asChild
          title={t('agents.nav.context')}
          leading={<Icon icon={ScrollText} size="l" usage="slot" />}
          detail={contextMetric}
          aria-current={activeSection === 'context' ? 'page' : undefined}
          onClick={() => revealNatural('memory')}
          data-testid="agents-pill-context"
        >
          <Link to={contextRoute('personal')} />
        </NavTile>
        <NavTile
          asChild
          title={t('agents.nav.activity')}
          leading={<Icon icon={History} size="l" usage="slot" />}
          detail={activityMetric}
          aria-current={activeSection === 'activity' ? 'page' : undefined}
          onClick={() => revealNatural('sessions')}
          data-testid="agents-pill-activity"
        >
          <Link to={activityRoute()} />
        </NavTile>
      </NavTileGroup>

      <SectionLayout
        navigation={
          railGroups.length > 0
            ? (close) => (
                <div className={styles.rail} data-testid="section-layout-rail">
                  {railGroups.map((group, index) => (
                    <Fragment key={group.id}>
                      {index > 0 && (
                        <div className={styles.groupSep} aria-hidden="true">
                          <Divider />
                        </div>
                      )}
                      <NavList
                        aria-label={group.ariaLabel}
                        value={activeRailId ?? null}
                        onActivate={(value) => handleRailSelect(value, close)}
                      >
                        {group.items.map((item) => (
                          <NavItem
                            key={item.id}
                            value={item.id}
                            label={item.label}
                            {...(item.icon ? { icon: item.icon } : {})}
                            {...(item.count !== undefined ? { count: item.count } : {})}
                          />
                        ))}
                      </NavList>
                    </Fragment>
                  ))}
                </div>
              )
            : undefined
        }
      >
        {children}
      </SectionLayout>
    </div>
  );
}
