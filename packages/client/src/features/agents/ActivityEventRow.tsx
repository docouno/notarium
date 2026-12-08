import { useState, type ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Badge,
  Code,
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
  Icon,
  Text,
} from '@docouno/unica';
import {
  AlertCircle,
  BookOpen,
  Brain,
  ChevronRight,
  FileEdit,
  Search,
  Terminal,
} from 'lucide-react';
import { activityEpisodeRoute, memoryNoteRoute, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { AgentActivityEvent } from '../../data/types.js';
import { formatTimeAgo, useI18n } from '../../i18n/index.js';
import styles from './Activity.module.css';

export function ActivityEventRow({
  event,
  sessionName,
  showSessionLink = true,
  nested = false,
}: {
  readonly event: AgentActivityEvent;
  readonly sessionName?: string | undefined;
  readonly showSessionLink?: boolean;
  readonly nested?: boolean;
}): ReactElement {
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const [open, setOpen] = useState(false);

  const relativeTime = formatTimeAgo(event.timestamp, bcp47, t, port.nowMs());

  if (event.kind === 'call') {
    const isError = event.outcome === 'error';

    return (
      <div
        className={nested ? styles.nestedEventRow : styles.streamRow}
        data-error={isError ? 'true' : undefined}
        data-testid={`activity-event-${event.id}`}
      >
        <Collapsible open={open} onOpenChange={setOpen}>
          <div className={styles.eventHead}>
            <CollapsibleTrigger asChild>
              <button type="button" className={styles.eventToggle}>
                <Icon
                  icon={ChevronRight}
                  size="s"
                  usage="slot"
                  className={open ? styles.chevronOpen : styles.chevron}
                />
                <Icon
                  icon={isError ? AlertCircle : Terminal}
                  size="s"
                  color={isError ? 'danger' : 'muted'}
                  usage="slot"
                />
                <Code className={styles.toolCode}>{event.tool ?? 'tool'}</Code>
                {event.target && (
                  <Text as="span" size="body-s" color="secondary" truncate>
                    {event.target}
                  </Text>
                )}
              </button>
            </CollapsibleTrigger>

            <div className={styles.eventMeta}>
              {isError && (
                <Badge size="s" status="danger">
                  {t('agents.activity.badgeFailed')}
                </Badge>
              )}
              <Text as="span" size="caption-l" color="muted">
                {event.agentName}
              </Text>
              {showSessionLink && event.sessionId && (
                <Link to={activityEpisodeRoute(event.sessionId)} className={styles.sessionLink}>
                  {sessionName ?? event.sessionId}
                </Link>
              )}
              {event.durationMs !== undefined && (
                <Text as="span" size="caption-l" color="subtle" className={styles.tabular}>
                  {event.durationMs} ms · {event.transport ?? 'mcp'}
                </Text>
              )}
              <Text as="span" size="caption-l" color="subtle" className={styles.tabular}>
                {relativeTime}
              </Text>
            </div>
          </div>

          <CollapsibleContent>
            <div className={styles.traceBody}>
              {event.errorMessage && (
                <div className={styles.traceSection}>
                  <Text as="span" size="caption-l" weight="semibold" color="danger">
                    {t('agents.activity.traceError')}
                  </Text>
                  <pre
                    className={`${styles.tracePre} unica-scrollbar unica-scrollbar--compact`}
                    tabIndex={0}
                  >
                    {event.errorMessage}
                  </pre>
                </div>
              )}
              {event.argsJson && (
                <div className={styles.traceSection}>
                  <Text as="span" size="caption-l" weight="semibold" color="muted">
                    {t('agents.activity.traceArgs')}
                  </Text>
                  <pre
                    className={`${styles.tracePre} unica-scrollbar unica-scrollbar--compact`}
                    tabIndex={0}
                  >
                    {event.argsJson}
                  </pre>
                </div>
              )}
              {event.resultJson && (
                <div className={styles.traceSection}>
                  <Text as="span" size="caption-l" weight="semibold" color="muted">
                    {t('agents.activity.traceResult')}
                  </Text>
                  <pre
                    className={`${styles.tracePre} unica-scrollbar unica-scrollbar--compact`}
                    tabIndex={0}
                  >
                    {event.resultJson}
                  </pre>
                </div>
              )}
            </div>
          </CollapsibleContent>
        </Collapsible>
      </div>
    );
  }

  if (event.kind === 'audit') {
    const hits = event.hits ?? [];
    const noHits = hits.length === 0;
    const AuditIcon =
      event.auditKind === 'recall' ? Brain : event.auditKind === 'open' ? BookOpen : Search;
    const auditLabel =
      event.auditKind === 'recall'
        ? t('agents.activity.auditRecall')
        : event.auditKind === 'open'
          ? t('agents.activity.auditOpen')
          : t('agents.activity.auditSearch');

    return (
      <div
        className={nested ? styles.nestedEventRow : styles.streamRow}
        data-testid={`activity-event-${event.id}`}
      >
        <Collapsible open={open} onOpenChange={setOpen}>
          <div className={styles.eventHead}>
            <CollapsibleTrigger asChild>
              <button type="button" className={styles.eventToggle}>
                <Icon
                  icon={ChevronRight}
                  size="s"
                  usage="slot"
                  className={open ? styles.chevronOpen : styles.chevron}
                />
                <Icon icon={AuditIcon} size="s" color="muted" usage="slot" />
                <Text as="span" size="caption-l" color="muted" className={styles.actionVerb}>
                  {auditLabel}
                </Text>
                <Text as="span" size="body-s" weight="medium" truncate>
                  {event.query ?? ''}
                </Text>
              </button>
            </CollapsibleTrigger>

            <div className={styles.eventMeta}>
              {noHits ? (
                <Badge size="s" status="warning">
                  {t('agents.activity.noResults')}
                </Badge>
              ) : (
                <Text as="span" size="caption-l" color="muted" className={styles.tabular}>
                  {t('agents.activity.hitsCount', { count: hits.length })}
                </Text>
              )}
              <Text as="span" size="caption-l" color="muted">
                {event.agentName}
              </Text>
              {showSessionLink && event.sessionId && (
                <Link to={activityEpisodeRoute(event.sessionId)} className={styles.sessionLink}>
                  {sessionName ?? event.sessionId}
                </Link>
              )}
              <Text as="span" size="caption-l" color="subtle" className={styles.tabular}>
                {relativeTime}
              </Text>
            </div>
          </div>

          <CollapsibleContent>
            <div className={styles.hitList}>
              {noHits ? (
                <Text as="span" size="caption-l" color="subtle">
                  {t('agents.activity.noResults')}
                </Text>
              ) : (
                hits.map((hit) => (
                  <div key={hit.noteId} className={styles.hitRow}>
                    <Link
                      to={hit.isMemory ? memoryNoteRoute(hit.noteId) : noteRoute(hit.noteId)}
                      className={styles.hitLink}
                    >
                      {hit.title}
                    </Link>
                    <span className={styles.hitScore}>{hit.score.toFixed(2)}</span>
                  </div>
                ))
              )}
            </div>
          </CollapsibleContent>
        </Collapsible>
      </div>
    );
  }

  const actionLabel =
    event.writeAction === 'deleted'
      ? t('agents.activity.writeDeleted')
      : event.writeAction === 'restored'
        ? t('agents.activity.writeRestored')
        : event.writeAction === 'changed'
          ? t('agents.activity.writeChanged')
          : event.isMemory
            ? t('agents.activity.writeWroteMemory')
            : t('agents.activity.writeWrote');

  const writeHref = event.noteId
    ? event.isMemory
      ? memoryNoteRoute(event.noteId)
      : noteRoute(event.noteId)
    : null;

  return (
    <div
      className={nested ? styles.nestedEventRow : styles.streamRow}
      data-testid={`activity-event-${event.id}`}
    >
      <div className={styles.eventHead}>
        <div className={styles.writeMain}>
          <span className={styles.chevronSpacer} aria-hidden="true" />
          <Icon icon={event.isMemory ? Brain : FileEdit} size="s" color="muted" usage="slot" />
          <Text as="span" size="caption-l" color="muted" className={styles.actionVerb}>
            {actionLabel}
          </Text>
          {writeHref && event.noteTitle ? (
            <Link to={writeHref} className={styles.hitLink}>
              {event.noteTitle}
            </Link>
          ) : (
            <Text as="span" size="body-s" color="secondary" truncate>
              {event.noteTitle ?? '—'}
            </Text>
          )}
        </div>

        <div className={styles.eventMeta}>
          <Text as="span" size="caption-l" color="muted">
            {event.agentName}
          </Text>
          {showSessionLink && event.sessionId && (
            <Link to={activityEpisodeRoute(event.sessionId)} className={styles.sessionLink}>
              {sessionName ?? event.sessionId}
            </Link>
          )}
          <Text as="span" size="caption-l" color="subtle" className={styles.tabular}>
            {relativeTime}
          </Text>
        </div>
      </div>
    </div>
  );
}
