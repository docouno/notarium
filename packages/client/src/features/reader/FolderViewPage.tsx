import { useMemo, useState, type FormEvent, type ReactElement } from 'react';
import { Link, Navigate, useLocation, useNavigate } from 'react-router';
import {
  Badge,
  Button,
  Card,
  CardBody,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  FormField,
  Icon,
  Input,
  PageHeader,
  Textarea,
  useToast,
} from '@docouno/unica';
import { ArrowLeft, Folder, FolderKanban, Layers, Pencil } from 'lucide-react';
import {
  effectiveSlug,
  feedRoute,
  noteRoute,
  parseAppPath,
  spaceRoute,
} from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { FolderChildrenSummary } from './FolderChildrenSummary.js';
import styles from './ReaderPages.module.css';

export function FolderViewPage(): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const location = useLocation();
  const navigate = useNavigate();
  const toast = useToast();
  const { t } = useI18n();
  const parsed = parseAppPath(location.pathname);
  const currentPath = parsed.kind === 'files' ? parsed.path : '';

  const tree = useMemo(() => {
    void dataVersion;
    return port.getSpaceTree(space);
  }, [dataVersion, port, space]);

  const currentFolder = tree?.folders.find((f) => f.path === currentPath);
  const [editingDraft, setEditingDraft] = useState(false);
  const [draftTitle, setDraftTitle] = useState('');
  const [draftSummary, setDraftSummary] = useState('');

  // A folder with a live authored cover page (`index.md`) opens in the standard NoteReaderPage.
  if (currentFolder?.pageNoteId) {
    const coverNote = port.getNote(currentFolder.pageNoteId);
    if (coverNote && !coverNote.deleted) {
      const slug = effectiveSlug(coverNote.slug, coverNote.title);
      return <Navigate to={noteRoute(coverNote.id, slug)} replace />;
    }
  }

  // Unknown non-root folder path
  if (currentPath && !currentFolder) {
    return (
      <div className={styles.page}>
        <Empty size="m">
          <EmptyMedia icon={Folder} color="muted" />
          <EmptyTitle as="h1">{t('reader.folder.notFoundTitle')}</EmptyTitle>
          <EmptyDescription>{t('reader.folder.notFoundBody')}</EmptyDescription>
          <EmptyActions>
            <Button asChild size="s" variant="secondary" iconLeft={ArrowLeft}>
              <Link to={spaceRoute(space)}>{t('reader.note.backToDashboard')}</Link>
            </Button>
          </EmptyActions>
        </Empty>
      </div>
    );
  }

  const heading =
    currentFolder?.name ||
    (currentPath ? currentPath.split('/').pop() : t('shell.breadcrumbs.files')) ||
    t('shell.breadcrumbs.files');

  const startDraft = (): void => {
    setDraftTitle(heading);
    setDraftSummary('');
    setEditingDraft(true);
  };

  const handleSaveDraft = (event: FormEvent<HTMLFormElement>): void => {
    event.preventDefault();
    if (!currentPath || !draftSummary.trim()) {
      return;
    }
    const created = port.saveFolderPage(space, currentPath, {
      title: draftTitle.trim() || heading,
      summary: draftSummary.trim(),
    });
    setEditingDraft(false);
    if (created) {
      toast.show({
        title: t('reader.folder.savedToast'),
        description: created.filePath,
        status: 'success',
      });
      Promise.resolve(
        navigate(noteRoute(created.id, effectiveSlug(created.slug, created.title))),
      ).catch(() => undefined);
    }
  };

  return (
    <article className={styles.article} data-testid="virtual-folder-page">
      <PageHeader
        mark={
          <Icon
            icon={currentFolder?.isProject ? FolderKanban : Folder}
            usage="slot"
            size="l"
            color="muted"
          />
        }
        title={heading}
        status={
          currentFolder?.isProject ? (
            <Badge size="s" status="neutral">
              {t('reader.folder.projectBadge')}
            </Badge>
          ) : undefined
        }
        description={currentPath && currentPath !== heading ? currentPath : undefined}
        actions={
          currentPath ? (
            !editingDraft ? (
              <Button
                size="s"
                variant="ghost"
                iconLeft={Pencil}
                onClick={startDraft}
                data-testid="folder-add-overview"
              >
                {t('reader.folder.editPage')}
              </Button>
            ) : undefined
          ) : (
            <Button asChild size="s" variant="secondary" iconLeft={Layers}>
              <Link to={feedRoute(space)}>{t('reader.folder.openFeed')}</Link>
            </Button>
          )
        }
      />

      {editingDraft && currentPath && (
        <Card size="m" variant="outline" data-testid="folder-draft-editor">
          <CardBody>
            <form className={styles.draftForm} onSubmit={handleSaveDraft}>
              <FormField label={t('reader.folder.draftTitleLabel')}>
                <Input
                  size="s"
                  value={draftTitle}
                  onChange={(event) => setDraftTitle(event.currentTarget.value)}
                />
              </FormField>
              <FormField
                label={t('reader.folder.draftSummaryLabel')}
                description={t('reader.folder.draftHint')}
              >
                <Textarea
                  rows={4}
                  value={draftSummary}
                  onChange={(event) => setDraftSummary(event.currentTarget.value)}
                  placeholder={t('reader.folder.draftSummaryPlaceholder')}
                />
              </FormField>
              <div className={styles.draftActions}>
                <Button
                  type="button"
                  size="s"
                  variant="ghost"
                  onClick={() => setEditingDraft(false)}
                >
                  {t('common.actions.cancel')}
                </Button>
                <Button type="submit" size="s" variant="secondary" disabled={!draftSummary.trim()}>
                  {t('reader.folder.savePage')}
                </Button>
              </div>
            </form>
          </CardBody>
        </Card>
      )}

      <FolderChildrenSummary space={space} folderPath={currentPath} />
    </article>
  );
}
