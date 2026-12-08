import { extractDocumentTitle } from '@notarium/package-editor';

export interface EditorDraft {
  readonly mode: 'existing' | 'new';
  readonly noteId?: string;
  readonly space: string;
  readonly folderPath: string;
  readonly content: string;
  readonly slug: string;
  readonly noteType: string;
  readonly tags: readonly string[];
  readonly fields: Readonly<Record<string, string | null>>;
  readonly createdAt: string;
  readonly modifiedAt?: string;
  readonly noteClass: string;
  readonly initialSnapshot: string;
}

export function serializeDraftForDirty(draft: Omit<EditorDraft, 'initialSnapshot'>): string {
  const sortedFields = Object.entries(draft.fields)
    .filter(([, v]) => Boolean(v && v.trim()))
    .sort(([a], [b]) => a.localeCompare(b));
  return JSON.stringify({
    folderPath: draft.folderPath,
    content: draft.content,
    slug: draft.slug.trim(),
    noteType: draft.noteType.trim(),
    tags: [...draft.tags],
    fields: sortedFields,
    createdAt: draft.createdAt.slice(0, 10),
  });
}

export function isDraftDirty(draft: EditorDraft | null): boolean {
  if (!draft) {
    return false;
  }
  return serializeDraftForDirty(draft) !== draft.initialSnapshot;
}

export { extractDocumentTitle as extractDraftTitle };
