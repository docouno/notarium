import { useMemo, useState, type ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Button,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Icon,
  SegmentedControl,
  Text,
  Title,
  type GlyphSource,
} from '@docouno/unica';
import {
  Bot,
  ChevronDown,
  ChevronRight,
  Folder,
  History,
  Pencil,
  Plus,
  Trash2,
  User,
  X,
} from 'lucide-react';
import { effectiveSlug, folderCrumbs, folderRoute, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { ActivityEvent, ActivityEventKind, ActivityGroupMode } from '../../data/types.js';
import {
  formatExactDateTime,
  formatIsoDay,
  formatTimeAgo,
  useI18n,
  type TranslationKey,
} from '../../i18n/index.js';
import styles from './ActivityTimeline.module.css';

const KIND_META: Record<
  ActivityEventKind,
  {
    readonly icon: GlyphSource;
    readonly verbKey: TranslationKey;
    readonly tone: 'success' | 'info' | 'warning' | 'danger';
  }
> = {
  created: { icon: Plus, verbKey: 'dashboard.timeline.verbCreated', tone: 'success' },
  edited: { icon: Pencil, verbKey: 'dashboard.timeline.verbEdited', tone: 'info' },
  restored: {
    icon: History,
    verbKey: 'dashboard.timeline.verbRestored',
    tone: 'warning',
  },
  deleted: { icon: Trash2, verbKey: 'dashboard.timeline.verbDeleted', tone: 'danger' },
};

function formatChurn(added: number | null, removed: number | null): string | null {
  const parts: string[] = [];
  if (added !== null && added > 0) {
    parts.push(`+${added}`);
  }
  if (removed !== null && removed > 0) {
    parts.push(`−${removed}`);
  }
  if (parts.length === 0 && (added !== null || removed !== null)) {
    return '+0 −0';
  }
  return parts.length > 0 ? parts.join(' ') : null;
}

function FolderBreadcrumbLinks({
  space,
  folderPath,
  emphasizeLast = false,
}: {
  readonly space: string;
  readonly folderPath: string | null;
  readonly emphasizeLast?: boolean;
}): ReactElement | null {
  if (!folderPath) {
    return null;
  }
  const crumbs = folderCrumbs(folderPath);
  if (crumbs.length === 0) {
    return null;
  }
  return (
    <span className={styles.crumbs}>
      {crumbs.map((crumb, index) => (
        <span key={crumb.path} className={styles.crumbSegment}>
          {index > 0 && (
            <span className={styles.sep} aria-hidden="true">
              /
            </span>
          )}
          <Link
            to={folderRoute(space, crumb.path)}
            className={
              emphasizeLast && index === crumbs.length - 1
                ? `${styles.crumbLink} ${styles.crumbSubject}`
                : styles.crumbLink
            }
          >
            {crumb.name}
          </Link>
        </span>
      ))}
    </span>
  );
}

function EventItem({
  event,
  space,
  nested = false,
}: {
  readonly event: ActivityEvent;
  readonly space: string;
  readonly nested?: boolean;
}): ReactElement {
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const nowMs = port.nowMs();
  const meta = KIND_META[event.kind];
  const churn = formatChurn(event.charsAdded, event.charsRemoved);
  const showAuthor = !event.author.mine || event.author.agent;

  return (
    <li
      className={nested ? `${styles.row} ${styles.rowNested}` : styles.row}
      data-testid="dashboard-activity-row"
    >
      <span
        className={nested ? `${styles.node} ${styles.nodeNested}` : styles.node}
        data-tone={meta.tone}
        aria-hidden="true"
      >
        <Icon icon={meta.icon} usage="slot" size="s" />
      </span>

      <div className={styles.rowBody}>
        <div className={styles.rowTop}>
          <div className={styles.rowPrimary}>
            {!nested && event.folderPath && (
              <>
                <FolderBreadcrumbLinks space={space} folderPath={event.folderPath} />
                <span className={styles.sep} aria-hidden="true">
                  /
                </span>
              </>
            )}
            {event.kind === 'deleted' ? (
              <Text as="span" size="body-s" color="muted">
                {event.title}
              </Text>
            ) : (
              <Link
                to={noteRoute(event.noteId, effectiveSlug(event.slug, event.title))}
                className={styles.noteLink}
              >
                {event.title}
              </Link>
            )}
          </div>
          <time
            className={styles.time}
            dateTime={event.at}
            title={formatExactDateTime(event.at, bcp47, t)}
          >
            {formatTimeAgo(event.at, bcp47, t, nowMs)}
          </time>
        </div>

        <div className={styles.rowMeta}>
          <Text as="span" size="caption-l" color="muted">
            {t(meta.verbKey)}
          </Text>
          {churn && <span className={styles.churn}>{churn}</span>}
          {showAuthor && (
            <span className={styles.actor}>
              <Icon icon={event.author.agent ? Bot : User} usage="slot" size="s" color="muted" />
              <span>{event.author.displayName}</span>
            </span>
          )}
        </div>
      </div>
    </li>
  );
}

interface NoteGroup {
  readonly noteId: string;
  readonly title: string;
  readonly slug: string;
  readonly folderPath: string | null;
  readonly latest: ActivityEvent;
  readonly events: readonly ActivityEvent[];
  readonly totalAdded: number;
  readonly totalRemoved: number;
}

interface FolderGroup {
  readonly key: string;
  readonly folderPath: string | null;
  readonly label: string;
  readonly latestAt: string;
  readonly notes: readonly NoteGroup[];
  readonly eventCount: number;
  readonly totalAdded: number;
  readonly totalRemoved: number;
}

function groupByNote(events: readonly ActivityEvent[]): readonly NoteGroup[] {
  const map = new Map<string, ActivityEvent[]>();
  for (const ev of events) {
    const bucket = map.get(ev.noteId);
    if (bucket) {
      bucket.push(ev);
    } else {
      map.set(ev.noteId, [ev]);
    }
  }
  const groups: NoteGroup[] = [];
  for (const [noteId, items] of map) {
    const latest = items[0];
    if (!latest) {
      continue;
    }
    let totalAdded = 0;
    let totalRemoved = 0;
    for (const item of items) {
      totalAdded += item.charsAdded ?? 0;
      totalRemoved += item.charsRemoved ?? 0;
    }
    groups.push({
      noteId,
      title: latest.title,
      slug: latest.slug,
      folderPath: latest.folderPath,
      latest,
      events: items,
      totalAdded,
      totalRemoved,
    });
  }
  return groups;
}

function groupByFolder(
  noteGroups: readonly NoteGroup[],
  removedLabel: string,
  rootLabel: string,
): readonly FolderGroup[] {
  const map = new Map<string, NoteGroup[]>();
  for (const ng of noteGroups) {
    const key = ng.folderPath === null ? '__deleted__' : ng.folderPath || '__root__';
    const bucket = map.get(key);
    if (bucket) {
      bucket.push(ng);
    } else {
      map.set(key, [ng]);
    }
  }
  const groups: FolderGroup[] = [];
  for (const [key, notes] of map) {
    const first = notes[0];
    if (!first) {
      continue;
    }
    let eventCount = 0;
    let totalAdded = 0;
    let totalRemoved = 0;
    for (const n of notes) {
      eventCount += n.events.length;
      totalAdded += n.totalAdded;
      totalRemoved += n.totalRemoved;
    }
    groups.push({
      key,
      folderPath: first.folderPath,
      label:
        first.folderPath === null
          ? removedLabel
          : first.folderPath === ''
            ? rootLabel
            : first.folderPath,
      latestAt: first.latest.at,
      notes,
      eventCount,
      totalAdded,
      totalRemoved,
    });
  }
  return groups;
}

export function ActivityTimeline({
  space,
  events,
  group,
  onGroupChange,
  selectedDay,
  dayTotal,
  onClearDay,
}: {
  readonly space: string;
  readonly events: readonly ActivityEvent[];
  readonly group: ActivityGroupMode;
  readonly onGroupChange: (next: ActivityGroupMode) => void;
  readonly selectedDay: string | null;
  readonly dayTotal: number;
  readonly onClearDay: () => void;
}): ReactElement {
  const port = useDataPort();
  const { bcp47, t } = useI18n();
  const nowMs = port.nowMs();
  const [expandedKeys, setExpandedKeys] = useState<ReadonlySet<string>>(() => new Set());

  const groupOptions = useMemo(
    () =>
      [
        { value: 'note', label: t('dashboard.timeline.groupNote') },
        { value: 'folder', label: t('dashboard.timeline.groupFolder') },
        { value: 'events', label: t('dashboard.timeline.groupEvents') },
      ] as const,
    [t],
  );

  const filteredEvents = useMemo(
    () => (selectedDay ? events.filter((ev) => ev.day === selectedDay) : events),
    [events, selectedDay],
  );

  const noteGroups = useMemo(() => groupByNote(filteredEvents), [filteredEvents]);
  const folderGroups = useMemo(
    () =>
      groupByFolder(
        noteGroups,
        t('dashboard.timeline.removedNotes'),
        t('dashboard.timeline.workspaceRoot'),
      ),
    [noteGroups, t],
  );

  function toggleExpanded(key: string): void {
    setExpandedKeys((prev) => {
      const next = new Set(prev);
      if (next.has(key)) {
        next.delete(key);
      } else {
        next.add(key);
      }
      return next;
    });
  }

  return (
    <section
      className={styles.section}
      aria-label={t('dashboard.timeline.sectionAria')}
      data-testid="activity-timeline"
    >
      <div className={styles.header}>
        <div className={styles.headerTitle}>
          <Icon icon={History} usage="slot" size="s" color="muted" />
          <Title as="h2" size="body-m" weight="semibold" color="muted" className={styles.eyebrow}>
            {selectedDay
              ? t('dashboard.timeline.changesOnDay', { day: formatIsoDay(selectedDay, bcp47) })
              : t('dashboard.timeline.title')}
          </Title>
          {selectedDay && (
            <Button
              size="s"
              variant="ghost"
              tone="neutral"
              iconLeft={X}
              onClick={onClearDay}
              data-testid="clear-day-filter"
            >
              {t('dashboard.timeline.clearDay')}
            </Button>
          )}
        </div>

        <SegmentedControl
          aria-label={t('dashboard.timeline.groupByAria')}
          size="s"
          value={group}
          onValueChange={(next) => {
            if (next === 'note' || next === 'folder' || next === 'events') {
              onGroupChange(next);
            }
          }}
          items={groupOptions}
        />
      </div>

      {filteredEvents.length === 0 ? (
        <div className={styles.emptyWrap}>
          <Empty size="s">
            <EmptyMedia icon={History} color="muted" />
            <EmptyTitle as="h3">
              {selectedDay && dayTotal > 0
                ? t('dashboard.heatmap.changes', { count: dayTotal })
                : selectedDay
                  ? t('dashboard.timeline.emptyDayTitle')
                  : t('dashboard.timeline.emptyAllTitle')}
            </EmptyTitle>
            <EmptyDescription>
              {selectedDay && dayTotal > 0
                ? t('dashboard.heatmap.summaryOnlyBody')
                : selectedDay
                  ? t('dashboard.timeline.emptyDayBody')
                  : t('dashboard.timeline.emptyAllBody')}
            </EmptyDescription>
            {selectedDay && (
              <EmptyActions>
                <Button size="s" variant="secondary" tone="neutral" onClick={onClearDay}>
                  {t('dashboard.timeline.showAllChanges')}
                </Button>
              </EmptyActions>
            )}
          </Empty>
        </div>
      ) : group === 'events' ? (
        <ol className={styles.list}>
          {filteredEvents.map((event) => (
            <EventItem key={event.id} event={event} space={space} />
          ))}
        </ol>
      ) : group === 'note' ? (
        <ol className={styles.list}>
          {noteGroups.map((ng) => {
            if (ng.events.length === 1) {
              return <EventItem key={ng.latest.id} event={ng.latest} space={space} />;
            }
            const key = `note:${ng.noteId}`;
            const expanded = expandedKeys.has(key);
            const meta = KIND_META[ng.latest.kind];
            const churn = formatChurn(ng.totalAdded, ng.totalRemoved);
            return (
              <li key={key} className={styles.groupRow} data-testid="dashboard-activity-group">
                <div className={styles.row}>
                  <span className={styles.node} data-tone={meta.tone} aria-hidden="true">
                    <Icon icon={meta.icon} usage="slot" size="s" />
                  </span>
                  <div className={styles.rowBody}>
                    <div className={styles.rowTop}>
                      <div className={styles.rowPrimary}>
                        {ng.folderPath && (
                          <>
                            <FolderBreadcrumbLinks space={space} folderPath={ng.folderPath} />
                            <span className={styles.sep} aria-hidden="true">
                              /
                            </span>
                          </>
                        )}
                        <Link
                          to={noteRoute(ng.noteId, effectiveSlug(ng.slug, ng.title))}
                          className={styles.noteLink}
                        >
                          {ng.title}
                        </Link>
                      </div>
                      <time
                        className={styles.time}
                        dateTime={ng.latest.at}
                        title={formatExactDateTime(ng.latest.at, bcp47, t)}
                      >
                        {formatTimeAgo(ng.latest.at, bcp47, t, nowMs)}
                      </time>
                    </div>

                    <div className={styles.rowMeta}>
                      <button
                        type="button"
                        className={styles.expandToggle}
                        aria-expanded={expanded}
                        aria-label={t(
                          expanded
                            ? 'dashboard.timeline.collapseNoteAria'
                            : 'dashboard.timeline.expandNoteAria',
                          { count: ng.events.length, title: ng.title },
                        )}
                        onClick={() => toggleExpanded(key)}
                        data-testid="activity-expand-toggle"
                      >
                        <Icon icon={expanded ? ChevronDown : ChevronRight} usage="slot" size="s" />
                        <span>
                          {t('dashboard.timeline.changesCount', { count: ng.events.length })}
                        </span>
                      </button>
                      <Text as="span" size="caption-l" color="muted">
                        {t('dashboard.timeline.latestVerb', { verb: t(meta.verbKey) })}
                      </Text>
                      {churn && <span className={styles.churn}>{churn}</span>}
                    </div>
                  </div>
                </div>

                {expanded && (
                  <ol className={styles.nestedList}>
                    {ng.events.map((ev) => (
                      <EventItem key={ev.id} event={ev} space={space} nested />
                    ))}
                  </ol>
                )}
              </li>
            );
          })}
        </ol>
      ) : (
        <ol className={styles.list}>
          {folderGroups.map((fg) => {
            const key = `folder:${fg.key}`;
            const expanded = expandedKeys.has(key);
            const churn = formatChurn(fg.totalAdded, fg.totalRemoved);
            return (
              <li key={key} className={styles.groupRow} data-testid="dashboard-activity-folder">
                <div className={styles.row}>
                  <span className={styles.node} data-tone="neutral" aria-hidden="true">
                    <Icon icon={Folder} usage="slot" size="s" />
                  </span>
                  <div className={styles.rowBody}>
                    <div className={styles.rowTop}>
                      <div className={styles.rowPrimary}>
                        {fg.folderPath ? (
                          <FolderBreadcrumbLinks
                            space={space}
                            folderPath={fg.folderPath}
                            emphasizeLast
                          />
                        ) : (
                          <Text as="span" size="body-s" weight="medium" color="secondary">
                            {fg.label}
                          </Text>
                        )}
                      </div>
                      <time
                        className={styles.time}
                        dateTime={fg.latestAt}
                        title={formatExactDateTime(fg.latestAt, bcp47, t)}
                      >
                        {formatTimeAgo(fg.latestAt, bcp47, t, nowMs)}
                      </time>
                    </div>

                    <div className={styles.rowMeta}>
                      <button
                        type="button"
                        className={styles.expandToggle}
                        aria-expanded={expanded}
                        aria-label={t(
                          expanded
                            ? 'dashboard.timeline.collapseFolderAria'
                            : 'dashboard.timeline.expandFolderAria',
                          { count: fg.notes.length, label: fg.label },
                        )}
                        onClick={() => toggleExpanded(key)}
                        data-testid="activity-expand-toggle"
                      >
                        <Icon icon={expanded ? ChevronDown : ChevronRight} usage="slot" size="s" />
                        <span>
                          {t('dashboard.timeline.folderSummary', {
                            notes: t('dashboard.timeline.notesCount', { count: fg.notes.length }),
                            changes: t('dashboard.timeline.changesCount', { count: fg.eventCount }),
                          })}
                        </span>
                      </button>
                      {churn && <span className={styles.churn}>{churn}</span>}
                    </div>
                  </div>
                </div>

                {expanded && (
                  <ol className={styles.nestedList}>
                    {fg.notes.flatMap((n) =>
                      n.events.map((ev) => (
                        <EventItem key={ev.id} event={ev} space={space} nested />
                      )),
                    )}
                  </ol>
                )}
              </li>
            );
          })}
        </ol>
      )}
    </section>
  );
}
