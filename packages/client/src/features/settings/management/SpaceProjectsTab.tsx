import { useMemo, type ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Badge,
  Button,
  Code,
  Empty,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  PageHeader,
  SectionNavTrigger,
  SettingsSection,
  Table,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableHeader,
  TableRow,
  Text,
  useToast,
} from '@docouno/unica';
import { Folders } from 'lucide-react';
import { folderRoute } from '../../../app/routePaths.js';
import { useDataPort } from '../../../data/ports.js';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';

export function SpaceProjectsTab(): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();

  const projects = useMemo(() => {
    void dataVersion;
    return port.getSpaceSettings(space)?.projects ?? [];
  }, [dataVersion, port, space]);

  return (
    <div className={styles.column} data-testid="management-projects">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.management')}
            closeLabel={t('common.actions.close')}
          >
            {t('management.projects.title')}
          </SectionNavTrigger>
        }
        description={t('management.projects.description')}
      />

      <div className={styles.sections}>
        <SettingsSection title={t('management.projects.markedCount', { count: projects.length })}>
          {projects.length === 0 ? (
            <Empty size="s">
              <EmptyMedia icon={Folders} color="muted" />
              <EmptyTitle as="h3">{t('management.projects.emptyTitle')}</EmptyTitle>
              <EmptyDescription>
                {t('management.projects.emptyBody', { space: activeSpace.name })}
              </EmptyDescription>
            </Empty>
          ) : (
            <TableContainer aria-label={t('management.projects.tableAria')}>
              <Table size="m" aria-label={t('management.projects.tableAria')}>
                <TableHeader>
                  <TableRow>
                    <TableHead scope="col">{t('management.projects.colProject')}</TableHead>
                    <TableHead scope="col">{t('management.projects.colHandle')}</TableHead>
                    <TableHead scope="col" align="end">
                      {t('management.projects.colNotes')}
                    </TableHead>
                    <TableHead scope="col" align="end">
                      {t('management.projects.colAction')}
                    </TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {projects.map((project) => (
                    <TableRow key={project.id}>
                      <TableCell>
                        <div className={styles.cellMain}>
                          <Text as="span" size="body-s" weight="medium" color="primary">
                            {project.displayName}
                          </Text>
                          <Text as="span" size="caption-l" color="muted">
                            /{project.path}
                          </Text>
                        </div>
                      </TableCell>
                      <TableCell>
                        <Code>
                          {space}/{project.slug}
                        </Code>
                      </TableCell>
                      <TableCell align="end">
                        <Badge size="s" status="neutral">
                          {project.noteCount}
                        </Badge>
                      </TableCell>
                      <TableCell align="end">
                        <div className={styles.tableActions}>
                          <Button asChild size="s" variant="ghost" tone="neutral">
                            <Link to={folderRoute(space, project.path)}>
                              {t('common.actions.open')}
                            </Link>
                          </Button>
                          <Button
                            size="s"
                            variant="ghost"
                            tone="danger"
                            onClick={() => {
                              port.unmarkProject(space, project.id);
                              toast.show({
                                title: t('management.projects.unmarkedToastTitle'),
                                description: t('management.projects.unmarkedToastBody', {
                                  path: project.path,
                                }),
                                status: 'info',
                              });
                            }}
                          >
                            {t('management.projects.unmark')}
                          </Button>
                        </div>
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </TableContainer>
          )}
        </SettingsSection>
      </div>
    </div>
  );
}
