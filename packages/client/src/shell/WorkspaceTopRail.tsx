import type { ReactElement } from 'react';
import { Link } from 'react-router';
import { AppShellTopRail, CommandTrigger } from '@docouno/unica';
import { Search } from 'lucide-react';
import { spaceRoute } from '../app/routePaths.js';
import { useSpotlight } from '../features/spotlight/spotlightContext.js';
import { useI18n } from '../i18n/index.js';
import { BrandMark } from '../widgets/BrandMark.js';
import { useWorkspace } from './WorkspaceContext.js';
import styles from './WorkspaceTopRail.module.css';

const SPOTLIGHT_SHORTCUT = ['⌘', 'P'] as const;

/**
 * L-shaped workspace top rail.
 * Hosts the Notarium brand mark and global Spotlight search entry (with space
 * reserved for post-v1 DocumentTabs).
 */
export function WorkspaceTopRail(): ReactElement {
  const { activeSpace } = useWorkspace();
  const { openSpotlight } = useSpotlight();
  const { t } = useI18n();

  return (
    <AppShellTopRail
      brand={
        <Link
          to={spaceRoute(activeSpace.slug)}
          className={styles.brand}
          aria-label={t('shell.topRail.homeAria')}
          data-testid="rail-home"
        >
          <BrandMark decorative size="l" />
        </Link>
      }
    >
      <div className={styles.center}>
        <CommandTrigger
          size="s"
          width="full"
          icon={Search}
          placeholder={t('shell.topRail.searchPlaceholder', { space: activeSpace.name })}
          shortcut={SPOTLIGHT_SHORTCUT}
          aria-label={t('shell.topRail.searchAria', { space: activeSpace.name })}
          aria-keyshortcuts="Control+P Meta+P /"
          data-testid="toprail-search-trigger"
          onClick={openSpotlight}
        />
      </div>
    </AppShellTopRail>
  );
}
