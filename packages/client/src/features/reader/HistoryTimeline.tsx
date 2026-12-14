import type { ReactElement } from 'react';
import {
  Timeline,
  TimelineAction,
  TimelineItem,
  Empty,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Text,
} from '@docouno/unica';
import { History } from 'lucide-react';
import { useDataPort } from '../../data/ports.js';
import type { NoteRevision } from '../../data/types.js';
import { formatCompactDate, formatExactDateTime, useI18n } from '../../i18n/index.js';
import type { HistorySelection } from './noteViewContext.js';
import styles from './HistoryTimeline.module.css';

export interface HistoryTimelineProps {
  readonly revisions: readonly NoteRevision[];
  readonly total: number;
  readonly selectedId: string | null;
  readonly onSelect: (selection: HistorySelection | null) => void;
}

export function HistoryTimeline({
  revisions,
  total,
  selectedId,
  onSelect,
}: HistoryTimelineProps): ReactElement {
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const newestId = revisions[0]?.revisionId ?? null;
  const versionById = new Map(revisions.map((rev) => [rev.revisionId, rev.version]));

  if (revisions.length === 0) {
    return (
      <div className={styles.emptyWrap} data-testid="history-empty">
        <Empty size="s">
          <EmptyMedia icon={History} color="muted" />
          <EmptyTitle>{t('reader.history.emptyTitle')}</EmptyTitle>
          <EmptyDescription>{t('reader.history.emptyBody')}</EmptyDescription>
        </Empty>
      </div>
    );
  }

  return (
    <div className={styles.timeline} data-testid="note-history">
      <div className={styles.countRow}>
        <Text as="span" size="caption-l" color="muted">
          {t('reader.history.revisionsCount', { count: total })}
        </Text>
      </div>

      <Timeline className={styles.items}>
        {revisions.map((rev) => {
          const isSelected = rev.revisionId === selectedId;
          const hasUnavailableReason =
            rev.unavailableReason !== null && rev.unavailableReason !== undefined;
          const isGap = hasUnavailableReason || rev.restoreAvailability === 'gap';
          const isPartial = rev.restoreAvailability === 'partial';
          const sourceVer = rev.sourceRevisionId
            ? versionById.get(rev.sourceRevisionId)
            : undefined;

          const kindLabel = hasUnavailableReason
            ? t('reader.history.kindUnavailable')
            : rev.kind === 'restore' && sourceVer !== undefined
              ? t('reader.history.kindRestoredFrom', { version: sourceVer })
              : rev.kind === 'write'
                ? t('reader.history.kindEdited')
                : rev.kind === 'external'
                  ? t('reader.history.kindExternal')
                  : rev.kind === 'restore'
                    ? t('reader.history.kindRestored')
                    : rev.kind === 'merge'
                      ? t('reader.history.kindMerged')
                      : t('reader.history.kindDeleted');

          const baseAuthor = hasUnavailableReason
            ? ''
            : rev.author === null
              ? t('reader.history.authorExternal')
              : rev.author.mine
                ? t('reader.history.authorYou')
                : rev.author.agent
                  ? t('reader.history.authorAgent', { name: rev.author.displayName })
                  : rev.author.displayName;

          const availability = hasUnavailableReason
            ? ''
            : rev.contentHash === null && rev.kind !== 'delete'
              ? t('reader.history.bodyUnknown')
              : isPartial
                ? t('reader.history.partial')
                : '';

          return (
            <TimelineItem
              key={rev.revisionId}
              status={
                isGap
                  ? 'warning'
                  : rev.kind === 'delete'
                    ? 'danger'
                    : isSelected
                      ? 'accent'
                      : 'neutral'
              }
              title={
                <TimelineAction
                  aria-pressed={isSelected}
                  className={styles.item}
                  data-kind={rev.kind}
                  data-unavailable={isGap || undefined}
                  onClick={() =>
                    onSelect(
                      isSelected ? null : { revision: rev, isLatest: rev.revisionId === newestId },
                    )
                  }
                  data-testid="history-item"
                >
                  <span className={styles.version}>
                    <span className={styles.versionTag}>{rev.name ?? `v${rev.version}`}</span>
                    <span className={styles.kind} data-kind={isGap ? 'gap' : rev.kind}>
                      {kindLabel}
                    </span>
                  </span>

                  <span className={styles.who}>
                    <bdi>{baseAuthor}</bdi>
                    {availability && <span>{availability}</span>}
                  </span>

                  <span
                    className={styles.when}
                    title={formatExactDateTime(rev.createdAt, bcp47, t)}
                  >
                    {formatCompactDate(rev.createdAt, bcp47, port.nowMs())}
                  </span>

                  {rev.charsAdded !== null || rev.charsRemoved !== null ? (
                    <span className={styles.stats}>
                      {Boolean(rev.charsAdded) && (
                        <span className={styles.added}>+{rev.charsAdded}</span>
                      )}
                      {Boolean(rev.charsRemoved) && (
                        <span className={styles.removed}>−{rev.charsRemoved}</span>
                      )}
                      {!rev.charsAdded && !rev.charsRemoved && (
                        <span className={styles.noChange}>±0</span>
                      )}
                    </span>
                  ) : (
                    <span className={styles.noChange}>—</span>
                  )}
                </TimelineAction>
              }
            />
          );
        })}
      </Timeline>
    </div>
  );
}
