import styles from './Activity.module.css';
import { CodeBlockFrame } from '../../markdown/MarkdownBody.js';
import {
  Badge,
  Code,
  CollapsibleRow,
  ListRecord,
  Icon,
  Link as InlineLink,
  List,
  ListItem,
  ListItemContent,
  ListItemMedia,
  ListItemTitle,
  VisuallyHidden,
  Text,
} from '@docouno/unica';
import type { ReactElement } from 'react';
import { Link } from 'react-router';
import { BookOpen, Brain, FileEdit, FileText, Search } from 'lucide-react';
import { activityEpisodeRoute, memoryNoteRoute, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { AgentActivityEvent } from '../../data/types.js';
import { formatTimeAgo, useI18n } from '../../i18n/index.js';

export function ActivityEventRow({
  event,
  sessionName,
  parentAgent,
  showSessionLink = true,
}: {
  readonly event: AgentActivityEvent;
  readonly sessionName?: string | undefined;
  readonly parentAgent?: string;
  readonly showSessionLink?: boolean;
}): ReactElement {
  const port = useDataPort();
  const { bcp47, t } = useI18n();

  const source = !showSessionLink ? null : event.sessionId ? (
    <InlineLink asChild tone="inherit">
      <Link to={activityEpisodeRoute(event.sessionId)}>
        <bdi>{sessionName ?? event.sessionId}</bdi>
      </Link>
    </InlineLink>
  ) : (
    <Badge size="s">{t('agents.activity.noSession')}</Badge>
  );
  const agent = event.agentName !== parentAgent ? <bdi>{event.agentName}</bdi> : null;
  const supporting =
    agent || source ? (
      <span className={styles.context}>
        {agent}
        {source}
      </span>
    ) : undefined;
  const error = event.outcome === 'error';
  const failure = error ? (
    <Badge size="s" status="danger">
      {t('agents.activity.badgeFailed')}
    </Badge>
  ) : undefined;
  const row = {
    'data-testid': `activity-event-${event.id}`,
    meta: (
      <bdi className={styles.time} dir="auto">
        {formatTimeAgo(event.timestamp, bcp47, t, port.nowMs())}
      </bdi>
    ),
    supporting,
    signal: failure,
  };
  const title = (action: string, target?: string, href?: string) => (
    <span dir={href ? undefined : 'auto'} className={styles.eventLabel}>
      <bdi className={styles.verb}>{action}</bdi>
      {target && (
        <>
          {' '}
          {href ? (
            <InlineLink asChild tone="inherit">
              <Link className={styles.target} to={href}>
                <bdi>{target}</bdi>
              </Link>
            </InlineLink>
          ) : (
            <bdi className={styles.target}>{target}</bdi>
          )}
        </>
      )}
    </span>
  );
  if (event.kind === 'call') {
    const action =
      (
        {
          edit_note: t('agents.activity.editRequest'),
          get_note: t('agents.activity.noteRequest'),
          list_notes: t('agents.activity.listNotes'),
        } as Record<string, string>
      )[event.tool ?? ''] ?? [t('agents.activity.call'), event.tool].filter(Boolean).join(' ');
    const blocks = [
      [t('agents.activity.traceError'), event.errorMessage],
      [t('agents.activity.traceArgs'), event.argsJson],
      [t('agents.activity.traceResult'), event.resultJson],
    ] as const;
    return (
      <CollapsibleRow
        lazyMount
        {...row}
        data-error={error ? 'true' : undefined}
        label={title(action, event.target)}
      >
        <div className={styles.payload}>
          <div className={styles.context}>
            {event.tool && <Code>{event.tool}</Code>}
            {event.durationMs !== null && event.durationMs !== undefined && (
              <span>
                <bdi dir="auto">{t('agents.activity.duration', { value: event.durationMs })}</bdi>
              </span>
            )}
            {event.transport && <span>{event.transport === 'mcp' ? 'MCP' : event.transport}</span>}
          </div>
          {blocks.map(
            ([label, value]) =>
              value !== null &&
              value !== undefined && (
                <CodeBlockFrame
                  key={label}
                  language={label}
                  code={value}
                  copyLabel={t('reader.note.copyListing', { label })}
                />
              ),
          )}
          {blocks.every(([, value]) => value === null || value === undefined) && (
            <Text as="span" size="body-xs" color="muted">
              {t('agents.activity.noDetails')}
            </Text>
          )}
        </div>
      </CollapsibleRow>
    );
  }
  if (event.kind === 'audit') {
    const hits = event.hits;
    const opened = event.auditKind === 'open';
    const recall = event.auditKind === 'recall';
    const action = opened
      ? t('agents.activity.auditOpen')
      : recall
        ? t('agents.activity.memorySearch')
        : t('agents.activity.auditSearch');
    const media = (
      <Icon
        icon={opened ? BookOpen : recall ? Brain : Search}
        size="s"
        color="muted"
        usage="slot"
      />
    );
    const label = title(action, event.query);
    const count =
      opened || hits === null || hits === undefined
        ? undefined
        : hits.length
          ? t('agents.activity.matches', { count: hits.length })
          : t('agents.activity.noResults');
    const signal =
      failure ??
      (count && (
        <Badge size="s" status="neutral">
          <bdi dir="auto">{count}</bdi>
        </Badge>
      ));
    if (!hits?.length && !event.errorMessage) {
      return <ListRecord {...row} media={media} label={label} signal={signal} />;
    }
    return (
      <CollapsibleRow lazyMount {...row} label={label} signal={signal}>
        {event.errorMessage && (
          <Text as="p" size="body-xs">
            {event.errorMessage}
          </Text>
        )}
        {hits && hits.length > 0 && (
          <List size="s" markers={false} aria-label={action} className={styles.hits}>
            {hits.map((hit) => (
              <ListItem key={hit.noteId}>
                <ListItemContent asChild disclosure={false}>
                  <Link to={hit.isMemory ? memoryNoteRoute(hit.noteId) : noteRoute(hit.noteId)}>
                    <ListItemMedia>
                      <Icon
                        icon={hit.isMemory ? Brain : FileText}
                        size="s"
                        usage="slot"
                        color="muted"
                      />
                    </ListItemMedia>
                    <ListItemTitle className={styles.hitTitle}>
                      <VisuallyHidden>
                        {hit.isMemory
                          ? t('agents.activity.memoryHit')
                          : t('agents.activity.noteHit')}{' '}
                      </VisuallyHidden>
                      <bdi>{hit.title}</bdi>
                    </ListItemTitle>
                  </Link>
                </ListItemContent>
              </ListItem>
            ))}
          </List>
        )}
      </CollapsibleRow>
    );
  }
  const action =
    event.writeAction === 'deleted'
      ? t('agents.activity.writeDeleted')
      : event.writeAction === 'restored'
        ? t('agents.activity.writeRestored')
        : event.isMemory
          ? t('agents.activity.writeWroteMemory')
          : event.writeAction === 'changed'
            ? t('agents.activity.writeChanged')
            : t('agents.activity.writeWrote');
  const href = event.noteId
    ? event.isMemory
      ? memoryNoteRoute(event.noteId)
      : noteRoute(event.noteId)
    : undefined;
  return (
    <ListRecord
      {...row}
      media={<Icon icon={event.isMemory ? Brain : FileEdit} size="s" color="muted" usage="slot" />}
      label={title(action, event.noteTitle ?? event.noteId, href)}
    />
  );
}
