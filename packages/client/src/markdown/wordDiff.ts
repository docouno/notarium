export type DiffSegmentKind = 'ctx' | 'add' | 'del';

export interface DiffSegment {
  readonly kind: DiffSegmentKind;
  readonly value: string;
}

export interface DiffRow {
  readonly num: number;
  readonly changed: boolean;
  readonly segments: readonly DiffSegment[];
}

interface RawPart {
  readonly kind: DiffSegmentKind;
  readonly value: string;
}

/**
 * Tokenizes text preserving exact whitespace and newlines so whitespace-only
 * edits remain visible in word-level diffs (matching v0's `diffWordsWithSpace`).
 */
function tokenize(text: string): string[] {
  if (!text) {
    return [];
  }
  const tokens: string[] = [];
  const regex = /\n|[ \t]+|[^\s]+/g;
  for (const match of text.matchAll(regex)) {
    tokens.push(match[0]);
  }
  return tokens;
}

function diffTokens(before: readonly string[], after: readonly string[]): RawPart[] {
  let start = 0;
  let endBefore = before.length;
  let endAfter = after.length;

  while (start < endBefore && start < endAfter && before[start] === after[start]) {
    start += 1;
  }
  while (endBefore > start && endAfter > start && before[endBefore - 1] === after[endAfter - 1]) {
    endBefore -= 1;
    endAfter -= 1;
  }

  const parts: RawPart[] = [];
  const pushPart = (kind: DiffSegmentKind, value: string): void => {
    if (!value) {
      return;
    }
    const prev = parts[parts.length - 1];
    if (prev && prev.kind === kind) {
      parts[parts.length - 1] = { kind, value: prev.value + value };
    } else {
      parts.push({ kind, value });
    }
  };

  if (start > 0) {
    pushPart('ctx', before.slice(0, start).join(''));
  }

  const a = before.slice(start, endBefore);
  const b = after.slice(start, endAfter);
  const m = a.length;
  const n = b.length;

  if (m === 0 && n > 0) {
    pushPart('add', b.join(''));
  } else if (n === 0 && m > 0) {
    pushPart('del', a.join(''));
  } else if (m > 0 && n > 0) {
    // Bound DP table for extremely large docs; fall back to block replace beyond limit.
    if (m * n > 250_000) {
      pushPart('del', a.join(''));
      pushPart('add', b.join(''));
    } else {
      const cols = n + 1;
      const dp = new Uint32Array((m + 1) * cols);
      for (let i = m - 1; i >= 0; i -= 1) {
        const rowOffset = i * cols;
        const nextRowOffset = (i + 1) * cols;
        for (let j = n - 1; j >= 0; j -= 1) {
          if (a[i] === b[j]) {
            dp[rowOffset + j] = (dp[nextRowOffset + j + 1] ?? 0) + 1;
          } else {
            const down = dp[nextRowOffset + j] ?? 0;
            const right = dp[rowOffset + j + 1] ?? 0;
            dp[rowOffset + j] = down >= right ? down : right;
          }
        }
      }

      let i = 0;
      let j = 0;
      while (i < m && j < n) {
        if (a[i] === b[j]) {
          pushPart('ctx', a[i]!);
          i += 1;
          j += 1;
        } else if ((dp[(i + 1) * cols + j] ?? 0) >= (dp[i * cols + j + 1] ?? 0)) {
          pushPart('del', a[i]!);
          i += 1;
        } else {
          pushPart('add', b[j]!);
          j += 1;
        }
      }
      while (i < m) {
        pushPart('del', a[i]!);
        i += 1;
      }
      while (j < n) {
        pushPart('add', b[j]!);
        j += 1;
      }
    }
  }

  if (endBefore < before.length) {
    pushPart('ctx', before.slice(endBefore).join(''));
  }

  return coalesceChanges(parts);
}

/**
 * Merges tiny whitespace-only context bridges between edits and normalizes
 * interleaved `del`/`add` runs into contiguous `del` followed by `add` so
 * replaced prose sentences stay readable instead of interleaving word-by-word.
 */
function coalesceChanges(parts: readonly RawPart[]): RawPart[] {
  const out: RawPart[] = [];
  let i = 0;

  const append = (kind: DiffSegmentKind, value: string): void => {
    if (!value) {
      return;
    }
    const prev = out[out.length - 1];
    if (prev && prev.kind === kind) {
      out[out.length - 1] = { kind, value: prev.value + value };
    } else {
      out.push({ kind, value });
    }
  };

  while (i < parts.length) {
    const current = parts[i]!;
    if (current.kind === 'ctx') {
      append('ctx', current.value);
      i += 1;
      continue;
    }

    let delBuf = '';
    let addBuf = '';
    while (i < parts.length) {
      const token = parts[i]!;
      if (token.kind === 'del') {
        delBuf += token.value;
        i += 1;
      } else if (token.kind === 'add') {
        addBuf += token.value;
        i += 1;
      } else if (
        token.kind === 'ctx' &&
        /^[ \t]+$/.test(token.value) &&
        i + 1 < parts.length &&
        parts[i + 1]!.kind !== 'ctx'
      ) {
        delBuf += token.value;
        addBuf += token.value;
        i += 1;
      } else {
        break;
      }
    }

    append('del', delBuf);
    append('add', addBuf);
  }

  return out;
}

/**
 * Word-level diff grouped into the visual lines of the target text.
 * Line numbers track the target revision; deleted line breaks stay inline as `\n`
 * segments so the view renders them as `↵` without spawning phantom line numbers.
 */
export function buildWordDiffRows(base: string, current: string): readonly DiffRow[] {
  const normalizedBase = base.replace(/\r\n/g, '\n');
  const normalizedCurrent = current.replace(/\r\n/g, '\n');
  const rawParts = diffTokens(tokenize(normalizedBase), tokenize(normalizedCurrent));

  const rows: DiffRow[] = [];
  let segments: DiffSegment[] = [];
  let changed = false;

  const pushRow = (): void => {
    rows.push({ num: rows.length + 1, changed, segments });
    segments = [];
    changed = false;
  };

  for (const part of rawParts) {
    const pieces = part.value.split('\n');
    pieces.forEach((text, index) => {
      if (index > 0) {
        if (part.kind === 'del') {
          segments.push({ kind: 'del', value: '\n' });
          changed = true;
        } else {
          pushRow();
        }
      }
      if (text) {
        segments.push({ kind: part.kind, value: text });
        if (part.kind !== 'ctx') {
          changed = true;
        }
      }
    });
  }

  if (segments.length > 0 || rows.length === 0) {
    pushRow();
  }

  return rows;
}
