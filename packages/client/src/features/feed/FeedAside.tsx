import { useRef, useMemo, useState, type ReactElement } from 'react';
import {
  FilterSection,
  StatTile,
  AppShellAside,
  type AppShellPresentation,
  Button,
  Checkbox,
  Chip,
  ContextMenu,
  ContextMenuTrigger,
  DateRangePicker,
  Divider,
  Icon,
  Input,
  MenuContent,
  MenuItem,
  MenuSeparator,
  Text,
} from '@docouno/unica';
import { ChevronDown, ChevronRight, Crosshair, Eye, EyeOff, Search, X } from 'lucide-react';
import type { TagFacetEntry } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import { useFeedState, type FeedFolderTreeNode } from './feedContext.js';
import styles from './FeedAside.module.css';

interface TagTreeNode {
  readonly tag: string;
  readonly label: string;
  readonly count: number;
  readonly children: readonly TagTreeNode[];
}

function buildTagTree(entries: readonly TagFacetEntry[]): readonly TagTreeNode[] {
  interface MutableNode {
    tag: string;
    label: string;
    count: number;
    children: MutableNode[];
  }
  const map = new Map<string, MutableNode>();
  const roots: MutableNode[] = [];

  for (const entry of entries) {
    const node: MutableNode = {
      tag: entry.tag,
      label: entry.label,
      count: entry.count,
      children: [],
    };
    map.set(entry.tag, node);
    const slashIdx = entry.tag.lastIndexOf('/');
    if (slashIdx > 0) {
      const parent = map.get(entry.tag.slice(0, slashIdx));
      if (parent) {
        parent.children.push(node);
        continue;
      }
    }
    roots.push(node);
  }

  function sortNodes(list: MutableNode[]): void {
    list.sort((a, b) => b.count - a.count || a.label.localeCompare(b.label));
    for (const node of list) {
      sortNodes(node.children);
    }
  }
  sortNodes(roots);
  return roots;
}

const TAG_SEARCH_THRESHOLD = 12;
const TAG_DEFAULT_TOP_N = 6;

function FolderFacetRows({
  nodes,
  depth,
  expanded,
  onToggleExpand,
}: {
  readonly nodes: readonly FeedFolderTreeNode[];
  readonly depth: number;
  readonly expanded: ReadonlySet<string>;
  readonly onToggleExpand: (path: string) => void;
}): ReactElement {
  const { selectedFolders, toggleFolder, soloFolder, resetFolders } = useFeedState();
  const { t } = useI18n();

  return (
    <>
      {nodes.map((node) => {
        const checked = selectedFolders.has(node.path);
        const hasChildren = node.children.length > 0;
        const isOpen = expanded.has(node.path);
        return (
          <div key={node.path}>
            <ContextMenu>
              <ContextMenuTrigger>
                <div
                  className={styles.folderRow}
                  style={{ paddingInlineStart: `${depth * 14}px` }}
                  data-testid={`feed-folder-row-${node.path}`}
                  onClick={(event) => {
                    if (
                      event.target instanceof Element &&
                      event.target.closest('button, label, input')
                    ) {
                      return;
                    }
                    toggleFolder(node.path);
                  }}
                >
                  {hasChildren ? (
                    <button
                      type="button"
                      className={styles.folderExpand}
                      aria-expanded={isOpen}
                      aria-label={
                        isOpen
                          ? t('feed.filters.tagsCollapse', { tag: node.name })
                          : t('feed.filters.tagsExpand', { tag: node.name })
                      }
                      onClick={() => onToggleExpand(node.path)}
                    >
                      <Icon icon={isOpen ? ChevronDown : ChevronRight} size="s" usage="slot" />
                    </button>
                  ) : (
                    <span className={styles.folderExpandSpacer} aria-hidden="true" />
                  )}

                  <div className={styles.folderCheckWrap}>
                    <Checkbox
                      size="s"
                      className={styles.folderCheckbox}
                      label={node.name}
                      checked={checked}
                      onCheckedChange={() => toggleFolder(node.path)}
                    />
                  </div>
                  <span
                    className={styles.folderCount}
                    style={{ fontSize: 'var(--text-size-caption-l)', color: 'var(--fg-muted)' }}
                  >
                    {node.count}
                  </span>
                </div>
              </ContextMenuTrigger>
              <MenuContent>
                <MenuItem icon={Crosshair} onClick={() => soloFolder(node.path)}>
                  {t('feed.filters.folderShowOnly')}
                </MenuItem>
                <MenuItem icon={checked ? EyeOff : Eye} onClick={() => toggleFolder(node.path)}>
                  {checked ? t('feed.filters.folderExclude') : t('feed.filters.folderInclude')}
                </MenuItem>
                {selectedFolders.size > 0 && (
                  <>
                    <MenuSeparator />
                    <MenuItem icon={X} onClick={resetFolders}>
                      {t('feed.filters.folderClearMenu')}
                    </MenuItem>
                  </>
                )}
              </MenuContent>
            </ContextMenu>

            {hasChildren && isOpen && (
              <FolderFacetRows
                nodes={node.children}
                depth={depth + 1}
                expanded={expanded}
                onToggleExpand={onToggleExpand}
              />
            )}
          </div>
        );
      })}
    </>
  );
}

export function FeedAside(): ReactElement {
  const [mode, setMode] = useState<AppShellPresentation | null>(null);
  const {
    sort,
    stats,
    q,
    setQ,
    folderTree,
    selectedFolders,
    resetFolders,
    tagFacet,
    selectedTags,
    toggleTag,
    clearTags,
    fieldFacet,
    declarations,
    isFieldSelected,
    isFieldActive,
    toggleField,
    clearField,
    dateFrom,
    dateTo,
    setDateRange,
    clearDateRange,
    hasActiveFilters,
    clearAllFilters,
    result,
  } = useFeedState();
  const { t } = useI18n();

  const [expandedFolders, setExpandedFolders] = useState<Set<string>>(
    () => new Set(['architecture']),
  );
  const [expandedTags, setExpandedTags] = useState<Set<string>>(
    () =>
      new Set(
        [...selectedTags].filter((t) => t.includes('/')).map((t) => t.slice(0, t.indexOf('/'))),
      ),
  );
  const query = useRef<HTMLInputElement>(null);
  const [focusedTag, setFocusedTag] = useState<string | null>(null);
  const [tagQuery, setTagQuery] = useState('');
  const [showAllTags, setShowAllTags] = useState(false);

  const toggleFolderExpand = (path: string): void => {
    setExpandedFolders((prev) => {
      const next = new Set(prev);
      if (next.has(path)) {
        next.delete(path);
      } else {
        next.add(path);
      }
      return next;
    });
  };

  const toggleTagExpand = (tag: string): void => {
    setExpandedTags((prev) => {
      const next = new Set(prev);
      if (next.has(tag)) {
        next.delete(tag);
      } else {
        next.add(tag);
      }
      return next;
    });
  };

  const tagTree = useMemo(() => buildTagTree(tagFacet), [tagFacet]);
  const declarationMap = useMemo(
    () => new Map(declarations.map((decl) => [decl.key, decl])),
    [declarations],
  );

  const trimmedTagQuery = tagQuery.trim().toLowerCase();
  const matchingTags = useMemo(() => {
    if (!trimmedTagQuery) {
      return [];
    }
    return tagFacet
      .filter(
        (entry) =>
          entry.tag.includes(trimmedTagQuery) ||
          entry.label.toLowerCase().includes(trimmedTagQuery),
      )
      .sort((a, b) => b.count - a.count || a.tag.localeCompare(b.tag));
  }, [tagFacet, trimmedTagQuery]);

  const visibleTagRoots = showAllTags
    ? tagTree
    : tagTree.filter(
        (node, i) =>
          i < TAG_DEFAULT_TOP_N ||
          node.tag === focusedTag ||
          [...selectedTags].some((t) => t === node.tag || t.startsWith(node.tag + '/')),
      );
  const dateRangeValue =
    dateFrom && dateTo
      ? ([dateFrom, dateTo] as const)
      : dateFrom
        ? ([dateFrom, dateFrom] as const)
        : dateTo
          ? ([dateTo, dateTo] as const)
          : null;
  const shownNotesCount = hasActiveFilters ? result.total : stats.total;
  const dateTitle =
    sort === 'created'
      ? t('feed.filters.dateCreatedHeading')
      : t('feed.filters.dateModifiedHeading');

  return (
    <AppShellAside
      onPresentationChange={setMode}
      floatingHeader
      title={t('feed.filters.heading')}
      actions={
        mode === 'drawer-open' && hasActiveFilters ? (
          <Button
            size="s"
            variant="ghost"
            onClick={(event) => {
              if (!event.detail) {
                query.current?.focus();
              }
              clearAllFilters();
            }}
            data-testid="feed-reset-all"
          >
            {t('feed.filters.resetAll')}
          </Button>
        ) : undefined
      }
      data-testid="feed-aside"
    >
      <div className={styles.stack} style={{ gap: 12 }}>
        <div className={styles.statsGrid} data-testid="feed-stats">
          <StatTile
            value={shownNotesCount}
            total={shownNotesCount === stats.total ? undefined : stats.total}
            label={t('feed.filters.statsNotes', { count: shownNotesCount })}
          />
          <StatTile value={stats.week} label={t('feed.filters.statsWeek')} />
        </div>
        <Input
          ref={query}
          size="s"
          iconLeft={Search}
          clearable
          value={q}
          onChange={(event) => setQ(event.currentTarget.value)}
          onClear={() => setQ('')}
          placeholder={t('feed.filters.searchPlaceholder')}
          aria-label={t('feed.filters.searchAria')}
          data-testid="feed-text-filter"
        />

        <Divider />

        <FilterSection
          data-testid="feed-folder-filter"
          title={t('feed.filters.foldersHeading')}
          clearLabel={t('feed.filters.foldersClear')}
          onClear={selectedFolders.size > 0 ? resetFolders : undefined}
        >
          <div className={styles.folderList}>
            <FolderFacetRows
              nodes={folderTree}
              depth={0}
              expanded={expandedFolders}
              onToggleExpand={toggleFolderExpand}
            />
          </div>
        </FilterSection>

        {tagTree.length > 0 && (
          <>
            <Divider />
            <FilterSection
              data-testid="feed-tag-filter"
              title={t('feed.filters.tagsHeading')}
              clearLabel={t('feed.filters.tagsClear')}
              onClear={selectedTags.size > 0 ? clearTags : undefined}
            >
              {tagFacet.length > TAG_SEARCH_THRESHOLD && (
                <Input
                  size="s"
                  iconLeft={Search}
                  clearable
                  value={tagQuery}
                  onChange={(event) => setTagQuery(event.currentTarget.value)}
                  onClear={() => setTagQuery('')}
                  placeholder={t('feed.filters.tagsSearchPlaceholder')}
                  aria-label={t('feed.filters.tagsSearchAria')}
                />
              )}

              <div className={styles.chipCloud} style={{ columnGap: 8 }}>
                {trimmedTagQuery
                  ? matchingTags.map((entry) => (
                      <Chip
                        key={entry.tag}
                        size="s"
                        checked={selectedTags.has(entry.tag)}
                        onCheckedChange={() => toggleTag(entry.tag)}
                        textValue={entry.tag}
                        count={entry.count}
                      >
                        #{entry.tag}
                      </Chip>
                    ))
                  : visibleTagRoots.map((node) => {
                      const hasKids = node.children.length > 0;
                      const isOpen = expandedTags.has(node.tag);
                      return (
                        <div
                          key={node.tag}
                          onFocus={() => setFocusedTag(node.tag)}
                          onBlur={(event) => {
                            if (!event.currentTarget.contains(event.relatedTarget)) {
                              setFocusedTag(null);
                            }
                          }}
                          className={hasKids && isOpen ? undefined : styles.tagChipWrap}
                          style={hasKids && isOpen ? { inlineSize: '100%' } : undefined}
                        >
                          <span className={styles.tagChipWrap}>
                            <Chip
                              size="s"
                              checked={selectedTags.has(node.tag)}
                              onCheckedChange={() => toggleTag(node.tag)}
                              disclosure={
                                hasKids
                                  ? {
                                      label: isOpen
                                        ? t('feed.filters.tagsCollapse', { tag: node.label })
                                        : t('feed.filters.tagsExpand', { tag: node.label }),
                                      expanded: isOpen,
                                      onExpandedChange: () => toggleTagExpand(node.tag),
                                    }
                                  : undefined
                              }
                              textValue={node.label}
                              count={node.count}
                            >
                              #{node.label}
                            </Chip>
                          </span>

                          {hasKids && isOpen && (
                            <div className={styles.tagSubRow}>
                              {node.children.map((child) => (
                                <Chip
                                  key={child.tag}
                                  size="s"
                                  checked={selectedTags.has(child.tag)}
                                  onCheckedChange={() => toggleTag(child.tag)}
                                  textValue={child.label}
                                  count={child.count}
                                >
                                  #{child.label}
                                </Chip>
                              ))}
                            </div>
                          )}
                        </div>
                      );
                    })}
              </div>

              {!trimmedTagQuery && tagTree.length > TAG_DEFAULT_TOP_N && (
                <Button
                  style={{ justifySelf: 'start' }}
                  size="s"
                  variant="ghost"
                  onClick={() => setShowAllTags((open) => !open)}
                >
                  {showAllTags
                    ? t('feed.filters.tagsShowLess')
                    : t('feed.filters.tagsShowMore', { count: tagTree.length })}
                </Button>
              )}
            </FilterSection>
          </>
        )}

        {fieldFacet.length > 0 && (
          <>
            <Divider />
            <div className={styles.stack} style={{ gap: 12 }} data-testid="feed-field-filter">
              {fieldFacet.map((facet) => {
                const declaration = declarationMap.get(facet.key);
                const label = declaration?.label ?? facet.key;
                const active = isFieldActive(facet.key);
                return (
                  <FilterSection
                    key={facet.key}
                    title={label}
                    clearLabel={t('feed.filters.fieldClear', { field: label })}
                    onClear={active ? () => clearField(facet.key) : undefined}
                  >
                    {facet.values.length === 0 ? (
                      <Text size="caption-l" color="muted">
                        {t('feed.filters.fieldEmpty')}
                      </Text>
                    ) : (
                      <div className={styles.chipCloud} style={{ columnGap: 8 }}>
                        {facet.values.map((entry) => (
                          <Chip
                            key={entry.value}
                            size="s"
                            checked={isFieldSelected(facet.key, entry.value)}
                            onCheckedChange={() => toggleField(facet.key, entry.value)}
                            textValue={entry.value}
                            count={entry.count}
                          >
                            {entry.value}
                          </Chip>
                        ))}
                      </div>
                    )}
                  </FilterSection>
                );
              })}
            </div>
          </>
        )}

        <Divider />

        <FilterSection
          data-testid="feed-date-filter"
          title={dateTitle}
          onClear={dateFrom || dateTo ? clearDateRange : undefined}
          clearLabel={t('feed.filters.dateClear')}
        >
          <DateRangePicker
            size="s"
            clearable
            className={styles.dateRange}
            value={dateRangeValue}
            aria-label={dateTitle}
            onValueChange={(next) => {
              if (!next) {
                clearDateRange();
              } else {
                setDateRange(next[0], next[1]);
              }
            }}
            data-testid="feed-date-range"
          />
        </FilterSection>
      </div>
    </AppShellAside>
  );
}
