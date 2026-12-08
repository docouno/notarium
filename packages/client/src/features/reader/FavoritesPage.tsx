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
  IconButton,
  List,
  ListItem,
  ListItemActions,
  ListItemContent,
  ListItemDescription,
  ListItemMedia,
  ListItemMeta,
  ListItemTitle,
  Text,
  Tooltip,
  useToast,
} from '@docouno/unica';
import { FileText, Star } from 'lucide-react';
import { effectiveSlug, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { formatTimeAgo, useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { PageHeader } from '../../widgets/PageHeader/PageHeader.js';
import styles from './ReaderPages.module.css';

export function FavoritesPage(): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { bcp47, t } = useI18n();

  const tree = useMemo(() => {
    void dataVersion;
    return port.getSpaceTree(space);
  }, [dataVersion, port, space]);

  const favoriteIds = useMemo(() => {
    void dataVersion;
    return port.getFavoriteIds(space);
  }, [dataVersion, port, space]);

  const favoriteNotes = useMemo(
    () => (tree?.notes ?? []).filter((note) => favoriteIds.has(note.id)),
    [favoriteIds, tree],
  );

  return (
    <div className={styles.page} data-testid="favorites-page">
      <PageHeader
        icon={Star}
        title={t('reader.favorites.title')}
        description={t('reader.favorites.description', { space: activeSpace.name })}
      />

      <Card size="l" variant="outline">
        <CardHeader>
          <CardTitle as="h2">{t('reader.favorites.notesHeading')}</CardTitle>
          <CardAction>
            <Badge size="s" status="neutral">
              {favoriteNotes.length}
            </Badge>
          </CardAction>
        </CardHeader>
        <CardBody>
          {favoriteNotes.length === 0 ? (
            <Empty size="s">
              <EmptyMedia icon={Star} color="muted" />
              <EmptyTitle as="h3">{t('reader.favorites.emptyTitle')}</EmptyTitle>
              <EmptyDescription>{t('reader.favorites.emptyBody')}</EmptyDescription>
            </Empty>
          ) : (
            <List aria-label={t('reader.favorites.notesAria')} markers={false} dividers size="m">
              {favoriteNotes.map((note) => (
                <ListItem key={note.id} data-testid="favorite-note-row">
                  <ListItemContent asChild disclosure={false}>
                    <Link to={noteRoute(note.id, effectiveSlug(note.slug, note.title))}>
                      <ListItemMedia>
                        <Icon icon={FileText} usage="slot" size="s" color="muted" />
                      </ListItemMedia>
                      <ListItemTitle>{note.title}</ListItemTitle>
                      <ListItemDescription>
                        {note.folderPath ? `${note.folderPath} — ${note.excerpt}` : note.excerpt}
                      </ListItemDescription>
                      <ListItemMeta>
                        <Text as="span" size="caption-l" color="muted" tabularNums>
                          {formatTimeAgo(note.modifiedAt, bcp47, t, port.nowMs())}
                        </Text>
                      </ListItemMeta>
                    </Link>
                  </ListItemContent>
                  <ListItemActions>
                    <Tooltip label={t('shell.header.removeFavorite')}>
                      <IconButton
                        size="s"
                        variant="ghost"
                        icon={Star}
                        aria-label={`${t('shell.header.removeFavorite')}: ${note.title}`}
                        onClick={() => {
                          port.toggleFavorite(space, note.id);
                          toast.show({
                            title: t('shell.header.removedFavoriteToast'),
                            description: note.title,
                            status: 'info',
                          });
                        }}
                      />
                    </Tooltip>
                  </ListItemActions>
                </ListItem>
              ))}
            </List>
          )}
        </CardBody>
      </Card>
    </div>
  );
}
