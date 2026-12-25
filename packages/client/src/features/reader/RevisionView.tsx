import { useMemo, type CSSProperties, type ReactElement } from 'react';
import {
  Alert,
  AlertDescription,
  AppShellSubbar,
  Button,
  CodeBlock,
  Modal,
  ModalBody,
  ModalClose,
  ModalContent,
  ModalDescription,
  ModalFooter,
  ModalHeader,
  ModalTitle,
  SegmentedControl,
  Text,
  useToast,
} from '@docouno/unica';
import { ArrowLeft, RotateCcw } from 'lucide-react';
import { useDataPort } from '../../data/ports.js';
import type { NoteDocument, NoteSummary, ReadingFont, ReadingSize } from '../../data/types.js';
import { formatExactDateTime, useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { MarkdownBody } from '../../markdown/MarkdownBody.js';
import { buildWordDiffRows } from '../../markdown/wordDiff.js';
import { useNoteView } from './noteViewContext.js';
import styles from './RevisionView.module.css';

export function RevisionSubbar({ note }: { readonly note: NoteDocument }): ReactElement | null {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();
  const {
    selectedRevision,
    selectRevision,
    revisionViewMode,
    setRevisionViewMode,
    setRestoreModalOpen,
  } = useNoteView();

  const detail = useMemo(() => {
    void dataVersion;
    return selectedRevision
      ? port.getNoteRevisionDetail(note.id, selectedRevision.revision.revisionId)
      : null;
  }, [dataVersion, note.id, port, selectedRevision]);

  if (!selectedRevision) {
    return null;
  }

  const { revision, isLatest } = selectedRevision;
  const isSourceOnly = detail?.contentMode === 'source';
  const activeMode = isSourceOnly ? 'content' : revisionViewMode;
  const canRestore =
    !isLatest &&
    (revision.restoreAvailability === 'full' || revision.restoreAvailability === 'partial') &&
    detail?.contentMode === 'markdown';

  return (
    <AppShellSubbar
      data-testid="revision-banner"
      actions={
        <div className={styles.subbarActions}>
          {isLatest ? (
            <Text
              as="span"
              size="body-xs"
              color="muted"
              className={styles.currentLabel}
              data-testid="history-current"
            >
              {t('reader.history.currentVersion')}
            </Text>
          ) : (
            <Button
              size="s"
              variant="secondary"
              iconLeft={RotateCcw}
              disabled={!canRestore}
              onClick={() => setRestoreModalOpen(true)}
              data-testid="history-restore"
            >
              {t('reader.history.restoreAction')}
            </Button>
          )}
          <Button
            size="s"
            variant="secondary"
            iconLeft={ArrowLeft}
            onClick={() => selectRevision(null)}
            data-testid="history-back"
          >
            {t('reader.history.backToNote')}
          </Button>
        </div>
      }
    >
      <div className={styles.subbarStart}>
        <SegmentedControl
          size="s"
          value={activeMode}
          onValueChange={(next) => setRevisionViewMode(next === 'content' ? 'content' : 'diff')}
          aria-label={t('reader.history.viewSwitchAria')}
          items={
            isSourceOnly
              ? [{ value: 'content', label: t('reader.history.tabContent') }]
              : [
                  { value: 'diff', label: t('reader.history.tabChanges') },
                  { value: 'content', label: t('reader.history.tabContent') },
                ]
          }
          data-testid="revision-mode-switch"
        />
        <Text as="span" size="caption-l" color="muted" className={styles.versionBadge}>
          {revision.name ?? `v${revision.version}`}
        </Text>
      </div>
    </AppShellSubbar>
  );
}

export interface RevisionViewProps {
  readonly note: NoteDocument;
  readonly knownNotes: readonly NoteSummary[];
  readonly readingSize: ReadingSize;
  readonly readingFont: ReadingFont;
}

export function RevisionView({
  note,
  knownNotes,
  readingSize,
  readingFont,
}: RevisionViewProps): ReactElement | null {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { bcp47, t } = useI18n();
  const {
    selectedRevision,
    selectRevision,
    revisionViewMode,
    restoreModalOpen,
    setRestoreModalOpen,
  } = useNoteView();

  const detail = useMemo(() => {
    void dataVersion;
    return selectedRevision
      ? port.getNoteRevisionDetail(note.id, selectedRevision.revision.revisionId)
      : null;
  }, [dataVersion, note.id, port, selectedRevision]);

  const baseDetail = useMemo(() => {
    void dataVersion;
    const baseId = selectedRevision?.revision.baseRevisionId;
    return baseId ? port.getNoteRevisionDetail(note.id, baseId) : null;
  }, [dataVersion, note.id, port, selectedRevision]);

  const diffRows = useMemo(() => {
    if (!selectedRevision || !detail || detail.contentMode !== 'markdown') {
      return null;
    }
    const baseId = selectedRevision.revision.baseRevisionId;
    if (baseId && (!baseDetail || baseDetail.contentMode !== 'markdown')) {
      return null;
    }
    const complete =
      detail.snapshot !== undefined && (!baseId || baseDetail?.snapshot !== undefined);
    const before = complete
      ? baseId
        ? (baseDetail?.snapshot ?? '')
        : ''
      : baseId
        ? (baseDetail?.content ?? '')
        : '';
    const after = complete ? (detail.snapshot ?? '') : detail.content;
    return buildWordDiffRows(before, after);
  }, [baseDetail, detail, selectedRevision]);

  if (!selectedRevision) {
    return null;
  }

  const { revision } = selectedRevision;
  const isPartial =
    revision.contentHash !== null &&
    (revision.stateFormat === null || revision.stateFormat === 'markdown-v1');
  const comparisonIsPartial =
    !isPartial &&
    baseDetail !== null &&
    baseDetail.contentHash !== null &&
    (baseDetail.stateFormat === null || baseDetail.stateFormat === 'markdown-v1');
  const comparisonIsGap = baseDetail?.contentMode === 'gap';
  const isGap = revision.contentHash === null || detail?.contentMode === 'gap';
  const isSource = detail?.contentMode === 'source';
  const activeMode = isSource ? 'content' : revisionViewMode;
  const gutterWidth = `${String(diffRows?.length ?? 1).length + 1}ch`;

  const handleConfirmRestore = (): void => {
    const restored = port.restoreNoteRevision(note.id, revision.revisionId);
    setRestoreModalOpen(false);
    if (restored) {
      selectRevision(null);
      toast.show({
        title: t('reader.history.restoredToast'),
        description: t('reader.history.restoredToastBody', {
          version: revision.version,
        }),
        status: 'success',
      });
    }
  };

  return (
    <div className={styles.view} data-testid="revision-view">
      {(isPartial || comparisonIsPartial) && (
        <Alert status="info" size="s" data-testid="history-partial">
          <AlertDescription>
            {isPartial
              ? t('reader.history.partialNotice')
              : t('reader.history.comparisonPartialNotice')}
          </AlertDescription>
        </Alert>
      )}

      {comparisonIsGap && activeMode === 'diff' && (
        <Alert status="warning" size="s" data-testid="history-comparison-gap">
          <AlertDescription>{t('reader.history.comparisonGapNotice')}</AlertDescription>
        </Alert>
      )}

      {isGap ? (
        <div className={styles.gapBox} data-testid="history-gap">
          <Alert status="warning" size="s">
            <AlertDescription>
              {revision.unavailableReason !== null && revision.unavailableReason !== undefined
                ? t('reader.history.gapWithheld')
                : revision.kind === 'delete'
                  ? t('reader.history.gapDeleted')
                  : t('reader.history.gapUncaptured')}
            </AlertDescription>
          </Alert>
        </div>
      ) : isSource ? (
        <CodeBlock
          source={
            detail.source?.encoding === 'base64'
              ? `base64\n${detail.source.data}`
              : (detail.source?.data ?? detail.content)
          }
          language={detail.source?.encoding === 'base64' ? 'base64' : 'text'}
          data-testid="history-source"
        />
      ) : activeMode === 'diff' && diffRows ? (
        <div
          className={styles.diff}
          data-reading-size={readingSize}
          data-testid="history-diff"
          style={{ '--diff-gutter': gutterWidth } as CSSProperties}
        >
          {diffRows.map((row) => (
            <div key={row.num} className={styles.line} data-changed={row.changed || undefined}>
              <span className={styles.gutter} aria-hidden="true">
                {row.num}
              </span>
              <span className={styles.lineText}>
                {row.segments.length === 0
                  ? '\u200B'
                  : row.segments.map((seg, idx) =>
                      seg.kind === 'add' ? (
                        <ins key={idx} className={styles.ins}>
                          {seg.value}
                        </ins>
                      ) : seg.kind === 'del' ? (
                        <del key={idx} className={styles.del}>
                          {seg.value.replace(/\n/g, '↵')}
                        </del>
                      ) : (
                        <span key={idx}>{seg.value}</span>
                      ),
                    )}
              </span>
            </div>
          ))}
        </div>
      ) : detail?.contentMode === 'markdown' ? (
        <div className={styles.rendered} data-testid="history-content">
          <MarkdownBody
            markdown={detail.content}
            knownNotes={knownNotes}
            readingSize={readingSize}
            readingFont={readingFont}
            testId="history-markdown-body"
          />
        </div>
      ) : null}

      <Modal open={restoreModalOpen} onOpenChange={setRestoreModalOpen}>
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('reader.history.restoreConfirmTitle')}</ModalTitle>
            <ModalDescription>
              {isPartial
                ? t('reader.history.restoreConfirmPartial', {
                    when: formatExactDateTime(revision.createdAt, bcp47, t),
                  })
                : t('reader.history.restoreConfirmFull', {
                    when: formatExactDateTime(revision.createdAt, bcp47, t),
                  })}
            </ModalDescription>
          </ModalHeader>
          <ModalBody />
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="secondary">
                {t('common.actions.cancel')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="primary"
              tone="accent"
              onClick={handleConfirmRestore}
              data-testid="history-restore-confirm"
            >
              {t('reader.history.restoreConfirmButton')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </div>
  );
}
