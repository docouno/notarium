import { useEffect, useMemo, useRef, useState, type ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Badge,
  Code,
  DatePicker,
  IconButton,
  Input,
  Popover,
  PopoverContent,
  PopoverTrigger,
  Select,
  Text,
  Tooltip,
} from '@docouno/unica';
import { Check, Copy, Plus, X } from 'lucide-react';
import { feedRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { getOwnString } from '../../data/safeRecord.js';
import type { DeclaredField, NoteDocument, TagFacetEntry } from '../../data/types.js';
import { formatCompactDate, formatExactDateTime, useI18n } from '../../i18n/index.js';
import styles from './MetaPanel.module.css';

const EMPTY_OPTION = '__none__';

function TextFieldEditor({
  fieldKey,
  value,
  ariaLabel,
  placeholder,
  onCommit,
}: {
  readonly fieldKey: string;
  readonly value: string;
  readonly ariaLabel: string;
  readonly placeholder: string;
  readonly onCommit: (next: string | null) => void;
}): ReactElement {
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState(value);
  const [syncedValue, setSyncedValue] = useState(value);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const cancelRef = useRef(false);

  if (syncedValue !== value) {
    setSyncedValue(value);
    setDraft(value);
  }

  const restoreTriggerFocus = (): void => {
    window.requestAnimationFrame(() => {
      triggerRef.current?.focus();
    });
  };

  if (!editing) {
    return (
      <button
        ref={triggerRef}
        type="button"
        className={styles.inlineTextTrigger}
        data-empty={value ? undefined : ''}
        aria-label={ariaLabel}
        title={value || undefined}
        onClick={() => {
          cancelRef.current = false;
          setDraft(value);
          setEditing(true);
        }}
        data-testid={`meta-field-${fieldKey}`}
      >
        <span className={styles.inlineTextLabel}>{value || placeholder}</span>
      </button>
    );
  }

  return (
    <Input
      size="s"
      variant="ghost"
      autoFocus
      value={draft}
      placeholder={placeholder}
      aria-label={ariaLabel}
      data-testid={`meta-field-${fieldKey}-input`}
      onChange={(event) => setDraft(event.currentTarget.value)}
      onBlur={() => {
        if (cancelRef.current) {
          cancelRef.current = false;
          setEditing(false);
          return;
        }
        const trimmed = draft.trim();
        if (trimmed !== value) {
          onCommit(trimmed || null);
        }
        setEditing(false);
      }}
      onKeyDown={(event) => {
        if (event.key === 'Enter') {
          event.preventDefault();
          const trimmed = draft.trim();
          if (trimmed !== value) {
            onCommit(trimmed || null);
          }
          cancelRef.current = true;
          setEditing(false);
          restoreTriggerFocus();
        } else if (event.key === 'Escape') {
          event.preventDefault();
          cancelRef.current = true;
          setDraft(value);
          setEditing(false);
          restoreTriggerFocus();
        }
      }}
    />
  );
}

export interface MetaPanelProps {
  readonly note: NoteDocument;
  readonly schema: readonly DeclaredField[];
  readonly availableTags: readonly TagFacetEntry[];
  readonly onUpdateField: (key: string, value: string | null) => void;
  readonly onUpdateTags: (tags: readonly string[]) => void;
}

export function MetaPanel({
  note,
  schema,
  availableTags,
  onUpdateField,
  onUpdateTags,
}: MetaPanelProps): ReactElement {
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const [copiedPath, setCopiedPath] = useState(false);
  const [tagPickerOpen, setTagPickerOpen] = useState(false);
  const [tagQuery, setTagQuery] = useState('');
  const tagInputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!tagPickerOpen) {
      return;
    }
    const frame = window.requestAnimationFrame(() => {
      tagInputRef.current?.focus();
    });
    return () => window.cancelAnimationFrame(frame);
  }, [tagPickerOpen]);

  const handleCopyPath = (): void => {
    const clipboard = navigator.clipboard;
    if (clipboard) {
      clipboard.writeText(note.filePath).catch(() => {});
    }
    setCopiedPath(true);
    window.setTimeout(() => setCopiedPath(false), 1500);
  };

  const assignedSet = useMemo(
    () => new Set(note.tags.map((tag) => tag.toLowerCase())),
    [note.tags],
  );

  const normalizedQuery = tagQuery.trim().replace(/^#+/, '').toLowerCase();

  const matchingTags = useMemo(() => {
    const candidates = availableTags.filter((entry) => !assignedSet.has(entry.tag.toLowerCase()));
    if (!normalizedQuery) {
      return candidates.slice(0, 12);
    }
    return candidates
      .filter((entry) => entry.tag.toLowerCase().includes(normalizedQuery))
      .slice(0, 12);
  }, [assignedSet, availableTags, normalizedQuery]);

  const canCreateQuery =
    normalizedQuery.length > 0 &&
    !assignedSet.has(normalizedQuery) &&
    !matchingTags.some((entry) => entry.tag.toLowerCase() === normalizedQuery);

  const addTag = (raw: string): void => {
    const cleaned = raw.trim().replace(/^#+/, '');
    if (!cleaned || assignedSet.has(cleaned.toLowerCase())) {
      return;
    }
    onUpdateTags([...note.tags, cleaned]);
    setTagQuery('');
    tagInputRef.current?.focus();
  };

  const removeTag = (target: string): void => {
    onUpdateTags(note.tags.filter((tag) => tag !== target));
  };

  return (
    <div className={styles.panel} data-testid="meta-panel">
      <div className={styles.row} data-field="type">
        <span className={styles.label}>{t('reader.inspector.metaType')}</span>
        <div className={styles.value}>
          <Badge size="s" status="neutral">
            {note.noteType ?? 'note'}
          </Badge>
        </div>
      </div>

      {schema.map((field) => {
        const raw = getOwnString(note.fields, field.key) ?? '';
        return (
          <div key={field.id} className={styles.row} data-field={field.key}>
            <span className={styles.label}>{field.label}</span>
            <div className={styles.value}>
              {field.type === 'enum' && field.values ? (
                <Select
                  size="s"
                  variant="ghost"
                  width="auto"
                  aria-label={field.label}
                  value={raw || EMPTY_OPTION}
                  onValueChange={(next) =>
                    onUpdateField(field.key, next === EMPTY_OPTION ? null : next)
                  }
                  options={[
                    { value: EMPTY_OPTION, label: '—' },
                    ...field.values.map((option) => ({ value: option, label: option })),
                  ]}
                  data-testid={`meta-field-${field.key}`}
                />
              ) : field.type === 'date' ? (
                <DatePicker
                  size="s"
                  variant="ghost"
                  clearable
                  className={raw ? styles.dateCompactFilled : styles.dateCompactEmpty}
                  value={raw || null}
                  aria-label={field.label}
                  onValueChange={(next) => onUpdateField(field.key, next)}
                  data-testid={`meta-field-${field.key}`}
                />
              ) : (
                <TextFieldEditor
                  fieldKey={field.key}
                  value={raw}
                  ariaLabel={field.label}
                  placeholder="—"
                  onCommit={(next) => onUpdateField(field.key, next)}
                />
              )}
            </div>
          </div>
        );
      })}

      <div className={styles.row} data-field="class">
        <span className={styles.label}>{t('reader.inspector.metaClass')}</span>
        <div className={styles.value}>
          <Badge size="s" status="neutral">
            {note.noteClass ?? 'user'}
          </Badge>
        </div>
      </div>

      {note.pinnedToAgent && (
        <div className={styles.row} data-field="agent-context">
          <span className={styles.label}>{t('reader.inspector.metaAgentContext')}</span>
          <div className={styles.value}>
            <Badge size="s" status="info" data-testid="meta-agent-pinned">
              {t('reader.inspector.metaPinned')}
            </Badge>
          </div>
        </div>
      )}

      <div className={styles.row} data-field="file">
        <span className={styles.label}>{t('reader.inspector.metaFile')}</span>
        <div className={styles.fileValue}>
          <Text as="span" size="caption-l" className={styles.fileCodeWrap} title={note.filePath}>
            <Code className={styles.fileCode}>{note.filePath}</Code>
          </Text>
          <Tooltip
            label={copiedPath ? t('reader.inspector.copiedPath') : t('reader.inspector.copyPath')}
          >
            <IconButton
              size="s"
              variant="ghost"
              icon={copiedPath ? Check : Copy}
              aria-label={
                copiedPath ? t('reader.inspector.copiedPath') : t('reader.inspector.copyPath')
              }
              onClick={handleCopyPath}
            />
          </Tooltip>
        </div>
      </div>

      <div className={styles.row} data-field="created">
        <span className={styles.label}>{t('reader.inspector.metaCreated')}</span>
        <div className={styles.value}>
          <Text
            as="span"
            size="caption-l"
            color="secondary"
            title={formatExactDateTime(note.createdAt, bcp47, t)}
          >
            {formatCompactDate(note.createdAt, bcp47, port.nowMs())}
          </Text>
        </div>
      </div>

      <div className={styles.row} data-field="modified">
        <span className={styles.label}>{t('reader.inspector.metaModified')}</span>
        <div className={styles.value}>
          <Text
            as="span"
            size="caption-l"
            color="secondary"
            title={formatExactDateTime(note.modifiedAt, bcp47, t)}
          >
            {formatCompactDate(note.modifiedAt, bcp47, port.nowMs())}
          </Text>
        </div>
      </div>

      <div className={styles.tagsBlock} data-field="tags">
        <span className={styles.label}>{t('reader.inspector.metaTags')}</span>

        <div className={styles.tagCloud} data-testid="meta-tags-list">
          {note.tags.map((tag) => (
            <span key={tag} className={styles.tagPill} data-testid="meta-tag-pill">
              <Link
                to={`${feedRoute(note.space)}?tag=${encodeURIComponent(tag.toLowerCase())}`}
                className={styles.tagPillLink}
              >
                #{tag}
              </Link>
              <button
                type="button"
                className={styles.tagRemove}
                aria-label={t('reader.inspector.removeTagAria', { tag })}
                onClick={() => removeTag(tag)}
                data-testid={`meta-tag-remove-${tag}`}
              >
                <X className={styles.tagRemoveIcon} aria-hidden="true" />
              </button>
            </span>
          ))}

          <Popover
            open={tagPickerOpen}
            onOpenChange={(next) => {
              setTagPickerOpen(next);
              if (!next) {
                setTagQuery('');
              }
            }}
          >
            <PopoverTrigger asChild>
              <button
                type="button"
                className={styles.tagAddButton}
                aria-label={t('reader.inspector.addTagButton')}
                title={t('reader.inspector.addTagButton')}
                data-testid="meta-tags-add"
              >
                <Plus className={styles.tagAddIcon} aria-hidden="true" />
              </button>
            </PopoverTrigger>
            <PopoverContent size="s" side="bottom" align="end" className={styles.tagPopover}>
              <div className={styles.tagPicker} data-testid="meta-tags-popover">
                <Input
                  ref={tagInputRef}
                  size="s"
                  variant="plain"
                  value={tagQuery}
                  placeholder={t('reader.inspector.searchTagsPlaceholder')}
                  aria-label={t('reader.inspector.searchTagsPlaceholder')}
                  onChange={(event) => setTagQuery(event.currentTarget.value)}
                  onKeyDown={(event) => {
                    if (event.key === 'Enter') {
                      event.preventDefault();
                      const exact = matchingTags.find(
                        (entry) => entry.tag.toLowerCase() === normalizedQuery,
                      );
                      if (exact) {
                        addTag(exact.tag);
                      } else if (canCreateQuery) {
                        addTag(normalizedQuery);
                      } else if (matchingTags[0]) {
                        addTag(matchingTags[0].tag);
                      }
                    }
                  }}
                  data-testid="meta-tags-search"
                />

                <div className={`${styles.tagOptions} unica-scrollbar unica-scrollbar--compact`}>
                  {matchingTags.map((entry) => (
                    <button
                      key={entry.tag}
                      type="button"
                      className={styles.tagOption}
                      onClick={() => addTag(entry.tag)}
                      data-testid={`meta-tag-option-${entry.tag}`}
                    >
                      <span className={styles.tagOptionName}>#{entry.tag}</span>
                      <span className={styles.tagOptionCount}>{entry.count}</span>
                    </button>
                  ))}

                  {canCreateQuery && (
                    <button
                      type="button"
                      className={styles.tagCreateOption}
                      onClick={() => addTag(normalizedQuery)}
                      data-testid="meta-tags-create"
                    >
                      <Plus className={styles.tagCreateIcon} aria-hidden="true" />
                      <span>{t('reader.inspector.createTagOption', { tag: normalizedQuery })}</span>
                    </button>
                  )}

                  {matchingTags.length === 0 && !canCreateQuery && (
                    <Text as="span" size="caption-l" color="subtle" className={styles.tagEmpty}>
                      {t('reader.inspector.noMatchingTags')}
                    </Text>
                  )}
                </div>
              </div>
            </PopoverContent>
          </Popover>
        </div>
      </div>
    </div>
  );
}
