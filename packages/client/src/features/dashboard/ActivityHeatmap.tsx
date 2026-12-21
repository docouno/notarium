import { useMemo, useRef, type ReactElement } from 'react';
import { Card, CardBody, Icon, IconButton, Title } from '@docouno/unica';
import { CalendarHeatmap, type CalendarHeatmapDay } from '@docouno/unica/viz';
import { ChevronLeft, ChevronRight, History } from 'lucide-react';
import type { ActivityDayBucket } from '../../data/types.js';
import {
  formatIsoDay,
  formatMonthShort,
  formatWeekdayShort,
  useI18n,
  type TranslateFn,
} from '../../i18n/index.js';
import styles from './ActivityHeatmap.module.css';

function describeCell(cell: ActivityDayBucket, bcp47: string, t: TranslateFn): string {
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
  readonly onSelectDay: (day: string | null) => void;
}): ReactElement {
  const { bcp47, t } = useI18n();
  const grid = useMemo(() => {
    const buckets = new Map(days.map((entry) => [entry.date, entry]));
    const cells: CalendarHeatmapDay[] = [];
    let changes = 0;
    let activeDays = 0;
    for (let ms = Date.parse(from); ms <= Date.parse(to); ms += 86400000) {
      const date = new Date(ms).toISOString().slice(0, 10);
      const bucket = buckets.get(date);
      const count = bucket?.total ?? 0;
      changes += count;
      if (count) {
        activeDays++;
      }
      cells.push({
        date,
        count,
        description: bucket
          ? describeCell(bucket, bcp47, t)
          : t('dashboard.heatmap.noActivity', { day: formatIsoDay(date, bcp47) }),
      });
    }
    return { cells, changes, activeDays };
  }, [bcp47, days, from, to, t]);
  const index = grid.cells.findIndex((cell) => cell.date === selectedDay);
  const selected = grid.cells[index];
  const back = useRef<HTMLButtonElement>(null);
  const forward = useRef<HTMLButtonElement>(null);

  function stepTo(target: number) {
    const day = grid.cells[target];
    if (!day) {
      return;
    }
    // Keep focus on an available control when the current one becomes disabled.
    if (target === 0) {
      forward.current?.focus({ preventScroll: true });
    } else if (target === grid.cells.length - 1) {
      back.current?.focus({ preventScroll: true });
    }
    onSelectDay(day.date);
  }

  return (
    <Card size="m" variant="outline" data-testid="activity-heatmap">
      <CardBody>
        <Title as="h2" size="body-m" weight="medium" color="secondary" className={styles.heading}>
          <Icon icon={History} usage="slot" size="s" color="muted" />
          {t('dashboard.heatmap.changesInYear', { count: grid.changes })}
        </Title>
        <CalendarHeatmap
          label={t('dashboard.heatmap.gridAria')}
          locale={bcp47}
          days={grid.cells}
          weekdays={[1, 2, 3, 4, 5, 6, 0].map((day) => formatWeekdayShort(day, bcp47))}
          formatMonth={(date) => formatMonthShort(Number(date.slice(5, 7)) - 1, bcp47)}
          thresholds={[2, 3, 4]}
          value={selectedDay}
          onValueChange={onSelectDay}
          summary={t('dashboard.heatmap.activeDays', { count: grid.activeDays })}
        />
        {selected && (
          <div className={styles.inspector}>
            <IconButton
              size="s"
              variant="ghost"
              tone="neutral"
              aria-label={t('dashboard.heatmap.previousDay')}
              icon={ChevronLeft}
              ref={back}
              disabled={index === 0}
              onClick={() => stepTo(index - 1)}
            />
            <span aria-live="polite">
              {formatIsoDay(selected.date, bcp47)}
              <br />
              {t('dashboard.heatmap.changes', { count: selected.count })}
            </span>
            <IconButton
              size="s"
              variant="ghost"
              tone="neutral"
              aria-label={t('dashboard.heatmap.nextDay')}
              icon={ChevronRight}
              ref={forward}
              disabled={index === grid.cells.length - 1}
              onClick={() => stepTo(index + 1)}
            />
          </div>
        )}
      </CardBody>
    </Card>
  );
}
