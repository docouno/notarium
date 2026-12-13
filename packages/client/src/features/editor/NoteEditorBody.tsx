import { useMemo, type ReactElement } from 'react';
import {
  MarkdownEditor,
  type EditorMessages,
  type EditorSlashItem,
} from '@notarium/package-editor';
import { Title } from '@docouno/unica';
import { Kanban, Table2 } from 'lucide-react';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { MarkdownBody } from '../../markdown/MarkdownBody.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { NotaViewBlock } from '../views/NotaViewBlock.js';
import { isStandaloneWorkspaceViewMarkdown } from '../views/parseNotaBlock.js';
import { extractDraftTitle } from './editorUtils.js';
import { useNoteEditor } from './noteEditorContext.js';
import styles from './NoteEditor.module.css';

export function NoteEditorBody(): ReactElement | null {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();
  const {
    editorDraft,
    editorSessionKey,
    editorPreview,
    editorCanSave,
    editorDirty,
    updateEditorDraft,
    saveEditorDraft,
    cancelEditing,
    requestCancelEditing,
  } = useNoteEditor();

  const userSettings = useMemo(() => {
    void dataVersion;
    return port.getUserSettings();
  }, [dataVersion, port]);

  const spaceTree = useMemo(() => {
    void dataVersion;
    return editorDraft ? port.getSpaceTree(editorDraft.space) : null;
  }, [dataVersion, editorDraft, port]);

  const notaSlashItems = useMemo<readonly EditorSlashItem[]>(
    () => [
      {
        id: 'nota-board',
        icon: Kanban,
        label: t('editor.slashBoardView'),
        hint: 'nota',
        snippet:
          '```nota\nversion: 1\nsource:\n  kind: notes\n  scope: space\nviews:\n  - name: Board\n    type: board\n    groupBy: status\n    fields: [area, owner]\n```',
        keywords: ['board', 'kanban', 'nota', 'view'],
      },
      {
        id: 'nota-table',
        icon: Table2,
        label: t('editor.slashTableView'),
        hint: 'nota',
        snippet:
          '```nota\nversion: 1\nsource:\n  kind: notes\n  scope: space\nviews:\n  - name: Table\n    type: table\n    fields: [status, area, owner]\n```',
        keywords: ['table', 'nota', 'view'],
      },
    ],
    [t],
  );

  const editorMessages = useMemo<Partial<EditorMessages>>(
    () => ({
      editorAriaLabel: t('editor.editAction'),
      placeholder: t('editor.placeholder'),
      missingTitleHint: t('editor.missingTitleHint'),
      formattingToolbar: t('editor.formattingToolbar'),
      formatBold: t('editor.formatBold'),
      formatItalic: t('editor.formatItalic'),
      formatStrike: t('editor.formatStrike'),
      formatCode: t('editor.formatCode'),
      formatLink: t('editor.formatLink'),
      formatHeading: t('editor.formatHeading'),
      formatBullet: t('editor.formatBullet'),
      formatQuote: t('editor.formatQuote'),
      slashTitle: t('editor.slashTitle'),
      slashEmpty: t('editor.slashEmpty'),
      slashHeading2: t('editor.slashHeading2'),
      slashHeading3: t('editor.slashHeading3'),
      slashBullet: t('editor.slashBullet'),
      slashTask: t('editor.slashTask'),
      slashCallout: t('editor.slashCallout'),
      slashCode: t('editor.slashCode'),
      slashTable: t('editor.slashTable'),
      slashDivider: t('editor.slashDivider'),
      fontMonospace: t('editor.fontMonospace'),
      fontProportional: t('editor.fontProportional'),
      selectionPrefix: t('editor.selectionPrefix'),
      formatWords: (count) => t('editor.words', { count }),
      formatChars: (count) => t('editor.chars', { count }),
      formatMinutes: (minutes) => t('editor.minRead', { minutes }),
    }),
    [t],
  );

  if (!editorDraft) {
    return null;
  }

  const { editorMode, readingSize, readingFont } = userSettings.preferences;
  const extracted = extractDraftTitle(editorDraft.content);
  const isWorkspacePreview = isStandaloneWorkspaceViewMarkdown(extracted.body);

  return (
    <MarkdownEditor
      key={editorSessionKey}
      value={editorDraft.content}
      onChange={(nextContent) => updateEditorDraft((prev) => ({ ...prev, content: nextContent }))}
      preview={editorPreview}
      workspacePreview={isWorkspacePreview}
      extraSlashItems={notaSlashItems}
      surfaceFont={editorMode === 'source' ? 'monospace' : 'proportional'}
      onSurfaceFontChange={(nextFont) =>
        port.updatePreferences({ editorMode: nextFont === 'monospace' ? 'source' : 'wysiwym' })
      }
      textScale={readingSize}
      autoFocus
      messages={editorMessages}
      onSave={() => {
        if (editorCanSave) {
          saveEditorDraft();
        } else if (editorDraft.mode === 'existing' && !editorDirty) {
          cancelEditing(true);
        }
      }}
      onCancel={requestCancelEditing}
      renderPreview={({ title, body }) => (
        <article data-testid="editor-preview-body">
          <header className={styles.previewHeader}>
            <Title as="h1" size={isWorkspacePreview ? 'heading-m' : 'heading-xl'}>
              {title ?? t('editor.newNoteTitle')}
            </Title>
          </header>
          <MarkdownBody
            markdown={body}
            knownNotes={spaceTree?.notes ?? []}
            readingSize={readingSize}
            readingFont={readingFont}
            renderNotaBlock={(raw) => (
              <NotaViewBlock
                raw={raw}
                space={editorDraft.space}
                {...(editorDraft.noteId ? { currentNoteId: editorDraft.noteId } : {})}
                presentation={isWorkspacePreview ? 'workspace' : 'inline'}
                readOnly
              />
            )}
            testId="editor-preview-markdown"
          />
        </article>
      )}
    />
  );
}
