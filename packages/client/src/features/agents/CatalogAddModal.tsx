import { useMemo, useState, type ReactElement } from 'react';
import { useNavigate } from 'react-router';
import {
  Button,
  Checkbox,
  FormField,
  FormFieldLabel,
  Modal,
  ModalBody,
  ModalClose,
  ModalContent,
  ModalDescription,
  ModalFooter,
  ModalHeader,
  ModalTitle,
  SegmentedControl,
  Select,
  Switch,
  useToast,
} from '@docouno/unica';
import { abilitiesRoute, abilityDetailRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { AbilityHome } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { useAgentsState } from './agentsContext.js';
import styles from './Abilities.module.css';

export function AbilityModals(): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const { installTarget, setInstallTarget, deleteTarget, setDeleteTarget } = useAgentsState();
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();
  const navigate = useNavigate();

  const projects = useMemo(() => {
    void dataVersion;
    const tree = port.getSpaceTree(space);
    return (tree?.folders ?? []).filter((f) => f.isProject && f.projectSlug);
  }, [dataVersion, port, space]);

  const [dest, setDest] = useState<'personal' | 'space' | 'project'>('personal');
  const [projectSlug, setProjectSlug] = useState<string>(projects[0]?.projectSlug ?? '');
  const [allProjects, setAllProjects] = useState(true);
  const [selectedProjects, setSelectedProjects] = useState<readonly string[]>(() =>
    projects.map((p) => p.projectSlug!).filter(Boolean),
  );

  const effectiveProject = projectSlug || projects[0]?.projectSlug || '';

  const handleInstall = (): void => {
    if (!installTarget) {
      return;
    }
    const home: AbilityHome = installTarget.kind === 'skill' && dest === 'project' ? 'space' : dest;
    const installed = port.installCatalogAbility({
      packageId: installTarget.locator,
      home,
      ...(home !== 'personal' ? { space } : {}),
      ...(home === 'project' && effectiveProject ? { projectSlug: effectiveProject } : {}),
      allProjects: home === 'project' ? false : allProjects,
      projectSlugs:
        home === 'project'
          ? effectiveProject
            ? [effectiveProject]
            : []
          : allProjects
            ? projects.map((p) => p.projectSlug!).filter(Boolean)
            : selectedProjects,
    });
    setInstallTarget(null);
    if (installed) {
      toast.show({
        title: t('agents.abilities.toastInstalled'),
        description: installed.title,
        status: 'success',
      });
      Promise.resolve(
        navigate(abilityDetailRoute(installed.kind, 'owned', installed.locator)),
      ).catch(() => undefined);
    }
  };

  const handleDelete = (): void => {
    if (!deleteTarget) {
      return;
    }
    const targetKind = deleteTarget.kind;
    const targetTitle = deleteTarget.title;
    const ok = port.deleteAbility(deleteTarget.id);
    setDeleteTarget(null);
    if (ok) {
      toast.show({
        title: t('agents.abilities.toastDeleted'),
        description: targetTitle,
        status: 'info',
      });
      Promise.resolve(navigate(abilitiesRoute(targetKind))).catch(() => undefined);
    }
  };

  return (
    <>
      <Modal
        open={Boolean(installTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setInstallTarget(null);
          }
        }}
      >
        <ModalContent width="s" data-testid="catalog-install-modal">
          <ModalHeader>
            <ModalTitle>{t('agents.abilities.addModalTitle')}</ModalTitle>
            <ModalDescription>
              {t('agents.abilities.addModalDescription', { title: installTarget?.title ?? '' })}
            </ModalDescription>
          </ModalHeader>
          <ModalBody>
            <div className={styles.modalFields}>
              <FormField>
                <FormFieldLabel>{t('agents.abilities.addModalDestination')}</FormFieldLabel>
                <SegmentedControl
                  size="s"
                  width="full"
                  aria-label={t('agents.abilities.addModalDestination')}
                  value={dest}
                  onValueChange={(next) => setDest(next as 'personal' | 'space' | 'project')}
                  items={
                    installTarget?.kind === 'role'
                      ? [
                          { value: 'personal', label: t('agents.abilities.homePersonal') },
                          { value: 'space', label: activeSpace.name },
                          ...(projects.length > 0
                            ? [{ value: 'project', label: t('agents.abilities.filterProject') }]
                            : []),
                        ]
                      : [
                          { value: 'personal', label: t('agents.abilities.homePersonal') },
                          { value: 'space', label: activeSpace.name },
                        ]
                  }
                />
              </FormField>

              {installTarget?.kind === 'role' && dest === 'project' && projects.length > 0 && (
                <FormField>
                  <FormFieldLabel>{t('agents.abilities.addModalProject')}</FormFieldLabel>
                  <Select
                    size="s"
                    aria-label={t('agents.abilities.addModalProject')}
                    value={effectiveProject}
                    onValueChange={(next) => {
                      if (next) {
                        setProjectSlug(next);
                      }
                    }}
                    options={projects.map((p) => ({ value: p.projectSlug!, label: p.name }))}
                  />
                </FormField>
              )}

              {dest === 'space' && projects.length > 0 && (
                <div className={styles.modalFields}>
                  <Switch
                    size="s"
                    label={t('agents.abilities.addModalAllProjects')}
                    checked={allProjects}
                    onCheckedChange={setAllProjects}
                  />
                  {!allProjects && (
                    <div className={styles.checkboxList}>
                      {projects.map((proj) => {
                        const slug = proj.projectSlug!;
                        const checked = selectedProjects.includes(slug);
                        return (
                          <Checkbox
                            key={slug}
                            size="s"
                            label={proj.name}
                            checked={checked}
                            onCheckedChange={(next) =>
                              setSelectedProjects((prev) =>
                                next ? [...prev, slug] : prev.filter((item) => item !== slug),
                              )
                            }
                          />
                        );
                      })}
                    </div>
                  )}
                </div>
              )}
            </div>
          </ModalBody>
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="ghost">
                {t('common.actions.cancel')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="primary"
              tone="accent"
              onClick={handleInstall}
              data-testid="catalog-install-confirm"
            >
              {t('agents.abilities.addModalConfirm')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>

      <Modal
        open={Boolean(deleteTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setDeleteTarget(null);
          }
        }}
      >
        <ModalContent role="alertdialog" width="s" data-testid="ability-delete-modal">
          <ModalHeader>
            <ModalTitle>{t('agents.abilities.deleteModalTitle')}</ModalTitle>
            <ModalDescription>
              {t('agents.abilities.deleteModalBody', { title: deleteTarget?.title ?? '' })}
            </ModalDescription>
          </ModalHeader>
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="ghost">
                {t('common.actions.cancel')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="primary"
              tone="danger"
              onClick={handleDelete}
              data-testid="ability-delete-confirm"
            >
              {t('agents.abilities.deleteModalConfirm')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </>
  );
}
