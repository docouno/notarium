import { useLocation } from 'react-router';
import { ArrowDownWideNarrow, ListOrdered, SlidersHorizontal } from 'lucide-react';
import { useEffect, useMemo, useRef, useState, type ReactElement } from 'react';
import {
  Button,
  Menu,
  MenuTrigger,
  MenuCheckboxItem,
  MenuRadioGroup,
  MenuRadioItem,
  MenuContent,
  MenuGroup,
  MenuLabel,
  Alert,
  AlertDescription,
  Badge,
  Tabs,
  TabsList,
  TabsPanel,
  TabsTrigger,
  Text,
} from '@docouno/unica';
import { useDataPort } from '../../data/ports.js';
import { getOwnString } from '../../data/safeRecord.js';
import type { FolderEntry, NoteSummary } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { NotaBoardView } from './NotaBoardView.js';
import { NotaTableView } from './NotaTableView.js';
import { parseNotaBlock, type NotaFilterSpec } from './parseNotaBlock.js';
import styles from './NotaViews.module.css';

function resolveProjectRootPath(
  folders: readonly FolderEntry[],
  notes: readonly NoteSummary[],
  currentNoteId?: string,
): string | null {
  if (!currentNoteId) {
    return null;
  }
  const current = notes.find((n) => n.id === currentNoteId);
  const folderPath = current?.folderPath;
  if (!folderPath) {
    return null;
  }
  let best: string | null = null;
  for (const folder of folders) {
    if (!folder.isProject) {
      continue;
    }
    if (folderPath === folder.path || folderPath.startsWith(`${folder.path}/`)) {
      if (!best || folder.path.length > best.length) {
        best = folder.path;
      }
    }
  }
  return best;
}

function filterCorpus(
  notes: readonly NoteSummary[],
  filter: NotaFilterSpec,
  projectRootPath: string | null,
  excludeNoteId?: string,
): readonly NoteSummary[] {
  return notes.filter((note) => {
    if (excludeNoteId && note.id === excludeNoteId) {
      return false;
    }
    if (projectRootPath) {
      if (
        note.folderPath !== projectRootPath &&
        !note.folderPath.startsWith(`${projectRootPath}/`)
      ) {
        return false;
      }
    }
    if (filter.folder) {
      const target = filter.folder.replace(/^\/+|\/+$/g, '');
      if (note.folderPath !== target && !note.folderPath.startsWith(`${target}/`)) {
        return false;
      }
    }
    if (filter.tag) {
      const needle = filter.tag.toLowerCase();
      const hasTag = note.tags.some(
        (tag) => tag.toLowerCase() === needle || tag.toLowerCase().startsWith(`${needle}/`),
      );
      if (!hasTag) {
        return false;
      }
    }
    if (filter.fieldKey && filter.fieldValue) {
      if (getOwnString(note.fields, filter.fieldKey) !== filter.fieldValue) {
        return false;
      }
    }
    return true;
  });
}

export function NotaViewBlock({
  raw,
  space,
  currentNoteId,
  presentation = 'inline',
  readOnly = false,
}: {
  readonly raw: string;
  readonly space: string;
  readonly currentNoteId?: string;
  readonly presentation?: 'inline' | 'workspace';
  readonly readOnly?: boolean;
}): ReactElement {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();

  const parsed = useMemo(() => parseNotaBlock(raw), [raw]);
  const { search } = useLocation();
  const params = new URLSearchParams(search);
  const directBoard = params.get('view') === 'board';
  const requested =
    directBoard && parsed.ok ? parsed.views.findIndex((view) => view.type === 'board') : -1;
  const initialTab = String(Math.max(0, requested));
  const resetKey = JSON.stringify([space, currentNoteId, raw, initialTab, params.get('order')]);
  const [hiddenFields, setHiddenFields] = useState<ReadonlySet<string>>(new Set());
  const [orders, setOrders] = useState<
    ReadonlyMap<number, { manual: boolean; ids: readonly string[] }>
  >(new Map());
  const [showType, setShowType] = useState(true);
  const [showFolder, setShowFolder] = useState(false);
  const [showTags, setShowTags] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (requested < 0 || presentation !== 'inline') {
      return;
    }
    const task = requestAnimationFrame(() => {
      const block = root.current;
      if (!block) {
        return;
      }
      const page = block.closest('main');
      const room = page
        ? page.clientHeight - parseFloat(getComputedStyle(page).scrollPaddingTop)
        : 0;
      block.scrollIntoView?.({
        block: block.offsetHeight >= room ? 'start' : 'center',
        inline: 'nearest',
      });
    });
    return () => cancelAnimationFrame(task);
  }, [presentation, requested, resetKey]);
  const [trackedResetKey, setTrackedResetKey] = useState(resetKey);
  const [activeTab, setActiveTab] = useState<string>(initialTab);

  if (trackedResetKey !== resetKey) {
    setTrackedResetKey(resetKey);
    setOrders(new Map());
    if (activeTab !== initialTab) {
      setActiveTab(initialTab);
    }
  }

  const spaceTree = useMemo(() => {
    void dataVersion;
    return port.getSpaceTree(space);
  }, [dataVersion, port, space]);

  const spaceSettings = useMemo(() => {
    void dataVersion;
    return port.getSpaceSettings(space);
  }, [dataVersion, port, space]);

  if (!parsed.ok) {
    return (
      <Alert status="warning" size="s" data-testid="nota-block-error">
        <AlertDescription>{t('views.malformedBlock', { reason: parsed.reason })}</AlertDescription>
      </Alert>
    );
  }

  const declaredFields = spaceSettings?.fields ?? [];
  const allNotes = spaceTree?.notes ?? [];
  const currentNote = currentNoteId ? port.getNote(currentNoteId) : null;
  const projectRootPath =
    parsed.scope === 'project'
      ? resolveProjectRootPath(
          spaceTree?.folders ?? [],
          currentNote ? [...allNotes, currentNote] : allNotes,
          currentNoteId,
        )
      : null;

  const corpus = filterCorpus(allNotes, parsed.filter, projectRootPath, currentNoteId);
  const activeIdx =
    Number(activeTab) >= 0 && Number(activeTab) < parsed.views.length ? Number(activeTab) : 0;
  const safeTab = String(activeIdx);

  const current = parsed.views[activeIdx]!;
  const available = new Set([
    ...current.fields,
    ...declaredFields.filter((f) => f.card).map((f) => f.key),
  ]);
  available.delete(current.groupBy ?? 'status');
  const order = orders.get(activeIdx) ?? { manual: params.get('order') === 'manual', ids: [] };
  const setOrder = (next: typeof order) =>
    setOrders((previous) => new Map(previous).set(activeIdx, next));
  const orderLabel = order.manual ? t('views.orderManual') : t('views.orderModified');
  const controls = current.type === 'board' && (
    <>
      {!readOnly && (
        <Menu size="s">
          <MenuTrigger asChild>
            <Button
              size="s"
              variant="ghost"
              tone="neutral"
              aria-label={t('views.orderLabel') + ' · ' + orderLabel}
              title={orderLabel}
              data-testid="board-order"
              iconLeft={order.manual ? ListOrdered : ArrowDownWideNarrow}
            >
              {orderLabel}
            </Button>
          </MenuTrigger>
          <MenuContent align="end">
            <MenuLabel>{t('views.orderLabel')}</MenuLabel>
            <MenuRadioGroup
              value={order.manual ? 'manual' : 'sorted'}
              onValueChange={(mode) => setOrder({ ...order, manual: mode === 'manual' })}
            >
              <MenuRadioItem value="sorted" data-testid="board-order-sorted">
                {t('views.orderModified')}
              </MenuRadioItem>
              <MenuRadioItem value="manual" data-testid="board-order-manual">
                {t('views.orderManual')}
              </MenuRadioItem>
            </MenuRadioGroup>
          </MenuContent>
        </Menu>
      )}
      <Menu size="s">
        <MenuTrigger asChild>
          <Button
            variant="ghost"
            tone="neutral"
            size="s"
            iconLeft={SlidersHorizontal}
            data-testid="board-options"
          >
            {t('feed.controls.options')}
          </Button>
        </MenuTrigger>
        <MenuContent align="end">
          <MenuGroup>
            <MenuLabel>{t('feed.controls.viewLabel')}</MenuLabel>
            {[...available].map((key) => (
              <MenuCheckboxItem
                key={key}
                checked={!hiddenFields.has(key)}
                onCheckedChange={(checked) => {
                  setHiddenFields((prev) => {
                    const next = new Set(prev);
                    if (checked) {
                      next.delete(key);
                    } else {
                      next.add(key);
                    }
                    return next;
                  });
                }}
              >
                {declaredFields.find((f) => f.key === key)?.label ?? key}
              </MenuCheckboxItem>
            ))}
            <MenuCheckboxItem checked={showType} onCheckedChange={setShowType}>
              {t('reader.inspector.metaType')}
            </MenuCheckboxItem>
            <MenuCheckboxItem checked={showFolder} onCheckedChange={setShowFolder}>
              {t('views.colFolder')}
            </MenuCheckboxItem>
            <MenuCheckboxItem checked={showTags} onCheckedChange={setShowTags}>
              {t('views.colTags')}
            </MenuCheckboxItem>
          </MenuGroup>
        </MenuContent>
      </Menu>
    </>
  );

  const renderView = (index: number): ReactElement => {
    const spec = parsed.views[index]!;
    if (spec.type === 'board') {
      return (
        <NotaBoardView
          presentation={presentation}
          key={`${resetKey}:${index}`}
          notes={corpus}
          groupBy={spec.groupBy ?? 'status'}
          fields={spec.fields}
          declaredFields={declaredFields}
          manual={!readOnly && order.manual}
          orderIds={order.ids}
          onOrder={(ids) => setOrder({ manual: order.manual, ids })}
          showType={showType}
          showFolder={showFolder}
          showTags={showTags}
          hiddenFields={hiddenFields}
          readOnly={readOnly}
        />
      );
    }
    if (spec.type === 'table') {
      return (
        <NotaTableView
          key={`${resetKey}:${index}`}
          notes={corpus}
          fields={spec.fields}
          declaredFields={declaredFields}
        />
      );
    }
    return (
      <Alert status="warning" size="s" data-testid="nota-view-unsupported">
        <AlertDescription>{t('views.unsupportedReader', { type: spec.type })}</AlertDescription>
      </Alert>
    );
  };

  if (parsed.views.length === 1) {
    return (
      <div
        ref={root}
        className={styles.viewRoot}
        data-presentation={presentation}
        data-testid="nota-view-block"
      >
        <div className={styles.viewHeaderBar} data-board-options={controls ? 'true' : undefined}>
          <Text as="span" size="body-s" weight="semibold">
            {parsed.views[0]!.name}
          </Text>
          <div className={styles.viewHeaderMeta}>
            {controls}
            {readOnly && (
              <Badge size="s" status="neutral">
                {t('views.draftBadge')}
              </Badge>
            )}
            <Text as="span" size="caption-l" color="subtle" className={styles.tabular}>
              {t('views.rowsSummary', { count: corpus.length })}
            </Text>
          </div>
        </div>
        {renderView(0)}
      </div>
    );
  }

  return (
    <div
      ref={root}
      className={styles.viewRoot}
      data-presentation={presentation}
      data-testid="nota-view-block"
    >
      <Tabs size="s" value={safeTab} onValueChange={setActiveTab}>
        <div className={styles.viewHeaderBar} data-board-options={controls ? 'true' : undefined}>
          <TabsList aria-label={t('views.tabsAria')}>
            {parsed.views.map((view, idx) => (
              <TabsTrigger
                key={`${view.name}-${idx}`}
                value={String(idx)}
                data-testid={`nota-tab-${view.type}-${idx}`}
              >
                {view.name}
              </TabsTrigger>
            ))}
          </TabsList>

          <div className={styles.viewHeaderMeta}>
            {controls}
            {readOnly && (
              <Badge size="s" status="neutral">
                {t('views.draftBadge')}
              </Badge>
            )}
            <Text as="span" size="caption-l" color="subtle" className={styles.tabular}>
              {t('views.rowsSummary', { count: corpus.length })}
            </Text>
          </div>
        </div>

        {parsed.views.map((view, idx) => (
          <TabsPanel
            key={`${view.name}-${idx}`}
            value={String(idx)}
            tabIndex={presentation === 'inline' && view.type === 'board' ? -1 : 0}
          >
            {idx === activeIdx ? renderView(idx) : null}
          </TabsPanel>
        ))}
      </Tabs>
    </div>
  );
}
