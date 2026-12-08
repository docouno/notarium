import { useMemo, useState, type ReactElement } from 'react';
import {
  Button,
  FormField,
  Input,
  StickyActionBar,
  Text,
  Textarea,
  useToast,
} from '@docouno/unica';
import { useDataPort } from '../../../data/ports.js';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import { SettingsPageColumn, SettingsRowSlot, SettingsSection } from '../SettingsPrimitives.js';
import styles from '../SettingsTabs.module.css';

export function ProfileTab(): ReactElement {
  const port = useDataPort();
  const { dataVersion } = useWorkspace();
  const toast = useToast();
  const { t } = useI18n();

  const saved = useMemo(() => {
    void dataVersion;
    return port.getUserSettings().profile;
  }, [dataVersion, port]);

  const [displayName, setDisplayName] = useState(saved.displayName);
  const [aboutMarkdown, setAboutMarkdown] = useState(saved.aboutMarkdown);

  const dirty = displayName.trim() !== saved.displayName || aboutMarkdown !== saved.aboutMarkdown;
  const canSave = dirty && displayName.trim().length > 0;

  function handleSave(): void {
    if (!canSave) {
      return;
    }
    port.updateProfile({
      displayName: displayName.trim(),
      aboutMarkdown,
    });
    toast.show({
      title: t('settings.profile.savedToastTitle'),
      description: t('settings.profile.savedToastBody'),
      status: 'success',
    });
  }

  function handleDiscard(): void {
    setDisplayName(saved.displayName);
    setAboutMarkdown(saved.aboutMarkdown);
  }

  return (
    <SettingsPageColumn
      title={t('settings.profile.title')}
      description={t('settings.profile.description')}
      testId="settings-profile"
    >
      <SettingsSection title={t('settings.profile.section')}>
        <SettingsRowSlot>
          <div className={styles.formStack}>
            <FormField
              label={t('settings.profile.displayName')}
              description={t('settings.profile.displayNameDescription')}
              required
            >
              <Input
                size="m"
                value={displayName}
                onChange={(e) => setDisplayName(e.currentTarget.value)}
                maxLength={120}
                data-testid="profile-display-name"
              />
            </FormField>

            <FormField
              label={t('settings.profile.aboutYou')}
              description={t('settings.profile.aboutYouDescription')}
            >
              <Textarea
                size="m"
                autosize
                minRows={7}
                maxRows={16}
                value={aboutMarkdown}
                onChange={(e) => setAboutMarkdown(e.currentTarget.value)}
                placeholder={t('settings.profile.aboutYouPlaceholder')}
                data-testid="profile-about"
              />
            </FormField>
          </div>
        </SettingsRowSlot>
      </SettingsSection>

      {dirty && (
        <StickyActionBar
          state="dirty"
          aria-label={t('settings.profile.unsavedChanges')}
          actions={
            <>
              <Button size="s" variant="secondary" tone="neutral" onClick={handleDiscard}>
                {t('common.actions.discard')}
              </Button>
              <Button
                size="s"
                variant="primary"
                tone="accent"
                disabled={!canSave}
                onClick={handleSave}
                data-testid="profile-save"
              >
                {t('settings.profile.saveButton')}
              </Button>
            </>
          }
        >
          <span className={styles.stickyStatus} role="status">
            <span className={styles.dirtyDot} aria-hidden="true" />
            <Text as="span" size="body-xs" color="primary">
              {t('settings.profile.unsavedChanges')}
            </Text>
          </span>
        </StickyActionBar>
      )}
    </SettingsPageColumn>
  );
}
