import { useEffect, useMemo, useState, type ReactElement } from 'react';
import {
  Button,
  IconButton,
  Input,
  Kbd,
  KbdGroup,
  PageHeader,
  SectionNavTrigger,
  Select,
  SettingsGroup,
  SettingsRow,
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
import { Plus, RotateCcw, Search, X } from 'lucide-react';
import { useDataPort } from '../../../data/ports.js';
import type { KeyboardPresetId } from '../../../data/types.js';
import { useI18n, type TranslationKey } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';

interface ShortcutSpec {
  readonly id: string;
  readonly section: 'navigation' | 'notes' | 'editor';
  readonly labelKey: TranslationKey;
  readonly hintKey: TranslationKey;
  readonly defaults: Record<KeyboardPresetId, readonly (readonly string[])[]>;
}

const SHORTCUTS: readonly ShortcutSpec[] = [
  {
    id: 'spotlight',
    section: 'navigation',
    labelKey: 'settings.keyboard.cmdSpotlight',
    hintKey: 'settings.keyboard.cmdSpotlightHint',
    defaults: {
      notarium: [['⌘', 'P'], ['/']],
      vscode: [['⌘', 'P']],
      obsidian: [['⌘', 'O']],
    },
  },
  {
    id: 'toggle-sidebar',
    section: 'navigation',
    labelKey: 'settings.keyboard.cmdToggleSidebar',
    hintKey: 'settings.keyboard.cmdToggleSidebarHint',
    defaults: {
      notarium: [['⌘', '\\']],
      vscode: [['⌘', 'B']],
      obsidian: [['⌘', '\\']],
    },
  },
  {
    id: 'go-dashboard',
    section: 'navigation',
    labelKey: 'settings.keyboard.cmdGoDashboard',
    hintKey: 'settings.keyboard.cmdGoDashboardHint',
    defaults: {
      notarium: [['G', 'H']],
      vscode: [['⌘', '⇧', 'H']],
      obsidian: [['G', 'H']],
    },
  },
  {
    id: 'go-graph',
    section: 'navigation',
    labelKey: 'settings.keyboard.cmdGoGraph',
    hintKey: 'settings.keyboard.cmdGoGraphHint',
    defaults: {
      notarium: [['G', 'G']],
      vscode: [['⌘', '⇧', 'G']],
      obsidian: [['G', 'G']],
    },
  },
  {
    id: 'new-note',
    section: 'notes',
    labelKey: 'settings.keyboard.cmdNewNote',
    hintKey: 'settings.keyboard.cmdNewNoteHint',
    defaults: {
      notarium: [['⌘', 'N']],
      vscode: [['⌘', 'N']],
      obsidian: [['⌘', 'N']],
    },
  },
  {
    id: 'toggle-favorite',
    section: 'notes',
    labelKey: 'settings.keyboard.cmdToggleFavorite',
    hintKey: 'settings.keyboard.cmdToggleFavoriteHint',
    defaults: {
      notarium: [['⌘', '⇧', 'S']],
      vscode: [['⌘', '⇧', 'S']],
      obsidian: [['⌘', '⇧', 'S']],
    },
  },
  {
    id: 'toggle-inspector',
    section: 'notes',
    labelKey: 'settings.keyboard.cmdToggleInspector',
    hintKey: 'settings.keyboard.cmdToggleInspectorHint',
    defaults: {
      notarium: [['⌘', '⇧', 'I']],
      vscode: [['⌘', '⇧', 'I']],
      obsidian: [['⌘', '⇧', 'I']],
    },
  },
  {
    id: 'save-note',
    section: 'editor',
    labelKey: 'settings.keyboard.cmdSaveNote',
    hintKey: 'settings.keyboard.cmdSaveNoteHint',
    defaults: {
      notarium: [
        ['⌘', 'S'],
        ['⌘', '↵'],
      ],
      vscode: [['⌘', 'S']],
      obsidian: [['⌘', 'S']],
    },
  },
  {
    id: 'toggle-editor-mode',
    section: 'editor',
    labelKey: 'settings.keyboard.cmdToggleEditorMode',
    hintKey: 'settings.keyboard.cmdToggleEditorModeHint',
    defaults: {
      notarium: [['⌘', 'E']],
      vscode: [['⌘', 'K', 'V']],
      obsidian: [['⌘', 'E']],
    },
  },
];

const SECTION_META: readonly {
  readonly id: ShortcutSpec['section'];
  readonly labelKey: TranslationKey;
}[] = [
  { id: 'navigation', labelKey: 'settings.keyboard.sectionNavigation' },
  { id: 'notes', labelKey: 'settings.keyboard.sectionNotes' },
  { id: 'editor', labelKey: 'settings.keyboard.sectionEditor' },
];

const PRESET_BLURB_KEYS: Record<KeyboardPresetId, TranslationKey> = {
  notarium: 'settings.keyboard.blurbNotarium',
  vscode: 'settings.keyboard.blurbVscode',
  obsidian: 'settings.keyboard.blurbObsidian',
};

function formatRecordedChord(event: KeyboardEvent): readonly string[] | null {
  if (['Meta', 'Control', 'Alt', 'Shift'].includes(event.key)) {
    return null;
  }
  const parts: string[] = [];
  if (event.metaKey || event.ctrlKey) {
    parts.push('⌘');
  }
  if (event.altKey) {
    parts.push('⌥');
  }
  if (event.shiftKey) {
    parts.push('⇧');
  }
  const key = event.key === 'Enter' ? '↵' : event.key === ' ' ? 'Space' : event.key.toUpperCase();
  parts.push(key);
  return parts;
}

export function KeyboardTab(): ReactElement {
  const port = useDataPort();
  const { dataVersion } = useWorkspace();
  const toast = useToast();
  const { t } = useI18n();

  const preset = useMemo(() => {
    void dataVersion;
    return port.getUserSettings().preferences.keyboardPreset;
  }, [dataVersion, port]);

  const presetOptions = useMemo(
    () =>
      [
        { value: 'notarium', label: t('settings.keyboard.presetNotarium') },
        { value: 'vscode', label: t('settings.keyboard.presetVscode') },
        { value: 'obsidian', label: t('settings.keyboard.presetObsidian') },
      ] as const,
    [t],
  );

  const [filter, setFilter] = useState('');
  const [overrides, setOverrides] = useState<Record<string, readonly (readonly string[])[]>>({});
  const [recordingId, setRecordingId] = useState<string | null>(null);

  useEffect(() => {
    if (!recordingId) {
      return;
    }
    const activeId = recordingId;
    const onKeyDown = (event: KeyboardEvent): void => {
      if (event.key === 'Tab') {
        setRecordingId(null);
        return;
      }
      event.preventDefault();
      event.stopPropagation();
      if (event.key === 'Escape') {
        setRecordingId(null);
        return;
      }
      const chord = formatRecordedChord(event);
      if (!chord) {
        return;
      }
      setOverrides((current) => {
        const spec = SHORTCUTS.find((s) => s.id === activeId);
        const base = current[activeId] ?? spec?.defaults[preset] ?? [];
        const sig = chord.join('+');
        if (base.some((b) => b.join('+') === sig)) {
          return current;
        }
        return { ...current, [activeId]: [...base, chord] };
      });
      setRecordingId(null);
      toast.show({
        title: t('settings.keyboard.updatedToastTitle'),
        description: chord.join(' + '),
        status: 'info',
      });
    };
    window.addEventListener('keydown', onKeyDown, true);
    return () => window.removeEventListener('keydown', onKeyDown, true);
  }, [preset, recordingId, t, toast]);

  const overrideCount = Object.keys(overrides).length;
  const query = filter.trim().toLowerCase();

  return (
    <div className={styles.column} data-testid="settings-keyboard">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.settings')}
            closeLabel={t('common.actions.close')}
          >
            {t('settings.keyboard.title')}
          </SectionNavTrigger>
        }
        description={t('settings.keyboard.description')}
      />

      <div className={styles.sections}>
        <SettingsSection
          title={t('settings.keyboard.presetSection')}
          description={t(PRESET_BLURB_KEYS[preset])}
        >
          <SettingsGroup>
            <SettingsRow
              label={t('settings.keyboard.presetActive')}
              description={
                overrideCount === 0
                  ? t('settings.keyboard.presetDefaultDesc')
                  : t('settings.keyboard.customBindings', { count: overrideCount })
              }
            >
              <div className={styles.inlineControl}>
                <Select
                  size="s"
                  aria-label={t('settings.keyboard.presetAria')}
                  className={styles.selectWidth}
                  value={preset}
                  onValueChange={(value) => {
                    if (value === 'notarium' || value === 'vscode' || value === 'obsidian') {
                      port.updatePreferences({ keyboardPreset: value });
                    }
                  }}
                  options={presetOptions}
                  data-testid="keyboard-preset-select"
                />
                {overrideCount > 0 && (
                  <Button
                    size="s"
                    variant="ghost"
                    tone="neutral"
                    onClick={() => {
                      setOverrides({});
                      toast.show({
                        title: t('settings.keyboard.resetToastTitle'),
                        description: t('settings.keyboard.resetToastBody'),
                        status: 'info',
                      });
                    }}
                  >
                    {t('common.actions.resetAll')}
                  </Button>
                )}
              </div>
            </SettingsRow>
          </SettingsGroup>
        </SettingsSection>

        <div className={styles.shortcutFilterRow}>
          <Input
            size="s"
            iconLeft={Search}
            value={filter}
            onChange={(e) => setFilter(e.currentTarget.value)}
            onClear={() => setFilter('')}
            clearable
            placeholder={t('settings.keyboard.filterPlaceholder')}
            aria-label={t('settings.keyboard.filterAria')}
            className={styles.shortcutSearch}
          />
          <Text as="span" size="caption-l" color="muted">
            {t('settings.keyboard.recordHint')}
          </Text>
        </div>

        {SECTION_META.map((section) => {
          const sectionLabel = t(section.labelKey);
          const rows = SHORTCUTS.filter((item) => {
            if (item.section !== section.id) {
              return false;
            }
            if (!query) {
              return true;
            }
            return (
              t(item.labelKey).toLowerCase().includes(query) ||
              t(item.hintKey).toLowerCase().includes(query)
            );
          });
          if (rows.length === 0) {
            return null;
          }
          const tableAria = t('settings.keyboard.tableAria', { section: sectionLabel });
          return (
            <SettingsSection key={section.id} title={sectionLabel}>
              <TableContainer aria-label={tableAria}>
                <Table size="m" aria-label={tableAria}>
                  <TableHeader>
                    <TableRow>
                      <TableHead scope="col">{t('settings.keyboard.colCommand')}</TableHead>
                      <TableHead scope="col" align="end">
                        {t('settings.keyboard.colShortcut')}
                      </TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {rows.map((item) => {
                      const label = t(item.labelKey);
                      const hint = t(item.hintKey);
                      const bindings = overrides[item.id] ?? item.defaults[preset];
                      const isOverridden = Object.prototype.hasOwnProperty.call(overrides, item.id);
                      const isRecording = recordingId === item.id;
                      return (
                        <TableRow key={item.id}>
                          <TableCell>
                            <div className={styles.cellMain}>
                              <Text as="span" size="body-s" weight="medium" color="primary">
                                {label}
                              </Text>
                              <Text as="span" size="caption-l" color="muted">
                                {hint}
                              </Text>
                            </div>
                          </TableCell>
                          <TableCell align="end">
                            <div className={styles.keyRow}>
                              {bindings.length === 0 && (
                                <Text as="span" size="caption-l" color="muted">
                                  {t('settings.keyboard.unbound')}
                                </Text>
                              )}
                              {bindings.map((chord, index) => (
                                <span key={`${item.id}-${index}`} className={styles.keyChip}>
                                  <KbdGroup
                                    separator={
                                      chord.length === 2 && chord[0] === 'G'
                                        ? t('settings.keyboard.chordThen')
                                        : '+'
                                    }
                                  >
                                    {chord.map((cap, capIndex) => (
                                      <Kbd key={capIndex} size="s">
                                        {cap}
                                      </Kbd>
                                    ))}
                                  </KbdGroup>
                                  <Tooltip label={t('settings.keyboard.removeAria', { label })}>
                                    <IconButton
                                      size="s"
                                      variant="ghost"
                                      tone="neutral"
                                      icon={X}
                                      aria-label={t('settings.keyboard.removeAria', { label })}
                                      onClick={() =>
                                        setOverrides((current) => ({
                                          ...current,
                                          [item.id]: bindings.filter((_, i) => i !== index),
                                        }))
                                      }
                                    />
                                  </Tooltip>
                                </span>
                              ))}

                              {isRecording ? (
                                <Button
                                  size="s"
                                  variant="secondary"
                                  tone="accent"
                                  onClick={() => setRecordingId(null)}
                                >
                                  {t('settings.keyboard.pressKeys')}
                                </Button>
                              ) : (
                                <Tooltip label={t('settings.keyboard.addAria', { label })}>
                                  <IconButton
                                    size="s"
                                    variant="ghost"
                                    tone="neutral"
                                    icon={Plus}
                                    aria-label={t('settings.keyboard.addAria', { label })}
                                    onClick={() => setRecordingId(item.id)}
                                  />
                                </Tooltip>
                              )}

                              {isOverridden && (
                                <Tooltip label={t('settings.keyboard.resetAria', { label })}>
                                  <IconButton
                                    size="s"
                                    variant="ghost"
                                    tone="neutral"
                                    icon={RotateCcw}
                                    aria-label={t('settings.keyboard.resetAria', { label })}
                                    onClick={() =>
                                      setOverrides((current) => {
                                        const next = { ...current };
                                        delete next[item.id];
                                        return next;
                                      })
                                    }
                                  />
                                </Tooltip>
                              )}
                            </div>
                          </TableCell>
                        </TableRow>
                      );
                    })}
                  </TableBody>
                </Table>
              </TableContainer>
            </SettingsSection>
          );
        })}
      </div>
    </div>
  );
}
