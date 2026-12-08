import type { ReactElement } from 'react';
import { Badge, Code, PropertyRow, Text } from '@docouno/unica';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import { SettingsPageColumn, SettingsRowSlot, SettingsSection } from '../SettingsPrimitives.js';
import styles from '../SettingsTabs.module.css';

export function AboutTab(): ReactElement {
  const { platform } = useWorkspace();
  const { t } = useI18n();

  return (
    <SettingsPageColumn
      title={t('settings.about.title')}
      description={t('settings.about.description')}
      testId="settings-about"
    >
      <SettingsSection title={t('settings.about.versionSection')}>
        <SettingsRowSlot>
          <PropertyRow label={t('settings.about.clientLabel')}>
            <Text as="span" size="body-xs" color="secondary" tabularNums>
              1.0.0-dev ({platform})
            </Text>
          </PropertyRow>
        </SettingsRowSlot>
        <SettingsRowSlot>
          <PropertyRow label={t('settings.about.dataSourceLabel')}>
            <Badge size="s" status="neutral">
              {t('settings.about.dataSourceFixture')}
            </Badge>
          </PropertyRow>
        </SettingsRowSlot>
        <SettingsRowSlot>
          <PropertyRow label={t('settings.about.designSystemLabel')}>
            <Code>@docouno/unica 0.1.0</Code>
          </PropertyRow>
        </SettingsRowSlot>
      </SettingsSection>

      <SettingsSection
        title={t('settings.about.searchSection')}
        description={t('settings.about.searchDescription')}
      >
        <SettingsRowSlot>
          <PropertyRow label={t('settings.about.modeLabel')}>
            <Text as="span" size="body-xs" color="secondary">
              {t('settings.about.modeValue')}
            </Text>
          </PropertyRow>
        </SettingsRowSlot>
        <SettingsRowSlot>
          <PropertyRow label={t('settings.about.embedderLabel')}>
            <Text as="span" size="body-xs" color="secondary">
              {t('settings.about.embedderValue')}
            </Text>
          </PropertyRow>
        </SettingsRowSlot>
        <SettingsRowSlot>
          <PropertyRow label={t('settings.about.graphBoostLabel')}>
            <Badge size="s" status="success" dot>
              {t('common.status.enabled')}
            </Badge>
          </PropertyRow>
        </SettingsRowSlot>
      </SettingsSection>

      <SettingsSection title={t('settings.about.storageSection')}>
        <SettingsRowSlot>
          <PropertyRow label={t('settings.about.localEngineLabel')}>
            <Text as="span" size="body-xs" color="secondary">
              {t('settings.about.localEngineValue')}
            </Text>
          </PropertyRow>
        </SettingsRowSlot>
        <SettingsRowSlot>
          <PropertyRow label={t('settings.about.licenseLabel')}>
            <Text as="span" size="body-xs" color="secondary">
              {t('settings.about.licenseValue')}
            </Text>
          </PropertyRow>
        </SettingsRowSlot>
        <SettingsRowSlot>
          <p className={styles.disclosure}>{t('settings.about.disclosure')}</p>
        </SettingsRowSlot>
      </SettingsSection>
    </SettingsPageColumn>
  );
}
