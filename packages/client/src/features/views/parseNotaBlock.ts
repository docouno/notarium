import { isSafeFieldKey } from '../../data/safeRecord.js';

export const MAX_NOTA_BYTES = 32_768;
export const MAX_NOTA_LINES = 500;
export const MAX_NOTA_VIEWS = 12;

export interface NotaFilterSpec {
  readonly folder?: string;
  readonly tag?: string;
  readonly fieldKey?: string;
  readonly fieldValue?: string;
}

export interface NotaViewSpec {
  readonly name: string;
  readonly type: string;
  readonly groupBy?: string;
  readonly fields: readonly string[];
}

export type ParsedNotaBlock =
  | {
      readonly ok: true;
      readonly version: 1;
      readonly scope: 'space' | 'project';
      readonly filter: NotaFilterSpec;
      readonly views: readonly NotaViewSpec[];
    }
  | {
      readonly ok: false;
      readonly reason: string;
    };

function stripInlineComment(raw: string): string {
  let inSingle = false;
  let inDouble = false;
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (ch === "'" && !inDouble) {
      inSingle = !inSingle;
    } else if (ch === '"' && !inSingle) {
      inDouble = !inDouble;
    } else if (ch === '#' && !inSingle && !inDouble && (i === 0 || /\s/.test(raw[i - 1]!))) {
      return raw.slice(0, i).trim();
    }
  }
  return raw.trim();
}

function unquote(raw: string): string {
  return stripInlineComment(raw)
    .replace(/^['"]|['"]$/g, '')
    .trim();
}

function parseInlineList(raw: string): string[] {
  const cleaned = stripInlineComment(raw);
  const inner = cleaned.replace(/^\[/, '').replace(/\]$/, '');
  if (!inner.trim()) {
    return [];
  }
  return inner
    .split(',')
    .map((item) =>
      item
        .trim()
        .replace(/^['"]|['"]$/g, '')
        .trim()
        .replace(/^note\./, ''),
    )
    .filter((item) => item.length > 0 && isSafeFieldKey(item));
}

/**
 * Lightweight, deterministic v1 `nota` YAML-subset parser with strict size/view bounds
 * and prototype-key protection.
 */
export function parseNotaBlock(raw: string): ParsedNotaBlock {
  if (raw.length > MAX_NOTA_BYTES) {
    return { ok: false, reason: `View block exceeds ${MAX_NOTA_BYTES} byte limit.` };
  }
  const lines = raw.replace(/\r\n/g, '\n').split('\n');
  if (lines.length > MAX_NOTA_LINES) {
    return { ok: false, reason: `View block exceeds ${MAX_NOTA_LINES} line limit.` };
  }

  let version: number | null = null;
  let scope: 'space' | 'project' = 'space';
  let folder: string | undefined;
  let tag: string | undefined;
  let fieldKey: string | undefined;
  let fieldValue: string | undefined;

  type MutableView = {
    name: string;
    type: string;
    groupBy?: string;
    fields: string[];
  };
  const views: MutableView[] = [];
  let section: 'root' | 'source' | 'filter' | 'views' = 'root';
  let filterIndent = -1;
  let inViewFieldsList = false;
  let fieldsIndent = -1;
  let currentView: MutableView | null = null;

  for (const rawLine of lines) {
    const trimmed = stripInlineComment(rawLine);
    if (!trimmed) {
      continue;
    }
    const indent = rawLine.length - rawLine.trimStart().length;

    if (indent === 0) {
      currentView = null;
      inViewFieldsList = false;
      filterIndent = -1;
      if (trimmed.startsWith('version:')) {
        version = Number(unquote(trimmed.slice('version:'.length)));
        section = 'root';
      } else if (trimmed === 'source:') {
        section = 'source';
      } else if (trimmed === 'views:') {
        section = 'views';
      }
      continue;
    }

    if (section === 'source' || section === 'filter') {
      if (trimmed === 'filter:') {
        section = 'filter';
        filterIndent = indent;
        continue;
      }
      if (section === 'filter' && indent <= filterIndent) {
        section = 'source';
        filterIndent = -1;
      }
      if (section === 'source') {
        if (trimmed.startsWith('scope:')) {
          const val = unquote(trimmed.slice('scope:'.length));
          if (val === 'project' || val === 'space') {
            scope = val;
          }
        }
      } else {
        if (trimmed.startsWith('folder:')) {
          folder = unquote(trimmed.slice('folder:'.length));
        } else if (trimmed.startsWith('tag:')) {
          tag = unquote(trimmed.slice('tag:'.length));
        } else if (trimmed.startsWith('field:')) {
          const expr = unquote(trimmed.slice('field:'.length));
          const eq = expr.indexOf('=');
          if (eq > 0) {
            const candidateKey = expr.slice(0, eq).trim();
            const candidateVal = expr.slice(eq + 1).trim();
            if (isSafeFieldKey(candidateKey) && candidateVal) {
              fieldKey = candidateKey;
              fieldValue = candidateVal;
            }
          }
        }
      }
      continue;
    }

    if (section === 'views') {
      if (inViewFieldsList) {
        if (indent >= fieldsIndent && trimmed.startsWith('- ')) {
          const fieldName = unquote(trimmed.slice(2)).replace(/^note\./, '');
          if (currentView && isSafeFieldKey(fieldName)) {
            currentView.fields.push(fieldName);
          }
          continue;
        }
        inViewFieldsList = false;
      }

      if (trimmed.startsWith('- ')) {
        if (views.length >= MAX_NOTA_VIEWS) {
          return { ok: false, reason: `Too many views (maximum ${MAX_NOTA_VIEWS}).` };
        }
        const rest = trimmed.slice(2).trim();
        currentView = { name: '', type: '', fields: [] };
        views.push(currentView);
        if (rest.startsWith('name:')) {
          currentView.name = unquote(rest.slice('name:'.length));
        } else if (rest.startsWith('type:')) {
          currentView.type = unquote(rest.slice('type:'.length));
        }
        continue;
      }
      if (currentView) {
        if (trimmed.startsWith('name:')) {
          currentView.name = unquote(trimmed.slice('name:'.length));
        } else if (trimmed.startsWith('type:')) {
          currentView.type = unquote(trimmed.slice('type:'.length));
        } else if (trimmed.startsWith('groupBy:')) {
          const rawGroup = unquote(trimmed.slice('groupBy:'.length)).replace(/^note\./, '');
          if (isSafeFieldKey(rawGroup)) {
            currentView.groupBy = rawGroup;
          }
        } else if (trimmed.startsWith('fields:')) {
          const rest = trimmed.slice('fields:'.length).trim();
          if (rest) {
            currentView.fields = parseInlineList(rest);
          } else {
            currentView.fields = [];
            inViewFieldsList = true;
            fieldsIndent = indent;
          }
        }
      }
    }
  }

  if (version !== 1) {
    return { ok: false, reason: 'Expected "version: 1".' };
  }
  if (views.length === 0) {
    return { ok: false, reason: 'Declare at least one view under "views:".' };
  }

  const normalizedViews: NotaViewSpec[] = views.map((v, index) => ({
    name: v.name || `View ${index + 1}`,
    type: v.type || 'table',
    ...(v.groupBy ? { groupBy: v.groupBy } : {}),
    fields: v.fields,
  }));

  return {
    ok: true,
    version: 1,
    scope,
    filter: {
      ...(folder ? { folder } : {}),
      ...(tag ? { tag } : {}),
      ...(fieldKey && fieldValue ? { fieldKey, fieldValue } : {}),
    },
    views: normalizedViews,
  };
}

/**
 * Linear O(N) line-based check returning true when a document's entire body is a standalone
 * `nota` view block whose primary view prefers full-width `workspace` stage presentation.
 */
export function isStandaloneWorkspaceViewMarkdown(markdown: string): boolean {
  const normalized = markdown.replace(/\r\n/g, '\n').trim();
  if (!normalized || normalized.length > MAX_NOTA_BYTES + 32) {
    return false;
  }
  const lines = normalized.split('\n');
  if (lines.length < 3) {
    return false;
  }
  const first = (lines[0] ?? '').trim();
  const last = (lines[lines.length - 1] ?? '').trim();
  if (!/^```nota$/i.test(first) || last !== '```') {
    return false;
  }
  // Ensure there is no inner closing fence before the final line.
  for (let i = 1; i < lines.length - 1; i += 1) {
    if ((lines[i] ?? '').trim().startsWith('```')) {
      return false;
    }
  }
  const inner = lines.slice(1, -1).join('\n');
  const parsed = parseNotaBlock(inner);
  if (!parsed.ok) {
    return false;
  }
  const primary = parsed.views[0];
  return primary?.type === 'board' || primary?.type === 'table';
}
