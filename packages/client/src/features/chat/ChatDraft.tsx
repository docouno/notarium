import { useLocation } from 'react-router';
import { useRef, type ReactElement, type ReactNode } from 'react';
import {
  IconButton,
  Menu,
  MenuTrigger,
  MenuContent,
  MenuGroup,
  MenuLabel,
  MenuCheckboxItem,
  MenuItem,
  MenuSeparator,
  TagGroup,
  Tooltip,
} from '@docouno/unica';
import { AtSign, FileText, Paperclip, Plus } from 'lucide-react';
import { parseAppPath } from '../../app/routePaths.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { ChatComposer } from '../../widgets/chat/chat.proto.js';
import { useChat } from './chatState.js';
import styles from './Chat.module.css';

export function ChatDraft({ jump }: { jump: ReactNode }): ReactElement {
  const { thread, update, send, stop } = useChat();
  const { t } = useI18n();
  const { space } = useWorkspace();
  const port = useDataPort();
  const input = useRef<HTMLInputElement>(null);
  const editor = useRef<HTMLTextAreaElement>(null);
  const add = useRef<HTMLButtonElement>(null);
  const busy = thread.pending !== null || thread.replay !== null;
  const team = thread.id === 'team';
  const notes = Array.from(
    new Set([
      thread.note,
      ...thread.context,
      ...port.getRecentNotes(space).map((note) => note.id),
      'n-backup-restore',
      'n-inc-disk',
      'n-pg-failover',
      'n-canon-cas',
    ]),
  )
    .filter(Boolean)
    .map((id) => port.getNote(id))
    .filter((note) => note && note.space === space && !note.deleted)
    .slice(0, 7);
  const route = parseAppPath(useLocation().pathname);
  const items = [
    ...thread.context.flatMap((id) => {
      const note = port.getNote(id);
      if (!note || note.space !== space || note.deleted) {
        return [];
      }
      return [
        {
          id,
          label: route.kind === 'note' && route.id === id ? t('chat.currentNote') : note.title,
          iconLeft: FileText,
        },
      ];
    }),
    ...thread.files.map(({ id, name }) => ({ id, label: name, iconLeft: Paperclip })),
  ].map((item) => ({ ...item, removeLabel: t('chat.remove', { name: item.label }) }));
  function attach(files: readonly File[]): void {
    const added = files.map(({ name }) => ({ id: 'file:' + crypto.randomUUID(), name }));
    update((previous) => ({
      ...previous,
      files: [...previous.files, ...added],
    }));
  }
  function mention(): void {
    update((previous) => ({ ...previous, draft: '@Archivist ' + previous.draft }));
    editor.current?.focus();
  }
  return (
    <div className={styles.dock}>
      {thread.queue.length > 0 && (
        <div className={styles.queue} role="status">
          {t('chat.queued')} · {thread.queue.length} —{' '}
          {thread.queue[0]?.text || thread.queue[0]?.files[0]}
        </div>
      )}
      <ChatComposer
        value={thread.draft}
        editorRef={editor}
        onValueChange={(draft) => update((prev) => ({ ...prev, draft }))}
        placeholder={t(
          team
            ? 'chat.teamHint'
            : thread.id === 'review' ||
                thread.id === 'plan' ||
                thread.id === 'quick' ||
                thread.turns.length
              ? 'chat.follow'
              : 'chat.start',
        )}
        onSend={send}
        onStop={busy ? stop : undefined}
        allowQueue
        hasAttachment={thread.files.length > 0}
        onFiles={attach}
        labels={{
          send: t('chat.send'),
          stop: t('chat.stop'),
          queue: t('chat.enqueue'),
          drop: t('chat.drop'),
          message: t('chat.input'),
          composer: t('chat.composer'),
        }}
        attachments={
          items.length > 0 && (
            <TagGroup
              items={items}
              size="s"
              aria-label={t('chat.context')}
              emptyFocusRef={add}
              onRemove={(id) => {
                if (items.length === 1) {
                  add.current?.focus();
                }
                update((prev) => ({
                  ...prev,
                  context: prev.context.filter((note) => note !== id),
                  files: prev.files.filter((item) => item.id !== id),
                }));
              }}
            />
          )
        }
        tools={
          <>
            <input
              hidden
              ref={input}
              type="file"
              multiple
              onChange={(event) => {
                attach(Array.from(event.currentTarget.files ?? []));
                event.currentTarget.value = '';
              }}
            />
            <Menu size="s">
              <MenuTrigger asChild>
                <IconButton
                  ref={add}
                  size="s"
                  variant="ghost"
                  icon={Plus}
                  aria-label={t('chat.attach')}
                />
              </MenuTrigger>
              <MenuContent align="start">
                <MenuItem icon={Paperclip} onClick={() => input.current?.click()}>
                  {t('chat.upload')}
                </MenuItem>
                {notes.length > 0 && (
                  <>
                    <MenuSeparator />
                    <MenuGroup aria-label={t('chat.context')}>
                      <MenuLabel>{t('chat.context')}</MenuLabel>
                      {notes.map(
                        (note) =>
                          note && (
                            <MenuCheckboxItem
                              key={note.id}
                              checked={thread.context.includes(note.id)}
                              onCheckedChange={(checked) =>
                                update((prev) => ({
                                  ...prev,
                                  context: checked
                                    ? [...prev.context, note.id]
                                    : prev.context.filter((id) => id !== note.id),
                                }))
                              }
                            >
                              {note.title}
                            </MenuCheckboxItem>
                          ),
                      )}
                    </MenuGroup>
                  </>
                )}
              </MenuContent>
            </Menu>
            {jump}
            {team && (
              <Tooltip label={t('chat.mention')}>
                <IconButton
                  icon={AtSign}
                  variant="ghost"
                  size="s"
                  aria-label={t('chat.mention')}
                  onClick={mention}
                />
              </Tooltip>
            )}
          </>
        }
      />
    </div>
  );
}
