import { lazy, Suspense, type ReactElement } from 'react';
import { Link, useLocation, useNavigate } from 'react-router';
import {
  AppShellAside,
  Breadcrumb,
  BreadcrumbLink,
  BreadcrumbPage,
  Button,
  IconButton,
  NavItem,
  NavList,
  Tooltip,
} from '@docouno/unica';
import { Maximize2, MessageCircle, MessagesSquare, PanelRightOpen, SquarePen } from 'lucide-react';
import { chatsRoute, spaceRoute } from '../../app/routePaths.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { SpaceSwitcher } from '../../shell/SpaceSwitcher.js';
import { useDataPort } from '../../data/ports.js';
import { isStandaloneWorkspaceViewMarkdown } from '../views/parseNotaBlock.js';
import { useChat } from './chatState.js';

export function ChatNavigation({
  onNavigateComplete,
}: {
  onNavigateComplete: () => void;
}): ReactElement {
  const { thread, threads, newThread } = useChat();
  const { space } = useWorkspace();
  const { t } = useI18n();
  const location = useLocation();
  const navigate = useNavigate();
  function select(id: string): void {
    const href = chatsRoute(space, id);
    // AppShell closes the narrow panel when the new path commits. Triggering
    // it early can close a panel the user has already opened again.
    if (location.pathname === href) {
      onNavigateComplete();
    }
    Promise.resolve(navigate(href)).catch(() => undefined);
  }
  return (
    <AppShellAside title={<SpaceSwitcher onNavigateComplete={onNavigateComplete} />}>
      <Button
        size="s"
        width="full"
        tone="neutral"
        variant="secondary"
        iconLeft={SquarePen}
        onClick={() => {
          newThread();
        }}
      >
        {t('chat.new')}
      </Button>
      {([false, true] as const).map((group) => {
        const list = threads.filter((item) => (item.id === 'team') === group);
        if (!list.length) {
          return null;
        }
        return (
          <NavList
            key={String(group)}
            label={t(group ? 'chat.group' : 'chat.recent')}
            value={thread.id}
            onActivate={select}
          >
            {list.map((item) => (
              <NavItem
                key={item.id}
                icon={group ? MessagesSquare : MessageCircle}
                value={item.id}
                label={
                  item.id !== thread.id && item.title === t('chat.new')
                    ? item.draft.trim().slice(0, 44) || item.files[0]?.name || item.title
                    : item.title
                }
              />
            ))}
          </NavList>
        );
      })}
    </AppShellAside>
  );
}

export function ChatBreadcrumb(): ReactElement {
  const { thread } = useChat();
  const { activeSpace } = useWorkspace();
  const { t } = useI18n();
  return (
    <Breadcrumb size="s" overflow="collapse" aria-label={t('shell.breadcrumbs.workspaceAria')}>
      <BreadcrumbLink asChild>
        <Link to={spaceRoute(activeSpace.slug)}>{activeSpace.name}</Link>
      </BreadcrumbLink>
      <BreadcrumbPage>{thread.title}</BreadcrumbPage>
    </Breadcrumb>
  );
}

export function ChatHeader(): ReactElement | null {
  const { thread, noteHref } = useChat();
  const { t } = useI18n();
  const navigate = useNavigate();
  const port = useDataPort();
  const { space } = useWorkspace();
  const id = [thread.note, ...thread.context].find((candidate) => {
    const note = candidate && port.getNote(candidate);
    return (
      note &&
      note.space === space &&
      !note.deleted &&
      !isStandaloneWorkspaceViewMarkdown(note.markdown)
    );
  });
  return id ? (
    <Tooltip label={t('chat.dock')}>
      <IconButton
        icon={PanelRightOpen}
        size="s"
        variant="ghost"
        aria-label={t('chat.dock')}
        data-testid="chat-dock"
        onClick={() => {
          Promise.resolve(navigate(noteHref(id))).catch(() => undefined);
        }}
      />
    </Tooltip>
  ) : null;
}

const Conversation = lazy(() =>
  import('./Conversation.js').then((m) => ({ default: m.Conversation })),
);

export function ChatInspector(): ReactElement {
  const { thread } = useChat();
  const { space } = useWorkspace();
  const { t } = useI18n();
  const navigate = useNavigate();
  return (
    <AppShellAside
      title={thread.title}
      bodyLayout="panes"
      actions={
        <Tooltip label={t('chat.expand')}>
          <IconButton
            icon={Maximize2}
            size="s"
            variant="ghost"
            aria-label={t('chat.expand')}
            data-testid="chat-expand"
            onClick={() => {
              Promise.resolve(navigate(chatsRoute(space, thread.id))).catch(() => undefined);
            }}
          />
        </Tooltip>
      }
    >
      <Suspense fallback={null}>
        <Conversation key={thread.id} compact />
      </Suspense>
    </AppShellAside>
  );
}
