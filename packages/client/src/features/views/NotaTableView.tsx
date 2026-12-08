import { useMemo, useState, type ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Badge,
  Empty,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Table,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableHeader,
  TableRow,
  Text,
  type TableSortDirection,
} from '@docouno/unica';
import { Table2 } from 'lucide-react';
import { effectiveSlug, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { getOwnFieldTone, getOwnString } from '../../data/safeRecord.js';
import type { DeclaredField, NoteSummary } from '../../data/types.js';
import { formatCompactDate, useI18n } from '../../i18n/index.js';
import styles from './NotaViews.module.css';

const SORT_TITLE = '__title';
const SORT_FOLDER = '__folder';
const SORT_MODIFIED = '__modified';

export function NotaTableView({
  notes,
  fields,
  declaredFields,
}: {
  readonly notes: readonly NoteSummary[];
  readonly fields: readonly string[];
  readonly declaredFields: readonly DeclaredField[];
}): ReactElement {
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const [sortCol, setSortCol] = useState<string>(SORT_MODIFIED);
  const [sortDir, setSortDir] = useState<'ascending' | 'descending'>('descending');

  const fieldMap = useMemo(
    () => new Map(declaredFields.map((field) => [field.key, field])),
    [declaredFields],
  );

  const visibleFields = useMemo(() => {
    if (fields.length > 0) {
      return fields;
    }
    return declaredFields.filter((f) => f.card).map((f) => f.key);
  }, [declaredFields, fields]);

  const toggleSort = (col: string): void => {
    if (sortCol === col) {
      setSortDir((prev) => (prev === 'ascending' ? 'descending' : 'ascending'));
    } else {
      setSortCol(col);
      setSortDir(col === SORT_MODIFIED ? 'descending' : 'ascending');
    }
  };

  const dirFor = (col: string): TableSortDirection => (sortCol === col ? sortDir : 'none');

  const sortedNotes = useMemo(() => {
    const dir = sortDir === 'ascending' ? 1 : -1;
    return [...notes].sort((a, b) => {
      if (sortCol === SORT_TITLE) {
        return a.title.localeCompare(b.title) * dir;
      }
      if (sortCol === SORT_FOLDER) {
        return a.folderPath.localeCompare(b.folderPath) * dir || a.title.localeCompare(b.title);
      }
      if (sortCol === SORT_MODIFIED) {
        return a.modifiedAt.localeCompare(b.modifiedAt) * dir || a.title.localeCompare(b.title);
      }
      const fieldKey = sortCol.startsWith('field:') ? sortCol.slice('field:'.length) : sortCol;
      const av = getOwnString(a.fields, fieldKey)?.trim() ?? '';
      const bv = getOwnString(b.fields, fieldKey)?.trim() ?? '';
      // Keep unset cells at the bottom regardless of sort direction.
      if (!av && bv) {
        return 1;
      }
      if (av && !bv) {
        return -1;
      }
      return av.localeCompare(bv) * dir || a.title.localeCompare(b.title);
    });
  }, [notes, sortCol, sortDir]);

  if (sortedNotes.length === 0) {
    return (
      <Empty size="s" data-testid="nota-table-empty">
        <EmptyMedia icon={Table2} color="muted" />
        <EmptyTitle>{t('views.emptyRowsTitle')}</EmptyTitle>
        <EmptyDescription>{t('views.emptyRowsBody')}</EmptyDescription>
      </Empty>
    );
  }

  return (
    <div className={styles.tableWrap} data-testid="nota-table-view">
      <TableContainer
        aria-label={t('views.tableCaption')}
        className="unica-scrollbar unica-scrollbar--compact"
      >
        <Table size="m" stickyHeader>
          <TableHeader>
            <TableRow>
              <TableHead
                className={styles.tableHeadCell}
                onSort={() => toggleSort(SORT_TITLE)}
                sortDirection={dirFor(SORT_TITLE)}
              >
                {t('views.colTitle')}
              </TableHead>
              <TableHead
                className={styles.tableHeadCell}
                onSort={() => toggleSort(SORT_FOLDER)}
                sortDirection={dirFor(SORT_FOLDER)}
              >
                {t('views.colFolder')}
              </TableHead>
              {visibleFields.map((key) => {
                const colId = `field:${key}`;
                return (
                  <TableHead
                    key={key}
                    className={styles.tableHeadCell}
                    onSort={() => toggleSort(colId)}
                    sortDirection={dirFor(colId)}
                  >
                    {fieldMap.get(key)?.label ?? key}
                  </TableHead>
                );
              })}
              <TableHead className={styles.tableHeadCell}>{t('views.colTags')}</TableHead>
              <TableHead
                align="end"
                className={styles.tableHeadCell}
                onSort={() => toggleSort(SORT_MODIFIED)}
                sortDirection={dirFor(SORT_MODIFIED)}
              >
                {t('views.colModified')}
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {sortedNotes.map((note) => (
              <TableRow key={note.id} data-testid={`nota-table-row-${note.id}`}>
                <TableCell className={styles.tableNoteCell}>
                  <Link
                    to={noteRoute(note.id, effectiveSlug(note.slug, note.title))}
                    className={styles.tableNoteLink}
                  >
                    {note.title}
                  </Link>
                </TableCell>
                <TableCell className={styles.tableCompactCell}>
                  <span className={styles.tableFolder}>{note.folderPath || '/'}</span>
                </TableCell>
                {visibleFields.map((key) => {
                  const val = getOwnString(note.fields, key);
                  const decl = fieldMap.get(key);
                  if (!val) {
                    return (
                      <TableCell key={key} className={styles.tableCompactCell}>
                        <Text as="span" size="caption-l" color="subtle">
                          —
                        </Text>
                      </TableCell>
                    );
                  }
                  const tone = getOwnFieldTone(decl?.optionTones, val);
                  return (
                    <TableCell key={key} className={styles.tableCompactCell}>
                      {decl?.type === 'enum' ? (
                        <Badge size="s" status={tone ?? 'neutral'}>
                          {val}
                        </Badge>
                      ) : (
                        <Text as="span" size="body-s" color="secondary">
                          {val}
                        </Text>
                      )}
                    </TableCell>
                  );
                })}
                <TableCell className={styles.tableCompactCell}>
                  <div className={styles.tableTags}>
                    {note.tags.slice(0, 2).map((tag) => (
                      <Badge key={tag} size="s" status="neutral">
                        #{tag}
                      </Badge>
                    ))}
                  </div>
                </TableCell>
                <TableCell align="end" className={styles.tableCompactCell}>
                  <Text as="span" size="caption-l" color="subtle" className={styles.tabular}>
                    {formatCompactDate(note.modifiedAt, bcp47, port.nowMs())}
                  </Text>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </TableContainer>
    </div>
  );
}
