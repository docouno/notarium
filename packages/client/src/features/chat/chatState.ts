import { createContext, use } from 'react';

export const readChatSource = 'read-chat-source';
export type ReadingPoint = 'start' | 'latest' | { index: number; fraction: number; gap: number };

export const backupId = 'n-backup-restore';
export const previousItem = 'Document S3 lifecycle rules';
export const nextItem = 'Record the retention period and storage tier for the S3 archive';
const destination = ' in [[WAL archive verification]]';
export const original = previousItem + destination;
export const replacement = nextItem + destination;

interface Turn {
  id: number;
  text: string;
  files: string[];
  context: string[];
  reply: string;
  source: string;
  stopped?: boolean;
}

export interface Thread {
  id: string;
  title: string;
  note: string;
  context: string[];
  draft: string;
  files: { id: string; name: string }[];
  turns: Turn[];
  queue: Turn[];
  pending: number | null;
  plan: boolean;
  launched: boolean;
  activity: boolean | null;
  decision: 'open' | 'applied' | 'ignored';
  interrupted: number | null;
  replay: number | null;
}

export type Update = (previous: Thread) => Thread;

interface ChatState {
  thread: Thread;
  threads: Thread[];
  update: (change: Update) => void;
  newThread: () => void;
  noteHref: (id: string) => string;
  elapsed: number;
  send: (text: string) => void;
  stop: () => void;
  scroll: Map<string, ReadingPoint>;
  baseRevision: string | undefined;
}

export const ChatContext = createContext<ChatState | null>(null);
export function useChat(): ChatState {
  const value = use(ChatContext);
  if (!value) {
    throw new Error('Missing chat provider');
  }
  return value;
}

export function shownText(text: string, elapsed: number): string {
  return text.slice(0, Math.ceil(text.length * Math.min(1, Math.max(0, elapsed - 1200) / 2400)));
}
