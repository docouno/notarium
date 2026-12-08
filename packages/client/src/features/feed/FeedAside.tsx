import { useMemo, useState, type ReactElement } from 'react';
import {
  AppShellAside,
  Button,
  Checkbox,
  Chip,
  ContextMenu,
  ContextMenuTrigger,
  DateRangePicker,
  Divider,
  Icon,
  IconButton,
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
const TAG_DEFAULT_TOP_N = 16;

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
                  <span className={styles.folderCount}>{node.count}</span>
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
  const [expandedTags, setExpandedTags] = useState<Set<string>>(() => new Set());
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

  const visibleTagRoots = showAllTags ? tagTree : tagTree.slice(0, TAG_DEFAULT_TOP_N);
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
      floatingHeader
      title={t('feed.filters.heading')}
      actions={
        hasActiveFilters ? (
          <Button size="s" variant="ghost" onClick={clearAllFilters} data-testid="feed-reset-all">
            {t('feed.filters.resetAll')}
          </Button>
        ) : undefined
      }
      data-testid="feed-aside"
    >
      <div className={styles.stack}>
        <div className={styles.statsGrid} data-testid="feed-stats">
          <div className={styles.statTile}>
            <span className={styles.statNumber}>
              {shownNotesCount}
              {hasActiveFilters && shownNotesCount !== stats.total && (
                <span className={styles.statOf}>/{stats.total}</span>
              )}
            </span>
            <span className={styles.statLabel}>
              {t('feed.filters.statsNotes', { count: shownNotesCount })}
            </span>
          </div>
          <div className={styles.statTile}>
            <span className={styles.statNumber}>{stats.week}</span>
            <span className={styles.statLabel}>{t('feed.filters.statsWeek')}</span>
          </div>
        </div>

        <Input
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

        <section className={styles.section} data-testid="feed-folder-filter">
          <div className={styles.sectionHead}>
            <span className={styles.sectionLabel}>{t('feed.filters.foldersHeading')}</span>
            {selectedFolders.size > 0 && (
              <IconButton
                size="s"
                variant="ghost"
                icon={X}
                aria-label={t('feed.filters.foldersClear')}
                onClick={resetFolders}
                data-testid="feed-folder-filter-reset"
              />
            )}
          </div>
          <div className={styles.folderList}>
            <FolderFacetRows
              nodes={folderTree}
              depth={0}
              expanded={expandedFolders}
              onToggleExpand={toggleFolderExpand}
            />
          </div>
        </section>

        {tagTree.length > 0 && (
          <>
            <Divider />
            <section className={styles.section} data-testid="feed-tag-filter">
              <div className={styles.sectionHead}>
                <span className={styles.sectionLabel}>{t('feed.filters.tagsHeading')}</span>
                {selectedTags.size > 0 && (
                  <IconButton
                    size="s"
                    variant="ghost"
                    icon={X}
                    aria-label={t('feed.filters.tagsClear')}
                    onClick={clearTags}
                    data-testid="feed-tag-filter-reset"
                  />
                )}
              </div>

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

              <div className={styles.chipCloud}>
                {trimmedTagQuery
                  ? matchingTags.map((entry) => (
                      <Chip
                        key={entry.tag}
                        size="s"
                        checked={selectedTags.has(entry.tag)}
                        onCheckedChange={() => toggleTag(entry.tag)}
                        textValue={entry.tag}
                      >
                        <span className={styles.chipContent}>
                          <span>#{entry.tag}</span>
                          <span className={styles.chipCount}>{entry.count}</span>
                        </span>
                      </Chip>
                    ))
                  : visibleTagRoots.map((node) => {
                      const hasKids = node.children.length > 0;
                      const isOpen =
                        expandedTags.has(node.tag) ||
                        [...selectedTags].some((sel) => sel.startsWith(`${node.tag}/`));

                      return (
                        <div
                          key={node.tag}
                          className={hasKids && isOpen ? undefined : styles.tagChipWrap}
                          style={hasKids && isOpen ? { inlineSize: '100%' } : undefined}
                        >
                          <span className={styles.tagChipWrap}>
                            <Chip
                              size="s"
                              checked={selectedTags.has(node.tag)}
                              onCheckedChange={() => toggleTag(node.tag)}
                              textValue={node.label}
                            >
                              <span className={styles.chipContent}>
                                <span>#{node.label}</span>
                                <span className={styles.chipCount}>{node.count}</span>
                              </span>
                            </Chip>
                            {hasKids && (
                              <button
                                type="button"
                                className={styles.tagExpandBtn}
                                aria-expanded={isOpen}
                                aria-label={
                                  isOpen
                                    ? t('feed.filters.tagsCollapse', { tag: node.label })
                                    : t('feed.filters.tagsExpand', { tag: node.label })
                                }
                                onClick={() => toggleTagExpand(node.tag)}
                              >
                                <Icon
                                  icon={isOpen ? ChevronDown : ChevronRight}
                                  size="s"
                                  usage="slot"
                                />
                              </button>
                            )}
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
                                >
                                  <span className={styles.chipContent}>
                                    <span>#{child.label}</span>
                                    <span className={styles.chipCount}>{child.count}</span>
                                  </span>
                                </Chip>
                              ))}
                            </div>
                          )}
                        </div>
                      );
                    })}
              </div>

              {!trimmedTagQuery && tagTree.length > TAG_DEFAULT_TOP_N && (
                <Button size="s" variant="ghost" onClick={() => setShowAllTags((open) => !open)}>
                  {showAllTags
                    ? t('feed.filters.tagsShowLess')
                    : t('feed.filters.tagsShowMore', { count: tagTree.length })}
                </Button>
              )}
            </section>
          </>
        )}

        {fieldFacet.length > 0 && (
          <>
            <Divider />
            <div className={styles.stack} data-testid="feed-field-filter">
              {fieldFacet.map((facet) => {
                const declaration = declarationMap.get(facet.key);
                const label = declaration?.label ?? facet.key;
                const active = isFieldActive(facet.key);
                return (
                  <section key={facet.key} className={styles.section}>
                    <div className={styles.sectionHead}>
                      <span className={styles.sectionLabel}>{label}</span>
                      {active && (
                        <IconButton
                          size="s"
                          variant="ghost"
                          icon={X}
                          aria-label={t('feed.filters.fieldClear', { field: label })}
                          onClick={() => clearField(facet.key)}
                          data-testid={`feed-field-filter-${facet.key}-reset`}
                        />
                      )}
                    </div>
                    {facet.values.length === 0 ? (
                      <Text size="caption-l" color="muted">
                        {t('feed.filters.fieldEmpty')}
                      </Text>
                    ) : (
                      <div className={styles.chipCloud}>
                        {facet.values.map((entry) => (
                          <Chip
                            key={entry.value}
                            size="s"
                            checked={isFieldSelected(facet.key, entry.value)}
                            onCheckedChange={() => toggleField(facet.key, entry.value)}
                            textValue={entry.value}
                          >
                            <span className={styles.chipContent}>
                              <span>{entry.value}</span>
                              <span className={styles.chipCount}>{entry.count}</span>
                            </span>
                          </Chip>
                        ))}
                      </div>
                    )}
                  </section>
                );
              })}
            </div>
          </>
        )}

        <Divider />

        <section className={styles.section} data-testid="feed-date-filter">
          <div className={styles.sectionHead}>
            <span className={styles.sectionLabel}>{dateTitle}</span>
          </div>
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
        </section>
      </div>
    </AppShellAside>
  );
}
