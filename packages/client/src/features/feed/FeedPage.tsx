import { useEffect, useRef, useState, type ReactElement } from 'react';
import {
  ActiveFilterBar,
  Button,
  Empty,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Icon,
  PageHeader,
  Popover,
  PopoverContent,
  PopoverTrigger,
  SegmentedControl,
  Text,
} from '@docouno/unica';
import {
  Columns3,
  Grid3x3,
  Layers,
  LayoutGrid,
  List as ListIcon,
  SlidersHorizontal,
  Square,
} from 'lucide-react';
import type { FeedGroup, FeedSort, FeedViewMode } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { useFeedState } from './feedContext.js';
import { FeedGrid } from './FeedGrid.js';
import { FeedTimeline } from './FeedTimeline.js';
import styles from './Feed.module.css';

function useContainerWidth(ref: React.RefObject<HTMLElement | null>): number {
  const [width, setWidth] = useState(0);

  useEffect(() => {
    const node = ref.current;
    if (!node) {
      return;
    }
    const read = (): void => setWidth(Math.round(node.getBoundingClientRect().width));
    read();
    if (typeof ResizeObserver !== 'function') {
      return;
    }
    const observer = new ResizeObserver(read);
    observer.observe(node);
    return () => {
      observer.disconnect();
    };
  }, [ref]);

  return width;
}

export function FeedPage(): ReactElement {
  const { activeSpace } = useWorkspace();
  const {
    sort,
    setSort,
    view,
    setView,
    cols,
    setCols,
    group,
    setGroup,
    hasActiveFilters,
    clearAllFilters,
    declarations,
    result,
  } = useFeedState();
  const { t } = useI18n();

  const {
    selectedTags,
    toggleTag,
    selectedFolders,
    toggleFolder,
    selectedFields,
    toggleField,
    q,
    setQ,
    favorite,
    setFavorite,
    dateFrom,
    dateTo,
    clearDateRange,
  } = useFeedState();
  const chips = [
    ...[...selectedFolders].map((path) => ({
      id: 'folder:' + path,
      label: path,
      remove: () => toggleFolder(path),
    })),
    ...[...selectedTags].map((tag) => ({
      id: 'tag:' + tag,
      label: '#' + tag,
      remove: () => toggleTag(tag),
    })),
    ...Object.entries(selectedFields).flatMap(([key, values]) =>
      values.map((v) => ({
        id: 'field:' + key + ':' + v,
        label: (declarations.find((d) => d.key === key)?.label ?? key) + ' ' + v,
        remove: () => toggleField(key, v),
      })),
    ),
    ...(q.trim() ? [{ id: 'q', label: '“' + q.trim() + '”', remove: () => setQ('') }] : []),
    ...(favorite
      ? [{ id: 'favorite', label: t('feed.filters.favorites'), remove: () => setFavorite(false) }]
      : []),
    ...(dateFrom || dateTo
      ? [
          {
            id: 'date',
            label: [dateFrom || '…', dateTo || '…'].join(' – '),
            remove: clearDateRange,
          },
        ]
      : []),
  ];
  const headerRef = useRef<HTMLElement>(null);
  const headerWidth = useContainerWidth(headerRef);
  const compact = headerWidth > 0 && headerWidth < 720;
  const mobile = headerWidth > 0 && headerWidth < 560;
  const showTimeline = view === 'list' && !mobile;

  const groupControl = (
    <SegmentedControl
      size="s"
      aria-label={t('feed.controls.groupAria')}
      value={group}
      onValueChange={(next) => setGroup(next as FeedGroup)}
      items={[
        { value: 'off', label: t('feed.controls.groupOff') },
        { value: 'day', label: t('feed.controls.groupDay') },
        { value: 'week', label: t('feed.controls.groupWeek') },
        { value: 'month', label: t('feed.controls.groupMonth') },
      ]}
    />
  );

  const sortControl = (
    <SegmentedControl
      size="s"
      aria-label={t('feed.controls.sortAria')}
      value={sort}
      onValueChange={(next) => setSort(next as FeedSort)}
      items={[
        { value: 'created', label: t('feed.controls.sortCreated') },
        { value: 'modified', label: t('feed.controls.sortModified') },
      ]}
    />
  );

  const sizeControl = (
    <SegmentedControl
      size="s"
      aria-label={t('feed.controls.sizeAria')}
      value={String(cols)}
      onValueChange={(next) => setCols(next === '1' ? 1 : next === '5' ? 5 : 3)}
      items={[
        {
          value: '5',
          label:
            view === 'grid' ? t('feed.controls.sizeSmallGrid') : t('feed.controls.sizeSmallList'),
          iconLeft: Grid3x3,
          iconOnly: true,
        },
        {
          value: '3',
          label:
            view === 'grid' ? t('feed.controls.sizeMediumGrid') : t('feed.controls.sizeMediumList'),
          iconLeft: Columns3,
          iconOnly: true,
        },
        {
          value: '1',
          label:
            view === 'grid' ? t('feed.controls.sizeLargeGrid') : t('feed.controls.sizeLargeList'),
          iconLeft: Square,
          iconOnly: true,
        },
      ]}
    />
  );

  const viewControl = (
    <SegmentedControl
      size="s"
      aria-label={t('feed.controls.viewAria')}
      value={view}
      onValueChange={(next) => setView(next as FeedViewMode)}
      items={[
        { value: 'list', label: t('feed.controls.viewList'), iconLeft: ListIcon, iconOnly: true },
        { value: 'grid', label: t('feed.controls.viewGrid'), iconLeft: LayoutGrid, iconOnly: true },
      ]}
    />
  );

  const headerControls = compact ? (
    <Popover>
      <PopoverTrigger asChild>
        <Button
          size="s"
          variant="secondary"
          iconLeft={SlidersHorizontal}
          data-testid="feed-options-trigger"
        >
          {t('feed.controls.options')}
        </Button>
      </PopoverTrigger>
      <PopoverContent size="m" width="auto" align="end" aria-label={t('feed.controls.optionsAria')}>
        <div className={styles.compactPopoverBody}>
          <div className={styles.compactRow}>
            <Text as="span" size="caption-l" color="muted">
              {t('feed.controls.groupLabel')}
            </Text>
            {groupControl}
          </div>
          <div className={styles.compactRow}>
            <Text as="span" size="caption-l" color="muted">
              {t('feed.controls.sortLabel')}
            </Text>
            {sortControl}
          </div>
          {!mobile && (
            <>
              <div className={styles.compactRow}>
                <Text as="span" size="caption-l" color="muted">
                  {t('feed.controls.sizeLabel')}
                </Text>
                {sizeControl}
              </div>
              <div className={styles.compactRow}>
                <Text as="span" size="caption-l" color="muted">
                  {t('feed.controls.viewLabel')}
                </Text>
                {viewControl}
              </div>
            </>
          )}
        </div>
      </PopoverContent>
    </Popover>
  ) : (
    <>
      {groupControl}
      {sortControl}
      {!mobile && sizeControl}
      {!mobile && viewControl}
    </>
  );

  return (
    <div className={styles.page} data-testid="feed-page">
      <PageHeader
        ref={headerRef}
        tabIndex={-1}
        mark={<Icon icon={Layers} usage="slot" size="l" color="muted" />}
        title={t('feed.title')}
        actions={headerControls}
      />

      <ActiveFilterBar
        groupLabel={t('feed.filters.heading')}
        items={chips.map(({ id, label }) => ({
          id,
          label,
          removeLabel: t('agents.abilities.resetFilters') + ' ' + label,
        }))}
        onRemove={(id) => chips.find((c) => c.id === id)?.remove()}
        emptyFocusRef={headerRef}
        clearLabel={t('agents.abilities.clearFilters')}
        onClear={clearAllFilters}
      />
      {result.total === 0 ? (
        <div className={styles.emptyWrap} data-testid="feed-empty">
          <Empty size="m">
            <EmptyMedia icon={Layers} color="muted" />
            <EmptyTitle as="h2">
              {hasActiveFilters
                ? t('feed.empty.filteredTitle')
                : t('feed.empty.spaceTitle', { space: activeSpace.name })}
            </EmptyTitle>
            <EmptyDescription>
              {hasActiveFilters ? t('feed.empty.filteredBody') : t('feed.empty.spaceBody')}
            </EmptyDescription>
          </Empty>
        </div>
      ) : showTimeline ? (
        <FeedTimeline
          groups={result.groups}
          groupMode={group}
          sort={sort}
          cols={cols}
          declarations={declarations}
        />
      ) : (
        <FeedGrid
          groups={result.groups}
          groupMode={group}
          sort={sort}
          cols={cols}
          mobile={mobile}
          declarations={declarations}
        />
      )}
    </div>
  );
}
