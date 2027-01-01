import { describe, expect, it } from 'vitest';
import { FLAT_EN_CATALOG, loadLocaleCatalog } from './catalog.js';
import { createTranslator } from './engine.js';
import { getLocaleMeta, SUPPORTED_LOCALES } from './locales.js';

const PLURAL_SUFFIX_RE = /^(.*)_(zero|one|two|few|many|other)$/;
const PLACEHOLDER_RE = /\{\{(\w+)\}\}/g;
const TAG_RE = /<(\w+)>/g;

function extractPlaceholders(template: string): string[] {
  return [...new Set([...template.matchAll(PLACEHOLDER_RE)].map((m) => m[1] ?? ''))].sort();
}

function extractTags(template: string): string[] {
  return [...new Set([...template.matchAll(TAG_RE)].map((m) => m[1] ?? ''))].sort();
}

function splitBaseAndPlural(keys: readonly string[]): {
  readonly plain: Set<string>;
  readonly plurals: Map<string, Set<string>>;
} {
  const plain = new Set<string>();
  const plurals = new Map<string, Set<string>>();
  for (const key of keys) {
    const match = PLURAL_SUFFIX_RE.exec(key);
    if (match) {
      const base = match[1] as string;
      const suffix = match[2] as string;
      const set = plurals.get(base) ?? new Set<string>();
      set.add(suffix);
      plurals.set(base, set);
    } else {
      plain.add(key);
    }
  }
  return { plain, plurals };
}

describe('i18n translation catalog contract', () => {
  const enCatalog = FLAT_EN_CATALOG;
  const enSplit = splitBaseAndPlural(Object.keys(enCatalog));

  it('has no empty values in the pivot English catalog', () => {
    for (const [key, value] of Object.entries(enCatalog)) {
      expect(value.trim().length, `Empty EN string at ${key}`).toBeGreaterThan(0);
    }
  });

  for (const meta of SUPPORTED_LOCALES) {
    if (meta.code === 'en') {
      continue;
    }

    it(`keeps 100% key, plural, placeholder, and inline-tag parity for ${meta.code}`, async () => {
      const catalog = await loadLocaleCatalog(meta.code);
      const targetSplit = splitBaseAndPlural(Object.keys(catalog));
      const requiredCategories = new Intl.PluralRules(meta.bcp47).resolvedOptions()
        .pluralCategories;

      // 1. Plain keys match 1:1.
      const missingPlain = [...enSplit.plain].filter((k) => !targetSplit.plain.has(k));
      const extraPlain = [...targetSplit.plain].filter((k) => !enSplit.plain.has(k));
      expect(missingPlain, `Missing plain keys in ${meta.code}`).toEqual([]);
      expect(extraPlain, `Extra plain keys in ${meta.code}`).toEqual([]);

      // 2. Plural base keys match 1:1 and cover every required CLDR category.
      const missingPlurals = [...enSplit.plurals.keys()].filter((k) => !targetSplit.plurals.has(k));
      const extraPlurals = [...targetSplit.plurals.keys()].filter((k) => !enSplit.plurals.has(k));
      expect(missingPlurals, `Missing plural families in ${meta.code}`).toEqual([]);
      expect(extraPlurals, `Extra plural families in ${meta.code}`).toEqual([]);

      for (const [base, categories] of targetSplit.plurals) {
        for (const req of requiredCategories) {
          expect(
            categories.has(req),
            `Missing CLDR plural category "${req}" for "${base}" in ${meta.code}`,
          ).toBe(true);
        }
      }

      // 3. Non-empty strings, exact placeholder parity, and exact inline-tag parity.
      for (const [key, value] of Object.entries(catalog)) {
        expect(value.trim().length, `Empty ${meta.code} string at ${key}`).toBeGreaterThan(0);

        const pluralMatch = PLURAL_SUFFIX_RE.exec(key);
        const enReference = pluralMatch
          ? (enCatalog[`${pluralMatch[1]}_other`] ?? enCatalog[`${pluralMatch[1]}_one`])
          : enCatalog[key];

        expect(enReference, `No EN reference for ${key}`).toBeDefined();
        if (enReference) {
          expect(
            extractPlaceholders(value),
            `Placeholder mismatch in ${meta.code} at ${key}`,
          ).toEqual(extractPlaceholders(enReference));
          expect(extractTags(value), `Inline tag mismatch in ${meta.code} at ${key}`).toEqual(
            extractTags(enReference),
          );
        }
      }
    });
  }

  it('selects accurate CLDR plural forms for English and Russian', async () => {
    const ruCatalog = await loadLocaleCatalog('ru');
    const tEn = createTranslator('en');
    const tRu = createTranslator('ru', ruCatalog);

    expect(tEn('dashboard.timeline.notesCount', { count: 1 })).toBe('1 note');
    expect(tEn('dashboard.timeline.notesCount', { count: 4 })).toBe('4 notes');

    expect(tRu('dashboard.timeline.notesCount', { count: 1 })).toBe('1 заметка');
    expect(tRu('dashboard.timeline.notesCount', { count: 2 })).toBe('2 заметки');
    expect(tRu('dashboard.timeline.notesCount', { count: 5 })).toBe('5 заметок');
    expect(tRu('dashboard.timeline.notesCount', { count: 21 })).toBe('21 заметка');
    expect(tRu('dashboard.timeline.notesCount', { count: 11 })).toBe('11 заметок');

    // Non-plural keys that still interpolate {{count}} must resolve to their plain entry.
    expect(tEn('dashboard.tabs.toFix', { count: 2 })).toBe('2 to fix');
    expect(tRu('dashboard.tabs.toFix', { count: 2 })).toBe('2 исправить');
    expect(tEn('management.members.activeCount', { count: 4 })).toBe('Active members (4)');
    expect(tRu('management.members.activeCount', { count: 4 })).toBe('Участники (4)');

    expect(getLocaleMeta('ru').bcp47).toBe('ru-RU');
  });
});
