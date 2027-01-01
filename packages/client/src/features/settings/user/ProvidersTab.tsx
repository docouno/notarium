import { useMemo, useState, type ReactElement } from 'react';
import {
  Badge,
  Button,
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
  PageHeader,
  SectionNavTrigger,
  Select,
  SettingsGroup,
  SettingsRow,
  SettingsSection,
  Switch,
  Table,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableHeader,
  TableRow,
  Text,
  useToast,
} from '@docouno/unica';
import { KeyRound } from 'lucide-react';
import { useDataPort } from '../../../data/ports.js';
import type { ModelProviderConfig } from '../../../data/types.js';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';

const CHAT_MODEL_OPTIONS = [
  { value: 'claude-sonnet-4-5', label: 'Claude Sonnet 4.5 (Anthropic)' },
  { value: 'gpt-5-mini', label: 'GPT-5 Mini (OpenAI)' },
  { value: 'local-qwen-14b', label: 'Qwen 2.5 14B (Local)' },
] as const;

const EMBEDDING_MODEL_OPTIONS = [
  { value: 'bge-small-en-v1.5-int8', label: 'bge-small-en-v1.5 int8 (ONNX local)' },
  { value: 'multilingual-e5-small-int8', label: 'multilingual-e5-small int8 (ONNX local)' },
] as const;

export function ProvidersTab(): ReactElement {
  const port = useDataPort();
  const { dataVersion } = useWorkspace();
  const toast = useToast();
  const { t } = useI18n();

  const snapshot = useMemo(() => {
    void dataVersion;
    return port.getUserSettings();
  }, [dataVersion, port]);

  const [editing, setEditing] = useState<ModelProviderConfig | null>(null);
  const [apiKey, setApiKey] = useState('');
  const [endpoint, setEndpoint] = useState('');

  function openConfigure(provider: ModelProviderConfig): void {
    setEditing(provider);
    setApiKey('');
    setEndpoint(provider.endpoint ?? '');
  }

  function handleSaveProvider(): void {
    if (!editing) {
      return;
    }
    port.configureProviderKey(editing.id, endpoint.trim() || undefined);
    toast.show({
      title: t('settings.providers.savedToastTitle', { name: editing.name }),
      description: t('settings.providers.savedToastBody'),
      status: 'success',
    });
    setEditing(null);
  }

  return (
    <div className={styles.column} data-testid="settings-providers">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.settings')}
            closeLabel={t('common.actions.close')}
          >
            {t('settings.providers.title')}
          </SectionNavTrigger>
        }
        description={t('settings.providers.description')}
      />

      <div className={styles.sections}>
        <SettingsSection
          title={t('settings.providers.section')}
          description={t('settings.providers.sectionDescription')}
        >
          <TableContainer aria-label={t('settings.providers.tableAria')}>
            <Table size="m" aria-label={t('settings.providers.tableAria')}>
              <TableHeader>
                <TableRow>
                  <TableHead scope="col">{t('settings.providers.colProvider')}</TableHead>
                  <TableHead scope="col">{t('settings.providers.colDefaultModel')}</TableHead>
                  <TableHead scope="col">{t('settings.providers.colStatus')}</TableHead>
                  <TableHead scope="col" align="end">
                    {t('settings.providers.colEnabled')}
                  </TableHead>
                  <TableHead scope="col" align="end">
                    {t('settings.providers.colCredentials')}
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {snapshot.providers.map((provider) => (
                  <TableRow key={provider.id}>
                    <TableCell>
                      <div className={styles.cellMain}>
                        <Text as="span" size="body-s" weight="medium" color="primary">
                          {provider.name}
                        </Text>
                        <Text as="span" size="caption-l" color="muted">
                          {provider.kind === 'local'
                            ? t('settings.providers.kindLocal')
                            : t('settings.providers.kindCloud')}
                        </Text>
                      </div>
                    </TableCell>
                    <TableCell>
                      <Text as="span" size="caption-l" color="secondary">
                        {provider.defaultModel}
                      </Text>
                    </TableCell>
                    <TableCell>
                      <Badge
                        size="s"
                        status={provider.configured ? 'success' : 'neutral'}
                        dot={provider.configured}
                      >
                        {provider.configured
                          ? t('common.status.configured')
                          : t('common.status.notSet')}
                      </Badge>
                    </TableCell>
                    <TableCell align="end">
                      <Switch
                        size="s"
                        checked={provider.enabled}
                        disabled={!provider.configured}
                        aria-label={t('settings.providers.enableAria', { name: provider.name })}
                        onCheckedChange={(checked) => port.toggleProvider(provider.id, checked)}
                      />
                    </TableCell>
                    <TableCell align="end">
                      <Button
                        size="s"
                        variant="ghost"
                        tone="neutral"
                        onClick={() => openConfigure(provider)}
                      >
                        {provider.configured
                          ? t('common.actions.edit')
                          : t('common.actions.configure')}
                      </Button>
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </TableContainer>
        </SettingsSection>

        <SettingsSection
          title={t('settings.providers.routingSection')}
          description={t('settings.providers.routingDescription')}
        >
          <SettingsGroup>
            <SettingsRow
              label={t('settings.providers.chatModel')}
              description={t('settings.providers.chatModelDescription')}
            >
              <div className={styles.inlineControl}>
                <Select
                  size="s"
                  aria-label={t('settings.providers.chatModelAria')}
                  className={styles.selectWidth}
                  value={snapshot.activeChatModel}
                  onValueChange={(value) => {
                    if (value) {
                      port.updateActiveModels({ chatModel: value });
                    }
                  }}
                  options={CHAT_MODEL_OPTIONS}
                />
              </div>
            </SettingsRow>

            <SettingsRow
              label={t('settings.providers.embeddingModel')}
              description={t('settings.providers.embeddingModelDescription')}
            >
              <div className={styles.inlineControl}>
                <Select
                  size="s"
                  aria-label={t('settings.providers.embeddingModelAria')}
                  className={styles.selectWidth}
                  value={snapshot.activeEmbeddingModel}
                  onValueChange={(value) => {
                    if (value) {
                      port.updateActiveModels({ embeddingModel: value });
                    }
                  }}
                  options={EMBEDDING_MODEL_OPTIONS}
                />
              </div>
            </SettingsRow>
          </SettingsGroup>
        </SettingsSection>
      </div>

      <Modal open={editing !== null} onOpenChange={(open) => !open && setEditing(null)}>
        <ModalContent width="s" dismissOnBackdrop>
          <ModalHeader>
            <ModalTitle>
              {editing
                ? t('settings.providers.modalTitleNamed', { name: editing.name })
                : t('settings.providers.modalTitleGeneric')}
            </ModalTitle>
            <ModalDescription>{t('settings.providers.modalDescription')}</ModalDescription>
          </ModalHeader>
          <ModalBody>
            <div className={styles.formStack}>
              {editing?.kind === 'cloud' && (
                <FormField label={t('settings.providers.apiKey')} required>
                  <Input
                    size="m"
                    type="password"
                    iconLeft={KeyRound}
                    value={apiKey}
                    onChange={(e) => setApiKey(e.currentTarget.value)}
                    placeholder="sk-…"
                  />
                </FormField>
              )}
              <FormField
                label={t('settings.providers.customEndpoint')}
                optional={t('common.fields.optional')}
                description={t('settings.providers.customEndpointDescription')}
              >
                <Input
                  size="m"
                  value={endpoint}
                  onChange={(e) => setEndpoint(e.currentTarget.value)}
                  placeholder="https://api.example.com/v1"
                />
              </FormField>
            </div>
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
              tone="accent"
              disabled={editing?.kind === 'cloud' && apiKey.trim().length === 0}
              onClick={handleSaveProvider}
            >
              {t('settings.providers.saveCredentials')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </div>
  );
}
