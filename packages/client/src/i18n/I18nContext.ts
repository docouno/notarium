import { createContext, use } from 'react';
import type { TranslateFn } from './engine.js';
import type { AppLocale } from './locales.js';

export interface I18nContextValue {
  readonly locale: AppLocale;
  readonly bcp47: string;
  readonly setLocale: (next: AppLocale) => void;
  readonly t: TranslateFn;
}

export const I18nContext = createContext<I18nContextValue | null>(null);

export function useI18n(): I18nContextValue {
  const ctx = use(I18nContext);
  if (!ctx) {
    throw new Error('useI18n must be used inside NotariumI18nProvider.');
  }
  return ctx;
}
