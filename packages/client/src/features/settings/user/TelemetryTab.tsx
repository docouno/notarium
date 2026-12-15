import { useMemo, useState, type ReactElement } from 'react';
import {
  Button,
  PageHeader,
  SectionNavTrigger,
  Select,
  SettingsGroup,
  SettingsRow,
  SettingsSection,
  StatusDot,
  StickyActionBar,
  Switch,
  Text,
  useToast,
} from '@docouno/unica';
import { useDataPort } from '../../../data/ports.js';
import type { TelemetrySettings } from '../../../data/types.js';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';

const COMPACT_DAYS = [30, 90, 180, 365] as const;
const DETAILED_DAYS = [7, 30, 90] as const;

export function TelemetryTab(): ReactElement {
  const port = useDataPort();
  const { dataVersion } = useWorkspace();
  const toast = useToast();
  const { t } = useI18n();

  const saved = useMemo(() => {
    void dataVersion;
    return port.getUserSettings().telemetry;
  }, [dataVersion, port]);

  const [draft, setDraft] = useState<TelemetrySettings>(saved);

  const dirty =
    draft.detailedEnabled !== saved.detailedEnabled ||
    draft.compactRetentionDays !== saved.compactRetentionDays ||
    draft.detailedRetentionDays !== saved.detailedRetentionDays;

  const compactOptions = useMemo(
    () =>
      COMPACT_DAYS.map((days) => ({
        value: String(days),
        label: t('settings.telemetry.days', { count: days }),
      })),
    [t],
  );

  const allowedDetailed = useMemo(
    () =>
      DETAILED_DAYS.filter((days) => days <= draft.compactRetentionDays).map((days) => ({
        value: String(days),
        label: t('settings.telemetry.days', { count: days }),
      })),
    [draft.compactRetentionDays, t],
  );

  function handleSave(): void {
    port.updateTelemetry(draft);
    toast.show({
      title: t('settings.telemetry.savedToastTitle'),
      description: draft.detailedEnabled
        ? t('settings.telemetry.savedDetailedBody', { days: draft.detailedRetentionDays })
        : t('settings.telemetry.savedCompactBody'),
      status: 'success',
    });
  }

  return (
    <div className={styles.column} data-testid="settings-telemetry">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.settings')}
            closeLabel={t('common.actions.close')}
          >
            {t('settings.telemetry.title')}
          </SectionNavTrigger>
        }
        description={t('settings.telemetry.description')}
      />

      <div className={styles.sections}>
        <SettingsSection
          title={t('settings.telemetry.section')}
          description={t('settings.telemetry.sectionDescription')}
        >
          <SettingsGroup>
            <SettingsRow
              label={t('settings.telemetry.detailedLabel')}
              description={t('settings.telemetry.detailedDescription')}
            >
              <Switch
                size="m"
                checked={draft.detailedEnabled}
                aria-label={t('settings.telemetry.detailedAria')}
                onCheckedChange={(checked) =>
                  setDraft((current) => ({ ...current, detailedEnabled: checked }))
                }
                data-testid="telemetry-detailed-switch"
              />
            </SettingsRow>

            <SettingsRow
              label={t('settings.telemetry.compactRetention')}
              description={t('settings.telemetry.compactRetentionDescription')}
            >
              <div className={styles.inlineControl}>
                <Select
                  size="s"
                  aria-label={t('settings.telemetry.compactRetentionAria')}
                  className={styles.selectWidth}
                  value={String(draft.compactRetentionDays)}
                  onValueChange={(value) => {
                    const nextCompact = Number(value) as TelemetrySettings['compactRetentionDays'];
                    setDraft((current) => ({
                      ...current,
                      compactRetentionDays: nextCompact,
                      detailedRetentionDays:
                        current.detailedRetentionDays > nextCompact
                          ? (Math.min(
                              nextCompact,
                              90,
                            ) as TelemetrySettings['detailedRetentionDays'])
                          : current.detailedRetentionDays,
                    }));
                  }}
                  options={compactOptions}
                />
              </div>
            </SettingsRow>

            <SettingsRow
              label={t('settings.telemetry.detailedRetention')}
              description={t('settings.telemetry.detailedRetentionDescription')}
            >
              <div className={styles.inlineControl}>
                <Select
                  size="s"
                  aria-label={t('settings.telemetry.detailedRetentionAria')}
                  className={styles.selectWidth}
                  disabled={!draft.detailedEnabled}
                  value={String(draft.detailedRetentionDays)}
                  onValueChange={(value) =>
                    setDraft((current) => ({
                      ...current,
                      detailedRetentionDays: Number(
                        value,
                      ) as TelemetrySettings['detailedRetentionDays'],
                    }))
                  }
                  options={allowedDetailed}
                />
              </div>
            </SettingsRow>

            <p className={styles.disclosure}>{t('settings.telemetry.disclosure')}</p>
          </SettingsGroup>
        </SettingsSection>
      </div>

      {dirty && (
        <StickyActionBar
          state="dirty"
          actions={
            <>
              <Button size="s" variant="secondary" tone="neutral" onClick={() => setDraft(saved)}>
                {t('common.actions.discard')}
              </Button>
              <Button size="s" variant="primary" tone="accent" onClick={handleSave}>
                {t('settings.telemetry.saveButton')}
              </Button>
            </>
          }
        >
          <span className={styles.stickyStatus} role="status">
            <StatusDot status="accent" />
            <Text as="span" size="body-xs" color="primary">
              {t('settings.telemetry.unsavedChanges')}
            </Text>
          </span>
        </StickyActionBar>
      )}
    </div>
  );
}
