import { createContext, use } from 'react';
import type { AbilityHome, AbilityKind, AbilityRecord, AgentMemoryNote } from '../../data/types.js';

export type AgentsExplorerDataset = 'roles' | 'skills' | 'memory' | 'sessions';

export interface AbilityEditorDraft {
  readonly mode: 'edit' | 'new';
  readonly preview: boolean;
  readonly kind: AbilityKind;
  readonly id?: string;
  readonly locator?: string;
  readonly title: string;
  readonly description: string;
  readonly bodyMarkdown: string;
  readonly home: AbilityHome;
  readonly space?: string;
  readonly projectSlug?: string;
  readonly allProjects: boolean;
  readonly projectSlugs: readonly string[];
  readonly attachedSkillIds: readonly string[];
  readonly dirty: boolean;
}

export interface MemoryEditorDraft {
  readonly id: string;
  readonly preview: boolean;
  readonly title: string;
  readonly summary: string;
  readonly bodyMarkdown: string;
  readonly dirty: boolean;
}

export interface AgentsStateValue {
  readonly explorerDataset: AgentsExplorerDataset;
  readonly explorerMode: 'natural' | 'manual';
  readonly revealNatural: (dataset: AgentsExplorerDataset) => void;
  readonly setManualDataset: (dataset: AgentsExplorerDataset) => void;

  readonly abilityDraft: AbilityEditorDraft | null;
  readonly startEditAbility: (ability: AbilityRecord) => void;
  readonly startNewAbility: (kind: AbilityKind, defaultSpace: string) => void;
  readonly updateAbilityDraft: (patch: Partial<AbilityEditorDraft>) => void;
  readonly setAbilityPreview: (preview: boolean) => void;
  readonly saveAbilityDraft: () => AbilityRecord | null;
  readonly cancelAbilityDraft: () => void;

  readonly memoryDraft: MemoryEditorDraft | null;
  readonly startEditMemory: (memory: AgentMemoryNote) => void;
  readonly updateMemoryDraft: (patch: Partial<MemoryEditorDraft>) => void;
  readonly setMemoryPreview: (preview: boolean) => void;
  readonly saveMemoryDraft: () => AgentMemoryNote | null;
  readonly cancelMemoryDraft: () => void;

  readonly installTarget: AbilityRecord | null;
  readonly setInstallTarget: (ability: AbilityRecord | null) => void;

  readonly deleteTarget: AbilityRecord | null;
  readonly setDeleteTarget: (ability: AbilityRecord | null) => void;
}

export const AgentsStateContext = createContext<AgentsStateValue | null>(null);

export function useAgentsState(): AgentsStateValue {
  const ctx = use(AgentsStateContext);
  if (!ctx) {
    throw new Error('useAgentsState must be used inside AgentsStateProvider.');
  }
  return ctx;
}
