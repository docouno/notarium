import { Fragment, useMemo, type ReactElement } from 'react';
import { useNavigate, useParams } from 'react-router';
import { Divider, NavItem, NavList, SectionLayout, type NavItemProps } from '@docouno/unica';
import { ArrowLeftRight, Folders, SlidersHorizontal, Table2, Users } from 'lucide-react';
import {
  parseSpaceManagementTab,
  workspaceManagementRoute,
  type SpaceManagementTab,
} from '../../../app/routePaths.js';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';
import { SpaceFieldsTab } from './SpaceFieldsTab.js';
import { SpaceGeneralTab } from './SpaceGeneralTab.js';
import { SpaceImportExportTab } from './SpaceImportExportTab.js';
import { SpaceMembersTab } from './SpaceMembersTab.js';
import { SpaceProjectsTab } from './SpaceProjectsTab.js';

interface ManagementNavGroup {
  readonly id: string;
  readonly ariaLabel: string;
  readonly items: readonly {
    readonly id: SpaceManagementTab;
    readonly label: string;
    readonly icon: NavItemProps['icon'];
    readonly count?: number;
  }[];
}

export function SpaceManagementPage(): ReactElement {
  const { tab } = useParams<{ tab?: string }>();
  const navigate = useNavigate();
  const { space, activeSpace } = useWorkspace();
  const { t } = useI18n();
  const active = tab ? parseSpaceManagementTab(tab) : activeSpace.personal ? 'projects' : 'general';

  const groups = useMemo<readonly ManagementNavGroup[]>(
    () => [
      {
        id: 'workspace',
        ariaLabel: t('management.groups.workspace'),
        items: [
          ...(!activeSpace.personal
            ? [
                {
                  id: 'general' as const,
                  label: t('management.tabs.general'),
                  icon: SlidersHorizontal,
                },
                {
                  id: 'members' as const,
                  label: t('management.tabs.members'),
                  icon: Users,
                  count: activeSpace.memberCount,
                },
              ]
            : []),
          { id: 'projects', label: t('management.tabs.projects'), icon: Folders },
          { id: 'fields', label: t('management.tabs.fields'), icon: Table2 },
        ],
      },
      {
        id: 'data',
        ariaLabel: t('management.groups.data'),
        items: [
          {
            id: 'import-export',
            label: t('management.tabs.importExport'),
            icon: ArrowLeftRight,
          },
        ],
      },
    ],
    [activeSpace.memberCount, activeSpace.personal, t],
  );

  function renderPanel(): ReactElement {
    switch (active) {
      case 'general':
        return <SpaceGeneralTab key={activeSpace.slug} />;
      case 'members':
        return <SpaceMembersTab />;
      case 'projects':
        return <SpaceProjectsTab />;
      case 'fields':
        return <SpaceFieldsTab />;
      case 'import-export':
        return <SpaceImportExportTab />;
    }
  }

  return (
    <div className={styles.stage}>
      <SectionLayout
        navigation={(close) => (
          <div className={styles.rail} data-testid="section-layout-rail">
            {groups.map((group, index) => (
              <Fragment key={group.id}>
                {index > 0 && (
                  <div className={styles.groupSep} aria-hidden="true">
                    <Divider />
                  </div>
                )}
                <NavList
                  aria-label={group.ariaLabel}
                  value={active}
                  onActivate={(value) => {
                    close();
                    Promise.resolve(
                      navigate(workspaceManagementRoute(space, value as SpaceManagementTab)),
                    ).catch(() => undefined);
                  }}
                >
                  {group.items.map((item) => (
                    <NavItem
                      key={item.id}
                      value={item.id}
                      label={item.label}
                      icon={item.icon}
                      {...(item.count !== undefined ? { count: item.count } : {})}
                    />
                  ))}
                </NavList>
              </Fragment>
            ))}
          </div>
        )}
      >
        {renderPanel()}
      </SectionLayout>
    </div>
  );
}
