import { useId, useState, type ReactElement } from 'react';
import {
  Button,
  Dropzone,
  FileList,
  FileListItem,
  PageHeader,
  RadioCard,
  RadioCardGroup,
  SectionNavTrigger,
  SettingsGroup,
  SettingsRow,
  SettingsSection,
  Text,
  useToast,
  type FileIntakeResult,
} from '@docouno/unica';
import { Download } from 'lucide-react';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';

interface StagedImportFile {
  readonly name: string;
  readonly bytes: number;
  readonly file: File;
}

export function SpaceImportExportTab(): ReactElement {
  const { activeSpace } = useWorkspace();
  const toast = useToast();
  const { t } = useI18n();
  const policyHeadingId = useId();

  const [policy, setPolicy] = useState<'revision' | 'skip'>('revision');
  const [files, setFiles] = useState<readonly StagedImportFile[]>([]);

  function handleIntake({ accepted }: FileIntakeResult): void {
    if (accepted.length === 0) {
      return;
    }
    setFiles((current) => {
      const seen = new Set(current.map((f) => f.name));
      const additions = accepted
        .filter((f) => !seen.has(f.name))
        .map((f) => ({ name: f.name, bytes: f.size, file: f }));
      return [...current, ...additions];
    });
  }

  return (
    <div className={styles.column} data-testid="management-import-export">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.management')}
            closeLabel={t('common.actions.close')}
          >
            {t('management.importExport.title')}
          </SectionNavTrigger>
        }
        description={t('management.importExport.description', { space: activeSpace.name })}
      />

      <div className={styles.sections}>
        <SettingsSection
          title={t('management.importExport.importSection')}
          description={t('management.importExport.importDescription')}
        >
          <SettingsGroup>
            <div className={styles.formStack}>
              <Dropzone
                size="m"
                name="workspace-import"
                aria-label={t('management.importExport.dropzoneAria')}
                description={t('management.importExport.dropzoneDescription')}
                accept=".md,.mdx,.zip"
                maxSize={50_000_000}
                value={files.map((f) => f.file)}
                onIntake={handleIntake}
              />

              {files.length > 0 && (
                <FileList aria-label={t('management.importExport.stagedListAria')}>
                  {files.map((item) => (
                    <FileListItem
                      key={item.name}
                      name={item.name}
                      fileSize={item.bytes}
                      state={{ phase: 'queued', label: t('management.importExport.readyToImport') }}
                      onRemove={() =>
                        setFiles((current) => current.filter((f) => f.name !== item.name))
                      }
                    />
                  ))}
                </FileList>
              )}

              <div className={styles.formStack}>
                <Text
                  id={policyHeadingId}
                  as="span"
                  size="body-xs"
                  weight="semibold"
                  color="primary"
                >
                  {t('management.importExport.duplicateHeading')}
                </Text>
                <RadioCardGroup
                  name="import-duplicate-policy"
                  aria-labelledby={policyHeadingId}
                  value={policy}
                  onValueChange={(next) => {
                    if (next === 'revision' || next === 'skip') {
                      setPolicy(next);
                    }
                  }}
                >
                  <RadioCard
                    value="revision"
                    label={t('management.importExport.policyRevisionLabel')}
                    description={t('management.importExport.policyRevisionDesc')}
                  />
                  <RadioCard
                    value="skip"
                    label={t('management.importExport.policySkipLabel')}
                    description={t('management.importExport.policySkipDesc')}
                  />
                </RadioCardGroup>
              </div>

              <div className={styles.actionRow}>
                <Button
                  size="s"
                  variant="primary"
                  tone="accent"
                  disabled={files.length === 0}
                  onClick={() => {
                    const policyLabel =
                      policy === 'revision'
                        ? t('management.importExport.policyRevisionLabel')
                        : t('management.importExport.policySkipLabel');
                    toast.show({
                      title: t('management.importExport.importToastTitle'),
                      description: t('management.importExport.importToastBody', {
                        count: files.length,
                        policy: policyLabel,
                      }),
                      status: 'success',
                    });
                    setFiles([]);
                  }}
                >
                  {t('management.importExport.runImport')}
                </Button>
              </div>
            </div>
          </SettingsGroup>
        </SettingsSection>

        <SettingsSection
          title={t('management.importExport.exportSection')}
          description={t('management.importExport.exportDescription')}
        >
          <SettingsGroup>
            <SettingsRow
              label={t('management.importExport.exportLabel', { space: activeSpace.name })}
              description={t('management.importExport.exportSublabel')}
            >
              <Button
                size="s"
                variant="secondary"
                iconLeft={Download}
                onClick={() =>
                  toast.show({
                    title: t('management.importExport.exportToastTitle'),
                    description: t('management.importExport.exportToastBody', {
                      slug: activeSpace.slug,
                    }),
                    status: 'info',
                  })
                }
              >
                {t('management.importExport.downloadArchive')}
              </Button>
            </SettingsRow>
          </SettingsGroup>
        </SettingsSection>
      </div>
    </div>
  );
}
