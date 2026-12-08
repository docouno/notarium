import type { ReactElement } from 'react';
import { Link } from 'react-router';
import { Icon, Text, type GlyphSource } from '@docouno/unica';
import { dashboardRoute, type DashboardView } from '../../app/routePaths.js';
import { useI18n } from '../../i18n/index.js';
import styles from './DashboardTabs.module.css';

export interface DashboardTabItem {
  readonly view: DashboardView;
  readonly label: string;
  readonly icon: GlyphSource;
  readonly metric: string;
  readonly status?: 'neutral' | 'danger' | 'success';
}

function DashboardTabTile({
  space,
  tab,
  isActive,
}: {
  readonly space: string;
  readonly tab: DashboardTabItem;
  readonly isActive: boolean;
}): ReactElement {
  return (
    <Link
      to={dashboardRoute(space, tab.view)}
      className={styles.tile}
      data-active={isActive ? 'true' : undefined}
      aria-current={isActive ? 'page' : undefined}
      data-testid={`dash-pill-${tab.view}`}
    >
      <span className={styles.tileIcon} aria-hidden="true">
        <Icon icon={tab.icon} usage="slot" size="m" />
      </span>
      <span className={styles.tileCopy}>
        <span className={styles.tileLabel}>
          <Text as="span" size="body-s" weight="semibold" color="primary">
            {tab.label}
          </Text>
          {tab.status === 'danger' && (
            <span className={styles.statusDot} data-status="danger" aria-hidden="true" />
          )}
        </span>
        <Text as="span" size="caption-l" color="muted" tabularNums truncate>
          {tab.metric}
        </Text>
      </span>
    </Link>
  );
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
    <nav className={styles.grid} aria-label={t('dashboard.tabsAria')} data-testid="dashboard-tabs">
      {tabs.map((tab) => (
        <DashboardTabTile key={tab.view} space={space} tab={tab} isActive={tab.view === active} />
      ))}
    </nav>
  );
}
