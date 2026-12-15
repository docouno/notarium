import { createContext, use } from 'react';
import type {
  DeclaredField,
  FeedCols,
  FeedGroup,
  FeedResult,
  FeedSort,
  FeedViewMode,
  FieldFacetEntry,
  TagFacetEntry,
} from '../../data/types.js';

export interface FeedFolderTreeNode {
  readonly path: string;
  readonly name: string;
  readonly count: number;
  readonly children: readonly FeedFolderTreeNode[];
}

export interface FeedStateValue {
  readonly sort: FeedSort;
  readonly setSort: (next: FeedSort) => void;
  readonly view: FeedViewMode;
  readonly setView: (next: FeedViewMode) => void;
  readonly cols: FeedCols;
  readonly setCols: (next: FeedCols) => void;
  readonly group: FeedGroup;
  readonly setGroup: (next: FeedGroup) => void;
  readonly selectedFolders: ReadonlySet<string>;
  readonly toggleFolder: (path: string) => void;
  readonly soloFolder: (path: string) => void;
  readonly resetFolders: () => void;
  readonly selectedTags: ReadonlySet<string>;
  readonly toggleTag: (tag: string) => void;
  readonly clearTags: () => void;
  readonly selectedFields: Readonly<Record<string, readonly string[]>>;
  readonly isFieldSelected: (key: string, value: string) => boolean;
  readonly isFieldActive: (key: string) => boolean;
  readonly toggleField: (key: string, value: string) => void;
  readonly clearField: (key: string) => void;
  readonly favorite: boolean;
  readonly setFavorite: (next: boolean) => void;
  readonly favoriteCount: number;
  readonly q: string;
  readonly setQ: (next: string) => void;
  readonly dateFrom: string;
  readonly dateTo: string;
  readonly setDateFrom: (next: string) => void;
  readonly setDateTo: (next: string) => void;
  readonly setDateRange: (from: string, to: string) => void;
  readonly clearDateRange: () => void;
  readonly hasActiveFilters: boolean;
  readonly clearAllFilters: () => void;
  readonly stats: { readonly total: number; readonly week: number };
  readonly folderTree: readonly FeedFolderTreeNode[];
  readonly tagFacet: readonly TagFacetEntry[];
  readonly fieldFacet: readonly FieldFacetEntry[];
  readonly declarations: readonly DeclaredField[];
  readonly result: FeedResult;
}

export const FeedStateContext = createContext<FeedStateValue | null>(null);

export function useFeedState(): FeedStateValue {
  const ctx = use(FeedStateContext);
  if (!ctx) {
    throw new Error('useFeedState must be used inside FeedProvider.');
  }
  return ctx;
}
