import type { ReactElement, ReactNode } from 'react';
import { Card, Text, Title } from '@docouno/unica';
import styles from './SettingsPrimitives.module.css';

export function SettingsPageColumn({
  title,
  description,
  actions,
  testId,
  children,
}: {
  readonly title: string;
  readonly description?: string;
  readonly actions?: ReactNode;
  readonly testId?: string;
  readonly children: ReactNode;
}): ReactElement {
  return (
    <div className={styles.column} data-testid={testId}>
      <header className={styles.pageHeader}>
        <div className={styles.pageHeading}>
          <Title as="h1" size="heading-m">
            {title}
          </Title>
          {description && (
            <Text size="body-s" color="muted">
              {description}
            </Text>
          )}
        </div>
        {actions && <div className={styles.pageActions}>{actions}</div>}
      </header>
      <div className={styles.sections}>{children}</div>
    </div>
  );
}

export function SettingsSection({
  title,
  description,
  actions,
  variant = 'plate',
  danger = false,
  testId,
  children,
}: {
  readonly title: string;
  readonly description?: string;
  readonly actions?: ReactNode;
  readonly variant?: 'plate' | 'plain';
  readonly danger?: boolean;
  readonly testId?: string;
  readonly children: ReactNode;
}): ReactElement {
  return (
    <section className={styles.section} data-testid={testId}>
      <div className={styles.sectionHeader}>
        <div className={styles.sectionCopy}>
          <Title as="h2" size="body-m" weight="semibold" color={danger ? 'danger' : 'primary'}>
            {title}
          </Title>
          {description && (
            <Text size="body-xs" color="muted">
              {description}
            </Text>
          )}
        </div>
        {actions && <div className={styles.sectionActions}>{actions}</div>}
      </div>
      {variant === 'plate' ? (
        <Card
          size="m"
          variant="outline"
          status={danger ? 'danger' : 'neutral'}
          className={styles.plate}
        >
          {children}
        </Card>
      ) : (
        children
      )}
    </section>
  );
}

export function SettingsRowSlot({ children }: { readonly children: ReactNode }): ReactElement {
  return <div className={styles.rowSlot}>{children}</div>;
}
