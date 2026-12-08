import type { ReactElement } from 'react';
import { Empty, EmptyDescription, EmptyMedia, EmptyTitle } from '@docouno/unica';
import { GitFork } from 'lucide-react';
import { useI18n } from '../../i18n/index.js';
import styles from './LocalGraphPreview.module.css';

/**
 * Isolated component port for the inspector's local neighborhood map.
 * Displays an honest placeholder until the standalone graph library integrates here.
 */
export function LocalGraphPreview(): ReactElement {
  const { t } = useI18n();

  return (
    <div className={styles.placeholder} data-testid="localgraph-placeholder">
      <Empty size="s">
        <EmptyMedia icon={GitFork} color="muted" />
        <EmptyTitle>{t('reader.inspector.graphPlaceholderTitle')}</EmptyTitle>
        <EmptyDescription>{t('reader.inspector.graphPlaceholderBody')}</EmptyDescription>
      </Empty>
    </div>
  );
}
