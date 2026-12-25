import enChat from './locales/en/chat.json' with { type: 'json' };
import enAgents from './locales/en/agents.json' with { type: 'json' };
import enAuth from './locales/en/auth.json' with { type: 'json' };
import enCommon from './locales/en/common.json' with { type: 'json' };
import enDashboard from './locales/en/dashboard.json' with { type: 'json' };
import enEditor from './locales/en/editor.json' with { type: 'json' };
import enFeed from './locales/en/feed.json' with { type: 'json' };
import enManagement from './locales/en/management.json' with { type: 'json' };
import enReader from './locales/en/reader.json' with { type: 'json' };
import enSettings from './locales/en/settings.json' with { type: 'json' };
import enShell from './locales/en/shell.json' with { type: 'json' };
import enSpotlight from './locales/en/spotlight.json' with { type: 'json' };
import enTrash from './locales/en/trash.json' with { type: 'json' };
import enUnica from './locales/en/unica.json' with { type: 'json' };
import enViews from './locales/en/views.json' with { type: 'json' };
import type { AppLocale } from './locales.js';

export const RAW_EN_CATALOG = {
  chat: enChat,
  agents: enAgents,
  auth: enAuth,
  common: enCommon,
  shell: enShell,
  dashboard: enDashboard,
  editor: enEditor,
  feed: enFeed,
  spotlight: enSpotlight,
  reader: enReader,
  settings: enSettings,
  management: enManagement,
  trash: enTrash,
  unica: enUnica,
  views: enViews,
} as const;

type PluralSuffix = 'zero' | 'one' | 'two' | 'few' | 'many' | 'other';
type StripPlural<K extends string> = K extends `${infer Base}_${PluralSuffix}` ? Base : K;

type FlattenKeys<T, Prefix extends string = ''> = {
  [K in keyof T & string]: T[K] extends Record<string, unknown>
    ? FlattenKeys<T[K], Prefix extends '' ? K : `${Prefix}.${K}`>
    : Prefix extends ''
      ? StripPlural<K>
      : `${Prefix}.${StripPlural<K>}`;
}[keyof T & string];

export type TranslationKey = FlattenKeys<typeof RAW_EN_CATALOG>;

export type FlatCatalog = Readonly<Record<string, string>>;

export function flattenCatalogTree(
  node: Record<string, unknown>,
  prefix = '',
): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [key, value] of Object.entries(node)) {
    const nextKey = prefix ? `${prefix}.${key}` : key;
    if (typeof value === 'string') {
      out[nextKey] = value;
    } else if (value && typeof value === 'object' && !Array.isArray(value)) {
      Object.assign(out, flattenCatalogTree(value as Record<string, unknown>, nextKey));
    }
  }
  return out;
}

export const FLAT_EN_CATALOG: FlatCatalog = flattenCatalogTree(RAW_EN_CATALOG);

const catalogCache: Partial<Record<AppLocale, FlatCatalog>> = {
  en: FLAT_EN_CATALOG,
};

export function getLoadedCatalog(locale: AppLocale): FlatCatalog | undefined {
  return catalogCache[locale];
}

export async function loadLocaleCatalog(locale: AppLocale): Promise<FlatCatalog> {
  const cached = catalogCache[locale];
  if (cached) {
    return cached;
  }
  if (locale === 'ru') {
    const mod = await import('./catalogRu.js');
    catalogCache.ru = mod.FLAT_RU_CATALOG;
    return mod.FLAT_RU_CATALOG;
  }
  return FLAT_EN_CATALOG;
}
