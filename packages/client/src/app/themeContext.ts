import { createContext, use } from 'react';
import type { ThemePreset } from '@docouno/unica';

export interface ThemeContextValue {
  readonly preset: ThemePreset;
  readonly setPreset: (next: ThemePreset) => void;
}

export const ThemeContext = createContext<ThemeContextValue | null>(null);

export function useNotariumTheme(): ThemeContextValue {
  const ctx = use(ThemeContext);
  if (!ctx) {
    throw new Error('useNotariumTheme must be used inside NotariumThemeProvider.');
  }
  return ctx;
}
