import { useMemo, useState, type ReactElement } from 'react';
import { Navigate } from 'react-router';
import {
  Button,
  Code,
  FormField,
  Input,
  Modal,
  ModalBody,
  ModalClose,
  ModalContent,
  ModalDescription,
  ModalFooter,
  ModalHeader,
  ModalTitle,
  SettingsRow,
  StickyActionBar,
  Text,
  Textarea,
  useToast,
} from '@docouno/unica';
import { Trash2 } from 'lucide-react';
import { workspaceManagementRoute } from '../../../app/routePaths.js';
import { useDataPort } from '../../../data/ports.js';
import { RichText, useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import { SettingsPageColumn, SettingsRowSlot, SettingsSection } from '../SettingsPrimitives.js';
import styles from '../SettingsTabs.module.css';

const CODE_RENDERERS = {
  code: (text: string) => <Code>{text}</Code>,
};

export function SpaceGeneralTab(): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();

  const snapshot = useMemo(() => {
    void dataVersion;
    return port.getSpaceSettings(space);
  }, [dataVersion, port, space]);

  const [name, setName] = useState(snapshot?.space.name ?? activeSpace.name);
  const [description, setDescription] = useState(
    snapshot?.space.description ?? activeSpace.description,
  );
  const [slug, setSlug] = useState(snapshot?.space.slug ?? activeSpace.slug);
  const [deleteOpen, setDeleteOpen] = useState(false);

  if (activeSpace.personal) {
    return <Navigate to={workspaceManagementRoute(space, 'projects')} replace />;
  }

  const savedName = snapshot?.space.name ?? activeSpace.name;
  const savedDescription = snapshot?.space.description ?? activeSpace.description;
  const savedSlug = snapshot?.space.slug ?? activeSpace.slug;

  const dirty =
    name.trim() !== savedName || description.trim() !== savedDescription || slug !== savedSlug;
  const canSave = dirty && name.trim().length > 0 && slug.trim().length > 0;

  function handleSave(): void {
    if (!canSave) {
      return;
    }
    port.updateSpaceIdentity(space, {
      name: name.trim(),
      description: description.trim(),
    });
    toast.show({
      title: t('management.general.updatedToastTitle'),
      description: t('management.general.updatedToastBody'),
      status: 'success',
    });
  }

  return (
    <SettingsPageColumn
      title={t('management.general.title')}
      description={t('management.general.description')}
      testId="management-general"
    >
      <SettingsSection title={t('management.general.identitySection')}>
        <SettingsRowSlot>
          <div className={styles.formStack}>
            <div className={styles.fieldGrid}>
              <FormField label={t('management.general.displayName')} required>
                <Input
                  size="m"
                  value={name}
                  onChange={(e) => setName(e.currentTarget.value)}
                  maxLength={120}
                  data-testid="space-name-input"
                />
              </FormField>
              <FormField
                label={t('management.general.urlHandle')}
                description={
                  <RichText
                    template={t('management.general.urlHandleDesc', {
                      slug: slug || savedSlug,
                    })}
                    components={CODE_RENDERERS}
                  />
                }
              >
                <Input
                  size="m"
                  value={slug}
                  onChange={(e) =>
                    setSlug(e.currentTarget.value.toLowerCase().replace(/[^a-z0-9_-]/g, ''))
                  }
                  spellCheck={false}
                />
              </FormField>
            </div>

            <FormField
              label={t('management.general.descriptionField')}
              optional={t('common.fields.optional')}
              description={t('management.general.descriptionHelp')}
            >
              <Textarea
                size="m"
                autosize
                minRows={2}
                maxRows={5}
                value={description}
                onChange={(e) => setDescription(e.currentTarget.value)}
              />
            </FormField>

            {snapshot && snapshot.aliases.length > 0 && (
              <Text as="p" size="caption-l" color="muted">
                {t('management.general.formerHandles', {
                  aliases: snapshot.aliases.join(', '),
                })}
              </Text>
            )}
          </div>
        </SettingsRowSlot>
      </SettingsSection>

      <SettingsSection
        title={t('management.general.dangerSection')}
        description={t('management.general.dangerDescription')}
        danger
      >
        <SettingsRowSlot>
          <SettingsRow
            label={t('management.general.deleteSpaceLabel', { name: savedName })}
            description={t('management.general.deleteSpaceDescription')}
          >
            <Button
              size="s"
              variant="secondary"
              iconLeft={Trash2}
              onClick={() => setDeleteOpen(true)}
            >
              {t('management.general.moveToTrash')}
            </Button>
          </SettingsRow>
        </SettingsRowSlot>
      </SettingsSection>

      {dirty && (
        <StickyActionBar
          state="dirty"
          aria-label={t('management.general.unsavedChanges')}
          actions={
            <>
              <Button
                size="s"
                variant="secondary"
                tone="neutral"
                onClick={() => {
                  setName(savedName);
                  setDescription(savedDescription);
                  setSlug(savedSlug);
                }}
              >
                {t('common.actions.discard')}
              </Button>
              <Button
                size="s"
                variant="primary"
                tone="accent"
                disabled={!canSave}
                onClick={handleSave}
              >
                {t('management.general.saveChanges')}
              </Button>
            </>
          }
        >
          <span className={styles.stickyStatus} role="status">
            <span className={styles.dirtyDot} aria-hidden="true" />
            <Text as="span" size="body-xs" color="primary">
              {t('management.general.unsavedChanges')}
            </Text>
          </span>
        </StickyActionBar>
      )}

      <Modal open={deleteOpen} onOpenChange={setDeleteOpen}>
        <ModalContent width="s" role="alertdialog" dismissOnBackdrop>
          <ModalHeader>
            <ModalTitle>{t('management.general.deleteModalTitle', { name: savedName })}</ModalTitle>
            <ModalDescription>{t('management.general.deleteModalDescription')}</ModalDescription>
          </ModalHeader>
          <ModalBody>
            <Text size="body-s" color="secondary">
              {t('management.general.deleteModalBody')}
            </Text>
          </ModalBody>
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="secondary" tone="neutral">
                {t('common.actions.cancel')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="primary"
              tone="danger"
              onClick={() => {
                setDeleteOpen(false);
                toast.show({
                  title: t('management.general.deleteToastTitle'),
                  description: t('management.general.deleteToastBody', { name: savedName }),
                  status: 'info',
                });
              }}
            >
              {t('management.general.moveToTrash')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </SettingsPageColumn>
  );
}
