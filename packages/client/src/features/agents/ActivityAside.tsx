import { useMemo, useState, type ReactElement } from 'react';
import { useNavigate, useSearchParams } from 'react-router';
import {
  AppShellAside,
  Badge,
  Chip,
  Divider,
  IconButton,
  Input,
  SegmentedControl,
  Select,
  Tabs,
  TabsList,
  TabsPanel,
  TabsTrigger,
  Text,
  Tooltip,
} from '@docouno/unica';
import { RotateCcw, Search, X } from 'lucide-react';
import { activityRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import styles from './Activity.module.css';

const ALL_TOOLS = '__all__';

export function ActivityAside(): ReactElement {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const { t } = useI18n();
  const navigate = useNavigate();
  const [searchParams, setSearchParams] = useSearchParams();
  const [tab, setTab] = useState<'filters' | 'diagnostics'>('filters');

  const outcome = searchParams.get('outcome') ?? 'all';
  const show = searchParams.get('show') ?? 'all';
  const tool = searchParams.get('tool') ?? '';
  const agent = searchParams.get('agent') ?? '';
  const retrieval = searchParams.get('retrieval') ?? 'all';
  const q = searchParams.get('q') ?? '';

  const allEvents = useMemo(() => {
    void dataVersion;
    return port.listAgentEvents();
  }, [dataVersion, port]);

  const diagnostics = useMemo(() => {
    void dataVersion;
    return port.getAgentDiagnostics();
  }, [dataVersion, port]);

  const tools = useMemo(() => {
    const set = new Set<string>();
    for (const ev of allEvents) {
      if (ev.tool) {
        set.add(ev.tool);
      }
    }
    return [...set].sort();
  }, [allEvents]);

  const agentCounts = useMemo(() => {
    const map = new Map<string, number>();
    for (const ev of allEvents) {
      map.set(ev.agentName, (map.get(ev.agentName) ?? 0) + 1);
    }
    return [...map.entries()].sort((a, b) => b[1] - a[1]);
  }, [allEvents]);

  const anomalyCount = diagnostics.recurringProblems.length + diagnostics.blindSpots.length;

  const hasFilters = Boolean(
    outcome !== 'all' || show !== 'all' || tool || agent || retrieval !== 'all' || q.trim(),
  );

  const setParam = (key: string, val: string, defaultVal = ''): void => {
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        if (!val || val === defaultVal) {
          next.delete(key);
        } else {
          next.set(key, val);
        }
        if (key === 'show' && val === 'mutations') {
          next.delete('q');
          next.delete('retrieval');
        }
        if (key === 'outcome' && val !== 'all') {
          next.delete('group');
        }
        if ((key === 'q' || key === 'retrieval') && val && val !== 'all') {
          next.set('show', 'reads');
          next.delete('group');
        } else if (
          (key === 'q' || key === 'retrieval') &&
          !next.get('q') &&
          !next.get('retrieval') &&
          next.get('show') === 'reads'
        ) {
          next.delete('show');
        }
        if ((key === 'tool' || key === 'agent') && val) {
          next.delete('group');
        }
        return next;
      },
      { replace: true },
    );
  };

  const resetAllFilters = (): void => {
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams();
        if (prev.get('group') === 'session') {
          next.set('group', 'session');
        }
        return next;
      },
      { replace: true },
    );
  };

  const jumpToDiagnostic = (params: Record<string, string>): void => {
    const qs = new URLSearchParams(params).toString();
    Promise.resolve(navigate(`${activityRoute()}?${qs}`)).catch(() => undefined);
  };

  const headerTabs = (
    <TabsList flush aria-label={t('agents.activity.title')} className={styles.headerTabs}>
      <TabsTrigger value="filters" data-testid="activity-aside-tab-filters">
        {t('agents.activity.tabFilters')}
      </TabsTrigger>
      <TabsTrigger
        value="diagnostics"
        count={anomalyCount > 0 ? anomalyCount : undefined}
        data-testid="activity-aside-tab-diagnostics"
      >
        {t('agents.activity.tabDiagnostics')}
      </TabsTrigger>
    </TabsList>
  );

  return (
    <Tabs
      size="s"
      value={tab}
      onValueChange={(next) => setTab(next as 'filters' | 'diagnostics')}
      className={styles.tabsRoot}
    >
      <AppShellAside
        bodyLayout="panes"
        title={headerTabs}
        actions={
          tab === 'filters' && hasFilters ? (
            <Tooltip label={t('agents.abilities.resetFilters')}>
              <IconButton
                size="s"
                variant="ghost"
                icon={RotateCcw}
                aria-label={t('agents.abilities.resetFilters')}
                onClick={resetAllFilters}
                data-testid="activity-aside-reset"
              />
            </Tooltip>
          ) : undefined
        }
        data-testid="activity-aside"
      >
        <div className={`${styles.asideScroll} unica-scrollbar unica-scrollbar--compact`}>
          <TabsPanel value="filters">
            <div className={styles.asideStack}>
              <section className={styles.asideSection}>
                <div className={styles.asideSectionHead}>
                  <span className={styles.asideSectionLabel}>
                    {t('agents.activity.outcomeLabel')}
                  </span>
                  {outcome !== 'all' && (
                    <IconButton
                      size="s"
                      variant="ghost"
                      icon={X}
                      aria-label={`${t('agents.abilities.resetFilters')}: ${t('agents.activity.outcomeLabel')}`}
                      onClick={() => setParam('outcome', 'all', 'all')}
                    />
                  )}
                </div>
                <SegmentedControl
                  size="s"
                  width="full"
                  aria-label={t('agents.activity.outcomeLabel')}
                  value={outcome}
                  onValueChange={(next) => setParam('outcome', next, 'all')}
                  items={[
                    { value: 'all', label: t('agents.activity.outcomeAll') },
                    { value: 'success', label: t('agents.activity.outcomeSuccess') },
                    { value: 'errors', label: t('agents.activity.outcomeErrors') },
                  ]}
                />
              </section>

              <section className={styles.asideSection}>
                <div className={styles.asideSectionHead}>
                  <span className={styles.asideSectionLabel}>{t('agents.activity.showLabel')}</span>
                  {show !== 'all' && (
                    <IconButton
                      size="s"
                      variant="ghost"
                      icon={X}
                      aria-label={`${t('agents.abilities.resetFilters')}: ${t('agents.activity.showLabel')}`}
                      onClick={() => setParam('show', 'all', 'all')}
                    />
                  )}
                </div>
                <SegmentedControl
                  size="s"
                  width="full"
                  aria-label={t('agents.activity.showLabel')}
                  value={show}
                  onValueChange={(next) => setParam('show', next, 'all')}
                  items={[
                    { value: 'all', label: t('agents.activity.showAll') },
                    { value: 'reads', label: t('agents.activity.showReads') },
                    { value: 'mutations', label: t('agents.activity.showMutations') },
                  ]}
                />
              </section>

              <Divider />

              <section className={styles.asideSection}>
                <div className={styles.asideSectionHead}>
                  <span className={styles.asideSectionLabel}>
                    {t('agents.activity.filterTool')}
                  </span>
                  {tool && (
                    <IconButton
                      size="s"
                      variant="ghost"
                      icon={X}
                      aria-label={`${t('agents.abilities.resetFilters')}: ${t('agents.activity.filterTool')}`}
                      onClick={() => setParam('tool', '')}
                    />
                  )}
                </div>
                <Select
                  size="s"
                  aria-label={t('agents.activity.filterTool')}
                  value={tool || ALL_TOOLS}
                  onValueChange={(next) =>
                    setParam('tool', !next || next === ALL_TOOLS ? '' : next)
                  }
                  options={[
                    { value: ALL_TOOLS, label: t('agents.activity.filterToolAll') },
                    ...tools.map((name) => ({ value: name, label: name })),
                  ]}
                />
              </section>

              <Divider />

              <section className={styles.asideSection}>
                <div className={styles.asideSectionHead}>
                  <span className={styles.asideSectionLabel}>
                    {t('agents.activity.filterRetrieval')}
                  </span>
                  {(retrieval !== 'all' || q) && (
                    <IconButton
                      size="s"
                      variant="ghost"
                      icon={X}
                      aria-label={`${t('agents.abilities.resetFilters')}: ${t('agents.activity.filterRetrieval')}`}
                      onClick={() => {
                        setSearchParams(
                          (prev) => {
                            const next = new URLSearchParams(prev);
                            next.delete('retrieval');
                            next.delete('q');
                            if (next.get('show') === 'reads') {
                              next.delete('show');
                            }
                            return next;
                          },
                          { replace: true },
                        );
                      }}
                    />
                  )}
                </div>
                <div className={styles.chipCloud}>
                  {(
                    [
                      ['search', t('agents.activity.retrievalSearch')],
                      ['recall', t('agents.activity.retrievalRecall')],
                      ['open', t('agents.activity.retrievalOpen')],
                    ] as const
                  ).map(([val, label]) => (
                    <Chip
                      key={val}
                      size="s"
                      checked={retrieval === val}
                      onCheckedChange={(checked) =>
                        setParam('retrieval', checked ? val : 'all', 'all')
                      }
                      textValue={label}
                    >
                      {label}
                    </Chip>
                  ))}
                </div>
                <Input
                  size="s"
                  iconLeft={Search}
                  clearable
                  value={q}
                  onChange={(event) => setParam('q', event.currentTarget.value)}
                  onClear={() => setParam('q', '')}
                  placeholder={t('agents.activity.retrievalSearchPlaceholder')}
                  aria-label={t('agents.activity.retrievalSearchPlaceholder')}
                />
              </section>

              <Divider />

              <section className={styles.asideSection}>
                <div className={styles.asideSectionHead}>
                  <span className={styles.asideSectionLabel}>
                    {t('agents.activity.filterAgent')}
                  </span>
                  {agent && (
                    <IconButton
                      size="s"
                      variant="ghost"
                      icon={X}
                      aria-label={`${t('agents.abilities.resetFilters')}: ${t('agents.activity.filterAgent')}`}
                      onClick={() => setParam('agent', '')}
                    />
                  )}
                </div>
                <div className={styles.facetList}>
                  {agentCounts.map(([name, count]) => {
                    const active = agent === name;
                    return (
                      <button
                        key={name}
                        type="button"
                        className={styles.facetRow}
                        aria-pressed={active}
                        data-active={active ? 'true' : undefined}
                        onClick={() => setParam('agent', active ? '' : name)}
                        data-testid={`activity-filter-agent-${name}`}
                      >
                        <span className={styles.facetName}>{name}</span>
                        <span className={styles.facetCount}>{count}</span>
                      </button>
                    );
                  })}
                </div>
              </section>
            </div>
          </TabsPanel>

          <TabsPanel value="diagnostics">
            <div className={styles.asideStack} data-testid="activity-diagnostics-panel">
              {diagnostics.recurringProblems.length > 0 && (
                <section className={styles.asideSection}>
                  <div className={styles.asideSectionHead}>
                    <span className={styles.asideSectionLabel}>
                      {t('agents.activity.diagProblems')}
                    </span>
                  </div>
                  <div className={styles.diagList}>
                    {diagnostics.recurringProblems.map((prob) => (
                      <button
                        key={prob.id}
                        type="button"
                        className={styles.diagRow}
                        onClick={() => jumpToDiagnostic({ tool: prob.tool, outcome: 'errors' })}
                        data-testid="diag-problem-item"
                      >
                        <div className={styles.diagRowTop}>
                          <Text as="span" size="caption-l" weight="semibold">
                            {prob.tool}
                          </Text>
                          <Badge size="s" status="danger">
                            {prob.count}×
                          </Badge>
                        </div>
                        <Text
                          as="span"
                          size="caption-l"
                          color="muted"
                          className={styles.diagSummary}
                        >
                          {prob.summary}
                        </Text>
                      </button>
                    ))}
                  </div>
                </section>
              )}

              {diagnostics.blindSpots.length > 0 && (
                <section className={styles.asideSection}>
                  <div className={styles.asideSectionHead}>
                    <span className={styles.asideSectionLabel}>
                      {t('agents.activity.diagBlindSpots')}
                    </span>
                  </div>
                  <div className={styles.diagList}>
                    {diagnostics.blindSpots.map((spot) => (
                      <button
                        key={spot.id}
                        type="button"
                        className={styles.diagRow}
                        onClick={() =>
                          jumpToDiagnostic({ show: 'reads', tool: spot.tool, q: spot.query })
                        }
                        data-testid="diag-blindspot-item"
                      >
                        <div className={styles.diagRowTop}>
                          <Text as="span" size="caption-l" weight="medium" truncate>
                            {spot.query}
                          </Text>
                          <Badge size="s" status="warning">
                            {t('agents.activity.diagMisses', { count: spot.misses })}
                          </Badge>
                        </div>
                      </button>
                    ))}
                  </div>
                </section>
              )}

              {diagnostics.frequentQueries.length > 0 && (
                <section className={styles.asideSection}>
                  <div className={styles.asideSectionHead}>
                    <span className={styles.asideSectionLabel}>
                      {t('agents.activity.diagFrequent')}
                    </span>
                  </div>
                  <div className={styles.facetList}>
                    {diagnostics.frequentQueries.map((fq) => (
                      <button
                        key={fq.id}
                        type="button"
                        className={styles.facetRow}
                        onClick={() =>
                          jumpToDiagnostic({ show: 'reads', tool: fq.tool, q: fq.query })
                        }
                      >
                        <span className={styles.facetName}>{fq.query}</span>
                        <span className={styles.facetCount}>{fq.count}</span>
                      </button>
                    ))}
                  </div>
                </section>
              )}

              {diagnostics.recurringProblems.length === 0 &&
                diagnostics.blindSpots.length === 0 &&
                diagnostics.frequentQueries.length === 0 && (
                  <Text as="p" size="caption-l" color="muted">
                    {t('agents.activity.diagEmpty')}
                  </Text>
                )}
            </div>
          </TabsPanel>
        </div>
      </AppShellAside>
    </Tabs>
  );
}
