import type { ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Button,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  type GlyphSource,
} from '@docouno/unica';
import { ArrowLeft } from 'lucide-react';
import { spaceRoute } from '../../app/routePaths.js';
import { useI18n, type TranslationKey } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import styles from '../reader/ReaderPages.module.css';

export function UpcomingScreenPage({
  icon,
  titleKey,
  descriptionKey,
}: {
  readonly icon: GlyphSource;
  readonly titleKey: TranslationKey;
  readonly descriptionKey: TranslationKey;
}): ReactElement {
  const { space } = useWorkspace();
  const { t } = useI18n();

  return (
    <div className={styles.page} data-testid="upcoming-screen">
      <Empty size="l">
        <EmptyMedia icon={icon} color="muted" />
        <EmptyTitle as="h1">{t(titleKey)}</EmptyTitle>
        <EmptyDescription>{t(descriptionKey)}</EmptyDescription>
        <EmptyActions>
          <Button asChild size="s" variant="secondary" iconLeft={ArrowLeft}>
            <Link to={spaceRoute(space)}>{t('reader.upcoming.returnToDashboard')}</Link>
          </Button>
        </EmptyActions>
      </Empty>
    </div>
  );
}
