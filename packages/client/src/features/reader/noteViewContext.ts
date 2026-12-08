import { createContext, use } from 'react';
import type { NoteRevision } from '../../data/types.js';

export type InspectorTopTab = 'graph' | 'meta' | 'history';
export type InspectorBottomTab = 'links' | 'backlinks';

export interface HistorySelection {
  readonly revision: NoteRevision;
  readonly isLatest: boolean;
}

export interface NoteViewContextValue {
  readonly noteId: string | null;
  readonly selectedRevision: HistorySelection | null;
  readonly selectRevision: (selection: HistorySelection | null) => void;
  readonly revisionViewMode: 'diff' | 'content';
  readonly setRevisionViewMode: (mode: 'diff' | 'content') => void;
  readonly inspectorTopTab: InspectorTopTab;
  readonly setInspectorTopTab: (tab: InspectorTopTab) => void;
  readonly inspectorBottomTab: InspectorBottomTab;
  readonly setInspectorBottomTab: (tab: InspectorBottomTab) => void;
  readonly trashModalOpen: boolean;
  readonly setTrashModalOpen: (open: boolean) => void;
  readonly restoreModalOpen: boolean;
  readonly setRestoreModalOpen: (open: boolean) => void;
}

export const NoteViewContext = createContext<NoteViewContextValue | null>(null);

export function useNoteView(): NoteViewContextValue {
  const ctx = use(NoteViewContext);
  if (!ctx) {
    throw new Error('useNoteView must be used inside NoteViewProvider.');
  }
  return ctx;
}
