import { useMemo, type ReactElement } from 'react';
import { useNavigate } from 'react-router';
import {
  SplitPane,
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
  // Top rail (46px) + aside header (48px) = 94px chrome; give top pane 62% of remaining height.
  const available = Math.max(360, viewportHeight - 94);
  return Math.round(Math.max(240, Math.min(510, available * 0.62)));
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
        <SplitPane
          separatorLabel={t('reader.inspector.resizeSplitAria')}
          axis="vertical"
          firstLabel={t('reader.inspector.topTabsAria')}
          secondLabel={t('reader.inspector.linksTabsAria')}
          defaultSize={defaultTopPaneHeight(
            typeof window === 'undefined' ? 768 : window.innerHeight,
          )}
          size={topPane.size}
          firstMin={MIN_TOP_PANE_HEIGHT}
          firstMax={MAX_TOP_PANE_HEIGHT}
          secondMin={120}
          onResize={topPane.onResize}
          onResizeEnd={topPane.onResizeEnd}
          first={
            <div className={styles.topPane}>
              <TabsPanel value="graph" className={styles.graphPanel}>
                <LocalGraphPreview />
              </TabsPanel>

              <TabsPanel value="meta" className={styles.metaPanel}>
                <MetaPanel
                  key={note.id}
                  note={note}
                  schema={spaceSettings?.fields ?? []}
                  availableTags={spaceTags}
                  onUpdateField={(key, value) => {
                    port.updateNoteField(note.id, key, value);
                  }}
                  onUpdateTags={(tags) => port.updateNoteTags(note.id, tags) !== null}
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
            </div>
          }
          second={
            <Tabs
              size="s"
              value={inspectorBottomTab}
              onValueChange={(next) => setInspectorBottomTab(next as InspectorBottomTab)}
              className={styles.bottomTabs}
            >
              <div className={styles.bottomHeader}>
                <TabsList
                  flush
                  distribution="equal"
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

              <TabsPanel value="links" className={`${styles.bottomBody} unica-scrollbar`}>
                <LinkList
                  kind="links"
                  items={note.linksOut}
                  onOpenNote={handleOpenNote}
                  onCreateFromGhost={handleCreateFromGhost}
                />
              </TabsPanel>

              <TabsPanel value="backlinks" className={`${styles.bottomBody} unica-scrollbar`}>
                <LinkList
                  kind="backlinks"
                  items={note.backlinks}
                  onOpenNote={handleOpenNote}
                  onCreateFromGhost={handleCreateFromGhost}
                />
              </TabsPanel>
            </Tabs>
          }
        />
      </AppShellAside>
    </Tabs>
  );
}
