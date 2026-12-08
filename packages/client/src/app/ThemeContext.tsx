import {
  useCallback,
  useEffect,
  useMemo,
  useState,
  type ReactElement,
  type ReactNode,
} from 'react';
import { getUnicaRootProps, UnicaProvider, type ThemePreset } from '@docouno/unica';
import { useI18n, useUnicaMessages } from '../i18n/index.js';
import { ThemeContext, type ThemeContextValue } from './themeContext.js';

const STORAGE_KEY = 'notarium:theme-preset';
const DEFAULT_PRESET: ThemePreset = 'frost-dark';
const VALID_PRESETS = new Set<string>(['frost-dark', 'frost-light', 'soft-dark', 'soft-light']);

function isThemePreset(value: string | null): value is ThemePreset {
  return value !== null && VALID_PRESETS.has(value);
}

function readStoredPreset(fallback: ThemePreset): ThemePreset {
  try {
    const saved = window.localStorage.getItem(STORAGE_KEY);
    return isThemePreset(saved) ? saved : fallback;
  } catch {
    return fallback;
  }
}

export function NotariumThemeProvider({
  defaultPreset = DEFAULT_PRESET,
  children,
}: {
  readonly defaultPreset?: ThemePreset;
  readonly children: ReactNode;
}): ReactElement {
  const [preset, setPresetState] = useState<ThemePreset>(() => readStoredPreset(defaultPreset));
  const { bcp47 } = useI18n();
  const unicaMessages = useUnicaMessages();

  const setPreset = useCallback((next: ThemePreset) => {
    setPresetState(next);
    try {
      window.localStorage.setItem(STORAGE_KEY, next);
    } catch {
      // Best-effort persistence.
    }
  }, []);

  useEffect(() => {
    const attrs = getUnicaRootProps({ theme: { preset, scrollbars: 'auto-hide' } });
    const root = document.documentElement;
    for (const [key, value] of Object.entries(attrs)) {
      if (typeof value === 'string') {
        root.setAttribute(key, value);
      }
    }
  }, [preset]);

  const value = useMemo<ThemeContextValue>(() => ({ preset, setPreset }), [preset, setPreset]);

  return (
    <ThemeContext value={value}>
      <UnicaProvider
        theme={{ preset, scrollbars: 'auto-hide' }}
        locale={bcp47}
        messages={unicaMessages}
        iconAdapter="lucide"
      >
        {children}
      </UnicaProvider>
    </ThemeContext>
  );
}
