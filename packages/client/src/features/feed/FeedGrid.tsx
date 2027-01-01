import { useId, type CSSProperties, type ReactElement } from 'react';
import { Link } from 'react-router';
import { Badge, Card, CardTitle } from '@docouno/unica';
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

export function FeedGrid({
  groups,
  groupMode,
  sort,
  cols,
  mobile,
  declarations,
}: {
  readonly groups: readonly FeedGroupBucket[];
  readonly groupMode: FeedGroup;
  readonly sort: FeedSort;
  readonly cols: FeedCols;
  readonly mobile: boolean;
  readonly declarations: readonly DeclaredField[];
}): ReactElement {
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const idPrefix = useId();
  const lines = mobile ? LINES_BY_COLS[3] : LINES_BY_COLS[cols];
  const gridModeClass = mobile
    ? styles.gridMobile
    : cols === 1
      ? styles.gridCols1
      : cols === 5
        ? styles.gridCols5
        : styles.gridCols3;

  return (
    <div
      style={{ '--feed-lines': lines } as CSSProperties}
      data-testid="feed-grid"
      data-cols={mobile ? 'mobile' : String(cols)}
    >
      {groups.map((bucket) => (
        <section key={bucket.key || 'all'} className={styles.gridGroup}>
          {groupMode !== 'off' && (
            <h2 className={styles.sectionTitle}>
              {formatFeedGroupHeading(groupMode, bucket.key, bcp47, t)}
            </h2>
          )}

          <div className={`${styles.grid} ${gridModeClass}`}>
            {bucket.items.map((note) => {
              const fields = resolveCardFields(note, declarations);
              const showType = Boolean(note.noteType && note.noteType !== 'note');
              const tagBudget = Math.max(0, 4 - fields.length - (showType ? 1 : 0));
              const visibleTags = note.tags.slice(0, tagBudget);
              const dateIso = sort === 'created' ? note.createdAt : note.modifiedAt;
              const dateLabel = formatCompactDate(dateIso, bcp47, port.nowMs());
              const snippet = resolveNoteSnippet(note, t);
              const cardClass = note.coverArt
                ? `${styles.cardLink} ${styles.cardWithCover}`
                : styles.cardLink;
              const titleId = `${idPrefix}-${note.id}`;

              return (
                <Card
                  key={note.id}
                  asChild
                  size="m"
                  variant="outline"
                  aria-labelledby={titleId}
                  className={cardClass}
                >
                  <Link
                    to={noteRoute(note.id, effectiveSlug(note.slug, note.title))}
                    data-testid="feed-item"
                    data-id={note.id}
                  >
                    {note.coverArt && (
                      <NoteCoverGraphic art={note.coverArt} className={styles.cardCover} />
                    )}

                    <span className={styles.cardBody}>
                      <CardTitle as="h3" id={titleId} className={styles.cardTitle}>
                        {note.title}
                      </CardTitle>
                      {snippet && <span className={styles.cardSnippet}>{snippet}</span>}
                    </span>

                    <span className={styles.cardMetaRow}>
                      <span className={styles.dateChip} data-testid="feed-date-chip">
                        {dateLabel}
                      </span>
                      {showType && (
                        <span className={styles.cardMetaChip}>
                          <Badge size="s" status="neutral" title={t('feed.card.typeTitle')}>
                            {note.noteType}
                          </Badge>
                        </span>
                      )}
                      {fields.map((field) => (
                        <span key={field.key} className={styles.cardMetaChip}>
                          <Badge
                            size="s"
                            status={field.tone}
                            title={`${field.fieldLabel}: ${field.value}`}
                          >
                            {field.value}
                          </Badge>
                        </span>
                      ))}
                      {visibleTags.map((tag) => (
                        <span key={tag} className={styles.cardMetaChip}>
                          <Badge size="s" status="neutral">
                            #{tag}
                          </Badge>
                        </span>
                      ))}
                    </span>
                  </Link>
                </Card>
              );
            })}
          </div>
        </section>
      ))}
    </div>
  );
}
