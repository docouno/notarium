export type InlineNode =
  | { readonly kind: 'text'; readonly text: string }
  | { readonly kind: 'code'; readonly text: string }
  | { readonly kind: 'strong'; readonly children: readonly InlineNode[] }
  | { readonly kind: 'em'; readonly children: readonly InlineNode[] }
  | { readonly kind: 'del'; readonly children: readonly InlineNode[] }
  | { readonly kind: 'wikilink'; readonly target: string; readonly label: string }
  | { readonly kind: 'link'; readonly href: string; readonly label: string };

export interface ListEntryNode {
  readonly checked?: boolean;
  readonly inlines: readonly InlineNode[];
}

export type MarkdownBlock =
  | {
      readonly kind: 'heading';
      readonly level: 1 | 2 | 3 | 4;
      readonly id: string;
      readonly text: string;
      readonly inlines: readonly InlineNode[];
    }
  | { readonly kind: 'paragraph'; readonly inlines: readonly InlineNode[] }
  | { readonly kind: 'code'; readonly language?: string; readonly code: string }
  | { readonly kind: 'nota'; readonly raw: string }
  | {
      readonly kind: 'callout';
      readonly tone: 'info' | 'warning' | 'danger' | 'success';
      readonly title: string;
      readonly inlines: readonly InlineNode[];
    }
  | {
      readonly kind: 'quote';
      readonly inlines: readonly InlineNode[];
      readonly attribution?: string;
    }
  | {
      readonly kind: 'list';
      readonly ordered: boolean;
      readonly items: readonly ListEntryNode[];
    }
  | {
      readonly kind: 'table';
      readonly headers: readonly (readonly InlineNode[])[];
      readonly rows: readonly (readonly (readonly InlineNode[])[])[];
    }
  | { readonly kind: 'divider' };

export function headingSlug(text: string): string {
  return (
    text
      .toLowerCase()
      .replace(/[^\p{L}\p{N}\s-]/gu, '')
      .trim()
      .replace(/\s+/g, '-') || 'section'
  );
}

/**
 * Strict protocol allowlist for Markdown link targets.
 * Allows fragment links (`#...`), single-slash relative paths (`/...`, excluding `//` and `/\`),
 * and `https:`, `http:`, `mailto:` URLs. Rejects `javascript:`, `data:`, `vbscript:`, `file:`, etc.
 */
export function sanitizeMarkdownHref(rawHref: string): string | null {
  let cleaned = '';
  for (let i = 0; i < rawHref.length; i += 1) {
    const code = rawHref.charCodeAt(i);
    if (code > 0x1f && code !== 0x7f) {
      cleaned += rawHref[i];
    }
  }
  const trimmed = cleaned.trim();
  if (!trimmed) {
    return null;
  }
  if (trimmed.startsWith('#')) {
    return trimmed;
  }
  if (trimmed.startsWith('/') && !trimmed.startsWith('//') && !trimmed.startsWith('/\\')) {
    return trimmed;
  }
  const lower = trimmed.toLowerCase();
  if (lower.startsWith('https://') || lower.startsWith('http://') || lower.startsWith('mailto:')) {
    return trimmed;
  }
  return null;
}

const MAX_INLINE_DEPTH = 4;

/**
 * Guaranteed linear O(N) inline Markdown scanner.
 * Maintains monotonic lookahead cursors for every delimiter so pathological inputs
 * (e.g. 30K repeated `[[` followed by `]]` or `[` followed by `](x)`) scan each character O(1) times
 * and never slice candidate spans containing nested delimiters.
 */
export function parseInlines(input: string, depth = 0): readonly InlineNode[] {
  const nodes: InlineNode[] = [];
  let textStart = 0;
  let i = 0;
  const len = input.length;

  let nextBacktick = -2;
  let nextDoubleClose = -2;
  let nextLinkSep = -2;
  let nextOpenBracket = -2;
  let nextCloseBracket = -2;
  let nextCloseParen = -2;
  let nextDoubleStar = -2;
  let nextStar = -2;
  let nextDoubleTilde = -2;

  const findNext = (needle: string, from: number, cached: number): number => {
    if (cached === -1 || cached >= from) {
      return cached;
    }
    return input.indexOf(needle, from);
  };

  const flushText = (end: number): void => {
    if (end > textStart) {
      const chunk = input.slice(textStart, end);
      const prev = nodes[nodes.length - 1];
      if (prev && prev.kind === 'text') {
        nodes[nodes.length - 1] = { kind: 'text', text: prev.text + chunk };
      } else {
        nodes.push({ kind: 'text', text: chunk });
      }
    }
  };

  while (i < len) {
    const ch = input[i];

    // Inline code: `...`
    if (ch === '`' && nextBacktick !== -1) {
      nextBacktick = findNext('`', i + 1, nextBacktick);
      if (nextBacktick > i + 1) {
        flushText(i);
        nodes.push({ kind: 'code', text: input.slice(i + 1, nextBacktick) });
        i = nextBacktick + 1;
        textStart = i;
        continue;
      }
    }

    // Wikilink: [[target|label]]
    if (ch === '[' && input[i + 1] === '[' && nextDoubleClose !== -1) {
      nextDoubleClose = findNext(']]', i + 2, nextDoubleClose);
      if (nextDoubleClose > i + 2) {
        nextOpenBracket = findNext('[', i + 2, nextOpenBracket);
        nextCloseBracket = findNext(']', i + 2, nextCloseBracket);
        if (
          (nextOpenBracket === -1 || nextOpenBracket > nextDoubleClose) &&
          (nextCloseBracket === -1 || nextCloseBracket >= nextDoubleClose)
        ) {
          const inner = input.slice(i + 2, nextDoubleClose);
          const pipe = inner.indexOf('|');
          const target = (pipe >= 0 ? inner.slice(0, pipe) : inner).trim();
          const label = (pipe >= 0 ? inner.slice(pipe + 1) : inner).trim();
          if (target) {
            flushText(i);
            nodes.push({ kind: 'wikilink', target, label: label || target });
            i = nextDoubleClose + 2;
            textStart = i;
            continue;
          }
        }
      }
    }

    // Markdown link: [label](href)
    if (ch === '[' && input[i + 1] !== '[' && nextLinkSep !== -1 && nextCloseParen !== -1) {
      nextLinkSep = findNext('](', i + 1, nextLinkSep);
      if (nextLinkSep > i + 1) {
        nextOpenBracket = findNext('[', i + 1, nextOpenBracket);
        nextCloseBracket = findNext(']', i + 1, nextCloseBracket);
        if (
          (nextOpenBracket === -1 || nextOpenBracket > nextLinkSep) &&
          (nextCloseBracket === -1 || nextCloseBracket === nextLinkSep)
        ) {
          nextCloseParen = findNext(')', nextLinkSep + 2, nextCloseParen);
          if (nextCloseParen !== -1) {
            const rawHref = input.slice(nextLinkSep + 2, nextCloseParen).trim();
            if (rawHref.length > 0) {
              const label = input.slice(i + 1, nextLinkSep);
              const safeHref = sanitizeMarkdownHref(rawHref);
              flushText(i);
              if (safeHref) {
                nodes.push({ kind: 'link', href: safeHref, label });
              } else {
                nodes.push({ kind: 'text', text: label });
              }
              i = nextCloseParen + 1;
              textStart = i;
              continue;
            }
          }
        }
      }
    }

    // Strong: **...**
    if (ch === '*' && input[i + 1] === '*' && nextDoubleStar !== -1 && depth < MAX_INLINE_DEPTH) {
      nextDoubleStar = findNext('**', i + 2, nextDoubleStar);
      if (nextDoubleStar > i + 2) {
        const inner = input.slice(i + 2, nextDoubleStar);
        flushText(i);
        nodes.push({ kind: 'strong', children: parseInlines(inner, depth + 1) });
        i = nextDoubleStar + 2;
        textStart = i;
        continue;
      }
    }

    // Strikethrough: ~~...~~
    if (ch === '~' && input[i + 1] === '~' && nextDoubleTilde !== -1 && depth < MAX_INLINE_DEPTH) {
      nextDoubleTilde = findNext('~~', i + 2, nextDoubleTilde);
      if (nextDoubleTilde > i + 2) {
        const inner = input.slice(i + 2, nextDoubleTilde);
        flushText(i);
        nodes.push({ kind: 'del', children: parseInlines(inner, depth + 1) });
        i = nextDoubleTilde + 2;
        textStart = i;
        continue;
      }
    }

    // Emphasis: *...*
    if (
      ch === '*' &&
      input[i + 1] !== '*' &&
      input[i + 1] !== undefined &&
      !/\s/.test(input[i + 1]!) &&
      nextStar !== -1 &&
      depth < MAX_INLINE_DEPTH
    ) {
      nextStar = findNext('*', i + 1, nextStar);
      if (nextStar > i + 1) {
        const inner = input.slice(i + 1, nextStar);
        flushText(i);
        nodes.push({ kind: 'em', children: parseInlines(inner, depth + 1) });
        i = nextStar + 1;
        textStart = i;
        continue;
      }
    }

    i += 1;
  }

  flushText(len);
  return nodes;
}

function splitTableCells(line: string): string[] {
  const trimmed = line.trim().replace(/^\|/, '').replace(/\|$/, '');
  return trimmed.split('|').map((cell) => cell.trim());
}

function isTableSeparator(line: string): boolean {
  const trimmed = line.trim();
  if (!trimmed.includes('|')) {
    return false;
  }
  const cells = splitTableCells(trimmed);
  return cells.length > 0 && cells.every((cell) => /^:?-{3,}:?$/.test(cell));
}

function isBlockStart(lines: readonly string[], idx: number): boolean {
  const line = lines[idx] ?? '';
  const trimmed = line.trim();
  if (!trimmed) {
    return true;
  }
  if (/^```/.test(trimmed)) {
    return true;
  }
  if (/^#{1,4}\s+/.test(trimmed)) {
    return true;
  }
  if (/^([-*_])\1{2,}$/.test(trimmed)) {
    return true;
  }
  if (/^>\s?/.test(trimmed)) {
    return true;
  }
  if (/^[-*+]\s+/.test(trimmed) || /^\d+\.\s+/.test(trimmed)) {
    return true;
  }
  if (trimmed.includes('|') && idx + 1 < lines.length && isTableSeparator(lines[idx + 1] ?? '')) {
    return true;
  }
  return false;
}

export function parseMarkdown(source: string): readonly MarkdownBlock[] {
  const lines = source.replace(/\r\n/g, '\n').split('\n');
  const blocks: MarkdownBlock[] = [];
  const usedIds = new Map<string, number>();

  const uniqueId = (base: string): string => {
    const count = usedIds.get(base) ?? 0;
    usedIds.set(base, count + 1);
    return count === 0 ? base : `${base}-${count}`;
  };

  let i = 0;
  while (i < lines.length) {
    const rawLine = lines[i] ?? '';
    const trimmed = rawLine.trim();

    if (!trimmed) {
      i += 1;
      continue;
    }

    // Fenced code block
    const fenceMatch = /^```([^\s`]*)/.exec(trimmed);
    if (fenceMatch) {
      const language = fenceMatch[1]?.trim() || undefined;
      const codeLines: string[] = [];
      i += 1;
      while (i < lines.length && !/^```/.test((lines[i] ?? '').trim())) {
        codeLines.push(lines[i] ?? '');
        i += 1;
      }
      if (i < lines.length) {
        i += 1;
      }
      if (language?.toLowerCase() === 'nota') {
        blocks.push({ kind: 'nota', raw: codeLines.join('\n') });
      } else {
        blocks.push({
          kind: 'code',
          ...(language ? { language } : {}),
          code: codeLines.join('\n'),
        });
      }
      continue;
    }

    // Horizontal divider
    if (/^([-*_])\1{2,}$/.test(trimmed)) {
      blocks.push({ kind: 'divider' });
      i += 1;
      continue;
    }

    // Heading
    const headingMatch = /^(#{1,4})\s+(.+)$/.exec(trimmed);
    if (headingMatch) {
      const level = Math.min(4, Math.max(1, headingMatch[1]!.length)) as 1 | 2 | 3 | 4;
      const text = headingMatch[2]!.trim();
      blocks.push({
        kind: 'heading',
        level,
        id: uniqueId(headingSlug(text)),
        text,
        inlines: parseInlines(text),
      });
      i += 1;
      continue;
    }

    // Pipe table
    if (trimmed.includes('|') && i + 1 < lines.length && isTableSeparator(lines[i + 1] ?? '')) {
      const headers = splitTableCells(trimmed).map((cell) => parseInlines(cell));
      i += 2;
      const rows: (readonly (readonly InlineNode[])[])[] = [];
      while (i < lines.length) {
        const rowLine = (lines[i] ?? '').trim();
        if (!rowLine || !rowLine.includes('|')) {
          break;
        }
        rows.push(splitTableCells(rowLine).map((cell) => parseInlines(cell)));
        i += 1;
      }
      blocks.push({ kind: 'table', headers, rows });
      continue;
    }

    // Callout or blockquote
    if (/^>\s?/.test(trimmed)) {
      const quoteLines: string[] = [];
      while (i < lines.length && /^>\s?/.test((lines[i] ?? '').trim())) {
        quoteLines.push((lines[i] ?? '').trim().replace(/^>\s?/, ''));
        i += 1;
      }
      const first = quoteLines[0] ?? '';
      const calloutMatch = /^\[!(NOTE|INFO|TIP|WARNING|CAUTION)\]\s*(.*)$/i.exec(first);
      if (calloutMatch) {
        const tag = calloutMatch[1]!.toUpperCase();
        const tone =
          tag === 'WARNING'
            ? 'warning'
            : tag === 'CAUTION'
              ? 'danger'
              : tag === 'TIP'
                ? 'success'
                : 'info';
        const title = calloutMatch[2]?.trim() || tag.charAt(0) + tag.slice(1).toLowerCase();
        const bodyText = quoteLines.slice(1).join(' ').trim();
        blocks.push({
          kind: 'callout',
          tone,
          title,
          inlines: parseInlines(bodyText),
        });
      } else {
        const last = quoteLines[quoteLines.length - 1] ?? '';
        const attrMatch = /^(?:—|--)\s*(.+)$/.exec(last);
        const attribution = attrMatch && quoteLines.length > 1 ? attrMatch[1]?.trim() : undefined;
        const bodyLines = attribution ? quoteLines.slice(0, -1) : quoteLines;
        blocks.push({
          kind: 'quote',
          inlines: parseInlines(bodyLines.join(' ').trim()),
          ...(attribution ? { attribution } : {}),
        });
      }
      continue;
    }

    // Unordered / checklist / ordered list
    const orderedMatch = /^\d+\.\s+/.test(trimmed);
    const unorderedMatch = /^[-*+]\s+/.test(trimmed);
    if (orderedMatch || unorderedMatch) {
      const ordered = orderedMatch;
      const items: ListEntryNode[] = [];
      while (i < lines.length) {
        const candidate = (lines[i] ?? '').trim();
        const match = ordered ? /^\d+\.\s+(.+)$/.exec(candidate) : /^[-*+]\s+(.+)$/.exec(candidate);
        if (!match) {
          break;
        }
        const rawItem = match[1]!;
        const checkMatch = /^\[([ xX])\]\s+(.+)$/.exec(rawItem);
        if (!ordered && checkMatch) {
          items.push({
            checked: checkMatch[1]!.toLowerCase() === 'x',
            inlines: parseInlines(checkMatch[2]!),
          });
        } else {
          items.push({ inlines: parseInlines(rawItem) });
        }
        i += 1;
      }
      blocks.push({ kind: 'list', ordered, items });
      continue;
    }

    // Paragraph (join contiguous plain lines)
    const paraLines: string[] = [trimmed];
    i += 1;
    while (i < lines.length && !isBlockStart(lines, i)) {
      paraLines.push((lines[i] ?? '').trim());
      i += 1;
    }
    blocks.push({
      kind: 'paragraph',
      inlines: parseInlines(paraLines.join(' ')),
    });
  }

  return blocks;
}
