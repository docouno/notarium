import type { ReactElement, ReactNode, Ref } from 'react';
import { Icon, Text, Title, type GlyphSource } from '@docouno/unica';
import styles from './PageHeader.module.css';

export interface PageHeaderProps {
  readonly icon: GlyphSource;
  readonly title: string;
  readonly badge?: ReactNode;
  readonly description?: string | undefined;
  readonly actions?: ReactNode;
  readonly headerRef?: Ref<HTMLElement>;
}

/**
 * Canonical section page header shared across Dashboard, Feed, Favorites, and
 * virtual Folder pages so icon size, neutral tone, heading scale, and trailing
 * controls stay identical across the workspace.
 */
export function PageHeader({
  icon,
  title,
  badge,
  description,
  actions,
  headerRef,
}: PageHeaderProps): ReactElement {
  return (
    <header tabIndex={-1} ref={headerRef} className={styles.header}>
      <div className={styles.row}>
        <div className={styles.headingGroup}>
          <Icon icon={icon} usage="slot" size="l" color="muted" />
          <Title as="h1" size="heading-l">
            {title}
          </Title>
          {badge}
        </div>
        {actions && <div className={styles.actions}>{actions}</div>}
      </div>
      {description && (
        <Text size="body-s" color="muted">
          {description}
        </Text>
      )}
    </header>
  );
}
