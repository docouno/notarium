import { createContext, use } from 'react';
import type { SpaceSummary } from '../data/types.js';

export type ExplorerScope = 'files' | 'projects';

export interface WorkspaceContextValue {
  readonly space: string;
  readonly activeSpace: SpaceSummary;
  readonly spaces: readonly SpaceSummary[];
  readonly explorerScope: ExplorerScope;
  readonly setExplorerScope: (scope: ExplorerScope) => void;
  readonly expandedFolders: readonly string[];
  readonly setExpandedFolders: (keys: readonly string[]) => void;
  readonly dataVersion: number;
  readonly platform: string;
}

export const WorkspaceContext = createContext<WorkspaceContextValue | null>(null);

export function useWorkspace(): WorkspaceContextValue {
  const ctx = use(WorkspaceContext);
  if (!ctx) {
    throw new Error('useWorkspace must be used inside WorkspaceShell.');
  }
  return ctx;
}
