import { useMemo, useState, type ReactElement } from 'react';
import {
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
  const resetKey = `${space}:${currentNoteId ?? ''}:${raw}`;
  const [trackedResetKey, setTrackedResetKey] = useState(resetKey);
  const [activeTab, setActiveTab] = useState<string>('0');

  if (trackedResetKey !== resetKey) {
    setTrackedResetKey(resetKey);
    if (activeTab !== '0') {
      setActiveTab('0');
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

  const renderView = (index: number): ReactElement => {
    const spec = parsed.views[index]!;
    if (spec.type === 'board') {
      return (
        <NotaBoardView
          key={`${resetKey}:${index}`}
          notes={corpus}
          groupBy={spec.groupBy ?? 'status'}
          fields={spec.fields}
          declaredFields={declaredFields}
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
        className={styles.viewRoot}
        data-presentation={presentation}
        data-testid="nota-view-block"
      >
        <div className={styles.viewHeaderBar}>
          <div className={styles.tabsSlot}>
            <Text as="span" size="body-s" weight="semibold">
              {parsed.views[0]!.name}
            </Text>
          </div>
          <div className={styles.viewHeaderMeta}>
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
    <div className={styles.viewRoot} data-presentation={presentation} data-testid="nota-view-block">
      <Tabs size="s" value={safeTab} onValueChange={setActiveTab}>
        <div className={styles.viewHeaderBar}>
          <div className={styles.tabsSlot}>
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
          </div>

          <div className={styles.viewHeaderMeta}>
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
          <TabsPanel key={`${view.name}-${idx}`} value={String(idx)}>
            {idx === activeIdx ? renderView(idx) : null}
          </TabsPanel>
        ))}
      </Tabs>
    </div>
  );
}
