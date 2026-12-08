import { useEffect, useMemo, type ReactElement } from 'react';
import { Link, useNavigate, useParams } from 'react-router';
import {
  Badge,
  Button,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Text,
  Title,
  useToast,
} from '@docouno/unica';
import { ArrowLeft, FileText, Pin } from 'lucide-react';
import {
  effectiveSlug,
  feedRoute,
  noteRoute,
  spaceRoute,
  trashRoute,
} from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { getOwnFieldTone, getOwnString } from '../../data/safeRecord.js';
import { formatCompactDate, formatExactDateTime, useI18n } from '../../i18n/index.js';
import { MarkdownBody } from '../../markdown/MarkdownBody.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { DeletedNoteView } from './DeletedNoteView.js';
import { FolderChildrenSummary } from './FolderChildrenSummary.js';
import { useNoteView } from './noteViewContext.js';
import { RevisionView } from './RevisionView.js';
import { NotaViewBlock } from '../views/NotaViewBlock.js';
import { isStandaloneWorkspaceViewMarkdown } from '../views/parseNotaBlock.js';
import styles from './ReaderPages.module.css';

export function NoteReaderPage(): ReactElement {
  const { id } = useParams<{ id: string }>();
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const navigate = useNavigate();
  const toast = useToast();
  const { bcp47, t } = useI18n();
  const { selectedRevision } = useNoteView();

  const note = useMemo(() => {
    void dataVersion;
    return id ? port.getNote(id) : null;
  }, [dataVersion, id, port]);

  const userSettings = useMemo(() => {
    void dataVersion;
    return port.getUserSettings();
  }, [dataVersion, port]);

  const spaceTree = useMemo(() => {
    void dataVersion;
    return note ? port.getSpaceTree(note.space) : null;
  }, [dataVersion, note, port]);

  const spaceSettings = useMemo(() => {
    void dataVersion;
    return note ? port.getSpaceSettings(note.space) : null;
  }, [dataVersion, note, port]);

  useEffect(() => {
    if (!note || note.deleted) {
      return;
    }
    port.recordNoteVisit({
      id: note.id,
      space: note.space,
      title: note.title,
      slug: note.slug,
      folderPath: note.folderPath,
      filePath: note.filePath,
      createdAt: note.createdAt,
      modifiedAt: note.modifiedAt,
      ...(note.noteType ? { noteType: note.noteType } : {}),
    });
  }, [note, port]);

  if (!note) {
    return (
      <div className={styles.page}>
        <Empty size="m" data-testid="note-not-found">
          <EmptyMedia icon={FileText} color="muted" />
          <EmptyTitle as="h1">{t('reader.note.notFoundTitle')}</EmptyTitle>
          <EmptyDescription>{t('reader.note.notFoundBody')}</EmptyDescription>
          <EmptyActions>
            <Button asChild size="s" variant="secondary" iconLeft={ArrowLeft}>
              <Link to={spaceRoute(space)}>{t('reader.note.backToDashboard')}</Link>
            </Button>
          </EmptyActions>
        </Empty>
      </div>
    );
  }

  const { readingSize, readingFont } = userSettings.preferences;
  const knownNotes = spaceTree?.notes ?? [];

  if (note.deleted) {
    return (
      <DeletedNoteView
        note={note}
        knownNotes={knownNotes}
        readingSize={readingSize}
        readingFont={readingFont}
        onRestore={() => {
          const restored = port.restoreDeletedNote(note.id);
          if (restored) {
            toast.show({
              title: t('reader.deleted.restoredToast'),
              description: restored.title,
              status: 'success',
            });
          }
        }}
        onPurge={() => {
          if (port.purgeNote(note.id)) {
            toast.show({
              title: t('reader.deleted.purgedToast'),
              description: note.title,
              status: 'info',
            });
            Promise.resolve(navigate(trashRoute(note.space))).catch(() => {});
          }
        }}
      />
    );
  }

  if (selectedRevision) {
    return (
      <RevisionView
        note={note}
        knownNotes={knownNotes}
        readingSize={readingSize}
        readingFont={readingFont}
      />
    );
  }

  const declaredFields = spaceSettings?.fields ?? [];
  const headerFields = declaredFields
    .map((decl) => {
      if (!decl.card) {
        return null;
      }
      const value = getOwnString(note.fields, decl.key);
      if (!value) {
        return null;
      }
      return {
        key: decl.key,
        label: decl.label,
        value,
        tone: getOwnFieldTone(decl.optionTones, value) ?? 'neutral',
      };
    })
    .filter((entry): entry is NonNullable<typeof entry> => entry !== null);

  const handleCreateFromGhost = (targetTitle: string): void => {
    const created = port.createNoteFromGhost(note.space, targetTitle, note.id);
    if (!created) {
      return;
    }
    toast.show({
      title: t('reader.inspector.ghostCreatedToast'),
      description: created.title,
      status: 'success',
    });
    Promise.resolve(
      navigate(noteRoute(created.id, effectiveSlug(created.slug, created.title))),
    ).catch(() => {});
  };

  const noteMarkdown = note.markdown;
  const isWorkspaceView = isStandaloneWorkspaceViewMarkdown(noteMarkdown);

  if (isWorkspaceView) {
    return (
      <article className={styles.workspaceArticle} data-testid="note-reader-workspace">
        <header className={styles.workspaceHeader}>
          <Title as="h1" size="heading-m" data-testid="note-reader-title">
            {note.title}
          </Title>
        </header>

        <MarkdownBody
          markdown={noteMarkdown}
          knownNotes={knownNotes}
          readingSize={readingSize}
          readingFont={readingFont}
          onCreateFromGhost={handleCreateFromGhost}
          renderNotaBlock={(raw) => (
            <NotaViewBlock
              raw={raw}
              space={note.space}
              currentNoteId={note.id}
              presentation="workspace"
            />
          )}
        />
      </article>
    );
  }

  return (
    <article className={styles.article} data-testid="note-reader">
      <header className={styles.noteHeader}>
        <Title as="h1" size="heading-xl" data-testid="note-reader-title">
          {note.title}
        </Title>

        <div className={styles.noteMetaRow} data-testid="note-detail-meta">
          <Text
            as="span"
            size="caption-l"
            color="muted"
            className={styles.datePill}
            title={formatExactDateTime(note.createdAt, bcp47, t)}
            data-testid="note-detail-created"
          >
            {formatCompactDate(note.createdAt, bcp47, port.nowMs())}
          </Text>

          {note.isFolderPage && (
            <Badge size="s" status="neutral" data-testid="folder-page-badge">
              {t('reader.folder.folderPageBadge')}
            </Badge>
          )}

          <Badge size="s" status="neutral" data-testid="note-detail-type">
            {note.noteType ?? 'note'}
          </Badge>

          {headerFields.map((field) => (
            <Badge
              key={field.key}
              size="s"
              status={field.tone}
              title={`${field.label}: ${field.value}`}
              data-testid="note-detail-field"
            >
              {field.value}
            </Badge>
          ))}

          {note.pinnedToAgent && (
            <Badge size="s" status="info" iconLeft={Pin} data-testid="note-pinned-badge">
              {t('reader.inspector.metaPinned')}
            </Badge>
          )}

          {note.tags.map((tag) => (
            <Link
              key={tag}
              to={`${feedRoute(note.space)}?tag=${encodeURIComponent(tag.toLowerCase())}`}
              className={styles.tagLink}
            >
              <Badge size="s" status="neutral">
                #{tag}
              </Badge>
            </Link>
          ))}
        </div>
      </header>

      <MarkdownBody
        markdown={noteMarkdown}
        knownNotes={knownNotes}
        readingSize={readingSize}
        readingFont={readingFont}
        onCreateFromGhost={handleCreateFromGhost}
        renderNotaBlock={(raw) => (
          <NotaViewBlock
            raw={raw}
            space={note.space}
            currentNoteId={note.id}
            presentation="inline"
          />
        )}
      />

      {note.isFolderPage && (
        <FolderChildrenSummary space={note.space} folderPath={note.folderPath} />
      )}
    </article>
  );
}
