import { useMemo, useState, type ReactElement } from 'react';
import { useLocation, useNavigate } from 'react-router';
import {
  AppShellAside,
  Empty,
  EmptyDescription,
  EmptyTitle,
  IconButton,
  Menu,
  MenuContent,
  MenuGroup,
  MenuItem,
  MenuLabel,
  MenuRadioGroup,
  MenuRadioItem,
  MenuSeparator,
  MenuTrigger,
  Tooltip,
  TreeItem,
  TreeView,
} from '@docouno/unica';
import { ChevronsDownUp, FileText, Folder, FolderKanban, Kanban, Plus } from 'lucide-react';
import {
  effectiveSlug,
  folderCrumbs,
  folderPageHref,
  folderRoute,
  noteRoute,
  parseAppPath,
} from '../app/routePaths.js';
import { useDataPort } from '../data/ports.js';
import type { FolderEntry, NoteSummary } from '../data/types.js';
import { useNoteEditor } from '../features/editor/noteEditorContext.js';
import { useI18n } from '../i18n/index.js';
import { SpaceSwitcher } from './SpaceSwitcher.js';
import { useWorkspace, type ExplorerScope } from './WorkspaceContext.js';
import styles from './ExplorerAside.module.css';

interface FolderBranch {
  readonly folder: FolderEntry;
  readonly children: FolderBranch[];
  readonly notes: NoteSummary[];
}

function buildFolderTree(
  folders: readonly FolderEntry[],
  notes: readonly NoteSummary[],
  scope: ExplorerScope | 'favorites',
  favoriteIds: ReadonlySet<string>,
): { readonly branches: readonly FolderBranch[]; readonly rootNotes: readonly NoteSummary[] } {
  const visibleNotes =
    scope === 'favorites' ? notes.filter((note) => favoriteIds.has(note.id)) : notes;

  const branchMap = new Map<string, FolderBranch>();
  for (const folder of folders) {
    branchMap.set(folder.path, { folder, children: [], notes: [] });
  }

  const rootBranches: FolderBranch[] = [];
  for (const folder of folders) {
    const branch = branchMap.get(folder.path);
    if (!branch) {
      continue;
    }
    if (folder.parentPath && branchMap.has(folder.parentPath)) {
      branchMap.get(folder.parentPath)?.children.push(branch);
    } else {
      rootBranches.push(branch);
    }
  }

  const rootNotes: NoteSummary[] = [];
  for (const note of visibleNotes) {
    if (note.folderPath && branchMap.has(note.folderPath)) {
      branchMap.get(note.folderPath)?.notes.push(note);
    } else {
      rootNotes.push(note);
    }
  }

  function pruneEmpty(branch: FolderBranch): FolderBranch | null {
    const prunedChildren = branch.children
      .map(pruneEmpty)
      .filter((child): child is FolderBranch => child !== null);
    if (branch.notes.length === 0 && prunedChildren.length === 0) {
      return null;
    }
    return {
      folder: branch.folder,
      children: prunedChildren,
      notes: branch.notes,
    };
  }

  if (scope === 'projects') {
    return {
      branches: rootBranches.filter((branch) => branch.folder.isProject),
      rootNotes: [],
    };
  }

  if (scope === 'favorites') {
    return {
      branches: rootBranches
        .map(pruneEmpty)
        .filter((branch): branch is FolderBranch => branch !== null),
      rootNotes,
    };
  }

  return { branches: rootBranches, rootNotes };
}

function countBranchNotes(branch: FolderBranch): number {
  return (
    branch.notes.length + branch.children.reduce((acc, child) => acc + countBranchNotes(child), 0)
  );
}

function renderBranch(branch: FolderBranch, usePrunedCount: boolean): ReactElement {
  const prunedCount = countBranchNotes(branch);

  return (
    <TreeItem
      key={`folder:${branch.folder.path}`}
      value={`folder:${branch.folder.path}`}
      label={branch.folder.name}
      icon={branch.folder.isProject ? FolderKanban : Folder}
      count={usePrunedCount ? prunedCount : branch.folder.noteCount || prunedCount}
      branch={branch.children.length === 0 && branch.notes.length === 0}
    >
      {branch.children.map((child) => renderBranch(child, usePrunedCount))}
      {branch.notes.map((note) => (
        <TreeItem
          key={`note:${note.id}`}
          value={`note:${note.id}`}
          label={note.title}
          icon={note.viewSummary ? Kanban : FileText}
        />
      ))}
    </TreeItem>
  );
}

export function ExplorerAside({
  onNavigateComplete,
}: {
  readonly onNavigateComplete: () => void;
}): ReactElement {
  const { space, activeSpace, explorerScope, setExplorerScope, dataVersion } = useWorkspace();
  const port = useDataPort();
  const navigate = useNavigate();
  const location = useLocation();
  const { startNewNote } = useNoteEditor();
  const { t } = useI18n();

  const tree = useMemo(() => {
    void dataVersion;
    return port.getSpaceTree(space);
  }, [dataVersion, port, space]);

  const favoriteIds = useMemo(() => {
    void dataVersion;
    return port.getFavoriteIds(space);
  }, [dataVersion, port, space]);

  const noteById = useMemo(
    () => new Map((tree?.notes ?? []).map((note) => [note.id, note])),
    [tree],
  );

  const folderByPath = useMemo(
    () => new Map((tree?.folders ?? []).map((folder) => [folder.path, folder])),
    [tree],
  );

  const parsed = parseAppPath(location.pathname);
  const activeNote = useMemo(() => {
    void dataVersion;
    return parsed.kind === 'note' ? port.getNote(parsed.id) : null;
  }, [dataVersion, parsed, port]);

  const activeFolderPath =
    parsed.kind === 'note'
      ? (activeNote?.folderPath ?? noteById.get(parsed.id)?.folderPath ?? null)
      : parsed.kind === 'files' && parsed.path
        ? parsed.path
        : null;

  const defaultExpanded = useMemo(() => {
    const set = new Set<string>(
      (tree?.folders ?? [])
        .filter((folder) => !folder.parentPath)
        .slice(0, 4)
        .map((folder) => `folder:${folder.path}`),
    );
    if (activeFolderPath) {
      for (const crumb of folderCrumbs(activeFolderPath)) {
        set.add(`folder:${crumb.path}`);
      }
    }
    return [...set];
  }, [activeFolderPath, tree]);

  const [expandedBySpace, setExpandedBySpace] = useState<Record<string, readonly string[]>>({});

  const selectedTreeValue =
    parsed.kind === 'note'
      ? activeNote?.isFolderPage && activeNote.folderPath
        ? `folder:${activeNote.folderPath}`
        : `note:${parsed.id}`
      : parsed.kind === 'files' && parsed.path
        ? `folder:${parsed.path}`
        : null;

  const revealKey = `${space}:${location.pathname}`;
  const [lastRevealKey, setLastRevealKey] = useState<string>(revealKey);

  const currentExpanded = expandedBySpace[space] ?? defaultExpanded;
  if (revealKey !== lastRevealKey) {
    setLastRevealKey(revealKey);
    if (activeFolderPath) {
      const ancestorKeys = folderCrumbs(activeFolderPath).map((crumb) => `folder:${crumb.path}`);
      const missing = ancestorKeys.filter((key) => !currentExpanded.includes(key));
      if (missing.length > 0) {
        setExpandedBySpace((prev) => ({
          ...prev,
          [space]: [...(prev[space] ?? defaultExpanded), ...missing],
        }));
      }
    }
  }

  const expandedValues = expandedBySpace[space] ?? defaultExpanded;

  const setExpanded = (next: readonly string[]): void => {
    setExpandedBySpace((current) => ({ ...current, [space]: next }));
  };

  const isFavoritesRoute = parsed.kind === 'favorites';
  const effectiveTreeScope: ExplorerScope | 'favorites' = isFavoritesRoute
    ? 'favorites'
    : explorerScope;

  const { branches, rootNotes } = useMemo(
    () => buildFolderTree(tree?.folders ?? [], tree?.notes ?? [], effectiveTreeScope, favoriteIds),
    [effectiveTreeScope, favoriteIds, tree],
  );

  const projectFolders = useMemo(
    () => (tree?.folders ?? []).filter((folder) => folder.isProject && !folder.parentPath),
    [tree],
  );

  function handleActivate(value: string): void {
    if (value.startsWith('folder:')) {
      const folderPath = value.slice('folder:'.length);
      const folder = folderByPath.get(folderPath);
      const href = folder ? folderPageHref(space, folder) : folderRoute(space, folderPath);
      Promise.resolve(navigate(href)).catch(() => undefined);
      onNavigateComplete();
      return;
    }
    if (value.startsWith('note:')) {
      const id = value.slice('note:'.length);
      const note = noteById.get(id);
      Promise.resolve(
        navigate(noteRoute(id, note ? effectiveSlug(note.slug, note.title) : undefined)),
      ).catch(() => undefined);
      onNavigateComplete();
    }
  }

  const sectionLabel =
    effectiveTreeScope === 'files'
      ? t('shell.explorer.scopeFiles')
      : effectiveTreeScope === 'projects'
        ? t('shell.explorer.scopeProjects')
        : t('shell.explorer.scopeFavorites');

  const spaceSwitcher = <SpaceSwitcher onNavigateComplete={onNavigateComplete} />;

  const scopeHeading = isFavoritesRoute ? (
    <span className={styles.scopeStatic} data-testid="explorer-favorites-heading">
      {sectionLabel}
    </span>
  ) : (
    <Menu size="s">
      <MenuTrigger asChild>
        <button
          type="button"
          className={styles.scopeButton}
          title={t('shell.explorer.scopeTooltip')}
          data-testid="explorer-scope-trigger"
        >
          {sectionLabel}
        </button>
      </MenuTrigger>
      <MenuContent align="start" aria-label={t('shell.explorer.scopeMenuAria')}>
        <MenuRadioGroup
          value={explorerScope}
          onValueChange={(next) => {
            if (next === 'files' || next === 'projects') {
              setExplorerScope(next);
            }
          }}
        >
          <MenuRadioItem value="files">{t('shell.explorer.scopeFiles')}</MenuRadioItem>
          <MenuRadioItem value="projects">{t('shell.explorer.scopeProjects')}</MenuRadioItem>
        </MenuRadioGroup>
        {projectFolders.length > 0 && (
          <>
            <MenuSeparator />
            <MenuGroup>
              <MenuLabel>{t('shell.explorer.scopeProjects')}</MenuLabel>
              {projectFolders.map((project) => (
                <MenuItem
                  key={project.path}
                  onClick={() => {
                    Promise.resolve(navigate(folderRoute(space, project.path))).catch(
                      () => undefined,
                    );
                    onNavigateComplete();
                  }}
                >
                  {project.name}
                </MenuItem>
              ))}
            </MenuGroup>
          </>
        )}
      </MenuContent>
    </Menu>
  );

  const sectionActions = (
    <>
      <Tooltip label={t('shell.explorer.collapseAll')}>
        <IconButton
          size="s"
          variant="ghost"
          icon={ChevronsDownUp}
          aria-label={t('shell.explorer.collapseAll')}
          disabled={expandedValues.length === 0}
          onClick={() => setExpanded([])}
          data-testid="explorer-collapse-all"
        />
      </Tooltip>
      <Tooltip label={t('shell.explorer.newNote')}>
        <IconButton
          size="s"
          variant="ghost"
          icon={Plus}
          aria-label={t('shell.explorer.newNote')}
          onClick={() => {
            startNewNote({
              space,
              ...(activeFolderPath ? { folderPath: activeFolderPath } : {}),
            });
            onNavigateComplete();
          }}
          data-testid="explorer-new-note"
        />
      </Tooltip>
    </>
  );

  return (
    <AppShellAside floatingHeader title={spaceSwitcher}>
      <TreeView
        truncate
        label={scopeHeading}
        aria-label={t('shell.explorer.treeAria', {
          space: activeSpace.name,
          scope: sectionLabel,
        })}
        actions={sectionActions}
        value={selectedTreeValue}
        expandedValues={expandedValues}
        onExpandedValuesChange={setExpanded}
        onActivate={handleActivate}
        emptyContent={
          <div className={styles.emptyTree}>
            <Empty size="s">
              <EmptyTitle as="h3">
                {effectiveTreeScope === 'favorites'
                  ? t('shell.explorer.emptyFavoritesTitle')
                  : t('shell.explorer.emptyTreeTitle')}
              </EmptyTitle>
              <EmptyDescription>
                {effectiveTreeScope === 'favorites'
                  ? t('shell.explorer.emptyFavoritesBody')
                  : t('shell.explorer.emptyTreeBody')}
              </EmptyDescription>
            </Empty>
          </div>
        }
      >
        {branches.map((branch) => renderBranch(branch, isFavoritesRoute))}
        {rootNotes.map((note) => (
          <TreeItem
            key={`note:${note.id}`}
            value={`note:${note.id}`}
            label={note.title}
            icon={FileText}
          />
        ))}
      </TreeView>
    </AppShellAside>
  );
}
