import type { ReactElement } from 'react';
import { useNavigate } from 'react-router';
import {
  Icon,
  Menu,
  MenuContent,
  MenuGroup,
  MenuItem,
  MenuLabel,
  MenuRadioGroup,
  MenuRadioItem,
  MenuSeparator,
  MenuTrigger,
  Text,
} from '@docouno/unica';
import { Box, ChevronDown, SlidersHorizontal, User } from 'lucide-react';
import { spaceRoute, workspaceManagementRoute } from '../app/routePaths.js';
import { useI18n } from '../i18n/index.js';
import { useWorkspace } from './WorkspaceContext.js';
import styles from './SpaceSwitcher.module.css';

export function SpaceSwitcher({
  onNavigateComplete,
  testId = 'space-switcher-trigger',
}: {
  readonly onNavigateComplete?: () => void;
  readonly testId?: string;
}): ReactElement {
  const { space, activeSpace, spaces } = useWorkspace();
  const navigate = useNavigate();
  const { t } = useI18n();

  return (
    <Menu size="s">
      <MenuTrigger asChild>
        <button
          type="button"
          className={styles.spaceButton}
          aria-label={t('shell.explorer.switchSpaceAria', { space: activeSpace.name })}
          data-testid={testId}
        >
          <span className={styles.spaceIcon} aria-hidden="true">
            <Icon icon={activeSpace.personal ? User : Box} usage="slot" size="s" color="muted" />
          </span>
          <Text as="span" size="body-s" weight="semibold" truncate className={styles.spaceName}>
            {activeSpace.name}
          </Text>
          <span className={styles.spaceCaret} aria-hidden="true">
            <Icon icon={ChevronDown} usage="slot" size="s" color="muted" />
          </span>
        </button>
      </MenuTrigger>
      <MenuContent align="start" aria-label={t('shell.explorer.spacesMenuAria')}>
        <MenuRadioGroup
          value={space}
          onValueChange={(nextSpace) => {
            if (nextSpace && nextSpace !== space) {
              Promise.resolve(navigate(spaceRoute(nextSpace))).catch(() => undefined);
              onNavigateComplete?.();
            }
          }}
        >
          <MenuGroup>
            <MenuLabel>{t('shell.explorer.spacesGroup')}</MenuLabel>
            {spaces.map((item) => (
              <MenuRadioItem
                key={item.slug}
                value={item.slug}
                description={
                  item.personal
                    ? t('shell.explorer.personal')
                    : t('shell.leftRail.membersCount', { count: item.memberCount })
                }
              >
                {item.name}
              </MenuRadioItem>
            ))}
          </MenuGroup>
        </MenuRadioGroup>
        <MenuSeparator />
        <MenuItem
          icon={SlidersHorizontal}
          onClick={() => {
            Promise.resolve(navigate(workspaceManagementRoute(space))).catch(() => undefined);
            onNavigateComplete?.();
          }}
        >
          {t('shell.explorer.spaceManagement')}
        </MenuItem>
      </MenuContent>
    </Menu>
  );
}
