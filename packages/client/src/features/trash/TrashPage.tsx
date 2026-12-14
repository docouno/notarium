import { useMemo, useState, type ReactElement } from 'react';
import { Link, useSearchParams } from 'react-router';
import {
  Badge,
  Button,
  Checkbox,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Icon,
  IconButton,
  Input,
  Link as InlineLink,
  List,
  ListRecord,
  Modal,
  ModalBody,
  ModalClose,
  ModalContent,
  ModalDescription,
  ModalFooter,
  ModalHeader,
  ModalTitle,
  PageHeader,
  SegmentedControl,
  StickyActionBar,
  Text,
  Tooltip,
  useToast,
} from '@docouno/unica';
import { Bot, Box, FileText, RotateCcw, Search, Trash2, User } from 'lucide-react';
import { noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type {
  ArchivedSpaceRecord,
  NoteDocument,
  TrashRestoreAvailability,
} from '../../data/types.js';
import { formatExactDateTime, formatTimeAgo, useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import styles from './Trash.module.css';

type AvailabilityFilter = 'all' | 'restorable' | 'unavailable';
type KindFilter = 'all' | 'notes' | 'spaces';

interface TrashRowEntry {
  readonly key: string;
  readonly kind: 'note' | 'space';
  readonly restorable: boolean;
  readonly availability: TrashRestoreAvailability;
  readonly title: string;
  readonly path: string;
  readonly timestamp: string;
  readonly note?: NoteDocument;
  readonly archivedSpace?: ArchivedSpaceRecord;
}

function isNoteRestorable(availability: TrashRestoreAvailability | undefined): boolean {
  return availability !== 'opaque' && availability !== 'gap';
}

export function TrashPage(): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { bcp47, t } = useI18n();
  const [searchParams, setSearchParams] = useSearchParams();

  const [query, setQuery] = useState('');
  const [selectedKeys, setSelectedKeys] = useState<ReadonlySet<string>>(() => new Set());
  const [statusDialog, setStatusDialog] = useState<{
    readonly title: string;
    readonly availability: TrashRestoreAvailability;
  } | null>(null);
  const [partialTarget, setPartialTarget] = useState<NoteDocument | null>(null);
  const [bulkPartialOpen, setBulkPartialOpen] = useState(false);
  const [purgeConfirmOpen, setPurgeConfirmOpen] = useState(false);

  const availabilityParam = searchParams.get('availability');
  const availability: AvailabilityFilter =
    availabilityParam === 'restorable' || availabilityParam === 'unavailable'
      ? availabilityParam
      : 'all';

  const tabParam = searchParams.get('tab');
  const kindTab: KindFilter = tabParam === 'notes' || tabParam === 'spaces' ? tabParam : 'all';

  const filterKey = `${space}:${availability}:${kindTab}:${query}`;
  const [trackedFilterKey, setTrackedFilterKey] = useState(filterKey);
  if (trackedFilterKey !== filterKey) {
    setTrackedFilterKey(filterKey);
    if (selectedKeys.size > 0) {
      setSelectedKeys(new Set());
    }
  }

  const trashedNotes = useMemo(() => {
    void dataVersion;
    return port.listTrashedNotes(space);
  }, [dataVersion, port, space]);

  const archivedSpaces = useMemo(() => {
    void dataVersion;
    return port.listArchivedSpaces();
  }, [dataVersion, port]);

  const showKindTabs = trashedNotes.length > 0 && archivedSpaces.length > 0;
  const effectiveKind: KindFilter = showKindTabs ? kindTab : 'all';

  const allRows = useMemo<readonly TrashRowEntry[]>(() => {
    const out: TrashRowEntry[] = [];
    for (const entry of archivedSpaces) {
      out.push({
        key: `space:${entry.slug}`,
        kind: 'space',
        restorable: true,
        availability: 'full',
        title: entry.name,
        path: `/s/${entry.slug}`,
        timestamp: entry.archivedAt,
        archivedSpace: entry,
      });
    }
    for (const note of trashedNotes) {
      const avail = note.restoreAvailability ?? 'full';
      out.push({
        key: `note:${note.id}`,
        kind: 'note',
        restorable: isNoteRestorable(avail),
        availability: avail,
        title: note.title,
        path: note.filePath,
        timestamp: note.deletedAt ?? note.modifiedAt,
        note,
      });
    }
    return out;
  }, [archivedSpaces, trashedNotes]);

  const filteredRows = useMemo(() => {
    const q = query.trim().toLowerCase();
    return allRows.filter((row) => {
      if (effectiveKind === 'notes' && row.kind !== 'note') {
        return false;
      }
      if (effectiveKind === 'spaces' && row.kind !== 'space') {
        return false;
      }
      if (availability === 'restorable' && !row.restorable) {
        return false;
      }
      if (availability === 'unavailable' && row.restorable) {
        return false;
      }
      if (q) {
        const hay = `${row.title} ${row.path}`.toLowerCase();
        if (!hay.includes(q)) {
          return false;
        }
      }
      return true;
    });
  }, [allRows, availability, effectiveKind, query]);

  const visibleKeySet = useMemo(() => new Set(filteredRows.map((r) => r.key)), [filteredRows]);
  const activeSelection = useMemo(
    () => filteredRows.filter((r) => selectedKeys.has(r.key)),
    [filteredRows, selectedKeys],
  );

  const selectedCount = activeSelection.length;
  const selectedRestorable = activeSelection.filter((r) => r.restorable);
  const selectedUnavailableCount = selectedCount - selectedRestorable.length;
  const selectedSpacesCount = activeSelection.filter((r) => r.kind === 'space').length;

  const allSelected = filteredRows.length > 0 && selectedCount === filteredRows.length;
  const someSelected = selectedCount > 0 && selectedCount < filteredRows.length;

  const setParam = (key: string, value: string, defaultValue: string): void => {
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        if (value === defaultValue) {
          next.delete(key);
        } else {
          next.set(key, value);
        }
        return next;
      },
      { replace: true },
    );
  };

  const toggleRow = (key: string, checked: boolean): void => {
    setSelectedKeys((prev) => {
      const next = new Set(prev);
      if (checked) {
        next.add(key);
      } else {
        next.delete(key);
      }
      return next;
    });
  };

  const toggleAllVisible = (checked: boolean): void => {
    if (checked) {
      setSelectedKeys(new Set(visibleKeySet));
    } else {
      setSelectedKeys(new Set());
    }
  };

  const removeKeyFromSelection = (key: string): void => {
    setSelectedKeys((prev) => {
      if (!prev.has(key)) {
        return prev;
      }
      const next = new Set(prev);
      next.delete(key);
      return next;
    });
  };

  const restoreSingleRow = (row: TrashRowEntry): void => {
    if (row.kind === 'space' && row.archivedSpace) {
      const restored = port.restoreArchivedSpace(row.archivedSpace.slug);
      if (restored) {
        removeKeyFromSelection(row.key);
        toast.show({
          title: t('trash.toastRestoredOne'),
          description: restored.name,
          status: 'success',
        });
      }
      return;
    }
    if (row.note) {
      if (row.availability === 'partial') {
        setPartialTarget(row.note);
        return;
      }
      const restored = port.restoreDeletedNote(row.note.id);
      if (restored) {
        removeKeyFromSelection(row.key);
        toast.show({
          title: t('trash.toastRestoredOne'),
          description: restored.title,
          status: 'success',
        });
      }
    }
  };

  const executeBulkRestore = (): void => {
    let restoredCount = 0;
    for (const row of selectedRestorable) {
      if (row.kind === 'space' && row.archivedSpace) {
        if (port.restoreArchivedSpace(row.archivedSpace.slug)) {
          restoredCount += 1;
        }
      } else if (row.note) {
        if (port.restoreDeletedNote(row.note.id)) {
          restoredCount += 1;
        }
      }
    }
    setSelectedKeys(new Set());
    setBulkPartialOpen(false);
    if (selectedUnavailableCount > 0) {
      toast.show({
        title: t('trash.toastRestoredSkipped', {
          restored: restoredCount,
          skipped: selectedUnavailableCount,
        }),
        status: 'warning',
      });
    } else if (restoredCount > 0) {
      toast.show({
        title: t('trash.toastRestoredMany', { count: restoredCount }),
        status: 'success',
      });
    }
  };

  const selectedPartialCount = selectedRestorable.filter(
    (r) => r.availability === 'partial',
  ).length;

  const handleBulkRestore = (): void => {
    if (selectedPartialCount > 0) {
      setBulkPartialOpen(true);
      return;
    }
    executeBulkRestore();
  };

  const handleBulkPurge = (): void => {
    let purgedCount = 0;
    for (const row of activeSelection) {
      if (row.kind === 'space' && row.archivedSpace) {
        if (port.purgeArchivedSpace(row.archivedSpace.slug)) {
          purgedCount += 1;
        }
      } else if (row.note) {
        if (port.purgeNote(row.note.id)) {
          purgedCount += 1;
        }
      }
    }
    setSelectedKeys(new Set());
    setPurgeConfirmOpen(false);
    if (purgedCount > 0) {
      toast.show({
        title: t('trash.toastPurged', { count: purgedCount }),
        status: 'info',
      });
    }
  };

  const hasFilters = Boolean(query.trim() || availability !== 'all' || effectiveKind !== 'all');

  const statusMeta = (
    avail: TrashRestoreAvailability,
  ): { readonly label: string; readonly badgeStatus: 'warning' | 'neutral' | 'danger' } | null => {
    if (avail === 'partial') {
      return { label: t('trash.statusPartial'), badgeStatus: 'warning' };
    }
    if (avail === 'opaque') {
      return { label: t('trash.statusOpaque'), badgeStatus: 'neutral' };
    }
    if (avail === 'gap') {
      return { label: t('trash.statusGap'), badgeStatus: 'danger' };
    }
    return null;
  };

  return (
    <div className={styles.page} data-testid="trash-page">
      <PageHeader
        mark={<Icon icon={Trash2} usage="slot" size="l" color="muted" />}
        title={t('trash.title')}
        description={t('trash.subtitle')}
      />

      {allRows.length > 0 && (
        <div className={styles.toolbar} data-testid="trash-toolbar">
          <div className={styles.searchWrap}>
            <Input
              size="s"
              iconLeft={Search}
              clearable
              value={query}
              onChange={(event) => setQuery(event.currentTarget.value)}
              onClear={() => setQuery('')}
              placeholder={t('trash.searchPlaceholder')}
              aria-label={t('trash.searchAria')}
              data-testid="trash-search"
            />
          </div>

          <div className={styles.filterGroup}>
            {showKindTabs && (
              <SegmentedControl
                size="s"
                aria-label={t('trash.kindAria')}
                value={effectiveKind}
                onValueChange={(next) => setParam('tab', next, 'all')}
                items={[
                  { value: 'all', label: t('trash.kindAll') },
                  { value: 'notes', label: t('trash.kindNotes') },
                  { value: 'spaces', label: t('trash.kindSpaces') },
                ]}
              />
            )}

            <SegmentedControl
              size="s"
              aria-label={t('trash.availabilityAria')}
              value={availability}
              onValueChange={(next) => setParam('availability', next, 'all')}
              items={[
                { value: 'all', label: t('trash.availabilityAll') },
                { value: 'restorable', label: t('trash.availabilityRestorable') },
                { value: 'unavailable', label: t('trash.availabilityUnavailable') },
              ]}
            />
          </div>
        </div>
      )}

      {allRows.length === 0 ? (
        <Empty size="m" data-testid="trash-empty">
          <EmptyMedia icon={Trash2} color="muted" />
          <EmptyTitle>{t('trash.emptyTitle')}</EmptyTitle>
          <EmptyDescription>{t('trash.emptyBody')}</EmptyDescription>
        </Empty>
      ) : filteredRows.length === 0 ? (
        <Empty size="m" data-testid="trash-empty-filtered">
          <EmptyMedia icon={Search} color="muted" />
          <EmptyTitle>{t('trash.emptyFilteredTitle')}</EmptyTitle>
          <EmptyDescription>{t('trash.emptyFilteredBody')}</EmptyDescription>
          {hasFilters && (
            <EmptyActions>
              <Button
                size="s"
                variant="secondary"
                onClick={() => {
                  setQuery('');
                  setSearchParams({}, { replace: true });
                }}
              >
                {t('trash.clearFilters')}
              </Button>
            </EmptyActions>
          )}
        </Empty>
      ) : (
        <div className={styles.listStack}>
          <div className={styles.selectBar}>
            <div className={styles.selectBarLeft}>
              <Checkbox
                size="s"
                checked={allSelected}
                indeterminate={someSelected}
                onCheckedChange={toggleAllVisible}
                label={
                  selectedCount > 0
                    ? t('trash.selectedCount', { count: selectedCount })
                    : t('trash.selectAll')
                }
                data-testid="trash-select-all"
              />
            </div>
            <Text as="span" size="caption-l" color="subtle" className={styles.tabular}>
              {filteredRows.length}
            </Text>
          </div>

          <List framed markers={false} aria-label={t('trash.title')} data-testid="trash-list">
            {filteredRows.map((row) => {
              const checked = selectedKeys.has(row.key);
              const pill = statusMeta(row.availability);
              const author = row.note?.deletedBy ?? row.archivedSpace?.archivedBy ?? null;
              const isExternal = Boolean(row.note?.deletedExternal);
              const relTime = formatTimeAgo(row.timestamp, bcp47, t, port.nowMs());
              const exactTime = formatExactDateTime(row.timestamp, bcp47, t);

              return (
                <ListRecord
                  key={row.key}
                  data-selected={checked ? 'true' : undefined}
                  data-testid={`trash-row-${row.key}`}
                  selection={
                    <Checkbox
                      size="s"
                      checked={checked}
                      onCheckedChange={(next) => toggleRow(row.key, next)}
                      aria-label={row.title}
                      data-testid={`trash-check-${row.key}`}
                    />
                  }
                  media={
                    <Icon
                      icon={row.kind === 'space' ? Box : FileText}
                      size="s"
                      color="muted"
                      usage="slot"
                    />
                  }
                  label={
                    row.note ? (
                      <InlineLink asChild size="inherit" tone="inherit" underline="hover">
                        <Link to={noteRoute(row.note.id)}>{row.title}</Link>
                      </InlineLink>
                    ) : (
                      row.title
                    )
                  }
                  signal={
                    row.kind === 'space' || pill ? (
                      <span className={styles.rowSignals}>
                        {row.kind === 'space' && (
                          <Badge size="s" status="neutral">
                            {t('trash.spaceTag')}
                          </Badge>
                        )}
                        {pill && (
                          <button
                            type="button"
                            className={styles.statusPillButton}
                            aria-label={`${pill.label}: ${row.title}`}
                            aria-haspopup="dialog"
                            onClick={() =>
                              setStatusDialog({ title: row.title, availability: row.availability })
                            }
                            data-testid={`trash-status-${row.key}`}
                          >
                            <Badge size="s" status={pill.badgeStatus}>
                              {pill.label}
                            </Badge>
                          </button>
                        )}
                      </span>
                    ) : undefined
                  }
                  supporting={
                    <span className={styles.rowMetaLine}>
                      <span className={styles.rowPath}>{row.path}</span>
                      {row.archivedSpace && (
                        <span>
                          {t('trash.spaceNotesCount', { count: row.archivedSpace.noteCount })}
                        </span>
                      )}
                      {isExternal ? (
                        <span>{t('trash.removedExternal')}</span>
                      ) : author ? (
                        <span className={styles.rowAuthor}>
                          <Icon
                            icon={author.agent ? Bot : User}
                            size="s"
                            color="muted"
                            usage="slot"
                          />
                          <span>{t('trash.deletedBy', { author: author.displayName })}</span>
                        </span>
                      ) : null}
                    </span>
                  }
                  meta={<span title={exactTime}>{relTime}</span>}
                  actions={
                    row.restorable ? (
                      <Tooltip label={t('trash.restoreOneAria', { title: row.title })}>
                        <IconButton
                          size="s"
                          variant="ghost"
                          icon={RotateCcw}
                          aria-label={t('trash.restoreOneAria', { title: row.title })}
                          onClick={() => restoreSingleRow(row)}
                          data-testid={`trash-restore-${row.key}`}
                        />
                      </Tooltip>
                    ) : (
                      <span className={styles.actionPlaceholder} aria-hidden="true" />
                    )
                  }
                />
              );
            })}
          </List>
        </div>
      )}

      {selectedCount > 0 && (
        <StickyActionBar
          aria-label={t('trash.selectedCount', { count: selectedCount })}
          data-testid="trash-bulk-bar"
          actions={
            <div className={styles.bulkActions}>
              <Button
                size="s"
                variant="secondary"
                iconLeft={RotateCcw}
                disabled={selectedRestorable.length === 0}
                onClick={handleBulkRestore}
                data-testid="trash-bulk-restore"
              >
                {t('trash.restoreSelected', { count: selectedRestorable.length })}
              </Button>
              <Button
                size="s"
                variant="primary"
                tone="danger"
                iconLeft={Trash2}
                onClick={() => setPurgeConfirmOpen(true)}
                data-testid="trash-bulk-purge"
              >
                {t('trash.deleteSelected', { count: selectedCount })}
              </Button>
            </div>
          }
        >
          <div className={styles.bulkInfo}>
            <Text as="span" size="body-s" weight="semibold">
              {t('trash.selectedCount', { count: selectedCount })}
            </Text>
            {selectedUnavailableCount > 0 && (
              <Text as="span" size="caption-l" color="muted">
                {t('trash.bulkBreakdown', {
                  restorable: selectedRestorable.length,
                  unavailable: selectedUnavailableCount,
                })}
              </Text>
            )}
            <Button
              size="s"
              variant="ghost"
              onClick={() => setSelectedKeys(new Set())}
              data-testid="trash-clear-selection"
            >
              {t('trash.clearSelection')}
            </Button>
          </div>
        </StickyActionBar>
      )}

      {/* Recovery status explanation dialog */}
      <Modal
        open={Boolean(statusDialog)}
        onOpenChange={(open) => {
          if (!open) {
            setStatusDialog(null);
          }
        }}
      >
        <ModalContent width="s">
          <ModalHeader>
            <ModalTitle>{t('trash.statusDialogTitle')}</ModalTitle>
            <ModalDescription>{statusDialog?.title ?? ''}</ModalDescription>
          </ModalHeader>
          <ModalBody>
            <Text as="p" size="body-s" color="secondary">
              {statusDialog?.availability === 'partial'
                ? t('trash.statusPartialDesc')
                : statusDialog?.availability === 'opaque'
                  ? t('trash.statusOpaqueDesc')
                  : t('trash.statusGapDesc')}
            </Text>
          </ModalBody>
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="secondary">
                {t('common.actions.close')}
              </Button>
            </ModalClose>
          </ModalFooter>
        </ModalContent>
      </Modal>

      {/* Partial copy restore confirmation */}
      <Modal
        open={Boolean(partialTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setPartialTarget(null);
          }
        }}
      >
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('trash.partialConfirmTitle')}</ModalTitle>
            <ModalDescription>
              {t('trash.partialConfirmBody', { title: partialTarget?.title ?? '' })}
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
                if (partialTarget) {
                  const restored = port.restoreDeletedNote(partialTarget.id);
                  if (restored) {
                    removeKeyFromSelection(`note:${partialTarget.id}`);
                    toast.show({
                      title: t('trash.toastRestoredOne'),
                      description: restored.title,
                      status: 'success',
                    });
                  }
                  setPartialTarget(null);
                }
              }}
              data-testid="trash-partial-confirm"
            >
              {t('trash.partialConfirmAction')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>

      {/* Bulk partial copy restore confirmation */}
      <Modal open={bulkPartialOpen} onOpenChange={setBulkPartialOpen}>
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('trash.partialConfirmTitle')}</ModalTitle>
            <ModalDescription>
              {t('trash.partialBulkConfirmBody', {
                count: selectedPartialCount,
                total: selectedRestorable.length,
              })}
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
              onClick={executeBulkRestore}
              data-testid="trash-bulk-partial-confirm"
            >
              {t('trash.partialConfirmAction')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>

      {/* Permanent bulk deletion confirmation */}
      <Modal open={purgeConfirmOpen} onOpenChange={setPurgeConfirmOpen}>
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('trash.purgeConfirmTitle')}</ModalTitle>
            <ModalDescription>
              {t('trash.purgeConfirmBody', { count: selectedCount })}
            </ModalDescription>
          </ModalHeader>
          {selectedSpacesCount > 0 && (
            <ModalBody>
              <Text as="p" size="body-s" color="danger">
                {t('trash.purgeConfirmSpaces', { count: selectedSpacesCount })}
              </Text>
            </ModalBody>
          )}
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="ghost">
                {t('common.actions.cancel')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="primary"
              tone="danger"
              onClick={handleBulkPurge}
              data-testid="trash-purge-confirm"
            >
              {t('trash.purgeConfirmAction')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </div>
  );
}
