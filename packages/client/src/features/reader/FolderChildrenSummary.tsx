import { useMemo, type ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Badge,
  Card,
  CardAction,
  CardBody,
  CardHeader,
  CardTitle,
  Empty,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Icon,
  List,
  ListItem,
  ListItemContent,
  ListItemMedia,
  ListItemMeta,
  ListItemTitle,
  Text,
} from '@docouno/unica';
import { FileText, Folder, FolderKanban } from 'lucide-react';
import { effectiveSlug, folderPageHref, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { formatTimeAgo, useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';

export function FolderChildrenSummary({
  space,
  folderPath,
}: {
  readonly space: string;
  readonly folderPath: string;
}): ReactElement {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const { bcp47, t } = useI18n();

  const { folders, notes } = useMemo(() => {
    void dataVersion;
    return port.getFolderChildren(space, folderPath);
  }, [dataVersion, folderPath, port, space]);

  const totalCount = folders.length + notes.length;

  return (
    <Card size="l" variant="outline" data-testid="folder-children-summary">
      <CardHeader>
        <CardTitle as="h2">{t('reader.folder.contentsHeading')}</CardTitle>
        <CardAction>
          <Badge size="s" status="neutral">
            {totalCount}
          </Badge>
        </CardAction>
      </CardHeader>
      <CardBody>
        {totalCount === 0 ? (
          <Empty size="s">
            <EmptyMedia icon={Folder} color="muted" />
            <EmptyTitle as="h3">{t('reader.folder.emptyTitle')}</EmptyTitle>
            <EmptyDescription>{t('reader.folder.emptyBody')}</EmptyDescription>
          </Empty>
        ) : (
          <List aria-label={t('reader.folder.contentsAria')} markers={false} size="m">
            {folders.map((folder) => (
              <ListItem key={`folder:${folder.path}`}>
                <ListItemContent asChild disclosure={false}>
                  <Link
                    to={folderPageHref(space, folder)}
                    data-testid="folder-summary-folder"
                    data-path={folder.path}
                  >
                    <ListItemMedia>
                      <Icon
                        icon={folder.isProject ? FolderKanban : Folder}
                        usage="slot"
                        size="s"
                        color="muted"
                      />
                    </ListItemMedia>
                    <ListItemTitle>{folder.name}</ListItemTitle>
                    <ListItemMeta>
                      {folder.isProject && (
                        <Badge size="s" status="neutral">
                          {t('reader.folder.projectBadge')}
                        </Badge>
                      )}
                      <Badge size="s" status="neutral">
                        {folder.noteCount}
                      </Badge>
                    </ListItemMeta>
                  </Link>
                </ListItemContent>
              </ListItem>
            ))}

            {notes.map((note) => (
              <ListItem key={`note:${note.id}`}>
                <ListItemContent asChild disclosure={false}>
                  <Link
                    to={noteRoute(note.id, effectiveSlug(note.slug, note.title))}
                    data-testid="folder-summary-note"
                    data-id={note.id}
                  >
                    {folders.length > 0 && (
                      <ListItemMedia>
                        <Icon icon={FileText} usage="slot" size="s" color="muted" />
                      </ListItemMedia>
                    )}
                    <ListItemTitle>{note.title}</ListItemTitle>
                    <ListItemMeta>
                      <Text as="span" size="caption-l" color="muted" tabularNums>
                        {formatTimeAgo(note.modifiedAt, bcp47, t, port.nowMs())}
                      </Text>
                    </ListItemMeta>
                  </Link>
                </ListItemContent>
              </ListItem>
            ))}
          </List>
        )}
      </CardBody>
    </Card>
  );
}
