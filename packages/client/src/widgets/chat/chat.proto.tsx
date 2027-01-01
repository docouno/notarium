import {
  Card,
  CardFooter,
  Tooltip,
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
  IconButton,
  List,
  ListItem,
  Spinner,
  StatusDot,
  Text,
  Timeline,
  TimelineItem,
  VisuallyHidden,
} from '@docouno/unica';
import {
  CaretRightIcon,
  ArrowUpIcon,
  StopIcon,
  FilesIcon,
  ListChecksIcon,
  JumpIcon,
  UploadSimpleIcon,
  CheckIcon,
} from './chat-icons.js';
import { useRef, useState } from 'react';
import type { ReactElement, ReactNode, Ref, RefObject, UIEventHandler } from 'react';
import './conversation.css';

export function ChatTranscript({
  children,
  ref,
  onScroll,
  onInspect,
  group = false,
  label = 'Messages',
}: {
  children: ReactNode;
  ref?: Ref<HTMLOListElement>;
  group?: boolean;
  label?: string;
  onScroll?: UIEventHandler<HTMLOListElement>;
  onInspect?: (atEnd: boolean) => void;
}): ReactElement {
  return (
    <ol
      onScroll={onScroll}
      onClickCapture={(event) => {
        if (event.target instanceof Element && event.target.closest('.chat-disclosure')) {
          const list = event.currentTarget;
          // Focusing the final trigger can align it with the bottom of the viewport,
          // leaving only the trailing padding below the fold.
          const below = list.scrollHeight - list.clientHeight - list.scrollTop;
          onInspect?.(
            !!list.lastElementChild?.contains(event.target) &&
              below <= parseFloat(getComputedStyle(list).paddingBlockEnd) + 1,
          );
        }
      }}
      ref={ref}
      data-group={group || undefined}
      className="chat-transcript unica-scrollbar"
      aria-label={label}
    >
      {children}
    </ol>
  );
}

export function ChatMessage({
  author,
  time,
  marker,
  outgoing = false,
  showByline = true,
  actions,
  continuation = false,
  children,
}: {
  author: string;
  time?: string;
  continuation?: boolean;
  marker?: ReactNode;
  outgoing?: boolean;
  showByline?: boolean;
  actions?: ReactNode;
  children: ReactNode;
}): ReactElement {
  return (
    <li
      className="chat-message"
      data-outgoing={outgoing}
      data-continuation={continuation || undefined}
    >
      <div className="chat-turn">
        {continuation || !showByline ? (
          <VisuallyHidden>
            {author} {time}
          </VisuallyHidden>
        ) : (
          <div className="chat-byline">
            {marker && <span className="chat-marker">{marker}</span>}
            <div className="chat-byline-author">
              <strong>{author}</strong>
              {time && <span>{time}</span>}
            </div>
          </div>
        )}
        <div className="chat-body">
          {typeof children === 'string' ? <div dir="auto">{children}</div> : children}
        </div>
        {actions && <div className="chat-reply-actions">{actions}</div>}
      </div>
    </li>
  );
}

export function ChatComposer({
  attachments,
  tools,
  placeholder = 'Write a message…',
  hasAttachment = false,
  onFiles,
  onStop,
  onSend,
  value,
  onValueChange,
  labels,
  allowQueue = false,
  editorRef,
  ...attributes
}: {
  attachments?: ReactNode;
  tools: ReactNode;
  value?: string;
  onValueChange?: (text: string) => void;
  allowQueue?: boolean;
  editorRef?: RefObject<HTMLTextAreaElement | null>;
  labels?: {
    send: string;
    stop: string;
    composer: string;
    message: string;
    drop: string;
    queue: string;
  };
  onFiles: (files: readonly File[]) => void;
  onStop?: (() => void) | undefined;
  placeholder?: string;
  hasAttachment?: boolean;
  'data-wb-form'?: '';
  onSend: (text: string) => void;
}): ReactElement {
  const [local, setLocal] = useState('');
  const draft = value ?? local;
  const setDraft = onValueChange ?? setLocal;
  const fallback = useRef<HTMLTextAreaElement>(null);
  const editor = editorRef ?? fallback;
  const dragDepth = useRef(0);
  const [dragging, setDragging] = useState(false);
  const canSend = (!onStop || allowQueue) && (Boolean(draft.trim()) || hasAttachment);
  const stopping = onStop && !allowQueue;
  const send = (
    <IconButton
      type={stopping ? 'button' : 'submit'}
      onClick={
        stopping && onStop
          ? (event) => {
              event.preventDefault();
              onStop();
            }
          : undefined
      }
      size="s"
      tone="accent"
      variant="primary"
      icon={stopping ? StopIcon : ArrowUpIcon}
      aria-label={
        stopping
          ? (labels?.stop ?? 'Stop response')
          : onStop
            ? (labels?.queue ?? 'Queue message')
            : (labels?.send ?? 'Send message')
      }
      disabled={!stopping && !canSend}
    />
  );
  return (
    <form
      {...attributes}
      className="chat-composer"
      data-dragging={dragging || undefined}
      onDragEnter={(event) => {
        if (event.dataTransfer.types.includes('Files')) {
          event.preventDefault();
          dragDepth.current++;
          setDragging(true);
        }
      }}
      onDragOver={(event) => {
        if (event.dataTransfer.types.includes('Files')) {
          event.preventDefault();
          event.dataTransfer.dropEffect = 'copy';
        }
      }}
      onDragLeave={() => {
        dragDepth.current = Math.max(0, dragDepth.current - 1);
        if (!dragDepth.current) {
          setDragging(false);
        }
      }}
      onDrop={(event) => {
        if (!event.dataTransfer.types.includes('Files')) {
          return;
        }
        event.preventDefault();
        dragDepth.current = 0;
        setDragging(false);
        onFiles(Array.from(event.dataTransfer.files));
        editor.current?.focus();
      }}
      aria-label={labels?.composer ?? 'Message composer'}
      onSubmit={(event) => {
        event.preventDefault();
        if (!canSend) {
          return;
        }
        onSend(draft.trim());
        setDraft('');
        editor.current?.focus();
      }}
    >
      <div
        className="chat-compose-field"
        onClick={(event) => {
          if (
            event.target instanceof Element &&
            event.currentTarget.contains(event.target) &&
            !event.target.closest('button, textarea, input, [role="menu"], a, label')
          ) {
            editor.current?.focus();
          }
        }}
      >
        {attachments && <div className="chat-attachment-tray unica-scrollbar">{attachments}</div>}
        {dragging && (
          <div className="chat-drop-hint">
            <UploadSimpleIcon />
            {labels?.drop ?? 'Drop files to add'}
          </div>
        )}
        <div className="chat-editor">
          <span className="chat-editor-measure" aria-hidden="true" dir="auto">
            {draft}
            {'\u200b'}
          </span>
          <textarea
            className="chat-editor-input"
            ref={editor}
            rows={1}
            name="message"
            dir="auto"
            aria-label={labels?.message ?? 'Message'}
            placeholder={placeholder}
            value={draft}
            onChange={(event) => setDraft(event.currentTarget.value)}
            onKeyDown={(event) => {
              if (
                event.key === 'Enter' &&
                (event.metaKey || event.ctrlKey) &&
                !event.nativeEvent.isComposing
              ) {
                event.preventDefault();
                if (canSend) {
                  event.currentTarget.form?.requestSubmit();
                }
              }
            }}
          />
        </div>
        <div className="chat-composer-footer">
          <div className="chat-tools">{tools}</div>
          <div className="chat-send">
            {onStop && allowQueue && (
              <IconButton
                type="button"
                size="s"
                tone="neutral"
                variant="secondary"
                icon={StopIcon}
                aria-label={labels?.stop ?? 'Stop response'}
                onClick={onStop}
              />
            )}
            {(!onStop || !allowQueue || canSend) && send}
          </div>
        </div>
      </div>
    </form>
  );
}

export function ChatJump({ label, onClick }: { label: string; onClick: () => void }): ReactElement {
  return (
    <span className="chat-jump">
      <Tooltip label={label}>
        <IconButton
          type="button"
          icon={JumpIcon}
          variant="ghost"
          size="s"
          aria-label={label}
          onClick={onClick}
        />
      </Tooltip>
    </span>
  );
}

export function ChatResult({
  children,
  actions,
}: {
  children: ReactNode;
  actions?: ReactNode;
}): ReactElement {
  return (
    <Card variant="outline" size="s" className="chat-result">
      <div className="chat-result-body">{children}</div>
      {actions && (
        <CardFooter justify="end" className="chat-result-actions">
          {actions}
        </CardFooter>
      )}
    </Card>
  );
}

export function ChatRevision({
  before,
  after,
  lang,
}: {
  before: string;
  after: string;
  lang?: string;
}): ReactElement {
  return (
    <div className="chat-revision" lang={lang}>
      <del>
        <bdi>{before}</bdi>
      </del>
      <ins>
        <bdi>{after}</bdi>
      </ins>
    </div>
  );
}

/** Inline disclosure for supporting information in a turn. */
export function ChatDisclosure({
  label,
  children,
  summary,
  className,
  open,
  onOpenChange,
}: {
  label: ReactNode;
  children: ReactNode;
  summary?: ReactNode;
  className?: string;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
}): ReactElement {
  return (
    <Collapsible size="s" className={className} open={open} onOpenChange={onOpenChange}>
      <CollapsibleTrigger asChild>
        <button type="button" className="chat-disclosure">
          <span className="chat-disclosure-line">
            <span>{label}</span>
            <CaretRightIcon aria-hidden="true" size={14} />
          </span>
        </button>
      </CollapsibleTrigger>
      {summary}
      <CollapsibleContent padded={false}>
        <div className="chat-details">{children}</div>
      </CollapsibleContent>
    </Collapsible>
  );
}

export interface PlanTask {
  id: string;
  label: string;
  state: 'done' | 'active' | 'waiting' | 'blocked';
  statusLabel: string;
}

export function TaskPlan({
  title,
  tasks,
  open,
  onOpenChange,
}: {
  title: string;
  tasks: readonly PlanTask[];
  open: boolean;
  onOpenChange: (open: boolean) => void;
}): ReactElement {
  const active =
    tasks.find((task) => task.state === 'blocked') ?? tasks.find((task) => task.state === 'active');
  return (
    <ChatDisclosure
      className="chat-plan"
      open={open}
      onOpenChange={onOpenChange}
      label={
        <span className="chat-plan-heading">
          <ListChecksIcon size={16} aria-hidden />
          {title}
          <span dir="ltr">
            {tasks.filter((task) => task.state === 'done').length} / {tasks.length}
          </span>
        </span>
      }
      summary={
        !open &&
        active && (
          <span className="chat-plan-current">
            <span>{active.label}</span>
            <span>{active.statusLabel}</span>
          </span>
        )
      }
    >
      <List as="ol" size="s" markers={false} aria-label={title}>
        {tasks.map((task) => (
          <ListItem className="chat-step" key={task.id}>
            <div className="chat-task" data-state={task.state}>
              <span className="chat-task-mark" aria-hidden="true">
                {task.state === 'done' ? (
                  <CheckIcon size={16} />
                ) : task.state === 'active' ? (
                  <Spinner size="s" />
                ) : (
                  <StatusDot
                    active={task.state === 'blocked'}
                    status={task.state === 'blocked' ? 'warning' : 'neutral'}
                  />
                )}
              </span>
              <span className="chat-task-label">
                <span>{task.label}</span>
                {task.state === 'blocked' ? (
                  <span className="chat-plan-summary">{task.statusLabel}</span>
                ) : (
                  <VisuallyHidden>, {task.statusLabel}</VisuallyHidden>
                )}
              </span>
            </div>
          </ListItem>
        ))}
      </List>
    </ChatDisclosure>
  );
}

export function ChatActivity({
  label,
  busy,
  events,
  open,
  onOpenChange,
}: {
  label: string;
  busy: boolean;
  events: readonly string[];
  open: boolean;
  onOpenChange: (open: boolean) => void;
}): ReactElement {
  const summary = (
    <span className="chat-operation">
      {busy ? <Spinner size="s" /> : <FilesIcon size={16} aria-hidden />}
      {label}
    </span>
  );
  if (!events.length) {
    return <div className="chat-activity">{summary}</div>;
  }
  return (
    <ChatDisclosure
      className="chat-activity"
      open={open}
      onOpenChange={onOpenChange}
      label={summary}
    >
      <Timeline className="chat-events" aria-label={label}>
        {events.map((event, index) => (
          <TimelineItem
            key={index}
            title={
              <Text as="span" size="body-xs" color="secondary" weight="regular">
                {event}
              </Text>
            }
          />
        ))}
      </Timeline>
    </ChatDisclosure>
  );
}
