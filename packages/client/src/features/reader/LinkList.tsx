import type { ReactElement } from 'react';
import { Empty, EmptyDescription, EmptyMedia, EmptyTitle, Icon, Tooltip } from '@docouno/unica';
import { Link2, Plus } from 'lucide-react';
import type { NoteLinkRef } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import styles from './LinkList.module.css';

export interface LinkListProps {
  readonly kind: 'links' | 'backlinks';
  readonly items: readonly NoteLinkRef[];
  readonly onOpenNote: (noteId: string) => void;
  readonly onCreateFromGhost: (title: string) => void;
}

export function LinkList({
  kind,
  items,
  onOpenNote,
  onCreateFromGhost,
}: LinkListProps): ReactElement {
  const { t } = useI18n();

  if (items.length === 0) {
    return (
      <div className={styles.emptyWrap} data-testid={`${kind}-empty`}>
        <Empty size="s">
          <EmptyMedia icon={Link2} color="muted" />
          <EmptyTitle>
            {kind === 'links'
              ? t('reader.inspector.linksEmptyTitle')
              : t('reader.inspector.backlinksEmptyTitle')}
          </EmptyTitle>
          <EmptyDescription>
            {kind === 'links'
              ? t('reader.inspector.linksEmptyBody')
              : t('reader.inspector.backlinksEmptyBody')}
          </EmptyDescription>
        </Empty>
      </div>
    );
  }

  return (
    <ul className={styles.list} data-testid={`${kind}-list`}>
      {items.map((item) => {
        const relation = item.relation ?? 'links-to';
        const isGhost = Boolean(item.ghost);
        const creatable = isGhost && Boolean(item.creatable);
        const button = (
          <button
            type="button"
            className={styles.itemButton}
            data-ghost={isGhost || undefined}
            disabled={isGhost && !creatable}
            onClick={() => {
              if (isGhost) {
                if (creatable) {
                  onCreateFromGhost(item.title);
                }
              } else {
                onOpenNote(item.id);
              }
            }}
            data-testid={`${kind}-item`}
          >
            <span className={styles.relationRow}>
              <span className={styles.relation}>{relation}</span>
              {creatable && (
                <span className={styles.ghostCue} aria-hidden="true">
                  <Icon icon={Plus} size="s" color="muted" />
                </span>
              )}
            </span>
            <span className={styles.title}>{item.title}</span>
          </button>
        );

        return (
          <li key={`${item.id}|${relation}`} className={styles.item}>
            {isGhost ? (
              <Tooltip
                label={
                  creatable
                    ? t('reader.inspector.ghostHint')
                    : t('reader.inspector.ghostUnavailable')
                }
              >
                {button}
              </Tooltip>
            ) : (
              button
            )}
          </li>
        );
      })}
    </ul>
  );
}
