export interface LocaleMeta {
  readonly code: AppLocale;
  readonly bcp47: string;
  readonly nativeName: string;
  readonly dir: 'ltr' | 'rtl';
}

export const SUPPORTED_LOCALES = [
  { code: 'en', bcp47: 'en-US', nativeName: 'English', dir: 'ltr' },
  { code: 'ru', bcp47: 'ru-RU', nativeName: 'Русский', dir: 'ltr' },
] as const;

export type AppLocale = (typeof SUPPORTED_LOCALES)[number]['code'];

export const DEFAULT_LOCALE: AppLocale = 'en';
export const LOCALE_STORAGE_KEY = 'notarium:locale';

const LOCALE_MAP: Record<AppLocale, LocaleMeta> = {
  en: SUPPORTED_LOCALES[0],
  ru: SUPPORTED_LOCALES[1],
};

export function isAppLocale(value: string | null | undefined): value is AppLocale {
  return value === 'en' || value === 'ru';
}

export function getLocaleMeta(locale: AppLocale): LocaleMeta {
  return LOCALE_MAP[locale];
}

function matchBrowserLocale(): AppLocale | null {
  if (typeof navigator === 'undefined') {
    return null;
  }
  const candidates = navigator.languages?.length ? navigator.languages : [navigator.language];
  for (const tag of candidates) {
    if (!tag) {
      continue;
    }
    const base = tag.toLowerCase().split('-')[0];
    if (isAppLocale(base)) {
      return base;
    }
  }
  return null;
}

export function resolveInitialLocale(fallback: AppLocale = DEFAULT_LOCALE): AppLocale {
  try {
    const saved = window.localStorage.getItem(LOCALE_STORAGE_KEY);
    if (isAppLocale(saved)) {
      return saved;
    }
  } catch {
    // Ignore storage failures in restricted sandboxes.
  }
  return matchBrowserLocale() ?? fallback;
}
