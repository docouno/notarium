import { useState, type ReactElement } from 'react';
import { ActivityHeatmap } from './ActivityHeatmap.js';
import { ActivityTimeline } from './ActivityTimeline.js';
import { useDashboardOutlet } from './DashboardContext.js';
import styles from './Dashboard.module.css';

export function ActivitySurface(): ReactElement {
  const { space, scopedActivity, group, setGroup } = useDashboardOutlet();
  const [selectedDayBySpace, setSelectedDayBySpace] = useState<Record<string, string | null>>({});
  const saved = selectedDayBySpace[space];
  const selectedDay =
    saved && saved >= scopedActivity.from && saved <= scopedActivity.to ? saved : null;
  const selectedBucket = scopedActivity.days.find((d) => d.date === selectedDay);
  const selectDay = (next: string | null) =>
    setSelectedDayBySpace((current) => ({ ...current, [space]: next }));

  return (
    <div className={styles.surface} data-testid="dash-surface-activity">
      <ActivityHeatmap
        days={scopedActivity.days}
        from={scopedActivity.from}
        to={scopedActivity.to}
        selectedDay={selectedDay}
        onSelectDay={selectDay}
      />
      <ActivityTimeline
        space={space}
        events={scopedActivity.events}
        dayTotal={selectedBucket?.total ?? 0}
        group={group}
        onGroupChange={setGroup}
        selectedDay={selectedDay}
        onClearDay={() => selectDay(null)}
      />
    </div>
  );
}
