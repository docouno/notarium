import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactElement,
  type ReactNode,
} from 'react';
import { useNavigate } from 'react-router';
import { useToast } from '@docouno/unica';
import { effectiveSlug, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { NoteDocument } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import {
  extractDraftTitle,
  isDraftDirty,
  serializeDraftForDirty,
  type EditorDraft,
} from './editorUtils.js';
import {
  NoteEditorContext,
  type NoteEditorContextValue,
  type StartNewNoteOptions,
} from './noteEditorContext.js';

type PendingDiscardAction =
  | { readonly kind: 'close' }
  | { readonly kind: 'new'; readonly opts: StartNewNoteOptions }
  | { readonly kind: 'edit'; readonly note: NoteDocument };

export function NoteEditorProvider({
  pathname,
  noteId,
  onEnterEdit,
  children,
}: {
  readonly pathname: string;
  readonly noteId: string | null;
  readonly onEnterEdit?: () => void;
  readonly children: ReactNode;
}): ReactElement {
  const port = useDataPort();
  const toast = useToast();
  const navigate = useNavigate();
  const { t } = useI18n();

  const [trackedPath, setTrackedPath] = useState(pathname);
  const [trackedNoteId, setTrackedNoteId] = useState(noteId);
  const [editorDraft, setEditorDraft] = useState<EditorDraft | null>(null);
  const [editorSessionKey, setEditorSessionKey] = useState(0);
  const [editorPreview, setEditorPreview] = useState(false);
  const [discardModalOpen, setDiscardModalOpen] = useState(false);

  const bypassBlockerRef = useRef(false);
  const pendingActionRef = useRef<PendingDiscardAction | null>(null);
  const returnFocusRef = useRef<HTMLElement | null>(null);

  const captureReturnFocus = (): void => {
    const active = document.activeElement;
    if (
      active instanceof HTMLElement &&
      active !== document.body &&
      active !== document.documentElement
    ) {
      returnFocusRef.current = active;
    } else {
      returnFocusRef.current = null;
    }
  };

  const restoreFocusAfterExit = useCallback((preferReaderFallback = false) => {
    const prev = returnFocusRef.current;
    returnFocusRef.current = null;
    requestAnimationFrame(() => {
      if (
        !preferReaderFallback &&
        prev &&
        prev.isConnected &&
        prev !== document.body &&
        prev !== document.documentElement
      ) {
        prev.focus();
        return;
      }
      const fallback =
        document.querySelector<HTMLElement>('[data-testid="note-edit-action"]') ??
        document.querySelector<HTMLElement>('[data-testid="note-reader-title"]');
      if (fallback) {
        if (!fallback.hasAttribute('tabindex') && fallback.tagName !== 'BUTTON') {
          fallback.setAttribute('tabindex', '-1');
        }
        fallback.focus();
      }
    });
  }, []);

  // Synchronously dismiss a clean editor draft when navigating away (covers both `existing` and `new`).
  if (trackedPath !== pathname || trackedNoteId !== noteId) {
    setTrackedPath(pathname);
    setTrackedNoteId(noteId);
    if (editorDraft && !isDraftDirty(editorDraft)) {
      const sameExisting = editorDraft.mode === 'existing' && editorDraft.noteId === noteId;
      if (!sameExisting) {
        setEditorDraft(null);
        setEditorPreview(false);
        setDiscardModalOpen(false);
      }
    }
  }

  const openEditDraft = useCallback(
    (note: NoteDocument) => {
      if (!editorDraft) {
        captureReturnFocus();
      }
      const content = `# ${note.title}\n\n${note.markdown}`;
      const baseDraft = {
        mode: 'existing' as const,
        noteId: note.id,
        space: note.space,
        folderPath: note.folderPath,
        content,
        slug: note.slug,
        noteType: note.noteType ?? 'note',
        tags: [...note.tags],
        fields: { ...(note.fields ?? {}) },
        createdAt: note.createdAt,
        modifiedAt: note.modifiedAt,
        noteClass: note.noteClass ?? 'user',
      };
      onEnterEdit?.();
      setEditorPreview(false);
      setDiscardModalOpen(false);
      pendingActionRef.current = null;
      bypassBlockerRef.current = false;
      setEditorSessionKey((k) => k + 1);
      setEditorDraft({
        ...baseDraft,
        initialSnapshot: serializeDraftForDirty(baseDraft),
      });
    },
    [editorDraft, onEnterEdit],
  );

  const openNewDraft = useCallback(
    (opts: StartNewNoteOptions) => {
      if (!editorDraft) {
        captureReturnFocus();
      }
      const tree = port.getSpaceTree(opts.space);
      const settings = port.getSpaceSettings(opts.space);
      const defaultFolder = opts.folderPath || tree?.folders[0]?.path || 'notes';
      const hasStatusField = Boolean(settings?.fields.some((f) => f.key === 'status'));
      const seedContent = opts.title ? `# ${opts.title}\n\n` : '# ';
      const baseDraft = {
        mode: 'new' as const,
        space: opts.space,
        folderPath: defaultFolder,
        content: seedContent,
        slug: '',
        noteType: 'note',
        tags: [] as readonly string[],
        fields: (hasStatusField ? { status: 'draft' } : {}) as Readonly<
          Record<string, string | null>
        >,
        createdAt: new Date(port.nowMs()).toISOString(),
        noteClass: 'user',
      };
      onEnterEdit?.();
      setEditorPreview(false);
      setDiscardModalOpen(false);
      pendingActionRef.current = null;
      bypassBlockerRef.current = false;
      setEditorSessionKey((k) => k + 1);
      setEditorDraft({
        ...baseDraft,
        initialSnapshot: serializeDraftForDirty(baseDraft),
      });
    },
    [editorDraft, onEnterEdit, port],
  );

  const startEditNote = useCallback(
    (note: NoteDocument) => {
      if (isDraftDirty(editorDraft)) {
        pendingActionRef.current = { kind: 'edit', note };
        setDiscardModalOpen(true);
        return;
      }
      openEditDraft(note);
    },
    [editorDraft, openEditDraft],
  );

  const startNewNote = useCallback(
    (opts: StartNewNoteOptions) => {
      if (isDraftDirty(editorDraft)) {
        pendingActionRef.current = { kind: 'new', opts };
        setDiscardModalOpen(true);
        return;
      }
      openNewDraft(opts);
    },
    [editorDraft, openNewDraft],
  );

  const updateEditorDraft = useCallback((updater: (prev: EditorDraft) => EditorDraft) => {
    setEditorDraft((prev) => (prev ? updater(prev) : prev));
  }, []);

  const editorDirty = isDraftDirty(editorDraft);

  // Warn browser tab close/reload when there are unsaved draft edits.
  useEffect(() => {
    if (!editorDirty) {
      return;
    }
    const handleBeforeUnload = (event: BeforeUnloadEvent): void => {
      event.preventDefault();
      event.returnValue = '';
    };
    window.addEventListener('beforeunload', handleBeforeUnload);
    return () => {
      window.removeEventListener('beforeunload', handleBeforeUnload);
    };
  }, [editorDirty]);

  const isEditorDirtySync = useCallback(
    () => !bypassBlockerRef.current && isDraftDirty(editorDraft),
    [editorDraft],
  );
  const extracted = editorDraft ? extractDraftTitle(editorDraft.content) : null;
  const editorCanSave = Boolean(
    editorDraft && extracted?.title && (editorDraft.mode === 'new' || editorDirty),
  );

  const cancelEditing = useCallback(
    (_force?: boolean) => {
      void _force;
      bypassBlockerRef.current = true;
      pendingActionRef.current = null;
      setEditorDraft(null);
      setEditorPreview(false);
      setDiscardModalOpen(false);
      restoreFocusAfterExit();
    },
    [restoreFocusAfterExit],
  );

  const confirmDiscard = useCallback(() => {
    const action = pendingActionRef.current;
    pendingActionRef.current = null;
    if (action?.kind === 'new') {
      openNewDraft(action.opts);
      return;
    }
    if (action?.kind === 'edit') {
      openEditDraft(action.note);
      return;
    }
    cancelEditing(true);
  }, [cancelEditing, openEditDraft, openNewDraft]);

  const requestCancelEditing = useCallback(() => {
    if (isDraftDirty(editorDraft)) {
      pendingActionRef.current = { kind: 'close' };
      setDiscardModalOpen(true);
    } else {
      cancelEditing(true);
    }
  }, [cancelEditing, editorDraft]);

  const saveEditorDraft = useCallback((): NoteDocument | null => {
    if (!editorDraft) {
      return null;
    }
    const { title, body } = extractDraftTitle(editorDraft.content);
    if (!title) {
      return null;
    }
    const isNew = editorDraft.mode === 'new';
    const saved = port.saveNote({
      ...(editorDraft.noteId ? { id: editorDraft.noteId } : {}),
      space: editorDraft.space,
      folderPath: editorDraft.folderPath,
      title,
      ...(editorDraft.slug.trim() ? { slug: editorDraft.slug.trim() } : {}),
      noteType: editorDraft.noteType.trim() || 'note',
      markdown: body,
      tags: editorDraft.tags,
      fields: editorDraft.fields,
      createdAt: editorDraft.createdAt,
    });
    bypassBlockerRef.current = true;
    pendingActionRef.current = null;
    setEditorDraft(null);
    setEditorPreview(false);
    setDiscardModalOpen(false);
    toast.show({
      title: isNew ? t('editor.createdToastTitle') : t('editor.savedToastTitle'),
      description: saved.title,
      status: 'success',
    });
    const targetHref = noteRoute(saved.id, effectiveSlug(saved.slug, saved.title));
    Promise.resolve(navigate(targetHref)).catch(() => undefined);
    restoreFocusAfterExit(isNew);
    return saved;
  }, [editorDraft, navigate, port, restoreFocusAfterExit, t, toast]);

  const value = useMemo<NoteEditorContextValue>(
    () => ({
      editorDraft,
      editorSessionKey,
      editorPreview,
      setEditorPreview,
      editorDirty,
      isEditorDirtySync,
      editorCanSave,
      discardModalOpen,
      setDiscardModalOpen,
      startEditNote,
      startNewNote,
      updateEditorDraft,
      cancelEditing,
      confirmDiscard,
      requestCancelEditing,
      saveEditorDraft,
    }),
    [
      cancelEditing,
      confirmDiscard,
      discardModalOpen,
      editorCanSave,
      editorDirty,
      editorDraft,
      editorPreview,
      editorSessionKey,
      isEditorDirtySync,
      requestCancelEditing,
      saveEditorDraft,
      startEditNote,
      startNewNote,
      updateEditorDraft,
    ],
  );

  return <NoteEditorContext value={value}>{children}</NoteEditorContext>;
}
