import { useMemo, useState, type ReactElement } from 'react';
import {
  Button,
  Checkbox,
  FormField,
  FormFieldLabel,
  Input,
  Modal,
  ModalBody,
  ModalClose,
  ModalContent,
  ModalFooter,
  ModalHeader,
  ModalTitle,
  SegmentedControl,
  Select,
  Text,
} from '@docouno/unica';
import { Search } from 'lucide-react';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import styles from './Context.module.css';

export type PinPickerIntent =
  | { readonly mode: 'pin' }
  | { readonly mode: 'add-to-set'; readonly setId: string; readonly setName: string };

export function PinPickerModal({
  open,
  intent,
  onOpenChange,
  onConfirmPin,
  onConfirmCreateSet,
  onConfirmAddToSet,
}: {
  readonly open: boolean;
  readonly intent: PinPickerIntent;
  readonly onOpenChange: (open: boolean) => void;
  readonly onConfirmPin: (noteIds: readonly string[]) => void;
  readonly onConfirmCreateSet: (name: string, noteIds: readonly string[]) => void;
  readonly onConfirmAddToSet: (setId: string, noteIds: readonly string[]) => void;
}): ReactElement {
  const { space, spaces, dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();

  const [pickerSpace, setPickerSpace] = useState(space);
  const [query, setQuery] = useState('');
  const [createAsSet, setCreateAsSet] = useState<'pin' | 'set'>('pin');
  const [setName, setSetName] = useState('');
  const [selectedIds, setSelectedIds] = useState<readonly string[]>([]);

  const candidates = useMemo(() => {
    void dataVersion;
    const tree = port.getSpaceTree(pickerSpace);
    const notes = tree?.notes ?? [];
    const q = query.trim().toLowerCase();
    return notes
      .filter((n) => !q || `${n.title} ${n.folderPath}`.toLowerCase().includes(q))
      .slice(0, 50);
  }, [dataVersion, pickerSpace, port, query]);

  const toggleNote = (id: string, checked: boolean): void => {
    setSelectedIds((prev) =>
      checked ? [...new Set([...prev, id])] : prev.filter((item) => item !== id),
    );
  };

  const resetAndClose = (): void => {
    setQuery('');
    setSetName('');
    setSelectedIds([]);
    setCreateAsSet('pin');
    onOpenChange(false);
  };

  const isAddToSet = intent.mode === 'add-to-set';
  const isSetMode = !isAddToSet && createAsSet === 'set';

  const canConfirm = selectedIds.length > 0 && (!isSetMode || setName.trim().length > 0);

  const handleConfirm = (): void => {
    if (!canConfirm) {
      return;
    }
    if (isAddToSet) {
      onConfirmAddToSet(intent.setId, selectedIds);
    } else if (isSetMode) {
      onConfirmCreateSet(setName.trim(), selectedIds);
    } else {
      onConfirmPin(selectedIds);
    }
    resetAndClose();
  };

  const title = isAddToSet
    ? t('agents.context.pickerTitleAddToSet', { name: intent.setName })
    : isSetMode
      ? t('agents.context.pickerTitleSet')
      : t('agents.context.pickerTitlePin');

  const confirmLabel = isAddToSet
    ? t('agents.context.pickerConfirmAdd')
    : isSetMode
      ? t('agents.context.pickerConfirmSet')
      : t('agents.context.pickerConfirmPin');

  return (
    <Modal
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          resetAndClose();
        } else {
          onOpenChange(true);
        }
      }}
    >
      <ModalContent width="m" data-testid="context-pin-picker-modal">
        <ModalHeader>
          <ModalTitle>{title}</ModalTitle>
        </ModalHeader>
        <ModalBody>
          <div className={styles.pickerStack}>
            <div className={styles.pickerToolbar}>
              <Input
                size="s"
                iconLeft={Search}
                clearable
                value={query}
                onChange={(event) => setQuery(event.currentTarget.value)}
                onClear={() => setQuery('')}
                placeholder={t('agents.context.pickerSearchPlaceholder')}
                aria-label={t('agents.context.pickerSearchPlaceholder')}
                data-testid="pin-picker-search"
              />
              <Select
                size="s"
                width="auto"
                aria-label={t('agents.context.pickerSpaceLabel')}
                value={pickerSpace}
                onValueChange={(next) => {
                  if (next) {
                    setPickerSpace(next);
                  }
                }}
                options={spaces.map((s) => ({ value: s.slug, label: s.name }))}
              />
            </div>

            {!isAddToSet && (
              <SegmentedControl
                size="s"
                width="full"
                aria-label={title}
                value={createAsSet}
                onValueChange={(next) => setCreateAsSet(next as 'pin' | 'set')}
                items={[
                  { value: 'pin', label: t('agents.context.pickerModePin') },
                  { value: 'set', label: t('agents.context.pickerModeSet') },
                ]}
              />
            )}

            {isSetMode && (
              <FormField>
                <FormFieldLabel>{t('agents.context.pickerSetNameLabel')}</FormFieldLabel>
                <Input
                  size="s"
                  value={setName}
                  onChange={(event) => setSetName(event.currentTarget.value)}
                  placeholder={t('agents.context.pickerSetNamePlaceholder')}
                  data-testid="pin-picker-set-name"
                />
              </FormField>
            )}

            <div className={`${styles.pickerList} unica-scrollbar unica-scrollbar--compact`}>
              {candidates.map((note) => {
                const checked = selectedIds.includes(note.id);
                return (
                  <div
                    key={note.id}
                    className={styles.pickerRow}
                    onClick={() => toggleNote(note.id, !checked)}
                    data-testid={`pin-picker-note-${note.id}`}
                  >
                    <span onClick={(event) => event.stopPropagation()}>
                      <Checkbox
                        size="s"
                        checked={checked}
                        aria-label={note.title}
                        onCheckedChange={(next) => toggleNote(note.id, next)}
                      />
                    </span>
                    <span className={styles.pickerRowCopy}>
                      <Text as="span" size="body-s" truncate>
                        {note.title}
                      </Text>
                      <Text as="span" size="caption-l" color="muted" truncate>
                        {note.folderPath || '/'}
                      </Text>
                    </span>
                  </div>
                );
              })}
            </div>
          </div>
        </ModalBody>
        <ModalFooter>
          <Text as="span" size="caption-l" color="muted" className={styles.pickerFootCount}>
            {t('agents.context.pickerSelectedCount', { count: selectedIds.length })}
          </Text>
          <ModalClose asChild>
            <Button size="s" variant="ghost">
              {t('common.actions.cancel')}
            </Button>
          </ModalClose>
          <Button
            size="s"
            variant="primary"
            tone="accent"
            disabled={!canConfirm}
            onClick={handleConfirm}
            data-testid="pin-picker-confirm"
          >
            {confirmLabel}
          </Button>
        </ModalFooter>
      </ModalContent>
    </Modal>
  );
}
