import { useRef, useMemo, type ReactElement } from 'react';
import { Link, useNavigate, useSearchParams } from 'react-router';
import {
  Badge,
  Button,
  Card,
  CardBody,
  CardFooter,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Text,
  Title,
  Tooltip,
} from '@docouno/unica';
import { Award, Drama, Plus } from 'lucide-react';
import { abilityDetailRoute, newAbilityRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import type { AbilityKind, AbilityRecord, FolderEntry } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { AbilityActionsMenu } from './AbilityActionsMenu.js';
import { AgentsLayout } from './AgentsLayout.js';
import styles from './Abilities.module.css';

function AbilityCard({
  ability,
  projects,
  spaceName,
}: {
  readonly ability: AbilityRecord;
  readonly projects: readonly FolderEntry[];
  readonly spaceName: string;
}): ReactElement {
  const { t } = useI18n();
  const navigate = useNavigate();

  const href = abilityDetailRoute(ability.kind, ability.source, ability.locator);
  const showStatusDot = ability.source !== 'catalog';
  const statusLabel = ability.enabled
    ? t('agents.abilities.statusEnabled')
    : t('agents.abilities.statusDisabled');

  const projectNameMap = useMemo(
    () => new Map(projects.filter((p) => p.projectSlug).map((p) => [p.projectSlug!, p.name])),
    [projects],
  );

  const placementLabel =
    ability.home === 'personal'
      ? t('agents.abilities.homePersonal')
      : ability.home === 'project' && ability.projectSlug
        ? (projectNameMap.get(ability.projectSlug) ?? ability.projectSlug)
        : spaceName;

  const showReachChip =
    ability.source === 'owned' &&
    ability.home === 'space' &&
    !ability.allProjects &&
    projects.length > 0;

  return (
    <Card
      variant="outline"
      size="s"
      className={styles.abilityCard}
      onClick={(event) => {
        if ((event.target as HTMLElement | null)?.closest('a, button')) {
          return;
        }
        Promise.resolve(navigate(href)).catch(() => undefined);
      }}
      data-testid={`ability-card-${ability.locator}`}
    >
      <CardBody className={styles.cardBody}>
        <div className={styles.cardHead}>
          <div className={styles.cardTitleWrap}>
            {showStatusDot && (
              <Tooltip label={statusLabel}>
                <span
                  className={styles.statusDot}
                  data-enabled={ability.enabled ? 'true' : 'false'}
                  role="img"
                  aria-label={statusLabel}
                />
              </Tooltip>
            )}
            <Link to={href} className={styles.cardTitleLink}>
              <Text as="span" size="body-s" weight="semibold" truncate>
                {ability.title}
              </Text>
            </Link>
          </div>
          <div className={styles.cardActions} onClick={(event) => event.stopPropagation()}>
            <AbilityActionsMenu ability={ability} projects={projects} />
          </div>
        </div>

        {ability.description && (
          <Text as="p" size="caption-l" color="secondary" className={styles.cardDescription}>
            {ability.description}
          </Text>
        )}
      </CardBody>

      {ability.source === 'owned' && (
        <CardFooter className={styles.cardFooter}>
          <Badge size="s" status="neutral">
            {placementLabel}
          </Badge>
          {ability.origin === 'catalog' && (
            <Badge size="s" status="neutral">
              {t('agents.abilities.originCatalog')}
            </Badge>
          )}
          {ability.overridesId && (
            <Badge size="s" status="info">
              {t('agents.abilities.overridesBadge')}
            </Badge>
          )}
          {showReachChip && (
            <Badge size="s" status="neutral">
              {t('agents.abilities.projectsCount', {
                selected: ability.projectSlugs.length,
                total: projects.length,
              })}
            </Badge>
          )}
        </CardFooter>
      )}
    </Card>
  );
}

export function AbilityLibraryPage({ kind }: { readonly kind: AbilityKind }): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();

  const q = (searchParams.get('q') ?? '').trim().toLowerCase();
  const sourceFilter = searchParams.get('source') ?? 'all';
  const homeFilter = searchParams.get('home') ?? 'all';
  const availabilityFilter = searchParams.get('availability') ?? 'any';
  const projectFilter = searchParams.get('project') ?? '';

  const projects = useMemo(() => {
    void dataVersion;
    const tree = port.getSpaceTree(space);
    return (tree?.folders ?? []).filter((f) => f.isProject && f.projectSlug);
  }, [dataVersion, port, space]);

  const items = useMemo(() => {
    void dataVersion;
    return port.listAbilities(kind).filter((item) => {
      if (q) {
        const hay = `${item.title} ${item.description}`.toLowerCase();
        if (!hay.includes(q)) {
          return false;
        }
      }
      if (sourceFilter !== 'all' && item.source !== sourceFilter) {
        return false;
      }
      if (homeFilter === 'personal' && item.home !== 'personal') {
        return false;
      }
      if (homeFilter === 'space' && item.home === 'personal') {
        return false;
      }
      if (availabilityFilter === 'all' && !item.allProjects) {
        return false;
      }
      if (availabilityFilter === 'selected' && item.allProjects) {
        return false;
      }
      if (projectFilter) {
        const covers =
          item.source === 'system' ||
          item.home === 'personal' ||
          item.projectSlug === projectFilter ||
          (item.home === 'space' &&
            (item.allProjects || item.projectSlugs.includes(projectFilter)));
        if (!covers) {
          return false;
        }
      }
      return true;
    });
  }, [availabilityFilter, dataVersion, homeFilter, kind, port, projectFilter, q, sourceFilter]);

  const owned = items.filter((item) => item.source === 'owned');
  const system = items.filter((item) => item.source === 'system');
  const catalog = items.filter((item) => item.source === 'catalog');

  const hasFilters = Boolean(
    q ||
    sourceFilter !== 'all' ||
    homeFilter !== 'all' ||
    availabilityFilter !== 'any' ||
    projectFilter,
  );

  const resultRef = useRef<HTMLHeadingElement>(null);
  const clearFilters = (): void => {
    setSearchParams({}, { replace: true });
  };

  return (
    <AgentsLayout>
      <div className={styles.page} data-testid={`ability-library-${kind}`}>
        <div className={styles.pageHead}>
          <div className={styles.pageHeadCopy}>
            <Title as="h1" ref={resultRef} tabIndex={-1} size="heading-l">
              {kind === 'role'
                ? t('agents.abilities.rolesTitle')
                : t('agents.abilities.skillsTitle')}
            </Title>
            <Text as="p" size="body-s" color="secondary">
              {kind === 'role'
                ? t('agents.abilities.rolesSubtitle')
                : t('agents.abilities.skillsSubtitle')}
            </Text>
          </div>
          <Button
            size="s"
            variant="secondary"
            iconLeft={Plus}
            onClick={() => {
              Promise.resolve(navigate(newAbilityRoute(kind, `draft-${Date.now()}`))).catch(
                () => undefined,
              );
            }}
            data-testid={`ability-new-${kind}`}
          >
            {kind === 'role' ? t('agents.abilities.newRole') : t('agents.abilities.newSkill')}
          </Button>
        </div>

        {items.length === 0 ? (
          <Empty size="m" data-testid="ability-library-empty">
            <EmptyMedia icon={kind === 'role' ? Drama : Award} color="muted" />
            <EmptyTitle>{t('agents.abilities.emptyFilteredTitle')}</EmptyTitle>
            <EmptyDescription>{t('agents.abilities.emptyFilteredBody')}</EmptyDescription>
            {hasFilters && (
              <EmptyActions>
                <Button
                  size="s"
                  variant="secondary"
                  onClick={(event) => {
                    if (!event.detail) {
                      resultRef.current?.focus();
                    }
                    clearFilters();
                  }}
                >
                  {t('agents.abilities.clearFilters')}
                </Button>
              </EmptyActions>
            )}
          </Empty>
        ) : (
          <div className={styles.sections}>
            {owned.length > 0 && (
              <section className={styles.groupSection} data-testid="ability-section-owned">
                <div className={styles.groupHead}>
                  <Text
                    as="div"
                    size="caption-l"
                    weight="semibold"
                    color="muted"
                    className={styles.groupTitle}
                  >
                    {kind === 'role'
                      ? t('agents.abilities.sectionOwnedRoles')
                      : t('agents.abilities.sectionOwnedSkills')}
                  </Text>
                  <span className={styles.groupCount}>{owned.length}</span>
                </div>
                <div className={styles.cardGrid}>
                  {owned.map((item) => (
                    <AbilityCard
                      key={item.id}
                      ability={item}
                      projects={projects}
                      spaceName={activeSpace.name}
                    />
                  ))}
                </div>
              </section>
            )}

            {system.length > 0 && (
              <section className={styles.groupSection} data-testid="ability-section-system">
                <div className={styles.groupHead}>
                  <Text
                    as="div"
                    size="caption-l"
                    weight="semibold"
                    color="muted"
                    className={styles.groupTitle}
                  >
                    {t('agents.abilities.sectionSystem')}
                  </Text>
                  <span className={styles.groupCount}>{system.length}</span>
                </div>
                <div className={styles.cardGrid}>
                  {system.map((item) => (
                    <AbilityCard
                      key={item.id}
                      ability={item}
                      projects={projects}
                      spaceName={activeSpace.name}
                    />
                  ))}
                </div>
              </section>
            )}

            {catalog.length > 0 && (
              <section className={styles.groupSection} data-testid="ability-section-catalog">
                <div className={styles.groupHead}>
                  <Text
                    as="div"
                    size="caption-l"
                    weight="semibold"
                    color="muted"
                    className={styles.groupTitle}
                  >
                    {t('agents.abilities.sectionCatalog')}
                  </Text>
                  <span className={styles.groupCount}>{catalog.length}</span>
                </div>
                <div className={styles.cardGrid}>
                  {catalog.map((item) => (
                    <AbilityCard
                      key={item.id}
                      ability={item}
                      projects={projects}
                      spaceName={activeSpace.name}
                    />
                  ))}
                </div>
              </section>
            )}
          </div>
        )}
      </div>
    </AgentsLayout>
  );
}
