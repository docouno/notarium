import { useCallback, useMemo, useState, type ReactElement, type ReactNode } from 'react';
import {
  NoteViewContext,
  type HistorySelection,
  type InspectorBottomTab,
  type InspectorTopTab,
  type NoteViewContextValue,
} from './noteViewContext.js';

export function NoteViewProvider({
  noteId,
  children,
}: {
  readonly noteId: string | null;
  readonly children: ReactNode;
}): ReactElement {
  const [trackedNoteId, setTrackedNoteId] = useState<string | null>(noteId);
  const [selectedRevision, setSelectedRevision] = useState<HistorySelection | null>(null);
  const [revisionViewMode, setRevisionViewMode] = useState<'diff' | 'content'>('diff');
  const [inspectorTopTab, setInspectorTopTab] = useState<InspectorTopTab>('graph');
  const [inspectorBottomTab, setInspectorBottomTab] = useState<InspectorBottomTab>('links');
  const [trashModalOpen, setTrashModalOpen] = useState(false);
  const [restoreModalOpen, setRestoreModalOpen] = useState(false);

  // Synchronously clear revision & modal state when switching notes (zero 1-frame stale diff).
  if (trackedNoteId !== noteId) {
    setTrackedNoteId(noteId);
    if (selectedRevision !== null) {
      setSelectedRevision(null);
    }
    if (trashModalOpen) {
      setTrashModalOpen(false);
    }
    if (restoreModalOpen) {
      setRestoreModalOpen(false);
    }
  }

  const selectRevision = useCallback((selection: HistorySelection | null) => {
    setSelectedRevision(selection);
    if (selection) {
      setRevisionViewMode('diff');
    }
  }, []);

  const value = useMemo<NoteViewContextValue>(
    () => ({
      noteId,
      selectedRevision,
      selectRevision,
      revisionViewMode,
      setRevisionViewMode,
      inspectorTopTab,
      setInspectorTopTab,
      inspectorBottomTab,
      setInspectorBottomTab,
      trashModalOpen,
      setTrashModalOpen,
      restoreModalOpen,
      setRestoreModalOpen,
    }),
    [
      inspectorBottomTab,
      inspectorTopTab,
      noteId,
      restoreModalOpen,
      revisionViewMode,
      selectRevision,
      selectedRevision,
      trashModalOpen,
    ],
  );

  return <NoteViewContext value={value}>{children}</NoteViewContext>;
}
