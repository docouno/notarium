import { useMemo, type ReactElement } from 'react';
import { useNavigate, useParams } from 'react-router';
import { ArrowLeftRight, Folders, SlidersHorizontal, Table2, Users } from 'lucide-react';
import {
  parseSpaceManagementTab,
  workspaceManagementRoute,
  type SpaceManagementTab,
} from '../../../app/routePaths.js';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import {
  SectionLayout,
  type SectionNavGroup,
} from '../../../widgets/SectionLayout/SectionLayout.js';
import { SpaceFieldsTab } from './SpaceFieldsTab.js';
import { SpaceGeneralTab } from './SpaceGeneralTab.js';
import { SpaceImportExportTab } from './SpaceImportExportTab.js';
import { SpaceMembersTab } from './SpaceMembersTab.js';
import { SpaceProjectsTab } from './SpaceProjectsTab.js';

export function SpaceManagementPage(): ReactElement {
  const { tab } = useParams<{ tab?: string }>();
  const navigate = useNavigate();
  const { space, activeSpace } = useWorkspace();
  const { t } = useI18n();
  const active = tab ? parseSpaceManagementTab(tab) : activeSpace.personal ? 'projects' : 'general';

  const groups = useMemo<readonly SectionNavGroup[]>(
    () => [
      {
        id: 'workspace',
        ariaLabel: t('management.groups.workspace'),
        items: [
          ...(!activeSpace.personal
            ? [
                {
                  id: 'general',
                  label: t('management.tabs.general'),
                  icon: SlidersHorizontal,
                },
                {
                  id: 'members',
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
    <SectionLayout
      groups={groups}
      activeId={active}
      onSelect={(next) => {
        Promise.resolve(
          navigate(workspaceManagementRoute(space, next as SpaceManagementTab)),
        ).catch(() => undefined);
      }}
    >
      {renderPanel()}
    </SectionLayout>
  );
}
