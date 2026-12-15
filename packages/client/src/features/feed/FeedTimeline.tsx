import type { CSSProperties, ReactElement } from 'react';
import { Link } from 'react-router';
import { Badge } from '@docouno/unica';
import { effectiveSlug, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type {
  DeclaredField,
  FeedCols,
  FeedGroup,
  FeedGroupBucket,
  FeedSort,
} from '../../data/types.js';
import { formatCompactDate, useI18n } from '../../i18n/index.js';
import { formatFeedGroupHeading, resolveCardFields, resolveNoteSnippet } from './feedMeta.js';
import { NoteCoverGraphic } from './NoteCoverGraphic.js';
import styles from './Feed.module.css';

const LINES_BY_COLS: Record<FeedCols, number> = { 1: 12, 3: 6, 5: 2 };

export function FeedTimeline({
  groups,
  groupMode,
  sort,
  cols,
  declarations,
}: {
  readonly groups: readonly FeedGroupBucket[];
  readonly groupMode: FeedGroup;
  readonly sort: FeedSort;
  readonly cols: FeedCols;
  readonly declarations: readonly DeclaredField[];
}): ReactElement {
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const lines = LINES_BY_COLS[cols];
  const showDate = groupMode !== 'day';

  return (
    <div
      className={cols === 5 ? `${styles.timeline} ${styles.timelineSmall}` : styles.timeline}
      style={{ '--feed-lines': lines } as CSSProperties}
      data-testid="feed-timeline"
    >
      {groups.map((bucket) => (
        <section key={bucket.key || 'all'} className={styles.timelineGroup}>
          {groupMode !== 'off' && (
            <div className={styles.timelineGroupHeading}>
              <h2 className={styles.timelineGroupLabel}>
                {formatFeedGroupHeading(groupMode, bucket.key, bcp47, t)}
              </h2>
            </div>
          )}

          {bucket.items.map((note, idx) => {
            const fields = resolveCardFields(note, declarations);
            const showType = Boolean(note.noteType && note.noteType !== 'note');
            const tagBudget = Math.max(0, 4 - fields.length - (showType ? 1 : 0));
            const visibleTags = note.tags.slice(0, tagBudget);
            const dateIso = sort === 'created' ? note.createdAt : note.modifiedAt;
            const dateLabel = formatCompactDate(dateIso, bcp47, port.nowMs());
            const snippet = resolveNoteSnippet(note, t);
            const rowClass =
              idx > 0 ? `${styles.timelineRow} ${styles.timelineRowWithRule}` : styles.timelineRow;

            return (
              <Link
                key={note.id}
                to={noteRoute(note.id, effectiveSlug(note.slug, note.title))}
                className={rowClass}
                data-testid="feed-item"
                data-id={note.id}
              >
                <div className={styles.timelineGutter}>
                  {showDate && (
                    <span className={styles.timelineDate} data-testid="feed-date-chip">
                      {dateLabel}
                    </span>
                  )}
                  {note.coverArt && (
                    <NoteCoverGraphic art={note.coverArt} className={styles.timelineThumb} />
                  )}
                </div>

                <div className={styles.timelineMain}>
                  <div className={styles.timelineHead}>
                    <span className={styles.timelineTitle}>{note.title}</span>
                    <span className={styles.timelineBadges}>
                      {showType && (
                        <Badge size="s" status="neutral" title={t('feed.card.typeTitle')}>
                          {note.noteType}
                        </Badge>
                      )}
                      {fields.map((field) => (
                        <Badge
                          key={field.key}
                          size="s"
                          status={field.tone}
                          title={`${field.fieldLabel}: ${field.value}`}
                        >
                          {field.value}
                        </Badge>
                      ))}
                      {visibleTags.map((tag) => (
                        <Badge key={tag} size="s" status="neutral">
                          #{tag}
                        </Badge>
                      ))}
                    </span>
                  </div>
                  {snippet && <span className={styles.cardSnippet}>{snippet}</span>}
                </div>
              </Link>
            );
          })}
        </section>
      ))}
    </div>
  );
}
