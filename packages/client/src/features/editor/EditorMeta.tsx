import { useMemo, type ReactElement } from 'react';
import {
  AppShellAside,
  Badge,
  DatePicker,
  Divider,
  FormField,
  Input,
  PropertyRow,
  Select,
  TagsInput,
  Text,
} from '@docouno/unica';
import { effectiveSlug } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { getOwnString } from '../../data/safeRecord.js';
import { formatCompactDate, formatExactDateTime, useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { extractDraftTitle } from './editorUtils.js';
import { useNoteEditor } from './noteEditorContext.js';
import styles from './NoteEditor.module.css';

const UNSET_VALUE = '__unset__';

export function EditorMeta(): ReactElement | null {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const { editorDraft, updateEditorDraft } = useNoteEditor();

  const spaceSettings = useMemo(() => {
    void dataVersion;
    return editorDraft ? port.getSpaceSettings(editorDraft.space) : null;
  }, [dataVersion, editorDraft, port]);

  const spaceTree = useMemo(() => {
    void dataVersion;
    return editorDraft ? port.getSpaceTree(editorDraft.space) : null;
  }, [dataVersion, editorDraft, port]);

  if (!editorDraft) {
    return null;
  }

  const extracted = extractDraftTitle(editorDraft.content);
  const derivedSlugPlaceholder = extracted.title
    ? effectiveSlug(undefined, extracted.title)
    : t('editor.fieldSlugPlaceholder');

  const declaredFields = spaceSettings?.fields ?? [];
  const folders = spaceTree?.folders ?? [];

  return (
    <AppShellAside floatingHeader title={t('editor.asideTitle')} data-testid="editor-meta-aside">
      <div className={styles.metaStack}>
        <section className={styles.metaSection}>
          <FormField label={t('editor.fieldType')} size="s">
            <Input
              size="s"
              value={editorDraft.noteType}
              onChange={(event) => {
                const value = event.currentTarget.value;
                updateEditorDraft((prev) => ({ ...prev, noteType: value }));
              }}
              placeholder={t('editor.fieldTypePlaceholder')}
              data-testid="editor-meta-type"
            />
          </FormField>

          <FormField label={t('editor.fieldSlug')} size="s">
            <Input
              size="s"
              value={editorDraft.slug}
              onChange={(event) => {
                const value = event.currentTarget.value;
                updateEditorDraft((prev) => ({ ...prev, slug: value }));
              }}
              placeholder={derivedSlugPlaceholder}
              data-testid="editor-meta-slug"
            />
          </FormField>

          {editorDraft.mode === 'new' && folders.length > 0 && (
            <FormField label={t('editor.fieldFolder')} size="s">
              <Select
                size="s"
                width="full"
                aria-label={t('editor.fieldFolder')}
                value={editorDraft.folderPath || 'notes'}
                onValueChange={(next) => {
                  if (next) {
                    updateEditorDraft((prev) => ({ ...prev, folderPath: next }));
                  }
                }}
                options={folders.map((folder) => ({
                  value: folder.path,
                  label: folder.path,
                }))}
              />
            </FormField>
          )}

          <FormField label={t('editor.fieldCreated')} size="s">
            <DatePicker
              size="s"
              value={editorDraft.createdAt.slice(0, 10)}
              onValueChange={(isoDay) => {
                if (isoDay) {
                  updateEditorDraft((prev) => ({
                    ...prev,
                    createdAt: `${isoDay}T12:00:00.000Z`,
                  }));
                }
              }}
              aria-label={t('editor.fieldCreated')}
            />
          </FormField>

          <PropertyRow label={t('editor.fieldClass')}>
            <Badge size="s" status="neutral">
              {editorDraft.noteClass}
            </Badge>
          </PropertyRow>

          {editorDraft.modifiedAt && (
            <PropertyRow label={t('editor.fieldModified')}>
              <Text
                as="span"
                size="caption-l"
                color="secondary"
                title={formatExactDateTime(editorDraft.modifiedAt, bcp47, t)}
              >
                {formatCompactDate(editorDraft.modifiedAt, bcp47, port.nowMs())}
              </Text>
            </PropertyRow>
          )}
        </section>

        {declaredFields.length > 0 && (
          <>
            <Divider />
            <section className={styles.metaSection}>
              <span className={styles.metaSectionLabel}>{t('editor.fieldSectionSchema')}</span>
              {declaredFields.map((decl) => {
                const current = getOwnString(editorDraft.fields, decl.key) ?? '';
                if (decl.type === 'enum' && decl.values) {
                  return (
                    <FormField key={decl.key} label={decl.label} size="s">
                      <Select
                        size="s"
                        width="full"
                        aria-label={decl.label}
                        value={current || UNSET_VALUE}
                        onValueChange={(next) => {
                          const val = !next || next === UNSET_VALUE ? null : next;
                          updateEditorDraft((prev) => ({
                            ...prev,
                            fields: { ...prev.fields, [decl.key]: val },
                          }));
                        }}
                        options={[
                          { value: UNSET_VALUE, label: '—' },
                          ...decl.values.map((opt) => ({ value: opt, label: opt })),
                        ]}
                      />
                    </FormField>
                  );
                }
                if (decl.type === 'date') {
                  return (
                    <FormField key={decl.key} label={decl.label} size="s">
                      <DatePicker
                        size="s"
                        clearable
                        value={current || null}
                        onValueChange={(next) => {
                          updateEditorDraft((prev) => ({
                            ...prev,
                            fields: { ...prev.fields, [decl.key]: next },
                          }));
                        }}
                        aria-label={decl.label}
                      />
                    </FormField>
                  );
                }
                return (
                  <FormField key={decl.key} label={decl.label} size="s">
                    <Input
                      size="s"
                      value={current}
                      onChange={(event) => {
                        const val = event.currentTarget.value;
                        updateEditorDraft((prev) => ({
                          ...prev,
                          fields: { ...prev.fields, [decl.key]: val || null },
                        }));
                      }}
                    />
                  </FormField>
                );
              })}
            </section>
          </>
        )}

        <Divider />

        <section className={styles.metaSection}>
          <FormField label={t('editor.fieldTags')} size="s">
            <TagsInput
              size="s"
              value={editorDraft.tags}
              onValueChange={(next) => updateEditorDraft((prev) => ({ ...prev, tags: next }))}
              placeholder={t('editor.fieldTagsPlaceholder')}
              data-testid="editor-meta-tags"
            />
          </FormField>
        </section>
      </div>
    </AppShellAside>
  );
}
