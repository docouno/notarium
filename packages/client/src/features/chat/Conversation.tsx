import {
  useCallback,
  useLayoutEffect,
  useRef,
  useState,
  type ReactElement,
  type ReactNode,
} from 'react';
import { Link as RouterLink } from 'react-router';
import {
  Avatar,
  Button,
  Code,
  CodeBlock,
  CopyButton,
  IconButton,
  Link,
  Spinner,
  Tooltip,
} from '@docouno/unica';
import { Bot, FileText, MessagesSquare, Paperclip, RotateCcw } from 'lucide-react';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import {
  ChatActivity,
  ChatMessage,
  ChatTranscript,
  ChatJump,
  ChatResult,
  ChatRevision,
  TaskPlan,
  type PlanTask,
} from '../../widgets/chat/chat.proto.js';
import { ChatDraft } from './ChatDraft.js';
import {
  backupId,
  previousItem,
  nextItem,
  original,
  readChatSource,
  replacement,
  shownText,
  useChat,
  type ReadingPoint,
} from './chatState.js';
import styles from './Chat.module.css';

function NoteLink({ id, fragment = '' }: { id: string; fragment?: string }): ReactElement | null {
  const { noteHref } = useChat();
  const note = useDataPort().getNote(id);
  const { space } = useWorkspace();
  if (!note || note.space !== space || note.deleted) {
    return null;
  }
  return (
    <span className={styles.source}>
      <FileText aria-hidden size={14} />
      <Link asChild tone="inherit" underline="hover">
        <RouterLink to={noteHref(id) + fragment} state={readChatSource}>
          {note.title}
        </RouterLink>
      </Link>
    </span>
  );
}

const signOff = '#drill-sign-off';

function Proposal(): ReactElement {
  const { thread, update, baseRevision } = useChat();
  const { t } = useI18n();
  const port = useDataPort();
  const note = port.getNote(backupId);
  function canApply(): boolean {
    const snapshot = port.getNote(backupId);
    return (
      port.sourceKind === 'fixture' &&
      !!snapshot &&
      !snapshot.deleted &&
      snapshot.modifiedAt === baseRevision &&
      snapshot.markdown.includes(original)
    );
  }
  function apply(): void {
    const snapshot = port.getNote(backupId);
    if (!snapshot || !canApply()) {
      return;
    }
    port.saveNote({
      ...snapshot,
      fields: snapshot.fields ?? {},
      markdown: snapshot.markdown.replace(original, replacement),
    });
    update((prev) => ({ ...prev, decision: 'applied' }));
  }
  if (thread.decision !== 'open') {
    return (
      <div className={styles.response}>
        <NoteLink id={backupId} fragment={signOff} />
        <div role="status" className={styles.meta}>
          {t(thread.decision === 'ignored' ? 'chat.ignored' : 'chat.applied')}
        </div>
      </div>
    );
  }
  return (
    <ChatResult
      actions={
        <>
          <Button
            size="s"
            variant="ghost"
            onClick={() => update((prev) => ({ ...prev, decision: 'ignored' }))}
          >
            {t('chat.ignore')}
          </Button>
          <Button
            size="s"
            variant="secondary"
            tone="neutral"
            disabled={!note || !canApply()}
            onClick={apply}
          >
            {t('chat.apply')}
          </Button>
        </>
      }
    >
      <NoteLink id={backupId} fragment={signOff} />
      <ChatRevision lang="en" before={previousItem} after={nextItem} />
      {!canApply() && (
        <div role="status" className={styles.meta}>
          {t('chat.stale')}
        </div>
      )}
    </ChatResult>
  );
}

function Exchange({
  question,
  children,
}: {
  question: ReactNode;
  children: ReactNode;
}): ReactElement {
  const { t } = useI18n();
  return (
    <>
      <ChatMessage author={t('chat.human')} outgoing showByline={false}>
        {question}
      </ChatMessage>
      <ChatMessage author={t('chat.assistant')} showByline={false}>
        {children}
      </ChatMessage>
    </>
  );
}

function PlanConversation(): ReactElement {
  const { t } = useI18n();
  const { thread, update, elapsed } = useChat();
  const busy = thread.replay !== null;
  const stopped = thread.interrupted !== null;
  const done = thread.launched && !busy && !stopped;
  const progress = busy ? elapsed : Math.min(thread.interrupted ?? 0, 5999);
  const tasks: PlanTask[] = (['read', 'check', 'prepare'] as const).map((id, index) => {
    const state =
      done || progress >= (index + 1) * 2000
        ? 'done'
        : !thread.launched || progress < index * 2000
          ? 'waiting'
          : stopped
            ? 'blocked'
            : 'active';
    return {
      id,
      label: t(`chat.${id}`),
      state,
      statusLabel: t(state === 'blocked' ? 'chat.stopped' : `chat.${state}`),
    };
  });
  function launch(): void {
    const time = Date.now();
    update((prev) => ({ ...prev, launched: true, replay: time, interrupted: null, plan: true }));
  }
  return (
    <Exchange question={t('chat.planIntro')}>
      <p>{t('chat.planScope')}</p>
      <ChatResult
        actions={
          !busy &&
          (!thread.launched || stopped || !thread.turns.length) && (
            <Button
              size="s"
              variant="secondary"
              disabled={thread.pending !== null}
              tone="neutral"
              onClick={launch}
            >
              {t(thread.launched ? 'chat.planAgain' : 'chat.planRun')}
            </Button>
          )
        }
      >
        <strong>{t('chat.planGoal')}</strong>
        <TaskPlan
          title={t('chat.plan')}
          tasks={tasks}
          open={thread.plan}
          onOpenChange={(plan) => update((prev) => ({ ...prev, plan }))}
        />
      </ChatResult>
      {done && (
        <>
          <p>{t('chat.planResult')}</p>
          <NoteLink id={backupId} />
          <NoteLink id="n-inc-disk" />
        </>
      )}
    </Exchange>
  );
}

function Review(): ReactElement {
  const { t } = useI18n();
  const { thread, update, elapsed, noteHref } = useChat();
  const source = useDataPort().getNote(backupId);
  const busy = thread.replay !== null;
  const stopped = thread.interrupted !== null;
  const progress = thread.interrupted ?? (busy ? elapsed : 6000);
  const writing = progress >= 3900;
  const events = [
    ...(progress >= 1100 ? [t('chat.readEvent')] : []),
    ...(progress >= 2400 ? [t('chat.checkEvent')] : []),
    ...(writing ? [t('chat.finishEvent')] : []),
  ];
  const activityLabel = stopped
    ? t('chat.stopped')
    : writing
      ? t('chat.history')
      : t(progress < 1100 ? 'chat.reading' : progress < 2400 ? 'chat.checking' : 'chat.writing');
  function replay(): void {
    const time = Date.now();
    update((prev) => ({ ...prev, replay: time, interrupted: null, activity: null }));
  }
  const reply = t('chat.editReply');
  return (
    <>
      <Exchange question={t('chat.drillStart')}>{t('chat.drillSchedule')}</Exchange>
      <Exchange question={t('chat.drillSize')}>
        <p>{t('chat.drillIncident')}</p>
        <NoteLink id="n-inc-disk" />
      </Exchange>
      <Exchange question={t('chat.drillChecked')}>{t('chat.drillDone')}</Exchange>
      <Exchange question={t('chat.question')}>
        <p>
          {t('chat.answer')}{' '}
          {source && !source.deleted ? (
            <Link asChild>
              <RouterLink to={noteHref(backupId) + signOff} state={readChatSource}>
                Drill sign-off
              </RouterLink>
            </Link>
          ) : (
            'Drill sign-off'
          )}
          .
        </p>
      </Exchange>
      <ChatMessage author={t('chat.human')} outgoing showByline={false}>
        {t('chat.editAsk')}
      </ChatMessage>
      <ChatMessage
        author={t('chat.assistant')}
        showByline={false}
        actions={
          !busy && (
            <>
              {!stopped && (
                <CopyButton compact label={t('chat.copy')} text={reply + '\n\n' + replacement} />
              )}
              {thread.decision === 'open' && thread.pending === null && !thread.turns.length && (
                <Tooltip label={t('chat.retry')}>
                  <IconButton
                    icon={RotateCcw}
                    variant="ghost"
                    size="s"
                    aria-label={t('chat.retry')}
                    onClick={replay}
                  />
                </Tooltip>
              )}
            </>
          )
        }
      >
        <ChatActivity
          label={activityLabel}
          busy={busy && !writing}
          events={events}
          open={thread.activity ?? (busy && !writing)}
          onOpenChange={(activity) => update((prev) => ({ ...prev, activity }))}
        />
        {writing && (
          <p>{busy || stopped ? shownText(reply, (progress - 3900) * 1.2 + 1200) : reply}</p>
        )}
        {!busy && !stopped && <Proposal />}
      </ChatMessage>
    </>
  );
}

function Quick(): ReactElement {
  const { t } = useI18n();
  return (
    <>
      <Exchange
        question={
          <div className={styles.attachment}>
            {t('chat.pathStart')}
            <span className={styles.meta}>
              <Paperclip aria-hidden size={14} />
              restore-drill.log
            </span>
          </div>
        }
      >
        <p>{t('chat.pathFind')}</p>
        <NoteLink id={backupId} />
      </Exchange>
      <Exchange
        question={
          <div className={styles.attachment}>
            {t('chat.pathFound')}
            <span dir="ltr">
              <Code>/tmp/restore-drill/srv/dumps</Code>
            </span>
          </div>
        }
      >
        {t('chat.pathExplain')}
      </Exchange>
      <Exchange question={t('chat.quickAsk')}>
        <p>{t('chat.quickAnswer')}</p>
        <CodeBlock
          language="Shell"
          source="restic restore latest:/srv --target /tmp/restore-drill"
        />
      </Exchange>
      <Exchange question={t('chat.pathCheck')}>
        <p>{t('chat.pathVerify')}</p>
        <CodeBlock
          language="Shell"
          source="notarium-ctl verify --canonical /tmp/restore-drill/canonical.sqlite --checksum"
        />
      </Exchange>
      <Exchange question={t('chat.pathSearch')}>
        <p>{t('chat.pathParity')}</p>
        <CodeBlock language="Shell" source={'notarium-ctl search-probe "wal"'} />
        <NoteLink id={backupId} />
      </Exchange>
    </>
  );
}

function Team(): ReactElement {
  const { t } = useI18n();
  return (
    <>
      <li className={styles.date}>{t('chat.yesterday')}</li>
      <ChatMessage author="Elena" time="16:38" marker={<Avatar name="Elena" size="xs" alt="" />}>
        {t('chat.teamPrep')}
      </ChatMessage>
      <ChatMessage author="Alex" time="16:40" marker={<Avatar name="Alex" size="xs" alt="" />}>
        {t('chat.teamConfirm')}
      </ChatMessage>
      <ChatMessage author="Alex" continuation time="16:41">
        {t('chat.teamFollow')}
      </ChatMessage>
      <ChatMessage author={t('chat.human')} outgoing time="16:45">
        <div className={styles.attachment}>
          {t('chat.teamSource')}
          <NoteLink id={backupId} />
        </div>
      </ChatMessage>
      <ChatMessage author="Elena" time="16:51" marker={<Avatar name="Elena" size="xs" alt="" />}>
        {t('chat.teamMore')}
      </ChatMessage>
      <li className={styles.date}>{t('chat.today')}</li>
      <ChatMessage author="Elena" time="10:18" marker={<Avatar name="Elena" size="xs" alt="" />}>
        {t('chat.teamAsk')}
      </ChatMessage>
      <ChatMessage author="Elena" continuation time="10:19">
        {t('chat.teamNote')}
      </ChatMessage>
      <ChatMessage author="Alex" time="10:21" marker={<Avatar name="Alex" size="xs" alt="" />}>
        {t('chat.teamReply')}
      </ChatMessage>
      <ChatMessage author={t('chat.human')} outgoing time="10:23">
        {t('chat.teamPrompt')}
      </ChatMessage>
      <ChatMessage author={t('chat.assistant')} time="10:23" marker={<Bot size={16} />}>
        <div className={styles.response}>
          <p>{t('chat.teamAnswer')}</p>
          <NoteLink id={backupId} />
        </div>
      </ChatMessage>
      <ChatMessage author="Alex" time="10:26" marker={<Avatar name="Alex" size="xs" alt="" />}>
        {t('chat.teamOwner')}
      </ChatMessage>
      <ChatMessage author={t('chat.human')} outgoing time="10:28">
        {t('chat.teamWhere')}
      </ChatMessage>
      <ChatMessage author="Alex" time="10:29" marker={<Avatar name="Alex" size="xs" alt="" />}>
        {t('chat.teamClose')}
      </ChatMessage>
    </>
  );
}

function Turns(): ReactElement {
  const { thread, elapsed } = useChat();
  const { t } = useI18n();
  return (
    <>
      {thread.turns.flatMap((turn, index) => {
        const previous = thread.turns[index - 1];
        const pending = thread.pending !== null && index === thread.turns.length - 1;
        const reply = pending ? shownText(turn.reply, elapsed) : turn.reply;
        return [
          <ChatMessage
            author={t('chat.human')}
            outgoing
            showByline={thread.id === 'team'}
            key={turn.id}
            continuation={Boolean(previous && !previous.reply && !previous.stopped)}
          >
            <div dir="auto" className={styles.text}>
              {turn.text}
            </div>
            {turn.context.map((id) => (
              <NoteLink key={id} id={id} />
            ))}
            {turn.files.map((file, i) => (
              <div key={i} className={styles.meta}>
                <Paperclip size={14} />
                {file}
              </div>
            ))}
          </ChatMessage>,
          (turn.reply || turn.stopped) && (
            <ChatMessage
              author={t('chat.assistant')}
              key={'reply' + turn.id}
              showByline={thread.id === 'team'}
              marker={<Bot size={16} />}
            >
              <div className={styles.response}>
                {reply ? (
                  <p dir="auto">{reply}</p>
                ) : (
                  pending && (
                    <span className={styles.meta} role="status">
                      <Spinner size="s" />
                      {t('chat.running')}
                    </span>
                  )
                )}
                {turn.stopped ? (
                  <span className={styles.meta} role="status">
                    {t('chat.stopped')}
                  </span>
                ) : (
                  !pending && turn.source && <NoteLink id={turn.source} />
                )}
              </div>
            </ChatMessage>
          ),
        ];
      })}
    </>
  );
}

// This local transcript only appends rows. Preserve the first visible turn across
// placements, including the reader's progress through a long, rewrapped reply.
function readingPoint(node: HTMLOListElement): ReadingPoint {
  if (node.scrollTop <= 0) {
    return 'start';
  }
  const top = node.getBoundingClientRect().top;
  for (const [index, item] of Array.from(node.children).entries()) {
    const rect = item.getBoundingClientRect();
    if (rect.height && rect.bottom > top) {
      // When the viewport starts between turns, keep the space above the next one.
      return {
        index,
        fraction: Math.max(0, top - rect.top) / rect.height,
        gap: Math.max(0, rect.top - top),
      };
    }
  }
  return 'latest';
}

function restoreReadingPoint(node: HTMLOListElement, point: ReadingPoint): void {
  if (point === 'start' || point === 'latest') {
    node.scrollTop = point === 'start' ? 0 : node.scrollHeight;
    return;
  }
  const rect = node.children[point.index]?.getBoundingClientRect();
  if (rect) {
    node.scrollTop +=
      rect.top - node.getBoundingClientRect().top + rect.height * point.fraction - point.gap;
  }
}

export function Conversation({ compact = false }: { compact?: boolean }): ReactElement {
  const { thread, scroll, send } = useChat();
  const { space } = useWorkspace();
  const { t } = useI18n();
  const list = useRef<HTMLOListElement>(null);
  const [away, setAway] = useState(false);
  const key = space + '/' + thread.id;
  const auto = useRef(true);
  const lastFollow = useRef<number | null>(null);
  const last = useRef<{ key: string; count: number; queued: number } | null>(null);
  const first =
    space !== 'engineering' ? null : thread.id === 'review' ? (
      <Review />
    ) : thread.id === 'plan' ? (
      <PlanConversation />
    ) : thread.id === 'quick' ? (
      <Quick />
    ) : thread.id === 'team' ? (
      <Team />
    ) : null;
  const follow = useCallback(() => {
    auto.current = true;
    scroll.set(key, 'latest');
    const node = list.current;
    if (node) {
      node.scrollTop = node.scrollHeight;
      lastFollow.current = node.scrollTop;
    }
    setAway(false);
  }, [key, scroll]);
  const previousReplay = useRef(thread.replay);
  useLayoutEffect(() => {
    const starting = previousReplay.current === null && thread.replay !== null;
    previousReplay.current = thread.replay;
    if (!starting || thread.turns.length) {
      return;
    }
    const frame = requestAnimationFrame(follow);
    return () => cancelAnimationFrame(frame);
  }, [thread.replay, thread.turns.length, follow]);
  useLayoutEffect(() => {
    const node = list.current;
    if (!node) {
      return;
    }
    const count = thread.turns.length;
    const queued = thread.queue.length;
    const previous = last.current;
    let saved = scroll.get(key);
    // A hidden drawer can receive queued turns while the reader is on the source.
    if (
      node.clientHeight &&
      previous?.key === key &&
      (count !== previous.count || queued !== previous.queued)
    ) {
      // Only a new submission from the reader should interrupt reading older messages.
      const directSend = count > previous.count && queued >= previous.queued;
      saved = directSend || auto.current ? 'latest' : readingPoint(node);
      scroll.set(key, saved);
    }
    last.current = { key, count, queued };
    let restored = false;
    const observer = new ResizeObserver(() => {
      if (!node.clientHeight) {
        return;
      }
      if (!restored) {
        restored = true;
        const question = node.children.item(node.children.length - 2);
        if (!saved && !count && thread.id === 'review' && question) {
          // Open on the question awaiting a decision, leaving the earlier exchanges above.
          node.scrollTop +=
            question.getBoundingClientRect().top -
            node.getBoundingClientRect().top -
            parseFloat(getComputedStyle(node).paddingTop);
        } else {
          restoreReadingPoint(node, saved ?? (count ? 'latest' : 'start'));
        }
        auto.current = node.scrollHeight - node.clientHeight - node.scrollTop < 8;
        setAway(!auto.current);
      } else if (auto.current) {
        node.scrollTop = node.scrollHeight;
        lastFollow.current = node.scrollTop;
      } else {
        setAway(node.scrollHeight - node.clientHeight - node.scrollTop >= 8);
      }
    });
    observer.observe(node);
    for (const child of node.children) {
      observer.observe(child);
    }
    return () => observer.disconnect();
  }, [key, scroll, thread.id, thread.turns.length, thread.queue.length]);
  return (
    <div className={styles.conversation} data-compact={compact || undefined}>
      <div className={styles.history}>
        <ChatTranscript
          group={thread.id === 'team'}
          label={t('chat.messages')}
          ref={list}
          onInspect={(atEnd) => {
            const node = list.current;
            if (node) {
              auto.current = thread.replay !== null && atEnd;
              lastFollow.current = node.scrollTop;
              scroll.set(key, auto.current ? 'latest' : readingPoint(node));
            }
          }}
          onScroll={(event) => {
            const node = event.currentTarget;
            // An event from following the previous animation frame can arrive
            // after the next disclosure frame has already changed the height.
            if (auto.current && node.scrollTop === lastFollow.current) {
              return;
            }
            lastFollow.current = null;
            auto.current = node.scrollHeight - node.clientHeight - node.scrollTop < 8;
            if (node.clientHeight) {
              scroll.set(key, auto.current ? 'latest' : readingPoint(node));
            }
            setAway(!auto.current);
          }}
        >
          {first}
          {!first && !thread.turns.length && (
            <li className={styles.empty}>
              <MessagesSquare size={24} />
              <strong>{thread.note ? thread.title : t('chat.fresh')}</strong>
              {thread.context.length > 0 && !thread.draft && !thread.files.length && (
                <Button
                  size="s"
                  tone="neutral"
                  variant="secondary"
                  onClick={() => send(t('chat.tell'))}
                >
                  {t('chat.tell')}
                </Button>
              )}
              {!thread.context.length && <span>{t('chat.pick')}</span>}
            </li>
          )}
          <Turns />
        </ChatTranscript>
      </div>
      <ChatDraft jump={away && <ChatJump label={t('chat.latest')} onClick={follow} />} />
    </div>
  );
}

export function ChatPage(): ReactElement {
  const { thread } = useChat();
  return <Conversation key={thread.id} />;
}
