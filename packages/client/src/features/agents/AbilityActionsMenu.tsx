import type { ReactElement } from 'react';
import { useNavigate } from 'react-router';
import {
  IconButton,
  Menu,
  MenuContent,
  MenuItem,
  MenuSeparator,
  MenuSub,
  MenuSubContent,
  MenuSubTrigger,
  MenuTrigger,
  useToast,
} from '@docouno/unica';
import {
  MoreVertical,
  Pencil,
  Plus,
  Power,
  PowerOff,
  SlidersHorizontal,
  Trash2,
} from 'lucide-react';
import { abilityDetailRoute, contextRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { AbilityRecord, FolderEntry } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import { useAgentsState } from './agentsContext.js';

export function AbilityActionsMenu({
  ability,
  projects,
  inDetail = false,
}: {
  readonly ability: AbilityRecord;
  readonly projects: readonly FolderEntry[];
  readonly inDetail?: boolean;
}): ReactElement {
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();
  const navigate = useNavigate();
  const { startEditAbility, setInstallTarget, setDeleteTarget } = useAgentsState();

  const isOwned = ability.source === 'owned';
  const isSystem = ability.source === 'system';
  const isCatalog = ability.source === 'catalog';
  const isOwnedRole = isOwned && ability.kind === 'role';

  const applicableProjects =
    ability.home === 'space'
      ? projects.filter(
          (p) =>
            Boolean(p.projectSlug) &&
            (ability.allProjects || ability.projectSlugs.includes(p.projectSlug!)),
        )
      : [];

  const handleEdit = (): void => {
    if (!inDetail) {
      Promise.resolve(
        navigate(abilityDetailRoute(ability.kind, ability.source, ability.locator)),
      ).catch(() => undefined);
    }
    startEditAbility(ability);
  };

  const handleToggle = (): void => {
    const updated = port.toggleAbilityEnabled(ability.id);
    if (updated) {
      toast.show({
        title: updated.enabled
          ? t('agents.abilities.toastEnabled')
          : t('agents.abilities.toastDisabled'),
        description: updated.title,
        status: 'info',
      });
    }
  };

  return (
    <Menu>
      <MenuTrigger asChild>
        <IconButton
          size="s"
          variant="ghost"
          icon={MoreVertical}
          aria-label={t('agents.abilities.actionsAria')}
          onClick={(event) => event.stopPropagation()}
          data-testid={`ability-menu-${ability.locator}`}
        />
      </MenuTrigger>
      <MenuContent align="end">
        {isOwned && !inDetail && (
          <MenuItem
            icon={Pencil}
            onClick={handleEdit}
            data-testid={`ability-edit-${ability.locator}`}
          >
            {t('agents.abilities.actionEdit')}
          </MenuItem>
        )}

        {isOwnedRole && ability.home === 'personal' && (
          <MenuItem
            icon={SlidersHorizontal}
            onClick={() => {
              Promise.resolve(navigate(contextRoute('personal', ability.locator))).catch(
                () => undefined,
              );
            }}
            data-testid={`ability-configure-${ability.locator}`}
          >
            {t('agents.abilities.actionConfigureContext')}
          </MenuItem>
        )}

        {isOwnedRole && ability.home === 'project' && ability.projectSlug && (
          <MenuItem
            icon={SlidersHorizontal}
            onClick={() => {
              Promise.resolve(navigate(contextRoute(ability.projectSlug, ability.locator))).catch(
                () => undefined,
              );
            }}
            data-testid={`ability-configure-${ability.locator}`}
          >
            {t('agents.abilities.actionConfigureContext')}
          </MenuItem>
        )}

        {isOwnedRole && ability.home === 'space' && applicableProjects.length > 0 && (
          <MenuSub>
            <MenuSubTrigger icon={SlidersHorizontal}>
              {t('agents.abilities.actionConfigureContext')}
            </MenuSubTrigger>
            <MenuSubContent>
              {applicableProjects.map((proj) => (
                <MenuItem
                  key={proj.projectSlug}
                  onClick={() => {
                    Promise.resolve(
                      navigate(contextRoute(proj.projectSlug, ability.locator)),
                    ).catch(() => undefined);
                  }}
                >
                  {proj.name}
                </MenuItem>
              ))}
            </MenuSubContent>
          </MenuSub>
        )}

        {(isOwned || isSystem) && (
          <MenuItem
            icon={ability.enabled ? PowerOff : Power}
            onClick={handleToggle}
            data-testid={`ability-toggle-${ability.locator}`}
          >
            {ability.enabled
              ? t('agents.abilities.actionDisable')
              : t('agents.abilities.actionEnable')}
          </MenuItem>
        )}

        {isCatalog && (
          <MenuItem
            icon={Plus}
            onClick={() => setInstallTarget(ability)}
            data-testid={`ability-install-${ability.locator}`}
          >
            {t('agents.abilities.actionAdd')}
          </MenuItem>
        )}

        {isOwned && (
          <>
            <MenuSeparator />
            <MenuItem
              icon={Trash2}
              tone="danger"
              onClick={() => setDeleteTarget(ability)}
              data-testid={`ability-delete-${ability.locator}`}
            >
              {t('agents.abilities.actionDelete')}
            </MenuItem>
          </>
        )}
      </MenuContent>
    </Menu>
  );
}
