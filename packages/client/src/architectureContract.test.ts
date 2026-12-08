import { readdirSync, readFileSync } from 'node:fs';
import { join, relative } from 'node:path';
import { describe, expect, it } from 'vitest';

const clientSrc = join(import.meta.dirname);
const editorSrc = join(import.meta.dirname, '..', '..', 'editor', 'src');

function collectFiles(root: string, ext: readonly string[]): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(root, { withFileTypes: true })) {
    const full = join(root, entry.name);
    if (entry.isDirectory()) {
      out.push(...collectFiles(full, ext));
    } else if (entry.isFile() && ext.some((e) => entry.name.endsWith(e))) {
      out.push(full);
    }
  }
  return out;
}

function extractSpecifiers(source: string): string[] {
  const specs: string[] = [];
  const staticRe = /(?:from|import)\s+['"]([^'"]+)['"]/g;
  const dynamicRe = /import\(\s*['"]([^'"]+)['"]\s*\)/g;
  for (const re of [staticRe, dynamicRe]) {
    let match: RegExpExecArray | null;
    while ((match = re.exec(source)) !== null) {
      if (match[1]) {
        specs.push(match[1]);
      }
    }
  }
  return specs;
}

describe('client & editor package architecture contracts', () => {
  it('forbids runtime imports from data/mock/* or mock.ts outside src/data/mock and src/mock.ts', () => {
    const files = collectFiles(clientSrc, ['.ts', '.tsx']).filter(
      (file) => !file.endsWith('.test.ts') && !file.endsWith('.test.tsx'),
    );
    const offenders: string[] = [];
    for (const file of files) {
      const rel = relative(clientSrc, file).replace(/\\/g, '/');
      if (rel === 'mock.ts' || rel.startsWith('data/mock/')) {
        continue;
      }
      const specs = extractSpecifiers(readFileSync(file, 'utf8'));
      const hitsMock = specs.some(
        (spec) =>
          /(?:^|\/)data\/mock(?:\/|$)/.test(spec) ||
          (rel.startsWith('data/') && /^\.\/mock(?:\/|$)/.test(spec)) ||
          /(?:^|\/)mock(?:\.[cm]?[jt]s)?$/.test(spec),
      );
      if (hitsMock) {
        offenders.push(rel);
      }
    }
    expect(offenders).toEqual([]);
  });

  it('forbids features/reader from importing features/editor (acyclic feature boundary)', () => {
    const readerFiles = collectFiles(join(clientSrc, 'features', 'reader'), ['.ts', '.tsx']);
    const offenders: string[] = [];
    for (const file of readerFiles) {
      const specs = extractSpecifiers(readFileSync(file, 'utf8'));
      if (specs.some((spec) => /(?:features\/|\.\.\/)editor(?:\/|$)/.test(spec))) {
        offenders.push(relative(clientSrc, file));
      }
    }
    expect(offenders).toEqual([]);
  });

  it('keeps src/markdown independent of features/reader and features/editor', () => {
    const markdownFiles = collectFiles(join(clientSrc, 'markdown'), ['.ts', '.tsx']).filter(
      (file) => !file.endsWith('.test.ts') && !file.endsWith('.test.tsx'),
    );
    const offenders: string[] = [];
    for (const file of markdownFiles) {
      const specs = extractSpecifiers(readFileSync(file, 'utf8'));
      if (specs.some((spec) => /features\/(reader|editor)(?:\/|$)/.test(spec))) {
        offenders.push(relative(clientSrc, file));
      }
    }
    expect(offenders).toEqual([]);
  });

  it('keeps packages/editor completely independent of packages/client and api-contract', () => {
    const editorFiles = collectFiles(editorSrc, ['.ts', '.tsx']);
    const offenders: string[] = [];
    for (const file of editorFiles) {
      const specs = extractSpecifiers(readFileSync(file, 'utf8'));
      if (
        specs.some(
          (spec) =>
            /@notarium\/package-(client|api-contract)/.test(spec) ||
            /(?:^|\/)\.\.\/\.\.\/(client|api-contract)(?:\/|$)/.test(spec),
        )
      ) {
        offenders.push(relative(editorSrc, file));
      }
    }
    expect(offenders).toEqual([]);
  });

  it('forbids known undefined CSS custom properties across client and editor', () => {
    const cssFiles = [...collectFiles(clientSrc, ['.css']), ...collectFiles(editorSrc, ['.css'])];
    const offenders: string[] = [];
    for (const file of cssFiles) {
      const src = readFileSync(file, 'utf8');
      if (/var\(\s*--(shadow-m|radius-s|space-20|border-focus)\b/.test(src)) {
        offenders.push(file);
      }
    }
    expect(offenders).toEqual([]);
  });
});
