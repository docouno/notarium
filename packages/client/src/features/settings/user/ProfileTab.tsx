import { useMemo, useState, type ReactElement } from 'react';
import {
  Button,
  FormField,
  Input,
  PageHeader,
  SectionNavTrigger,
  SettingsGroup,
  SettingsSection,
  StatusDot,
  StickyActionBar,
  Text,
  Textarea,
  useToast,
} from '@docouno/unica';
import { useDataPort } from '../../../data/ports.js';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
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
    <div className={styles.column} data-testid="settings-profile">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.settings')}
            closeLabel={t('common.actions.close')}
          >
            {t('settings.profile.title')}
          </SectionNavTrigger>
        }
        description={t('settings.profile.description')}
      />

      <div className={styles.sections}>
        <SettingsSection title={t('settings.profile.section')}>
          <SettingsGroup>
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
          </SettingsGroup>
        </SettingsSection>
      </div>

      {dirty && (
        <StickyActionBar
          state="dirty"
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
            <StatusDot status="accent" />
            <Text as="span" size="body-xs" color="primary">
              {t('settings.profile.unsavedChanges')}
            </Text>
          </span>
        </StickyActionBar>
      )}
    </div>
  );
}
