import { useMemo, type ReactElement, type ReactNode } from 'react';
import { Link, useLocation, useNavigate, useSearchParams } from 'react-router';
import { Icon, Text } from '@docouno/unica';
import { Award, Drama, FolderKanban, History, ScrollText, Sparkles, User } from 'lucide-react';
import { abilitiesRoute, activityRoute, contextRoute, parseAppPath } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { SectionLayout, type SectionNavGroup } from '../../widgets/SectionLayout/SectionLayout.js';
import { useAgentsState } from './agentsContext.js';
import styles from './AgentsLayout.module.css';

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

  const metrics = useMemo(() => {
    void dataVersion;
    const allAbilities = port.listAbilities();
    const rolesCount = allAbilities.filter((a) => a.kind === 'role').length;
    const skillsCount = allAbilities.filter((a) => a.kind === 'skill').length;

    const ctx = port.getContextScope(space, 'personal', null);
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
  }, [dataVersion, port, space]);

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

  const pills = (
    <nav
      className={styles.pillGrid}
      aria-label={t('agents.nav.sectionAria')}
      data-testid="agents-top-pills"
    >
      <Link
        to={abilitiesRoute('role')}
        className={styles.tile}
        data-active={activeSection === 'abilities' ? 'true' : undefined}
        onClick={() => revealNatural('roles')}
        data-testid="agents-pill-abilities"
      >
        <span className={styles.tileIcon} aria-hidden="true">
          <Icon icon={Sparkles} size="m" usage="slot" />
        </span>
        <span className={styles.tileCopy}>
          <Text as="span" size="body-s" weight="semibold">
            {t('agents.nav.abilities')}
          </Text>
          <Text as="span" size="caption-l" color="muted" truncate>
            {t('agents.nav.abilitiesMetric', {
              roles: metrics.rolesCount,
              skills: metrics.skillsCount,
            })}
          </Text>
        </span>
      </Link>

      <Link
        to={contextRoute('personal')}
        className={styles.tile}
        data-active={activeSection === 'context' ? 'true' : undefined}
        onClick={() => revealNatural('memory')}
        data-testid="agents-pill-context"
      >
        <span className={styles.tileIcon} aria-hidden="true">
          <Icon icon={ScrollText} size="m" usage="slot" />
        </span>
        <span className={styles.tileCopy}>
          <Text as="span" size="body-s" weight="semibold">
            {t('agents.nav.context')}
          </Text>
          <Text as="span" size="caption-l" color="muted" truncate>
            {contextMetric}
          </Text>
        </span>
      </Link>

      <Link
        to={activityRoute()}
        className={styles.tile}
        data-active={activeSection === 'activity' ? 'true' : undefined}
        onClick={() => revealNatural('sessions')}
        data-testid="agents-pill-activity"
      >
        <span className={styles.tileIcon} aria-hidden="true">
          <Icon icon={History} size="m" usage="slot" />
        </span>
        <span className={styles.tileCopy}>
          <Text as="span" size="body-s" weight="semibold">
            {t('agents.nav.activity')}
          </Text>
          <Text as="span" size="caption-l" color="muted" truncate>
            {activityMetric}
          </Text>
        </span>
      </Link>
    </nav>
  );

  const railGroups = useMemo<readonly SectionNavGroup[]>(() => {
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

  const handleRailSelect = (id: string): void => {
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
    <SectionLayout
      sectionTabs={pills}
      groups={railGroups}
      {...(activeRailId ? { activeId: activeRailId } : {})}
      onSelect={handleRailSelect}
    >
      {children}
    </SectionLayout>
  );
}
