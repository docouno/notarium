import { useMemo, type ReactElement } from 'react';
import { useSearchParams } from 'react-router';
import {
  AppShellAside,
  Button,
  Chip,
  Divider,
  IconButton,
  Input,
  SegmentedControl,
} from '@docouno/unica';
import { Search, X } from 'lucide-react';
import { useDataPort } from '../../data/ports.js';
import type { AbilityKind } from '../../data/types.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import styles from './Abilities.module.css';

export function AbilityLibraryAside({ kind }: { readonly kind: AbilityKind }): ReactElement {
  const { space, dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();
  const [searchParams, setSearchParams] = useSearchParams();

  const q = searchParams.get('q') ?? '';
  const source = searchParams.get('source') ?? 'all';
  const home = searchParams.get('home') ?? 'all';
  const availability = searchParams.get('availability') ?? 'any';
  const project = searchParams.get('project') ?? '';

  const projects = useMemo(() => {
    void dataVersion;
    const tree = port.getSpaceTree(space);
    return (tree?.folders ?? []).filter((f) => f.isProject && f.projectSlug);
  }, [dataVersion, port, space]);

  const allOfKind = useMemo(() => {
    void dataVersion;
    return port.listAbilities(kind);
  }, [dataVersion, kind, port]);

  const sourceCounts = useMemo(
    () => ({
      owned: allOfKind.filter((i) => i.source === 'owned').length,
      system: allOfKind.filter((i) => i.source === 'system').length,
      catalog: allOfKind.filter((i) => i.source === 'catalog').length,
    }),
    [allOfKind],
  );

  const projectCounts = useMemo(() => {
    const map = new Map<string, number>();
    for (const p of projects) {
      const slug = p.projectSlug!;
      const count = allOfKind.filter(
        (item) =>
          item.source === 'system' ||
          item.home === 'personal' ||
          item.projectSlug === slug ||
          (item.home === 'space' && (item.allProjects || item.projectSlugs.includes(slug))),
      ).length;
      map.set(slug, count);
    }
    return map;
  }, [allOfKind, projects]);

  const setParam = (key: string, value: string, defaultVal = ''): void => {
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        if (!value || value === defaultVal) {
          next.delete(key);
        } else {
          next.set(key, value);
        }
        return next;
      },
      { replace: true },
    );
  };

  const hasFilters = Boolean(
    q.trim() || source !== 'all' || home !== 'all' || availability !== 'any' || project,
  );

  return (
    <AppShellAside
      floatingHeader
      title={t('agents.abilities.filtersHeading')}
      actions={
        hasFilters ? (
          <Button
            size="s"
            variant="ghost"
            onClick={() => setSearchParams({}, { replace: true })}
            data-testid="ability-filters-reset"
          >
            {t('agents.abilities.resetFilters')}
          </Button>
        ) : undefined
      }
      data-testid="ability-library-aside"
    >
      <div className={styles.asideStack}>
        <Input
          size="s"
          iconLeft={Search}
          clearable
          value={q}
          onChange={(event) => setParam('q', event.currentTarget.value)}
          onClear={() => setParam('q', '')}
          placeholder={t('agents.abilities.searchPlaceholder')}
          aria-label={t('agents.abilities.searchAria')}
          data-testid="ability-filter-search"
        />

        <Divider />

        <section className={styles.asideSection}>
          <div className={styles.asideSectionHead}>
            <span className={styles.asideSectionLabel}>{t('agents.abilities.filterSource')}</span>
            {source !== 'all' && (
              <IconButton
                size="s"
                variant="ghost"
                icon={X}
                aria-label={`${t('agents.abilities.resetFilters')}: ${t('agents.abilities.filterSource')}`}
                onClick={() => setParam('source', 'all', 'all')}
              />
            )}
          </div>
          <div className={styles.chipCloud}>
            {(
              [
                ['owned', t('agents.abilities.sourceOwned'), sourceCounts.owned],
                ['system', t('agents.abilities.sourceSystem'), sourceCounts.system],
                ['catalog', t('agents.abilities.sourceCatalog'), sourceCounts.catalog],
              ] as const
            ).map(([val, label, count]) => (
              <Chip
                key={val}
                size="s"
                checked={source === val}
                onCheckedChange={(checked) => setParam('source', checked ? val : 'all', 'all')}
                textValue={label}
              >
                <span className={styles.chipContent}>
                  <span>{label}</span>
                  <span className={styles.chipCount}>{count}</span>
                </span>
              </Chip>
            ))}
          </div>
        </section>

        <section className={styles.asideSection}>
          <div className={styles.asideSectionHead}>
            <span className={styles.asideSectionLabel}>{t('agents.abilities.filterHome')}</span>
            {home !== 'all' && (
              <IconButton
                size="s"
                variant="ghost"
                icon={X}
                aria-label={`${t('agents.abilities.resetFilters')}: ${t('agents.abilities.filterHome')}`}
                onClick={() => setParam('home', 'all', 'all')}
              />
            )}
          </div>
          <SegmentedControl
            size="s"
            width="full"
            aria-label={t('agents.abilities.filterHome')}
            value={home}
            onValueChange={(next) => setParam('home', next, 'all')}
            items={[
              { value: 'all', label: t('agents.abilities.homeAll') },
              { value: 'personal', label: t('agents.abilities.homePersonal') },
              { value: 'space', label: t('agents.abilities.homeSpace') },
            ]}
          />
        </section>

        <section className={styles.asideSection}>
          <div className={styles.asideSectionHead}>
            <span className={styles.asideSectionLabel}>
              {t('agents.abilities.filterAvailability')}
            </span>
            {availability !== 'any' && (
              <IconButton
                size="s"
                variant="ghost"
                icon={X}
                aria-label={`${t('agents.abilities.resetFilters')}: ${t('agents.abilities.filterAvailability')}`}
                onClick={() => setParam('availability', 'any', 'any')}
              />
            )}
          </div>
          <div className={styles.chipCloud}>
            {(
              [
                ['all', t('agents.abilities.availabilityAll')],
                ['selected', t('agents.abilities.availabilitySelected')],
              ] as const
            ).map(([val, label]) => (
              <Chip
                key={val}
                size="s"
                checked={availability === val}
                onCheckedChange={(checked) =>
                  setParam('availability', checked ? val : 'any', 'any')
                }
                textValue={label}
              >
                {label}
              </Chip>
            ))}
          </div>
        </section>

        {projects.length > 0 && (
          <>
            <Divider />
            <section className={styles.asideSection}>
              <div className={styles.asideSectionHead}>
                <span className={styles.asideSectionLabel}>
                  {t('agents.abilities.filterProject')}
                </span>
                {project && (
                  <IconButton
                    size="s"
                    variant="ghost"
                    icon={X}
                    aria-label={`${t('agents.abilities.resetFilters')}: ${t('agents.abilities.filterProject')}`}
                    onClick={() => setParam('project', '')}
                  />
                )}
              </div>
              <div className={styles.facetList}>
                {projects.map((p) => {
                  const slug = p.projectSlug!;
                  const active = project === slug;
                  return (
                    <button
                      key={slug}
                      type="button"
                      className={styles.facetRow}
                      aria-pressed={active}
                      data-active={active ? 'true' : undefined}
                      onClick={() => setParam('project', active ? '' : slug)}
                      data-testid={`ability-filter-project-${slug}`}
                    >
                      <span className={styles.facetName}>{p.name}</span>
                      <span className={styles.facetCount}>{projectCounts.get(slug) ?? 0}</span>
                    </button>
                  );
                })}
              </div>
            </section>
          </>
        )}
      </div>
    </AppShellAside>
  );
}
