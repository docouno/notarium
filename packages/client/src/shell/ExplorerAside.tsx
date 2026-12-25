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
  VisuallyHidden,
} from '@docouno/unica';
import { useTreeDrag } from '@docouno/unica/dnd';
import {
  ChevronsDownUp,
  FileText,
  Folder,
  FolderKanban,
  FolderOpen,
  Kanban,
  Plus,
} from 'lucide-react';
import { effectiveSlug, folderRoute, noteRoute, parseAppPath } from '../app/routePaths.js';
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
    // Keep nested projects reachable exactly once, even below an ordinary folder.
    function projects(branch: FolderBranch): FolderBranch[] {
      return branch.folder.isProject ? [branch] : branch.children.flatMap(projects);
    }
    return {
      branches: rootBranches.flatMap(projects),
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
      key={`folder:${branch.folder.id}`}
      value={`folder:${branch.folder.id}`}
      label={branch.folder.name}
      icon={branch.folder.isProject ? FolderKanban : Folder}
      expandedIcon={FolderOpen}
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
  const {
    space,
    activeSpace,
    explorerScope,
    setExplorerScope,
    dataVersion,
    expandedFolders,
    setExpandedFolders,
  } = useWorkspace();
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

  const folderByKey = useMemo(
    () => new Map((tree?.folders ?? []).map((folder) => ['folder:' + folder.id, folder])),
    [tree],
  );
  const selectedFolder = activeFolderPath && folderByPath.get(activeFolderPath);
  const selectedTreeValue =
    parsed.kind === 'note' && !activeNote?.isFolderPage
      ? 'note:' + parsed.id
      : selectedFolder
        ? 'folder:' + selectedFolder.id
        : null;

  const isFavoritesRoute = parsed.kind === 'favorites';
  const effectiveTreeScope: ExplorerScope | 'favorites' = isFavoritesRoute
    ? 'favorites'
    : explorerScope;

  const { branches, rootNotes } = useMemo(
    () => buildFolderTree(tree?.folders ?? [], tree?.notes ?? [], effectiveTreeScope, favoriteIds),
    [effectiveTreeScope, favoriteIds, tree],
  );

  const projectFolders = useMemo(
    () => (tree?.folders ?? []).filter((folder) => folder.isProject),
    [tree],
  );

  const [receipt, setReceipt] = useState('');
  const drag = useTreeDrag({
    disabled: effectiveTreeScope !== 'files',
    canMove: ({ id, parentId }) => {
      const folder = folderByKey.get(id);
      if (!folder) {
        return true;
      }
      const parent = parentId ? folderByKey.get(parentId) : null;
      return !folderByPath.has(parent ? parent.path + '/' + folder.name : folder.name);
    },
    onMove: ({ id, parentId }) => {
      const parent = parentId ? folderByKey.get(parentId) : null;
      if (parentId && !parent) {
        return;
      }
      const path = parent?.path ?? '';
      const folder = folderByKey.get(id);
      if (folder) {
        const moved = port.moveFolder(space, folder.id, parent?.id ?? null);
        if (!moved) {
          return;
        }
        if (
          parsed.kind === 'files' &&
          (parsed.path === folder.path || parsed.path.startsWith(folder.path + '/'))
        ) {
          const pathname = folderRoute(space, moved.path + parsed.path.slice(folder.path.length));
          Promise.resolve(
            navigate(
              { pathname, search: location.search, hash: location.hash },
              { replace: true, flushSync: true },
            ),
          ).catch(() => undefined);
        }
        setReceipt(
          t('shell.explorer.moved', { title: folder.name, folder: path || activeSpace.name }),
        );
      } else {
        const note = port.moveNoteToFolder(id.slice('note:'.length), path);
        if (note) {
          setReceipt(
            t('shell.explorer.moved', { title: note.title, folder: path || activeSpace.name }),
          );
        }
      }
    },
  });

  function openPath(href: string, flushSync = false): void {
    // AppShell closes the narrow panel when the new path commits. Triggering
    // it early can close a panel the user has already opened again.
    if (location.pathname === href) {
      onNavigateComplete();
    }
    Promise.resolve(navigate(href, { flushSync })).catch(() => undefined);
  }

  // The explorer already has the folder. Resolve it before navigating so
  // a durable-link redirect cannot dismiss a newly reopened panel.
  function openFolder(path: string): void {
    const coverId = folderByPath.get(path)?.pageNoteId;
    const cover = coverId ? port.getNote(coverId) : null;
    if (cover && !cover.deleted) {
      openPath(noteRoute(cover.id, effectiveSlug(cover.slug, cover.title)));
    } else {
      // A move immediately after opening a path must see that path to rebase it.
      openPath(folderRoute(space, path), true);
    }
  }

  function handleActivate(value: string): void {
    const folder = folderByKey.get(value);
    if (folder) {
      if (value === selectedTreeValue && !expandedFolders.includes(value)) {
        setExpandedFolders([...expandedFolders, value]);
      }
      openFolder(folder.path);
      return;
    }
    if (value.startsWith('note:')) {
      const id = value.slice('note:'.length);
      const note = noteById.get(id);
      openPath(noteRoute(id, note ? effectiveSlug(note.slug, note.title) : undefined));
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
                <MenuItem key={project.path} onClick={() => openFolder(project.path)}>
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
          disabled={expandedFolders.length === 0}
          onClick={() => setExpandedFolders([])}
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
        drag={drag}
        truncate
        label={scopeHeading}
        aria-label={t('shell.explorer.treeAria', {
          space: activeSpace.name,
          scope: sectionLabel,
        })}
        actions={sectionActions}
        value={selectedTreeValue}
        expandedValues={expandedFolders}
        onExpandedValuesChange={setExpandedFolders}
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
      <VisuallyHidden role="status">{receipt}</VisuallyHidden>
    </AppShellAside>
  );
}
