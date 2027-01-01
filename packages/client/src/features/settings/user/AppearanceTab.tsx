import { useMemo, type ReactElement } from 'react';
import {
  Code,
  PageHeader,
  SectionNavTrigger,
  SegmentedControl,
  Select,
  SettingsGroup,
  SettingsRow,
  SettingsSection,
  type ThemePreset,
} from '@docouno/unica';
import { Code2, Moon, Sun, Type } from 'lucide-react';
import { useNotariumTheme } from '../../../app/themeContext.js';
import { useDataPort } from '../../../data/ports.js';
import type { EditorMode } from '../../../data/types.js';
import { isAppLocale, RichText, SUPPORTED_LOCALES, useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';

type ThemeFamily = 'soft' | 'frost';
type ThemePolarity = 'dark' | 'light';

const PREVIEW_RENDERERS = {
  strong: (text: string) => <strong>{text}</strong>,
  em: (text: string) => <em>{text}</em>,
  code: (text: string) => <Code>{text}</Code>,
};

function splitPreset(preset: ThemePreset): {
  readonly family: ThemeFamily;
  readonly polarity: ThemePolarity;
} {
  const [family, polarity] = preset.split('-') as [ThemeFamily, ThemePolarity];
  return { family, polarity };
}

export function AppearanceTab(): ReactElement {
  const { preset, setPreset } = useNotariumTheme();
  const { locale, setLocale, t } = useI18n();
  const port = useDataPort();
  const { dataVersion } = useWorkspace();

  const prefs = useMemo(() => {
    void dataVersion;
    return port.getUserSettings().preferences;
  }, [dataVersion, port]);

  const { family, polarity } = splitPreset(preset);

  const familyOptions = useMemo(
    () =>
      [
        { value: 'frost', label: t('settings.appearance.familyFrost') },
        { value: 'soft', label: t('settings.appearance.familySoft') },
      ] as const,
    [t],
  );

  const polarityOptions = useMemo(
    () =>
      [
        { value: 'dark', label: t('settings.appearance.modeDark'), iconLeft: Moon },
        { value: 'light', label: t('settings.appearance.modeLight'), iconLeft: Sun },
      ] as const,
    [t],
  );

  const languageOptions = useMemo(
    () =>
      SUPPORTED_LOCALES.map((item) => ({
        value: item.code,
        label: item.nativeName,
      })),
    [],
  );

  const readingSizeOptions = useMemo(
    () =>
      [
        { value: 's', label: t('settings.appearance.sizeSmall') },
        { value: 'm', label: t('settings.appearance.sizeDefault') },
        { value: 'l', label: t('settings.appearance.sizeLarge') },
        { value: 'xl', label: t('settings.appearance.sizeExtraLarge') },
      ] as const,
    [t],
  );

  const readingFontOptions = useMemo(
    () =>
      [
        { value: 'inter', label: t('settings.appearance.fontInter') },
        { value: 'system', label: t('settings.appearance.fontSystem') },
        { value: 'serif', label: t('settings.appearance.fontSerif') },
        { value: 'mono', label: t('settings.appearance.fontMono') },
      ] as const,
    [t],
  );

  const editorModeOptions = useMemo(
    () =>
      [
        { value: 'wysiwym', label: t('settings.appearance.editorWysiwym'), iconLeft: Type },
        { value: 'source', label: t('settings.appearance.editorSource'), iconLeft: Code2 },
      ] as const,
    [t],
  );

  const editorModeDescription: Record<EditorMode, string> = {
    source: t('settings.appearance.editorSourceDesc'),
    wysiwym: t('settings.appearance.editorWysiwymDesc'),
  };

  function setFamily(next: string): void {
    if (next === 'soft' || next === 'frost') {
      setPreset(`${next}-${polarity}` as ThemePreset);
    }
  }

  function setPolarity(next: string): void {
    if (next === 'dark' || next === 'light') {
      setPreset(`${family}-${next}` as ThemePreset);
    }
  }

  return (
    <div className={styles.column} data-testid="settings-appearance">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.settings')}
            closeLabel={t('common.actions.close')}
          >
            {t('settings.appearance.title')}
          </SectionNavTrigger>
        }
        description={t('settings.appearance.description')}
      />

      <div className={styles.sections}>
        <SettingsSection
          title={t('settings.appearance.themeSection')}
          description={t('settings.appearance.themeDescription')}
        >
          <SettingsGroup>
            <SettingsRow
              label={t('settings.appearance.presetFamily')}
              description={t('settings.appearance.presetFamilyDescription')}
            >
              <SegmentedControl
                aria-label={t('settings.appearance.presetFamilyAria')}
                size="s"
                value={family}
                onValueChange={setFamily}
                items={familyOptions}
                data-testid="appearance-family"
              />
            </SettingsRow>

            <SettingsRow
              label={t('settings.appearance.colorMode')}
              description={t('settings.appearance.colorModeDescription')}
            >
              <SegmentedControl
                aria-label={t('settings.appearance.colorModeAria')}
                size="s"
                value={polarity}
                onValueChange={setPolarity}
                items={polarityOptions}
                data-testid="appearance-polarity"
              />
            </SettingsRow>
          </SettingsGroup>
        </SettingsSection>

        <SettingsSection
          title={t('settings.appearance.languageSection')}
          description={t('settings.appearance.languageDescription')}
        >
          <SettingsGroup>
            <SettingsRow
              label={t('settings.appearance.interfaceLanguage')}
              description={t('settings.appearance.interfaceLanguageDescription')}
            >
              <SegmentedControl
                aria-label={t('settings.appearance.interfaceLanguageAria')}
                size="s"
                value={locale}
                onValueChange={(next) => {
                  if (isAppLocale(next)) {
                    setLocale(next);
                  }
                }}
                items={languageOptions}
                data-testid="appearance-language"
              />
            </SettingsRow>
          </SettingsGroup>
        </SettingsSection>

        <SettingsSection
          title={t('settings.appearance.readingSection')}
          description={t('settings.appearance.readingDescription')}
        >
          <SettingsGroup>
            <SettingsRow
              label={t('settings.appearance.readingSize')}
              description={t('settings.appearance.readingSizeDescription')}
            >
              <SegmentedControl
                aria-label={t('settings.appearance.readingSizeAria')}
                size="s"
                value={prefs.readingSize}
                onValueChange={(next) => {
                  if (next === 's' || next === 'm' || next === 'l' || next === 'xl') {
                    port.updatePreferences({ readingSize: next });
                  }
                }}
                items={readingSizeOptions}
              />
            </SettingsRow>

            <div>
              <SettingsRow
                label={t('settings.appearance.readingFont')}
                description={t('settings.appearance.readingFontDescription')}
              >
                <div className={styles.inlineControl}>
                  <Select
                    size="s"
                    aria-label={t('settings.appearance.readingFontAria')}
                    className={styles.selectWidth}
                    value={prefs.readingFont}
                    onValueChange={(value) => {
                      if (
                        value === 'inter' ||
                        value === 'system' ||
                        value === 'serif' ||
                        value === 'mono'
                      ) {
                        port.updatePreferences({ readingFont: value });
                      }
                    }}
                    options={readingFontOptions}
                    data-testid="reading-font-select"
                  />
                </div>
              </SettingsRow>
              <div
                className={`${styles.previewBox} ${styles.previewProse}`}
                data-font={prefs.readingFont}
                data-size={prefs.readingSize}
                aria-hidden="true"
              >
                <p className={styles.previewHeading}>{t('settings.appearance.previewHeading')}</p>
                <p className={styles.previewBody}>
                  <RichText
                    template={t('settings.appearance.previewBody')}
                    components={PREVIEW_RENDERERS}
                  />
                </p>
              </div>
            </div>
          </SettingsGroup>
        </SettingsSection>

        <SettingsSection
          title={t('settings.appearance.editorSection')}
          description={t('settings.appearance.editorDescription')}
        >
          <SettingsGroup>
            <SettingsRow
              label={t('settings.appearance.editorMode')}
              description={editorModeDescription[prefs.editorMode]}
            >
              <SegmentedControl
                aria-label={t('settings.appearance.editorModeAria')}
                size="s"
                value={prefs.editorMode}
                onValueChange={(next) => {
                  if (next === 'source' || next === 'wysiwym') {
                    port.updatePreferences({ editorMode: next });
                  }
                }}
                items={editorModeOptions}
              />
            </SettingsRow>
          </SettingsGroup>
        </SettingsSection>
      </div>
    </div>
  );
}
