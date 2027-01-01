import { useCallback, useMemo, useState, type ReactElement, type ReactNode } from 'react';
import { useLocation } from 'react-router';
import { parseAppPath } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { AbilityKind, AbilityRecord, AgentMemoryNote } from '../../data/types.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import {
  AgentsStateContext,
  type AbilityEditorDraft,
  type AgentsExplorerDataset,
  type AgentsStateValue,
  type MemoryEditorDraft,
} from './agentsContext.js';

const STORAGE_PREFIX = 'notarium:agents-explorer:';
const VALID_DATASETS = new Set<string>(['roles', 'skills', 'memory', 'sessions']);

function naturalDatasetForPath(pathname: string): AgentsExplorerDataset {
  const parsed = parseAppPath(pathname);
  if (parsed.kind === 'memory') {
    return 'memory';
  }
  if (parsed.kind === 'agents') {
    if (parsed.sub.section === 'context') {
      return 'memory';
    }
    if (parsed.sub.section === 'activity') {
      return 'sessions';
    }
    return parsed.sub.kind === 'skill' ? 'skills' : 'roles';
  }
  return 'roles';
}

function readStoredExplorer(
  space: string,
): { readonly mode: 'natural' | 'manual'; readonly dataset: AgentsExplorerDataset } | null {
  try {
    const raw = window.localStorage.getItem(`${STORAGE_PREFIX}${space}`);
    if (!raw) {
      return null;
    }
    const parsed = JSON.parse(raw) as { mode?: unknown; dataset?: unknown };
    if (
      (parsed.mode === 'natural' || parsed.mode === 'manual') &&
      typeof parsed.dataset === 'string' &&
      VALID_DATASETS.has(parsed.dataset)
    ) {
      return { mode: parsed.mode, dataset: parsed.dataset as AgentsExplorerDataset };
    }
  } catch {
    // Ignore storage read failures.
  }
  return null;
}

function writeStoredExplorer(
  space: string,
  mode: 'natural' | 'manual',
  dataset: AgentsExplorerDataset,
): void {
  try {
    window.localStorage.setItem(`${STORAGE_PREFIX}${space}`, JSON.stringify({ mode, dataset }));
  } catch {
    // Ignore storage write failures.
  }
}

function extractHeadingTitle(markdown: string, fallback: string): string {
  const line = markdown
    .split('\n')
    .map((l) => l.trim())
    .find((l) => l.startsWith('# '));
  if (line) {
    const cleaned = line.slice(2).trim();
    if (cleaned) {
      return cleaned;
    }
  }
  return fallback;
}

export function AgentsStateProvider({ children }: { readonly children: ReactNode }): ReactElement {
  const port = useDataPort();
  const { space } = useWorkspace();
  const location = useLocation();

  const routeNatural = naturalDatasetForPath(location.pathname);

  const [explorerState, setExplorerState] = useState<{
    readonly space: string;
    readonly mode: 'natural' | 'manual';
    readonly dataset: AgentsExplorerDataset;
  }>(() => {
    const stored = readStoredExplorer(space);
    if (stored && stored.mode === 'manual') {
      return { space, mode: 'manual', dataset: stored.dataset };
    }
    return { space, mode: 'natural', dataset: routeNatural };
  });

  if (explorerState.space !== space) {
    const stored = readStoredExplorer(space);
    if (stored && stored.mode === 'manual') {
      setExplorerState({ space, mode: 'manual', dataset: stored.dataset });
    } else {
      setExplorerState({ space, mode: 'natural', dataset: routeNatural });
    }
  }

  const activeDataset: AgentsExplorerDataset =
    explorerState.mode === 'manual' ? explorerState.dataset : routeNatural;

  const revealNatural = useCallback(
    (dataset: AgentsExplorerDataset) => {
      setExplorerState({ space, mode: 'natural', dataset });
      writeStoredExplorer(space, 'natural', dataset);
    },
    [space],
  );

  const setManualDataset = useCallback(
    (dataset: AgentsExplorerDataset) => {
      setExplorerState({ space, mode: 'manual', dataset });
      writeStoredExplorer(space, 'manual', dataset);
    },
    [space],
  );

  const [abilityDraft, setAbilityDraft] = useState<AbilityEditorDraft | null>(null);
  const [memoryDraft, setMemoryDraft] = useState<MemoryEditorDraft | null>(null);
  const [installTarget, setInstallTarget] = useState<AbilityRecord | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<AbilityRecord | null>(null);
  const [draftPath, setDraftPath] = useState<string>(location.pathname);
  const [lastLocationKey, setLastLocationKey] = useState<string>(location.key);

  if (lastLocationKey !== location.key) {
    setLastLocationKey(location.key);
    const navState = location.state as { readonly revealNatural?: AgentsExplorerDataset } | null;
    if (navState?.revealNatural && VALID_DATASETS.has(navState.revealNatural)) {
      setExplorerState({ space, mode: 'natural', dataset: navState.revealNatural });
      writeStoredExplorer(space, 'natural', navState.revealNatural);
    }
  }

  if (draftPath !== location.pathname) {
    setDraftPath(location.pathname);
    const parsed = parseAppPath(location.pathname);
    if (
      abilityDraft &&
      (parsed.kind !== 'agents' || parsed.sub.section !== 'abilities' || parsed.sub.mode === 'list')
    ) {
      setAbilityDraft(null);
    }
    if (memoryDraft && parsed.kind !== 'memory') {
      setMemoryDraft(null);
    }
  }

  const startEditAbility = useCallback((ability: AbilityRecord) => {
    setAbilityDraft({
      mode: 'edit',
      preview: false,
      kind: ability.kind,
      id: ability.id,
      locator: ability.locator,
      title: ability.title,
      description: ability.description,
      bodyMarkdown: ability.bodyMarkdown,
      home: ability.home,
      ...(ability.space ? { space: ability.space } : {}),
      ...(ability.projectSlug ? { projectSlug: ability.projectSlug } : {}),
      allProjects: ability.allProjects,
      projectSlugs: [...ability.projectSlugs],
      attachedSkillIds: [...ability.attachedSkillIds],
      dirty: false,
    });
  }, []);

  const startNewAbility = useCallback((kind: AbilityKind, defaultSpace: string) => {
    const defaultTitle = kind === 'role' ? 'New role' : 'New skill';
    setAbilityDraft({
      mode: 'new',
      preview: false,
      kind,
      title: defaultTitle,
      description: '',
      bodyMarkdown: `# ${defaultTitle}\n\n`,
      home: 'personal',
      space: defaultSpace,
      allProjects: true,
      projectSlugs: [],
      attachedSkillIds: [],
      dirty: false,
    });
  }, []);

  const updateAbilityDraft = useCallback((patch: Partial<AbilityEditorDraft>) => {
    setAbilityDraft((prev) => {
      if (!prev) {
        return prev;
      }
      const nextBody = patch.bodyMarkdown ?? prev.bodyMarkdown;
      const derivedTitle =
        patch.title !== undefined
          ? patch.title
          : patch.bodyMarkdown !== undefined
            ? extractHeadingTitle(nextBody, prev.title)
            : prev.title;
      return {
        ...prev,
        ...patch,
        title: derivedTitle,
        dirty: true,
      };
    });
  }, []);

  const setAbilityPreview = useCallback((preview: boolean) => {
    setAbilityDraft((prev) => (prev ? { ...prev, preview } : prev));
  }, []);

  const saveAbilityDraft = useCallback((): AbilityRecord | null => {
    if (!abilityDraft) {
      return null;
    }
    const saved = port.saveAbility({
      ...(abilityDraft.id ? { id: abilityDraft.id } : {}),
      kind: abilityDraft.kind,
      title: extractHeadingTitle(abilityDraft.bodyMarkdown, abilityDraft.title),
      description: abilityDraft.description,
      bodyMarkdown: abilityDraft.bodyMarkdown,
      home: abilityDraft.home,
      ...(abilityDraft.space ? { space: abilityDraft.space } : {}),
      ...(abilityDraft.projectSlug ? { projectSlug: abilityDraft.projectSlug } : {}),
      allProjects: abilityDraft.allProjects,
      projectSlugs: abilityDraft.projectSlugs,
      attachedSkillIds: abilityDraft.attachedSkillIds,
    });
    setAbilityDraft(null);
    return saved;
  }, [abilityDraft, port]);

  const cancelAbilityDraft = useCallback(() => {
    setAbilityDraft(null);
  }, []);

  const startEditMemory = useCallback((memory: AgentMemoryNote) => {
    setMemoryDraft({
      id: memory.id,
      preview: false,
      title: memory.title,
      summary: memory.summary,
      bodyMarkdown: memory.bodyMarkdown,
      dirty: false,
    });
  }, []);

  const updateMemoryDraft = useCallback((patch: Partial<MemoryEditorDraft>) => {
    setMemoryDraft((prev) => {
      if (!prev) {
        return prev;
      }
      const nextBody = patch.bodyMarkdown ?? prev.bodyMarkdown;
      const derivedTitle =
        patch.title !== undefined
          ? patch.title
          : patch.bodyMarkdown !== undefined
            ? extractHeadingTitle(nextBody, prev.title)
            : prev.title;
      return {
        ...prev,
        ...patch,
        title: derivedTitle,
        dirty: true,
      };
    });
  }, []);

  const setMemoryPreview = useCallback((preview: boolean) => {
    setMemoryDraft((prev) => (prev ? { ...prev, preview } : prev));
  }, []);

  const saveMemoryDraft = useCallback((): AgentMemoryNote | null => {
    if (!memoryDraft) {
      return null;
    }
    const saved = port.saveMemoryNote(memoryDraft.id, {
      title: extractHeadingTitle(memoryDraft.bodyMarkdown, memoryDraft.title),
      summary: memoryDraft.summary,
      bodyMarkdown: memoryDraft.bodyMarkdown,
    });
    setMemoryDraft(null);
    return saved;
  }, [memoryDraft, port]);

  const cancelMemoryDraft = useCallback(() => {
    setMemoryDraft(null);
  }, []);

  const value = useMemo<AgentsStateValue>(
    () => ({
      explorerDataset: activeDataset,
      explorerMode: explorerState.mode,
      revealNatural,
      setManualDataset,
      abilityDraft,
      startEditAbility,
      startNewAbility,
      updateAbilityDraft,
      setAbilityPreview,
      saveAbilityDraft,
      cancelAbilityDraft,
      memoryDraft,
      startEditMemory,
      updateMemoryDraft,
      setMemoryPreview,
      saveMemoryDraft,
      cancelMemoryDraft,
      installTarget,
      setInstallTarget,
      deleteTarget,
      setDeleteTarget,
    }),
    [
      activeDataset,
      explorerState.mode,
      revealNatural,
      setManualDataset,
      abilityDraft,
      startEditAbility,
      startNewAbility,
      updateAbilityDraft,
      setAbilityPreview,
      saveAbilityDraft,
      cancelAbilityDraft,
      memoryDraft,
      startEditMemory,
      updateMemoryDraft,
      setMemoryPreview,
      saveMemoryDraft,
      cancelMemoryDraft,
      installTarget,
      deleteTarget,
    ],
  );

  return <AgentsStateContext value={value}>{children}</AgentsStateContext>;
}
