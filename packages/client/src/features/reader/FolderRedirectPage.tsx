import { useMemo, type ReactElement } from 'react';
import { Link, Navigate, useParams } from 'react-router';
import {
  Button,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
} from '@docouno/unica';
import { ArrowLeft, Folder } from 'lucide-react';
import { effectiveSlug, folderRoute, noteRoute, spaceRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import styles from './ReaderPages.module.css';

/**
 * Durable `/folder/:id` resolver.
 * Redirects to the authored cover note `/n/:pageNoteId` when present, or to the
 * virtual folder page `/s/:space/files/:path` without materializing `index.md`.
 */
export function FolderRedirectPage(): ReactElement {
  const { id } = useParams<{ id: string }>();
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();

  const resolved = useMemo(() => {
    void dataVersion;
    return id ? port.getFolderById(id) : null;
  }, [dataVersion, id, port]);

  if (!resolved) {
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

  if (resolved.folder.pageNoteId) {
    const coverNote = port.getNote(resolved.folder.pageNoteId);
    if (coverNote && !coverNote.deleted) {
      const slug = effectiveSlug(coverNote.slug, coverNote.title);
      return <Navigate to={noteRoute(coverNote.id, slug)} replace />;
    }
  }

  return <Navigate to={folderRoute(resolved.space, resolved.folder.path)} replace />;
}
