import { useMemo, useState, type ReactElement } from 'react';
import { Link, useNavigate, useSearchParams } from 'react-router';
import {
  Alert,
  AlertDescription,
  AlertTitle,
  AppShellAside,
  Badge,
  Button,
  CollapsibleRow,
  DisclosureList,
  Divider,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Icon,
  IconButton,
  Link as InlineLink,
  ListRecord,
  Menu,
  MenuContent,
  MenuItem,
  MenuSeparator,
  MenuTrigger,
  Modal,
  ModalClose,
  ModalContent,
  ModalDescription,
  ModalFooter,
  ModalHeader,
  ModalTitle,
  PageHeader,
  PropertyRow,
  SectionNavTrigger,
  Select,
  Text,
  Tooltip,
  useToast,
} from '@docouno/unica';
import { AllocationBar, Meter } from '@docouno/unica/viz';
import {
  ArrowDown,
  ArrowUp,
  Brain,
  ExternalLink,
  Eye,
  EyeOff,
  FolderKanban,
  Layers,
  MoreVertical,
  Pin,
  PinOff,
  Plus,
  Trash2,
  User,
} from 'lucide-react';
import {
  abilityDetailRoute,
  effectiveSlug,
  memoryNoteRoute,
  noteRoute,
} from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type {
  AgentMemoryNote,
  ContextEntry,
  ContextLayerSnapshot,
  ContextScopeSnapshot,
} from '../../data/types.js';
import { formatCompactDate, useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { AgentsLayout } from './AgentsLayout.js';
import { PinPickerModal, type PinPickerIntent } from './PinPickerModal.js';
import styles from './Context.module.css';

const layerSeries = { role: 4, project: 1, personal: 3 } as const;

const BASE_ROLE_VALUE = '__base__';

function layerKeyFor(layer: ContextLayerSnapshot, scope: string): string {
  if (layer.id === 'role' && layer.roleId) {
    return `role:${layer.roleId}`;
  }
  if (layer.id === 'project') {
    return `project:${scope}`;
  }
  return 'personal';
}

function TokenMeter({
  tokens,
  budget,
  layerId,
  trimmed,
}: {
  readonly tokens: number;
  readonly budget: number;
  readonly layerId: 'role' | 'project' | 'personal';
  readonly trimmed?: boolean;
}): ReactElement {
  const { bcp47, t } = useI18n();
  const amount = tokens.toLocaleString(bcp47);
  const caption = t('agents.context.tokensShort', { tokens: amount });
  const total = t('agents.context.budgetLabel', {
    loaded: amount,
    budget: budget.toLocaleString(bcp47),
  });
  return (
    <Meter
      label={t('agents.context.budgetName')}
      locale={bcp47}
      value={tokens}
      max={budget}
      series={layerSeries[layerId]}
      caption={caption}
      valueText={trimmed ? total + ', ' + t('agents.context.trimmedBadge') : total}
      excluded={!!trimmed}
      statusInRow
    />
  );
}

function ContextEntryRow({
  entry,
  index,
  total,
  budget,
  layerId,
  editable,
  activeSpace,
  onMove,
  onUnpin,
  onOpenAddNotes,
  onRemoveFromSet,
  onRequestDeleteSet,
}: {
  readonly entry: ContextEntry;
  readonly index: number;
  readonly total: number;
  readonly budget: number;
  readonly layerId: 'role' | 'project' | 'personal';
  readonly editable: boolean;
  readonly activeSpace: string;
  readonly onMove: (from: number, to: number) => void;
  readonly onUnpin: () => void;
  readonly onOpenAddNotes: (setId: string, setName: string) => void;
  readonly onRemoveFromSet: (setId: string, noteId: string) => void;
  readonly onRequestDeleteSet: (setId: string, setName: string) => void;
}): ReactElement {
  const { t } = useI18n();
  const navigate = useNavigate();

  if (entry.kind === 'pin') {
    const { pin } = entry;
    const href = noteRoute(pin.noteId, effectiveSlug(pin.slug, pin.title));
    const hasSignals = pin.isFolderPage || pin.space !== activeSpace || pin.trimmed;
    return (
      <CollapsibleRow
        data-trimmed={pin.trimmed ? 'true' : undefined}
        data-testid={`context-pin-${pin.noteId}`}
        label={pin.title}
        signal={
          hasSignals ? (
            <span className={styles.entryChips}>
              {pin.isFolderPage && (
                <Badge size="s" status="neutral">
                  {t('agents.context.folderPageChip')}
                </Badge>
              )}
              {pin.space !== activeSpace && (
                <Badge size="s" status="neutral">
                  {pin.space}
                </Badge>
              )}
              {pin.trimmed && (
                <Badge size="s" status="warning">
                  {t('agents.context.trimmedBadge')}
                </Badge>
              )}
            </span>
          ) : undefined
        }
        meta={
          <TokenMeter
            tokens={pin.tokens}
            budget={budget}
            layerId={layerId}
            {...(pin.trimmed ? { trimmed: true } : {})}
          />
        }
        actions={
          <Menu>
            <MenuTrigger asChild>
              <IconButton
                size="s"
                variant="ghost"
                icon={MoreVertical}
                aria-label={pin.title}
                data-testid={`context-pin-menu-${pin.noteId}`}
              />
            </MenuTrigger>
            <MenuContent align="end">
              <MenuItem
                icon={ExternalLink}
                onClick={() => {
                  Promise.resolve(navigate(href)).catch(() => undefined);
                }}
              >
                {t('agents.context.openNote')}
              </MenuItem>
              {editable && total > 1 && (
                <>
                  <MenuSeparator />
                  <MenuItem
                    icon={ArrowUp}
                    disabled={index === 0}
                    onClick={() => onMove(index, index - 1)}
                  >
                    {t('agents.context.moveUpAria')}
                  </MenuItem>
                  <MenuItem
                    icon={ArrowDown}
                    disabled={index === total - 1}
                    onClick={() => onMove(index, index + 1)}
                  >
                    {t('agents.context.moveDownAria')}
                  </MenuItem>
                </>
              )}
              {editable && (
                <>
                  <MenuSeparator />
                  <MenuItem icon={PinOff} tone="danger" onClick={onUnpin}>
                    {t('agents.context.unpin')}
                  </MenuItem>
                </>
              )}
            </MenuContent>
          </Menu>
        }
      >
        <div className={styles.entryBody}>
          <Text as="p" size="caption-l" color="secondary" className={styles.entryExcerpt}>
            {pin.excerpt}
          </Text>
          <div className={styles.entryMetaRow}>
            <Text as="span" size="caption-l" color="subtle">
              {t('agents.context.wordsCount', { count: pin.wordCount })}
            </Text>
            {pin.tags.map((tag) => (
              <Badge key={tag} size="s" status="neutral">
                #{tag}
              </Badge>
            ))}
          </div>
        </div>
      </CollapsibleRow>
    );
  }

  const { set } = entry;
  return (
    <CollapsibleRow
      data-trimmed={set.trimmed ? 'true' : undefined}
      data-testid={`context-set-${set.id}`}
      media={<Icon icon={Layers} size="s" color="muted" usage="slot" />}
      label={set.name}
      signal={
        <span className={styles.entryChips}>
          <Badge size="s" status="neutral">
            {t('agents.context.setBadge', { count: set.items.length })}
          </Badge>
          {set.loadedCount < set.items.length && (
            <Badge size="s" status="neutral">
              {t('agents.context.loadedOfTotal', {
                loaded: set.loadedCount,
                total: set.items.length,
              })}
            </Badge>
          )}
          {set.trimmed && (
            <Badge size="s" status="warning">
              {t('agents.context.trimmedBadge')}
            </Badge>
          )}
        </span>
      }
      meta={
        <TokenMeter
          tokens={set.tokens}
          budget={budget}
          layerId={layerId}
          {...(set.trimmed ? { trimmed: true } : {})}
        />
      }
      actions={
        editable ? (
          <Menu>
            <MenuTrigger asChild>
              <IconButton
                size="s"
                variant="ghost"
                icon={MoreVertical}
                aria-label={set.name}
                data-testid={`context-set-menu-${set.id}`}
              />
            </MenuTrigger>
            <MenuContent align="end">
              <MenuItem icon={Plus} onClick={() => onOpenAddNotes(set.id, set.name)}>
                {t('agents.context.addNotesToSet')}
              </MenuItem>
              {total > 1 && (
                <>
                  <MenuSeparator />
                  <MenuItem
                    icon={ArrowUp}
                    disabled={index === 0}
                    onClick={() => onMove(index, index - 1)}
                  >
                    {t('agents.context.moveUpAria')}
                  </MenuItem>
                  <MenuItem
                    icon={ArrowDown}
                    disabled={index === total - 1}
                    onClick={() => onMove(index, index + 1)}
                  >
                    {t('agents.context.moveDownAria')}
                  </MenuItem>
                </>
              )}
              <MenuSeparator />
              <MenuItem icon={PinOff} onClick={onUnpin}>
                {t('agents.context.unpin')}
              </MenuItem>
              <MenuItem
                icon={Trash2}
                tone="danger"
                onClick={() => onRequestDeleteSet(set.id, set.name)}
              >
                {t('agents.context.deleteSet')}
              </MenuItem>
            </MenuContent>
          </Menu>
        ) : undefined
      }
    >
      {set.items.length > 0 ? (
        <DisclosureList aria-label={set.name}>
          {set.items.map((item) => (
            <ListRecord
              key={item.noteId}
              label={
                item.available ? (
                  <InlineLink asChild size="inherit" tone="inherit" underline="hover">
                    <Link to={noteRoute(item.noteId, effectiveSlug(item.slug, item.title))}>
                      {item.title}
                    </Link>
                  </InlineLink>
                ) : (
                  <Text as="span" size="caption-l" color="subtle">
                    {item.title}
                  </Text>
                )
              }
              meta={
                item.available
                  ? t('agents.context.tokensShort', { tokens: item.tokens })
                  : undefined
              }
              actions={
                editable ? (
                  <Tooltip label={t('agents.context.removeFromSet')}>
                    <IconButton
                      size="s"
                      variant="ghost"
                      icon={PinOff}
                      aria-label={t('agents.context.removeFromSet')}
                      onClick={() => onRemoveFromSet(set.id, item.noteId)}
                    />
                  </Tooltip>
                ) : undefined
              }
            />
          ))}
        </DisclosureList>
      ) : (
        <div className={styles.entryBody}>
          <Text as="p" size="caption-l" color="subtle" className={styles.entryExcerpt}>
            {t('agents.context.emptyPinsTitle')}
          </Text>
        </div>
      )}
    </CollapsibleRow>
  );
}

function MemoryRow({
  memory,
  scope,
  budget,
  layerId,
  onToggleMuted,
}: {
  readonly memory: AgentMemoryNote;
  readonly scope: string;
  readonly budget: number;
  readonly layerId: 'role' | 'project' | 'personal';
  readonly onToggleMuted: () => void;
}): ReactElement {
  const { bcp47, t } = useI18n();
  const port = useDataPort();
  const navigate = useNavigate();
  const href = memoryNoteRoute(memory.id, memory.slug, scope);
  const hasSignals = memory.muted || memory.trimmed;

  return (
    <CollapsibleRow
      className={memory.muted ? styles.mutedRow : undefined}
      data-muted={memory.muted ? 'true' : undefined}
      data-testid={`context-memory-${memory.id}`}
      media={<Icon icon={Brain} size="s" color="muted" usage="slot" />}
      label={memory.category}
      signal={
        hasSignals ? (
          <span className={styles.entryChips}>
            {memory.muted && (
              <Badge size="s" status="neutral">
                {t('agents.context.mutedBadge')}
              </Badge>
            )}
            {memory.trimmed && !memory.muted && (
              <Badge size="s" status="warning">
                {t('agents.context.trimmedBadge')}
              </Badge>
            )}
          </span>
        ) : undefined
      }
      meta={
        <TokenMeter
          tokens={memory.tokens}
          budget={budget}
          layerId={layerId}
          {...(memory.trimmed && !memory.muted ? { trimmed: true } : {})}
        />
      }
      actions={
        <Menu>
          <MenuTrigger asChild>
            <IconButton size="s" variant="ghost" icon={MoreVertical} aria-label={memory.title} />
          </MenuTrigger>
          <MenuContent align="end">
            <MenuItem
              icon={ExternalLink}
              onClick={() => {
                Promise.resolve(navigate(href)).catch(() => undefined);
              }}
            >
              {t('agents.context.openNote')}
            </MenuItem>
            <MenuItem
              icon={memory.muted ? Eye : EyeOff}
              onClick={onToggleMuted}
              data-testid={`context-memory-mute-${memory.id}`}
            >
              {memory.muted ? t('agents.context.unmuteMemory') : t('agents.context.muteMemory')}
            </MenuItem>
          </MenuContent>
        </Menu>
      }
    >
      <div className={styles.entryBody}>
        <Text as="p" size="caption-l" color="secondary" className={styles.entryExcerpt}>
          {memory.summary}
        </Text>
        <div className={styles.entryMetaRow}>
          <Text as="span" size="caption-l" color="subtle">
            {t('agents.context.recordedBy', { author: memory.recordedBy })} ·{' '}
            {formatCompactDate(memory.updatedAt, bcp47, port.nowMs())}
          </Text>
          <InlineLink asChild size="caption-l" underline="hover">
            <Link to={href}>{t('agents.context.openNote')}</Link>
          </InlineLink>
        </div>
      </div>
    </CollapsibleRow>
  );
}

export function ContextPage({ scope }: { readonly scope: string }): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();
  const [searchParams, setSearchParams] = useSearchParams();

  const roleLocator = searchParams.get('role');

  const snapshot = useMemo<ContextScopeSnapshot>(() => {
    void dataVersion;
    return port.getContextScope(space, scope, roleLocator);
  }, [dataVersion, port, roleLocator, scope, space]);

  const projectRoles = snapshot.availableRoles.filter((r) => r.group === 'project');
  const spaceRoles = snapshot.availableRoles.filter((r) => r.group === 'space');
  const personalRoles = snapshot.availableRoles.filter((r) => r.group === 'personal');

  const handleRoleChange = (next: string): void => {
    setSearchParams(
      (prev) => {
        const params = new URLSearchParams(prev);
        if (!next || next === BASE_ROLE_VALUE) {
          params.delete('role');
        } else {
          params.set('role', next);
        }
        return params;
      },
      { replace: true },
    );
  };

  return (
    <AgentsLayout>
      <div className={styles.page} data-testid={`context-page-${scope}`}>
        <SectionNavTrigger
          compactOnly
          label={t('agents.nav.context')}
          closeLabel={t('common.actions.close')}
        >
          <Icon
            icon={scope === 'personal' ? User : FolderKanban}
            usage="slot"
            size="s"
            color="muted"
          />
          <span>
            {scope === 'personal' ? t('agents.nav.personal') : (snapshot.projectName ?? scope)}
          </span>
        </SectionNavTrigger>

        <PageHeader
          title={t('agents.context.title')}
          description={t('agents.context.subtitle')}
          actions={
            <div className={styles.roleSelectWrap}>
              <Text as="span" size="caption-l" color="muted">
                {t('agents.context.effectiveRole')}
              </Text>
              <Select
                size="s"
                width="auto"
                aria-label={t('agents.context.effectiveRole')}
                value={snapshot.effectiveRole?.locator ?? BASE_ROLE_VALUE}
                onValueChange={(next) => handleRoleChange(next ?? BASE_ROLE_VALUE)}
                data-testid="context-role-select"
                options={[
                  { value: BASE_ROLE_VALUE, label: t('agents.context.baseContext') },
                  ...(projectRoles.length > 0
                    ? [
                        {
                          label: t('agents.context.roleGroupProject'),
                          options: projectRoles.map(({ role }) => ({
                            value: role.locator,
                            label: role.title,
                          })),
                        },
                      ]
                    : []),
                  ...(spaceRoles.length > 0
                    ? [
                        {
                          label: t('agents.context.roleGroupSpace'),
                          options: spaceRoles.map(({ role }) => ({
                            value: role.locator,
                            label: role.title,
                          })),
                        },
                      ]
                    : []),
                  ...(personalRoles.length > 0
                    ? [
                        {
                          label: t('agents.context.roleGroupPersonal'),
                          options: personalRoles.map(({ role }) => ({
                            value: role.locator,
                            label: role.title,
                          })),
                        },
                      ]
                    : []),
                ]}
              />
            </div>
          }
        />

        <ContextOverview
          key={JSON.stringify([space, scope, snapshot.effectiveRole?.id])}
          snapshot={snapshot}
        />
      </div>
    </AgentsLayout>
  );
}

function ContextOverview({ snapshot }: { readonly snapshot: ContextScopeSnapshot }): ReactElement {
  const { bcp47, t } = useI18n();
  const [selected, setSelected] = useState<string[]>([]);
  const layers = snapshot.layers.filter((layer) => !selected.length || selected.includes(layer.id));
  return (
    <>
      <div className={styles.budgetCard} data-testid="context-budget-bar">
        <AllocationBar
          label={t('agents.context.budgetName')}
          items={snapshot.layers.map((layer) => ({
            id: layer.id,
            label:
              layer.id === 'role'
                ? t('agents.context.roleLayer')
                : layer.id === 'project'
                  ? t('agents.context.projectLayer')
                  : t('agents.nav.personal'),
            value: layer.tokens,
            series: layerSeries[layer.id],
            excluded: layer.trimmedTokens,
          }))}
          max={snapshot.budgetTokens}
          locale={bcp47}
          messages={{ excluded: (amount) => t('agents.context.budgetSkipped', { amount }) }}
          {...(snapshot.layers.length > 1
            ? { selectionMode: 'multiple' as const, value: selected, onValueChange: setSelected }
            : {})}
          summary={
            <div className={styles.budgetMeta} aria-live="polite" aria-atomic="true">
              <div className={styles.budgetUsage}>
                <strong>≈{snapshot.loadedTokens.toLocaleString(bcp47)}</strong>
                {t('agents.context.budgetLimit', {
                  budget: snapshot.budgetTokens.toLocaleString(bcp47),
                })}
              </div>
              <div className={styles.budgetBalance}>
                <span>
                  {t('agents.context.budgetFree', {
                    free: (snapshot.budgetTokens - snapshot.loadedTokens).toLocaleString(bcp47),
                  })}
                </span>
                {snapshot.trimmedTokens > 0 && (
                  <Badge size="s" status="warning">
                    {t('agents.context.budgetSkipped', {
                      amount: snapshot.trimmedTokens.toLocaleString(bcp47),
                    })}
                  </Badge>
                )}
              </div>
            </div>
          }
        />
      </div>

      {layers.map((layer) => (
        <ContextLayer
          key={layer.id}
          layer={layer}
          scope={snapshot.scope}
          budget={snapshot.budgetTokens}
        />
      ))}
    </>
  );
}

function ContextLayer({
  layer,
  scope,
  budget,
}: {
  readonly layer: ContextLayerSnapshot;
  readonly scope: string;
  readonly budget: number;
}): ReactElement {
  const { space } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { t, bcp47 } = useI18n();
  const layerKey = layerKeyFor(layer, scope);
  const pinsTitle =
    layer.id === 'role'
      ? t('agents.context.rolePins')
      : layer.id === 'project'
        ? t('agents.context.projectPins')
        : t('agents.context.personalPins');
  const memoryTitle =
    layer.id === 'project' ? t('agents.context.projectMemory') : t('agents.context.personalMemory');
  const [pickerOpen, setPickerOpen] = useState(false);
  const [pickerIntent, setPickerIntent] = useState<PinPickerIntent>({ mode: 'pin' });
  const [deleteSetTarget, setDeleteSetTarget] = useState<{
    readonly id: string;
    readonly name: string;
  } | null>(null);

  const memoryTotalTokens = layer.memories
    .filter((m) => !m.muted)
    .reduce((acc, m) => acc + m.tokens, 0);
  const mutedMemoryCount = layer.memories.filter((m) => m.muted).length;

  return (
    <div className={styles.layerPanel} data-testid={`context-layer-${layer.id}`}>
      {layer.id === 'role' && layer.roleDisabled && (
        <Alert status="warning">
          <AlertTitle>{t('agents.context.roleDisabledTitle')}</AlertTitle>
          <AlertDescription>{t('agents.context.roleDisabledBody')}</AlertDescription>
        </Alert>
      )}

      {/* Pinned notes & sets */}
      <section className={styles.block} data-testid={`context-pins-${layer.id}`}>
        <div className={styles.blockHead}>
          <div className={styles.blockHeadTitle}>
            <Text as="div" size="body-s" weight="semibold">
              {pinsTitle}
            </Text>
            <span className={styles.blockCount}>{layer.entries.length}</span>
          </div>
          {layer.editable && layer.entries.length > 0 && (
            <Tooltip label={t('agents.context.addPinAria')}>
              <IconButton
                size="s"
                variant="ghost"
                icon={Plus}
                aria-label={`${pinsTitle} · ${t('agents.context.addPinAria')}`}
                onClick={() => {
                  setPickerIntent({ mode: 'pin' });
                  setPickerOpen(true);
                }}
                data-testid={`context-add-pin-${layer.id}`}
              />
            </Tooltip>
          )}
        </div>

        {layer.trimmedTokens > 0 && (
          <Text as="p" size="caption-l" color="muted" className={styles.blockCaption}>
            {t('agents.context.overBudgetCaption', {
              trimmed: layer.trimmedTokens.toLocaleString(bcp47),
            })}
          </Text>
        )}

        {layer.entries.length === 0 ? (
          <Empty size="s" data-testid={`context-pins-empty-${layer.id}`}>
            <EmptyMedia icon={Pin} color="muted" />
            <EmptyTitle>{t('agents.context.emptyPinsTitle')}</EmptyTitle>
            <EmptyDescription>{t('agents.context.emptyPinsBody')}</EmptyDescription>
            {layer.editable && (
              <EmptyActions>
                <Button
                  size="s"
                  variant="secondary"
                  iconLeft={Plus}
                  onClick={() => {
                    setPickerIntent({ mode: 'pin' });
                    setPickerOpen(true);
                  }}
                >
                  {t('agents.context.addPinnedNote')}
                </Button>
              </EmptyActions>
            )}
          </Empty>
        ) : (
          <DisclosureList branches aria-label={pinsTitle} alignActions>
            {layer.entries.map((entry, idx) => (
              <ContextEntryRow
                key={entry.kind === 'pin' ? entry.pin.id : entry.set.id}
                entry={entry}
                index={idx}
                total={layer.entries.length}
                budget={budget}
                layerId={layer.id}
                editable={layer.editable}
                activeSpace={space}
                onMove={(from, to) => port.reorderContextEntry(layerKey, from, to)}
                onUnpin={() => {
                  const id = entry.kind === 'pin' ? entry.pin.id : entry.set.id;
                  port.unpinFromContext(layerKey, entry.kind, id);
                  toast.show({ title: t('agents.context.toastUnpinned'), status: 'info' });
                }}
                onOpenAddNotes={(setId, setName) => {
                  setPickerIntent({ mode: 'add-to-set', setId, setName });
                  setPickerOpen(true);
                }}
                onRemoveFromSet={(setId, noteId) => {
                  port.removeNoteFromContextSet(layerKey, setId, noteId);
                  toast.show({ title: t('agents.context.toastUnpinned'), status: 'info' });
                }}
                onRequestDeleteSet={(id, name) => setDeleteSetTarget({ id, name })}
              />
            ))}
          </DisclosureList>
        )}
      </section>

      {/* Memory block (only for Personal and Project layers) */}
      {layer.id !== 'role' && (
        <>
          <Divider />
          <section className={styles.block} data-testid={`context-memories-${layer.id}`}>
            <div className={styles.blockHead}>
              <div className={styles.blockHeadTitle}>
                <Text as="div" size="body-s" weight="semibold">
                  {memoryTitle}
                </Text>
                <span className={styles.blockCount}>{layer.memories.length}</span>
              </div>
            </div>

            <Text as="p" size="caption-l" color="muted" className={styles.blockCaption}>
              {layer.id === 'personal'
                ? t('agents.context.memoryProfileCaption')
                : `${t('agents.context.memoryProjectCaption', {
                    count: layer.memories.length,
                    tokens: memoryTotalTokens.toLocaleString(bcp47),
                  })}${
                    mutedMemoryCount > 0
                      ? ` ${t('agents.context.memoryProjectMuted', { muted: mutedMemoryCount })}`
                      : ''
                  }`}
            </Text>

            {layer.memories.length === 0 ? (
              <Text as="p" size="caption-l" color="subtle">
                {t('agents.context.emptyMemory')}
              </Text>
            ) : (
              <DisclosureList aria-label={memoryTitle} alignActions>
                {layer.memories.map((memory) => (
                  <MemoryRow
                    key={memory.id}
                    memory={memory}
                    scope={scope}
                    budget={budget}
                    layerId={layer.id}
                    onToggleMuted={() => {
                      const updated = port.toggleMemoryMuted(memory.id);
                      if (updated) {
                        toast.show({
                          title: updated.muted
                            ? t('agents.context.toastMemoryMuted')
                            : t('agents.context.toastMemoryUnmuted'),
                          description: updated.category,
                          status: 'info',
                        });
                      }
                    }}
                  />
                ))}
              </DisclosureList>
            )}
          </section>
        </>
      )}
      {pickerOpen && (
        <PinPickerModal
          open
          intent={pickerIntent}
          onOpenChange={setPickerOpen}
          onConfirmPin={(noteIds) => {
            for (const id of noteIds) {
              port.pinNoteToContext(layerKey, id);
            }
            toast.show({ title: t('agents.context.toastPinned'), status: 'success' });
          }}
          onConfirmCreateSet={(name, noteIds) => {
            port.createContextSet(layerKey, name, noteIds);
            toast.show({
              title: t('agents.context.toastSetCreated'),
              description: name,
              status: 'success',
            });
          }}
          onConfirmAddToSet={(setId, noteIds) => {
            port.addNotesToContextSet(layerKey, setId, noteIds);
            toast.show({ title: t('agents.context.toastPinned'), status: 'success' });
          }}
        />
      )}

      <Modal
        open={Boolean(deleteSetTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setDeleteSetTarget(null);
          }
        }}
      >
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('agents.context.deleteSetTitle')}</ModalTitle>
            <ModalDescription>
              {t('agents.context.deleteSetBody', { name: deleteSetTarget?.name ?? '' })}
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
              variant="primary"
              tone="danger"
              onClick={() => {
                if (deleteSetTarget) {
                  port.deleteContextSet(layerKey, deleteSetTarget.id);
                  toast.show({ title: t('agents.context.toastSetDeleted'), status: 'info' });
                  setDeleteSetTarget(null);
                }
              }}
            >
              {t('agents.context.deleteSet')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </div>
  );
}

export function ContextAside({ scope }: { readonly scope: string }): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();
  const [searchParams] = useSearchParams();

  const roleLocator = searchParams.get('role');
  const snapshot = useMemo(() => {
    void dataVersion;
    return port.getContextScope(space, scope, roleLocator);
  }, [dataVersion, port, roleLocator, scope, space]);

  const pinCount = snapshot.layers.reduce(
    (acc, l) => acc + l.entries.filter((e) => e.kind === 'pin').length,
    0,
  );
  const setCount = snapshot.layers.reduce(
    (acc, l) => acc + l.entries.filter((e) => e.kind === 'set').length,
    0,
  );

  return (
    <AppShellAside
      floatingHeader
      title={t('agents.context.asideHeading')}
      data-testid="context-aside"
    >
      <div className={styles.asideStack}>
        <PropertyRow label={t('agents.context.asideEffectiveRole')}>
          {snapshot.effectiveRole ? (
            <Link
              to={abilityDetailRoute(
                'role',
                snapshot.effectiveRole.source,
                snapshot.effectiveRole.locator,
              )}
              className={styles.inlineLink}
            >
              {snapshot.effectiveRole.title}
            </Link>
          ) : (
            <Text as="span" size="caption-l" color="secondary">
              {t('agents.context.baseContext')}
            </Text>
          )}
        </PropertyRow>

        <PropertyRow label={t('agents.context.asidePlacement')}>
          <Text as="span" size="caption-l" color="secondary">
            {scope === 'personal'
              ? t('agents.nav.personal')
              : `${snapshot.projectName ?? scope} · ${activeSpace.name}`}
          </Text>
        </PropertyRow>

        <PropertyRow label={t('agents.context.asideComposition')}>
          <Text as="span" size="caption-l" color="secondary">
            {t('agents.context.asidePinsCount', { count: pinCount })} ·{' '}
            {t('agents.context.asideSetsCount', { count: setCount })}
          </Text>
        </PropertyRow>

        {snapshot.autoSummary && (
          <PropertyRow label={t('agents.context.asideAuto')}>
            <Text as="span" size="caption-l" color="secondary">
              {t('agents.context.asideAutoValue', {
                notes: snapshot.autoSummary.notes,
                folders: snapshot.autoSummary.folders,
              })}
            </Text>
          </PropertyRow>
        )}
      </div>
    </AppShellAside>
  );
}
