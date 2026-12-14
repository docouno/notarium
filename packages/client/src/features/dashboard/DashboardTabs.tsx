import type { ReactElement } from 'react';
import { Link } from 'react-router';
import { Icon, NavTile, NavTileGroup, StatusDot, type GlyphSource } from '@docouno/unica';
import { dashboardRoute, type DashboardView } from '../../app/routePaths.js';
import { useI18n } from '../../i18n/index.js';

export interface DashboardTabItem {
  readonly view: DashboardView;
  readonly label: string;
  readonly icon: GlyphSource;
  readonly metric: string;
  readonly status?: 'neutral' | 'danger' | 'success';
}

export function DashboardTabs({
  space,
  active,
  tabs,
}: {
  readonly space: string;
  readonly active: DashboardView;
  readonly tabs: readonly DashboardTabItem[];
}): ReactElement {
  const { t } = useI18n();
  return (
    <NavTileGroup label={t('dashboard.tabsAria')} compact="detail" data-testid="dashboard-tabs">
      {tabs.map((tab) => {
        const isActive = tab.view === active;
        return (
          <NavTile
            key={tab.view}
            asChild
            title={tab.label}
            leading={<Icon icon={tab.icon} usage="slot" size="l" />}
            detail={
              tab.status === 'danger' ? (
                <>
                  <StatusDot status="danger" /> {tab.metric}
                </>
              ) : (
                tab.metric
              )
            }
            aria-current={isActive ? 'page' : undefined}
            data-testid={`dash-pill-${tab.view}`}
          >
            <Link to={dashboardRoute(space, tab.view)} />
          </NavTile>
        );
      })}
    </NavTileGroup>
  );
}
