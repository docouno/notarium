import { ActivityRow } from './ActivityRow.js';
import { useRef, useMemo, useState, type ReactElement } from 'react';
import { Link, Navigate, useNavigate, useParams, useSearchParams } from 'react-router';
import {
  StatusDot,
  ActiveFilterBar,
  Badge,
  Button,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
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
  SegmentedControl,
  Text,
  Title,
  useToast,
} from '@docouno/unica';
import { Copy, Download, ExternalLink, History, MoreVertical, Trash2 } from 'lucide-react';
import { activityEpisodeRoute, activityRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { AgentActivityEvent, AgentSessionRecord } from '../../data/types.js';
import { formatTimeAgo, useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { ActivityEventRow } from './ActivityEventRow.js';
import { AgentsLayout } from './AgentsLayout.js';
import styles from './Activity.module.css';

function filterEvents(
  events: readonly AgentActivityEvent[],
  params: URLSearchParams,
): readonly AgentActivityEvent[] {
  const outcome = params.get('outcome') ?? 'all';
  const show = params.get('show') ?? 'all';
  const tool = params.get('tool') ?? '';
  const agent = params.get('agent') ?? '';
  const retrieval = params.get('retrieval') ?? 'all';
  const q = (params.get('q') ?? '').trim().toLowerCase();

  return events.filter((ev) => {
    if (outcome === 'success' && ev.outcome !== 'success') {
      return false;
    }
    if (outcome === 'errors' && ev.outcome !== 'error') {
      return false;
    }
    if (show === 'reads') {
      const isRead = ev.kind === 'audit' || (ev.kind === 'call' && ev.category === 'read');
      if (!isRead) {
        return false;
      }
    }
    if (show === 'mutations') {
      const isMut = ev.kind === 'write' || (ev.kind === 'call' && ev.category === 'mutation');
      if (!isMut) {
        return false;
      }
    }
    if (tool && ev.tool !== tool) {
      return false;
    }
    if (agent && ev.agentName !== agent) {
      return false;
    }
    if (retrieval !== 'all' && (ev.kind !== 'audit' || ev.auditKind !== retrieval)) {
      return false;
    }
    if (q) {
      const hay =
        `${ev.query ?? ''} ${ev.target ?? ''} ${ev.noteTitle ?? ''} ${ev.tool ?? ''}`.toLowerCase();
      if (!hay.includes(q)) {
        return false;
      }
    }
    return true;
  });
}

function CountOfEvents({ count }: { count: number }) {
  const { t } = useI18n();
  return <bdi dir="auto">{t('agents.activity.eventCount', { count })}</bdi>;
}

function SessionEpisodeRow({
  session,
  events,
  allSessionEvents,
  filtered,
  nowMs,
  onOpenEpisode,
  onCopyTrace,
  onDownloadTrace,
  onRequestDelete,
}: {
  readonly session: AgentSessionRecord;
  readonly events: readonly AgentActivityEvent[];
  readonly allSessionEvents: readonly AgentActivityEvent[];
  readonly filtered: boolean;
  readonly nowMs: number;
  readonly onOpenEpisode: (sessionId: string) => void;
  readonly onCopyTrace: (
    session: AgentSessionRecord,
    events: readonly AgentActivityEvent[],
  ) => void;
  readonly onDownloadTrace: (
    session: AgentSessionRecord,
    events: readonly AgentActivityEvent[],
  ) => void;
  readonly onRequestDelete: (session: AgentSessionRecord) => void;
}): ReactElement {
  const { bcp47, t } = useI18n();

  const active = session.status === 'active';
  const state = active
    ? t('agents.activity.badgeActive')
    : session.status === 'archived'
      ? t('agents.activity.badgeArchived')
      : t('agents.activity.recentSession');
  const errors = events.filter((event) => event.outcome === 'error').length;
  const recent = filtered
    ? events.reduce(
        (max, event) => (Date.parse(event.timestamp) > Date.parse(max) ? event.timestamp : max),
        events[0]?.timestamp ?? session.updatedAt,
      )
    : session.updatedAt;
  return (
    <ActivityRow
      session
      data-testid={`activity-session-${session.id}`}
      media={
        <StatusDot
          active={active}
          status={active ? 'success' : 'neutral'}
          className={active ? undefined : styles.inactiveState}
          label={session.status === 'archived' ? undefined : state}
          title={state}
        />
      }
      label={<bdi>{session.name}</bdi>}
      supporting={
        <span className={styles.context}>
          <bdi>{session.agentName}</bdi>
          {session.status === 'archived' && (
            <Badge size="s">{t('agents.activity.badgeArchived')}</Badge>
          )}
          {session.automatic && <Badge size="s">{t('agents.activity.badgeAutomatic')}</Badge>}
          {session.forkedFromId && <Badge size="s">{t('agents.activity.badgeFork')}</Badge>}
        </span>
      }
      signal={
        errors ? (
          <Badge size="s" status="danger">
            <bdi dir="auto">{t('agents.activity.errorCount', { count: errors })}</bdi>
          </Badge>
        ) : undefined
      }
      meta={<bdi dir="auto">{formatTimeAgo(recent, bcp47, t, nowMs)}</bdi>}
      actions={
        <Menu>
          <MenuTrigger asChild>
            <IconButton
              size="s"
              variant="ghost"
              icon={MoreVertical}
              tone="neutral"
              aria-label={t('agents.activity.sessionActions', { name: session.name })}
            />
          </MenuTrigger>
          <MenuContent align="end">
            <MenuItem icon={ExternalLink} onClick={() => onOpenEpisode(session.id)}>
              {t('agents.activity.actionOpenEpisode')}
            </MenuItem>
            <MenuItem icon={Copy} onClick={() => onCopyTrace(session, allSessionEvents)}>
              {t('agents.activity.actionCopyTrace')}
            </MenuItem>
            <MenuItem icon={Download} onClick={() => onDownloadTrace(session, allSessionEvents)}>
              {t('agents.activity.actionDownloadTrace')}
            </MenuItem>
            <MenuSeparator />
            <MenuItem icon={Trash2} tone="danger" onClick={() => onRequestDelete(session)}>
              {t('agents.activity.actionDeleteSession')}
            </MenuItem>
          </MenuContent>
        </Menu>
      }
    >
      {events.length ? (
        <ul className={styles.branch} role="list" aria-label={session.name}>
          {events.map((ev) => (
            <ActivityEventRow
              key={ev.id}
              event={ev}
              showSessionLink={false}
              parentAgent={session.agentName}
            />
          ))}
        </ul>
      ) : (
        <Text as="p" size="body-xs" color="muted">
          {t('agents.activity.emptyTitle')}
        </Text>
      )}
    </ActivityRow>
  );
}

interface ActiveFilterPill {
  readonly key: string;
  readonly label: string;
  readonly onRemove: () => void;
}

export function ActivityPage(): ReactElement {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();

  const selected = searchParams.get('group');
  const group = selected === 'session' || selected === 'outside' ? selected : 'none';

  const outsideLabel = t('agents.activity.noSession');
  const outcome = searchParams.get('outcome') ?? 'all';
  const show = searchParams.get('show') ?? 'all';
  const tool = searchParams.get('tool') ?? '';
  const agent = searchParams.get('agent') ?? '';
  const retrieval = searchParams.get('retrieval') ?? 'all';
  const q = searchParams.get('q') ?? '';

  const [deleteTarget, setDeleteTarget] = useState<AgentSessionRecord | null>(null);

  const sessions = useMemo(() => {
    void dataVersion;
    return port.listAgentSessions();
  }, [dataVersion, port]);

  const sessionMap = useMemo(() => new Map(sessions.map((s) => [s.id, s.name])), [sessions]);

  const allEvents = useMemo(() => {
    void dataVersion;
    return port.listAgentEvents();
  }, [dataVersion, port]);

  const filteredEvents = useMemo(
    () => filterEvents(allEvents, searchParams),
    [allEvents, searchParams],
  );

  const outsideEvents = useMemo(
    () => filteredEvents.filter((ev) => ev.sessionId === null),
    [filteredEvents],
  );

  const setParam = (key: string, val: string, defaultVal: string): void => {
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        if (val === defaultVal) {
          next.delete(key);
        } else {
          next.set(key, val);
        }
        return next;
      },
      { replace: true },
    );
  };

  const clearFiltersOnly = (): void => {
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams();
        const group = prev.get('group');
        if (group === 'session' || group === 'outside') {
          next.set('group', group);
        }
        return next;
      },
      { replace: true },
    );
  };

  const resultRef = useRef<HTMLHeadingElement>(null);
  const activeFilterPills: ActiveFilterPill[] = [];
  if (outcome !== 'all') {
    activeFilterPills.push({
      key: 'outcome',
      label:
        outcome === 'errors'
          ? t('agents.activity.outcomeErrors')
          : t('agents.activity.outcomeSuccess'),
      onRemove: () => setParam('outcome', 'all', 'all'),
    });
  }
  if (show !== 'all') {
    activeFilterPills.push({
      key: 'show',
      label: show === 'reads' ? t('agents.activity.showReads') : t('agents.activity.showMutations'),
      onRemove: () => setParam('show', 'all', 'all'),
    });
  }
  if (tool) {
    activeFilterPills.push({
      key: 'tool',
      label: tool,
      onRemove: () => setParam('tool', '', ''),
    });
  }
  if (agent) {
    activeFilterPills.push({
      key: 'agent',
      label: agent,
      onRemove: () => setParam('agent', '', ''),
    });
  }
  if (retrieval !== 'all') {
    const retLabel =
      retrieval === 'recall'
        ? t('agents.activity.retrievalRecall')
        : retrieval === 'open'
          ? t('agents.activity.retrievalOpen')
          : t('agents.activity.retrievalSearch');
    activeFilterPills.push({
      key: 'retrieval',
      label: retLabel,
      onRemove: () => {
        setSearchParams(
          (prev) => {
            const next = new URLSearchParams(prev);
            next.delete('retrieval');
            if (!next.get('q')?.trim() && next.get('show') === 'reads') {
              next.delete('show');
            }
            return next;
          },
          { replace: true },
        );
      },
    });
  }
  if (q.trim()) {
    activeFilterPills.push({
      key: 'q',
      label: `"${q.trim()}"`,
      onRemove: () => {
        setSearchParams(
          (prev) => {
            const next = new URLSearchParams(prev);
            next.delete('q');
            if (!next.get('retrieval') && next.get('show') === 'reads') {
              next.delete('show');
            }
            return next;
          },
          { replace: true },
        );
      },
    });
  }

  const handleCopyTrace = (
    session: AgentSessionRecord,
    events: readonly AgentActivityEvent[],
  ): void => {
    const payload = JSON.stringify({ session, events }, null, 2);
    navigator.clipboard?.writeText(payload).catch(() => {});
    toast.show({
      title: t('agents.activity.toastTraceCopied'),
      description: session.name,
      status: 'info',
    });
  };

  const handleDownloadTrace = (
    session: AgentSessionRecord,
    events: readonly AgentActivityEvent[],
  ): void => {
    const payload = JSON.stringify({ session, events }, null, 2);
    const blob = new Blob([payload], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = `${session.id}-trace.json`;
    a.click();
    URL.revokeObjectURL(url);
    toast.show({
      title: t('agents.activity.toastTraceDownloaded'),
      description: a.download,
      status: 'info',
    });
  };

  const hasFilters = activeFilterPills.length > 0;
  const nowMs = port.nowMs();
  const visibleSessions = useMemo(() => {
    if (group !== 'session') {
      return [];
    }
    function bySession(rows: readonly AgentActivityEvent[]) {
      const groups = new Map<string, AgentActivityEvent[]>();
      for (const row of rows) {
        if (!row.sessionId) {
          continue;
        }
        const batch = groups.get(row.sessionId);
        if (batch) {
          batch.push(row);
        } else {
          groups.set(row.sessionId, [row]);
        }
      }
      return groups;
    }
    const visible = bySession(filteredEvents);
    const complete = hasFilters ? bySession(allEvents) : visible;
    const entries = sessions.map((session) => ({
      session,
      events: visible.get(session.id) ?? [],
      allSessionEvents: complete.get(session.id) ?? [],
    }));
    return hasFilters ? entries.filter((entry) => entry.events.length > 0) : entries;
  }, [allEvents, filteredEvents, hasFilters, sessions, group]);

  const shownEvents = group === 'outside' ? outsideEvents : filteredEvents;
  const empty = group === 'session' ? visibleSessions.length === 0 : shownEvents.length === 0;
  const emptyTitle =
    group === 'session'
      ? t('agents.activity.noSessionsFound')
      : group === 'outside'
        ? t('agents.activity.emptyOutside')
        : t('agents.activity.emptyTitle');
  return (
    <AgentsLayout>
      <div className={styles.page} data-testid="activity-page">
        <div className={styles.pageHead}>
          <div className={styles.pageHeadCopy}>
            <Title as="h1" tabIndex={-1} ref={resultRef} size="heading-l">
              {t('agents.activity.title')}
            </Title>
            <Text as="p" size="body-s" color="secondary">
              {t('agents.activity.subtitle')}
            </Text>
          </div>
        </div>

        <div className={styles.controlBar} data-testid="activity-controls">
          <SegmentedControl
            size="s"
            aria-label={t('agents.activity.groupLabel')}
            value={group}
            onValueChange={(next) => setParam('group', next, 'none')}
            items={[
              { value: 'none', label: t('agents.activity.groupNone') },
              { value: 'session', label: t('agents.activity.groupSession') },
              { value: 'outside', label: outsideLabel },
            ]}
          />

          <ActiveFilterBar
            groupLabel={t('feed.filters.heading')}
            data-testid="activity-active-filters"
            emptyFocusRef={resultRef}
            items={activeFilterPills.map(({ key, label }) => ({
              id: key,
              label,
              removeLabel: t('agents.abilities.resetFilters') + ' ' + label,
            }))}
            onRemove={(id) => activeFilterPills.find((p) => p.key === id)?.onRemove()}
            onClear={clearFiltersOnly}
            clearLabel={t('agents.abilities.clearFilters')}
          />
        </div>

        {empty ? (
          <Empty size="m" data-testid="activity-empty">
            <EmptyMedia icon={History} color="muted" />
            <EmptyTitle>{emptyTitle}</EmptyTitle>
            {hasFilters && (
              <EmptyDescription>{t('agents.activity.adjustFilters')}</EmptyDescription>
            )}
            {hasFilters && (
              <EmptyActions>
                <Button
                  size="s"
                  variant="secondary"
                  onClick={(event) => {
                    if (!event.detail) {
                      resultRef.current?.focus();
                    }
                    clearFiltersOnly();
                  }}
                >
                  {t('agents.abilities.clearFilters')}
                </Button>
              </EmptyActions>
            )}
          </Empty>
        ) : group === 'session' ? (
          <div className={styles.sessionList} data-testid="activity-sessions-list">
            <ul
              aria-label={t('agents.activity.groupSession')}
              className={styles.records}
              role="list"
            >
              {visibleSessions.map(({ session, events, allSessionEvents }) => (
                <SessionEpisodeRow
                  key={session.id}
                  session={session}
                  events={events}
                  allSessionEvents={allSessionEvents}
                  filtered={hasFilters}
                  nowMs={nowMs}
                  onOpenEpisode={(id) => {
                    Promise.resolve(navigate(activityEpisodeRoute(id))).catch(() => undefined);
                  }}
                  onCopyTrace={handleCopyTrace}
                  onDownloadTrace={handleDownloadTrace}
                  onRequestDelete={setDeleteTarget}
                />
              ))}
            </ul>
          </div>
        ) : (
          <ul
            key={group}
            aria-label={group === 'outside' ? outsideLabel : t('agents.activity.groupNone')}
            className={styles.records}
            role="list"
            data-testid={
              group === 'outside' ? 'activity-outside-timeline' : 'activity-flat-timeline'
            }
          >
            {shownEvents.map((ev) => (
              <ActivityEventRow
                key={ev.id}
                event={ev}
                showSessionLink={group !== 'outside'}
                sessionName={ev.sessionId ? sessionMap.get(ev.sessionId) : undefined}
              />
            ))}
          </ul>
        )}
      </div>

      <Modal
        open={Boolean(deleteTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setDeleteTarget(null);
          }
        }}
      >
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('agents.activity.deleteSessionTitle')}</ModalTitle>
            <ModalDescription>
              {t('agents.activity.deleteSessionBody', { name: deleteTarget?.name ?? '' })}
            </ModalDescription>
          </ModalHeader>
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="ghost">
                {t('common.actions.cancel')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="primary"
              tone="danger"
              onClick={() => {
                if (deleteTarget) {
                  port.deleteAgentSession(deleteTarget.id);
                  toast.show({
                    title: t('agents.activity.toastSessionDeleted'),
                    description: deleteTarget.name,
                    status: 'info',
                  });
                  setDeleteTarget(null);
                }
              }}
            >
              {t('agents.activity.deleteSessionConfirm')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </AgentsLayout>
  );
}

export function ActivityEpisodePage(): ReactElement {
  const { sessionId = '' } = useParams<{ sessionId: string }>();
  const [params] = useSearchParams();
  if (sessionId === 'outside') {
    const next = new URLSearchParams(params);
    next.set('group', 'outside');
    return <Navigate replace to={activityRoute() + '?' + next.toString()} />;
  }
  return <SessionDetail sessionId={sessionId} />;
}

function SessionDetail({ sessionId }: { sessionId: string }): ReactElement {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();

  const show = searchParams.get('show') ?? 'all';

  const session = useMemo(() => {
    void dataVersion;
    return port.getAgentSession(sessionId);
  }, [dataVersion, port, sessionId]);

  const rawEvents = useMemo(() => {
    void dataVersion;
    return port.listAgentEvents(sessionId);
  }, [dataVersion, port, sessionId]);

  const events = useMemo(() => filterEvents(rawEvents, searchParams), [rawEvents, searchParams]);

  if (!session) {
    return (
      <AgentsLayout>
        <Empty size="m" data-testid="activity-episode-not-found">
          <EmptyMedia icon={History} color="muted" />
          <EmptyTitle>{t('agents.activity.episodeNotFoundTitle')}</EmptyTitle>
          <EmptyDescription>{t('agents.activity.episodeNotFoundBody')}</EmptyDescription>
          <EmptyActions>
            <Button
              size="s"
              variant="secondary"
              onClick={() => {
                Promise.resolve(navigate(activityRoute())).catch(() => undefined);
              }}
            >
              {t('agents.activity.backToActivity')}
            </Button>
          </EmptyActions>
        </Empty>
      </AgentsLayout>
    );
  }

  return (
    <AgentsLayout>
      <div className={styles.page} data-testid="activity-episode-page">
        <div className={styles.episodeHeaderBlock}>
          <Text as="span" size="caption-l" color="muted" className={styles.eyebrow}>
            {t('agents.activity.episodeEyebrowSession')}
          </Text>
          <div className={styles.episodeTitleRow}>
            {session.status === 'active' && (
              <StatusDot
                status="success"
                className={styles.activeDot}
                label={t('agents.activity.badgeActive')}
                title={t('agents.activity.badgeActive')}
              />
            )}
            <Title as="h1" size="heading-l">
              {session.name}
            </Title>
            {session.automatic && (
              <Badge size="s" status="neutral">
                {t('agents.activity.badgeAutomatic')}
              </Badge>
            )}
          </div>
          {session && (
            <div className={styles.episodeSubRow}>
              <Text as="span" size="caption-l" color="secondary">
                <bdi>{session.agentName}</bdi>
              </Text>
              {session.forkedFromId && session.forkedFromName && (
                <Link
                  to={activityEpisodeRoute(session.forkedFromId)}
                  className={styles.sessionLink}
                >
                  {t('agents.activity.forkedFrom', { name: session.forkedFromName })}
                </Link>
              )}
            </div>
          )}
        </div>

        <div className={styles.controlBar}>
          <SegmentedControl
            size="s"
            aria-label={t('agents.activity.showLabel')}
            value={show}
            onValueChange={(next) => {
              setSearchParams(
                (prev) => {
                  const params = new URLSearchParams(prev);
                  if (next === 'all') {
                    params.delete('show');
                  } else {
                    params.set('show', next);
                    if (next === 'mutations') {
                      params.delete('retrieval');
                      params.delete('q');
                    }
                  }
                  return params;
                },
                { replace: true },
              );
            }}
            items={[
              { value: 'all', label: t('agents.activity.showAll') },
              { value: 'reads', label: t('agents.activity.showReads') },
              { value: 'mutations', label: t('agents.activity.showMutations') },
            ]}
          />
          <Text as="span" size="caption-l" color="muted" className={styles.tabular}>
            <CountOfEvents count={events.length} />
          </Text>
        </div>

        {events.length === 0 ? (
          <Empty size="m" data-testid="activity-episode-empty">
            <EmptyMedia icon={History} color="muted" />
            <EmptyTitle>{t('agents.activity.emptyTitle')}</EmptyTitle>
            <EmptyDescription>{t('agents.activity.emptyBody')}</EmptyDescription>
          </Empty>
        ) : (
          <ul aria-label={t('agents.activity.title')} className={styles.records} role="list">
            {events.map((ev) => (
              <ActivityEventRow
                key={ev.id}
                event={ev}
                showSessionLink={false}
                parentAgent={session.agentName}
              />
            ))}
          </ul>
        )}
      </div>
    </AgentsLayout>
  );
}
