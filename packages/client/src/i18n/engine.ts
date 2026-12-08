import {
  FLAT_EN_CATALOG,
  getLoadedCatalog,
  type FlatCatalog,
  type TranslationKey,
} from './catalog.js';
import { getLocaleMeta, type AppLocale } from './locales.js';

export type TranslationParams = Readonly<Record<string, string | number>>;
export type TranslateFn = (key: TranslationKey, params?: TranslationParams) => string;

const pluralCache = new Map<string, Intl.PluralRules>();

function getPluralRules(bcp47: string): Intl.PluralRules {
  let rules = pluralCache.get(bcp47);
  if (!rules) {
    rules = new Intl.PluralRules(bcp47);
    pluralCache.set(bcp47, rules);
  }
  return rules;
}

function lookupTemplate(
  catalog: FlatCatalog,
  fallback: FlatCatalog,
  bcp47: string,
  key: string,
  count: number | undefined,
): string | undefined {
  if (typeof count === 'number') {
    const category = getPluralRules(bcp47).select(count);
    const localized = catalog[`${key}_${category}`] ?? catalog[`${key}_other`] ?? catalog[key];
    if (localized !== undefined) {
      return localized;
    }
    const enCategory = getPluralRules('en-US').select(count);
    return fallback[`${key}_${enCategory}`] ?? fallback[`${key}_other`] ?? fallback[key];
  }
  return catalog[key] ?? fallback[key];
}

function interpolate(template: string, params: TranslationParams | undefined): string {
  if (!params) {
    return template;
  }
  return template.replace(/\{\{(\w+)\}\}/g, (match, name: string) => {
    const value = params[name];
    return value === undefined ? match : String(value);
  });
}

export function createTranslator(locale: AppLocale, explicitCatalog?: FlatCatalog): TranslateFn {
  const catalog = explicitCatalog ?? getLoadedCatalog(locale) ?? FLAT_EN_CATALOG;
  const fallback = FLAT_EN_CATALOG;
  const { bcp47 } = getLocaleMeta(locale);

  return (key: TranslationKey, params?: TranslationParams): string => {
    const rawCount = params?.count;
    const count = typeof rawCount === 'number' ? rawCount : undefined;
    const template = lookupTemplate(catalog, fallback, bcp47, key, count);
    if (template === undefined) {
      return key;
    }
    return interpolate(template, params);
  };
}
