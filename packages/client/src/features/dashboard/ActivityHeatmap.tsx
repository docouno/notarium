import {
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type MouseEvent as ReactMouseEvent,
  type ReactElement,
} from 'react';
import {
  Card,
  CardAction,
  CardBody,
  CardHeader,
  CardTitle,
  Icon,
  Text,
  Tooltip,
} from '@docouno/unica';
import { History } from 'lucide-react';
import type { ActivityDayBucket } from '../../data/types.js';
import {
  formatIsoDay,
  formatMonthShort,
  formatWeekdayShort,
  useI18n,
  type TranslateFn,
} from '../../i18n/index.js';
import styles from './ActivityHeatmap.module.css';

interface HeatmapCell {
  readonly date: string | null;
  readonly total: number;
  readonly created: number;
  readonly edited: number;
  readonly restored: number;
  readonly deleted: number;
  readonly level: 0 | 1 | 2 | 3 | 4;
}

interface MonthAnchor {
  readonly label: string;
  readonly weekIndex: number;
}

function buildHeatmapGrid(
  days: readonly ActivityDayBucket[],
  fromIso: string,
  toIso: string,
  bcp47: string,
): {
  readonly weeks: readonly (readonly HeatmapCell[])[];
  readonly months: readonly MonthAnchor[];
  readonly totalEvents: number;
} {
  const byDate = new Map<string, ActivityDayBucket>(days.map((d) => [d.date, d]));
  let maxTotal = 0;
  let totalEvents = 0;
  for (const d of days) {
    if (d.total > maxTotal) {
      maxTotal = d.total;
    }
    totalEvents += d.total;
  }

  const startMs = Date.parse(`${fromIso}T00:00:00Z`);
  const endMs = Date.parse(`${toIso}T00:00:00Z`);
  const dayMs = 24 * 60 * 60 * 1000;

  const startDate = new Date(startMs);
  const leadingPad = startDate.getUTCDay(); // 0=Sun..6=Sat

  const flat: HeatmapCell[] = [];
  for (let p = 0; p < leadingPad; p += 1) {
    flat.push({
      date: null,
      total: 0,
      created: 0,
      edited: 0,
      restored: 0,
      deleted: 0,
      level: 0,
    });
  }

  for (let ms = startMs; ms <= endMs; ms += dayMs) {
    const iso = new Date(ms).toISOString().slice(0, 10);
    const bucket = byDate.get(iso);
    const total = bucket?.total ?? 0;
    let level: 0 | 1 | 2 | 3 | 4 = 0;
    if (total > 0 && maxTotal > 0) {
      const ratio = total / maxTotal;
      if (ratio <= 0.25) {
        level = 1;
      } else if (ratio <= 0.5) {
        level = 2;
      } else if (ratio <= 0.75) {
        level = 3;
      } else {
        level = 4;
      }
    }
    flat.push({
      date: iso,
      total,
      created: bucket?.created ?? 0,
      edited: bucket?.edited ?? 0,
      restored: bucket?.restored ?? 0,
      deleted: bucket?.deleted ?? 0,
      level,
    });
  }

  while (flat.length % 7 !== 0) {
    flat.push({
      date: null,
      total: 0,
      created: 0,
      edited: 0,
      restored: 0,
      deleted: 0,
      level: 0,
    });
  }

  const weeks: HeatmapCell[][] = [];
  for (let index = 0; index < flat.length; index += 7) {
    weeks.push(flat.slice(index, index + 7));
  }

  const months: MonthAnchor[] = [];
  let lastMonth = -1;
  weeks.forEach((week, weekIndex) => {
    const firstReal = week.find((cell) => cell.date !== null);
    if (!firstReal?.date) {
      return;
    }
    const month = Number(firstReal.date.slice(5, 7)) - 1;
    if (month !== lastMonth) {
      const previous = months[months.length - 1];
      if ((!previous || weekIndex - previous.weekIndex >= 3) && weekIndex <= weeks.length - 3) {
        months.push({ label: formatMonthShort(month, bcp47), weekIndex });
      }
      lastMonth = month;
    }
  });

  return { weeks, months, totalEvents };
}

/**
 * Snap cell and gap sizes to integer device pixels so the 52-week lattice stays
 * sharp under fractional OS display scaling or browser zoom. On compact mobile
 * containers the cell size floors at 10 CSS px and scrolls horizontally with the
 * newest weeks scrolled into view.
 */
function useDeviceSnappedGrid(weeksCount: number) {
  const scrollRef = useRef<HTMLDivElement>(null);
  const innerRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const scrollEl = scrollRef.current;
    const innerEl = innerRef.current;
    if (!scrollEl || !innerEl || weeksCount <= 0) {
      return;
    }
    const DOW_RAIL = 30;
    const GAP = 3;
    const MIN_CELL = 10;
    let raf = 0;

    const apply = (): void => {
      const dpr = window.devicePixelRatio || 1;
      const availableCss = scrollEl.clientWidth - DOW_RAIL;
      if (availableCss <= 0) {
        return;
      }
      const availableDevice = Math.floor(availableCss * dpr);
      const gapDevice = Math.max(1, Math.round(GAP * dpr));
      const minCellDevice = Math.round(MIN_CELL * dpr);
      const fittedDevice = Math.floor(
        (availableDevice - (weeksCount - 1) * gapDevice) / weeksCount,
      );
      const cellDevice = Math.max(minCellDevice, fittedDevice);
      innerEl.style.setProperty('--cell', `${cellDevice / dpr}px`);
      innerEl.style.setProperty('--gap', `${gapDevice / dpr}px`);
      if (fittedDevice < minCellDevice) {
        scrollEl.scrollLeft = scrollEl.scrollWidth;
      }
    };

    const schedule = (): void => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(apply);
    };

    apply();
    const observer = new ResizeObserver(schedule);
    observer.observe(scrollEl);
    return () => {
      observer.disconnect();
      cancelAnimationFrame(raf);
    };
  }, [weeksCount]);

  return { scrollRef, innerRef };
}

function describeCell(cell: HeatmapCell, bcp47: string, t: TranslateFn): string {
  if (!cell.date) {
    return '';
  }
  const day = formatIsoDay(cell.date, bcp47);
  if (cell.total === 0) {
    return t('dashboard.heatmap.noActivity', { day });
  }
  const breakdown: string[] = [];
  if (cell.created > 0) {
    breakdown.push(t('dashboard.heatmap.breakdownCreated', { count: cell.created }));
  }
  if (cell.edited > 0) {
    breakdown.push(t('dashboard.heatmap.breakdownEdited', { count: cell.edited }));
  }
  if (cell.restored > 0) {
    breakdown.push(t('dashboard.heatmap.breakdownRestored', { count: cell.restored }));
  }
  if (cell.deleted > 0) {
    breakdown.push(t('dashboard.heatmap.breakdownDeleted', { count: cell.deleted }));
  }
  return t('dashboard.heatmap.daySummary', {
    day,
    count: cell.total,
    breakdown: breakdown.join(', '),
  });
}

export function ActivityHeatmap({
  days,
  from,
  to,
  selectedDay,
  onSelectDay,
}: {
  readonly days: readonly ActivityDayBucket[];
  readonly from: string;
  readonly to: string;
  readonly selectedDay: string | null;
  readonly onSelectDay: (day: string) => void;
}): ReactElement {
  const { bcp47, t } = useI18n();
  const grid = useMemo(() => buildHeatmapGrid(days, from, to, bcp47), [bcp47, days, from, to]);
  const weekdayLabels = useMemo(
    () => [
      '',
      formatWeekdayShort(1, bcp47),
      '',
      formatWeekdayShort(3, bcp47),
      '',
      formatWeekdayShort(5, bcp47),
      '',
    ],
    [bcp47],
  );
  const { scrollRef, innerRef } = useDeviceSnappedGrid(grid.weeks.length);
  const [hovered, setHovered] = useState<{
    readonly anchor: HTMLElement;
    readonly label: string;
  } | null>(null);

  function handlePointerOver(event: ReactMouseEvent<HTMLDivElement>): void {
    const target = (event.target as HTMLElement).closest<HTMLElement>('[data-heat-label]');
    if (!target) {
      setHovered(null);
      return;
    }
    const label = target.dataset.heatLabel ?? '';
    if (hovered?.anchor !== target) {
      setHovered({ anchor: target, label });
    }
  }

  return (
    <Card size="m" variant="outline" data-testid="activity-heatmap">
      <CardHeader>
        <CardTitle as="h2" className={styles.heading}>
          <Icon icon={History} usage="slot" size="s" color="muted" />
          {t('dashboard.heatmap.title')}
        </CardTitle>
        <CardAction>
          <Text as="span" size="caption-l" color="muted" tabularNums className={styles.countText}>
            {t('dashboard.heatmap.changesInYear', { count: grid.totalEvents })}
          </Text>
        </CardAction>
      </CardHeader>

      <CardBody>
        <div
          ref={scrollRef}
          className={`${styles.scrollRegion} unica-scrollbar unica-scrollbar--compact`}
        >
          <div
            ref={innerRef}
            className={styles.inner}
            style={{ '--weeks': grid.weeks.length } as CSSProperties}
          >
            <div className={styles.months} aria-hidden="true">
              {grid.months.map((month) => (
                <span
                  key={`${month.label}-${month.weekIndex}`}
                  className={styles.monthLabel}
                  style={{ gridColumn: month.weekIndex + 1 }}
                >
                  {month.label}
                </span>
              ))}
            </div>

            <div className={styles.body}>
              <div className={styles.dows} aria-hidden="true">
                {weekdayLabels.map((label, index) => (
                  <span key={index}>{label}</span>
                ))}
              </div>

              <div
                className={styles.grid}
                role="grid"
                aria-label={t('dashboard.heatmap.gridAria')}
                onMouseOver={handlePointerOver}
                onMouseLeave={() => setHovered(null)}
              >
                {grid.weeks.map((week, weekIndex) => (
                  <div key={weekIndex} className={styles.week} role="row">
                    {week.map((cell, dayIndex) => {
                      if (!cell.date) {
                        return (
                          <span
                            key={`pad-${weekIndex}-${dayIndex}`}
                            role="gridcell"
                            className={styles.pad}
                            aria-hidden="true"
                          />
                        );
                      }
                      const label = describeCell(cell, bcp47, t);
                      const isSelected = selectedDay === cell.date;
                      return (
                        <button
                          key={cell.date}
                          type="button"
                          role="gridcell"
                          className={styles.cell}
                          data-level={cell.level}
                          data-selected={isSelected ? 'true' : undefined}
                          data-heat-label={label}
                          data-testid={cell.total > 0 ? 'heat-cell-active' : undefined}
                          aria-label={label}
                          aria-pressed={isSelected}
                          onClick={() => onSelectDay(cell.date as string)}
                        />
                      );
                    })}
                  </div>
                ))}
              </div>
            </div>
          </div>
        </div>

        <div className={styles.legend}>
          <Text as="span" size="caption-m" color="muted">
            {t('dashboard.heatmap.less')}
          </Text>
          {([0, 1, 2, 3, 4] as const).map((level) => (
            <span key={level} className={styles.legendCell} data-level={level} aria-hidden="true" />
          ))}
          <Text as="span" size="caption-m" color="muted">
            {t('dashboard.heatmap.more')}
          </Text>
        </div>

        <Tooltip
          anchor={hovered?.anchor ?? null}
          open={hovered !== null}
          label={hovered?.label ?? ''}
          side="top"
          onOpenChange={(next) => {
            if (!next) {
              setHovered(null);
            }
          }}
        />
      </CardBody>
    </Card>
  );
}
