import { readdirSync, readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join, relative } from 'node:path';
import { expect, it } from 'vitest';

const SRC_ROOT = import.meta.dirname;
const EDITOR_SRC_ROOT = join(import.meta.dirname, '..', '..', 'editor', 'src');
const require = createRequire(import.meta.url);

function collectFiles(dir: string, ext: string): string[] {
  const results: string[] = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      results.push(...collectFiles(full, ext));
    } else if (entry.isFile() && entry.name.endsWith(ext)) {
      results.push(full);
    }
  }
  return results;
}

it('enforces Unica-first CSS hygiene and defined CSS tokens across packages/client and packages/editor', () => {
  const files = [...collectFiles(SRC_ROOT, '.css'), ...collectFiles(EDITOR_SRC_ROOT, '.css')];
  expect(files.length).toBeGreaterThan(0);

  const unicaCssPath = require.resolve('@docouno/unica/styles.css');
  const unicaCss = readFileSync(unicaCssPath, 'utf8');
  const definedTokens = new Set<string>();
  const declRe = /(--[a-zA-Z0-9_-]+)\s*:/g;
  let match: RegExpExecArray | null;
  while ((match = declRe.exec(unicaCss)) !== null) {
    if (match[1]) {
      definedTokens.add(match[1]);
    }
  }

  // Also allow custom properties declared locally in our stylesheets or TSX inline style props.
  const localAllowed = new Set<string>();
  for (const file of files) {
    const content = readFileSync(file, 'utf8');
    declRe.lastIndex = 0;
    while ((match = declRe.exec(content)) !== null) {
      if (match[1]) {
        localAllowed.add(match[1]);
      }
    }
  }
  const tsxFiles = [...collectFiles(SRC_ROOT, '.tsx'), ...collectFiles(EDITOR_SRC_ROOT, '.tsx')];
  const jsxVarRe = /['"](--[a-zA-Z0-9_-]+)['"]\s*:/g;
  for (const file of tsxFiles) {
    const content = readFileSync(file, 'utf8');
    jsxVarRe.lastIndex = 0;
    while ((match = jsxVarRe.exec(content)) !== null) {
      if (match[1]) {
        localAllowed.add(match[1]);
      }
    }
  }

  const violations: string[] = [];
  const varUseRe = /var\(\s*(--[a-zA-Z0-9_-]+)/g;
  for (const file of files) {
    const rel = relative(join(SRC_ROOT, '..', '..'), file);
    const content = readFileSync(file, 'utf8');
    if (/#[0-9a-fA-F]{3,8}\b/.test(content)) {
      violations.push(`${rel}: raw #hex color literal`);
    }
    if (/\[data-theme/.test(content)) {
      violations.push(`${rel}: [data-theme] selector fork`);
    }
    if (/!important/.test(content)) {
      violations.push(`${rel}: !important override`);
    }
    if (/\.unica-/.test(content)) {
      violations.push(`${rel}: internal .unica-* selector override`);
    }
    varUseRe.lastIndex = 0;
    while ((match = varUseRe.exec(content)) !== null) {
      const token = match[1]!;
      if (!definedTokens.has(token) && !localAllowed.has(token)) {
        violations.push(`${rel}: undefined CSS custom property ${token}`);
      }
    }
  }

  expect(violations).toEqual([]);
});
