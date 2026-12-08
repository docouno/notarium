import { useEffect, useMemo, type ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Alert,
  AlertDescription,
  AlertTitle,
  AppShellAside,
  Badge,
  Button,
  Checkbox,
  Divider,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  FormField,
  FormFieldLabel,
  PropertyRow,
  SegmentedControl,
  Select,
  Text,
  Textarea,
} from '@docouno/unica';
import { Award, Drama } from 'lucide-react';
import { abilitiesRoute, abilityDetailRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { AbilityHome, AbilityKind, AbilityRecord, AbilitySource } from '../../data/types.js';
import { formatCompactDate, useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { MarkdownBody } from '../../markdown/MarkdownBody.js';
import { AgentsLayout } from './AgentsLayout.js';
import { useAgentsState } from './agentsContext.js';
import styles from './Abilities.module.css';

export function AbilityDetailPage({
  kind,
  mode,
  source,
  locator,
}: {
  readonly kind: AbilityKind;
  readonly mode: 'detail' | 'new';
  readonly source?: AbilitySource;
  readonly locator?: string;
}): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const { abilityDraft, startNewAbility, updateAbilityDraft } = useAgentsState();
  const port = useDataPort();
  const { t } = useI18n();

  const ability = useMemo(() => {
    void dataVersion;
    if (mode === 'new' || !source || !locator) {
      return null;
    }
    return port.getAbility(kind, source, locator);
  }, [dataVersion, kind, locator, mode, port, source]);

  useEffect(() => {
    if (
      mode === 'new' &&
      (!abilityDraft || abilityDraft.mode !== 'new' || abilityDraft.kind !== kind)
    ) {
      startNewAbility(kind, space);
    }
  }, [abilityDraft, kind, mode, space, startNewAbility]);

  const isEditing = Boolean(
    abilityDraft && (mode === 'new' || (ability && abilityDraft.id === ability.id)),
  );

  const health = useMemo(() => {
    void dataVersion;
    return ability ? port.getAbilityAttachmentHealth(ability) : [];
  }, [ability, dataVersion, port]);

  const hasUnhealthy = health.some((entry) => entry.status !== 'ok');

  if (mode === 'detail' && !ability) {
    return (
      <AgentsLayout>
        <Empty size="m" data-testid="ability-not-found">
          <EmptyMedia icon={kind === 'role' ? Drama : Award} color="muted" />
          <EmptyTitle>{t('agents.abilities.notFoundTitle')}</EmptyTitle>
          <EmptyDescription>{t('agents.abilities.notFoundBody')}</EmptyDescription>
          <EmptyActions>
            <Button asChild size="s" variant="secondary">
              <Link to={abilitiesRoute(kind)}>{t('agents.abilities.backToLibrary')}</Link>
            </Button>
          </EmptyActions>
        </Empty>
      </AgentsLayout>
    );
  }

  return (
    <AgentsLayout>
      <div className={styles.detailPage} data-testid="ability-detail-page">
        {isEditing && abilityDraft ? (
          abilityDraft.preview ? (
            <div className={styles.docSurface} data-testid="ability-editor-preview">
              <MarkdownBody markdown={abilityDraft.bodyMarkdown} />
            </div>
          ) : (
            <div className={styles.editorSurface} data-testid="ability-editor-surface">
              <FormField>
                <FormFieldLabel>{t('agents.abilities.editorBodyLabel')}</FormFieldLabel>
                <Textarea
                  size="m"
                  rows={18}
                  className={styles.markdownTextarea}
                  value={abilityDraft.bodyMarkdown}
                  placeholder={t('agents.abilities.editorBodyPlaceholder')}
                  onChange={(event) =>
                    updateAbilityDraft({ bodyMarkdown: event.currentTarget.value })
                  }
                  data-testid="ability-editor-body"
                />
              </FormField>
            </div>
          )
        ) : (
          ability && (
            <div className={styles.docSurface}>
              {hasUnhealthy && (
                <Alert status="warning" data-testid="ability-unhealthy-alert">
                  <AlertTitle>{t('agents.abilities.unhealthyTitle')}</AlertTitle>
                  <AlertDescription>{t('agents.abilities.unhealthyBody')}</AlertDescription>
                </Alert>
              )}

              {health.length > 0 && (
                <div className={styles.healthStrip} data-testid="ability-health-strip">
                  {health.map((item) => (
                    <Badge
                      key={item.skillId}
                      size="s"
                      status={
                        item.status === 'ok'
                          ? 'neutral'
                          : item.status === 'disabled'
                            ? 'warning'
                            : 'danger'
                      }
                    >
                      {item.title} ·{' '}
                      {item.status === 'ok'
                        ? t('agents.abilities.healthOk')
                        : item.status === 'disabled'
                          ? t('agents.abilities.healthDisabled')
                          : t('agents.abilities.healthUnavailable')}
                    </Badge>
                  ))}
                </div>
              )}

              <MarkdownBody markdown={ability.bodyMarkdown} />
            </div>
          )
        )}
      </div>
    </AgentsLayout>
  );
}

export function AbilityDetailAside({
  kind,
  mode,
  source,
  locator,
}: {
  readonly kind: AbilityKind;
  readonly mode: 'detail' | 'new';
  readonly source?: AbilitySource;
  readonly locator?: string;
}): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const { abilityDraft, updateAbilityDraft } = useAgentsState();
  const port = useDataPort();
  const { bcp47, t } = useI18n();

  const ability = useMemo<AbilityRecord | null>(() => {
    void dataVersion;
    if (mode === 'new' || !source || !locator) {
      return null;
    }
    return port.getAbility(kind, source, locator);
  }, [dataVersion, kind, locator, mode, port, source]);

  const projects = useMemo(() => {
    void dataVersion;
    const tree = port.getSpaceTree(space);
    return (tree?.folders ?? []).filter((f) => f.isProject && f.projectSlug);
  }, [dataVersion, port, space]);

  const allSkills = useMemo(() => {
    void dataVersion;
    return port.listAbilities('skill').filter((item) => item.source !== 'catalog');
  }, [dataVersion, port]);

  const overriddenBase = useMemo(() => {
    void dataVersion;
    if (!ability?.overridesId) {
      return null;
    }
    return port.listAbilities('role').find((r) => r.id === ability.overridesId) ?? null;
  }, [ability, dataVersion, port]);

  const isEditing = Boolean(
    abilityDraft && (mode === 'new' || (ability && abilityDraft.id === ability.id)),
  );

  if (isEditing && abilityDraft) {
    const personalSkills = allSkills.filter((s) => s.source === 'owned' && s.home === 'personal');
    const spaceSkills = allSkills.filter(
      (s) => s.source === 'owned' && s.home === 'space' && s.space === space,
    );
    const systemSkills = allSkills.filter((s) => s.source === 'system');

    const toggleSkill = (skillId: string, checked: boolean): void => {
      const next = checked
        ? [...new Set([...abilityDraft.attachedSkillIds, skillId])]
        : abilityDraft.attachedSkillIds.filter((id) => id !== skillId);
      updateAbilityDraft({ attachedSkillIds: next });
    };

    const toggleProject = (slug: string, checked: boolean): void => {
      const next = checked
        ? [...new Set([...abilityDraft.projectSlugs, slug])]
        : abilityDraft.projectSlugs.filter((s) => s !== slug);
      updateAbilityDraft({ allProjects: false, projectSlugs: next });
    };

    return (
      <AppShellAside
        floatingHeader
        title={t('agents.abilities.detailHeading')}
        data-testid="ability-detail-aside-edit"
      >
        <div className={styles.asideStack}>
          <FormField>
            <FormFieldLabel>{t('agents.abilities.fieldDescription')}</FormFieldLabel>
            <Textarea
              size="s"
              rows={4}
              value={abilityDraft.description}
              placeholder={t('agents.abilities.descriptionPlaceholder')}
              onChange={(event) => updateAbilityDraft({ description: event.currentTarget.value })}
              data-testid="ability-edit-description"
            />
          </FormField>

          <Divider />

          <FormField>
            <FormFieldLabel>{t('agents.abilities.fieldBelongsTo')}</FormFieldLabel>
            <SegmentedControl
              size="s"
              width="full"
              aria-label={t('agents.abilities.fieldBelongsTo')}
              value={abilityDraft.home}
              onValueChange={(next) => {
                const nextHome = next as AbilityHome;
                const fallbackProj = abilityDraft.projectSlug ?? projects[0]?.projectSlug;
                updateAbilityDraft({
                  home: nextHome,
                  ...(nextHome !== 'personal' ? { space } : {}),
                  ...(nextHome === 'project'
                    ? {
                        ...(fallbackProj ? { projectSlug: fallbackProj } : {}),
                        allProjects: false,
                        projectSlugs: fallbackProj ? [fallbackProj] : [],
                      }
                    : {}),
                });
              }}
              items={
                abilityDraft.kind === 'role'
                  ? [
                      { value: 'personal', label: t('agents.abilities.homePersonal') },
                      { value: 'space', label: activeSpace.name },
                      ...(projects.length > 0
                        ? [{ value: 'project', label: t('agents.abilities.filterProject') }]
                        : []),
                    ]
                  : [
                      { value: 'personal', label: t('agents.abilities.homePersonal') },
                      { value: 'space', label: activeSpace.name },
                    ]
              }
            />
          </FormField>

          {abilityDraft.kind === 'role' &&
            abilityDraft.home === 'project' &&
            projects.length > 0 && (
              <FormField>
                <FormFieldLabel>{t('agents.abilities.filterProject')}</FormFieldLabel>
                <Select
                  size="s"
                  aria-label={t('agents.abilities.filterProject')}
                  value={abilityDraft.projectSlug ?? projects[0]?.projectSlug ?? ''}
                  onValueChange={(slug) => {
                    if (slug) {
                      updateAbilityDraft({
                        projectSlug: slug,
                        allProjects: false,
                        projectSlugs: [slug],
                      });
                    }
                  }}
                  options={projects.map((p) => ({ value: p.projectSlug!, label: p.name }))}
                />
              </FormField>
            )}

          {abilityDraft.home === 'space' && projects.length > 0 && (
            <section className={styles.asideSection}>
              <div className={styles.asideSectionHead}>
                <span className={styles.asideSectionLabel}>
                  {t('agents.abilities.fieldProjects')}
                </span>
              </div>
              <div className={styles.checkboxList}>
                <Checkbox
                  size="s"
                  label={t('agents.abilities.allProjects')}
                  checked={abilityDraft.allProjects}
                  onCheckedChange={(checked) =>
                    updateAbilityDraft({
                      allProjects: checked,
                      projectSlugs: checked
                        ? projects.map((p) => p.projectSlug!).filter(Boolean)
                        : abilityDraft.projectSlugs,
                    })
                  }
                />
                {!abilityDraft.allProjects &&
                  projects.map((p) => (
                    <Checkbox
                      key={p.projectSlug}
                      size="s"
                      label={p.name}
                      checked={abilityDraft.projectSlugs.includes(p.projectSlug!)}
                      onCheckedChange={(checked) => toggleProject(p.projectSlug!, checked)}
                    />
                  ))}
              </div>
            </section>
          )}

          {abilityDraft.kind === 'role' && (
            <>
              <Divider />
              <section className={styles.asideSection}>
                <div className={styles.asideSectionHead}>
                  <span className={styles.asideSectionLabel}>
                    {t('agents.abilities.fieldSkills')}
                  </span>
                </div>
                <div className={styles.checkboxGroups}>
                  {[
                    {
                      id: 'personal',
                      label: t('agents.explorer.groupPersonal'),
                      list: personalSkills,
                    },
                    { id: 'space', label: activeSpace.name, list: spaceSkills },
                    { id: 'system', label: t('agents.explorer.groupSystem'), list: systemSkills },
                  ]
                    .filter((g) => g.list.length > 0)
                    .map((grp) => (
                      <div key={grp.id} className={styles.checkboxGroup}>
                        <Text as="span" size="caption-l" color="subtle">
                          {grp.label}
                        </Text>
                        <div className={styles.checkboxList}>
                          {grp.list.map((skill) => (
                            <Checkbox
                              key={skill.id}
                              size="s"
                              label={skill.title}
                              checked={abilityDraft.attachedSkillIds.includes(skill.id)}
                              onCheckedChange={(checked) => toggleSkill(skill.id, checked)}
                            />
                          ))}
                        </div>
                      </div>
                    ))}
                </div>
              </section>
            </>
          )}
        </div>
      </AppShellAside>
    );
  }

  const projectNameMap = new Map(
    projects.filter((p) => p.projectSlug).map((p) => [p.projectSlug!, p.name]),
  );

  const placementText = ability
    ? ability.home === 'personal'
      ? t('agents.abilities.homePersonal')
      : ability.home === 'project' && ability.projectSlug
        ? `${projectNameMap.get(ability.projectSlug) ?? ability.projectSlug} · ${activeSpace.name}`
        : activeSpace.name
    : '—';

  const attachedSkillNames = ability
    ? ability.attachedSkillIds.map((id) => allSkills.find((s) => s.id === id)?.title ?? id)
    : [];

  return (
    <AppShellAside
      floatingHeader
      title={t('agents.abilities.detailHeading')}
      data-testid="ability-detail-aside-view"
    >
      {ability ? (
        <div className={styles.asideStack}>
          <section className={styles.asideSection}>
            <span className={styles.asideSectionLabel}>
              {t('agents.abilities.fieldDescription')}
            </span>
            <Text as="p" size="caption-l" color={ability.description ? 'secondary' : 'subtle'}>
              {ability.description || t('agents.abilities.noDescription')}
            </Text>
          </section>

          <Divider />

          <div className={styles.propList}>
            {ability.source !== 'catalog' && (
              <PropertyRow label={t('agents.abilities.fieldStatus')}>
                <Badge size="s" status={ability.enabled ? 'success' : 'neutral'}>
                  {ability.enabled
                    ? t('agents.abilities.statusEnabled')
                    : t('agents.abilities.statusDisabled')}
                </Badge>
              </PropertyRow>
            )}
            <PropertyRow label={t('agents.abilities.fieldSource')}>
              <Badge size="s" status="neutral">
                {ability.source === 'owned'
                  ? t('agents.abilities.sourceOwned')
                  : ability.source === 'system'
                    ? t('agents.abilities.sourceSystem')
                    : t('agents.abilities.sourceCatalog')}
              </Badge>
            </PropertyRow>
            {ability.source === 'owned' && (
              <PropertyRow label={t('agents.abilities.fieldOrigin')}>
                <Badge size="s" status="neutral">
                  {ability.origin === 'catalog'
                    ? t('agents.abilities.originCatalog')
                    : t('agents.abilities.originCustom')}
                </Badge>
              </PropertyRow>
            )}
            <PropertyRow label={t('agents.abilities.fieldBelongsTo')}>
              <Text as="span" size="caption-l" color="secondary">
                {placementText}
              </Text>
            </PropertyRow>
            {overriddenBase && (
              <PropertyRow label={t('agents.abilities.fieldOverrides')}>
                <Link
                  to={abilityDetailRoute('role', overriddenBase.source, overriddenBase.locator)}
                  className={styles.inlineLink}
                >
                  {overriddenBase.title}
                </Link>
              </PropertyRow>
            )}
            <PropertyRow label={t('agents.abilities.fieldUpdated')}>
              <Text as="span" size="caption-l" color="secondary">
                {formatCompactDate(ability.updatedAt, bcp47, port.nowMs())}
              </Text>
            </PropertyRow>
          </div>

          {ability.kind === 'role' && (
            <>
              <Divider />
              <section className={styles.asideSection}>
                <span className={styles.asideSectionLabel}>
                  {t('agents.abilities.fieldSkills')}
                </span>
                {attachedSkillNames.length === 0 ? (
                  <Text as="span" size="caption-l" color="subtle">
                    {t('agents.abilities.noAttachedSkills')}
                  </Text>
                ) : (
                  <div className={styles.badgeWrap}>
                    {attachedSkillNames.map((name) => (
                      <Badge key={name} size="s" status="neutral">
                        {name}
                      </Badge>
                    ))}
                  </div>
                )}
              </section>
            </>
          )}
        </div>
      ) : (
        <Text as="span" size="caption-l" color="muted">
          {t('agents.abilities.notFoundTitle')}
        </Text>
      )}
    </AppShellAside>
  );
}
