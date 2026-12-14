import { useMemo, useState, type ReactElement } from 'react';
import {
  Badge,
  Button,
  Code,
  FormField,
  IconButton,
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
  SettingsSection,
  Table,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableHeader,
  TableRow,
  Text,
  Tooltip,
  useToast,
} from '@docouno/unica';
import { Plus, Trash2 } from 'lucide-react';
import { useDataPort } from '../../../data/ports.js';
import { isSafeFieldKey } from '../../../data/safeRecord.js';
import type { DeclaredFieldType } from '../../../data/types.js';
import { useI18n, type TranslationKey } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';

const TYPE_LABEL_KEYS: Record<DeclaredFieldType, TranslationKey> = {
  enum: 'management.fields.typeEnum',
  text: 'management.fields.typeText',
  date: 'management.fields.typeDate',
  user: 'management.fields.typeUser',
};

export function SpaceFieldsTab(): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();

  const fields = useMemo(() => {
    void dataVersion;
    return port.getSpaceSettings(space)?.fields ?? [];
  }, [dataVersion, port, space]);

  const fieldTypeOptions = useMemo(
    () =>
      [
        { value: 'enum', label: t('management.fields.typeEnumOption') },
        { value: 'text', label: t('management.fields.typeTextOption') },
        { value: 'date', label: t('management.fields.typeDateOption') },
        { value: 'user', label: t('management.fields.typeUserOption') },
      ] as const,
    [t],
  );

  const [addOpen, setAddOpen] = useState(false);
  const [label, setLabel] = useState('');
  const [key, setKey] = useState('');
  const [type, setType] = useState<DeclaredFieldType>('enum');
  const [rawValues, setRawValues] = useState('');

  function handleAdd(): void {
    const cleanKey = (key || label)
      .trim()
      .toLowerCase()
      .replace(/[^a-z0-9_]+/g, '_');
    if (!cleanKey || !isSafeFieldKey(cleanKey) || !label.trim()) {
      return;
    }
    const values =
      type === 'enum'
        ? rawValues
            .split(',')
            .map((v) => v.trim())
            .filter(Boolean)
        : undefined;
    port.addDeclaredField(space, {
      key: cleanKey,
      label: label.trim(),
      type,
      ...(values && values.length > 0 ? { values } : {}),
      required: false,
    });
    toast.show({
      title: t('management.fields.addedToastTitle'),
      description: t('management.fields.addedToastBody', { key: cleanKey }),
      status: 'success',
    });
    setLabel('');
    setKey('');
    setRawValues('');
    setAddOpen(false);
  }

  return (
    <div className={styles.column} data-testid="management-fields">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.management')}
            closeLabel={t('common.actions.close')}
          >
            {t('management.fields.title')}
          </SectionNavTrigger>
        }
        description={t('management.fields.description')}
        actions={
          <Button
            size="s"
            variant="secondary"
            tone="neutral"
            iconLeft={Plus}
            onClick={() => setAddOpen(true)}
          >
            {t('management.fields.addField')}
          </Button>
        }
      />

      <div className={styles.sections}>
        <SettingsSection title={t('management.fields.schemaCount', { count: fields.length })}>
          <TableContainer aria-label={t('management.fields.tableAria')}>
            <Table size="m" aria-label={t('management.fields.tableAria')}>
              <TableHeader>
                <TableRow>
                  <TableHead scope="col">{t('management.fields.colField')}</TableHead>
                  <TableHead scope="col">{t('management.fields.colType')}</TableHead>
                  <TableHead scope="col">{t('management.fields.colValues')}</TableHead>
                  <TableHead scope="col" align="end">
                    {t('management.fields.colAction')}
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {fields.map((field) => {
                  const typeLabel = t(TYPE_LABEL_KEYS[field.type]);
                  return (
                    <TableRow key={field.id}>
                      <TableCell>
                        <div className={styles.cellMain}>
                          <Text as="span" size="body-s" weight="medium" color="primary">
                            {field.label}
                          </Text>
                          <Text as="span" size="caption-l" color="muted">
                            <Code>{field.key}</Code>
                          </Text>
                        </div>
                      </TableCell>
                      <TableCell>
                        <Badge size="s" status="neutral">
                          {typeLabel}
                        </Badge>
                      </TableCell>
                      <TableCell>
                        {field.values && field.values.length > 0 ? (
                          <div className={styles.chipList}>
                            {field.values.map((val) => (
                              <Badge key={val} size="s" status="neutral">
                                {val}
                              </Badge>
                            ))}
                          </div>
                        ) : (
                          <Text as="span" size="caption-l" color="muted">
                            {t('management.fields.anyType', { type: typeLabel })}
                          </Text>
                        )}
                      </TableCell>
                      <TableCell align="end">
                        <Tooltip label={t('common.actions.remove')}>
                          <IconButton
                            size="s"
                            variant="ghost"
                            tone="danger"
                            icon={Trash2}
                            aria-label={`${t('common.actions.remove')}: ${field.label}`}
                            onClick={() => {
                              port.removeDeclaredField(space, field.id);
                              toast.show({
                                title: t('management.fields.removedToastTitle'),
                                description: field.key,
                                status: 'info',
                              });
                            }}
                          />
                        </Tooltip>
                      </TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          </TableContainer>
        </SettingsSection>
      </div>

      <Modal open={addOpen} onOpenChange={setAddOpen}>
        <ModalContent width="s" dismissOnBackdrop>
          <ModalHeader>
            <ModalTitle>{t('management.fields.modalTitle')}</ModalTitle>
            <ModalDescription>{t('management.fields.modalDescription')}</ModalDescription>
          </ModalHeader>
          <ModalBody>
            <div className={styles.formStack}>
              <SettingsGroup layout="fields">
                <FormField label={t('management.fields.labelField')} required>
                  <Input
                    size="m"
                    value={label}
                    onChange={(e) => setLabel(e.currentTarget.value)}
                    placeholder={t('management.fields.labelPlaceholder')}
                  />
                </FormField>
                <FormField
                  label={t('management.fields.keyField')}
                  optional={t('common.fields.auto')}
                >
                  <Input
                    size="m"
                    value={key}
                    onChange={(e) => setKey(e.currentTarget.value)}
                    placeholder={t('management.fields.keyPlaceholder')}
                  />
                </FormField>
              </SettingsGroup>
              <FormField label={t('management.fields.typeField')}>
                <Select
                  size="m"
                  width="full"
                  aria-label={t('management.fields.typeAria')}
                  value={type}
                  onValueChange={(v) => {
                    if (v === 'enum' || v === 'text' || v === 'date' || v === 'user') {
                      setType(v);
                    }
                  }}
                  options={fieldTypeOptions}
                />
              </FormField>
              {type === 'enum' && (
                <FormField
                  label={t('management.fields.allowedValues')}
                  description={t('management.fields.allowedValuesDescription')}
                >
                  <Input
                    size="m"
                    value={rawValues}
                    onChange={(e) => setRawValues(e.currentTarget.value)}
                    placeholder={t('management.fields.allowedValuesPlaceholder')}
                  />
                </FormField>
              )}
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
              disabled={label.trim().length === 0}
              onClick={handleAdd}
            >
              {t('management.fields.addField')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </div>
  );
}
