import { useMemo, useRef, useState, type ReactElement } from 'react';
import { Link, useNavigate } from 'react-router';
import {
  Avatar,
  Empty,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  IconButton,
  Menu,
  MenuContent,
  MenuGroup,
  MenuItem,
  MenuLabel,
  MenuSeparator,
  MenuSub,
  MenuSubContent,
  MenuSubTrigger,
  MenuTrigger,
} from '@docouno/unica';
import { Board, BoardCard } from '../../unica-shims/board/board.proto.js';
import {
  CalendarDays,
  ChevronLeft,
  ChevronRight,
  Folder,
  ArrowRight,
  ExternalLink,
  Kanban,
  CircleDashed,
  CircleCheck,
  CircleSlash,
  CircleDot,
  Circle,
  Ellipsis,
  FileText,
} from 'lucide-react';
import { effectiveSlug, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { getOwnFieldTone, getOwnString } from '../../data/safeRecord.js';
import type { DeclaredField, FieldOptionTone, NoteSummary } from '../../data/types.js';
import { formatCompactDate, useI18n } from '../../i18n/index.js';
import styles from './NotaViews.module.css';

const NO_VALUE_KEY = '__none__';

const markers = {
  draft: CircleDashed,
  'in-review': CircleDot,
  accepted: CircleCheck,
  deprecated: CircleSlash,
};
function personColor(handle: string): React.CSSProperties {
  const hue = Array.from(handle).reduce((h, c) => (h * 31 + c.charCodeAt(0)) % 360, 0);
  return { '--person-color': 'oklch(70% 0.13 ' + hue + ')' } as React.CSSProperties;
}

function displayName(value: string) {
  return value.charAt(0).toUpperCase() + value.slice(1).replaceAll('-', ' ');
}

function columnMarker(group: string, col: BoardColumnModel) {
  const Mark =
    group === 'status' && Object.hasOwn(markers, col.key)
      ? markers[col.key as keyof typeof markers]
      : Circle;
  return (
    <Mark
      className={styles.marker}
      data-tone={col.tone}
      aria-hidden="true"
      size={14}
      strokeWidth={2}
    />
  );
}

interface BoardColumnModel {
  readonly key: string;
  readonly value: string | null;
  readonly label: string;
  readonly tone: FieldOptionTone;
  readonly notes: readonly NoteSummary[];
}

export function NotaBoardView({
  notes,
  groupBy,
  fields,
  declaredFields,
  readOnly = false,
  presentation,
  manual,
  orderIds,
  onOrder,
  showType,
  hiddenFields,
  showFolder,
  showTags,
}: {
  readonly notes: readonly NoteSummary[];
  readonly groupBy: string;
  readonly fields: readonly string[];
  readonly declaredFields: readonly DeclaredField[];
  readonly readOnly?: boolean;
  readonly presentation: 'inline' | 'workspace';
  readonly manual: boolean;
  readonly orderIds: readonly string[];
  readonly onOrder: (ids: readonly string[]) => void;
  readonly showType: boolean;
  readonly hiddenFields: ReadonlySet<string>;
  readonly showFolder: boolean;
  readonly showTags: boolean;
}): ReactElement {
  const port = useDataPort();
  const navigate = useNavigate();
  const { bcp47, t } = useI18n();

  const [liveStatus, setLiveStatus] = useState<string>('');
  const boardRootRef = useRef<HTMLDivElement>(null);

  const corpusIds = useMemo(() => new Set(notes.map((n) => n.id)), [notes]);

  const fieldMap = useMemo(
    () => new Map(declaredFields.map((field) => [field.key, field])),
    [declaredFields],
  );
  const groupDecl = fieldMap.get(groupBy);

  const cardFieldKeys = useMemo(() => {
    const set = new Set<string>();
    for (const key of fields) {
      if (key !== groupBy) {
        set.add(key);
      }
    }
    for (const decl of declaredFields) {
      if (decl.card && decl.key !== groupBy) {
        set.add(decl.key);
      }
    }
    return [...set];
  }, [declaredFields, fields, groupBy]);

  const columns = useMemo<readonly BoardColumnModel[]>(() => {
    const byKey = new Map<string, NoteSummary[]>();
    const orderedKeys: string[] = [];

    if (groupDecl?.values) {
      for (const val of groupDecl.values) {
        orderedKeys.push(val);
        byKey.set(val, []);
      }
    }

    const extraKeys = new Set<string>();
    let hasAbsent = false;
    for (const note of notes) {
      const raw = getOwnString(note.fields, groupBy)?.trim();
      if (!raw) {
        hasAbsent = true;
        const bucket = byKey.get(NO_VALUE_KEY) ?? [];
        bucket.push(note);
        byKey.set(NO_VALUE_KEY, bucket);
      } else {
        if (!byKey.has(raw)) {
          extraKeys.add(raw);
          byKey.set(raw, []);
        }
        byKey.get(raw)!.push(note);
      }
    }

    for (const extra of [...extraKeys].sort()) {
      orderedKeys.push(extra);
    }
    if (hasAbsent) {
      orderedKeys.push(NO_VALUE_KEY);
    }

    const ranks = new Map(orderIds.map((id, rank) => [id, rank]));
    return orderedKeys.map((key) => {
      const isAbsent = key === NO_VALUE_KEY;
      const items = [...(byKey.get(key) ?? [])].sort((a, b) => {
        if (manual) {
          const delta = (ranks.get(a.id) ?? ranks.size) - (ranks.get(b.id) ?? ranks.size);
          if (delta) {
            return delta;
          }
        }
        return b.modifiedAt.localeCompare(a.modifiedAt) || a.title.localeCompare(b.title);
      });
      return {
        key,
        value: isAbsent ? null : key,
        label: isAbsent
          ? t('views.noValueColumn')
          : groupBy === 'status' && Object.hasOwn(markers, key)
            ? displayName(key)
            : key,
        tone: isAbsent ? 'neutral' : (getOwnFieldTone(groupDecl?.optionTones, key) ?? 'neutral'),
        notes: items,
      };
    });
  }, [groupBy, groupDecl, notes, t, manual, orderIds]);

  const moveNoteToColumn = (
    noteId: string,
    target: BoardColumnModel,
    restoreFocus = false,
    beforeId?: string | null,
  ): void => {
    if (readOnly || !corpusIds.has(noteId) || manual !== (beforeId !== undefined)) {
      return;
    }
    const original = target.notes.findIndex((n) => n.id === noteId);
    const peers = target.notes.filter((n) => n.id !== noteId);
    const index =
      beforeId === undefined || beforeId === null
        ? peers.length
        : peers.findIndex((n) => n.id === beforeId);
    if (index < 0 || (original >= 0 && (!manual || index === original))) {
      return;
    }

    // In-column order belongs to this view. Only changing groups edits a note.
    const updated =
      original >= 0 ? target.notes[original] : port.updateNoteField(noteId, groupBy, target.value);
    if (updated) {
      if (manual) {
        const ids = peers.map((peer) => peer.id);
        ids.splice(index, 0, noteId);
        onOrder(
          columns.flatMap((c) =>
            c.key === target.key ? ids : c.notes.filter((n) => n.id !== noteId).map((n) => n.id),
          ),
        );
      } else if (orderIds.length) {
        onOrder([noteId, ...orderIds.filter((id) => id !== noteId)]);
      }
      setLiveStatus(
        manual
          ? t('views.positionMoved', {
              title: updated.title,
              column: target.label,
              position: index + 1,
              count: peers.length + 1,
            })
          : t('views.movedToast', { column: target.label }) + ' · ' + updated.title,
      );
      requestAnimationFrame(() => {
        const btn = boardRootRef.current?.querySelector<HTMLElement>(
          `[data-testid="nota-card-menu-${CSS.escape(noteId)}"]`,
        );
        const moved = btn?.closest<HTMLElement>('[data-testid^="nota-board-card-"]');
        // A pointer drop must not pull the reader back to the newest item.
        if (restoreFocus) {
          btn?.focus({ preventScroll: true });
          moved?.scrollIntoView?.({ block: 'nearest', inline: 'nearest' });
        }
        if (moved && !window.matchMedia('(prefers-reduced-motion: reduce)').matches) {
          moved.animate(
            [
              { borderColor: 'var(--fg-muted)', backgroundColor: 'var(--bg-surface-raised)' },
              {
                borderColor: getComputedStyle(moved).borderColor,
                backgroundColor: getComputedStyle(moved).backgroundColor,
              },
            ],
            { duration: 750, easing: 'ease-out' },
          );
        }
      });
    }
  };

  if (columns.length === 0) {
    return (
      <Empty size="s" data-testid="nota-board-empty">
        <EmptyMedia icon={Kanban} color="muted" />
        <EmptyTitle>{t('views.emptyColumnsTitle')}</EmptyTitle>
        <EmptyDescription>{t('views.emptyColumnsBody')}</EmptyDescription>
      </Empty>
    );
  }

  function cardContent(note: NoteSummary, col: BoardColumnModel) {
    const href = noteRoute(note.id, effectiveSlug(note.slug, note.title));
    const actions = !readOnly && (
      <Menu>
        <MenuTrigger asChild>
          <IconButton
            size="s"
            variant="ghost"
            icon={Ellipsis}
            aria-label={t('views.moveCardAria', { title: note.title })}
            data-testid={`nota-card-menu-${note.id}`}
          />
        </MenuTrigger>
        <MenuContent align="end">
          <MenuItem
            icon={ExternalLink}
            onClick={() => {
              Promise.resolve(navigate(href)).catch(() => undefined);
            }}
          >
            {t('views.openNote')}
          </MenuItem>
          <MenuSeparator />
          <MenuGroup>
            <MenuLabel>{t('views.moveToLabel')}</MenuLabel>
            {columns.map((dest) => {
              const peers = dest.notes.filter((candidate) => candidate.id !== note.id);
              if (manual && peers.length > 0) {
                const current = dest.notes.findIndex((candidate) => candidate.id === note.id);
                return (
                  <MenuSub key={dest.key}>
                    <MenuSubTrigger data-testid={`nota-move-${note.id}-to-${dest.key}`}>
                      {dest.label}
                    </MenuSubTrigger>
                    <MenuSubContent backLabel={t('views.orderBack')}>
                      {[...peers, null].map((next, index) => {
                        const label = !next
                          ? t('views.positionEnd')
                          : index === 0
                            ? t('views.positionStart')
                            : t('views.positionBefore', { title: next.title });
                        return (
                          <MenuItem
                            key={next ? 'before-' + next.id : 'end'}
                            disabled={index === current}
                            data-testid={`nota-place-${note.id}-${dest.key}-${index}`}
                            onClick={() => moveNoteToColumn(note.id, dest, true, next?.id ?? null)}
                          >
                            {label}
                          </MenuItem>
                        );
                      })}
                    </MenuSubContent>
                  </MenuSub>
                );
              }
              return (
                <MenuItem
                  key={dest.key}
                  icon={ArrowRight}
                  disabled={dest.key === col.key}
                  onClick={() => moveNoteToColumn(note.id, dest, true, manual ? null : undefined)}
                  data-testid={`nota-move-${note.id}-to-${dest.key}`}
                >
                  {dest.label}
                </MenuItem>
              );
            })}
          </MenuGroup>
        </MenuContent>
      </Menu>
    );
    const labels: ReactElement[] = [];
    const details: ReactElement[] = [];
    const owners: ReactElement[] = [];
    if (showType && note.noteType) {
      details.push(
        <span key="note-type" className={styles.previewFact} title={t('reader.inspector.metaType')}>
          <FileText size={13} aria-hidden="true" />
          {note.noteType === 'adr' ? 'ADR' : displayName(note.noteType)}
        </span>,
      );
    }
    if (showFolder && note.folderPath) {
      details.unshift(
        <span key="folder" className={styles.previewFolder} title={note.folderPath}>
          <Folder size={14} aria-hidden="true" />
          <span>{note.folderPath}</span>
        </span>,
      );
    }
    for (const fieldKey of cardFieldKeys) {
      const value = getOwnString(note.fields, fieldKey);
      if (!value || hiddenFields.has(fieldKey)) {
        continue;
      }
      const field = fieldMap.get(fieldKey);
      const name = field?.label ?? fieldKey;
      if (field?.type === 'user') {
        const handle = value.replace(/^@/, '');
        owners.push(
          <span key={fieldKey} title={name + ' · ' + value} className={styles.owner}>
            <Avatar
              size="2xs"
              alt={name + ' ' + value}
              style={personColor(handle)}
              name={handle}
              fallback={Array.from(handle).slice(0, 2).join('').toUpperCase()}
            />
          </span>,
        );
      } else if (field?.type === 'date') {
        details.push(
          <span key={fieldKey} className={styles.previewDate} title={name + ' ' + value}>
            <CalendarDays size={13} aria-hidden="true" />
            {formatCompactDate(value, bcp47, port.nowMs())}
          </span>,
        );
      } else {
        labels.push(
          <span
            className={styles.fieldLabel}
            data-category={fieldKey === 'area' ? value : undefined}
            data-tone={getOwnFieldTone(field?.optionTones, value)}
            key={'field-' + fieldKey}
            title={name}
          >
            {fieldKey === 'area' ? displayName(value) : value}
          </span>,
        );
      }
    }
    if (showTags && note.tags.length > 0) {
      details.unshift(
        <span key="tags" className={styles.previewTags}>
          {note.tags.map((tag) => (
            <span key={tag} className={styles.tag}>
              #{tag}
            </span>
          ))}
        </span>,
      );
    }
    return (
      <BoardCard
        key={note.id}
        articleProps={{ 'data-testid': 'nota-board-card-' + note.id }}
        cardId={readOnly ? undefined : note.id}
        title={
          <Link draggable={false} to={href}>
            {note.title}
          </Link>
        }
        actions={actions}
        context={labels.length > 0 ? labels : null}
        footer={
          (details.length > 0 || owners.length > 0) && (
            <>
              {details}
              {owners.length > 0 && <span className={styles.owners}>{owners}</span>}
            </>
          )
        }
      />
    );
  }

  return (
    <div ref={boardRootRef} className={styles.boardWrap} data-testid="nota-board-view">
      <div className={styles.srOnly} role="status" aria-live="polite" aria-atomic="true">
        {liveStatus}
      </div>
      <Board
        label={t('views.boardSummary', { columns: columns.length, cards: notes.length })}
        navigation={
          presentation === 'workspace'
            ? {
                jump: t('views.jumpToColumn'),
                previous: { icon: ChevronLeft },
                next: { icon: ChevronRight },
              }
            : undefined
        }
        order={manual ? 'manual' : 'sorted'}
        onMove={
          readOnly
            ? undefined
            : (noteId, key, beforeId) => {
                const target = columns.find((col) => col.key === key);
                if (target) {
                  moveNoteToColumn(noteId, target, false, beforeId);
                }
              }
        }
        columns={columns.map((col) => ({
          id: col.key,
          title: col.label,
          status: col.tone,
          marker: columnMarker(groupBy, col),
          cards: col.notes.map((note) => cardContent(note, col)),
          sectionProps: { 'data-testid': 'nota-board-col-' + col.key },
        }))}
      />
    </div>
  );
}
