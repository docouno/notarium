import { useMemo, useRef, type KeyboardEvent, type PointerEvent, type ReactElement } from 'react';
import { useNavigate } from 'react-router';
import {
  AppShellAside,
  Tabs,
  TabsList,
  TabsPanel,
  TabsTrigger,
  useAdaptivePanelSize,
  useToast,
} from '@docouno/unica';
import { effectiveSlug, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { LocalGraphPreview } from '../graph/LocalGraphPreview.js';
import { HistoryTimeline } from './HistoryTimeline.js';
import { LinkList } from './LinkList.js';
import { MetaPanel } from './MetaPanel.js';
import { useNoteView, type InspectorBottomTab, type InspectorTopTab } from './noteViewContext.js';
import styles from './NoteInspector.module.css';

const MIN_TOP_PANE_HEIGHT = 160;
const MAX_TOP_PANE_HEIGHT = 640;

function defaultTopPaneHeight(viewportHeight: number): number {
  // Top rail (46px) + aside header (48px) = 94px chrome; give top pane ~45% of remaining height.
  const available = Math.max(360, viewportHeight - 94);
  return Math.round(Math.max(240, available * 0.45));
}

export function NoteInspector({ noteId }: { readonly noteId: string }): ReactElement | null {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const navigate = useNavigate();
  const toast = useToast();
  const { t } = useI18n();
  const {
    selectedRevision,
    selectRevision,
    inspectorTopTab,
    setInspectorTopTab,
    inspectorBottomTab,
    setInspectorBottomTab,
  } = useNoteView();

  const topPane = useAdaptivePanelSize({
    id: 'notarium:inspector-split',
    axis: 'vertical',
    defaultSize: defaultTopPaneHeight,
    min: MIN_TOP_PANE_HEIGHT,
    max: MAX_TOP_PANE_HEIGHT,
  });

  const dragRef = useRef<{ startY: number; startHeight: number; moved: boolean } | null>(null);

  const note = useMemo(() => {
    void dataVersion;
    return port.getNote(noteId);
  }, [dataVersion, noteId, port]);

  const spaceSettings = useMemo(() => {
    void dataVersion;
    return note ? port.getSpaceSettings(note.space) : null;
  }, [dataVersion, note, port]);

  const spaceTags = useMemo(() => {
    void dataVersion;
    return note ? port.getSpaceTags(note.space) : [];
  }, [dataVersion, note, port]);

  const revisionList = useMemo(() => {
    void dataVersion;
    return note ? port.getNoteRevisions(note.id) : { total: 0, revisions: [] };
  }, [dataVersion, note, port]);

  if (!note || note.deleted) {
    return null;
  }

  const handleOpenNote = (targetId: string): void => {
    const target = port.getNote(targetId);
    if (!target) {
      return;
    }
    Promise.resolve(navigate(noteRoute(target.id, effectiveSlug(target.slug, target.title)))).catch(
      () => {},
    );
  };

  const handleCreateFromGhost = (targetTitle: string): void => {
    const created = port.createNoteFromGhost(note.space, targetTitle, note.id);
    if (!created) {
      return;
    }
    toast.show({
      title: t('reader.inspector.ghostCreatedToast'),
      description: created.title,
      status: 'success',
    });
    Promise.resolve(
      navigate(noteRoute(created.id, effectiveSlug(created.slug, created.title))),
    ).catch(() => {});
  };

  const handleSplitterPointerDown = (event: PointerEvent<HTMLDivElement>): void => {
    if (event.button !== 0) {
      return;
    }
    event.currentTarget.setPointerCapture(event.pointerId);
    dragRef.current = { startY: event.clientY, startHeight: topPane.size, moved: false };
  };

  const handleSplitterPointerMove = (event: PointerEvent<HTMLDivElement>): void => {
    const drag = dragRef.current;
    if (!drag) {
      return;
    }
    drag.moved = true;
    topPane.onResize(drag.startHeight + (event.clientY - drag.startY), 'pointer');
  };

  const handleSplitterPointerUp = (event: PointerEvent<HTMLDivElement>): void => {
    const drag = dragRef.current;
    if (drag) {
      dragRef.current = null;
      if (event.currentTarget.hasPointerCapture(event.pointerId)) {
        event.currentTarget.releasePointerCapture(event.pointerId);
      }
      if (drag.moved) {
        topPane.onResizeEnd(undefined, 'pointer');
      }
    }
  };

  const handleSplitterKeyDown = (event: KeyboardEvent<HTMLDivElement>): void => {
    if (event.key === 'ArrowUp') {
      event.preventDefault();
      const next = topPane.onResize(topPane.size - 24, 'keyboard');
      topPane.onResizeEnd(next, 'keyboard');
    } else if (event.key === 'ArrowDown') {
      event.preventDefault();
      const next = topPane.onResize(topPane.size + 24, 'keyboard');
      topPane.onResizeEnd(next, 'keyboard');
    } else if (event.key === 'Home') {
      event.preventDefault();
      topPane.reset();
    }
  };

  return (
    <Tabs
      size="s"
      value={inspectorTopTab}
      onValueChange={(next) => setInspectorTopTab(next as InspectorTopTab)}
      className={styles.tabsRoot}
    >
      <AppShellAside
        bodyLayout="panes"
        title={
          <TabsList
            flush
            aria-label={t('reader.inspector.topTabsAria')}
            className={styles.headerTabs}
          >
            <TabsTrigger value="graph" data-testid="inspector-tab-graph">
              {t('reader.inspector.tabGraph')}
            </TabsTrigger>
            <TabsTrigger value="meta" data-testid="inspector-tab-meta">
              {t('reader.inspector.tabMeta')}
            </TabsTrigger>
            <TabsTrigger value="history" data-testid="inspector-tab-history">
              {t('reader.inspector.tabHistory')}
            </TabsTrigger>
          </TabsList>
        }
        data-testid="note-inspector"
      >
        <div className={styles.panes}>
          <section
            className={`${styles.topPane} unica-scrollbar unica-scrollbar--compact`}
            style={{ blockSize: `${topPane.size}px` }}
            data-testid="inspector-top-pane"
          >
            <TabsPanel value="graph" className={styles.graphPanel}>
              <LocalGraphPreview />
            </TabsPanel>

            <TabsPanel value="meta" className={styles.paneContent}>
              <MetaPanel
                note={note}
                schema={spaceSettings?.fields ?? []}
                availableTags={spaceTags}
                onUpdateField={(key, value) => {
                  port.updateNoteField(note.id, key, value);
                }}
                onUpdateTags={(tags) => {
                  port.updateNoteTags(note.id, tags);
                }}
              />
            </TabsPanel>

            <TabsPanel value="history" className={styles.paneContent}>
              <HistoryTimeline
                revisions={revisionList.revisions}
                total={revisionList.total}
                selectedId={selectedRevision?.revision.revisionId ?? null}
                onSelect={selectRevision}
              />
            </TabsPanel>
          </section>

          <div
            role="separator"
            aria-orientation="horizontal"
            aria-label={t('reader.inspector.resizeSplitAria')}
            aria-valuemin={MIN_TOP_PANE_HEIGHT}
            aria-valuemax={MAX_TOP_PANE_HEIGHT}
            aria-valuenow={topPane.size}
            tabIndex={0}
            className={styles.splitter}
            data-snapped={topPane.snapped || undefined}
            data-testid="inspector-splitter"
            onPointerDown={handleSplitterPointerDown}
            onPointerMove={handleSplitterPointerMove}
            onPointerUp={handleSplitterPointerUp}
            onPointerCancel={handleSplitterPointerUp}
            onDoubleClick={() => topPane.reset()}
            onKeyDown={handleSplitterKeyDown}
          />

          <section className={styles.bottomPane} data-testid="inspector-bottom-pane">
            <Tabs
              size="s"
              value={inspectorBottomTab}
              onValueChange={(next) => setInspectorBottomTab(next as InspectorBottomTab)}
              className={styles.bottomTabs}
            >
              <div className={styles.bottomHeader}>
                <TabsList
                  flush
                  aria-label={t('reader.inspector.linksTabsAria')}
                  className={styles.headerTabs}
                >
                  <TabsTrigger
                    value="links"
                    count={note.linksOut.length}
                    data-testid="inspector-tab-links"
                  >
                    {t('reader.inspector.tabLinks')}
                  </TabsTrigger>
                  <TabsTrigger
                    value="backlinks"
                    count={note.backlinks.length}
                    data-testid="inspector-tab-backlinks"
                  >
                    {t('reader.inspector.tabBacklinks')}
                  </TabsTrigger>
                </TabsList>
              </div>

              <div className={`${styles.bottomBody} unica-scrollbar unica-scrollbar--compact`}>
                <TabsPanel value="links">
                  <LinkList
                    kind="links"
                    items={note.linksOut}
                    onOpenNote={handleOpenNote}
                    onCreateFromGhost={handleCreateFromGhost}
                  />
                </TabsPanel>

                <TabsPanel value="backlinks">
                  <LinkList
                    kind="backlinks"
                    items={note.backlinks}
                    onOpenNote={handleOpenNote}
                    onCreateFromGhost={handleCreateFromGhost}
                  />
                </TabsPanel>
              </div>
            </Tabs>
          </section>
        </div>
      </AppShellAside>
    </Tabs>
  );
}
