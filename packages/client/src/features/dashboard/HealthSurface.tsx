import type { ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Badge,
  Card,
  CardAction,
  CardBody,
  CardDescription,
  CardHeader,
  CardTitle,
  Code,
  Empty,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Icon,
  List,
  ListItem,
  ListItemContent,
  ListItemDescription,
  ListItemMeta,
  ListItemTitle,
  Text,
} from '@docouno/unica';
import { History, Link2, Sparkles, Unlink } from 'lucide-react';
import { effectiveSlug, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { formatTimeAgo, RichText, useI18n } from '../../i18n/index.js';
import { useDashboardOutlet } from './DashboardContext.js';
import styles from './Dashboard.module.css';

const CODE_RENDERERS = {
  code: (text: string) => <Code>{text}</Code>,
};

export function HealthSurface(): ReactElement {
  const { snapshot } = useDashboardOutlet();
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const { ghosts, staleAliases, orphans } = snapshot.health;
  const allClear = ghosts.length === 0 && staleAliases.length === 0 && orphans.length === 0;

  if (allClear) {
    return (
      <div className={styles.surface} data-testid="dash-surface-health">
        <Card size="m" variant="outline">
          <CardBody>
            <Empty size="m">
              <EmptyMedia icon={Link2} color="success" />
              <EmptyTitle as="h2">{t('dashboard.health.allClearTitle')}</EmptyTitle>
              <EmptyDescription>{t('dashboard.health.allClearBody')}</EmptyDescription>
            </Empty>
          </CardBody>
        </Card>
      </div>
    );
  }

  return (
    <div className={styles.surface} data-testid="dash-surface-health">
      {ghosts.length > 0 && (
        <Card size="l" variant="outline" data-testid="dash-broken-links">
          <CardHeader>
            <CardTitle as="h2" className={styles.cardHeading}>
              <Icon icon={Unlink} usage="slot" size="s" color="muted" />
              {t('dashboard.health.brokenTitle')}
            </CardTitle>
            <CardDescription>
              <RichText template={t('dashboard.health.brokenBody')} components={CODE_RENDERERS} />
            </CardDescription>
            <CardAction>
              <Badge size="s" status="danger" dot>
                {ghosts.length}
              </Badge>
            </CardAction>
          </CardHeader>
          <CardBody>
            <List
              aria-label={t('dashboard.health.brokenListAria')}
              markers={false}
              dividers
              size="m"
            >
              {ghosts.map((ghost) => {
                const firstSource = ghost.sources[0];
                const badge = (
                  <Badge size="s" status="danger">
                    {t('dashboard.health.refsCount', { count: ghost.refCount })}
                  </Badge>
                );
                return (
                  <ListItem key={ghost.id}>
                    {firstSource ? (
                      <ListItemContent asChild>
                        <Link to={noteRoute(firstSource.id)}>
                          <ListItemTitle>{ghost.target}</ListItemTitle>
                          <ListItemDescription>
                            {t('dashboard.health.referencedFrom', { title: firstSource.title })}
                          </ListItemDescription>
                          <ListItemMeta>{badge}</ListItemMeta>
                        </Link>
                      </ListItemContent>
                    ) : (
                      <ListItemContent>
                        <ListItemTitle>{ghost.target}</ListItemTitle>
                        <ListItemMeta>{badge}</ListItemMeta>
                      </ListItemContent>
                    )}
                  </ListItem>
                );
              })}
            </List>
          </CardBody>
        </Card>
      )}

      {staleAliases.length > 0 && (
        <Card size="l" variant="outline" data-testid="dash-stale-links">
          <CardHeader>
            <CardTitle as="h2" className={styles.cardHeading}>
              <Icon icon={History} usage="slot" size="s" color="muted" />
              {t('dashboard.health.staleTitle')}
            </CardTitle>
            <CardDescription>{t('dashboard.health.staleBody')}</CardDescription>
            <CardAction>
              <Badge size="s" status="warning">
                {staleAliases.length}
              </Badge>
            </CardAction>
          </CardHeader>
          <CardBody>
            <List
              aria-label={t('dashboard.health.staleListAria')}
              markers={false}
              dividers
              size="m"
            >
              {staleAliases.map((edge) => (
                <ListItem key={edge.id}>
                  <ListItemContent asChild>
                    <Link to={noteRoute(edge.sourceId)}>
                      <ListItemTitle>
                        {edge.sourceTitle}{' '}
                        <Text as="span" size="caption-l" color="muted">
                          → {edge.targetTitle}
                        </Text>
                      </ListItemTitle>
                      <ListItemDescription>
                        <RichText
                          template={t('dashboard.health.viaAlias', { label: edge.previousLabel })}
                          components={CODE_RENDERERS}
                        />
                      </ListItemDescription>
                      <ListItemMeta>
                        <Badge size="s" status="neutral">
                          {edge.via === 'note-alias'
                            ? t('dashboard.health.formerName')
                            : t('dashboard.health.formerPath')}
                        </Badge>
                      </ListItemMeta>
                    </Link>
                  </ListItemContent>
                </ListItem>
              ))}
            </List>
          </CardBody>
        </Card>
      )}

      {orphans.length > 0 && (
        <Card size="l" variant="outline" data-testid="dash-orphans">
          <CardHeader>
            <CardTitle as="h2" className={styles.cardHeading}>
              <Icon icon={Sparkles} usage="slot" size="s" color="muted" />
              {t('dashboard.health.orphansTitle')}
            </CardTitle>
            <CardDescription>{t('dashboard.health.orphansBody')}</CardDescription>
            <CardAction>
              <Badge size="s" status="neutral">
                {orphans.length}
              </Badge>
            </CardAction>
          </CardHeader>
          <CardBody>
            <List
              aria-label={t('dashboard.health.orphansListAria')}
              markers={false}
              dividers
              size="m"
            >
              {orphans.map((note) => (
                <ListItem key={note.id}>
                  <ListItemContent asChild>
                    <Link to={noteRoute(note.id, effectiveSlug(note.slug, note.title))}>
                      <ListItemTitle>{note.title}</ListItemTitle>
                      {note.folderPath && (
                        <ListItemDescription>{note.folderPath}</ListItemDescription>
                      )}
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
          </CardBody>
        </Card>
      )}
    </div>
  );
}
