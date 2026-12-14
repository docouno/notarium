import type { ReactElement } from 'react';
import {
  Badge,
  Code,
  PageHeader,
  PropertyRow,
  SectionNavTrigger,
  SettingsGroup,
  SettingsSection,
  Text,
} from '@docouno/unica';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';

export function AboutTab(): ReactElement {
  const { platform } = useWorkspace();
  const { t } = useI18n();

  return (
    <div className={styles.column} data-testid="settings-about">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.settings')}
            closeLabel={t('common.actions.close')}
          >
            {t('settings.about.title')}
          </SectionNavTrigger>
        }
        description={t('settings.about.description')}
      />

      <div className={styles.sections}>
        <SettingsSection title={t('settings.about.versionSection')}>
          <SettingsGroup>
            <PropertyRow label={t('settings.about.clientLabel')}>
              <Text as="span" size="body-xs" color="secondary" tabularNums>
                1.0.0-dev ({platform})
              </Text>
            </PropertyRow>
            <PropertyRow label={t('settings.about.dataSourceLabel')}>
              <Badge size="s" status="neutral">
                {t('settings.about.dataSourceFixture')}
              </Badge>
            </PropertyRow>
            <PropertyRow label={t('settings.about.designSystemLabel')}>
              <Code>@docouno/unica 0.1.0</Code>
            </PropertyRow>
          </SettingsGroup>
        </SettingsSection>

        <SettingsSection
          title={t('settings.about.searchSection')}
          description={t('settings.about.searchDescription')}
        >
          <SettingsGroup>
            <PropertyRow label={t('settings.about.modeLabel')}>
              <Text as="span" size="body-xs" color="secondary">
                {t('settings.about.modeValue')}
              </Text>
            </PropertyRow>
            <PropertyRow label={t('settings.about.embedderLabel')}>
              <Text as="span" size="body-xs" color="secondary">
                {t('settings.about.embedderValue')}
              </Text>
            </PropertyRow>
            <PropertyRow label={t('settings.about.graphBoostLabel')}>
              <Badge size="s" status="success" dot>
                {t('common.status.enabled')}
              </Badge>
            </PropertyRow>
          </SettingsGroup>
        </SettingsSection>

        <SettingsSection title={t('settings.about.storageSection')}>
          <SettingsGroup>
            <PropertyRow label={t('settings.about.localEngineLabel')}>
              <Text as="span" size="body-xs" color="secondary">
                {t('settings.about.localEngineValue')}
              </Text>
            </PropertyRow>
            <PropertyRow label={t('settings.about.licenseLabel')}>
              <Text as="span" size="body-xs" color="secondary">
                {t('settings.about.licenseValue')}
              </Text>
            </PropertyRow>
            <p className={styles.disclosure}>{t('settings.about.disclosure')}</p>
          </SettingsGroup>
        </SettingsSection>
      </div>
    </div>
  );
}
