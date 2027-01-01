import { useCallback, useMemo, useState, type ReactElement, type ReactNode } from 'react';
import { useSearchParams } from 'react-router';
import { useDataPort } from '../../data/ports.js';
import { isSafeFieldKey } from '../../data/safeRecord.js';
import type {
  FeedCols,
  FeedGroup,
  FeedResult,
  FeedSort,
  FeedViewMode,
  FolderEntry,
} from '../../data/types.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { FeedStateContext, type FeedFolderTreeNode, type FeedStateValue } from './feedContext.js';

const STORAGE_SORT = 'notarium:feed:sort';
const STORAGE_VIEW = 'notarium:feed:view';
const STORAGE_COLS = 'notarium:feed:cols';
const STORAGE_GROUP = 'notarium:feed:group';

function readPref<T extends string>(key: string, allowed: readonly T[], fallback: T): T {
  try {
    const raw = window.localStorage.getItem(key);
    if (raw && (allowed as readonly string[]).includes(raw)) {
      return raw as T;
    }
  } catch {
    // Ignore restricted storage environments.
  }
  return fallback;
}

function writePref(key: string, value: string): void {
  try {
    window.localStorage.setItem(key, value);
  } catch {
    // Ignore restricted storage environments.
  }
}

function readColsPref(): FeedCols {
  const raw = readPref(STORAGE_COLS, ['1', '3', '5'] as const, '3');
  return raw === '1' ? 1 : raw === '5' ? 5 : 3;
}

function buildFolderTree(folders: readonly FolderEntry[]): readonly FeedFolderTreeNode[] {
  const byParent = new Map<string, FolderEntry[]>();
  for (const folder of folders) {
    const list = byParent.get(folder.parentPath) ?? [];
    list.push(folder);
    byParent.set(folder.parentPath, list);
  }

  function build(parentPath: string): readonly FeedFolderTreeNode[] {
    const children = (byParent.get(parentPath) ?? [])
      .slice()
      .sort((a, b) => a.name.localeCompare(b.name));
    return children.map((folder) => ({
      path: folder.path,
      name: folder.name,
      count: folder.noteCount,
      children: build(folder.path),
    }));
  }

  return build('');
}

const EMPTY_FEED_RESULT: FeedResult = {
  items: [],
  total: 0,
  groups: [],
};

export function FeedProvider({
  enabled = true,
  children,
}: {
  readonly enabled?: boolean;
  readonly children: ReactNode;
}): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const [searchParams, setSearchParams] = useSearchParams();

  const [savedSort, setSavedSort] = useState<FeedSort>(() =>
    readPref(STORAGE_SORT, ['created', 'modified'] as const, 'modified'),
  );
  const [view, setViewState] = useState<FeedViewMode>(() =>
    readPref(STORAGE_VIEW, ['list', 'grid'] as const, 'grid'),
  );
  const [cols, setColsState] = useState<FeedCols>(() => readColsPref());
  const [group, setGroupState] = useState<FeedGroup>(() =>
    readPref(STORAGE_GROUP, ['off', 'day', 'week', 'month'] as const, 'off'),
  );

  const urlSort = searchParams.get('sort');
  const sort: FeedSort = urlSort === 'created' || urlSort === 'modified' ? urlSort : savedSort;

  const selectedFolders = useMemo(
    () => new Set(searchParams.getAll('folder').filter(Boolean)),
    [searchParams],
  );
  const selectedTags = useMemo(
    () =>
      new Set(
        searchParams
          .getAll('tag')
          .map((tag) => tag.toLowerCase())
          .filter(Boolean),
      ),
    [searchParams],
  );
  const selectedFields = useMemo<Readonly<Record<string, readonly string[]>>>(() => {
    const map = Object.create(null) as Record<string, string[]>;
    for (const raw of searchParams.getAll('field')) {
      const idx = raw.indexOf(':');
      if (idx <= 0) {
        continue;
      }
      const key = raw.slice(0, idx);
      const val = raw.slice(idx + 1);
      if (!val || !isSafeFieldKey(key)) {
        continue;
      }
      const list = Object.prototype.hasOwnProperty.call(map, key) ? map[key]! : [];
      if (!list.includes(val)) {
        list.push(val);
      }
      map[key] = list;
    }
    return map;
  }, [searchParams]);

  const favorite = searchParams.get('favorite') === '1';
  const q = searchParams.get('q') ?? '';
  const dateFrom = searchParams.get('from') ?? '';
  const dateTo = searchParams.get('to') ?? '';

  const updateParams = useCallback(
    (mutate: (next: URLSearchParams) => void) => {
      setSearchParams(
        (prev) => {
          const next = new URLSearchParams(prev);
          mutate(next);
          return next;
        },
        { replace: true },
      );
    },
    [setSearchParams],
  );

  const setSort = useCallback(
    (next: FeedSort) => {
      setSavedSort(next);
      writePref(STORAGE_SORT, next);
      updateParams((params) => {
        if (params.has('from') || params.has('to') || params.has('sort')) {
          params.set('sort', next);
        }
      });
    },
    [updateParams],
  );

  const setView = useCallback((next: FeedViewMode) => {
    setViewState(next);
    writePref(STORAGE_VIEW, next);
  }, []);

  const setCols = useCallback((next: FeedCols) => {
    setColsState(next);
    writePref(STORAGE_COLS, String(next));
  }, []);

  const setGroup = useCallback((next: FeedGroup) => {
    setGroupState(next);
    writePref(STORAGE_GROUP, next);
  }, []);

  const toggleFolder = useCallback(
    (path: string) => {
      updateParams((params) => {
        const current = params.getAll('folder').filter(Boolean);
        const next = current.includes(path)
          ? current.filter((item) => item !== path)
          : [...current, path];
        params.delete('folder');
        for (const entry of next) {
          params.append('folder', entry);
        }
      });
    },
    [updateParams],
  );

  const soloFolder = useCallback(
    (path: string) => {
      updateParams((params) => {
        params.delete('folder');
        params.append('folder', path);
      });
    },
    [updateParams],
  );

  const resetFolders = useCallback(() => {
    updateParams((params) => {
      params.delete('folder');
    });
  }, [updateParams]);

  const toggleTag = useCallback(
    (tag: string) => {
      const folded = tag.toLowerCase();
      updateParams((params) => {
        const current = params
          .getAll('tag')
          .map((item) => item.toLowerCase())
          .filter(Boolean);
        const next = current.includes(folded)
          ? current.filter((item) => item !== folded)
          : [...current, folded];
        params.delete('tag');
        for (const entry of next) {
          params.append('tag', entry);
        }
      });
    },
    [updateParams],
  );

  const clearTags = useCallback(() => {
    updateParams((params) => {
      params.delete('tag');
    });
  }, [updateParams]);

  const isFieldSelected = useCallback(
    (key: string, value: string) =>
      isSafeFieldKey(key) &&
      Object.prototype.hasOwnProperty.call(selectedFields, key) &&
      (selectedFields[key] ?? []).includes(value),
    [selectedFields],
  );

  const isFieldActive = useCallback(
    (key: string) =>
      isSafeFieldKey(key) &&
      Object.prototype.hasOwnProperty.call(selectedFields, key) &&
      (selectedFields[key]?.length ?? 0) > 0,
    [selectedFields],
  );

  const toggleField = useCallback(
    (key: string, value: string) => {
      const token = `${key}:${value}`;
      updateParams((params) => {
        const current = params.getAll('field');
        const next = current.includes(token)
          ? current.filter((item) => item !== token)
          : [...current, token];
        params.delete('field');
        for (const entry of next) {
          params.append('field', entry);
        }
      });
    },
    [updateParams],
  );

  const clearField = useCallback(
    (key: string) => {
      const prefix = `${key}:`;
      updateParams((params) => {
        const remaining = params.getAll('field').filter((item) => !item.startsWith(prefix));
        params.delete('field');
        for (const entry of remaining) {
          params.append('field', entry);
        }
      });
    },
    [updateParams],
  );

  const setFavorite = useCallback(
    (next: boolean) => {
      updateParams((params) => {
        if (next) {
          params.set('favorite', '1');
        } else {
          params.delete('favorite');
        }
      });
    },
    [updateParams],
  );

  const setQ = useCallback(
    (next: string) => {
      updateParams((params) => {
        if (next.trim()) {
          params.set('q', next);
        } else {
          params.delete('q');
        }
      });
    },
    [updateParams],
  );

  const setDateFrom = useCallback(
    (next: string) => {
      updateParams((params) => {
        if (next) {
          params.set('from', next);
          params.set('sort', sort);
        } else {
          params.delete('from');
        }
      });
    },
    [sort, updateParams],
  );

  const setDateTo = useCallback(
    (next: string) => {
      updateParams((params) => {
        if (next) {
          params.set('to', next);
          params.set('sort', sort);
        } else {
          params.delete('to');
        }
      });
    },
    [sort, updateParams],
  );

  const setDateRange = useCallback(
    (from: string, to: string) => {
      updateParams((params) => {
        if (from) {
          params.set('from', from);
        } else {
          params.delete('from');
        }
        if (to) {
          params.set('to', to);
        } else {
          params.delete('to');
        }
        if (from || to) {
          params.set('sort', sort);
        }
      });
    },
    [sort, updateParams],
  );

  const clearDateRange = useCallback(() => {
    updateParams((params) => {
      params.delete('from');
      params.delete('to');
    });
  }, [updateParams]);

  const clearAllFilters = useCallback(() => {
    updateParams((params) => {
      params.delete('folder');
      params.delete('tag');
      params.delete('field');
      params.delete('favorite');
      params.delete('q');
      params.delete('from');
      params.delete('to');
    });
  }, [updateParams]);

  const hasActiveFilters =
    selectedFolders.size > 0 ||
    selectedTags.size > 0 ||
    Object.keys(selectedFields).length > 0 ||
    favorite ||
    Boolean(q.trim() || dateFrom || dateTo);

  const tree = useMemo(() => {
    void dataVersion;
    return enabled ? port.getSpaceTree(space) : null;
  }, [dataVersion, enabled, port, space]);

  const folderTree = useMemo(() => buildFolderTree(tree?.folders ?? []), [tree]);

  const tagFacet = useMemo(() => {
    void dataVersion;
    return enabled ? port.getSpaceTags(space) : [];
  }, [dataVersion, enabled, port, space]);

  const fieldFacet = useMemo(() => {
    void dataVersion;
    return enabled ? port.getSpaceFieldFacets(space) : [];
  }, [dataVersion, enabled, port, space]);

  const declarations = useMemo(() => {
    void dataVersion;
    return enabled ? (port.getSpaceSettings(space)?.fields ?? []) : [];
  }, [dataVersion, enabled, port, space]);

  const favoriteCount = useMemo(() => {
    void dataVersion;
    return enabled ? port.getFavoriteIds(space).size : 0;
  }, [dataVersion, enabled, port, space]);

  const result = useMemo(() => {
    void dataVersion;
    if (!enabled) {
      return EMPTY_FEED_RESULT;
    }
    return port.queryFeed(space, {
      sort,
      group,
      folders: [...selectedFolders],
      tags: [...selectedTags],
      fields: selectedFields,
      favorite,
      q,
      dateFrom,
      dateTo,
    });
  }, [
    dataVersion,
    dateFrom,
    dateTo,
    enabled,
    favorite,
    group,
    port,
    q,
    selectedFields,
    selectedFolders,
    selectedTags,
    sort,
    space,
  ]);

  const stats = useMemo(
    () => ({
      total: tree?.stats.totalNotes ?? 0,
      week: tree?.stats.weekNotes ?? 0,
    }),
    [tree],
  );

  const value = useMemo<FeedStateValue>(
    () => ({
      sort,
      setSort,
      view,
      setView,
      cols,
      setCols,
      group,
      setGroup,
      selectedFolders,
      toggleFolder,
      soloFolder,
      resetFolders,
      selectedTags,
      toggleTag,
      clearTags,
      selectedFields,
      isFieldSelected,
      isFieldActive,
      toggleField,
      clearField,
      favorite,
      setFavorite,
      favoriteCount,
      q,
      setQ,
      dateFrom,
      dateTo,
      setDateFrom,
      setDateTo,
      setDateRange,
      clearDateRange,
      hasActiveFilters,
      clearAllFilters,
      stats,
      folderTree,
      tagFacet,
      fieldFacet,
      declarations,
      result,
    }),
    [
      clearAllFilters,
      clearDateRange,
      clearField,
      clearTags,
      cols,
      dateFrom,
      dateTo,
      declarations,
      favorite,
      favoriteCount,
      fieldFacet,
      folderTree,
      group,
      hasActiveFilters,
      isFieldActive,
      isFieldSelected,
      q,
      resetFolders,
      result,
      selectedFields,
      selectedFolders,
      selectedTags,
      setCols,
      setDateFrom,
      setDateRange,
      setDateTo,
      setFavorite,
      setGroup,
      setQ,
      setSort,
      setView,
      soloFolder,
      sort,
      stats,
      tagFacet,
      toggleField,
      toggleFolder,
      toggleTag,
      view,
    ],
  );

  return <FeedStateContext value={value}>{children}</FeedStateContext>;
}
