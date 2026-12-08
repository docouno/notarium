import { useState, type ReactElement } from 'react';
import {
  Alert,
  AlertActions,
  AlertDescription,
  AlertTitle,
  Button,
  Divider,
  Modal,
  ModalBody,
  ModalClose,
  ModalContent,
  ModalDescription,
  ModalFooter,
  ModalHeader,
  ModalTitle,
  Title,
} from '@docouno/unica';
import { RotateCcw, Trash2 } from 'lucide-react';
import type { NoteDocument, NoteSummary, ReadingFont, ReadingSize } from '../../data/types.js';
import { formatExactDateTime, useI18n } from '../../i18n/index.js';
import { MarkdownBody } from '../../markdown/MarkdownBody.js';
import styles from './ReaderPages.module.css';

export interface DeletedNoteViewProps {
  readonly note: NoteDocument;
  readonly knownNotes: readonly NoteSummary[];
  readonly readingSize: ReadingSize;
  readonly readingFont: ReadingFont;
  readonly onRestore: () => void;
  readonly onPurge: () => void;
}

export function DeletedNoteView({
  note,
  knownNotes,
  readingSize,
  readingFont,
  onRestore,
  onPurge,
}: DeletedNoteViewProps): ReactElement {
  const { bcp47, t } = useI18n();
  const [confirmPurge, setConfirmPurge] = useState(false);
  const [confirmPartial, setConfirmPartial] = useState(false);
  const availability = note.restoreAvailability ?? 'full';
  const canRestore = availability === 'full' || availability === 'partial';

  const bannerDescription = (() => {
    if (availability === 'opaque') {
      return t('trash.statusOpaqueDesc');
    }
    if (availability === 'gap') {
      return t('trash.statusGapDesc');
    }
    const base = note.deletedAt
      ? t('reader.deleted.bannerBodyAt', {
          when: formatExactDateTime(note.deletedAt, bcp47, t),
        })
      : t('reader.deleted.bannerBody');
    return availability === 'partial' ? `${base} ${t('trash.statusPartialDesc')}` : base;
  })();

  const handleRestoreClick = (): void => {
    if (availability === 'partial') {
      setConfirmPartial(true);
      return;
    }
    onRestore();
  };

  return (
    <article className={styles.article} data-testid="deleted-note-view">
      <Alert status={canRestore ? 'warning' : 'danger'} size="s">
        <AlertTitle>{t('reader.deleted.bannerTitle')}</AlertTitle>
        <AlertDescription>{bannerDescription}</AlertDescription>
        <AlertActions>
          <Button
            size="s"
            variant="secondary"
            iconLeft={RotateCcw}
            disabled={!canRestore}
            onClick={handleRestoreClick}
            data-testid="deleted-note-restore"
          >
            {t('reader.deleted.restore')}
          </Button>
          <Button
            size="s"
            variant="ghost"
            tone="danger"
            iconLeft={Trash2}
            onClick={() => setConfirmPurge(true)}
            data-testid="deleted-note-purge"
          >
            {t('reader.deleted.purge')}
          </Button>
        </AlertActions>
      </Alert>

      <header className={styles.noteHeader}>
        <Title as="h1" size="heading-xl">
          {note.title}
        </Title>
      </header>

      <Divider />

      <div className={styles.deletedPreview}>
        {availability === 'opaque' && note.deletedSource ? (
          <pre
            className={`${styles.deletedSourcePre} unica-scrollbar unica-scrollbar--compact`}
            tabIndex={0}
            data-testid="deleted-source-body"
          >
            {note.deletedSource}
          </pre>
        ) : availability === 'gap' ? (
          <Alert status="neutral" size="s" data-testid="deleted-gap-notice">
            <AlertTitle>{t('trash.statusGap')}</AlertTitle>
            <AlertDescription>{t('trash.statusGapDesc')}</AlertDescription>
          </Alert>
        ) : (
          <MarkdownBody
            markdown={note.markdown}
            knownNotes={knownNotes}
            readingSize={readingSize}
            readingFont={readingFont}
            testId="deleted-markdown-body"
          />
        )}
      </div>

      <Modal open={confirmPartial} onOpenChange={setConfirmPartial}>
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('trash.partialConfirmTitle')}</ModalTitle>
            <ModalDescription>
              {t('trash.partialConfirmBody', { title: note.title })}
            </ModalDescription>
          </ModalHeader>
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="ghost">
                {t('common.actions.cancel')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="secondary"
              iconLeft={RotateCcw}
              onClick={() => {
                setConfirmPartial(false);
                onRestore();
              }}
              data-testid="deleted-note-partial-confirm"
            >
              {t('trash.partialConfirmAction')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>

      <Modal open={confirmPurge} onOpenChange={setConfirmPurge}>
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('reader.deleted.purgeConfirmTitle')}</ModalTitle>
            <ModalDescription>
              {t('reader.deleted.purgeConfirmBody', { title: note.title })}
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
              tone="danger"
              onClick={() => {
                setConfirmPurge(false);
                onPurge();
              }}
              data-testid="deleted-note-purge-confirm"
            >
              {t('reader.deleted.purgeConfirmButton')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </article>
  );
}
