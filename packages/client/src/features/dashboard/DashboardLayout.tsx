import { useMemo, useState, type ReactElement } from 'react';
import { Link as RouterLink, Outlet, useLocation } from 'react-router';
import { Icon, Link, PageHeader, SegmentedControl, Text, Title } from '@docouno/unica';
import { Folders, History, LayoutGrid, Unlink, User, Users } from 'lucide-react';
import { graphRoute, parseAppPath, type DashboardView } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { ActivityGroupMode, ActivityScope } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import type { DashboardOutletContext } from './DashboardContext.js';
import { DashboardTabs, type DashboardTabItem } from './DashboardTabs.js';
import styles from './Dashboard.module.css';

export function DashboardLayout(): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const location = useLocation();
  const { t } = useI18n();
  const [scope, setScope] = useState<ActivityScope>('all');
  const [group, setGroup] = useState<ActivityGroupMode>('note');

  const authorScopeOptions = useMemo(
    () =>
      [
        { value: 'all', label: t('dashboard.scope.everyone'), iconLeft: Users },
        { value: 'mine', label: t('dashboard.scope.mine'), iconLeft: User },
      ] as const,
    [t],
  );

  const snapshot = useMemo(() => {
    void dataVersion;
    return port.getDashboard(space);
  }, [dataVersion, port, space]);

  const effectiveScope: ActivityScope = snapshot?.activity.hasOtherAuthors ? scope : 'all';

  const scopedActivity = useMemo(() => {
    void dataVersion;
    return port.getActivity(space, effectiveScope);
  }, [dataVersion, effectiveScope, port, space]);

  const parsed = parseAppPath(location.pathname);
  const activeView: DashboardView = parsed.kind === 'dashboard' ? parsed.view : 'activity';

  if (!snapshot || !scopedActivity) {
    return (
      <div className={styles.dashboard}>
        <Title as="h1" size="heading-l">
          {t('dashboard.spaceUnavailable')}
        </Title>
      </div>
    );
  }

  const { stats } = snapshot.tree;
  const brokenCount = snapshot.health.ghosts.length;
  const repairTotal =
    brokenCount + snapshot.health.staleAliases.length + snapshot.health.orphans.length;

  const tabs: readonly DashboardTabItem[] = [
    {
      view: 'activity',
      label: t('dashboard.tabs.activity'),
      icon: History,
      metric: t('dashboard.tabs.thisWeek', { count: stats.weekNotes }),
    },
    {
      view: 'projects',
      label: t('dashboard.tabs.projects'),
      icon: Folders,
      metric:
        snapshot.projects.length > 0
          ? t('dashboard.tabs.projectsActive', {
              total: snapshot.projects.length,
              active: snapshot.projects.length,
            })
          : t('dashboard.tabs.zeroProjects'),
    },
    {
      view: 'health',
      label: t('dashboard.tabs.health'),
      icon: Unlink,
      metric:
        brokenCount > 0
          ? t('dashboard.tabs.toFix', { count: brokenCount })
          : repairTotal > 0
            ? t('dashboard.tabs.toTidy', { count: repairTotal })
            : t('dashboard.tabs.allClear'),
      status: brokenCount > 0 ? 'danger' : repairTotal === 0 ? 'success' : 'neutral',
    },
  ];

  const outletContext: DashboardOutletContext = {
    space,
    snapshot,
    scopedActivity,
    scope: effectiveScope,
    group,
    setGroup,
  };

  return (
    <div className={styles.dashboard} data-testid="home-dashboard">
      <PageHeader
        mark={<Icon icon={LayoutGrid} usage="slot" size="l" color="muted" />}
        title={t('dashboard.title')}
        description={snapshot.space.description}
      />

      <DashboardTabs space={space} active={activeView} tabs={tabs} />

      <div className={styles.refStrip} data-testid="dash-refstrip">
        <span className={styles.refItem}>
          <Text as="strong" size="body-xs" weight="semibold" color="primary" tabularNums>
            {stats.totalNotes}
          </Text>{' '}
          <Text as="span" size="body-xs" color="muted">
            {t('dashboard.summary.notes', { count: stats.totalNotes })}
          </Text>
        </span>
        <span className={styles.refItem}>
          <Text as="strong" size="body-xs" weight="semibold" color="primary" tabularNums>
            {stats.tagCount}
          </Text>{' '}
          <Text as="span" size="body-xs" color="muted">
            {t('dashboard.summary.tags', { count: stats.tagCount })}
          </Text>
        </span>
        <Link asChild size="inherit" tone="neutral" underline="hover">
          <RouterLink to={graphRoute(space)} className={styles.refLink}>
            <Text as="strong" size="body-xs" weight="semibold" color="primary" tabularNums>
              {stats.linkCount}
            </Text>{' '}
            <Text as="span" size="body-xs" color="muted">
              {t('dashboard.summary.links', { count: stats.linkCount })}
            </Text>
          </RouterLink>
        </Link>

        {activeView === 'activity' && snapshot.activity.hasOtherAuthors && (
          <div className={styles.refToggle}>
            <SegmentedControl
              aria-label={t('dashboard.scope.aria')}
              size="s"
              value={effectiveScope}
              onValueChange={(next) => {
                if (next === 'all' || next === 'mine') {
                  setScope(next);
                }
              }}
              items={authorScopeOptions}
            />
          </div>
        )}
      </div>

      <Outlet context={outletContext} />
    </div>
  );
}
