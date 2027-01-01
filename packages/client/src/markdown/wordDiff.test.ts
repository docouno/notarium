import { describe, expect, it } from 'vitest';
import { parseAppPath } from '../app/routePaths.js';
import {
  isStandaloneWorkspaceViewMarkdown,
  MAX_NOTA_VIEWS,
  parseNotaBlock,
} from '../features/views/parseNotaBlock.js';
import { parseInlines, parseMarkdown, sanitizeMarkdownHref } from './parseMarkdown.js';
import { buildWordDiffRows } from './wordDiff.js';

describe('buildWordDiffRows', () => {
  it('highlights inline word additions and deletions while preserving line numbers', () => {
    const rows = buildWordDiffRows(
      'restic stats latest\nCheck size.',
      'restic stats latest --mode raw-data\nCheck size.',
    );

    expect(rows.length).toBe(2);
    expect(rows[0]?.num).toBe(1);
    expect(rows[0]?.changed).toBe(true);
    expect(rows[0]?.segments.some((s) => s.kind === 'add' && s.value.includes('--mode'))).toBe(
      true,
    );
    expect(rows[1]?.num).toBe(2);
    expect(rows[1]?.changed).toBe(false);
  });

  it('keeps deleted line breaks inline so target line numbering stays accurate', () => {
    const rows = buildWordDiffRows('first line\nsecond line', 'first line second line');
    expect(rows.length).toBe(1);
    expect(rows[0]?.num).toBe(1);
    expect(rows[0]?.changed).toBe(true);
    expect(rows[0]?.segments.some((s) => s.kind === 'del' && s.value === '\n')).toBe(true);
  });

  it('preserves whitespace-only edits', () => {
    const rows = buildWordDiffRows('hello world', 'hello  world');
    expect(rows[0]?.changed).toBe(true);
  });

  it('coalesces replaced phrases into contiguous del then add instead of interleaving words', () => {
    const rows = buildWordDiffRows(
      'stop here — verify archive checksums.',
      'stop here — failure mode occurred.',
    );
    const kinds = rows[0]?.segments.map((s) => s.kind);
    expect(kinds).toEqual(['ctx', 'del', 'add']);
  });
});

describe('parseMarkdown security and performance', () => {
  it('parses headings, code blocks, callouts, tables, checklists, and wikilinks', () => {
    const md = [
      '## 1. Check snapshot',
      '',
      'Run [[Canonical storage|CAS]] and `restic stats` with **bold**.',
      '',
      '```bash',
      'restic snapshots --latest 1',
      '```',
      '',
      '> [!WARNING] Quorum check',
      '> Confirm zero lag before failover.',
      '',
      '| Plane | Status |',
      '| --- | --- |',
      '| canonical | ok |',
      '',
      '- [x] Checked item',
      '- [ ] Pending item',
    ].join('\n');

    const blocks = parseMarkdown(md);
    expect(blocks.map((b) => b.kind)).toEqual([
      'heading',
      'paragraph',
      'code',
      'callout',
      'table',
      'list',
    ]);
  });

  it('enforces a strict URL protocol allowlist for Markdown links', () => {
    expect(sanitizeMarkdownHref('https://example.com/docs')).toBe('https://example.com/docs');
    expect(sanitizeMarkdownHref('http://localhost:8080')).toBe('http://localhost:8080');
    expect(sanitizeMarkdownHref('mailto:team@example.com')).toBe('mailto:team@example.com');
    expect(sanitizeMarkdownHref('#section-1')).toBe('#section-1');
    expect(sanitizeMarkdownHref('/s/engineering')).toBe('/s/engineering');

    expect(sanitizeMarkdownHref('javascript:alert(1)')).toBeNull();
    expect(sanitizeMarkdownHref('JaVaScRiPt:alert(1)')).toBeNull();
    expect(sanitizeMarkdownHref('data:text/html,<script>alert(1)</script>')).toBeNull();
    expect(sanitizeMarkdownHref('vbscript:msgbox(1)')).toBeNull();
    expect(sanitizeMarkdownHref('file:///etc/passwd')).toBeNull();
    expect(sanitizeMarkdownHref('//evil.example/phish')).toBeNull();
    expect(sanitizeMarkdownHref('/\\evil.example/phish')).toBeNull();

    const nodes = parseInlines(
      'Safe [doc](https://example.com) vs [xss](javascript:alert(1)) and [data](data:text/html,hi)',
    );
    const links = nodes.filter((n) => n.kind === 'link');
    expect(links).toHaveLength(1);
    expect(links[0]?.kind === 'link' && links[0].href).toBe('https://example.com');
  });

  it('scans pathological inline sequences with or without trailing delimiters in linear time', () => {
    const start = performance.now();
    const brackets = parseInlines('['.repeat(60_000));
    const stars = parseInlines('*'.repeat(60_000));
    const wikiClosed = parseInlines(`${'[['.repeat(30_000)}]]`);
    const linkClosed = parseInlines(`${'['.repeat(30_000)}](https://example.com)`);
    const strongClosed = parseInlines(`${'**a*'.repeat(10_000)}**`);
    const elapsed = performance.now() - start;

    expect(brackets.length).toBeGreaterThan(0);
    expect(stars.length).toBeGreaterThan(0);
    expect(wikiClosed.length).toBeGreaterThan(0);
    expect(linkClosed.length).toBeGreaterThan(0);
    expect(strongClosed.length).toBeGreaterThan(0);
    expect(elapsed).toBeLessThan(250);
  });

  it('preserves nested emphasis/strikethrough and does not swallow leading [ in [[label](url)', () => {
    const nested = parseInlines('**bold *italic* bold** and ~~approx ~10ms~~');
    expect(nested[0]).toEqual({
      kind: 'strong',
      children: [
        { kind: 'text', text: 'bold ' },
        { kind: 'em', children: [{ kind: 'text', text: 'italic' }] },
        { kind: 'text', text: ' bold' },
      ],
    });
    expect(nested[2]).toEqual({
      kind: 'del',
      children: [{ kind: 'text', text: 'approx ~10ms' }],
    });

    const bracketLink = parseInlines('[[foo](https://example.com) and [[bar]]');
    expect(bracketLink).toEqual([
      { kind: 'text', text: '[' },
      { kind: 'link', href: 'https://example.com', label: 'foo' },
      { kind: 'text', text: ' and ' },
      { kind: 'wikilink', target: 'bar', label: 'bar' },
    ]);
  });
});

describe('parseNotaBlock security, bounds, and YAML subset', () => {
  it('strips prototype-pollution keys from groupBy, fields, and filter.field', () => {
    const raw = [
      'version: 1 # inline comment',
      'source:',
      '  scope: project',
      '  filter:',
      '      field: __proto__=polluted',
      'views:',
      '  - name: Board',
      '    type: board',
      '    groupBy: toString',
      '    fields:',
      '      - status',
      '      - constructor',
      '      - prototype',
      '      - owner # trailing comment',
    ].join('\n');

    const parsed = parseNotaBlock(raw);
    expect(parsed.ok).toBe(true);
    if (parsed.ok) {
      expect(parsed.scope).toBe('project');
      expect(parsed.filter.fieldKey).toBeUndefined();
      expect(parsed.views[0]?.groupBy).toBeUndefined();
      expect(parsed.views[0]?.fields).toEqual(['status', 'owner']);
    }
  });

  it('rejects oversized blocks and excessive view counts, and runs standalone check linearly', () => {
    const tooManyViews = [
      'version: 1',
      'views:',
      ...Array.from({ length: MAX_NOTA_VIEWS + 1 }, (_, i) => `  - name: V${i}\n    type: table`),
    ].join('\n');
    expect(parseNotaBlock(tooManyViews).ok).toBe(false);
    expect(parseNotaBlock('a'.repeat(40_000)).ok).toBe(false);

    const start = performance.now();
    expect(isStandaloneWorkspaceViewMarkdown(`\`\`\`NOTA\n${'x'.repeat(20_000)}\n\`\`\``)).toBe(
      false,
    );
    expect(performance.now() - start).toBeLessThan(100);
  });
});

describe('routePaths malformed URI safety', () => {
  it('does not throw URIError on malformed percent-encoding', () => {
    expect(parseAppPath('/n/%ZZ')).toEqual({ kind: 'note', id: '%ZZ' });
    expect(parseAppPath('/s/%E0%A4%A/files/%ZZ')).toEqual({
      kind: 'files',
      space: '%E0%A4%A',
      path: '%ZZ',
    });
  });
});
