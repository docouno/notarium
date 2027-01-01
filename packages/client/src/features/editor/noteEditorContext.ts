import { createContext, use } from 'react';
import type { NoteDocument } from '../../data/types.js';
import type { EditorDraft } from './editorUtils.js';

export interface StartNewNoteOptions {
  readonly space: string;
  readonly folderPath?: string;
  readonly title?: string;
}

export interface NoteEditorContextValue {
  readonly editorDraft: EditorDraft | null;
  readonly editorSessionKey: number;
  readonly editorPreview: boolean;
  readonly setEditorPreview: (next: boolean) => void;
  readonly editorDirty: boolean;
  readonly isEditorDirtySync: () => boolean;
  readonly editorCanSave: boolean;
  readonly discardModalOpen: boolean;
  readonly setDiscardModalOpen: (open: boolean) => void;
  readonly startEditNote: (note: NoteDocument) => void;
  readonly startNewNote: (opts: StartNewNoteOptions) => void;
  readonly updateEditorDraft: (updater: (prev: EditorDraft) => EditorDraft) => void;
  readonly cancelEditing: (force?: boolean) => void;
  readonly confirmDiscard: () => void;
  readonly requestCancelEditing: () => void;
  readonly saveEditorDraft: () => NoteDocument | null;
}

export const NoteEditorContext = createContext<NoteEditorContextValue | null>(null);

export function useNoteEditor(): NoteEditorContextValue {
  const ctx = use(NoteEditorContext);
  if (!ctx) {
    throw new Error('useNoteEditor must be used inside NoteEditorProvider.');
  }
  return ctx;
}
