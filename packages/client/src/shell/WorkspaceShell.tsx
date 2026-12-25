import {
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useState,
  type ReactElement,
  type SVGProps,
} from 'react';
import { Link, Outlet, useBlocker, useLocation, useSearchParams } from 'react-router';
import {
  AppShell,
  AppShellHeader,
  AppShellStage,
  Breadcrumb,
  BreadcrumbLink,
  BreadcrumbPage,
  Button,
  IconButton,
  Menu,
  MenuContent,
  MenuItem,
  MenuSeparator,
  MenuTrigger,
  Modal,
  ModalClose,
  ModalContent,
  ModalDescription,
  ModalFooter,
  ModalHeader,
  ModalTitle,
  ToastProvider,
  ToastViewport,
  Tooltip,
  TooltipProvider,
  useAdaptivePanelSize,
  useToast,
  type AppShellPanel,
} from '@docouno/unica';
import {
  Check,
  Copy,
  Eye,
  KeyRound,
  MessagesSquare,
  MoreVertical,
  Pencil,
  Pin,
  Plus,
  Star,
  Trash2,
  X,
} from 'lucide-react';
import {
  dashboardRoute,
  folderCrumbs,
  folderRoute,
  parseAppPath,
  settingsRoute,
  spaceRoute,
  workspaceManagementRoute,
  type SpaceManagementTab,
  type UserSettingsTab,
} from '../app/routePaths.js';
import { useDataPort } from '../data/ports.js';
import type { NoteDocument, SpaceSummary } from '../data/types.js';
import { AgentsStateProvider } from '../features/agents/AgentsStateProvider.js';
import { useNoteEditor } from '../features/editor/noteEditorContext.js';
import { NoteEditorProvider } from '../features/editor/NoteEditorProvider.js';
import { ChatProvider } from '../features/chat/ChatProvider.js';
import { readChatSource, useChat } from '../features/chat/chatState.js';
import {
  ChatInspector,
  ChatNavigation,
  ChatHeader,
  ChatBreadcrumb,
} from '../features/chat/ChatNavigation.js';
import { FeedProvider } from '../features/feed/feedState.js';
import { NoteInspector } from '../features/reader/NoteInspector.js';
import { useNoteView } from '../features/reader/noteViewContext.js';
import { NoteViewProvider } from '../features/reader/NoteViewContext.js';
import { RevisionSubbar } from '../features/reader/RevisionView.js';
import { SpotlightProvider } from '../features/spotlight/SpotlightProvider.js';
import { isStandaloneWorkspaceViewMarkdown } from '../features/views/parseNotaBlock.js';
import { useI18n, type TranslationKey } from '../i18n/index.js';
import { ExplorerAside } from './ExplorerAside.js';
import {
  WorkspaceContext,
  type ExplorerScope,
  type WorkspaceContextValue,
} from './WorkspaceContext.js';
import { WorkspaceLeftRail } from './WorkspaceLeftRail.js';
import { WorkspaceTopRail } from './WorkspaceTopRail.js';
import styles from './WorkspaceShell.module.css';

const EditorMeta = lazy(() =>
  import('../features/editor/EditorMeta.js').then((m) => ({ default: m.EditorMeta })),
);
const NoteEditorBody = lazy(() =>
  import('../features/editor/NoteEditorBody.js').then((m) => ({ default: m.NoteEditorBody })),
);
const FeedAside = lazy(() =>
  import('../features/feed/FeedAside.js').then((m) => ({ default: m.FeedAside })),
);
const AgentsExplorerAside = lazy(() =>
  import('../features/agents/AgentsExplorerAside.js').then((m) => ({
    default: m.AgentsExplorerAside,
  })),
);
const AgentsBreadcrumb = lazy(() =>
  import('../features/agents/AgentsShellChrome.js').then((m) => ({
    default: m.AgentsBreadcrumb,
  })),
);
const AgentsHeaderActions = lazy(() =>
  import('../features/agents/AgentsShellChrome.js').then((m) => ({
    default: m.AgentsHeaderActions,
  })),
);
const AgentsInspectorAside = lazy(() =>
  import('../features/agents/AgentsShellChrome.js').then((m) => ({
    default: m.AgentsInspectorAside,
  })),
);
const AbilityModals = lazy(() =>
  import('../features/agents/CatalogAddModal.js').then((m) => ({ default: m.AbilityModals })),
);

function FilledStar(props: SVGProps<SVGSVGElement>): ReactElement {
  return <Star {...props} fill="currentColor" />;
}

const USER_SETTINGS_LABEL_KEYS: Record<UserSettingsTab, TranslationKey> = {
  appearance: 'settings.tabs.appearance',
  keyboard: 'settings.tabs.keyboard',
  profile: 'settings.tabs.profile',
  account: 'settings.tabs.account',
  providers: 'settings.tabs.providers',
  telemetry: 'settings.tabs.telemetry',
  about: 'settings.tabs.about',
};

const SPACE_MANAGEMENT_LABEL_KEYS: Record<SpaceManagementTab, TranslationKey> = {
  general: 'management.tabs.general',
  members: 'management.tabs.members',
  projects: 'management.tabs.projects',
  fields: 'management.tabs.fields',
  'import-export': 'management.tabs.importExport',
};

function isElementOpenOverlay(el: Element): boolean {
  if (el.closest('[hidden], [inert], [aria-hidden="true"]')) {
    return false;
  }
  const dialog = el.closest('dialog');
  if (dialog && !dialog.hasAttribute('open')) {
    return false;
  }
  const popover = el.closest('[popover]');
  if (popover) {
    try {
      return popover.matches(':popover-open');
    } catch {
      return false;
    }
  }
  return true;
}

function isOpenModalPresent(): boolean {
  const nodes = document.querySelectorAll('dialog[open], [role="dialog"], [role="alertdialog"]');
  for (const node of nodes) {
    if (isElementOpenOverlay(node)) {
      return true;
    }
  }
  return false;
}

function WorkspaceStage({
  activeSpace,
  parsed,
  resolvedNote,
  noteFavorited,
  pathname,
  navRevision,
  onNavigateComplete,
}: {
  readonly activeSpace: SpaceSummary;
  readonly parsed: ReturnType<typeof parseAppPath>;
  readonly resolvedNote: NoteDocument | null;
  readonly noteFavorited: boolean;
  readonly pathname: string;
  readonly navRevision: number;
  readonly onNavigateComplete: () => void;
}): ReactElement {
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();
  const [isNarrowHeader, setIsNarrowHeader] = useState<boolean>(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 640px)').matches
      : false,
  );
  const [isTinyHeader, setIsTinyHeader] = useState<boolean>(() =>
    typeof window !== 'undefined' && typeof window.matchMedia === 'function'
      ? window.matchMedia('(max-width: 440px)').matches
      : false,
  );

  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') {
      return;
    }
    const narrowMq = window.matchMedia('(max-width: 640px)');
    const tinyMq = window.matchMedia('(max-width: 440px)');
    const sync = (): void => {
      setIsNarrowHeader(narrowMq.matches);
      setIsTinyHeader(tinyMq.matches);
    };
    sync();
    narrowMq.addEventListener('change', sync);
    tinyMq.addEventListener('change', sync);
    return () => {
      narrowMq.removeEventListener('change', sync);
      tinyMq.removeEventListener('change', sync);
    };
  }, []);

  const { selectedRevision, trashModalOpen, setTrashModalOpen } = useNoteView();
  const {
    editorDraft,
    editorPreview,
    setEditorPreview,
    editorDirty,
    isEditorDirtySync,
    editorCanSave,
    discardModalOpen,
    setDiscardModalOpen,
    startEditNote,
    startNewNote,
    cancelEditing,
    confirmDiscard,
    requestCancelEditing,
    saveEditorDraft,
  } = useNoteEditor();

  const blocker = useBlocker(
    ({ currentLocation, nextLocation }) =>
      isEditorDirtySync() && currentLocation.pathname !== nextLocation.pathname,
  );

  // Global keyboard shortcuts: `e` edits active live note, `c` creates a new note.
  // Uses event.code for layout independence and skips when any modal is open or on memory notes.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent): void => {
      if (
        event.defaultPrevented ||
        event.metaKey ||
        event.ctrlKey ||
        event.altKey ||
        editorDraft ||
        isOpenModalPresent()
      ) {
        return;
      }
      const target = event.target as HTMLElement | null;
      if (
        target &&
        (target.tagName === 'INPUT' ||
          target.tagName === 'TEXTAREA' ||
          target.tagName === 'SELECT' ||
          target.isContentEditable)
      ) {
        return;
      }
      if (
        event.code === 'KeyE' &&
        parsed.kind === 'note' &&
        resolvedNote &&
        !resolvedNote.deleted &&
        !selectedRevision
      ) {
        event.preventDefault();
        startEditNote(resolvedNote);
      } else if (
        event.code === 'KeyC' &&
        parsed.kind !== 'settings' &&
        parsed.kind !== 'management' &&
        parsed.kind !== 'agents' &&
        parsed.kind !== 'memory' &&
        parsed.kind !== 'chats'
      ) {
        event.preventDefault();
        startNewNote({
          space: activeSpace.slug,
          ...(parsed.kind === 'files' && parsed.path ? { folderPath: parsed.path } : {}),
        });
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [
    activeSpace.slug,
    editorDraft,
    parsed,
    resolvedNote,
    selectedRevision,
    startEditNote,
    startNewNote,
  ]);

  const [navigationCollapsed, setNavigationCollapsed] = useState(false);
  const [inspectorCollapsed, setInspectorCollapsed] = useState(false);
  const [compactPanel, setCompactPanel] = useState<AppShellPanel | null>(null);

  const [query, setQuery] = useSearchParams();
  const chatOpen = parsed.kind === 'note' && query.has('chat') && !selectedRevision;
  const { thread } = useChat();
  const location = useLocation();
  const chatKey = chatOpen ? location.key : null;
  useEffect(() => {
    if (!chatOpen || location.state !== readChatSource || !location.hash) {
      return;
    }
    const frame = requestAnimationFrame(() => {
      document.getElementById(location.hash.slice(1))?.scrollIntoView({ block: 'center' });
    });
    return () => cancelAnimationFrame(frame);
  }, [chatOpen, location]);
  const [openedChat, setOpenedChat] = useState<string | null>(null);
  if (chatKey !== openedChat) {
    setOpenedChat(chatKey);
    if (chatKey) {
      setInspectorCollapsed(false);
      // A source link reveals the document. An explicit dock action opens its chat.
      setCompactPanel(location.state === readChatSource ? null : 'inspector');
    } else if (compactPanel === 'inspector') {
      setCompactPanel(null);
    }
  }
  const navPanel = useAdaptivePanelSize({
    id: 'notarium:navigation',
    defaultSize: 248,
    min: 180,
    max: 420,
  });
  const inspectorPanel = useAdaptivePanelSize({
    id: 'notarium:inspector',
    defaultSize: 296,
    min: 220,
    max: 480,
  });

  const isFeedRoute = parsed.kind === 'feed';
  const isAgentsOrMemory = parsed.kind === 'agents' || parsed.kind === 'memory';
  const isLiveNoteRoute = Boolean(parsed.kind === 'note' && resolvedNote && !resolvedNote.deleted);
  const isWorkspaceViewNote = Boolean(
    isLiveNoteRoute &&
    resolvedNote &&
    !selectedRevision &&
    isStandaloneWorkspaceViewMarkdown(resolvedNote.markdown),
  );

  const copyText = useCallback(
    (value: string, toastTitle: string): void => {
      const clipboard = navigator.clipboard;
      if (clipboard) {
        clipboard.writeText(value).catch(() => {});
      }
      toast.show({
        title: toastTitle,
        description: value,
        status: 'info',
      });
    },
    [toast],
  );

  const renderNoteKebabMenu = useCallback(
    (note: NoteDocument): ReactElement => (
      <Menu>
        <MenuTrigger asChild>
          <IconButton
            size="s"
            variant="ghost"
            icon={MoreVertical}
            aria-label={t('shell.header.moreActions')}
            data-testid="note-more-actions"
          />
        </MenuTrigger>
        <MenuContent align="end">
          <MenuItem
            icon={Copy}
            onClick={() => {
              const href = typeof window !== 'undefined' ? window.location.href : pathname;
              copyText(href, t('shell.header.copiedLinkToast'));
            }}
          >
            {t('shell.header.copyLink')}
          </MenuItem>
          <MenuItem
            icon={KeyRound}
            onClick={() => copyText(note.id, t('shell.header.copiedIdToast'))}
          >
            {t('shell.header.copyNoteId')}
          </MenuItem>
          <MenuItem
            icon={Pin}
            onClick={() => {
              const pinned = port.toggleNoteAgentPin(note.id);
              toast.show({
                title: pinned
                  ? t('shell.header.pinnedAgentToast')
                  : t('shell.header.unpinnedAgentToast'),
                description: note.title,
                status: 'success',
              });
            }}
            data-testid="note-pin-agent-action"
          >
            {note.pinnedToAgent ? t('shell.header.unpinAgent') : t('shell.header.pinAgent')}
          </MenuItem>
          <MenuSeparator />
          <MenuItem
            icon={Trash2}
            tone="danger"
            onClick={() => {
              setTrashModalOpen(true);
            }}
            data-testid="note-move-to-trash-action"
          >
            {t('shell.header.moveToTrash')}
          </MenuItem>
        </MenuContent>
      </Menu>
    ),
    [copyText, pathname, port, setTrashModalOpen, t, toast],
  );

  const headerBreadcrumb = useMemo(() => {
    if (editorDraft?.mode === 'new') {
      return (
        <Breadcrumb size="s" overflow="collapse" aria-label={t('shell.breadcrumbs.noteAria')}>
          <BreadcrumbLink asChild>
            <Link to={spaceRoute(activeSpace.slug)}>{activeSpace.name}</Link>
          </BreadcrumbLink>
          <BreadcrumbPage>{t('editor.newNoteTitle')}</BreadcrumbPage>
        </Breadcrumb>
      );
    }
    if (parsed.kind === 'agents' || parsed.kind === 'memory') {
      return (
        <Suspense fallback={null}>
          <AgentsBreadcrumb parsed={parsed} />
        </Suspense>
      );
    }
    if (parsed.kind === 'chats') {
      return <ChatBreadcrumb />;
    }
    const spaceHref = spaceRoute(activeSpace.slug);
    if (parsed.kind === 'home') {
      return (
        <Breadcrumb size="s" overflow="collapse" aria-label={t('shell.breadcrumbs.workspaceAria')}>
          <BreadcrumbPage>{activeSpace.name}</BreadcrumbPage>
        </Breadcrumb>
      );
    }
    if (parsed.kind === 'dashboard') {
      const label =
        parsed.view === 'projects'
          ? t('shell.breadcrumbs.projects')
          : t('shell.breadcrumbs.health');
      return (
        <Breadcrumb size="s" overflow="collapse" aria-label={t('shell.breadcrumbs.workspaceAria')}>
          <BreadcrumbLink asChild>
            <Link to={spaceHref}>{activeSpace.name}</Link>
          </BreadcrumbLink>
          <BreadcrumbPage>{label}</BreadcrumbPage>
        </Breadcrumb>
      );
    }
    if (parsed.kind === 'files') {
      const crumbs = folderCrumbs(parsed.path);
      return (
        <Breadcrumb size="s" overflow="collapse" aria-label={t('shell.breadcrumbs.folderAria')}>
          <BreadcrumbLink asChild>
            <Link to={spaceHref}>{activeSpace.name}</Link>
          </BreadcrumbLink>
          {crumbs.length === 0 ? (
            <BreadcrumbPage>{t('shell.breadcrumbs.files')}</BreadcrumbPage>
          ) : (
            crumbs.map((crumb, index) =>
              index === crumbs.length - 1 ? (
                <BreadcrumbPage key={crumb.path}>{crumb.name}</BreadcrumbPage>
              ) : (
                <BreadcrumbLink key={crumb.path} asChild>
                  <Link to={folderRoute(activeSpace.slug, crumb.path)}>{crumb.name}</Link>
                </BreadcrumbLink>
              ),
            )
          )}
        </Breadcrumb>
      );
    }
    if (parsed.kind === 'note' && resolvedNote) {
      const crumbs = folderCrumbs(resolvedNote.folderPath);
      const parentCrumbs = resolvedNote.isFolderPage ? crumbs.slice(0, -1) : crumbs;
      return (
        <Breadcrumb size="s" overflow="collapse" aria-label={t('shell.breadcrumbs.noteAria')}>
          <BreadcrumbLink asChild>
            <Link to={spaceHref}>{activeSpace.name}</Link>
          </BreadcrumbLink>
          {parentCrumbs.map((crumb) => (
            <BreadcrumbLink key={crumb.path} asChild>
              <Link to={folderRoute(activeSpace.slug, crumb.path)}>{crumb.name}</Link>
            </BreadcrumbLink>
          ))}
          <BreadcrumbPage>{resolvedNote.title}</BreadcrumbPage>
        </Breadcrumb>
      );
    }
    if (parsed.kind === 'settings') {
      return (
        <Breadcrumb size="s" overflow="collapse" aria-label={t('shell.breadcrumbs.settingsAria')}>
          <BreadcrumbLink asChild>
            <Link to={settingsRoute('appearance')}>{t('shell.breadcrumbs.settings')}</Link>
          </BreadcrumbLink>
          <BreadcrumbPage>{t(USER_SETTINGS_LABEL_KEYS[parsed.tab])}</BreadcrumbPage>
        </Breadcrumb>
      );
    }
    if (parsed.kind === 'management') {
      const defaultTab = activeSpace.personal ? 'projects' : 'general';
      return (
        <Breadcrumb size="s" overflow="collapse" aria-label={t('shell.breadcrumbs.managementAria')}>
          <BreadcrumbLink asChild>
            <Link to={spaceHref}>{activeSpace.name}</Link>
          </BreadcrumbLink>
          <BreadcrumbLink asChild>
            <Link to={workspaceManagementRoute(activeSpace.slug, defaultTab)}>
              {t('shell.breadcrumbs.management')}
            </Link>
          </BreadcrumbLink>
          <BreadcrumbPage>{t(SPACE_MANAGEMENT_LABEL_KEYS[parsed.tab])}</BreadcrumbPage>
        </Breadcrumb>
      );
    }
    const sectionLabels: Record<string, string> = {
      feed: t('shell.breadcrumbs.files'),
      favorites: t('shell.breadcrumbs.favorites'),
      graph: t('shell.breadcrumbs.graph'),
      trash: t('shell.breadcrumbs.trash'),
      agents: t('shell.breadcrumbs.agents'),
      unknown: t('shell.breadcrumbs.notFound'),
    };
    return (
      <Breadcrumb size="s" overflow="collapse" aria-label={t('shell.breadcrumbs.workspaceAria')}>
        <BreadcrumbLink asChild>
          <Link to={dashboardRoute(activeSpace.slug, 'activity')}>{activeSpace.name}</Link>
        </BreadcrumbLink>
        <BreadcrumbPage>
          {sectionLabels[parsed.kind] ?? t('shell.breadcrumbs.workspace')}
        </BreadcrumbPage>
      </Breadcrumb>
    );
  }, [
    activeSpace.name,
    activeSpace.personal,
    activeSpace.slug,
    editorDraft?.mode,
    parsed,
    resolvedNote,
    t,
  ]);

  const headerActions = useMemo(() => {
    if (editorDraft) {
      const cancelLabel = t('editor.cancelAction');
      const previewLabel = editorPreview ? t('editor.editAction') : t('editor.previewAction');
      const saveLabel = t('editor.saveAction');
      return (
        <div className={styles.editorHeaderActions}>
          {isNarrowHeader ? (
            <Tooltip label={cancelLabel}>
              <IconButton
                size="s"
                variant="ghost"
                tone={editorDirty ? 'danger' : 'neutral'}
                icon={X}
                aria-label={cancelLabel}
                onClick={requestCancelEditing}
                data-testid="editor-cancel-action"
              />
            </Tooltip>
          ) : (
            <Button
              size="s"
              variant="ghost"
              tone={editorDirty ? 'danger' : 'neutral'}
              iconLeft={X}
              onClick={requestCancelEditing}
              data-testid="editor-cancel-action"
            >
              {cancelLabel}
            </Button>
          )}
          {isNarrowHeader ? (
            <Tooltip label={previewLabel}>
              <IconButton
                size="s"
                variant="ghost"
                tone="neutral"
                icon={editorPreview ? Pencil : Eye}
                aria-label={previewLabel}
                onClick={() => setEditorPreview(!editorPreview)}
                data-testid="editor-preview-toggle"
              />
            </Tooltip>
          ) : (
            <Button
              size="s"
              variant="ghost"
              tone="neutral"
              iconLeft={editorPreview ? Pencil : Eye}
              onClick={() => setEditorPreview(!editorPreview)}
              data-testid="editor-preview-toggle"
            >
              {previewLabel}
            </Button>
          )}
          {isTinyHeader ? (
            <Tooltip label={saveLabel}>
              <IconButton
                size="s"
                variant="primary"
                tone="accent"
                icon={Check}
                aria-label={saveLabel}
                disabled={!editorCanSave}
                onClick={() => {
                  saveEditorDraft();
                }}
                data-testid="editor-save-action"
              />
            </Tooltip>
          ) : (
            <Button
              size="s"
              variant="primary"
              tone="accent"
              iconLeft={Check}
              disabled={!editorCanSave}
              onClick={() => {
                saveEditorDraft();
              }}
              data-testid="editor-save-action"
            >
              {saveLabel}
            </Button>
          )}
          {editorDraft.mode === 'existing' && resolvedNote && !resolvedNote.deleted
            ? renderNoteKebabMenu(resolvedNote)
            : null}
        </div>
      );
    }
    if (parsed.kind === 'chats') {
      return <ChatHeader />;
    }
    if (parsed.kind === 'settings' || parsed.kind === 'management') {
      return null;
    }
    if (parsed.kind === 'agents' || parsed.kind === 'memory') {
      if (
        parsed.kind === 'agents' &&
        (parsed.sub.section !== 'abilities' || parsed.sub.mode === 'list')
      ) {
        return null;
      }
      return (
        <Suspense fallback={null}>
          <AgentsHeaderActions parsed={parsed} className={styles.headerActions} />
        </Suspense>
      );
    }
    if (parsed.kind === 'note' && resolvedNote) {
      if (resolvedNote.deleted || selectedRevision) {
        return null;
      }
      const chatLabel = t(chatOpen ? 'chat.details' : 'chat.ask');
      const favLabel = noteFavorited
        ? t('shell.header.removeFavorite')
        : t('shell.header.addFavorite');

      return (
        <div className={styles.headerActions}>
          {!isWorkspaceViewNote && (
            <Tooltip label={chatLabel}>
              <IconButton
                size="s"
                icon={MessagesSquare}
                variant="ghost"
                tone={chatOpen ? 'accent' : 'neutral'}
                aria-label={chatLabel}
                pressed={chatOpen}
                data-testid="note-chat"
                onClick={() => {
                  const next = new URLSearchParams(query);
                  if (chatOpen) {
                    next.delete('chat');
                  } else {
                    next.set('chat', thread.id);
                  }
                  setQuery(next);
                }}
              />
            </Tooltip>
          )}
          <Tooltip label={favLabel}>
            <IconButton
              size="s"
              variant="ghost"
              tone="neutral"
              icon={noteFavorited ? FilledStar : Star}
              className={noteFavorited ? styles.favoriteActive : undefined}
              aria-label={favLabel}
              data-favorited={noteFavorited || undefined}
              onClick={() => {
                const added = port.toggleFavorite(resolvedNote.space, resolvedNote.id);
                toast.show({
                  title: added
                    ? t('shell.header.addedFavoriteToast')
                    : t('shell.header.removedFavoriteToast'),
                  description: resolvedNote.title,
                  status: 'info',
                });
              }}
              data-testid="note-favorite-toggle"
            />
          </Tooltip>

          <Button
            size="s"
            variant="ghost"
            tone="neutral"
            iconLeft={Pencil}
            onClick={() => startEditNote(resolvedNote)}
            data-testid="note-edit-action"
          >
            {t('shell.header.editNote')}
          </Button>

          {renderNoteKebabMenu(resolvedNote)}
        </div>
      );
    }
    return (
      <div className={styles.headerActions}>
        <Button
          size="s"
          variant="ghost"
          tone="neutral"
          iconLeft={Plus}
          onClick={() =>
            startNewNote({
              space: activeSpace.slug,
              ...(parsed.kind === 'files' && parsed.path ? { folderPath: parsed.path } : {}),
            })
          }
          data-testid="header-new-note"
        >
          {t('common.actions.new')}
        </Button>
      </div>
    );
  }, [
    activeSpace.slug,
    chatOpen,
    isWorkspaceViewNote,
    query,
    setQuery,
    thread.id,
    editorCanSave,
    editorDirty,
    editorDraft,
    editorPreview,
    isNarrowHeader,
    isTinyHeader,
    noteFavorited,
    parsed,
    port,
    renderNoteKebabMenu,
    requestCancelEditing,
    resolvedNote,
    saveEditorDraft,
    selectedRevision,
    setEditorPreview,
    startEditNote,
    startNewNote,
    t,
    toast,
  ]);

  const navigationAside = useMemo(() => {
    if (parsed.kind === 'settings' || parsed.kind === 'management') {
      return undefined;
    }
    if (isAgentsOrMemory) {
      return (
        <Suspense fallback={null}>
          <AgentsExplorerAside onNavigateComplete={onNavigateComplete} />
        </Suspense>
      );
    }
    if (parsed.kind === 'chats') {
      return <ChatNavigation onNavigateComplete={onNavigateComplete} />;
    }
    return <ExplorerAside onNavigateComplete={onNavigateComplete} />;
  }, [isAgentsOrMemory, onNavigateComplete, parsed.kind]);

  const inspectorAside = useMemo(() => {
    if (editorDraft) {
      return (
        <Suspense fallback={null}>
          <EditorMeta />
        </Suspense>
      );
    }
    if (parsed.kind === 'agents' || parsed.kind === 'memory') {
      return (
        <Suspense fallback={null}>
          <AgentsInspectorAside parsed={parsed} />
        </Suspense>
      );
    }
    if (isFeedRoute) {
      return (
        <Suspense fallback={null}>
          <FeedAside />
        </Suspense>
      );
    }
    if (isLiveNoteRoute && resolvedNote && !isWorkspaceViewNote) {
      if (chatOpen) {
        return <ChatInspector />;
      }
      return <NoteInspector noteId={resolvedNote.id} />;
    }
    return undefined;
  }, [
    chatOpen,
    editorDraft,
    isFeedRoute,
    isLiveNoteRoute,
    isWorkspaceViewNote,
    parsed,
    resolvedNote,
  ]);

  const stageSubbar = useMemo(() => {
    if (isLiveNoteRoute && resolvedNote && selectedRevision) {
      return <RevisionSubbar note={resolvedNote} />;
    }
    return undefined;
  }, [isLiveNoteRoute, resolvedNote, selectedRevision]);

  return (
    <AppShell
      scrollMode="contained"
      className={styles.shell}
      topRail={<WorkspaceTopRail />}
      leftRail={<WorkspaceLeftRail />}
    >
      <AppShellStage
        canvasLabel={t('shell.header.canvasLabel', { space: activeSpace.name })}
        navigationKey={`${pathname}:${navRevision}`}
        navigationCollapsed={navigationCollapsed}
        onNavigationCollapsedChange={setNavigationCollapsed}
        navigationResizable
        navigationWidth={navPanel.size}
        defaultNavigationWidth={248}
        navigationMinWidth={180}
        navigationMaxWidth={420}
        onNavigationWidthChange={navPanel.onResize}
        onNavigationResizeEnd={navPanel.onResizeEnd}
        inspectorCollapsed={inspectorCollapsed}
        onInspectorCollapsedChange={setInspectorCollapsed}
        inspectorResizable
        inspectorWidth={inspectorPanel.size}
        defaultInspectorWidth={296}
        inspectorMinWidth={220}
        inspectorMaxWidth={480}
        onInspectorWidthChange={inspectorPanel.onResize}
        onInspectorResizeEnd={inspectorPanel.onResizeEnd}
        floatingHeader={parsed.kind !== 'chats'}
        compactPanel={compactPanel === 'inspector' && !inspectorAside ? null : compactPanel}
        onCompactPanelChange={(panel) => {
          setCompactPanel(panel);
          if (panel === 'inspector' && chatOpen && location.state === readChatSource) {
            // Back from the next source should return to the reopened conversation.
            setQuery(query, { replace: true, state: null });
          }
        }}
        navigation={navigationAside}
        inspector={inspectorAside}
        header={
          <AppShellHeader actions={headerActions}>
            <div className={styles.headerBreadcrumbSlot}>{headerBreadcrumb}</div>
          </AppShellHeader>
        }
        subbar={stageSubbar}
      >
        {editorDraft ? (
          <Suspense fallback={null}>
            <NoteEditorBody />
          </Suspense>
        ) : (
          <Outlet />
        )}
      </AppShellStage>

      <Modal
        open={discardModalOpen || blocker.state === 'blocked'}
        onOpenChange={(open) => {
          if (!open) {
            setDiscardModalOpen(false);
            if (blocker.state === 'blocked') {
              blocker.reset();
            }
          }
        }}
      >
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('editor.discardTitle')}</ModalTitle>
            <ModalDescription>{t('editor.discardBody')}</ModalDescription>
          </ModalHeader>
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="ghost" data-testid="editor-discard-keep">
                {t('editor.discardKeep')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="primary"
              tone="danger"
              onClick={() => {
                if (blocker.state === 'blocked') {
                  cancelEditing(true);
                  blocker.proceed();
                } else {
                  confirmDiscard();
                }
              }}
              data-testid="editor-discard-confirm"
            >
              {t('editor.discardConfirm')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
      {resolvedNote && !resolvedNote.deleted && (
        <Modal open={trashModalOpen} onOpenChange={setTrashModalOpen}>
          <ModalContent role="alertdialog" width="s">
            <ModalHeader>
              <ModalTitle>{t('reader.note.trashConfirmTitle')}</ModalTitle>
              <ModalDescription>
                {t('reader.note.trashConfirmBody', { title: resolvedNote.title })}
              </ModalDescription>
            </ModalHeader>
            <ModalFooter>
              <ModalClose asChild>
                <Button size="s" variant="secondary">
                  {t('common.actions.cancel')}
                </Button>
              </ModalClose>
              <Button
                size="s"
                variant="primary"
                tone="danger"
                onClick={() => {
                  const title = resolvedNote.title;
                  const trashed = port.trashNote(resolvedNote.id);
                  setTrashModalOpen(false);
                  if (editorDraft) {
                    cancelEditing(true);
                  }
                  if (trashed) {
                    toast.show({
                      title: t('reader.note.movedToTrashToast'),
                      description: title,
                      status: 'info',
                    });
                  }
                }}
                data-testid="note-trash-confirm"
              >
                {t('reader.note.trashConfirmButton')}
              </Button>
            </ModalFooter>
          </ModalContent>
        </Modal>
      )}
    </AppShell>
  );
}

function NoteEditorBridge({
  pathname,
  noteId,
  children,
}: {
  readonly pathname: string;
  readonly noteId: string | null;
  readonly children: ReactElement | ReactElement[];
}): ReactElement {
  const { selectRevision } = useNoteView();
  const clearRevision = useCallback(() => selectRevision(null), [selectRevision]);
  return (
    <NoteEditorProvider pathname={pathname} noteId={noteId} onEnterEdit={clearRevision}>
      {children}
    </NoteEditorProvider>
  );
}

// Keep the user's open folders when the navigation panel is replaced or closed.
// A new destination can reveal its own path without closing sibling branches.
function useExplorerExpansion(space: string, pathname: string, folderPath: string | undefined) {
  const port = useDataPort();
  const [bySpace, setBySpace] = useState<ReadonlyMap<string, readonly string[]>>(() => new Map());
  const [previous, setPrevious] = useState<{
    space: string;
    pathname: string;
    folderPath: string | undefined;
  }>();
  let expanded = bySpace.get(space);
  if (
    !expanded ||
    previous?.space !== space ||
    previous.pathname !== pathname ||
    previous.folderPath !== folderPath
  ) {
    setPrevious({ space, pathname, folderPath });
    const folders = port.getSpaceTree(space)?.folders ?? [];
    const keys = new Set(
      expanded ??
        folders
          .filter((folder) => !folder.parentPath)
          .slice(0, 4)
          .map((folder) => 'folder:' + folder.id),
    );
    if (folderPath) {
      for (const folder of folders) {
        if (folder.path === folderPath || folderPath.startsWith(folder.path + '/')) {
          keys.add('folder:' + folder.id);
        }
      }
    }
    if (!expanded || keys.size !== expanded.length) {
      expanded = [...keys];
      setBySpace(new Map(bySpace).set(space, expanded));
    }
  }
  const setExpanded = useCallback(
    (keys: readonly string[]) => {
      setBySpace((current) => new Map(current).set(space, keys));
    },
    [space],
  );
  return [expanded, setExpanded] as const;
}

function WorkspaceShellInner({ platform }: { readonly platform: string }): ReactElement {
  const port = useDataPort();
  const location = useLocation();
  const [dataVersion, setDataVersion] = useState(0);

  useEffect(() => port.subscribe(() => setDataVersion((v) => v + 1)), [port]);

  const spaces = useMemo(() => {
    void dataVersion;
    return port.listSpaces();
  }, [dataVersion, port]);
  const fallbackSpace = spaces[0];

  const [lastSpaceSlug, setLastSpaceSlug] = useState<string>(fallbackSpace?.slug ?? 'engineering');
  const [explorerScope, setExplorerScope] = useState<ExplorerScope>('files');
  const [navRevision, setNavRevision] = useState(0);

  const parsed = parseAppPath(location.pathname);

  const resolvedNote = useMemo(() => {
    void dataVersion;
    return parsed.kind === 'note' ? port.getNote(parsed.id) : null;
  }, [dataVersion, parsed, port]);

  const resolvedFolder = useMemo(() => {
    void dataVersion;
    return parsed.kind === 'folder-id' ? port.getFolderById(parsed.id) : null;
  }, [dataVersion, parsed, port]);

  const explicitSpaceSlug =
    'space' in parsed && port.getSpace(parsed.space)
      ? parsed.space
      : resolvedNote && port.getSpace(resolvedNote.space)
        ? resolvedNote.space
        : resolvedFolder && port.getSpace(resolvedFolder.space)
          ? resolvedFolder.space
          : null;

  if (explicitSpaceSlug && explicitSpaceSlug !== lastSpaceSlug) {
    setLastSpaceSlug(explicitSpaceSlug);
  }

  const derivedSpaceSlug = explicitSpaceSlug ?? lastSpaceSlug;

  const activeSpace = port.getSpace(derivedSpaceSlug) ?? fallbackSpace;
  if (!activeSpace) {
    throw new Error('WorkspaceDataPort returned no spaces.');
  }

  const handleNavigateComplete = useCallback(() => {
    setNavRevision((n) => n + 1);
  }, []);

  const favoriteIds = useMemo(() => {
    void dataVersion;
    return port.getFavoriteIds(activeSpace.slug);
  }, [activeSpace.slug, dataVersion, port]);

  const noteFavorited = resolvedNote ? favoriteIds.has(resolvedNote.id) : false;
  const isFeedRoute = parsed.kind === 'feed';
  const isAgentsOrMemory = parsed.kind === 'agents' || parsed.kind === 'memory';
  const activeNoteId =
    parsed.kind === 'note' && resolvedNote && !resolvedNote.deleted ? resolvedNote.id : null;

  const [expandedFolders, setExpandedFolders] = useExplorerExpansion(
    activeSpace.slug,
    location.pathname,
    parsed.kind === 'files'
      ? parsed.path
      : (resolvedNote?.folderPath ?? resolvedFolder?.folder.path),
  );
  const workspaceValue = useMemo<WorkspaceContextValue>(
    () => ({
      space: activeSpace.slug,
      activeSpace,
      spaces,
      explorerScope,
      setExplorerScope,
      expandedFolders,
      setExpandedFolders,
      dataVersion,
      platform,
    }),
    [
      activeSpace,
      dataVersion,
      explorerScope,
      expandedFolders,
      setExpandedFolders,
      platform,
      spaces,
    ],
  );

  return (
    <WorkspaceContext value={workspaceValue}>
      <SpotlightProvider space={activeSpace.slug} dataVersion={dataVersion}>
        <ChatProvider>
          <AgentsStateProvider>
            <FeedProvider enabled={isFeedRoute}>
              <NoteViewProvider noteId={activeNoteId}>
                <NoteEditorBridge pathname={location.pathname} noteId={activeNoteId}>
                  <WorkspaceStage
                    activeSpace={activeSpace}
                    parsed={parsed}
                    resolvedNote={resolvedNote}
                    noteFavorited={noteFavorited}
                    pathname={location.pathname}
                    navRevision={navRevision}
                    onNavigateComplete={handleNavigateComplete}
                  />
                  {isAgentsOrMemory ? (
                    <Suspense fallback={null}>
                      <AbilityModals />
                    </Suspense>
                  ) : (
                    <></>
                  )}
                </NoteEditorBridge>
              </NoteViewProvider>
            </FeedProvider>
          </AgentsStateProvider>
        </ChatProvider>
      </SpotlightProvider>
    </WorkspaceContext>
  );
}

export function WorkspaceShell({ platform }: { readonly platform: string }): ReactElement {
  return (
    <TooltipProvider>
      <ToastProvider>
        <WorkspaceShellInner platform={platform} />
        <ToastViewport placement="bottom-end" />
      </ToastProvider>
    </TooltipProvider>
  );
}
