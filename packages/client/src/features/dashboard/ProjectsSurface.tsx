import type { ReactElement } from 'react';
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
  ListItemDescription,
  ListItemMedia,
  ListItemMeta,
  ListItemTitle,
  Text,
} from '@docouno/unica';
import { FolderKanban, Folders } from 'lucide-react';
import { folderRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { formatExactDateTime, formatTimeAgo, useI18n } from '../../i18n/index.js';
import { useDashboardOutlet } from './DashboardContext.js';
import styles from './Dashboard.module.css';

export function ProjectsSurface(): ReactElement {
  const { space, snapshot } = useDashboardOutlet();
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const { projects } = snapshot;

  return (
    <div className={styles.surface} data-testid="dash-surface-projects">
      <Card size="l" variant="outline" data-testid="dash-projects">
        <CardHeader>
          <CardTitle as="h2" className={styles.cardHeading}>
            <Icon icon={Folders} usage="slot" size="s" color="muted" />
            {t('dashboard.projects.title')}
          </CardTitle>
          {projects.length > 0 && (
            <CardAction>
              <Badge size="s" status="neutral">
                {projects.length}
              </Badge>
            </CardAction>
          )}
        </CardHeader>

        <CardBody>
          {projects.length === 0 ? (
            <Empty size="s">
              <EmptyMedia icon={Folders} color="muted" />
              <EmptyTitle as="h3">{t('dashboard.projects.emptyTitle')}</EmptyTitle>
              <EmptyDescription>{t('dashboard.projects.emptyBody')}</EmptyDescription>
            </Empty>
          ) : (
            <List aria-label={t('dashboard.projects.listAria')} markers={false} dividers size="m">
              {projects.map((project) => (
                <ListItem key={project.id}>
                  <ListItemContent asChild>
                    <Link to={folderRoute(space, project.path)} data-testid="project-row">
                      <ListItemMedia>
                        <Icon icon={FolderKanban} usage="slot" size="m" color="muted" />
                      </ListItemMedia>
                      <ListItemTitle>{project.displayName}</ListItemTitle>
                      <ListItemDescription>
                        {t('dashboard.projects.rowMeta', {
                          summary: project.summary,
                          count: project.noteCount,
                        })}
                      </ListItemDescription>
                      <ListItemMeta>
                        <span className={styles.rowTrailing}>
                          <Text
                            as="span"
                            size="caption-l"
                            color="muted"
                            tabularNums
                            title={formatExactDateTime(project.lastAt, bcp47, t)}
                          >
                            {formatTimeAgo(project.lastAt, bcp47, t, port.nowMs())}
                          </Text>
                          <Badge size="s" status="neutral">
                            {project.recentEvents}
                          </Badge>
                        </span>
                      </ListItemMeta>
                    </Link>
                  </ListItemContent>
                </ListItem>
              ))}
            </List>
          )}
        </CardBody>
      </Card>
    </div>
  );
}
