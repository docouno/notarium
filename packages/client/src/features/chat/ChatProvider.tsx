import { useEffect, useRef, useState, type ReactElement, type ReactNode } from 'react';
import { useLocation, useNavigate } from 'react-router';
import { chatsRoute, noteRoute, parseAppPath } from '../../app/routePaths.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { useI18n } from '../../i18n/index.js';
import { useDataPort } from '../../data/ports.js';

import {
  backupId,
  ChatContext,
  shownText,
  type ReadingPoint,
  type Thread,
  type Update,
} from './chatState.js';

function createThread(id: string, title: string, note: string): Thread {
  return {
    id,
    title,
    note,
    context: note && id !== 'team' ? [note] : [],
    draft: '',
    files: [],
    turns: [],
    queue: [],
    pending: null,
    plan: true,
    activity: null,
    launched: false,
    decision: 'open',
    interrupted: null,
    replay: null,
  };
}

function advance(thread: Thread, now: number, stop = false): Thread {
  const turns = thread.turns.slice();
  const current = turns.at(-1);
  if (stop && thread.pending !== null && current) {
    turns[turns.length - 1] = {
      ...current,
      reply: shownText(current.reply, now - thread.pending),
      stopped: true,
    };
  }
  const queue = thread.queue.slice();
  let pending = null;
  while (queue.length && pending === null) {
    const next = queue.shift()!;
    turns.push(next);
    if (next.reply) {
      pending = now;
    }
  }
  return {
    ...thread,
    turns,
    queue,
    pending,
    interrupted: thread.replay !== null ? (stop ? now - thread.replay : null) : thread.interrupted,
    replay: null,
  };
}

// Local, scripted replies. An active turn keeps running when its viewport moves.
export function ChatProvider({ children }: { children: ReactNode }): ReactElement {
  const { space } = useWorkspace();
  const { t } = useI18n();
  const port = useDataPort();
  const location = useLocation();
  const navigate = useNavigate();
  const [stored, setStored] = useState<Record<string, Thread>>({});
  const [scroll] = useState(() => new Map<string, ReadingPoint>());
  const [baseRevision] = useState(() => port.getNote(backupId)?.modifiedAt);
  const sequence = useRef(0);
  const route = parseAppPath(location.pathname);
  const note = route.kind === 'note' ? port.getNote(route.id) : null;
  const requested =
    route.kind === 'chats' ? route.thread : new URLSearchParams(location.search).get('chat');
  const [discussions, setDiscussions] = useState<Record<string, string>>({});
  if (note && requested && discussions[note.id] !== requested) {
    setDiscussions({ ...discussions, [note.id]: requested });
  }
  const samples =
    space === 'engineering'
      ? [
          createThread('review', t('chat.review'), backupId),
          createThread('plan', t('chat.planTitle'), backupId),
          createThread('quick', t('chat.quick'), backupId),
          createThread('team', t('chat.team'), backupId),
        ]
      : [];
  const prefix = space + '/';
  const custom = Object.entries(stored)
    .filter(([key, thread]) => key.startsWith(prefix) && !samples.some((s) => s.id === thread.id))
    .map(([, value]) => value)
    .reverse();
  const known = [
    ...custom,
    ...samples.map((s) => ({ ...(stored[prefix + s.id] ?? s), title: s.title })),
  ];
  const noteThread = note
    ? (discussions[note.id] ?? (note.id === backupId ? 'review' : 'note-' + note.id))
    : '';
  const candidate = requested || noteThread;
  const id =
    (samples.length || !['review', 'plan', 'quick', 'team'].includes(candidate ?? '')
      ? candidate
      : '') || (samples.length ? 'review' : 'new');
  const contextNote = id.startsWith('note-') ? port.getNote(id.slice(5)) : null;
  const context = contextNote?.space === space && !contextNote.deleted ? contextNote : null;
  const thread =
    known.find((s) => s.id === id) ??
    createThread(id, context?.title ?? t('chat.new'), context?.id ?? '');
  const threads = known.includes(thread) ? known : [thread, ...known];
  const key = prefix + id;
  const update = (change: Update): void =>
    setStored((current) => ({ ...current, [key]: change(current[key] ?? thread) }));
  const [now, setNow] = useState(0);
  const busy = Object.values(stored).some((item) => item.pending !== null || item.replay !== null);
  useEffect(() => {
    if (!busy) {
      return;
    }
    const timer = window.setInterval(() => {
      const time = Date.now();
      setNow(time);
      setStored((items) => {
        let next = items;
        for (const [k, item] of Object.entries(items)) {
          if (
            (item.pending !== null && time - item.pending >= 3600) ||
            (item.replay !== null && time - item.replay >= 6000)
          ) {
            next = { ...next, [k]: advance(item, time) };
          }
        }
        return next;
      });
    }, 120);
    return () => window.clearInterval(timer);
  }, [busy]);

  function newThread(): void {
    let next: string;
    do {
      next = 'new-' + String(++sequence.current);
    } while (threads.some((item) => item.id === next));
    setStored((current) => ({
      ...current,
      [prefix + next]: createThread(next, t('chat.new'), ''),
    }));
    Promise.resolve(navigate(chatsRoute(space, next))).catch(() => undefined);
  }
  function send(text: string): void {
    const activeContext = thread.context.filter((id) => {
      const candidate = port.getNote(id);
      return Boolean(candidate && candidate.space === space && !candidate.deleted);
    });
    const document = activeContext[0] ? port.getNote(activeContext[0]) : null;
    const reply =
      thread.id === 'team'
        ? /@(Archivist|Архивариус)\b/iu.test(text) || text.includes('@Архивариус')
          ? t('chat.teamAnswer')
          : ''
        : document
          ? document.id === backupId
            ? t('chat.summary')
            : document.excerpt.replace(/\[\[([^\]]+)\]\]/gu, '$1') || document.title
          : thread.files.length
            ? t('chat.attached')
            : t('chat.pick');
    const turn = {
      id: ++sequence.current,
      text,
      files: thread.files.map((file) => file.name),
      context: activeContext,
      source: thread.id === 'team' ? backupId : (document?.id ?? ''),
      reply,
    };
    const time = Date.now();
    update((previous) => {
      const title =
        previous.title === t('chat.new')
          ? (text || previous.files[0]?.name || previous.title).slice(0, 44)
          : previous.title;
      const next = { ...previous, title, files: [], draft: '' };
      if (previous.pending !== null || previous.replay !== null) {
        return { ...next, queue: [...previous.queue, turn] };
      }
      return { ...next, turns: [...next.turns, turn], pending: reply ? time : null };
    });
  }
  function stop(): void {
    const time = Date.now();
    update((previous) => advance(previous, time, true));
  }
  const start = thread.replay ?? thread.pending;
  return (
    <ChatContext
      value={{
        thread,
        threads,
        update,
        newThread,
        send,
        stop,
        scroll,
        baseRevision,
        elapsed: start === null ? 0 : Math.max(0, now - start),
        noteHref: (id) => noteRoute(id) + '?chat=' + encodeURIComponent(thread.id),
      }}
    >
      {children}
    </ChatContext>
  );
}
