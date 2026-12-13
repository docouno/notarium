import { NoteTagPicker } from './NoteTagPicker.js';
import { useRef, useState, type ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Badge,
  Divider,
  Tag,
  PropertyRow,
  InlineField,
  Code,
  DatePicker,
  IconButton,
  Select,
  Text,
  Tooltip,
} from '@docouno/unica';
import { Check, Copy } from 'lucide-react';
import { feedRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { getOwnString } from '../../data/safeRecord.js';
import type { DeclaredField, NoteDocument, TagFacetEntry } from '../../data/types.js';
import { formatCompactDate, formatExactDateTime, useI18n } from '../../i18n/index.js';
import styles from './MetaPanel.module.css';

const EMPTY_OPTION = '__none__';

export interface MetaPanelProps {
  readonly note: NoteDocument;
  readonly schema: readonly DeclaredField[];
  readonly availableTags: readonly TagFacetEntry[];
  readonly onUpdateField: (key: string, value: string | null) => void;
  readonly onUpdateTags: (tags: readonly string[]) => boolean;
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
  const [announcement, announce] = useState('');
  const add = useRef<HTMLButtonElement>(null);
  const remove = useRef(new Map<string, HTMLButtonElement>());
  const handleCopyPath = (): void => {
    const clipboard = navigator.clipboard;
    clipboard
      ?.writeText(note.filePath)
      .then(() => {
        setCopiedPath(true);
        window.setTimeout(() => setCopiedPath(false), 1500);
      })
      .catch(() => setCopiedPath(false));
  };

  const assign = (tag: string) => {
    if (!tag || note.tags.some((item) => item.toLowerCase() === tag.toLowerCase())) {
      return false;
    }
    const accepted = onUpdateTags([...note.tags, tag]);
    announce(
      accepted
        ? t('reader.inspector.tagAssigned', { tag })
        : t('reader.inspector.tagRejected', { tag }),
    );
    return accepted;
  };
  const removeTag = (tag: string) => {
    const i = note.tags.indexOf(tag);
    const other = note.tags[i + 1] ?? note.tags[i - 1];
    const button = remove.current.get(tag);
    const focused = button && document.activeElement === button;
    if (!onUpdateTags(note.tags.filter((t) => t !== tag))) {
      announce(t('reader.inspector.tagRejected', { tag }));
      return;
    }
    announce(t('reader.inspector.tagRemoved', { tag }));
    if (focused) {
      requestAnimationFrame(() => {
        if (!button.isConnected && document.activeElement === document.body) {
          ((other ? remove.current.get(other) : null) ?? add.current)?.focus();
        }
      });
    }
  };
  return (
    <div className={styles.panel} data-testid="meta-panel">
      <PropertyRow layout="compact" label={t('reader.inspector.metaType')}>
        <div className={styles.value}>
          <Badge size="s" status="neutral">
            {note.noteType ?? 'note'}
          </Badge>
        </div>
      </PropertyRow>

      {schema.map((field) => {
        const raw = getOwnString(note.fields, field.key) ?? '';
        return (
          <PropertyRow layout="compact" key={field.id} label={field.label}>
            {({ id, labelId }) =>
              field.type === 'enum' && field.values ? (
                <Select
                  size="s"
                  variant="ghost"
                  width="auto"
                  id={id}
                  aria-labelledby={labelId}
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
                  width="auto"
                  value={raw || null}
                  id={id}
                  aria-labelledby={labelId}
                  onValueChange={(next) => onUpdateField(field.key, next)}
                  data-testid={`meta-field-${field.key}`}
                />
              ) : (
                <InlineField
                  data-testid={`meta-field-${field.key}`}
                  id={id}
                  aria-labelledby={labelId}
                  label={field.label}
                  value={raw}
                  placeholder="—"
                  onCommit={(next) => {
                    const value = next.trim();
                    if (value !== raw) {
                      onUpdateField(field.key, value || null);
                    }
                  }}
                />
              )
            }
          </PropertyRow>
        );
      })}

      <div className={styles.tags} data-field="tags">
        <div className={styles.tagsTitle}>
          <Text as="span" size="caption-l" color="muted">
            {t('reader.inspector.metaTags')}
          </Text>
          <NoteTagPicker
            addRef={add}
            catalog={availableTags}
            assigned={note.tags}
            onAssign={assign}
          />
        </div>
        <span className="unica-visually-hidden" role="status">
          {announcement}
        </span>
        <ul
          role="list"
          aria-label={t('reader.inspector.metaTags')}
          data-testid="meta-tags-list"
          className={styles.tagList}
        >
          {note.tags.map((tag) => (
            <li key={tag}>
              <Tag
                size="s"
                asChild
                data-testid="meta-tag-pill"
                textValue={'#' + tag}
                removeLabel={t('reader.inspector.removeTagAria', { tag })}
                removeRef={(el) => {
                  if (el) {
                    remove.current.set(tag, el);
                  } else {
                    remove.current.delete(tag);
                  }
                }}
                onRemove={() => removeTag(tag)}
              >
                <Link to={feedRoute(note.space) + '?tag=' + encodeURIComponent(tag.toLowerCase())}>
                  <bdi>#{tag}</bdi>
                </Link>
              </Tag>
            </li>
          ))}
        </ul>
      </div>
      <div className={styles.divider}>
        <Divider />
      </div>
      <PropertyRow layout="compact" label={t('reader.inspector.metaClass')}>
        <div className={styles.value}>
          <Badge size="s" status="neutral">
            {note.noteClass ?? 'user'}
          </Badge>
        </div>
      </PropertyRow>

      {note.pinnedToAgent && (
        <PropertyRow layout="compact" label={t('reader.inspector.metaAgentContext')}>
          <div className={styles.value}>
            <Badge size="s" status="info" data-testid="meta-agent-pinned">
              {t('reader.inspector.metaPinned')}
            </Badge>
          </div>
        </PropertyRow>
      )}

      <PropertyRow layout="compact" label={t('reader.inspector.metaFile')}>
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
      </PropertyRow>

      <PropertyRow layout="compact" label={t('reader.inspector.metaCreated')}>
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
      </PropertyRow>

      <PropertyRow layout="compact" label={t('reader.inspector.metaModified')}>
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
      </PropertyRow>
    </div>
  );
}
