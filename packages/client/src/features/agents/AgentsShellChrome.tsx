import type { ReactElement } from 'react';
import { Link, useNavigate, useSearchParams } from 'react-router';
import {
  Breadcrumb,
  BreadcrumbLink,
  BreadcrumbPage,
  Button,
  SegmentedControl,
  useToast,
} from '@docouno/unica';
import { Eye, EyeOff, Pencil } from 'lucide-react';
import {
  abilitiesRoute,
  abilityDetailRoute,
  activityRoute,
  contextRoute,
  type ParsedAppRoute,
} from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { AbilityActionsMenu } from './AbilityActionsMenu.js';
import { AbilityDetailAside } from './AbilityDetailPage.js';
import { AbilityLibraryAside } from './AbilityLibraryAside.js';
import { ActivityAside } from './ActivityAside.js';
import { useAgentsState } from './agentsContext.js';
import { ContextAside } from './ContextPage.js';
import { MemoryNoteAside } from './MemoryNotePage.js';

export function AgentsBreadcrumb({
  parsed,
}: {
  readonly parsed: Extract<ParsedAppRoute, { readonly kind: 'agents' | 'memory' }>;
}): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const { abilityDraft } = useAgentsState();
  const port = useDataPort();
  const { t } = useI18n();
  const [searchParams] = useSearchParams();

  void dataVersion;
  const tree = port.getSpaceTree(space);
  const projects = (tree?.folders ?? []).filter((f) => f.isProject && f.projectSlug);

  if (parsed.kind === 'memory') {
    const memory = port.getMemoryNote(parsed.id);
    const scope = searchParams.get('context') || memory?.scope || 'personal';
    return (
      <Breadcrumb size="s" overflow="collapse" aria-label={t('agents.breadcrumbs.agentsAria')}>
        <BreadcrumbLink asChild>
          <Link to={abilitiesRoute('role')}>{t('agents.breadcrumbs.agents')}</Link>
        </BreadcrumbLink>
        <BreadcrumbLink asChild>
          <Link to={contextRoute(scope)}>{t('agents.breadcrumbs.context')}</Link>
        </BreadcrumbLink>
        <BreadcrumbLink asChild>
          <Link to={contextRoute(scope)}>{t('agents.breadcrumbs.memory')}</Link>
        </BreadcrumbLink>
        <BreadcrumbPage>{memory?.title ?? parsed.id}</BreadcrumbPage>
      </Breadcrumb>
    );
  }

  const { sub } = parsed;

  if (sub.section === 'abilities') {
    const kindLabel =
      sub.kind === 'skill' ? t('agents.breadcrumbs.skills') : t('agents.breadcrumbs.roles');
    if (sub.mode === 'list') {
      return (
        <Breadcrumb size="s" overflow="collapse" aria-label={t('agents.breadcrumbs.agentsAria')}>
          <BreadcrumbLink asChild>
            <Link to={abilitiesRoute('role')}>{t('agents.breadcrumbs.agents')}</Link>
          </BreadcrumbLink>
          <BreadcrumbLink asChild>
            <Link to={abilitiesRoute('role')}>{t('agents.breadcrumbs.abilities')}</Link>
          </BreadcrumbLink>
          <BreadcrumbPage>{kindLabel}</BreadcrumbPage>
        </Breadcrumb>
      );
    }
    const detailTitle =
      sub.mode === 'new'
        ? abilityDraft?.title ||
          (sub.kind === 'skill'
            ? t('agents.breadcrumbs.newSkill')
            : t('agents.breadcrumbs.newRole'))
        : (port.getAbility(sub.kind, sub.source, sub.locator)?.title ?? sub.locator);

    return (
      <Breadcrumb size="s" overflow="collapse" aria-label={t('agents.breadcrumbs.agentsAria')}>
        <BreadcrumbLink asChild>
          <Link to={abilitiesRoute('role')}>{t('agents.breadcrumbs.agents')}</Link>
        </BreadcrumbLink>
        <BreadcrumbLink asChild>
          <Link to={abilitiesRoute('role')}>{t('agents.breadcrumbs.abilities')}</Link>
        </BreadcrumbLink>
        <BreadcrumbLink asChild>
          <Link to={abilitiesRoute(sub.kind)}>{kindLabel}</Link>
        </BreadcrumbLink>
        <BreadcrumbPage>{detailTitle}</BreadcrumbPage>
      </Breadcrumb>
    );
  }

  if (sub.section === 'context') {
    const roleLocator = searchParams.get('role');
    const roleObj = roleLocator
      ? port.listAbilities('role').find((r) => r.locator === roleLocator)
      : null;
    const scopeLabel =
      sub.scope === 'personal'
        ? t('agents.breadcrumbs.personal')
        : (projects.find((p) => p.projectSlug === sub.scope)?.name ?? sub.scope);

    return (
      <Breadcrumb size="s" overflow="collapse" aria-label={t('agents.breadcrumbs.agentsAria')}>
        <BreadcrumbLink asChild>
          <Link to={abilitiesRoute('role')}>{t('agents.breadcrumbs.agents')}</Link>
        </BreadcrumbLink>
        <BreadcrumbLink asChild>
          <Link to={contextRoute('personal')}>{t('agents.breadcrumbs.context')}</Link>
        </BreadcrumbLink>
        {roleObj ? (
          <>
            <BreadcrumbLink asChild>
              <Link to={contextRoute(sub.scope)}>{scopeLabel}</Link>
            </BreadcrumbLink>
            <BreadcrumbPage>{roleObj.title}</BreadcrumbPage>
          </>
        ) : (
          <BreadcrumbPage>{scopeLabel}</BreadcrumbPage>
        )}
      </Breadcrumb>
    );
  }

  if (sub.sessionId) {
    const label =
      sub.sessionId === 'outside'
        ? t('agents.breadcrumbs.outsideSessions')
        : (port.getAgentSession(sub.sessionId)?.name ?? sub.sessionId);
    return (
      <Breadcrumb size="s" overflow="collapse" aria-label={t('agents.breadcrumbs.agentsAria')}>
        <BreadcrumbLink asChild>
          <Link to={abilitiesRoute('role')}>{t('agents.breadcrumbs.agents')}</Link>
        </BreadcrumbLink>
        <BreadcrumbLink asChild>
          <Link to={activityRoute()}>{t('agents.breadcrumbs.activity')}</Link>
        </BreadcrumbLink>
        <BreadcrumbPage>{label}</BreadcrumbPage>
      </Breadcrumb>
    );
  }

  return (
    <Breadcrumb size="s" overflow="collapse" aria-label={t('agents.breadcrumbs.agentsAria')}>
      <BreadcrumbLink asChild>
        <Link to={abilitiesRoute('role')}>{t('agents.breadcrumbs.agents')}</Link>
      </BreadcrumbLink>
      <BreadcrumbPage>{t('agents.breadcrumbs.activity')}</BreadcrumbPage>
    </Breadcrumb>
  );
}

export function AgentsHeaderActions({
  parsed,
  className,
}: {
  readonly parsed: Extract<ParsedAppRoute, { readonly kind: 'agents' | 'memory' }>;
  readonly className?: string | undefined;
}): ReactElement | null {
  const { space, dataVersion } = useWorkspace();
  const {
    abilityDraft,
    startEditAbility,
    setAbilityPreview,
    saveAbilityDraft,
    cancelAbilityDraft,
    memoryDraft,
    startEditMemory,
    setMemoryPreview,
    saveMemoryDraft,
    cancelMemoryDraft,
  } = useAgentsState();
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();
  const navigate = useNavigate();

  void dataVersion;
  const tree = port.getSpaceTree(space);
  const projects = (tree?.folders ?? []).filter((f) => f.isProject && f.projectSlug);

  if (parsed.kind === 'memory') {
    const memory = port.getMemoryNote(parsed.id);
    if (!memory) {
      return null;
    }
    if (memoryDraft && memoryDraft.id === memory.id) {
      return (
        <div className={className}>
          <Button
            size="s"
            variant="ghost"
            tone={memoryDraft.dirty ? 'danger' : 'neutral'}
            onClick={cancelMemoryDraft}
            data-testid="memory-edit-cancel"
          >
            {t('agents.abilities.cancelAction')}
          </Button>
          <SegmentedControl
            size="s"
            aria-label={t('agents.abilities.modeEdit')}
            value={memoryDraft.preview ? 'preview' : 'edit'}
            onValueChange={(next) => setMemoryPreview(next === 'preview')}
            items={[
              { value: 'edit', label: t('agents.abilities.modeEdit') },
              { value: 'preview', label: t('agents.abilities.modePreview') },
            ]}
          />
          <Button
            size="s"
            variant="primary"
            tone="accent"
            disabled={!memoryDraft.dirty}
            onClick={() => {
              const saved = saveMemoryDraft();
              if (saved) {
                toast.show({
                  title: t('agents.memoryNote.toastSaved'),
                  description: saved.title,
                  status: 'success',
                });
              }
            }}
            data-testid="memory-edit-save"
          >
            {t('agents.abilities.saveAction')}
          </Button>
        </div>
      );
    }

    return (
      <div className={className}>
        <Button
          size="s"
          variant="ghost"
          tone="neutral"
          iconLeft={memory.muted ? Eye : EyeOff}
          onClick={() => {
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
        >
          {memory.muted ? t('agents.context.unmuteMemory') : t('agents.context.muteMemory')}
        </Button>
        <Button
          size="s"
          variant="ghost"
          tone="neutral"
          iconLeft={Pencil}
          onClick={() => startEditMemory(memory)}
          data-testid="memory-edit-action"
        >
          {t('agents.abilities.actionEdit')}
        </Button>
      </div>
    );
  }

  const { sub } = parsed;
  if (sub.section !== 'abilities' || sub.mode === 'list') {
    return null;
  }

  if (abilityDraft && (sub.mode === 'new' || abilityDraft.locator === sub.locator)) {
    return (
      <div className={className}>
        <Button
          size="s"
          variant="ghost"
          tone={abilityDraft.dirty ? 'danger' : 'neutral'}
          onClick={() => {
            cancelAbilityDraft();
            if (sub.mode === 'new') {
              Promise.resolve(navigate(abilitiesRoute(sub.kind))).catch(() => undefined);
            }
          }}
          data-testid="ability-edit-cancel"
        >
          {t('agents.abilities.cancelAction')}
        </Button>
        <SegmentedControl
          size="s"
          aria-label={t('agents.abilities.modeEdit')}
          value={abilityDraft.preview ? 'preview' : 'edit'}
          onValueChange={(next) => setAbilityPreview(next === 'preview')}
          items={[
            { value: 'edit', label: t('agents.abilities.modeEdit') },
            { value: 'preview', label: t('agents.abilities.modePreview') },
          ]}
        />
        <Button
          size="s"
          variant="primary"
          tone="accent"
          disabled={!abilityDraft.bodyMarkdown.trim()}
          onClick={() => {
            const saved = saveAbilityDraft();
            if (saved) {
              toast.show({
                title: t('agents.abilities.toastSaved'),
                description: saved.title,
                status: 'success',
              });
              Promise.resolve(
                navigate(abilityDetailRoute(saved.kind, 'owned', saved.locator), {
                  replace: true,
                }),
              ).catch(() => undefined);
            }
          }}
          data-testid="ability-edit-save"
        >
          {t('agents.abilities.saveAction')}
        </Button>
      </div>
    );
  }

  if (sub.mode === 'detail') {
    const ability = port.getAbility(sub.kind, sub.source, sub.locator);
    if (!ability) {
      return null;
    }
    return (
      <div className={className}>
        {ability.source === 'owned' && (
          <Button
            size="s"
            variant="ghost"
            tone="neutral"
            iconLeft={Pencil}
            onClick={() => startEditAbility(ability)}
            data-testid="ability-detail-edit"
          >
            {t('agents.abilities.actionEdit')}
          </Button>
        )}
        <AbilityActionsMenu ability={ability} projects={projects} inDetail />
      </div>
    );
  }

  return null;
}

export function AgentsInspectorAside({
  parsed,
}: {
  readonly parsed: Extract<ParsedAppRoute, { readonly kind: 'agents' | 'memory' }>;
}): ReactElement {
  if (parsed.kind === 'memory') {
    return <MemoryNoteAside memoryId={parsed.id} />;
  }
  const { sub } = parsed;
  if (sub.section === 'context') {
    return <ContextAside scope={sub.scope} />;
  }
  if (sub.section === 'activity') {
    return <ActivityAside episode={Boolean(sub.sessionId)} />;
  }
  if (sub.mode === 'list') {
    return <AbilityLibraryAside kind={sub.kind} />;
  }
  if (sub.mode === 'new') {
    return <AbilityDetailAside kind={sub.kind} mode="new" />;
  }
  return (
    <AbilityDetailAside kind={sub.kind} mode="detail" source={sub.source} locator={sub.locator} />
  );
}
