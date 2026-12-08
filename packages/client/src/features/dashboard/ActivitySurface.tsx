import { useState, type ReactElement } from 'react';
import { ActivityHeatmap } from './ActivityHeatmap.js';
import { ActivityTimeline } from './ActivityTimeline.js';
import { useDashboardOutlet } from './DashboardContext.js';
import styles from './Dashboard.module.css';

export function ActivitySurface(): ReactElement {
  const { space, scopedActivity, group, setGroup } = useDashboardOutlet();
  const [selectedDayBySpace, setSelectedDayBySpace] = useState<Record<string, string | null>>({});
  const selectedDay = selectedDayBySpace[space] ?? null;

  return (
    <div className={styles.surface} data-testid="dash-surface-activity">
      <ActivityHeatmap
        days={scopedActivity.days}
        from={scopedActivity.from}
        to={scopedActivity.to}
        selectedDay={selectedDay}
        onSelectDay={(day) =>
          setSelectedDayBySpace((current) => ({
            ...current,
            [space]: current[space] === day ? null : day,
          }))
        }
      />
      <ActivityTimeline
        space={space}
        events={scopedActivity.events}
        group={group}
        onGroupChange={setGroup}
        selectedDay={selectedDay}
        onClearDay={() =>
          setSelectedDayBySpace((current) => ({
            ...current,
            [space]: null,
          }))
        }
      />
    </div>
  );
}
