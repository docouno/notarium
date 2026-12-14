import { Autolink, parser, Strikethrough } from '@lezer/markdown';

const STRUCTURAL_START_RE = /^(```|#{2,6}\s|>\s?|[-*+]\s|\d+\.\s|\||---|\*\*\*|___)/;

export interface ExtractedDocumentTitle {
  readonly title: string | null;
  readonly body: string;
}

/**
 * Single-surface title extraction:
 * - Leading `# H1` yields that heading as title and strips it from the stored Markdown body.
 * - Otherwise, a leading plain prose line becomes the title.
 * - Starting directly with a structural block (code fence, H2+, quote, list, table) or an empty `#` yields `title: null`.
 */
export function extractDocumentTitle(content: string): ExtractedDocumentTitle {
  const normalized = content.replace(/\r\n/g, '\n');
  const lines = normalized.split('\n');
  let firstNonEmpty = -1;
  for (let i = 0; i < lines.length; i += 1) {
    if ((lines[i] ?? '').trim().length > 0) {
      firstNonEmpty = i;
      break;
    }
  }
  if (firstNonEmpty === -1) {
    return { title: null, body: '' };
  }
  const line = (lines[firstNonEmpty] ?? '').trim();
  const h1Match = /^#\s+(.+)$/.exec(line);
  if (h1Match) {
    const title = h1Match[1]!.trim();
    const rest = lines
      .slice(firstNonEmpty + 1)
      .join('\n')
      .replace(/^\n+/, '');
    return { title: title || null, body: rest };
  }
  if (line === '#') {
    const rest = lines
      .slice(firstNonEmpty + 1)
      .join('\n')
      .replace(/^\n+/, '');
    return { title: null, body: rest };
  }
  if (STRUCTURAL_START_RE.test(line)) {
    return { title: null, body: normalized.trim() };
  }
  const rest = lines
    .slice(firstNonEmpty + 1)
    .join('\n')
    .replace(/^\n+/, '');
  return { title: line, body: rest };
}

export interface DocumentTextStats {
  readonly words: number;
  readonly chars: number;
  readonly minutes: number;
}

export function computeDocumentStats(text: string): DocumentTextStats {
  const chars = text.length;
  const trimmed = text.trim();
  const words = trimmed ? trimmed.split(/\s+/).length : 0;
  const minutes = words > 0 ? Math.max(1, Math.ceil(words / 220)) : 0;
  return { words, chars, minutes };
}

export interface SlashTriggerMatch {
  readonly triggerPos: number;
  readonly query: string;
}

/**
 * Triggers a slash command only when `/` starts the current line (after optional indentation),
 * so inline paths such as `/docs/guide` or `/t` never accidentally open the block palette.
 */
export function detectSlashTrigger(
  content: string,
  selectionStart: number,
  selectionEnd: number,
): SlashTriggerMatch | null {
  if (selectionStart !== selectionEnd) {
    return null;
  }
  const lineStart = content.lastIndexOf('\n', Math.max(0, selectionStart - 1)) + 1;
  const lineBeforeCaret = content.slice(lineStart, selectionStart);
  const match = /^[ \t]*\/([a-z0-9-]*)$/i.exec(lineBeforeCaret);
  if (!match) {
    return null;
  }
  const query = match[1]!.toLowerCase();
  const triggerPos = selectionStart - query.length - 1;
  return { triggerPos, query };
}

export interface TextEditResult {
  readonly content: string;
  readonly selectionStart: number;
  readonly selectionEnd: number;
}

export function applyTextRangeEdit(
  content: string,
  start: number,
  end: number,
  replacement: string,
  caretStart: number,
  caretEnd = caretStart,
): TextEditResult {
  return {
    content: content.slice(0, start) + replacement + content.slice(end),
    selectionStart: caretStart,
    selectionEnd: caretEnd,
  };
}

interface MarkRange {
  readonly from: number;
  readonly to: number;
}
type InlineAction = 'wrap' | 'disabled' | MarkRange;
type SelectionActions = (mark: string) => InlineAction;
const markdown = parser.configure([Strikethrough, Autolink]);

// Resolve both ends against one syntax node. Two neighboring runs of the
// same punctuation may belong to separate spans, a list, or a divider.
export function inlineActions(content: string): (start: number, end: number) => SelectionActions {
  const tree = markdown.parse(content);
  // The reader also accepts backtick fences at arbitrary indentation.
  // Protect those literal ranges even when CommonMark parses a paragraph.
  const fences = Array.from(content.matchAll(/^[ \t]*```/gm), (match) => match.index);
  // The GFM autolink grammar covers only part of the addresses a writer
  // can paste. Keep explicit addresses opaque even on local hosts, in
  // query strings and with mixed-case schemes.
  const addresses = Array.from(
    content.matchAll(/\b(?:[a-z][a-z0-9+.-]{0,31}:\/\/|mailto:|www\.)[^\s<>]+/giu),
    (match) => ({ from: match.index, to: match.index + match[0].length }),
  );
  return (start, end) => {
    if (
      addresses.some(({ from, to }) => (start >= from && start < to) || (end > from && end <= to))
    ) {
      return () => 'disabled';
    }
    for (let i = 0; i < fences.length; i += 2) {
      if (start >= fences[i]! && start < (fences[i + 1] ?? content.length)) {
        return () => 'disabled';
      }
    }
    if (!content.slice(start, end).trim()) {
      return () => 'disabled';
    }
    const active = new Map<string, MarkRange>();
    let innerStart = start;
    let innerEnd = end;
    let inCode = false;
    for (
      let node: ReturnType<typeof tree.resolve> | null = tree.resolve(start, 1);
      node;
      node = node.parent
    ) {
      switch (node.name) {
        case 'FencedCode':
        case 'CodeBlock':
        case 'HorizontalRule':
        case 'Link':
        case 'Image':
        case 'URL':
        case 'Autolink':
          return () => 'disabled';
        case 'InlineCode':
          inCode = true;
          break;
        case 'Emphasis':
        case 'StrongEmphasis':
        case 'Strikethrough':
          break;
        default:
          continue;
      }

      // Nested marks such as ***word*** can share one selection.
      if (node.firstChild?.to !== innerStart || node.lastChild?.from !== innerEnd) {
        continue;
      }
      const delimiter = content.slice(node.from, innerStart);
      if (delimiter === content.slice(innerEnd, node.to)) {
        if (!active.has(delimiter)) {
          active.set(delimiter, { from: node.from, to: node.to });
        }
        innerStart = node.from;
        innerEnd = node.to;
      }
    }

    return (mark) => {
      const range = active.get(mark);
      if (range) {
        return range;
      }
      if (inCode || (mark === '`' && content.slice(start, end).includes('`'))) {
        return 'disabled';
      }
      if (mark === '*' && active.has('**')) {
        return 'wrap';
      }
      const adjacent =
        start >= mark.length &&
        content.startsWith(mark, start - mark.length) &&
        content.startsWith(mark, end);
      return adjacent ? 'disabled' : 'wrap';
    };
  };
}

export function wrapTextSelection(
  content: string,
  start: number,
  end: number,
  before: string,
  after = before,
  placeholder = 'text',
): TextEditResult {
  const selected = content.slice(start, end) || placeholder;
  const replacement = `${before}${selected}${after}`;
  return applyTextRangeEdit(
    content,
    start,
    end,
    replacement,
    start + before.length,
    start + before.length + selected.length,
  );
}

export function prefixCurrentLine(
  content: string,
  caretPos: number,
  prefix: string,
): TextEditResult {
  const lineStart = caretPos === 0 ? 0 : content.lastIndexOf('\n', caretPos - 1) + 1;
  return applyTextRangeEdit(content, lineStart, lineStart, prefix, caretPos + prefix.length);
}
