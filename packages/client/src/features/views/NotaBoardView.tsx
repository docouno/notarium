import { useMemo, useRef, useState, type ReactElement } from 'react';
import { Link, useNavigate } from 'react-router';
import {
  Badge,
  Card,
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
  MenuTrigger,
  Select,
  useToast,
} from '@docouno/unica';
import { ArrowRight, ExternalLink, Kanban, MoreVertical } from 'lucide-react';
import { effectiveSlug, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { getOwnFieldTone, getOwnString } from '../../data/safeRecord.js';
import type { DeclaredField, FieldOptionTone, NoteSummary } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import styles from './NotaViews.module.css';

const NO_VALUE_KEY = '__none__';
const DRAG_MIME = 'text/notarium-note-id';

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
}: {
  readonly notes: readonly NoteSummary[];
  readonly groupBy: string;
  readonly fields: readonly string[];
  readonly declaredFields: readonly DeclaredField[];
  readonly readOnly?: boolean;
}): ReactElement {
  const port = useDataPort();
  const toast = useToast();
  const navigate = useNavigate();
  const { t } = useI18n();

  const [draggingId, setDraggingId] = useState<string | null>(null);
  const [dropTargetKey, setDropTargetKey] = useState<string | null>(null);
  const [jumpValue, setJumpValue] = useState<string>('');
  const [liveStatus, setLiveStatus] = useState<string>('');
  const colRefs = useRef<Map<string, HTMLElement>>(new Map());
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

    return orderedKeys.map((key) => {
      const isAbsent = key === NO_VALUE_KEY;
      const items = [...(byKey.get(key) ?? [])].sort(
        (a, b) => b.modifiedAt.localeCompare(a.modifiedAt) || a.title.localeCompare(b.title),
      );
      return {
        key,
        value: isAbsent ? null : key,
        label: isAbsent ? t('views.noValueColumn') : key,
        tone: isAbsent ? 'neutral' : (getOwnFieldTone(groupDecl?.optionTones, key) ?? 'neutral'),
        notes: items,
      };
    });
  }, [groupBy, groupDecl, notes, t]);

  const moveNoteToColumn = (
    noteId: string,
    target: BoardColumnModel,
    restoreFocus = false,
  ): void => {
    if (readOnly || !corpusIds.has(noteId)) {
      return;
    }
    const updated = port.updateNoteField(noteId, groupBy, target.value);
    if (updated) {
      const msg = `${t('views.movedToast', { column: target.label })}: ${updated.title}`;
      setLiveStatus(msg);
      toast.show({
        title: t('views.movedToast', { column: target.label }),
        description: updated.title,
        status: 'info',
      });
      if (restoreFocus) {
        requestAnimationFrame(() => {
          const btn = boardRootRef.current?.querySelector<HTMLElement>(
            `[data-testid="nota-card-menu-${CSS.escape(noteId)}"]`,
          );
          btn?.focus();
        });
      }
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

  return (
    <div ref={boardRootRef} className={styles.boardWrap} data-testid="nota-board-view">
      <div className={styles.srOnly} role="status" aria-live="polite" aria-atomic="true">
        {liveStatus}
      </div>

      <div className={styles.mobileJump}>
        <Select
          size="s"
          aria-label={t('views.jumpToColumn')}
          placeholder={t('views.jumpToColumn')}
          value={jumpValue}
          onValueChange={(colKey) => {
            if (!colKey) {
              return;
            }
            colRefs.current
              .get(colKey)
              ?.scrollIntoView({ behavior: 'smooth', inline: 'start', block: 'nearest' });
            setJumpValue('');
          }}
          options={columns.map((col) => ({
            value: col.key,
            label: `${col.label} (${col.notes.length})`,
          }))}
        />
      </div>

      <div className={`${styles.boardStrip} unica-scrollbar unica-scrollbar--compact`}>
        {columns.map((col) => (
          <section
            key={col.key}
            ref={(el) => {
              if (el) {
                colRefs.current.set(col.key, el);
              } else {
                colRefs.current.delete(col.key);
              }
            }}
            className={styles.column}
            aria-label={`${col.label} (${col.notes.length})`}
            data-drop-active={dropTargetKey === col.key ? 'true' : undefined}
            data-testid={`nota-board-col-${col.key}`}
            onDragOver={(event) => {
              if (readOnly) {
                return;
              }
              const types = Array.from(event.dataTransfer.types ?? []);
              if (!draggingId && !types.includes(DRAG_MIME)) {
                return;
              }
              event.preventDefault();
              event.dataTransfer.dropEffect = 'move';
              if (dropTargetKey !== col.key) {
                setDropTargetKey(col.key);
              }
            }}
            onDragLeave={(event) => {
              if (!event.currentTarget.contains(event.relatedTarget as Node | null)) {
                setDropTargetKey((prev) => (prev === col.key ? null : prev));
              }
            }}
            onDrop={(event) => {
              event.preventDefault();
              setDropTargetKey(null);
              const fallbackId = draggingId;
              setDraggingId(null);
              if (readOnly) {
                return;
              }
              const noteId = event.dataTransfer.getData(DRAG_MIME) || fallbackId;
              if (!noteId || !corpusIds.has(noteId)) {
                return;
              }
              const alreadyHere = col.notes.some((n) => n.id === noteId);
              if (!alreadyHere) {
                moveNoteToColumn(noteId, col, false);
              }
            }}
          >
            <header className={styles.columnHeader} data-tone={col.tone}>
              <div className={styles.columnTitleGroup}>
                <h3 className={styles.columnHeading}>{col.label}</h3>
                <span className={styles.columnCount}>{col.notes.length}</span>
              </div>
            </header>

            <div className={styles.columnCards}>
              {col.notes.length === 0 ? (
                <div className={styles.emptyDropSlot}>—</div>
              ) : (
                col.notes.map((note) => {
                  const href = noteRoute(note.id, effectiveSlug(note.slug, note.title));
                  return (
                    <Card
                      key={note.id}
                      variant="outline"
                      size="s"
                      className={styles.boardCard}
                      draggable={!readOnly}
                      data-draggable={!readOnly ? 'true' : undefined}
                      data-dragging={draggingId === note.id ? 'true' : undefined}
                      data-testid={`nota-board-card-${note.id}`}
                      onDragStart={(event) => {
                        if (readOnly) {
                          return;
                        }
                        event.dataTransfer.setData(DRAG_MIME, note.id);
                        event.dataTransfer.effectAllowed = 'move';
                        setDraggingId(note.id);
                      }}
                      onDragEnd={() => {
                        setDraggingId(null);
                        setDropTargetKey(null);
                      }}
                    >
                      <div className={styles.cardTop}>
                        <Link to={href} draggable={false} className={styles.cardTitleLink}>
                          {note.title}
                        </Link>
                        {!readOnly && (
                          <Menu>
                            <MenuTrigger asChild>
                              <IconButton
                                size="s"
                                variant="ghost"
                                icon={MoreVertical}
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
                                {columns.map((dest) => (
                                  <MenuItem
                                    key={dest.key}
                                    icon={ArrowRight}
                                    disabled={dest.key === col.key}
                                    onClick={() => moveNoteToColumn(note.id, dest, true)}
                                    data-testid={`nota-move-${note.id}-to-${dest.key}`}
                                  >
                                    {dest.label}
                                  </MenuItem>
                                ))}
                              </MenuGroup>
                            </MenuContent>
                          </Menu>
                        )}
                      </div>

                      {note.folderPath && (
                        <div className={styles.cardFolder}>{note.folderPath}</div>
                      )}

                      {(cardFieldKeys.some((k) => Boolean(getOwnString(note.fields, k))) ||
                        note.tags.length > 0) && (
                        <div className={styles.cardBadges}>
                          {cardFieldKeys.map((fieldKey) => {
                            const val = getOwnString(note.fields, fieldKey);
                            if (!val) {
                              return null;
                            }
                            const decl = fieldMap.get(fieldKey);
                            const tone = getOwnFieldTone(decl?.optionTones, val) ?? 'neutral';
                            return (
                              <Badge
                                key={fieldKey}
                                size="s"
                                status={tone}
                                title={decl?.label ?? fieldKey}
                              >
                                {val}
                              </Badge>
                            );
                          })}
                          {note.tags.slice(0, 2).map((tag) => (
                            <Badge key={tag} size="s" status="neutral">
                              #{tag}
                            </Badge>
                          ))}
                        </div>
                      )}
                    </Card>
                  );
                })
              )}
            </div>
          </section>
        ))}
      </div>
    </div>
  );
}
