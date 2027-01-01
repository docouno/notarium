import { useOutletContext } from 'react-router';
import type {
  ActivityGroupMode,
  ActivityScope,
  SpaceActivity,
  SpaceDashboardSnapshot,
} from '../../data/types.js';

export interface DashboardOutletContext {
  readonly space: string;
  readonly snapshot: SpaceDashboardSnapshot;
  readonly scopedActivity: SpaceActivity;
  readonly scope: ActivityScope;
  readonly group: ActivityGroupMode;
  readonly setGroup: (next: ActivityGroupMode) => void;
}

export function useDashboardOutlet(): DashboardOutletContext {
  return useOutletContext<DashboardOutletContext>();
}
