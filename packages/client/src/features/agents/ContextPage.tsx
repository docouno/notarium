import { useMemo, useRef, useState, type KeyboardEvent, type ReactElement } from 'react';
import { Link, useNavigate, useSearchParams } from 'react-router';
import {
  Alert,
  AlertDescription,
  AlertTitle,
  AppShellAside,
  Badge,
  Button,
  Card,
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
  Divider,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Icon,
  IconButton,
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
  PropertyRow,
  Select,
  Text,
  Title,
  Tooltip,
  useToast,
} from '@docouno/unica';
import {
  ArrowDown,
  ArrowUp,
  Brain,
  ChevronRight,
  ExternalLink,
  Eye,
  EyeOff,
  Layers,
  MoreVertical,
  Pin,
  PinOff,
  Plus,
  Trash2,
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
  const { t } = useI18n();
  const pct = Math.min(100, Math.round((tokens / Math.max(1, budget)) * 100));
  return (
    <div className={styles.tokenMeter}>
      <span
        className={styles.meterTrack}
        role="progressbar"
        aria-valuenow={pct}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-label={t('agents.context.tokensShort', { tokens })}
      >
        <span
          className={styles.meterFill}
          data-layer={layerId}
          data-trimmed={trimmed ? 'true' : undefined}
          style={{ inlineSize: `${pct}%` }}
        />
      </span>
      <span className={styles.meterValue}>{t('agents.context.tokensShort', { tokens })}</span>
    </div>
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
  const [open, setOpen] = useState(false);

  if (entry.kind === 'pin') {
    const { pin } = entry;
    const href = noteRoute(pin.noteId, effectiveSlug(pin.slug, pin.title));
    return (
      <Card
        variant="outline"
        size="s"
        className={styles.entryCard}
        data-trimmed={pin.trimmed ? 'true' : undefined}
        data-testid={`context-pin-${pin.noteId}`}
      >
        <Collapsible open={open} onOpenChange={setOpen}>
          <div className={styles.entryRowHead}>
            <CollapsibleTrigger asChild>
              <button type="button" className={styles.entryToggle}>
                <Icon
                  icon={ChevronRight}
                  size="s"
                  usage="slot"
                  className={open ? styles.chevronOpen : styles.chevron}
                />
                <Text as="span" size="body-s" weight="medium" truncate>
                  {pin.title}
                </Text>
              </button>
            </CollapsibleTrigger>

            <div className={styles.entryChips}>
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
            </div>

            <TokenMeter
              tokens={pin.tokens}
              budget={budget}
              layerId={layerId}
              {...(pin.trimmed ? { trimmed: true } : {})}
            />

            <div className={styles.entryActions}>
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
            </div>
          </div>

          <CollapsibleContent>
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
          </CollapsibleContent>
        </Collapsible>
      </Card>
    );
  }

  const { set } = entry;
  return (
    <Card
      variant="outline"
      size="s"
      className={styles.entryCard}
      data-trimmed={set.trimmed ? 'true' : undefined}
      data-testid={`context-set-${set.id}`}
    >
      <Collapsible open={open} onOpenChange={setOpen}>
        <div className={styles.entryRowHead}>
          <CollapsibleTrigger asChild>
            <button type="button" className={styles.entryToggle}>
              <Icon
                icon={ChevronRight}
                size="s"
                usage="slot"
                className={open ? styles.chevronOpen : styles.chevron}
              />
              <Icon icon={Layers} size="s" color="muted" usage="slot" />
              <Text as="span" size="body-s" weight="medium" truncate>
                {set.name}
              </Text>
            </button>
          </CollapsibleTrigger>

          <div className={styles.entryChips}>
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
          </div>

          <TokenMeter
            tokens={set.tokens}
            budget={budget}
            layerId={layerId}
            {...(set.trimmed ? { trimmed: true } : {})}
          />

          {editable && (
            <div className={styles.entryActions}>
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
            </div>
          )}
        </div>

        <CollapsibleContent>
          <div className={styles.setItems}>
            {set.items.map((item) => (
              <div key={item.noteId} className={styles.setItemRow}>
                {item.available ? (
                  <Link
                    to={noteRoute(item.noteId, effectiveSlug(item.slug, item.title))}
                    className={styles.setItemLink}
                  >
                    {item.title}
                  </Link>
                ) : (
                  <Text as="span" size="caption-l" color="subtle">
                    {item.title}
                  </Text>
                )}
                <div className={styles.setItemMeta}>
                  {item.available && (
                    <span className={styles.meterValue}>
                      {t('agents.context.tokensShort', { tokens: item.tokens })}
                    </span>
                  )}
                  {editable && (
                    <Tooltip label={t('agents.context.removeFromSet')}>
                      <IconButton
                        size="s"
                        variant="ghost"
                        icon={PinOff}
                        aria-label={t('agents.context.removeFromSet')}
                        onClick={() => onRemoveFromSet(set.id, item.noteId)}
                      />
                    </Tooltip>
                  )}
                </div>
              </div>
            ))}
          </div>
        </CollapsibleContent>
      </Collapsible>
    </Card>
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
  const [open, setOpen] = useState(false);
  const href = memoryNoteRoute(memory.id, memory.slug, scope);

  return (
    <Card
      variant="outline"
      size="s"
      className={styles.entryCard}
      data-muted={memory.muted ? 'true' : undefined}
      data-testid={`context-memory-${memory.id}`}
    >
      <Collapsible open={open} onOpenChange={setOpen}>
        <div className={styles.entryRowHead}>
          <CollapsibleTrigger asChild>
            <button type="button" className={styles.entryToggle}>
              <Icon
                icon={ChevronRight}
                size="s"
                usage="slot"
                className={open ? styles.chevronOpen : styles.chevron}
              />
              <Icon icon={Brain} size="s" color="muted" usage="slot" />
              <Text as="span" size="body-s" weight="medium" truncate>
                {memory.category}
              </Text>
            </button>
          </CollapsibleTrigger>

          <div className={styles.entryChips}>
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
          </div>

          <TokenMeter
            tokens={memory.tokens}
            budget={budget}
            layerId={layerId}
            {...(memory.trimmed && !memory.muted ? { trimmed: true } : {})}
          />

          <div className={styles.entryActions}>
            <Menu>
              <MenuTrigger asChild>
                <IconButton
                  size="s"
                  variant="ghost"
                  icon={MoreVertical}
                  aria-label={memory.title}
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
                <MenuItem
                  icon={memory.muted ? Eye : EyeOff}
                  onClick={onToggleMuted}
                  data-testid={`context-memory-mute-${memory.id}`}
                >
                  {memory.muted ? t('agents.context.unmuteMemory') : t('agents.context.muteMemory')}
                </MenuItem>
              </MenuContent>
            </Menu>
          </div>
        </div>

        <CollapsibleContent>
          <div className={styles.entryBody}>
            <Text as="p" size="caption-l" color="secondary" className={styles.entryExcerpt}>
              {memory.summary}
            </Text>
            <div className={styles.entryMetaRow}>
              <Text as="span" size="caption-l" color="subtle">
                {t('agents.context.recordedBy', { author: memory.recordedBy })} ·{' '}
                {formatCompactDate(memory.updatedAt, bcp47, port.nowMs())}
              </Text>
              <Link to={href} className={styles.inlineLink}>
                {t('agents.context.openNote')}
              </Link>
            </div>
          </div>
        </CollapsibleContent>
      </Collapsible>
    </Card>
  );
}

export function ContextPage({ scope }: { readonly scope: string }): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();
  const [searchParams, setSearchParams] = useSearchParams();

  const roleLocator = searchParams.get('role');

  const snapshot = useMemo<ContextScopeSnapshot>(() => {
    void dataVersion;
    return port.getContextScope(space, scope, roleLocator);
  }, [dataVersion, port, roleLocator, scope, space]);

  const [trackedScopeKey, setTrackedScopeKey] = useState(`${space}:${scope}`);
  const [selectedLayerId, setSelectedLayerId] = useState<'role' | 'project' | 'personal'>(
    () => snapshot.layers[0]?.id ?? 'personal',
  );
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);
  if (trackedScopeKey !== `${space}:${scope}`) {
    setTrackedScopeKey(`${space}:${scope}`);
    setSelectedLayerId(snapshot.layers[0]?.id ?? 'personal');
  }
  const [pickerOpen, setPickerOpen] = useState(false);
  const [pickerIntent, setPickerIntent] = useState<PinPickerIntent>({ mode: 'pin' });
  const [deleteSetTarget, setDeleteSetTarget] = useState<{
    readonly layerKey: string;
    readonly id: string;
    readonly name: string;
  } | null>(null);

  const activeLayer = snapshot.layers.find((l) => l.id === selectedLayerId) ?? snapshot.layers[0]!;

  const activeLayerKey = layerKeyFor(activeLayer, scope);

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
    if (next && next !== BASE_ROLE_VALUE) {
      setSelectedLayerId('role');
    } else if (selectedLayerId === 'role') {
      setSelectedLayerId(scope === 'personal' ? 'personal' : 'project');
    }
  };

  const memoryTotalTokens = activeLayer.memories
    .filter((m) => !m.muted)
    .reduce((acc, m) => acc + m.tokens, 0);
  const mutedMemoryCount = activeLayer.memories.filter((m) => m.muted).length;

  const handleLayerTabKeyDown = (event: KeyboardEvent<HTMLButtonElement>, idx: number): void => {
    const count = snapshot.layers.length;
    if (count === 0) {
      return;
    }
    let nextIdx = -1;
    if (event.key === 'ArrowRight' || event.key === 'ArrowDown') {
      nextIdx = (idx + 1) % count;
    } else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') {
      nextIdx = (idx - 1 + count) % count;
    } else if (event.key === 'Home') {
      nextIdx = 0;
    } else if (event.key === 'End') {
      nextIdx = count - 1;
    }
    if (nextIdx >= 0) {
      event.preventDefault();
      const targetLayer = snapshot.layers[nextIdx];
      if (targetLayer) {
        setSelectedLayerId(targetLayer.id);
        tabRefs.current[nextIdx]?.focus();
      }
    }
  };

  return (
    <AgentsLayout>
      <div className={styles.page} data-testid={`context-page-${scope}`}>
        <div className={styles.pageHead}>
          <div className={styles.pageHeadCopy}>
            <Title as="h1" size="heading-l">
              {t('agents.context.title')}
            </Title>
            <Text as="p" size="body-s" color="secondary">
              {t('agents.context.subtitle')}
            </Text>
          </div>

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
        </div>

        {/* Budget bar + clickable layer tabs */}
        <div className={styles.budgetCard} data-testid="context-budget-bar">
          <div className={styles.budgetMeta}>
            <Text as="span" size="caption-l" weight="semibold">
              {t('agents.context.budgetLabel', {
                loaded: snapshot.loadedTokens.toLocaleString(),
                budget: snapshot.budgetTokens.toLocaleString(),
              })}
            </Text>
            {snapshot.trimmedTokens > 0 && (
              <Badge size="s" status="warning">
                {t('agents.context.trimmedLabel', {
                  trimmed: snapshot.trimmedTokens.toLocaleString(),
                })}
              </Badge>
            )}
          </div>

          <div className={styles.budgetTrack} aria-hidden="true">
            {snapshot.layers.map((layer) => {
              const pct = Math.max(
                layer.tokens > 0 ? 3 : 0,
                Math.min(100, (layer.tokens / Math.max(1, snapshot.budgetTokens)) * 100),
              );
              return (
                <div
                  key={layer.id}
                  className={styles.budgetBand}
                  data-layer={layer.id}
                  data-active={layer.id === activeLayer.id ? 'true' : undefined}
                  style={{ flexBasis: `${pct}%` }}
                />
              );
            })}
          </div>

          <div className={styles.layerTabs} role="tablist" aria-label={t('agents.context.title')}>
            {snapshot.layers.map((layer, idx) => {
              const isSelected = layer.id === activeLayer.id;
              const label =
                layer.id === 'role'
                  ? t('agents.context.layerRolePrefix', { title: layer.label })
                  : layer.id === 'personal'
                    ? t('agents.nav.personal')
                    : layer.label;
              return (
                <button
                  key={layer.id}
                  ref={(node) => {
                    tabRefs.current[idx] = node;
                  }}
                  id={`context-tab-${layer.id}`}
                  type="button"
                  role="tab"
                  tabIndex={isSelected ? 0 : -1}
                  aria-selected={isSelected}
                  aria-controls={`context-panel-${layer.id}`}
                  className={styles.layerTab}
                  data-active={isSelected ? 'true' : undefined}
                  onClick={() => setSelectedLayerId(layer.id)}
                  onKeyDown={(event) => handleLayerTabKeyDown(event, idx)}
                  data-testid={`context-layer-tab-${layer.id}`}
                >
                  <span
                    className={styles.layerDot}
                    data-layer={layer.id}
                    data-active={isSelected ? 'true' : undefined}
                    aria-hidden="true"
                  />
                  <span className={styles.layerTabLabel}>{label}</span>
                  <span className={styles.layerTabTokens}>
                    {t('agents.context.tokensShort', { tokens: layer.tokens })}
                  </span>
                  {layer.trimmedTokens > 0 && (
                    <span className={styles.layerTabTrimmed}>-{layer.trimmedTokens}</span>
                  )}
                </button>
              );
            })}
          </div>
        </div>

        <div
          id={`context-panel-${activeLayer.id}`}
          role="tabpanel"
          aria-labelledby={`context-tab-${activeLayer.id}`}
          className={styles.layerPanel}
        >
          {activeLayer.id === 'role' && activeLayer.roleDisabled && (
            <Alert status="warning">
              <AlertTitle>{t('agents.context.roleDisabledTitle')}</AlertTitle>
              <AlertDescription>{t('agents.context.roleDisabledBody')}</AlertDescription>
            </Alert>
          )}

          {/* Pinned notes & sets */}
          <section className={styles.block} data-testid="context-pins-block">
            <div className={styles.blockHead}>
              <div className={styles.blockHeadTitle}>
                <Text as="div" size="body-s" weight="semibold">
                  {t('agents.context.pinnedHeading')}
                </Text>
                <span className={styles.blockCount}>{activeLayer.entries.length}</span>
              </div>
              {activeLayer.editable && activeLayer.entries.length > 0 && (
                <Tooltip label={t('agents.context.addPinAria')}>
                  <IconButton
                    size="s"
                    variant="ghost"
                    icon={Plus}
                    aria-label={t('agents.context.addPinAria')}
                    onClick={() => {
                      setPickerIntent({ mode: 'pin' });
                      setPickerOpen(true);
                    }}
                    data-testid="context-add-pin"
                  />
                </Tooltip>
              )}
            </div>

            {activeLayer.trimmedTokens > 0 && (
              <Text as="p" size="caption-l" color="muted" className={styles.blockCaption}>
                {t('agents.context.overBudgetCaption', {
                  trimmed: activeLayer.trimmedTokens.toLocaleString(),
                })}
              </Text>
            )}

            {activeLayer.entries.length === 0 ? (
              <Empty size="s" data-testid="context-pins-empty">
                <EmptyMedia icon={Pin} color="muted" />
                <EmptyTitle>{t('agents.context.emptyPinsTitle')}</EmptyTitle>
                <EmptyDescription>{t('agents.context.emptyPinsBody')}</EmptyDescription>
                {activeLayer.editable && (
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
              <div className={styles.entryList}>
                {activeLayer.entries.map((entry, idx) => (
                  <ContextEntryRow
                    key={entry.kind === 'pin' ? entry.pin.id : entry.set.id}
                    entry={entry}
                    index={idx}
                    total={activeLayer.entries.length}
                    budget={snapshot.budgetTokens}
                    layerId={activeLayer.id}
                    editable={activeLayer.editable}
                    activeSpace={space}
                    onMove={(from, to) => port.reorderContextEntry(activeLayerKey, from, to)}
                    onUnpin={() => {
                      const id = entry.kind === 'pin' ? entry.pin.id : entry.set.id;
                      port.unpinFromContext(activeLayerKey, entry.kind, id);
                      toast.show({ title: t('agents.context.toastUnpinned'), status: 'info' });
                    }}
                    onOpenAddNotes={(setId, setName) => {
                      setPickerIntent({ mode: 'add-to-set', setId, setName });
                      setPickerOpen(true);
                    }}
                    onRemoveFromSet={(setId, noteId) => {
                      port.removeNoteFromContextSet(activeLayerKey, setId, noteId);
                      toast.show({ title: t('agents.context.toastUnpinned'), status: 'info' });
                    }}
                    onRequestDeleteSet={(id, name) =>
                      setDeleteSetTarget({ layerKey: activeLayerKey, id, name })
                    }
                  />
                ))}
              </div>
            )}
          </section>

          {/* Memory block (only for Personal and Project layers) */}
          {activeLayer.id !== 'role' && (
            <>
              <Divider />
              <section className={styles.block} data-testid="context-memory-block">
                <div className={styles.blockHead}>
                  <div className={styles.blockHeadTitle}>
                    <Text as="div" size="body-s" weight="semibold">
                      {t('agents.context.memoryHeading')}
                    </Text>
                    <span className={styles.blockCount}>{activeLayer.memories.length}</span>
                  </div>
                </div>

                <Text as="p" size="caption-l" color="muted" className={styles.blockCaption}>
                  {activeLayer.id === 'personal'
                    ? t('agents.context.memoryProfileCaption')
                    : `${t('agents.context.memoryProjectCaption', {
                        count: activeLayer.memories.length,
                        tokens: memoryTotalTokens.toLocaleString(),
                      })}${
                        mutedMemoryCount > 0
                          ? ` ${t('agents.context.memoryProjectMuted', { muted: mutedMemoryCount })}`
                          : ''
                      }`}
                </Text>

                {activeLayer.memories.length === 0 ? (
                  <Text as="p" size="caption-l" color="subtle">
                    {t('agents.context.emptyMemory')}
                  </Text>
                ) : (
                  <div className={styles.entryList}>
                    {activeLayer.memories.map((memory) => (
                      <MemoryRow
                        key={memory.id}
                        memory={memory}
                        scope={scope}
                        budget={snapshot.budgetTokens}
                        layerId={activeLayer.id}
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
                  </div>
                )}
              </section>
            </>
          )}
        </div>
      </div>

      <PinPickerModal
        open={pickerOpen}
        intent={pickerIntent}
        onOpenChange={setPickerOpen}
        onConfirmPin={(noteIds) => {
          for (const id of noteIds) {
            port.pinNoteToContext(activeLayerKey, id);
          }
          toast.show({ title: t('agents.context.toastPinned'), status: 'success' });
        }}
        onConfirmCreateSet={(name, noteIds) => {
          port.createContextSet(activeLayerKey, name, noteIds);
          toast.show({
            title: t('agents.context.toastSetCreated'),
            description: name,
            status: 'success',
          });
        }}
        onConfirmAddToSet={(setId, noteIds) => {
          port.addNotesToContextSet(activeLayerKey, setId, noteIds);
          toast.show({ title: t('agents.context.toastPinned'), status: 'success' });
        }}
      />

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
                  port.deleteContextSet(deleteSetTarget.layerKey, deleteSetTarget.id);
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
    </AgentsLayout>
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
