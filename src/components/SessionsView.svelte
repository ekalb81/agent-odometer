<script lang="ts">
  import { accountingUnavailable, hasVerifiedTokens, unavailableTokens } from '../lib/accountingAvailability';
  import ExecutionBoard from './ExecutionBoard.svelte';
  import TranscriptSearch from './TranscriptSearch.svelte';
  import { onDestroy, onMount, tick, untrack } from 'svelte';
  import { organizationStore } from '../lib/stores/organization.svelte';
  import { matchesOrganization } from '../lib/organization';
  import { sessionsStore, type TrackedSession } from '../lib/stores/sessions.svelte';
  import { sessionGridStore, splitModeColumns, type SessionGridColumnId } from '../lib/stores/sessionGrid.svelte';
  import { sessionDetailPaneStore } from '../lib/stores/sessionDetailPane.svelte';
  import { projectStore } from '../lib/stores/projects.svelte';
  import { historyStore } from '../lib/stores/history.svelte';
  import { scanStore } from '../lib/stores/scan.svelte';
  import { rates } from '../lib/stores/rates';
  import { primarySurfaces } from '../lib/sessionProjection';
  import { formatCredits, harnessCurrency } from '../lib/currency';
  import { formatCompactTokens } from '../lib/format';
  import { getSessionPricing, getSessionDetails, listExternalEvents, onConfigEvent, sessionsInRanges, prepareSessionSummaryExport, publishSessionSummaryExport } from '../lib/ipc';
  import type { AcrossTranscriptSearchSelection, ExternalEvent, Harness, RangeTotals, RateCard, SummaryPricing, Session } from '../lib/types';
  import type { FilterState } from './Filters.svelte';
  import { rangeLabelFor } from '../lib/dateRange';
  import { findingRuleTitle, optimizationSummaryOrCount } from '../lib/optimization';
  import {
    aggregateModelMetrics,
    addTotals,
    defaultFilters,
    filterSessions,
    costIsUnmeasured,
    disambiguateSiblingNames,
    isSubagent,
    orderSessionsForDisplay,
    projectSessions,
    sessionName,
    filterBounds,
    type ViewScope,
    zeroTotals,
  } from '../lib/sessionProjection';
  import DetailPane from './DetailPane.svelte';
  import ConfigTimeline from './ConfigTimeline.svelte';
  import GitOutcomes from './GitOutcomes.svelte';
  import HumanOutcomes from './HumanOutcomes.svelte';
  import ToolImpact from './ToolImpact.svelte';
  import ModelTurnComparison from './ModelTurnComparison.svelte';
  import WorkflowIntelligence from './WorkflowIntelligence.svelte';
  import RepeatedPrompts from './RepeatedPrompts.svelte';
  import SpeedMonitor from './SpeedMonitor.svelte';
  import CalendarActivity from './CalendarActivity.svelte';
  import PeriodComparison from './PeriodComparison.svelte';
  import ProjectWorktreeSpend from './ProjectWorktreeSpend.svelte';
  import { calendarFilterValue, type ActivityDay } from '../lib/calendarActivity';
  import { measureAsync, measureNextPaint } from '../lib/performance';
  import { clearRenderedSessionRows, publishRenderedSessionRows } from '../lib/paintContext';
  import { MutationAccumulator, RangeDataCache } from '../lib/rangeData';
  import { formatStartedLocal, formatTokenCategory, formatTokenTotal, modelProviderVisual } from '../lib/sessionGrid';
  import {
    collectSessionExportTree,
    sessionExportFileName,
    type SessionExportFormat,
  } from '../lib/sessionExport';
  import SessionGridControls from './SessionGridControls.svelte';
  import SessionContextMenu from './SessionContextMenu.svelte';
  import SubscriptionUsage from './SubscriptionUsage.svelte';
  import { providersStore } from '../lib/stores/providers.svelte';
  import { aggregateToolDimensions } from '../lib/toolDimensions';

  interface Props {
    harness?: ViewScope;
    active?: boolean;
    analyticsRequest?: { target: string; revision: number };
    pinnedOnly?: boolean;
    organizationTags?: string[];
    filters: FilterState;
    onfilterschange: (f: FilterState) => void;
  }

  let { harness = 'all', active = true, analyticsRequest, pinnedOnly = false, organizationTags = [], filters, onfilterschange }: Props = $props();

  let analyticsOpen = $state(false);
  const analyticsGroups = [
    { id: 'usage', label: 'Usage' },
    { id: 'tools', label: 'Tools & context' },
    { id: 'changes', label: 'Changes & review' },
    { id: 'outcomes', label: 'Outcomes' },
  ] as const;
  type AnalyticsGroup = typeof analyticsGroups[number]['id'];
  let analyticsGroup = $state<AnalyticsGroup>('usage');
  let visitedAnalytics = $state(new Set<AnalyticsGroup>());
  const sessionsVisible = $derived(active && !analyticsOpen);
  const analyticsVisible = $derived(active && analyticsOpen);
  const usageVisible = $derived(analyticsVisible && analyticsGroup === 'usage');
  const toolsVisible = $derived(analyticsVisible && analyticsGroup === 'tools');
  const changesVisible = $derived(analyticsVisible && analyticsGroup === 'changes');
  const outcomesVisible = $derived(analyticsVisible && analyticsGroup === 'outcomes');
  // The overview and compact strip share the same ledger projection as Analytics.
  const usageNeeded = $derived(sessionsVisible || usageVisible || toolsVisible || changesVisible);
  const tableNeeded = $derived(sessionsVisible || usageVisible);
  let returnToAnalytics = $state(false);
  let workspace = $state<HTMLDivElement>();
  let lastAnalyticsRequest: Props['analyticsRequest'];
  $effect(() => {
    if (analyticsVisible && !visitedAnalytics.has(analyticsGroup)) {
      visitedAnalytics = new Set([...visitedAnalytics, analyticsGroup]);
    }
  });
  $effect(() => {
    if (!active || !analyticsRequest || analyticsRequest === lastAnalyticsRequest) return;
    lastAnalyticsRequest = analyticsRequest;
    analyticsOpen = true;
    analyticsGroup = 'usage';
    const target = analyticsRequest.target;
    void tick().then(() => {
      const element = workspace?.querySelector<HTMLElement>(target);
      if (element instanceof HTMLDetailsElement) element.open = true;
      element?.scrollIntoView({ block: 'center' });
      if (element) { element.tabIndex = -1; element.focus(); }
    });
  });

  const fmt = new Intl.NumberFormat();
  const fmt2 = new Intl.NumberFormat('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 });
  const fmt4 = new Intl.NumberFormat('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 4 });
  const fmtUsd = (amount: number) => formatCredits(amount, 'USD');

  /** Plain-number money cells: 2 decimals, but sub-cent amounts keep enough
   *  significant digits to stay honest (same rule as formatCredits). */
  function fmtAmount(n: number): string {
    if (!Number.isFinite(n)) return 'unavailable';
    return n !== 0 && Math.abs(n) < 0.005 ? fmt4.format(n) : fmt2.format(n);
  }

  // Codex additionally shows what the usage would cost at OpenAI API rates;
  // its money column and analytics use that figure. Every other provider
  // prices directly in USD already (see `ProviderCapabilities.currency`), so
  // it has no separate "estimated at API rates" figure to show.
  const showApiCost = $derived(
    (harness === 'all' || harness === 'codex')
    && Object.keys($rates?.api_models ?? {}).length > 0,
  );
  // Sanity-checks that every registered non-Codex provider (all USD-priced
  // today) actually resolves to USD before the "All" scope combines Codex's
  // converted API-USD estimate with their native USD costs.
  const allUsdAvailable = $derived(
    harness !== 'all' || Boolean(
      $rates &&
      Object.keys($rates.api_models ?? {}).length > 0 &&
      providersStore.descriptors
        .filter((descriptor) => descriptor.id !== 'codex')
        .every((descriptor) => harnessCurrency($rates!, descriptor.id) === 'USD')
    ),
  );

  const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

  function truncate(str: string, max: number): string {
    return str.length > max ? str.slice(0, max) + '…' : str;
  }

  function isPulsing(lastUpdatedAt: number): boolean {
    // pulseGen is bumped once ~2s after the last store change so highlights
    // expire even when no further updates trigger a re-render.
    void pulseGen;
    return Date.now() - lastUpdatedAt < 2000;
  }

  let pulseGen = $state(0);
  $effect(() => {
    if (!active) return;
    void sessionsStore.map;
    const t = setTimeout(() => {
      pulseGen += 1;
    }, 2100);
    return () => clearTimeout(t);
  });
  // ---------------------------------------------------------------------------
  // Sort state — 3-state (asc → desc → cleared). Cleared shows the
  // day-grouped view ordered by start time.
  // ---------------------------------------------------------------------------
  type SortKey = SessionGridColumnId | null;
  type SortDir = 'asc' | 'desc';

  let sortKey = $state<SortKey>(null);
  let sortDir = $state<SortDir>('asc');
  let groupByRepository = $state(untrack(() => sessionGridStore.groupByRepository));
  let flattenSubagents = $state(untrack(() => sessionGridStore.flattenSubagents));

  function toggleSort(key: SortKey) {
    if (sortKey === key) {
      if (sortDir === 'asc') {
        sortDir = 'desc';
      } else {
        // Third click clears the sort.
        sortKey = null;
        sortDir = 'asc';
      }
    } else {
      sortKey = key;
      sortDir = 'asc';
    }
  }

  function ariaSortAttr(key: SortKey): 'ascending' | 'descending' | 'none' {
    if (sortKey !== key) return 'none';
    return sortDir === 'asc' ? 'ascending' : 'descending';
  }

  function caretFor(key: SortKey): string {
    if (sortKey !== key) return '';
    return sortDir === 'asc' ? ' ▲' : ' ▼';
  }

  // ---------------------------------------------------------------------------
  // Filtered list. All list computation is gated on `active`: the inactive
  // harness tab stays mounted (so its filters survive switching) but must
  // not re-filter/re-sort/re-price on every live update.
  // ---------------------------------------------------------------------------
  let allSessions = $state.raw<TrackedSession[]>([]);
  $effect(() => {
    if (active) allSessions = filterSessions(sessionsStore.map.values(), harness, defaultFilters(), false);
  });
  // Provider ids are relationship identifiers, while storage ids are durable
  // UI and IPC keys. Keep this bridge local to the currently visible scope.
  const providerToStorageIds = $derived((() => {
    const groups = new Map<string, string[]>();
    for (const session of allSessions) {
      const key = `${session.harness}\0${session.id}`;
      const ids = groups.get(key);
      if (ids) ids.push(session.storage_id);
      else groups.set(key, [session.storage_id]);
    }
    return groups;
  })());
  function parentStorageId(session: TrackedSession): string | null {
    if (!session.parent_thread_id) return null;
    const ids = providerToStorageIds.get(`${session.harness}\0${session.parent_thread_id}`);
    return ids?.length === 1 ? ids[0] : null;
  }

  // Convert datetime-local strings (local time) to UTC ISO once, so the rest
  // of the pipeline can do lexical comparison against the UTC ISO timestamps
  // we store on sessions and history points.
  const fromUtc = $derived(filterBounds(filters).from);
  const toUtc = $derived(filterBounds(filters).to);

  // Everything except the date bounds. Kept separate so the analytics
  // previous-window totals can include sessions that were active then but
  // fall outside the current date range.
  const organizationRequired = $derived(pinnedOnly || organizationTags.length > 0);
  const organizationUnavailable = $derived(organizationRequired && (
    !!organizationStore.error || organizationStore.recoveryUnrestored || organizationTags.some(tag => !organizationStore.tagLabels.includes(tag)) ||
    allSessions.some(session => !organizationStore.summaries[session.storage_id])
  ));
  const organizedSessions = $derived(organizationRequired
    ? allSessions.filter(session => matchesOrganization(organizationStore.summaries[session.storage_id], pinnedOnly, organizationTags))
    : allSessions);
  const filteredNoDate = $derived(filterSessions(organizedSessions, harness, filters, false));

  // Datetime range — overlap semantics: include any session whose
  // [started_at, last_event_at] window intersects the filter range.
  // Comparison is lexical on UTC ISO strings, which sorts chronologically.
  const dateFiltered = $derived(filterSessions(filteredNoDate, harness, filters, true));

  // Drill-down: when set, the table shows one parent and its descendants only.
  // Storage id, so it survives the provider-id indirection in parentStorageId.
  let focusedParentId = $state<string | null>(null);
  let calendarSelection = $state<{ scope: string; ids: string[] } | null>(null);
  const calendarScope = $derived(`${harness}|${JSON.stringify(filters)}`);
  const calendarSelected = $derived(calendarSelection?.scope === calendarScope);
  const calendarSessionIdSet = $derived(calendarSelected ? new Set(calendarSelection!.ids) : null);
  const calendarSessions = $derived(calendarSessionIdSet
    ? dateFiltered.filter((session) => calendarSessionIdSet.has(session.storage_id))
    : dateFiltered);
  const focusedParent = $derived(
    focusedParentId ? (dateFiltered.find((s) => s.storage_id === focusedParentId) ?? null) : null,
  );
  // Descendants at any depth: a subagent can itself spawn subagents, and
  // scoping to direct children only would silently drop the deeper runs.
  const filtered = $derived((() => {
    if (!focusedParentId) return calendarSessions;
    const childrenOf = new Map<string, TrackedSession[]>();
    for (const session of calendarSessions) {
      const parentId = parentStorageId(session);
      if (!parentId) continue;
      const arr = childrenOf.get(parentId);
      if (arr) arr.push(session);
      else childrenOf.set(parentId, [session]);
    }
    const out: TrackedSession[] = [];
    const seen = new Set<string>();
    const walk = (id: string) => {
      if (seen.has(id)) return;
      seen.add(id);
      for (const child of childrenOf.get(id) ?? []) {
        out.push(child);
        walk(child.storage_id);
      }
    };
    const root = calendarSessions.find((s) => s.storage_id === focusedParentId);
    if (root) out.unshift(root);
    walk(focusedParentId);
    return out;
  })());
  const filteredIds = $derived(filtered.map((session) => session.storage_id));
  let contentSearchSelection = $state.raw<AcrossTranscriptSearchSelection | null>(null);

  function openContentSearch(): void {
    const candidates = [...new Map(filtered.map(session => [session.storage_id, session])).values()]
      .sort((left, right) => right.last_event_at.localeCompare(left.last_event_at)
        || left.storage_id.localeCompare(right.storage_id))
      .map(session => {
        const resolvedProject = projectStore.forSession(session);
        return {
          id: session.storage_id,
          title: sessionName(session).slice(0, 120),
          provider: session.harness,
          providerLabel: providersStore.displayName(session.harness),
          project: resolvedProject?.project_key ?? session.project_key ?? 'missing:',
          projectLabel: resolvedProject?.label ?? session.project_label ?? 'Unassigned project',
        };
      });
    contentSearchSelection = {
      candidates,
      dateLabel: windowLabel,
      discoveryComplete: scanStore.status.complete && historyStore.status.status !== 'pending',
    };
  }
  // Store flushes rebuild `filteredNoDate` wholesale, so a plain `.map` hands
  // out a fresh array identity every couple of seconds even when the id list is
  // unchanged. Consumers that key `$effect`s on this prop (ToolImpact,
  // SubscriptionUsage) would then restart their fetches on every flush and tear
  // their rendered content down to a loading placeholder, which made the
  // analytics sections visibly jump. Reuse the previous array while the ids
  // match so identity only changes when the set actually does.
  let lastAnalyticsSessionIds: string[] = [];
  const analyticsSessionIds = $derived((() => {
    const next = filteredNoDate.map((session) => session.storage_id);
    const unchanged =
      next.length === lastAnalyticsSessionIds.length &&
      next.every((id, i) => lastAnalyticsSessionIds[i] === id);
    if (unchanged) return lastAnalyticsSessionIds;
    lastAnalyticsSessionIds = next;
    return next;
  })());
  const calendarProjects = $derived((() => {
    const groups = new Map<string, { key: string; label: string; sessionIds: string[] }>();
    for (const session of filteredNoDate) {
      const resolved = projectStore.forSession(session);
      const key = resolved?.project_key ?? session.project_key;
      if (!key) continue;
      const group = groups.get(key) ?? { key, label: resolved?.label ?? session.project_label ?? key, sessionIds: [] };
      group.sessionIds.push(session.storage_id);
      groups.set(key, group);
    }
    return [...groups.values()].sort((a, b) => a.label.localeCompare(b.label));
  })());

  const promptProjects = $derived.by(() => {
    if (!changesVisible) return [];
    const projects = new Map<string, { key: string; label: string }>();
    for (const session of allSessions) {
      if (session.parent_thread_id) continue;
      const resolved = projectStore.forSession(session);
      const key = resolved?.project_key ?? session.project_key;
      if (key && !projects.has(key)) {
        projects.set(key, { key, label: resolved?.label ?? session.project_label ?? key });
      }
    }
    return [...projects.values()].sort((a, b) => a.label.localeCompare(b.label) || a.key.localeCompare(b.key));
  });

  // True when the user has narrowed by date — drives whether per-session
  // tokens and costs are "all-time" or scoped to the visible window.
  const dateScoped = $derived(Boolean(filters.dateFrom || filters.dateTo));

  // ---------------------------------------------------------------------------
  // Date-scoped rollups come from the backend (summaries don't carry event
  // histories). Refetched, debounced, when the range or the session set changes.
  // ---------------------------------------------------------------------------
  let rangeTotals = $state<Record<string, RangeTotals>>({});
  let summaryPricing = $state<Record<string, SummaryPricing>>({});
  let tableReady = $state(false);
  let tableAccountingReady = $state(false);
  let tableRefreshing = $state(false);
  let accountingRetry = $state(0);
  let lastTableRetry = -1;
  let lastAnalyticsRetry = -1;
  let categoryError = $state<string | null>(null);
  let tableError = $state<string | null>(null);
  let analyticsError = $state<string | null>(null);
  let lastTableScope = new Set<string>();
  let lastTableMutation = -1;
  let lastTableHistory: unknown = null;
  let lastAnalyticsHistory: unknown = null;
  let lastAnalyticsScope = new Set<string>();
  let lastAnalyticsMutation = -1;
  let analyticsReady = $state(false);
  let analyticsAccountingReady = $state(false);
  let analyticsRefreshing = $state(false);
  // A scan's intermediate index cannot prove complete usage. Wait for the
  // startup authorities instead of alternating failed queries with loading.
  const accountingPreparing = $derived(!scanStore.status.complete || historyStore.status.status === 'pending');
  const showingPreviousUsage = $derived(
    (!tableNeeded || tableAccountingReady) && (!usageNeeded || analyticsAccountingReady)
    && ((tableNeeded && tableRefreshing) || (usageNeeded && analyticsRefreshing)),
  );
  let rangeFetchTimer: ReturnType<typeof setTimeout> | null = null;
  // Debounce is only for coalescing live store flushes. A changed range is a
  // discrete user action (preset click, committed input) and fetches
  // immediately. Between range changes, only the sessions whose rollups can
  // have changed are fetched and merged into the cached result (rangeData.ts).
  let lastTableRange: string | null = null;
  let tableJobGeneration = 0;
  // Bumped alongside cache invalidation so an in-flight job discards its
  // fetch instead of applying stale-range data over freshly cleared state.
  let tableEpoch = 0;
  let viewAlive = true;
  onDestroy(() => {
    viewAlive = false; tableEpoch++; analyticsEpoch++;
    if (rangeFetchTimer !== null) clearTimeout(rangeFetchTimer);
    if (analyticsTimer !== null) clearTimeout(analyticsTimer);
  });
  let lastTableRates: RateCard | null = null;
  let tableQueue: Promise<void> = Promise.resolve();
  let tableQueued = false;
  let pendingTableRefresh: (() => Promise<void>) | null = null;
  const tableCache = new RangeDataCache();
  const tableMutations = new MutationAccumulator();

  function enqueueTableRefresh() {
    rangeFetchTimer = null;
    if (tableQueued) return;
    tableQueued = true;
    tableQueue = tableQueue.then(() => {
      tableQueued = false;
      const refresh = pendingTableRefresh;
      pendingTableRefresh = null;
      return refresh?.();
    }).catch(() => {});
  }

  function sameScope(current: string[], previous: Set<string>): boolean {
    return current.length === previous.size && current.every(id => previous.has(id));
  }

  function withoutPricing(data: Record<string, RangeTotals>): Record<string, RangeTotals> {
    return Object.fromEntries(Object.entries(data).map(([id, total]) => [id, { ...total, pricing: undefined }]));
  }

  async function fetchTableBatch(from: string | null, to: string | null, ids: string[], scope: string[]) {
    const [cumulative, window] = await Promise.allSettled([
      getSessionPricing(ids, scope),
      from || to ? sessionsInRanges([{ from, to }], ids, scope) : Promise.resolve([{}]),
    ]);
    const cumulativeValid = cumulative.status === 'fulfilled' && ids.every(id => hasVerifiedTokens(cumulative.value[id]?.tokens));
    if (!(from || to) && !cumulativeValid) throw cumulative.status === 'rejected' ? cumulative.reason : new Error('accounting_identity_unverified: cumulative snapshot incomplete');
    if (window.status === 'rejected') throw window.reason;
    const cumulativeError = cumulativeValid ? null : accountingUnavailable(cumulative.status === 'rejected' ? cumulative.reason : 'accounting_identity_unverified');
    const categoryReady = cumulative.status === 'fulfilled' && cumulativeValid && ids.every(id => cumulative.value[id]?.category_totals !== undefined);
    return { summaries: cumulative.status === 'fulfilled' && cumulativeValid ? cumulative.value : {}, ranges: window.value,
      cumulativeError, categoryError: cumulativeError ?? (categoryReady ? null : accountingUnavailable('accounting_identity_unverified')) };
  }

  // Jobs are serialized so a drain/plan never races an unapplied fetch; a job
  // superseded by a range change or tab switch skips before draining, leaving
  // its pending mutations to the replacement job.
  async function runTableRefresh(
    generation: number,
    epoch: number,
    from: string | null,
    to: string | null,
    sessionIds: string[],
  ): Promise<void> {
    if (!viewAlive || epoch !== tableEpoch || generation !== tableJobGeneration) return;
    const mutation = sessionsStore.mutationLog.generation;
    const mutationChanged = () => mutation !== sessionsStore.mutationLog.generation;
    const scope = new Set(sessionIds);
    const history = historyStore.status;
    const rateCard = $rates;
    const rangesKey = `table:${from}|${to}`;
    const drained = tableMutations.drain();
    const plan = tableCache.plan({
      rangesKey,
      ids: sessionIds,
      changedIds: drained.changedIds,
      removedIds: drained.removedIds,
    });
    try {
      let results: Record<string, RangeTotals>[];
      if (plan.mode === 'full') {
        const fetched = await measureAsync(
          'frontend.table_range_fetch',
          () => fetchTableBatch(from, to, sessionIds, sessionIds),
          { sessions: sessionIds.length, ranges: 1, fetched: sessionIds.length, mode: 'full' },
        );
        if (epoch !== tableEpoch) return;
        if (!sameScope(filteredIds, scope) || rateCard !== $rates || history !== historyStore.status) return;
        results = tableCache.applyFull(rangesKey, sessionIds, fetched.ranges);
        summaryPricing = fetched.summaries; categoryError = fetched.categoryError;
      } else {
        const fetched = await measureAsync(
              'frontend.table_range_fetch',
              () => fetchTableBatch(from, to, plan.mode === 'delta' ? plan.fetchIds : [], sessionIds),
              { sessions: sessionIds.length, ranges: 1, fetched: plan.mode === 'delta' ? plan.fetchIds.length : 0, mode: 'delta' },
            );
        if (epoch !== tableEpoch) return;
        if (!sameScope(filteredIds, scope) || rateCard !== $rates || history !== historyStore.status) return;
        results = tableCache.applyDelta(plan.mode === 'delta' ? plan.fetchIds : [], drained.removedIds, fetched.ranges);
        const next = { ...summaryPricing };
        for (const id of [...(plan.mode === 'delta' ? plan.fetchIds : []), ...drained.removedIds]) delete next[id];
        Object.assign(next, fetched.summaries);
        summaryPricing = fetched.cumulativeError ? {} : next; categoryError = fetched.categoryError;
      }
      rangeTotals = results[0];
      tableReady = true; tableAccountingReady = true; tableError = null;
      tableRefreshing = mutationChanged();
    } catch (e) {
      if (epoch !== tableEpoch) return;
      if (!sameScope(filteredIds, scope) || rateCard !== $rates || history !== historyStore.status) return;
      if (mutationChanged()) { tableCache.invalidate(); return; }
      tableCache.invalidate();
      tableReady = false; tableAccountingReady = false; rangeTotals = {}; summaryPricing = {};
      tableRefreshing = false;
      tableError = accountingUnavailable(e);
      console.error('sessions_in_ranges failed:', e);
    } finally {
      if (viewAlive && pendingTableRefresh && rangeFetchTimer !== null) {
        clearTimeout(rangeFetchTimer);
        rangeFetchTimer = setTimeout(enqueueTableRefresh, 0);
      }
    }
  }

  $effect(() => {
    const from = fromUtc;
    const to = toUtc;
    const sessionIds = filteredIds;
    tableMutations.observe(sessionsStore.mutationLog);
    const history = historyStore.status;
    const historyChanged = history !== lastTableHistory; lastTableHistory = history;
    const retryChanged = accountingRetry !== lastTableRetry; lastTableRetry = accountingRetry;
    const scopeChanged = !sameScope(sessionIds, lastTableScope);
    const dataChanged = retryChanged || historyChanged || scopeChanged || sessionsStore.mutationLog.generation !== lastTableMutation;
    lastTableScope = new Set(sessionIds); lastTableMutation = sessionsStore.mutationLog.generation;
    const ratesChanged = $rates !== lastTableRates;
    lastTableRates = $rates;
    if (!tableNeeded || accountingPreparing) {
      rangeTotals = {}; tableAccountingReady = false; tableReady = false; tableRefreshing = false; summaryPricing = {};
      tableError = null; categoryError = null;
      lastTableRange = null;
      tableCache.invalidate();
      tableJobGeneration += 1;
      tableEpoch += 1;
      if (rangeFetchTimer !== null) { clearTimeout(rangeFetchTimer); rangeFetchTimer = null; }
      pendingTableRefresh = null;
      return;
    }
    const key = `${from}|${to}`;
    const rangeChanged = key !== lastTableRange;
    if (!rangeChanged && !ratesChanged && !dataChanged) return;
    const generation = ++tableJobGeneration;
    const delay = rangeChanged || ratesChanged ? 0 : 250;
    if (rangeChanged) {
      rangeTotals = {};
    }
    if (rangeChanged || scopeChanged || ratesChanged || historyChanged || retryChanged) {
      tableReady = false;
      tableCache.invalidate();
      tableEpoch += 1;
    }
    if (rangeChanged || scopeChanged || historyChanged || retryChanged) {
      tableAccountingReady = false; tableReady = false; tableRefreshing = false;
      rangeTotals = {}; summaryPricing = {}; tableError = null; categoryError = null;
    } else if (dataChanged || ratesChanged) {
      tableRefreshing = true;
    }
    lastTableRange = key;
    const requestEpoch = tableEpoch;
    pendingTableRefresh = () => runTableRefresh(generation, requestEpoch, from, to, sessionIds);
    if (rangeChanged || scopeChanged || ratesChanged || historyChanged || retryChanged) {
      if (rangeFetchTimer !== null) clearTimeout(rangeFetchTimer);
      rangeFetchTimer = null;
    }
    // Keep the first live-update deadline: a sliding debounce can postpone
    // every attempt indefinitely while a harness streams. The queued job
    // takes the latest scope. A proven same-scope success remains usable as
    // an explicitly previous snapshot while newer mutations await a proof.
    if (rangeFetchTimer === null) rangeFetchTimer = setTimeout(enqueueTableRefresh, delay);
  });

  // Per-session display values: tokens AND costs, both scoped to the date
  // filter when one is active so the row numbers add up to the totals row.
  // Export and the model comparison consume this exact projection too.
  const sessionDisplayMap = $derived(
    projectSessions(filtered, $rates, tableReady ? rangeTotals : withoutPricing(rangeTotals), dateScoped, summaryPricing, tableReady, tableAccountingReady),
  );

  /** The money-column value for a session (Est.$ on Codex, Cost elsewhere). */
  function costOf(id: string): number {
    if (!allUsdAvailable) return 0;
    const d = sessionDisplayMap.get(id);
    if (!d) return 0;
    return d.displayCost;
  }

  /// The grid's label for a session's project (#41): the backend-owned
  /// `project_label`, with any local alias/merge applied through
  /// `projectStore`. Falls back to the session's own auto-computed label
  /// only until that resolve completes.
  function repositoryDisplay(session: TrackedSession): string {
    return projectStore.forSession(session)?.label ?? session.project_label ?? '';
  }

  /// Splits a `repository_root` label at its first `/` so the repository
  /// name segment can be highlighted distinctly from the relative path
  /// beneath it, the way the grid has always rendered a repository hit.
  function splitRepositoryLabel(label: string): { name: string; rest: string } | null {
    if (!label) return null;
    const slash = label.indexOf('/');
    return slash === -1 ? { name: label, rest: '' } : { name: label.slice(0, slash), rest: label.slice(slash + 1) };
  }

  // Wall-clock span of the run. Subagents are typically short-lived under a
  // parent that stays open for days, so this is the column that separates them.
  function durationMs(session: TrackedSession): number {
    return Math.max(0, session.lastEventMs - session.startedMs);
  }

  function formatDuration(ms: number): string {
    if (ms < 1000) return '—';
    const seconds = Math.floor(ms / 1000);
    if (seconds < 60) return `${seconds}s`;
    const minutes = Math.floor(seconds / 60);
    if (minutes < 60) return `${minutes}m ${seconds % 60}s`;
    const hours = Math.floor(minutes / 60);
    if (hours < 24) return `${hours}h ${minutes % 60}m`;
    return `${Math.floor(hours / 24)}d ${hours % 24}h`;
  }

  /// The agent identity of a subagent run: nickname when the harness recorded
  /// one, else the agent path's last segment. Empty for main threads.
  function agentLabel(session: TrackedSession): string {
    if (session.agent_nickname) return session.agent_nickname;
    if (!session.agent_path) return '';
    const segments = session.agent_path.split(/[\\/]/).filter(Boolean);
    return segments.at(-1) ?? session.agent_path;
  }

  function parentLabel(session: TrackedSession): string {
    const parentId = parentStorageId(session);
    if (!parentId) return '';
    const parent = sessionsStore.map.get(parentId);
    return parent ? sessionName(parent) : '';
  }

  function compareSession(a: TrackedSession, b: TrackedSession): number {
    if (sortKey === null) {
      // Default: start time desc — matches the day-grouped presentation.
      return b.startedMs - a.startedMs;
    }
    let cmp = 0;
    switch (sortKey) {
      case 'name':
        cmp = sessionName(a).localeCompare(sessionName(b));
        break;
      case 'started':
        cmp = a.startedMs - b.startedMs;
        break;
      case 'repository':
        cmp = repositoryDisplay(a).localeCompare(repositoryDisplay(b));
        break;
      case 'model':
        cmp = (a.model ?? '').localeCompare(b.model ?? '');
        break;
      case 'duration':
        cmp = durationMs(a) - durationMs(b);
        break;
      case 'agent':
        cmp = agentLabel(a).localeCompare(agentLabel(b));
        break;
      case 'parent':
        cmp = parentLabel(a).localeCompare(parentLabel(b));
        break;
      case 'turns':
        cmp = a.total_turns - b.total_turns;
        break;
      case 'tools':
        cmp = (a.tool_metrics?.calls ?? 0) - (b.tool_metrics?.calls ?? 0);
        break;
      case 'input': {
        const at = sessionDisplayMap.get(a.storage_id)?.tokens ?? unavailableTokens();
        const bt = sessionDisplayMap.get(b.storage_id)?.tokens ?? unavailableTokens();
        cmp = at.input_tokens - bt.input_tokens;
        break;
      }
      case 'cached': {
        const at = sessionDisplayMap.get(a.storage_id)?.tokens ?? unavailableTokens();
        const bt = sessionDisplayMap.get(b.storage_id)?.tokens ?? unavailableTokens();
        cmp = at.cached_input_tokens - bt.cached_input_tokens;
        break;
      }
      case 'output': {
        const at = sessionDisplayMap.get(a.storage_id)?.tokens ?? unavailableTokens();
        const bt = sessionDisplayMap.get(b.storage_id)?.tokens ?? unavailableTokens();
        cmp = at.output_tokens - bt.output_tokens;
        break;
      }
      case 'total': {
        const at = sessionDisplayMap.get(a.storage_id)?.tokens ?? unavailableTokens();
        const bt = sessionDisplayMap.get(b.storage_id)?.tokens ?? unavailableTokens();
        cmp = at.total_tokens - bt.total_tokens;
        break;
      }
      case 'cost':
        cmp = (Number.isFinite(costOf(a.storage_id)) ? costOf(a.storage_id) : -Infinity) - (Number.isFinite(costOf(b.storage_id)) ? costOf(b.storage_id) : -Infinity);
        if (Number.isNaN(cmp)) cmp = 0;
        break;
    }
    return sortDir === 'asc' ? cmp : -cmp;
  }

  // Collapsed parents hide their nested subagent rows.
  let collapsedParents = $state<ReadonlySet<string>>(new Set());
  function toggleCollapsed(id: string) {
    const next = new Set(collapsedParents);
    if (next.has(id)) next.delete(id);
    else next.add(id);
    collapsedParents = next;
  }

  // Tree mode keeps subagents tucked under their parent, which means a column
  // sort can only rank parents (and each parent's children among themselves) —
  // a child never outranks its parent. Flat mode drops the nesting so a sort
  // ranks every thread against every other, which is the only way to ask
  // "which subagent runs cost the most" across sessions. Each row then anchors
  // to its own start time rather than inheriting its parent's day group.
  // Drilling into one parent is inherently a flat question ("which of these
  // runs cost the most"), so the scope implies the flattening.
  const flatMode = $derived(flattenSubagents || focusedParentId !== null);
  const projectAnchors = $derived.by(() => {
    const byId = new Map(filtered.map((session) => [session.storage_id, session]));
    const anchors = new Map<string, TrackedSession>();
    for (const session of filtered) {
      let anchor = session;
      const seen = new Set<string>();
      while (!projectStore.hasOverride(anchor.storage_id) && !seen.has(anchor.storage_id)) {
        seen.add(anchor.storage_id);
        const parentId = parentStorageId(anchor);
        const parent = parentId ? byId.get(parentId) : undefined;
        if (!parent || projectStore.hasOverride(parent.storage_id)) break;
        anchor = parent;
      }
      anchors.set(session.storage_id, anchor);
    }
    return anchors;
  });
  function projectGroupKey(session: TrackedSession): string {
    const anchor = projectAnchors.get(session.storage_id) ?? session;
    return projectStore.forSession(anchor)?.project_key ?? anchor.project_key ?? 'missing:';
  }
  function displayParentStorageId(session: TrackedSession): string | null {
    const parentId = parentStorageId(session);
    if (!groupByRepository || !parentId) return parentId;
    const parent = projectAnchors.get(parentId);
    // Project reassignment changes display grouping, never actual lineage.
    // A collapse in one project must not withhold rows in another project.
    return parent && projectGroupKey(session) !== projectGroupKey(parent) ? null : parentId;
  }
  const displayedWithAnchors = $derived(
    orderSessionsForDisplay([...filtered].sort(compareSession), {
      parentOf: displayParentStorageId,
      collapsed: collapsedParents,
      flat: flatMode,
      childrenChronological: sortKey === 'started' || sortKey === null,
    }),
  );

  const displayed = $derived(displayedWithAnchors.list);


  // Fan-out spawns siblings from one templated prompt, so their names are
  // identical for hundreds of characters and the grid shows N rows of the same
  // truncated text. Per parent, strip the shared prefix and number the runs in
  // start order so a row is identifiable without opening it.
  const siblingDisplay = $derived((() => {
    const out = new Map<string, { label: string; ordinal: number; total: number }>();
    const groups = new Map<string, TrackedSession[]>();
    for (const session of filtered) {
      if (!isSubagent(session)) continue;
      const parentId = parentStorageId(session);
      if (!parentId) continue;
      const arr = groups.get(parentId);
      if (arr) arr.push(session);
      else groups.set(parentId, [session]);
    }
    for (const siblings of groups.values()) {
      if (siblings.length < 2) continue;
      // Start order, so the ordinal reads as run order rather than sort order.
      const ordered = [...siblings].sort((a, b) => a.startedMs - b.startedMs);
      const labels = disambiguateSiblingNames(ordered.map((session) => sessionName(session)));
      ordered.forEach((session, index) => {
        out.set(session.storage_id, {
          label: labels[index],
          ordinal: index + 1,
          total: ordered.length,
        });
      });
    }
    return out;
  })());

  interface CombinedUsage {
    tokens: number;
    cost: number;
    /** True when this session or any in-view descendant ran a model with no
     *  published rate, so the summed cost is a floor rather than a total. */
    unpriced: boolean;
  }

  // Combined usage (session + all in-view descendant subagents) per row that
  // has in-view children. Primary cells stay per-thread; these feed the Σ lines.
  const combinedUsage = $derived((() => {
    const childrenOf = new Map<string, TrackedSession[]>();
    const ids = new Set(filtered.map((s) => s.storage_id));
    for (const s of filtered) {
      const parentId = parentStorageId(s);
      if (parentId && ids.has(parentId)) {
        const arr = childrenOf.get(parentId);
        if (arr) arr.push(s);
        else childrenOf.set(parentId, [s]);
      }
    }
    // `unpriced` propagates up the subtree: a parent whose descendant ran an
    // unpriced model cannot report a complete cost, and a Σ that silently
    // omits that usage reads as "these runs were cheap" rather than
    // "these runs were not measured".
    const memo = new Map<string, CombinedUsage>();
    const total = (session: TrackedSession): CombinedUsage => {
      const cached = memo.get(session.storage_id);
      if (cached !== undefined) return cached;
      const display = sessionDisplayMap.get(session.storage_id);
      const own = {
        tokens: display?.tokens.total_tokens ?? NaN,
        cost: costOf(session.storage_id),
        unpriced: (display?.unpricedModels.length ?? 0) > 0,
      };
      memo.set(session.storage_id, own); // pre-set guards against parent-id cycles
      let tokens = own.tokens;
      let cost = own.cost;
      let unpriced = own.unpriced;
      for (const childSession of childrenOf.get(session.storage_id) ?? []) {
        const child = total(childSession);
        tokens += child.tokens;
        cost += child.cost;
        unpriced = unpriced || child.unpriced;
      }
      const sum = { tokens, cost, unpriced };
      memo.set(session.storage_id, sum);
      return sum;
    };
    const out = new Map<string, CombinedUsage>();
    for (const s of filtered) {
      if ((childrenOf.get(s.storage_id)?.length ?? 0) > 0) out.set(s.storage_id, total(s));
    }
    return out;
  })());

  // ---------------------------------------------------------------------------
  // Day groups ("Today · Jul 19", "Yesterday…", "Earlier this week", months).
  // Only shown in the default (unsorted) order.
  // ---------------------------------------------------------------------------
  const dayBoundaries = $derived((() => {
    const now = new Date();
    const today = new Date(now.getFullYear(), now.getMonth(), now.getDate(), 0, 0, 0, 0);
    const yesterday = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1, 0, 0, 0, 0);
    const weekAgo = new Date(now.getFullYear(), now.getMonth(), now.getDate() - 6, 0, 0, 0, 0);
    return {
      today: today.getTime(),
      yesterday: yesterday.getTime(),
      weekAgo: weekAgo.getTime(),
    };
  })());

  function fmtMonthDay(ms: number): string {
    const d = new Date(ms);
    return `${MONTHS[d.getMonth()]} ${d.getDate()}`;
  }

  function groupLabelFor(startedMs: number): string {
    const b = dayBoundaries;
    if (startedMs >= b.today) return `Today · ${fmtMonthDay(b.today)}`;
    if (startedMs >= b.yesterday) return `Yesterday · ${fmtMonthDay(b.yesterday)}`;
    if (startedMs >= b.weekAgo) return 'Earlier this week';
    const d = new Date(startedMs);
    return `${MONTHS[d.getMonth()]} ${d.getFullYear()}`;
  }

  /// Groups by project identity (#41). The backend already resolved and
  /// persisted `project_key`/`project_label` from the working directory
  /// (Git repository root, workspace marker, or normalized path) — grouping
  /// here only joins that key through `projectStore` for any local
  /// alias/merge; it never recomputes identity from `working_directory`
  /// itself, so this can never disagree with the grid's sort/filter/label.
  function groupSessionsByRepository(sessions: TrackedSession[]): { label: string; sessions: TrackedSession[] }[] {
    const groups = new Map<string, { label: string; sessions: TrackedSession[] }>();
    for (const session of sessions) {
      const anchor = projectAnchors.get(session.storage_id) ?? session;
      const info = projectStore.forSession(anchor);
      const key = info?.project_key ?? anchor.project_key ?? 'missing:';
      const label = info?.label ?? anchor.project_label ?? 'No working directory recorded';
      const group = groups.get(key);
      if (group) group.sessions.push(session);
      else groups.set(key, { label, sessions: [session] });
    }
    return [...groups.values()];
  }

  const groups = $derived((() => {
    if (groupByRepository) {
      return groupSessionsByRepository(displayed);
    }
    if (sortKey !== null) return [{ label: null as string | null, sessions: displayed }];
    const out: { label: string | null; sessions: TrackedSession[] }[] = [];
    for (const s of displayed) {
      const label = groupLabelFor(displayedWithAnchors.anchorMs.get(s.storage_id) ?? s.startedMs);
      const last = out[out.length - 1];
      if (last && last.label === label) last.sessions.push(s);
      else out.push({ label, sessions: [s] });
    }
    return out;
  })());

  // Flatten and virtualize the list locally. Rows have explicit heights so
  // thousands of sessions do not become thousands of live DOM nodes, while
  // group headings and keyboard-selectable session rows preserve their
  // existing behavior without another frontend dependency.
  type ListRow =
    | { kind: 'group'; key: string; label: string; height: number }
    | { kind: 'session'; key: string; session: TrackedSession; height: number };
  const GROUP_ROW_HEIGHT = 28;
  const SESSION_ROW_HEIGHT = 48;
  const LIST_HEADER_HEIGHT = 33;
  const LIST_OVERSCAN = 8;
  const listRows = $derived((() => {
    const rows: ListRow[] = [];
    for (const [groupIndex, group] of groups.entries()) {
      if (group.label) {
        rows.push({
          kind: 'group',
          key: `group:${groupIndex}:${group.label}`,
          label: group.label,
          height: GROUP_ROW_HEIGHT,
        });
      }
      for (const session of group.sessions) {
        rows.push({ kind: 'session', key: `session:${session.storage_id}`, session, height: SESSION_ROW_HEIGHT });
      }
    }
    return rows;
  })());
  const listOffsets = $derived((() => {
    const offsets = [0];
    for (const row of listRows) offsets.push(offsets[offsets.length - 1] + row.height);
    return offsets;
  })());
  let listViewport = $state<HTMLDivElement>();
  let listScrollTop = $state(0);
  let listViewportHeight = $state(600);

  function rowIndexAt(offsets: number[], position: number): number {
    let low = 0;
    let high = Math.max(0, offsets.length - 1);
    while (low < high) {
      const middle = Math.floor((low + high + 1) / 2);
      if (offsets[middle] <= position) low = middle;
      else high = middle - 1;
    }
    return Math.min(low, Math.max(0, offsets.length - 2));
  }

  const virtualList = $derived((() => {
    const offsets = listOffsets;
    const contentTop = Math.max(0, listScrollTop - LIST_HEADER_HEIGHT);
    const start = Math.max(0, rowIndexAt(offsets, contentTop) - LIST_OVERSCAN);
    const end = Math.min(
      listRows.length,
      rowIndexAt(offsets, contentTop + listViewportHeight) + LIST_OVERSCAN + 1,
    );
    return {
      rows: listRows.slice(start, end),
      top: offsets[start] ?? 0,
      bottom: Math.max(0, (offsets[offsets.length - 1] ?? 0) - (offsets[end] ?? 0)),
    };
  })());

  $effect(() => {
    if (!active) return;
    const started = performance.now();
    const rows = listRows.length;
    measureNextPaint('frontend.session_list_paint', started, { rows });
  });

  // Publishes what this list actually has in the DOM, so `App.svelte`'s
  // `session_batch_paint` can record it (issue #184). The virtualized slice
  // rather than `listRows.length`: the slice is the row work a paint does,
  // while `listRows` is how many rows the model holds — a 4,000-session
  // corpus renders a few dozen of them.
  //
  // Several `SessionsView`s stay mounted at once (one per provider tab) and
  // only the active one paints, so only the active one publishes. On
  // deactivation it withdraws its count, and the withdrawal is a no-op if
  // another instance has already published: effect order across components
  // is not guaranteed during a tab switch.
  $effect(() => {
    if (!active) {
      clearRenderedSessionRows(harness);
      return;
    }
    publishRenderedSessionRows(harness, virtualList.rows.length);
    return () => clearRenderedSessionRows(harness);
  });

  $effect(() => {
    if (!listViewport) return;
    const resize = new ResizeObserver(([entry]) => {
      if (entry.contentRect.height > 0) listViewportHeight = entry.contentRect.height;
    });
    resize.observe(listViewport);
    return () => resize.disconnect();
  });
  onMount(() => {
    // Fetch-once and shared across tabs; the store dedupes concurrent calls.
    void projectStore.load();
  });

  // Children per parent id → "N subagents" chips on parent rows.
  const childCounts = $derived((() => {
    const m = new Map<string, number>();
    for (const s of allSessions) {
      const parentId = parentStorageId(s);
      if (parentId) m.set(parentId, (m.get(parentId) ?? 0) + 1);
    }
    return m;
  })());

  const filteredTokenTotals = $derived(!tableAccountingReady ? unavailableTokens() : filtered.reduce((sum, s) => {
    const tokens = sessionDisplayMap.get(s.storage_id)?.tokens ?? unavailableTokens();
    addTotals(sum, tokens);
    return sum;
  }, zeroTotals()));
  const filteredTotal = $derived(filteredTokenTotals.total_tokens);

  // Money total for the pinned totals row (matches the column semantics).
  const costTotal = $derived(!tableAccountingReady ? NaN : filtered.reduce((sum, s) => sum + costOf(s.storage_id), 0));

  // ---------------------------------------------------------------------------
  // Analytics band: spend-by-day series + window totals for the delta pills.
  // Day buckets come from sessions_in_ranges (summaries carry no history);
  // Backend prices arrive with each batch; saved rate changes refetch them.
  // ---------------------------------------------------------------------------
  interface DayBucket {
    label: string;
    from: number;
    to: number;
    data: Record<string, RangeTotals>;
  }
  let analyticsBuckets = $state<DayBucket[]>([]);
  let analyticsPrev = $state<Record<string, RangeTotals> | null>(null);
  let analyticsCurrent = $state<Record<string, RangeTotals> | null>(null);
  let analyticsCurrentBounds = $state<{ from: string; to: string } | null>(null);
  let analyticsTimer: ReturnType<typeof setTimeout> | null = null;
  let analyticsJobGeneration = 0;

  // Issue #44: dimension totals summed from the same already-fetched
  // `analyticsCurrent` window — no separate IPC round trip. Availability is
  // "at least one provider actually in view supports this dimension",
  // consulted from the already-loaded provider registry rather than
  // guessed; a dimension with real availability but zero aggregated data
  // still renders as a real zero (empty section), never conflated with
  // "unavailable".
  const dimensionTotals = $derived(aggregateToolDimensions(analyticsCurrent));
  const activeHarnesses = $derived(new Set(filteredNoDate.map((session) => session.harness)));
  const dimensionAvailability = $derived({
    mcp_server: [...activeHarnesses].some((h) => providersStore.byId(h)?.mcp_dimension),
    shell_family: [...activeHarnesses].some((h) => providersStore.byId(h)?.shell_dimension),
    language: [...activeHarnesses].some((h) => providersStore.byId(h)?.language_dimension),
    context_source: [...activeHarnesses].some((h) => providersStore.byId(h)?.context_dimension),
  });
  // Bumped whenever the cache is invalidated (range change, tab switch); an
  // in-flight job from an older epoch discards its fetch instead of applying
  // stale-range data over the freshly cleared state.
  let analyticsEpoch = 0;
  let lastAnalyticsRates: RateCard | null = null;
  let analyticsQueue: Promise<void> = Promise.resolve();
  let analyticsQueued = false;
  let pendingAnalyticsRefresh: (() => Promise<void>) | null = null;
  const analyticsCache = new RangeDataCache();
  const analyticsMutations = new MutationAccumulator();

  function enqueueAnalyticsRefresh() {
    analyticsTimer = null;
    if (analyticsQueued) return;
    analyticsQueued = true;
    analyticsQueue = analyticsQueue.then(() => {
      analyticsQueued = false;
      const refresh = pendingAnalyticsRefresh;
      pendingAnalyticsRefresh = null;
      return refresh?.();
    }).catch(() => {});
  }

  const DAY_MS = 86_400_000;
  const MAX_CHART_BUCKETS = 14;

  // Earliest session start — the window floor for a "To"-only date filter.
  // Separate derived so windowBounds only tracks the session list in that case.
  const earliestStartMs = $derived((() => {
    let min = Infinity;
    for (const s of allSessions) {
      const t = new Date(s.started_at).getTime();
      if (t < min) min = t;
    }
    return min;
  })());

  // The chart window follows the date filter. With no bounds, it starts at
  // the earliest known session so "All time" means the same thing everywhere.
  // A "To"-only filter also reaches back to the earliest session.
  const windowBounds = $derived((() => {
    void pulseGen; // stay fresh as time advances
    const endMs = toUtc ? new Date(toUtc).getTime() : Date.now();
    let startMs: number;
    if (fromUtc) {
      startMs = new Date(fromUtc).getTime();
    } else {
      startMs = Number.isFinite(earliestStartMs) ? earliestStartMs : endMs - DAY_MS;
    }
    if (startMs >= endMs) startMs = endMs - DAY_MS;
    return { startMs, endMs };
  })());

  // Card labels echo the filter pill's wording for the same bounds.
  const windowLabel = $derived(rangeLabelFor(filters.dateFrom, filters.dateTo));
  const impactFrom = $derived(new Date(windowBounds.startMs).toISOString());
  // An open-ended window ends at `Date.now()`, which advances on every pulse
  // tick, so an unquantized bound restarted ToolImpact's fetches roughly every
  // two seconds. Quantize to the minute so the derived string stays equal
  // between minutes and the section refreshes at most once a minute; an
  // explicit "To" filter is passed through exactly, since flooring it would
  // silently drop the last seconds of the user's chosen range.
  const impactTo = $derived(
    new Date(toUtc ? windowBounds.endMs : Math.floor(windowBounds.endMs / 60_000) * 60_000).toISOString(),
  );

  let configEvents = $state<ExternalEvent[]>([]);
  let configEventsGeneration = 0;
  $effect(() => {
    const generation = ++configEventsGeneration;
    if (!usageNeeded) return;
    listExternalEvents()
      .then((events) => {
        if (active && generation === configEventsGeneration) {
          configEvents = events.filter((event) => event.source === 'config');
        }
      })
      .catch((error) => console.error('list_external_events failed:', error));
    return () => { if (generation === configEventsGeneration) configEventsGeneration += 1; };
  });
  onMount(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    onConfigEvent((event) => {
      if (!disposed) configEvents = [...configEvents.filter((item) => item.id !== event.id), event];
    }).then((dispose) => {
      if (disposed) dispose();
      else unlisten = dispose;
    }).catch((error) => console.error('config-event listener failed:', error));
    return () => {
      disposed = true;
      unlisten?.();
    };
  });

  // Mirrors lastTableRange: date-filter changes refresh immediately, only
  // store flushes are debounced. Keyed on the filter bounds, not windowBounds
  // — the default window's endMs is "now", which moves on every recompute.
  let lastAnalyticsRange: string | null = null;
  let lastAnalyticsWindow: { startMs: number; endMinute: number } | null = null;

  // Serialized so a drain/plan never races an unapplied fetch. The previous
  // window is only requested when a date filter is active — it feeds the
  // delta pills, which are hidden otherwise.
  async function runAnalyticsRefresh(
    generation: number,
    epoch: number,
    startMs: number,
    endMs: number,
    openEnded: boolean,
    sessionIds: string[],
    includePrev: boolean,
  ): Promise<void> {
    if (!viewAlive || epoch !== analyticsEpoch || generation !== analyticsJobGeneration) return;
    const mutation = sessionsStore.mutationLog.generation;
    const mutationChanged = () => mutation !== sessionsStore.mutationLog.generation;
    const scope = new Set(sessionIds);
    const history = historyStore.status;
    const rateCard = $rates;
    // An open window's end bound must be taken at job time: during sustained
    // streaming the pulse-driven windowBounds end freezes, and a delta fetch
    // with a stale end would permanently exclude the burst's newest events
    // from the cached rollups.
    const effectiveEnd = openEnded ? Date.now() : endMs;
    // Day-aligned buckets, coalesced so long ranges stay ≤14 chart points.
    const dayStart = (ms: number) => {
      const d = new Date(ms);
      return new Date(d.getFullYear(), d.getMonth(), d.getDate(), 0, 0, 0, 0).getTime();
    };
    const totalDays = Math.max(1, Math.ceil((effectiveEnd - dayStart(startMs)) / DAY_MS));
    const daysPerBucket = Math.max(1, Math.ceil(totalDays / MAX_CHART_BUCKETS));
    const bounds: { from: number; to: number }[] = [];
    const startDate = new Date(dayStart(startMs));
    let bucketDayOffset = 0;
    while (true) {
      const t = new Date(startDate.getFullYear(), startDate.getMonth(), startDate.getDate() + bucketDayOffset, 0, 0, 0, 0).getTime();
      if (t >= effectiveEnd) break;
      const nextT = new Date(startDate.getFullYear(), startDate.getMonth(), startDate.getDate() + bucketDayOffset + daysPerBucket, 0, 0, 0, 0).getTime();
      bounds.push({ from: Math.max(t, startMs), to: Math.min(nextT - 1, effectiveEnd) });
      bucketDayOffset += daysPerBucket;
    }
    const prevFrom = startMs - (effectiveEnd - startMs);
    const iso = (ms: number) => new Date(ms).toISOString();
    const requestedRanges = [
      { from: iso(startMs), to: iso(effectiveEnd) },
      ...(includePrev ? [{ from: iso(prevFrom), to: iso(startMs - 1) }] : []),
      ...bounds.map((b) => ({ from: iso(b.from), to: iso(b.to) })),
    ];
    // Layout signature only. The open-ended current bound advances with the
    // clock while unchanged sessions' cached rollups stay valid (rangeData.ts);
    // the previous window's from-bound is minute-quantized so an open-ended
    // date filter fully refreshes prev at most once a minute.
    const rangesKey = [
      'analytics', dayStart(startMs), daysPerBucket, bounds.length,
      includePrev ? Math.floor(prevFrom / 60_000) : 'noprev',
    ].join('|');
    const drained = analyticsMutations.drain();
    const plan = analyticsCache.plan({
      rangesKey,
      ids: sessionIds,
      changedIds: drained.changedIds,
      removedIds: drained.removedIds,
    });
    try {
      let results: Record<string, RangeTotals>[];
      if (plan.mode === 'full') {
        const fetched = await measureAsync(
          'frontend.analytics_range_fetch',
          () => sessionsInRanges(requestedRanges, sessionIds, sessionIds),
          { sessions: sessionIds.length, ranges: requestedRanges.length, fetched: sessionIds.length, mode: 'full' },
        );
        if (epoch !== analyticsEpoch) return;
        if (!sameScope(analyticsSessionIds, scope) || rateCard !== $rates || history !== historyStore.status) return;
        results = analyticsCache.applyFull(rangesKey, sessionIds, fetched);
      } else {
        const fetched = await measureAsync(
              'frontend.analytics_range_fetch',
              () => sessionsInRanges(requestedRanges, plan.mode === 'delta' ? plan.fetchIds : [], sessionIds),
              { sessions: sessionIds.length, ranges: requestedRanges.length, fetched: plan.mode === 'delta' ? plan.fetchIds.length : 0, mode: 'delta' },
            );
        if (epoch !== analyticsEpoch) return;
        if (!sameScope(analyticsSessionIds, scope) || rateCard !== $rates || history !== historyStore.status) return;
        results = analyticsCache.applyDelta(plan.mode === 'delta' ? plan.fetchIds : [], drained.removedIds, fetched);
      }
      analyticsCurrent = results[0];
      analyticsCurrentBounds = requestedRanges[0];
      analyticsReady = true; analyticsAccountingReady = true; analyticsError = null;
      analyticsRefreshing = mutationChanged();
      analyticsPrev = includePrev ? results[1] : null;
      const days = results.slice(includePrev ? 2 : 1);
      analyticsBuckets = days.map((data, i) => ({ label: fmtMonthDay(bounds[i].from), ...bounds[i], data }));
    } catch (e) {
      if (epoch !== analyticsEpoch) return;
      if (!sameScope(analyticsSessionIds, scope) || rateCard !== $rates || history !== historyStore.status) return;
      if (mutationChanged()) { analyticsCache.invalidate(); return; }
      analyticsCache.invalidate();
      analyticsReady = false; analyticsAccountingReady = false; analyticsCurrent = null; analyticsCurrentBounds = null; analyticsPrev = null; analyticsBuckets = [];
      analyticsRefreshing = false;
      analyticsError = accountingUnavailable(e);
      console.error('analytics sessions_in_ranges failed:', e);
    } finally {
      if (viewAlive && pendingAnalyticsRefresh && analyticsTimer !== null) {
        clearTimeout(analyticsTimer);
        analyticsTimer = setTimeout(enqueueAnalyticsRefresh, 0);
      }
    }
  }

  $effect(() => {
    if (!usageNeeded || accountingPreparing) {
      // Preserve the displayed snapshot and its scroll geometry while hidden.
      // Resume with a fresh query; mutations may have arrived while paused.
      if (accountingPreparing) {
        analyticsReady = false; analyticsAccountingReady = false; analyticsRefreshing = false;
        analyticsCurrent = null; analyticsCurrentBounds = null; analyticsPrev = null; analyticsBuckets = []; analyticsError = null;
        lastAnalyticsRange = null;
      }
      analyticsCache.invalidate();
      lastAnalyticsMutation = -1;
      analyticsJobGeneration += 1;
      analyticsEpoch += 1;
      if (analyticsTimer !== null) { clearTimeout(analyticsTimer); analyticsTimer = null; }
      pendingAnalyticsRefresh = null;
      return;
    }
    const { startMs, endMs } = windowBounds;
    const sessionIds = analyticsSessionIds;
    const includePrev = dateScoped;
    analyticsMutations.observe(sessionsStore.mutationLog);
    const history = historyStore.status;
    const historyChanged = history !== lastAnalyticsHistory; lastAnalyticsHistory = history;
    const retryChanged = accountingRetry !== lastAnalyticsRetry; lastAnalyticsRetry = accountingRetry;
    const scopeChanged = !sameScope(sessionIds, lastAnalyticsScope);
    const dataChanged = retryChanged || historyChanged || scopeChanged || sessionsStore.mutationLog.generation !== lastAnalyticsMutation;
    lastAnalyticsScope = new Set(sessionIds); lastAnalyticsMutation = sessionsStore.mutationLog.generation;
    const ratesChanged = $rates !== lastAnalyticsRates;
    lastAnalyticsRates = $rates;
    const key = `${fromUtc}|${toUtc}`;
    const openEnded = !toUtc;
    const endMinute = Math.floor(endMs / 60_000);
    const rangeChanged = key !== lastAnalyticsRange || startMs !== lastAnalyticsWindow?.startMs;
    const windowAdvanced = openEnded && endMinute !== lastAnalyticsWindow?.endMinute;
    lastAnalyticsWindow = { startMs, endMinute };
    if (!rangeChanged && !ratesChanged && !dataChanged && !windowAdvanced) return;
    const generation = ++analyticsJobGeneration;
    const delay = rangeChanged || ratesChanged ? 0 : 250;
    if (rangeChanged) {
      analyticsBuckets = [];
      analyticsPrev = null;
      analyticsCurrent = null; analyticsCurrentBounds = null;
    }
    if (rangeChanged || scopeChanged || ratesChanged || historyChanged || retryChanged) {
      analyticsReady = false;
      analyticsCache.invalidate();
      analyticsEpoch += 1;
    }
    if (rangeChanged || scopeChanged || historyChanged || retryChanged) {
      analyticsReady = false; analyticsAccountingReady = false; analyticsRefreshing = false;
      analyticsCurrent = null; analyticsCurrentBounds = null; analyticsPrev = null; analyticsBuckets = []; analyticsError = null;
    } else if (dataChanged || ratesChanged || windowAdvanced) {
      analyticsRefreshing = true;
    }
    lastAnalyticsRange = key;
    const requestEpoch = analyticsEpoch;
    pendingAnalyticsRefresh = () => runAnalyticsRefresh(generation, requestEpoch, startMs, endMs, openEnded, sessionIds, includePrev);
    if (rangeChanged || scopeChanged || ratesChanged || historyChanged || retryChanged) {
      if (analyticsTimer !== null) clearTimeout(analyticsTimer);
      analyticsTimer = null;
    }
    if (analyticsTimer === null) analyticsTimer = setTimeout(enqueueAnalyticsRefresh, delay);
  });

  /** Price one range-rollup map for the sessions currently in view. Uses the
   *  non-date-filtered set: the rollup itself scopes usage to its window, and
   *  the previous window's sessions may not intersect the current date range. */
  // Pricing is linear per bucket, so a range's cost equals the sum of its
  // sessions' costs. Priced values are cached by RangeTotals object identity:
  // delta merges reuse unchanged sessions' RangeTotals objects, so their
  // prices survive a merge and every recompute — keystrokes, store flushes —
  // just sums numbers.
  type RangePrice = {
    cost: number;
    tokens: number;
    codexCredits: number;
    codexApiUsd: number;
    claudeUsd: number;
    codexApiFallbackModels: string[];
    codexApiUnpricedModels: string[];
    fallbackModels: string[];
    unpricedModels: string[];
  };
  type RangeSessionPrice = {
    tokens: number;
    planCost: number;
    planFallbackModels: string[];
    planUnpricedModels: string[];
    apiCost: number | null;
    apiFallbackModels: string[];
    apiUnpricedModels: string[];
  };
  const rangePriceCache = new WeakMap<RangeTotals, {
    rates: unknown;
    value: RangeSessionPrice;
  }>();

  function priceRangeSession(
    data: Record<string, RangeTotals>,
    session: TrackedSession,
    rateCard: RateCard,
  ): RangeSessionPrice | null {
    const totals = data[session.storage_id];
    if (!totals || totals.tokens.total_tokens === 0) return null;
    const cached = rangePriceCache.get(totals);
    if (analyticsReady && cached && cached.rates === rateCard) return cached.value;
    const { plan, api } = primarySurfaces(analyticsReady ? totals.pricing : undefined);
    const value: RangeSessionPrice = {
      tokens: totals.tokens.total_tokens,
      planCost: plan?.total ?? Number.NaN,
      planFallbackModels: plan?.missing_models ?? [],
      planUnpricedModels: plan?.unpriced_models ?? [],
      apiCost: api?.total ?? null,
      apiFallbackModels: api?.missing_models ?? [],
      apiUnpricedModels: api?.unpriced_models ?? [],
    };
    if (analyticsReady) rangePriceCache.set(totals, { rates: rateCard, value });
    return value;
  }

  function priceRange(data: Record<string, RangeTotals> | null): RangePrice {
    const r = $rates;
    const out: RangePrice = {
      cost: 0,
      tokens: 0,
      codexCredits: 0,
      codexApiUsd: 0,
      claudeUsd: 0,
      codexApiFallbackModels: [],
      codexApiUnpricedModels: [],
      fallbackModels: [],
      unpricedModels: [],
    };
    if (!data || !r || !analyticsReady) {
      out.tokens = analyticsAccountingReady && data ? filteredNoDate.reduce((sum, session) => sum + (data[session.storage_id]?.tokens.total_tokens ?? 0), 0) : NaN;
      out.cost = out.codexCredits = out.codexApiUsd = out.claudeUsd = Number.NaN;
      return out;
    }
    for (const s of filteredNoDate) {
      const priced = priceRangeSession(data, s, r);
      if (!priced) continue;
      out.tokens += priced.tokens;
      if (s.harness === 'codex') {
        out.codexCredits += priced.planCost;
        out.codexApiUsd += priced.apiCost ?? Number.NaN;
        out.codexApiFallbackModels.push(...priced.apiFallbackModels);
        out.codexApiUnpricedModels.push(...priced.apiUnpricedModels);
        out.fallbackModels.push(...(harness === 'codex' && !showApiCost ? priced.planFallbackModels : priced.apiFallbackModels));
        out.unpricedModels.push(...(harness === 'codex' && !showApiCost ? priced.planUnpricedModels : priced.apiUnpricedModels));
      } else {
        out.claudeUsd += priced.planCost;
        out.fallbackModels.push(...priced.planFallbackModels);
        out.unpricedModels.push(...priced.planUnpricedModels);
      }
    }
    out.cost = harness === 'codex'
      ? (showApiCost ? out.codexApiUsd : out.codexCredits)
      : harness !== 'all'
        ? out.claudeUsd
        : allUsdAvailable
          ? out.codexApiUsd + out.claudeUsd
          : 0;
    out.codexApiFallbackModels = [...new Set(out.codexApiFallbackModels)].sort();
    out.codexApiUnpricedModels = [...new Set(out.codexApiUnpricedModels)].sort();
    out.fallbackModels = [...new Set(out.fallbackModels)].sort();
    out.unpricedModels = [...new Set(out.unpricedModels)].sort();
    return out;
  }

  const spendSeries = $derived(analyticsBuckets.map((b) => {
    const value = priceRange(b.data);
    return { label: b.label, from: b.from, to: b.to, ...value,
      cost: (harness === 'all' && !allUsdAvailable) || costIsUnmeasured(value.unpricedModels, value.cost) ? Number.NaN : value.cost };
  }));
  const windowTotals = $derived(priceRange(analyticsCurrent));
  const prevTotals = $derived(priceRange(analyticsPrev));

  // ---------------------------------------------------------------------------
  // Window-scoped stats for the rest of the analytics band. Every card reads
  // from the same rollup map as the spend card and the same non-date filters,
  // so the band tells one consistent story.
  // ---------------------------------------------------------------------------
  // Rollup objects are recreated per fetch but reused across the store
  // flushes in between; caching their priced totals by identity keeps this
  // derived cheap when only the session list changed.
  const windowStats = $derived((() => {
    const r = $rates;
    const data = analyticsCurrent;
    const out = {
      sessionCount: 0,
      byModel: [] as ReturnType<typeof aggregateModelMetrics>,
      credits: { billedTotal: 0, unlimitedCount: 0, fallbackModels: [] as string[], unpricedModels: [] as string[] },
      subagents: { count: 0, cost: 0 },
      allUnlimited: false,
    };
    if (!data || !r || !analyticsAccountingReady) return out;
    for (const s of filteredNoDate) {
      const rt = data[s.storage_id];
      if (!rt || rt.tokens.total_tokens === 0) continue;
      const priced = priceRangeSession(data, s, r);
      if (!priced) continue;
      out.sessionCount++;
      if (s.harness === 'codex') {
        if (s.credits_unlimited === true && !rt.pricing?.current) out.credits.unlimitedCount++;
        else {
          out.credits.billedTotal += priced.planCost;
          out.credits.fallbackModels.push(...priced.planFallbackModels);
          out.credits.unpricedModels.push(...priced.planUnpricedModels);
        }
      }
      if (isSubagent(s)) {
        out.subagents.count++;
        if (allUsdAvailable) {
          out.subagents.cost += s.harness === 'codex' && priced.apiCost !== null
            ? priced.apiCost
            : priced.planCost;
        }
      }
    }
    out.credits.fallbackModels = [...new Set(out.credits.fallbackModels)].sort();
    out.credits.unpricedModels = [...new Set(out.credits.unpricedModels)].sort();
    out.byModel = allUsdAvailable && analyticsReady ? aggregateModelMetrics(filteredNoDate, data, r) : [];
    const codexCount = filteredNoDate.filter((session) => data[session.storage_id]?.tokens.total_tokens && session.harness === 'codex').length;
    out.allUnlimited = codexCount > 0 && out.credits.unlimitedCount === codexCount;
    return out;
  })());

  const findingSessions = $derived(
    filteredNoDate
      .map((session) => ({
        session,
        summary: dateScoped
          ? optimizationSummaryOrCount(
              analyticsCurrent?.[session.storage_id]?.optimization_summary,
              analyticsCurrent?.[session.storage_id]?.optimization_findings_count ?? 0,
            )
          : optimizationSummaryOrCount(
              session.optimization_summary,
              session.optimization_findings_count ?? 0,
            ),
      }))
      .filter((item) => item.summary.findings > 0)
      .sort((a, b) =>
        b.summary.warnings - a.summary.warnings
          || b.summary.likely_avoidable_calls - a.summary.likely_avoidable_calls
          || b.summary.findings - a.summary.findings,
      ),
  );
  const findingRollup = $derived((() => {
    const out = { findings: 0, warnings: 0, likelyAvoidableCalls: 0, byRule: {} as Record<string, number> };
    for (const item of findingSessions) {
      out.findings += item.summary.findings;
      out.warnings += item.summary.warnings;
      out.likelyAvoidableCalls += item.summary.likely_avoidable_calls;
      for (const [rule, count] of Object.entries(item.summary.by_rule)) {
        out.byRule[rule] = (out.byRule[rule] ?? 0) + count;
      }
    }
    return out;
  })());
  const findingRuleRows = $derived(
    Object.entries(findingRollup.byRule)
      .map(([rule, count]) => ({ rule, count, title: findingRuleTitle(rule) }))
      .sort((a, b) => b.count - a.count || a.title.localeCompare(b.title)),
  );

  function deltaPct(cur: number, prev: number): number | null {
    if (prev <= 0) return null;
    const pct = Math.round(((cur - prev) / prev) * 100);
    // A near-empty previous window produces junk percentages — not worth a pill.
    return Math.abs(pct) > 500 ? null : pct;
  }
  const costDelta = $derived(dateScoped && Number.isFinite(windowTotals.cost) && Number.isFinite(prevTotals.cost) ? deltaPct(windowTotals.cost, prevTotals.cost) : null);
  const tokensDelta = $derived(dateScoped ? deltaPct(windowTotals.tokens, prevTotals.tokens) : null);

  // Area-chart geometry (viewBox 0 0 700 72, preserveAspectRatio none).
  const chart = $derived((() => {
    const vals = spendSeries.every((p) => Number.isFinite(p.cost)) ? spendSeries.map((p) => p.cost) : [];
    const max = vals.reduce((m, v) => Math.max(m, v), 0);
    const n = vals.length;
    if (n === 0) return { line: '', area: '', endX: 700, endY: 66 };
    const x = (i: number) => (n === 1 ? 700 : (i * 700) / (n - 1));
    const y = (v: number) => (max > 0 ? 66 - (v / max) * 56 : 66);
    const pts = vals.map((v, i) => `${x(i).toFixed(1)},${y(v).toFixed(1)}`);
    return {
      line: pts.join(' '),
      area: `${pts.join(' ')} 700,72 0,72`,
      endX: x(n - 1),
      endY: y(vals[n - 1]),
    };
  })());

  // Thin out x-axis labels for long ranges.
  const chartLabels = $derived((() => {
    const n = spendSeries.length;
    if (n === 0) return [];
    const step = Math.max(1, Math.ceil(n / 7));
    return spendSeries.filter((_, i) => i % step === 0).map((p) => p.label);
  })());

  const chartConfigMarkers = $derived((() => {
    const { startMs, endMs } = windowBounds;
    const span = Math.max(1, endMs - startMs);
    return configEvents
      .filter((event) => {
        const timestamp = new Date(event.timestamp).getTime();
        const eventHarness = event.metadata.harness;
        return timestamp >= startMs && timestamp <= endMs && (harness === 'all' || eventHarness === harness);
      })
      .slice(-50)
      .map((event) => ({
        event,
        x: ((new Date(event.timestamp).getTime() - startMs) / span) * 700,
      }));
  })());

  // Cost by model — aggregated from the same window as the spend card.
  let showAllCostModels = $state(false);
  const modelSpendListId = $derived(`model-spend-list-${harness}`);
  const costByModel = $derived((() => {
    const sorted = windowStats.byModel;
    const max = sorted[0]?.cost ?? 0;
    const rows = (showAllCostModels ? sorted : sorted.slice(0, 4)).map((m) => ({
      model: `${harness === 'all' ? `${providersStore.displayName(m.harness)} · ` : ''}${m.model}`,
      cost: m.cost,
      pct: Number.isFinite(m.cost) && max > 0 ? Math.max(2, Math.round((m.cost / max) * 100)) : 0,
    }));
    return { rows, hidden: Math.max(0, sorted.length - 4) };
  })());

  // Money formatting for analytics: USD gets the $ prefix, plan credits get
  // a plain number (the card labels carry the unit).
  const moneyIsUsd = $derived(
    harness === 'all' || showApiCost || ($rates ? /^[A-Z]{3}$/.test(harnessCurrency($rates, harness)) : false),
  );
  function fmtMoney(n: number): string {
    if (!Number.isFinite(n)) return 'unavailable';
    return moneyIsUsd ? fmtUsd(n) : fmtAmount(n);
  }

  // Both Codex cards retain their own surface's provenance, including in All.
  function estimateSummary(total: number, fallback: string[], unpriced: string[], usd: boolean, available = analyticsReady) {
    return {
      value: !available || !Number.isFinite(total) || costIsUnmeasured(unpriced, total) ? 'Unavailable' : usd ? fmtUsd(total) : fmtAmount(total),
      note: [unpriced.length ? `${unpriced.length} unpriced model${unpriced.length === 1 ? '' : 's'} excluded` : '', fallback.length ? `${fallback.length} fallback rate${fallback.length === 1 ? '' : 's'} used` : ''].filter(Boolean).join(' · '),
      title: [...unpriced, ...fallback].join(', '),
    };
  }
  const purchasedCreditSummary = $derived(estimateSummary(windowStats.credits.billedTotal, windowStats.credits.fallbackModels, windowStats.credits.unpricedModels, false));
  const codexApiSummary = $derived(estimateSummary(windowTotals.codexApiUsd, windowTotals.codexApiFallbackModels, windowTotals.codexApiUnpricedModels, true, analyticsReady && allUsdAvailable));

  const spendCardLabel = $derived(
    harness === 'all'
      ? `Combined API estimate · ${windowLabel}`
      : harness === 'codex'
      ? (showApiCost ? `API base estimate · ${windowLabel}` : `Purchased-credit estimate · ${windowLabel}`)
      : `Est. spend · ${windowLabel}`,
  );
  const spendCardNote = $derived((() => {
    if (harness === 'all' && !allUsdAvailable) return 'unavailable · configure USD rates';
    const parts = [
      windowTotals.unpricedModels.length > 0
        ? `${windowTotals.unpricedModels.length} unpriced model${windowTotals.unpricedModels.length === 1 ? '' : 's'} excluded`
        : '',
      windowTotals.fallbackModels.length > 0
        ? `${windowTotals.fallbackModels.length} fallback rate${windowTotals.fallbackModels.length === 1 ? '' : 's'} used`
        : '',
    ].filter(Boolean);
    if (parts.length > 0) return `estimate · ${parts.join(' · ')}`;
    if (harness === 'all') return 'Combined provider API estimates · USD';
    if (harness === 'codex') {
      return windowStats.allUnlimited
        ? 'à la carte · all sessions unlimited'
        : showApiCost ? 'current API base rate reference' : 'current purchased-credit reference';
    }
    return `${providersStore.displayName(harness)} API rates · USD`;
  })());
  const spendCardNoteTitle = $derived([
    windowTotals.fallbackModels.length > 0
      ? `Fallback rate used for: ${windowTotals.fallbackModels.join(', ')}`
      : '',
    windowTotals.unpricedModels.length > 0
      ? `Excluded because the model, service tier, or pricing period has no supported rate: ${windowTotals.unpricedModels.join(', ')}`
      : '',
    windowTotals.unpricedModels.includes('codex-auto-review')
      ? 'codex-auto-review is an opaque safety-review identifier with no published API-model price. Its token usage remains included.'
      : '',
    ($rates?.pricing_catalog.rate_periods.length ?? 0) > 0
      ? 'Aggregate estimates use base-rate references. Open a session for dated and request-size pricing when recorded evidence supports it.'
      : '',
  ].filter(Boolean).join('\n'));
  const haikuPricingNote = $derived(moneyIsUsd && windowStats.byModel.some(row => row.model === 'claude-haiku-5-5')
    ? 'Haiku 5.5 uses a base-rate reference for requests up to 100k tokens. Larger requests cost 5×; open session details for request-size pricing.'
    : '');

  const modelComparison = $derived(windowStats.byModel);
  let modelComparisonOpen = $state(false);
  const modelComparisonCostTotal = $derived(
    modelComparison.reduce((total, metric) => total + metric.cost, 0),
  );
  const categoryRows = $derived((() => {
    const rateCard = $rates;
    const grouped = new Map<string, {
      harness: Harness;
      category: string;
      turns: number;
      tokens: ReturnType<typeof zeroTotals>;
      calls: number;
      cost: number;
      currency: string;
    }>();
    if (!rateCard || !tableAccountingReady || categoryError) return [];
    for (const session of filtered) {
      for (const [category, metric] of Object.entries(summaryPricing[session.storage_id]?.category_totals ?? {})) {
        if (!metric) continue;
        const key = `${session.harness}:${category}`;
        let row = grouped.get(key);
        if (!row) {
          row = {
            harness: session.harness,
            category,
            turns: 0,
            tokens: zeroTotals(),
            calls: 0,
            cost: 0,
            currency: session.harness === 'codex' && Object.keys(rateCard.api_models ?? {}).length > 0
              ? 'USD'
              : harnessCurrency(rateCard, session.harness),
          };
          grouped.set(key, row);
        }
        row.turns += metric.turns;
        row.calls += metric.tool_calls;
        addTotals(row.tokens, metric.tokens);
        const pricing = tableReady ? summaryPricing[session.storage_id]?.categories[category] : undefined;
        const priced = session.harness === 'codex' && Object.keys(rateCard.api_models ?? {}).length > 0
          ? pricing?.api : pricing?.plan;
        row.cost += priced?.total ?? Number.NaN;
      }
    }
    return [...grouped.values()].sort((a, b) => b.tokens.total_tokens - a.tokens.total_tokens);
  })());

  let exportBusy = $state(false);
  let exportError = $state<string | null>(null);
  let includeWorkingDirectory = $state(false);
  let speedOpen = $state(false);

  function invalidateExportAccounting(reason: unknown): void {
    const code = String(reason);
    if (!code.includes('accounting_identity_') && !code.includes('accounting_export_changed')) return;
    tableEpoch++; analyticsEpoch++;
    tableCache.invalidate(); analyticsCache.invalidate();
    tableAccountingReady = false; tableReady = false; analyticsAccountingReady = false; analyticsReady = false;
    tableRefreshing = false; analyticsRefreshing = false;
    rangeTotals = {}; summaryPricing = {}; analyticsCurrent = null; analyticsCurrentBounds = null; analyticsPrev = null; analyticsBuckets = [];
    tableError = accountingUnavailable(reason);
    accountingRetry++;
  }

  async function prepareExport(exportSessions: TrackedSession[], format: SessionExportFormat, includePaths: boolean) {
    const rateCard = $rates;
    const from = fromUtc; const to = toUtc;
    const mutation = sessionsStore.mutationLog.generation;
    const prepared = await prepareSessionSummaryExport({ session_ids: exportSessions.map(session => session.storage_id),
      from, to, format, include_working_directory: includePaths });
    if (!viewAlive || !active || from !== fromUtc || to !== toUtc || mutation !== sessionsStore.mutationLog.generation ||
      exportSessions.some(session => sessionsStore.map.get(session.storage_id) !== session)) {
      throw new Error('Sessions changed during export. Please retry.');
    }
    if (!rateCard || rateCard !== $rates) throw new Error('Rates changed during export. Please retry.');
    return prepared;
  }

  async function exportView(format: 'csv' | 'json') {
    exportBusy = true; exportError = null;
    try {
      const prepared = await prepareExport(filtered, format, includeWorkingDirectory);
      await publishSessionSummaryExport(prepared, `odometer-${harness}-${new Date().toISOString().slice(0, 10)}.${format}`);
    } catch (error) { exportError = String(error); invalidateExportAccounting(error); }
    finally { exportBusy = false; }
  }

  interface SessionContextMenuState {
    sessionId: string;
    sessionName: string;
    x: number;
    y: number;
    descendantCount: number;
    includeDescendants: boolean;
  }

  let sessionContextMenu = $state<SessionContextMenuState | null>(null);
  let executionBoardInitialId = $state<string | null>(null);
  $effect(() => { if (!active) executionBoardInitialId = null; });
  let sessionExportBusy = $state(false);
  let sessionExportError = $state<string | null>(null);

  function openSessionContextMenu(session: TrackedSession, x: number, y: number) {
    const descendantCount = Math.max(
      0,
      collectSessionExportTree(allSessions, session.storage_id, true).length - 1,
    );
    sessionExportError = null;
    sessionContextMenu = {
      sessionId: session.storage_id,
      sessionName: sessionName(session),
      x: Math.max(8, Math.min(x, window.innerWidth - 248)),
      y: Math.max(8, Math.min(y, window.innerHeight - 220)),
      descendantCount,
      includeDescendants: false,
    };
  }

  function openSessionContextMenuFromPointer(event: MouseEvent, session: TrackedSession) {
    event.preventDefault();
    openSessionContextMenu(session, event.clientX, event.clientY);
  }

  function handleSessionRowKeydown(event: KeyboardEvent, session: TrackedSession) {
    if (event.key === 'ContextMenu' || (event.shiftKey && event.key === 'F10')) {
      event.preventDefault();
      const rect = event.currentTarget instanceof HTMLElement
        ? event.currentTarget.getBoundingClientRect()
        : { left: 8, top: 8 };
      openSessionContextMenu(session, rect.left + 16, rect.top + 16);
    } else if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault();
      selectSession(session.storage_id);
    }
  }

  function setSessionExportDescendants(includeDescendants: boolean) {
    if (sessionContextMenu) sessionContextMenu = { ...sessionContextMenu, includeDescendants };
  }

  async function exportSession(format: SessionExportFormat) {
    const menu = sessionContextMenu;
    if (!menu || sessionExportBusy) return;
    const exportSessions = collectSessionExportTree(
      allSessions,
      menu.sessionId,
      menu.includeDescendants,
    );
    if (exportSessions.length === 0) {
      sessionExportError = 'This session is no longer available.';
      return;
    }

    sessionExportBusy = true;
    sessionExportError = null;
    try {
      const prepared = await prepareExport(exportSessions, format, false);
      const descendantCount = exportSessions.length - 1;
      const written = await publishSessionSummaryExport(prepared,
        sessionExportFileName(exportSessions[0].harness, menu.sessionId, descendantCount, format));
      if (!written) return;
      sessionContextMenu = null;
    } catch (error) {
      sessionExportError = String(error); invalidateExportAccounting(error);
    } finally {
      sessionExportBusy = false;
    }
  }

  // ---------------------------------------------------------------------------
  // Selection + detail pane. The table only holds summaries, so the full
  // session (turns, token history) is fetched on select and refreshed when
  // the session's summary is upserted by a live event. The first fetch for a
  // session is immediate; refreshes are debounced so a busy live session
  // doesn't re-serialize its full history several times a second.
  // ---------------------------------------------------------------------------
  let selectedSessionId = $state<string | null>(null);
  let comparisonTurn = $state<{ sessionId: string; turnId: string } | null>(null);
  let selectedSession = $state<Session | null>(null);
  let selectedDetailState = $state<'empty' | 'loading' | 'updating' | 'error' | 'ready'>('empty');
  let selectedDetailRetry = $state(0);
  let detailsFetchTimer: ReturnType<typeof setTimeout> | null = null;
  let detailsRequestGeneration = 0;
  let lastDetailsRates: RateCard | null = null;
  let detailsInFlight = false;
  let detailsPending = false;
  let lastDetailsSummary: TrackedSession | null = null;

  async function refreshSelectedDetails() {
    if (detailsInFlight) { detailsPending = true; return; }
    const id = selectedSessionId;
    if (!sessionsVisible || !detailShown || id === null) return;
    const generation = detailsRequestGeneration;
    detailsInFlight = true;
    detailsPending = false;
    selectedDetailState = selectedSession ? 'updating' : 'loading';
    try {
      const result = await measureAsync('frontend.session_detail_fetch', () => getSessionDetails(id));
      if (generation !== detailsRequestGeneration) return;
      selectedSession = result;
      selectedDetailState = detailsPending || detailsFetchTimer !== null ? 'updating' : 'ready';
    } catch (error) {
      if (generation !== detailsRequestGeneration) return;
      console.error('get_session_details failed:', error);
      selectedDetailState = 'error';
    } finally {
      if (generation === detailsRequestGeneration) {
        detailsInFlight = false;
        if (detailsPending) void refreshSelectedDetails();
      }
    }
  }

  // Object identity changes only when this session's summary is upserted;
  // unrelated store updates leave the selected detail fetch alone.
  const selectedSummary = $derived(
    selectedSessionId !== null
      ? (sessionsStore.map.get(selectedSessionId) ?? null)
      : null,
  );

  let lastDetailsVisible = false;
  $effect(() => {
    ++detailsRequestGeneration;
    const ratesChanged = $rates !== lastDetailsRates;
    lastDetailsRates = $rates;
    if (ratesChanged) {
      untrack(() => { if (selectedSession) selectedSession = { ...selectedSession, pricing: undefined }; });
    }
    void selectedDetailRetry;
    const id = selectedSessionId;
    const wasVisible = lastDetailsVisible;
    lastDetailsVisible = sessionsVisible;
    if (!sessionsVisible || !sessionDetailPaneStore.open) {
      detailsInFlight = false;
      detailsPending = false;
      return;
    }
    if (id === null) {
      selectedSession = null;
      selectedDetailState = 'empty';
      return;
    }
    untrack(() => {
      if (
        wasVisible
        && selectedSession?.storage_id === id
        && !ratesChanged
        && selectedDetailState === 'ready'
        && lastDetailsSummary === selectedSummary
      ) {
        return;
      }
      if (selectedSession?.storage_id !== id) selectedSession = null;
      lastDetailsSummary = selectedSummary;
      detailsInFlight = false;
      detailsPending = false;
      void refreshSelectedDetails();
    });
    return () => {
      detailsRequestGeneration += 1;
      if (detailsFetchTimer !== null) {
        clearTimeout(detailsFetchTimer);
        detailsFetchTimer = null;
      }
    };
  });

  // Anchor the timer to the first update: continuous watcher traffic must
  // not postpone delivery. At most one request and one pending refresh run.
  $effect(() => {
    const current = selectedSummary;
    if (!sessionsVisible || selectedSessionId === null || current === lastDetailsSummary) return;
    lastDetailsSummary = current;
    untrack(() => {
      if (selectedSession) selectedDetailState = 'updating';
      if (detailsFetchTimer !== null || detailsPending) return;
      detailsFetchTimer = setTimeout(() => {
        detailsFetchTimer = null;
        void refreshSelectedDetails();
      }, 400);
    });
  });

  function selectSession(id: string) {
    comparisonTurn = null;
    const sameSelection = selectedSessionId === id;
    selectedSessionId = id;
    if (untrack(() => selectedSession?.storage_id) !== id) {
      selectedSession = null;
      if (sameSelection && selectedDetailState === 'error') retrySelectedDetails();
      else selectedDetailState = 'loading';
    }
    // Selecting a session is the obvious moment to reveal the wide-layout
    // pane: left closed, a click on a row would otherwise do nothing
    // visible. Narrow layouts ignore this (their drawer keys off selection
    // directly), so setting it unconditionally here is harmless there too.
    sessionDetailPaneStore.setOpen(true);
  }

  function reviewFindingSession(id: string) {
    selectSession(id);
    returnToAnalytics = true;
    analyticsOpen = false;
  }

  function reviewComparisonTurn(sessionId: string, turnId: string) {
    reviewFindingSession(sessionId);
    comparisonTurn = { sessionId, turnId };
  }

  function selectCalendarDay(day: ActivityDay): void {
    const next = { ...filters, dateFrom: calendarFilterValue(day.from), dateTo: calendarFilterValue(day.to), utcBounds: { from: day.from, to: day.to } };
    calendarSelection = { scope: `${harness}|${JSON.stringify(next)}`, ids: day.sessionIds };
    focusedParentId = null;
    returnToAnalytics = true;
    analyticsOpen = false;
    onfilterschange(next);
  }

  function deselect() {
    selectedSessionId = null;
    selectedSession = null;
    selectedDetailState = 'empty';
  }

  function retrySelectedDetails() {
    selectedDetailState = 'loading';
    selectedDetailRetry += 1;
  }

  // Escape deselects (kept from the drawer flow).
  function handleKeydown(e: KeyboardEvent) {
    if (e.key !== 'Escape' || e.defaultPrevented || document.querySelector('dialog[open]')) return;
    if (sessionContextMenu !== null) sessionContextMenu = null;
    else if (selectedSessionId !== null) deselect();
  }
  $effect(() => {
    if (sessionsVisible) {
      window.addEventListener('keydown', handleKeydown);
      return () => window.removeEventListener('keydown', handleKeydown);
    }
  });

  // Below ~1100px the fixed pane doesn't fit — fall back to an overlay drawer.
  const wideQuery = window.matchMedia('(min-width: 1100px)');
  let isWide = $state(wideQuery.matches);
  let overviewOpen = $state(wideQuery.matches);
  const onWideChange = (e: MediaQueryListEvent) => {
    isWide = e.matches;
  };
  wideQuery.addEventListener('change', onWideChange);
  onDestroy(() => wideQuery.removeEventListener('change', onWideChange));

  const detailShown = $derived(selectedSessionId !== null && sessionDetailPaneStore.open);
  let workspaceWidth = $state(window.innerWidth);
  const maxDetailWidth = $derived(Math.max(410, Math.min(800, workspaceWidth - 488)));
  const detailWidth = $derived(Math.min(sessionDetailPaneStore.width, maxDetailWidth));
  let detailDialog = $state<HTMLDialogElement>();
  let detailReturnFocus: HTMLElement | null = null;
  let dragStart: { x: number; width: number } | null = null;
  $effect(() => {
    if (!workspace) return;
    const observer = new ResizeObserver(([entry]) => {
      if (entry.contentRect.width > 0) workspaceWidth = entry.contentRect.width;
    });
    observer.observe(workspace);
    return () => observer.disconnect();
  });
  $effect(() => {
    const dialog = detailDialog;
    if (!dialog) return;
    if (sessionsVisible && detailShown && !isWide) {
      if (!dialog.open) {
        detailReturnFocus = document.activeElement instanceof HTMLElement ? document.activeElement : null;
        dialog.showModal();
      }
    } else if (dialog.open) dialog.close();
  });
  function closeDetails() {
    sessionDetailPaneStore.setOpen(false);
    if (!isWide) {
      detailDialog?.close();
      void tick().then(() => detailReturnFocus?.focus());
    }
  }
  function resizeDetails(event: PointerEvent) {
    if (!dragStart) return;
    sessionDetailPaneStore.setWidth(Math.min(maxDetailWidth, dragStart.width + dragStart.x - event.clientX));
  }
  function resizeDetailsKey(event: KeyboardEvent) {
    if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
    event.preventDefault();
    const next = event.key === 'Home' ? 410 : event.key === 'End' ? maxDetailWidth : detailWidth + (event.key === 'ArrowLeft' ? 20 : -20);
    sessionDetailPaneStore.setWidth(Math.min(maxDetailWidth, next));
  }
  let chartHover = $state<number | null>(null);
  const chartMax = $derived.by(() => {
    const values = spendSeries.filter(point => Number.isFinite(point.cost)).map(point => point.cost);
    return values.length ? Math.max(...values) : Number.NaN;
  });
  const chartUnit = $derived(moneyIsUsd ? 'USD API estimate' : 'Purchased credits');
  function chartInterval(point: { from: number; to: number }): string {
    return `${new Date(point.from).toLocaleString()} – ${new Date(point.to).toLocaleString()}`;
  }
  const usageState = $derived(analyticsError ? 'Unavailable' : !analyticsAccountingReady ? 'Preparing complete usage' : !analyticsReady ? 'Refreshing prices' : analyticsRefreshing ? 'Previous verified usage · refreshing' : null);

  let showOverviewInSplit = $state(false);
  const initialScanning = $derived(!scanStore.status.complete && allSessions.length === 0);
  const visibleColumns = $derived(isWide && detailShown ? splitModeColumns(sessionGridStore.columns) : sessionGridStore.columns);
  const gridCols = $derived(`grid-template-columns: ${visibleColumns.map((column) => column.width).join(' ')};`);
  const costColumnHeader = $derived(harness === 'all' ? 'Est. USD' : moneyIsUsd ? 'Est. USD' : 'Est. credits');
</script>

{#snippet overviewCards()}
  <div class="overview-grid grid gap-3 px-4 py-2.5">
    <!-- Spend card -->
    <div class="bg-card border border-edge rounded-xl px-4 pt-3 pb-2.5 min-w-0">
      <div class="flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <div>
          <div class="text-xs text-ink-muted font-medium">{spendCardLabel}</div>
          <div class="text-[28px] font-bold tracking-[-0.03em] font-mono mt-0.5 {showApiCost ? 'text-accent-cost' : 'text-ink'}">
            {#if initialScanning}
              <span class="inline-block h-7 w-28 rounded-sm bg-track animate-pulse align-middle" aria-label="Scanning sessions"></span>
            {:else}
              {usageState && !analyticsReady ? usageState : (harness === 'all' && !allUsdAvailable) || costIsUnmeasured(windowTotals.unpricedModels, windowTotals.cost) ? 'Unavailable' : fmtMoney(windowTotals.cost)}
            {/if}
          </div>
        </div>
        {#if costDelta !== null && !initialScanning}
          <span class="text-[11px] font-semibold bg-accent-chipbg text-accent-chipfg rounded-full px-[9px] py-[2px] whitespace-nowrap">
            {costDelta >= 0 ? '▲' : '▼'} {Math.abs(costDelta)}% vs previous {windowLabel === 'Last 7 days' ? 'week' : 'period'}
          </span>
        {/if}
        <span class="ml-auto text-xs text-ink-muted cursor-help" title={spendCardNoteTitle}>{initialScanning ? 'Scanning sessions…' : spendCardNote}</span>
        {#if haikuPricingNote}
          <span class="text-xs text-ink-faint cursor-help" title={haikuPricingNote} aria-label={haikuPricingNote}>ⓘ Haiku 5.5 tier note</span>
        {/if}
      </div>
      <div class="mt-3 flex justify-between text-ink-muted"><span>{chartUnit} per bucket</span><span>Max {analyticsReady ? fmtMoney(chartMax) : 'refreshing'}</span></div>
      <svg width="100%" height="72" viewBox="0 0 700 72" preserveAspectRatio="none" class="mt-2 block" aria-hidden="true"
        onpointermove={(event) => { const rect = event.currentTarget.getBoundingClientRect(); chartHover = Math.max(0, Math.min(spendSeries.length - 1, Math.round((event.clientX - rect.left) / rect.width * (spendSeries.length - 1)))); }} onpointerleave={() => chartHover = null}>
        {#if chart.line}
          <polygon points={chart.area} fill="var(--accent-fill)" />
          <polyline points={chart.line} fill="none" stroke="var(--accent)" stroke-width="2" stroke-linejoin="round" stroke-linecap="round" />
          <circle cx={chart.endX} cy={chart.endY} r="3.5" fill="var(--accent)" />
        {:else}
          <line x1="0" y1="66" x2="700" y2="66" stroke="var(--accent-dim)" stroke-width="1.5" stroke-dasharray="4 4" />
        {/if}
        {#each chartConfigMarkers as marker (marker.event.id)}
          <line x1={marker.x} y1="5" x2={marker.x} y2="68" stroke="var(--amber, #d97706)" stroke-width="1" stroke-dasharray="2 3">
            <title>{marker.event.kind} {marker.event.metadata.harness} configuration · {new Date(marker.event.timestamp).toLocaleString()}</title>
          </line>
        {/each}
      </svg>
      <div class="flex items-center justify-between text-ink-muted text-[11px]">
        <span>0 {moneyIsUsd ? 'USD' : 'credits'}</span>
        {#if chartConfigMarkers.length > 0}
          <span class="inline-flex items-center gap-1 text-[10px] text-amber-500" title="Dashed vertical lines mark recorded configuration or instruction file changes">
            <span class="inline-block w-0 h-2.5 border-l border-dashed border-amber-500" aria-hidden="true"></span>
            Config change
          </span>
        {/if}
      </div>
      <div class="flex justify-between text-xs text-ink-muted mt-[5px] font-mono">
        {#each chartLabels as label}
          <span>{label}</span>
        {/each}
      </div>
      <p class="text-ink-muted mt-2 min-h-10">{#if chartHover !== null && spendSeries[chartHover]}{chartInterval(spendSeries[chartHover])}: {fmtMoney(spendSeries[chartHover].cost)}{:else}Buckets span the displayed intervals; long ranges combine multiple days. Hover for values or open the data table.{/if}</p>
      <details class="mt-2">
        <summary class="cursor-pointer text-ink-muted">Chart data · exact bucket intervals</summary>
        <div class="overflow-x-auto">
          <table class="w-full text-xs text-left">
            <caption class="text-left py-2">Local times · inclusive bounds · {chartUnit}. Missing prices stay unavailable.</caption>
            <thead><tr><th>From</th><th>Through</th><th class="text-right">{moneyIsUsd ? 'USD' : 'Credits'}</th><th class="text-right">Tokens</th></tr></thead>
            <tbody>{#each spendSeries as point}<tr class="border-t border-edge"><td class="py-1 pr-2">{new Date(point.from).toLocaleString()}</td><td class="pr-2">{new Date(point.to).toLocaleString()}</td><td class="text-right font-mono">{fmtMoney(point.cost)}</td><td class="text-right font-mono">{fmt.format(point.tokens)}</td></tr>{/each}</tbody>
          </table>
        </div>
      </details>
    </div>

    <!-- Cost by model -->
    <div class="bg-card border border-edge rounded-xl px-5 py-4 min-w-0">
      <div class="text-xs text-ink-muted font-medium mb-3">
        {harness === 'codex' ? 'Cost by model' : harness === 'all' ? 'USD spend by model' : 'Spend by model'} · {windowLabel}
      </div>
      {#if initialScanning}
        <div class="flex flex-col gap-2.5" aria-label="Scanning sessions">
          <div class="h-3 w-3/4 rounded-sm bg-track animate-pulse"></div>
          <div class="h-3 w-1/2 rounded-sm bg-track animate-pulse"></div>
          <div class="h-3 w-2/3 rounded-sm bg-track animate-pulse"></div>
        </div>
      {:else if !Number.isFinite(windowTotals.cost)}
        <div class="text-[11px] text-ink-faint">Pricing unavailable</div>
      {:else if harness === 'all' && !allUsdAvailable}
        <div class="text-[11px] text-ink-faint">Combined USD unavailable · configure USD rates for every provider</div>
      {:else if costByModel.rows.length === 0}
        <div class="text-[11px] text-ink-faint">No priced usage in this window</div>
      {:else}
        <div class="flex flex-col gap-2.5 text-xs">
          <div id={modelSpendListId} class="flex flex-col gap-2.5">
            {#each costByModel.rows as row, i (row.model)}
              <div>
                <div class="flex justify-between mb-1 gap-2">
                  <span class="font-mono text-[11px] text-ink-2 truncate" title={row.model}>{row.model}</span>
                  <span class="font-semibold font-mono text-ink whitespace-nowrap">{fmtMoney(row.cost)}</span>
                </div>
                <div class="h-[6px] bg-track rounded-[3px]">
                  <div class="h-[6px] rounded-[3px]" style="width: {row.pct}%; background: var(--bar-{(i % 4) + 1});"></div>
                </div>
              </div>
            {/each}
          </div>
          {#if costByModel.hidden > 0}
            <button
              type="button"
              class="w-fit text-[10px] text-ink-faint hover:text-ink underline underline-offset-2 transition-colors"
              aria-expanded={showAllCostModels}
              aria-controls={modelSpendListId}
              onclick={() => { showAllCostModels = !showAllCostModels; }}
            >
              {showAllCostModels ? 'Show less' : `+${costByModel.hidden} more`}
            </button>
          {/if}
        </div>
      {/if}
    </div>

    <!-- KPI stack -->
    <div class="bg-card border border-edge rounded-xl px-5 py-4 flex flex-col justify-between gap-2 min-w-0">
      <div>
        <div class="text-xs text-ink-muted font-medium">Sessions · {windowLabel}</div>
        <p class="text-ink-muted mt-1">Included in usage summary</p>
        <div class="text-xl font-bold font-mono mt-0.5 text-ink">
          {#if initialScanning}
            <span class="inline-block h-6 w-12 rounded-sm bg-track animate-pulse align-middle"></span>
          {:else}
            {analyticsAccountingReady ? windowStats.sessionCount : 'unavailable'}
          {/if}
          <span class="block text-xs text-ink-muted font-sans font-normal">{initialScanning ? (scanStore.status.total > 0 ? `Scanning ${scanStore.status.done} / ${scanStore.status.total} files…` : 'Scanning sessions…') : `Available before filters: ${allSessions.length}`}</span>
        </div>
      </div>
      <details class="text-ink-muted"><summary class="cursor-pointer">What counts as included?</summary><p class="mt-1">Sessions with non-zero verified usage in this window and an available pricing record. Zero-token and unavailable records are excluded. Subagents count as separate sessions when included by your filters. Available before filters is the provider inventory.</p></details>
      <div>
        <div class="text-xs text-ink-muted font-medium">Tokens · {windowLabel}</div>
        <div class="text-xl font-bold font-mono mt-0.5 text-ink">
          {#if initialScanning}
            <span class="inline-block h-6 w-20 rounded-sm bg-track animate-pulse align-middle"></span>
          {:else}
            {formatCompactTokens(windowTotals.tokens)}
            {#if tokensDelta !== null}
              <span class="text-[11px] font-medium {tokensDelta >= 0 ? 'text-pos' : 'text-ink-faint'}">
                {tokensDelta >= 0 ? '▲' : '▼'} {Math.abs(tokensDelta)}%
              </span>
            {/if}
          {/if}
        </div>
      </div>
      {#if harness === 'codex' || harness === 'all'}
        <div>
          <div class="text-xs text-ink-muted font-medium">Purchased-credit estimate · {windowLabel}</div>
          <div class="text-xl font-bold font-mono mt-0.5 text-ink">
            {#if initialScanning}
              <span class="inline-block h-6 w-20 rounded-sm bg-track animate-pulse align-middle"></span>
            {:else}
              {purchasedCreditSummary.value}{#if purchasedCreditSummary.value !== 'Unavailable'}<span class="ml-1 text-xs font-sans font-normal text-ink-muted">credits</span>{/if}
            {/if}
          </div>
          {#if analyticsReady && purchasedCreditSummary.note}<p class="text-xs leading-relaxed text-ink-muted mt-1" title={purchasedCreditSummary.title}>{purchasedCreditSummary.note}</p>{/if}
          {#if windowStats.credits.unlimitedCount > 0}<p class="text-[11px] text-ink-faint">{windowStats.allUnlimited ? 'all sessions unlimited' : `${windowStats.credits.unlimitedCount} unlimited excluded`}</p>{/if}
        </div>
      {:else}
        <div>
          <div class="text-xs text-ink-muted font-medium">Subagents · {windowLabel}</div>
          <div class="text-xl font-bold font-mono mt-0.5 text-ink">
            {analyticsAccountingReady ? windowStats.subagents.count : 'unavailable'}
            {#if windowStats.subagents.count > 0}
              <span class="text-[11px] text-ink-faint font-normal">{allUsdAvailable ? `${fmtMoney(analyticsReady ? windowStats.subagents.cost : Number.NaN)} total` : 'cost unavailable'}</span>
            {/if}
          </div>
        </div>
      {/if}
    </div>
  </div>

{/snippet}




{#if organizationUnavailable}
  <div class="p-5 text-sm text-amber-500" role="alert">
    Organization-filtered results are unavailable. {organizationStore.recoveryUnrestored ? 'Earlier organization remains in the recovery backup and was not restored.' : organizationStore.error ?? 'Organization is loading, or a selected tag was renamed or deleted.'}
    <button class="ml-2 underline" onclick={() => void organizationStore.load(allSessions.map(session => session.storage_id))}>Retry organization</button>
    <p class="mt-2 text-ink-muted">Clear pin/tag filters in Organize to view ordinary session summaries.</p>
  </div>
{:else}
<div class="sessions-view flex flex-col h-full overflow-hidden" bind:this={workspace}>
  {#if calendarSelected}
    <div class="mx-4 mt-2 flex items-center gap-2 text-[11px] text-ink-muted" role="status">
      Calendar drill-down · {filtered.length} sessions with recorded events
      <button type="button" class="text-accent underline" onclick={() => calendarSelection = null}>Show all overlapping sessions</button>
    </div>
  {/if}
  <!-- Analytics band -->
  <div class="h-6 shrink-0 px-4 text-ink-muted flex items-center">
    {#if tableError || analyticsError}
      <p data-testid="accounting-table-status" role="status" class="flex items-center gap-2 min-w-0 w-full">
        <span class="truncate" title={tableError ?? analyticsError ?? undefined}>{tableError ?? `Analytics: ${analyticsError}`} {#if showingPreviousUsage}Previous verified usage · refreshing{/if}</span>
        <button type="button" class="underline shrink-0" onclick={() => accountingRetry++}>Retry usage</button>
      </p>
    {:else if active && showingPreviousUsage}
      <p data-testid="accounting-table-status" role="status" class="truncate">Previous verified usage · refreshing{#if !tableReady || !analyticsReady} · Refreshing prices{/if}</p>
    {:else if active && ((tableNeeded && !tableAccountingReady) || (usageNeeded && !analyticsAccountingReady))}
      <p data-testid="accounting-table-status" role="status">Preparing complete usage…</p>
    {:else if active && ((tableNeeded && !tableReady) || (usageNeeded && !analyticsReady))}
      <p data-testid="accounting-table-status" role="status">Refreshing prices…</p>
    {/if}
  </div>
  <div class="workspace-toolbar shrink-0 flex flex-wrap items-center gap-3 border-b border-edge px-4 py-2">
    <nav aria-label="Workspace mode" class="flex gap-1">
      <button type="button" class="workspace-tab" aria-pressed={!analyticsOpen} onclick={() => analyticsOpen = false}>Sessions</button>
      <button type="button" class="workspace-tab" aria-pressed={analyticsOpen} onclick={() => analyticsOpen = true}>Analytics</button>
    </nav>
    {#if !analyticsOpen}
      <button type="button" class="workspace-tab" onclick={openContentSearch}>Search transcripts</button>
    {/if}
    {#if detailShown && !analyticsOpen}
      <button type="button" class="workspace-tab" aria-pressed={showOverviewInSplit} onclick={() => { showOverviewInSplit = !showOverviewInSplit; }}>{showOverviewInSplit ? 'Hide overview' : 'Show overview'}</button>
    {/if}
    {#if returnToAnalytics && !analyticsOpen}<button type="button" class="text-accent-chipfg underline" onclick={() => analyticsOpen = true}>Back to analytics</button>{/if}
    <span class="ml-auto text-xs text-ink-muted">{harness === 'all' ? 'All providers' : providersStore.displayName(harness)} · {windowLabel} · {initialScanning ? 'Scanning…' : `${filtered.length} matching ${filtered.length === 1 ? 'session' : 'sessions'}`}</span>
    <details class="relative projection-export">
      <summary class="cursor-pointer rounded-md border border-edge px-3 py-1">Export projection</summary>
      <div class="absolute right-0 z-30 mt-1 w-80 max-w-[90vw] rounded-lg border border-edge bg-card p-3">
      <div class="flex flex-wrap items-center gap-2 text-xs">
        <button class="px-3 py-1.5 rounded-md border border-edge bg-card hover:bg-panel disabled:opacity-50" disabled={exportBusy} onclick={() => exportView('csv')}>Export CSV</button>
        <button class="px-3 py-1.5 rounded-md border border-edge bg-card hover:bg-panel disabled:opacity-50" disabled={exportBusy} onclick={() => exportView('json')}>Export JSON</button>
        <label class="flex items-center gap-1.5 text-ink-muted"><input type="checkbox" disabled={exportBusy} bind:checked={includeWorkingDirectory} /> Include working directories</label>
        {#if exportError}<span class="text-neg ml-auto" role="alert">{exportError}</span>{/if}
      </div>

      </div>
    </details>
  </div>
  <div hidden={!analyticsOpen} class="analytics-workspace flex flex-1 min-h-0" data-testid="analytics-panel">
    <nav aria-label="Analytics sections" class="workspace-index shrink-0 p-3 border-r border-edge">
      {#each analyticsGroups as group}
        <button type="button" class="workspace-tab block w-full text-left" aria-current={analyticsGroup === group.id ? 'page' : undefined} onclick={() => analyticsGroup = group.id}>{group.label}</button>
      {/each}
    </nav>
    <div class="min-w-0 flex-1 min-h-0 flex flex-col">
      <p class="px-4 py-2 border-b border-edge text-ink-muted">Session filters apply. Quota windows, workflow periods, whole-session categories, whole-task outcomes, and local repository evaluation use the scope labelled in each report.</p>
      {#if visitedAnalytics.has('usage')}
        <div hidden={analyticsGroup !== 'usage'} class="analytics-content flex-1 min-h-0 overflow-y-auto p-4 space-y-3" data-analytics-group="usage">
      {@render overviewCards()}
      <ProjectWorktreeSpend
        active={usageVisible}
        from={fromUtc}
        to={toUtc}
        projects={calendarProjects}
        projectLoaded={projectStore.loaded}
        projectError={projectStore.error}
      />
      <CalendarActivity
        active={usageVisible}
        {harness}
        from={fromUtc}
        to={toUtc}
        sessionIds={analyticsSessionIds}
        projects={calendarProjects}
        projectLoaded={projectStore.loaded}
        projectError={projectStore.error}
        onbucket={selectCalendarDay}
      />
      <PeriodComparison active={usageVisible} sessionIds={analyticsSessionIds} sessions={filteredNoDate}
        projects={calendarProjects} projectLoaded={projectStore.loaded} projectError={projectStore.error} onReview={reviewFindingSession} />
      <SubscriptionUsage
        active={usageVisible}
        {harness}
        sessionIds={analyticsSessionIds}
      />
      {#if harness === 'all'}
      <div class="grid grid-cols-3 gap-2 text-xs">
        <div class="bg-card border border-edge rounded-lg px-3 py-2"><span class="text-ink-muted">Codex purchased-credit estimate</span><div class="font-mono font-semibold">{purchasedCreditSummary.value}</div>{#if purchasedCreditSummary.note}<p title={purchasedCreditSummary.title}>{purchasedCreditSummary.note}</p>{/if}</div>
        <div class="bg-card border border-edge rounded-lg px-3 py-2"><span class="text-ink-muted">Codex API base USD</span><div class="font-mono font-semibold">{codexApiSummary.value}</div>{#if codexApiSummary.note}<p title={codexApiSummary.title}>{codexApiSummary.note}</p>{/if}</div>
        <div class="bg-card border border-edge rounded-lg px-3 py-2"><span class="text-ink-muted">Other providers API estimate · USD</span><div class="font-mono font-semibold">{allUsdAvailable && analyticsReady && Number.isFinite(windowTotals.claudeUsd) ? fmtUsd(windowTotals.claudeUsd) : 'Unavailable'}</div></div>
      </div>
      {/if}

      <details class="bg-card border border-edge rounded-lg px-3 py-2" bind:open={modelComparisonOpen}>
      <summary class="cursor-pointer text-xs font-semibold text-ink">Model comparison · {windowLabel} · {analyticsReady ? modelComparison.length : 'unavailable'} models</summary>
      <ModelTurnComparison active={usageVisible && modelComparisonOpen} ready={!accountingPreparing} {analyticsSessionIds} {fromUtc} {toUtc} onopen={reviewComparisonTurn} />
      {#if !analyticsAccountingReady}
        <p class="text-xs text-ink-muted py-3">Preparing complete usage for model aggregates.</p>
      {:else if harness === 'all' && !allUsdAvailable}
        <p class="text-xs text-ink-faint py-3">Combined model shares are unavailable until every provider has USD rates.</p>
      {:else if !analyticsReady}<p class="text-xs text-ink-muted py-3">Refreshing prices for model comparison.</p>
      {:else if modelComparison.length === 0}
        <p class="text-xs text-ink-faint py-3">No model usage in this window.</p>
      {:else}
        <p class="text-ink-muted mt-2">One-shot: mutations completed on the first attempt / mutation targets. Failure: failed calls / calls. Cost/call: API estimate / calls. Share: priced model cost / priced total. These observations do not establish cause or task quality.</p>
        <div class="overflow-x-auto mt-2">
          <table class="w-full text-xs font-mono [&_th]:px-2 [&_td]:px-2 [&_th]:py-2 [&_td]:py-2">
            <thead class="text-ink-muted"><tr><th class="text-left py-1">Harness / model</th><th class="text-right">Input</th><th class="text-right">Cached</th><th class="text-right">Output</th><th class="text-right">Reasoning</th><th class="text-right">Total</th><th class="text-right">Calls</th><th class="text-right">One-shot</th><th class="text-right">Retries</th><th class="text-right">Failure</th><th class="text-right">Cost/call</th><th class="text-right">Cost</th><th class="text-right">Share</th></tr></thead>
            <tbody>
              {#each modelComparison as metric (`${metric.harness}:${metric.model}`)}
                <tr class="border-t border-edgerow">
                  <td class="py-1.5 text-ink"><span class="text-ink-faint">{providersStore.displayName(metric.harness)}</span> · {metric.model}{#if metric.unpriced}<span class="text-amber-500" title="Excluded because no published rate is available"> ◇</span>{:else if metric.basis === 'aliased'}<span class="text-sky-500" title="Priced via a model-id alias, not a direct rate-card match"> ↝</span>{:else if metric.basis === 'floating_alias'}<span class="text-sky-500" title="Priced via a floating provider alias — correct as of the rate card's fetch, but the provider repoints these without renaming, so it expires and falls back to a flagged fallback rate"> ↝*</span>{:else if metric.basis === 'estimated'}<span class="text-sky-500" title="Includes cache-write tokens priced at the ordinary input rate — no published cache-write premium for this model"> ≈</span>{:else if metric.fallbackUsed}<span class="text-amber-500" title="Configured fallback rate used"> ⚠</span>{/if}</td>
                  <td class="text-right">{fmt.format(metric.tokens.input_tokens)}</td>
                  <td class="text-right">{fmt.format(metric.tokens.cached_input_tokens)}</td>
                  <td class="text-right">{fmt.format(metric.tokens.output_tokens)}</td>
                  <td class="text-right">{fmt.format(metric.tokens.reasoning_output_tokens)}</td>
                  <td class="text-right font-semibold">{fmt.format(metric.tokens.total_tokens)}</td>
                  <td class="text-right">{fmt.format(metric.tools.calls)}</td>
                  <td class="text-right">{metric.tools.mutation_targets > 0 ? `${((metric.tools.one_shot_mutations / metric.tools.mutation_targets) * 100).toFixed(0)}%` : '—'}</td>
                  <td class="text-right">{fmt.format(metric.tools.retry_count)}</td>
                  <td class="text-right">{metric.tools.calls > 0 ? `${((metric.tools.failures / metric.tools.calls) * 100).toFixed(0)}%` : '—'}</td>
                  <td class="text-right">{metric.tools.calls > 0 && Number.isFinite(metric.cost) ? formatCredits(metric.cost / metric.tools.calls, metric.currency) : '—'}</td>
                  <td class="text-right">{Number.isFinite(metric.cost) ? formatCredits(metric.cost, metric.currency) : 'unavailable'}</td>
                  <td class="text-right">{modelComparisonCostTotal > 0 ? `${((metric.cost / modelComparisonCostTotal) * 100).toFixed(1)}%` : '—'}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
      </details>

      {#if harness === 'codex'}
        <details class="bg-card border border-edge rounded-lg px-3 py-2" bind:open={speedOpen} data-testid="speed-panel">
          <summary class="cursor-pointer text-xs font-semibold text-ink">Codex speed</summary>
          <SpeedMonitor active={usageVisible && speedOpen} />
        </details>
      {/if}

      <details class="bg-card border border-edge rounded-lg px-3 py-2">
        <summary class="cursor-pointer text-xs font-semibold text-ink">Task categories · all-time for sessions in view</summary>
        {#if categoryError}<p data-testid="accounting-category-status" role="status" class="text-xs text-ink-muted">Cumulative category totals: {categoryError} <button type="button" class="underline" onclick={() => accountingRetry++}>Retry categories</button></p>{:else if !tableAccountingReady}<p class="text-xs text-ink-muted">Category aggregates unavailable</p>{:else if categoryRows.length === 0}<p class="text-xs text-ink-faint py-2">No classified turns.</p>{:else}
          <div class="grid grid-cols-6 gap-2 mt-2 text-[11px]">
            <div class="section-label col-span-2">Harness / category</div><div class="section-label text-right">Turns</div><div class="section-label text-right">Tokens</div><div class="section-label text-right">Tools</div><div class="section-label text-right">Cost</div>
            {#each categoryRows as row (`${row.harness}:${row.category}`)}
              <div class="col-span-2 border-t border-edgerow pt-1"><span class="text-ink-faint">{providersStore.displayName(row.harness)}</span> · {row.category}</div><div class="text-right border-t border-edgerow pt-1 font-mono">{row.turns}</div><div class="text-right border-t border-edgerow pt-1 font-mono">{fmt.format(row.tokens.total_tokens)}</div><div class="text-right border-t border-edgerow pt-1 font-mono">{row.calls}</div><div class="text-right border-t border-edgerow pt-1 font-mono">{Number.isFinite(row.cost) ? formatCredits(row.cost, row.currency) : 'unavailable'}</div>
            {/each}
          </div>
        {/if}
      </details>


        </div>
      {/if}
      {#if visitedAnalytics.has('tools')}
        <div hidden={analyticsGroup !== 'tools'} class="analytics-content flex-1 min-h-0 overflow-y-auto p-4 space-y-3" data-analytics-group="tools">
      <ToolImpact
        active={toolsVisible && analyticsAccountingReady}
        sessionIds={analyticsSessionIds}
        from={impactFrom}
        to={impactTo}
        dimensionFrom={analyticsCurrentBounds?.from ?? null}
        dimensionTo={analyticsCurrentBounds?.to ?? null}
        {windowLabel}
        {dimensionTotals}
        {dimensionAvailability}
      />
      {#if !analyticsAccountingReady}<p role="status" class="text-ink-muted">Preparing complete usage for tool aggregates.</p>{/if}


        </div>
      {/if}
      {#if visitedAnalytics.has('changes')}
        <div hidden={analyticsGroup !== 'changes'} class="analytics-content flex-1 min-h-0 overflow-y-auto p-4 space-y-3" data-analytics-group="changes">
      {#if changesVisible}
        <RepeatedPrompts
          projects={promptProjects}
          projectLoaded={projectStore.loaded}
          projectError={projectStore.error}
          projectRevision={projectStore.revision}
          provider={harness === 'all' ? null : harness}
        />
      {/if}
      <WorkflowIntelligence active={changesVisible} sessionIds={analyticsSessionIds} onReview={reviewFindingSession} />

      <details class="bg-card border border-edge rounded-lg px-3 py-2">
        <summary class="cursor-pointer text-xs font-semibold text-ink">
          Optimization opportunities · {findingRollup.findings} across {findingSessions.length} session{findingSessions.length === 1 ? '' : 's'}
        </summary>
        {#if findingSessions.length === 0}
          <p class="text-xs text-ink-faint py-2">No evidence-backed optimization opportunities in {windowLabel.toLowerCase()}.</p>
        {:else}
          <p class="text-xs leading-relaxed text-ink-muted py-2">
            Prioritized local heuristics—not a quality score. Counts describe observed patterns; open a session to inspect turn-level evidence and the recommended next action.
          </p>
          <div class="mb-2 flex flex-wrap gap-1.5 text-[10px]">
            {#if findingRollup.warnings > 0}
              <span class="rounded-full bg-amber-500/10 px-2 py-0.5 text-amber-500">{findingRollup.warnings} need attention</span>
            {/if}
            {#if findingRollup.likelyAvoidableCalls > 0}
              <span class="rounded-full bg-accent-chipbg px-2 py-0.5 text-accent-chipfg">~{fmt.format(findingRollup.likelyAvoidableCalls)} likely avoidable calls</span>
            {/if}
            {#each findingRuleRows as row (row.rule)}
              <span class="rounded-full bg-panel px-2 py-0.5 text-ink-muted">{row.title} {row.count}</span>
            {/each}
          </div>
          <div class="flex max-h-48 flex-col gap-1 overflow-y-auto pr-1">
            {#each findingSessions as item (item.session.storage_id)}
              <button
                type="button"
                class="flex items-center justify-between gap-3 rounded-sm px-2 py-2 text-left text-xs hover:bg-(--row-hover) transition-colors"
                onclick={() => reviewFindingSession(item.session.storage_id)}
                aria-label={`Review optimization evidence for ${sessionName(item.session)}`}
              >
                <span class="min-w-0">
                  <span class="block truncate font-medium text-ink" title={sessionName(item.session)}>{sessionName(item.session)}</span>
                  <span class="block truncate text-[10px] text-ink-faint">
                    {Object.entries(item.summary.by_rule).sort((a, b) => b[1] - a[1]).slice(0, 2).map(([rule, count]) => `${findingRuleTitle(rule)} ${count}`).join(' · ') || 'Detailed evidence available'}
                  </span>
                </span>
                <span class="flex shrink-0 items-center gap-2 text-[10px]">
                  {#if item.summary.warnings > 0}<span class="text-amber-500">{item.summary.warnings} warning{item.summary.warnings === 1 ? '' : 's'}</span>{/if}
                  {#if item.summary.likely_avoidable_calls > 0}<span class="text-accent">~{fmt.format(item.summary.likely_avoidable_calls)} calls</span>{/if}
                  <span class="text-ink-muted">{item.summary.findings} signal{item.summary.findings === 1 ? '' : 's'} ›</span>
                </span>
              </button>
            {/each}
          </div>
        {/if}
      </details>

      <ConfigTimeline active={changesVisible} events={configEvents} />

        </div>
      {/if}
      {#if visitedAnalytics.has('outcomes')}
        <div hidden={analyticsGroup !== 'outcomes'} class="analytics-content flex-1 min-h-0 overflow-y-auto p-4 space-y-3" data-analytics-group="outcomes">
      <HumanOutcomes sessions={filtered} />
      <GitOutcomes active={outcomesVisible} />

        </div>
      {/if}
    </div>
  </div>
  <div hidden={analyticsOpen} class="sessions-workspace flex-1 flex flex-col min-h-0">
    {#if detailShown}
      <div class="compact-summary flex flex-wrap items-center gap-x-5 gap-y-1 px-4 py-2 border-b border-edge" data-testid="compact-summary">
        <span>{windowLabel}</span><span class="font-mono">{fmtMoney(windowTotals.cost)} <span class="font-sans text-ink-muted">{chartUnit}</span></span>
        <span class="font-mono">{formatCompactTokens(windowTotals.tokens)} <span class="font-sans text-ink-muted">tokens</span></span>
        <span data-testid="usage-included-count">Included in usage summary: {analyticsAccountingReady ? windowStats.sessionCount : 'Preparing'}</span>
        <span data-testid="usage-available-count">Available before filters: {allSessions.length}</span>
        <span class="text-ink-muted" title={spendCardNoteTitle}>{spendCardNote}</span>
        {#if haikuPricingNote}<span class="w-full text-ink-muted">{haikuPricingNote}</span>{/if}
      </div>
    {/if}
    <details hidden={detailShown && !showOverviewInSplit} class="session-overview shrink-0 max-h-[60vh] overflow-y-auto border-b border-edgerow" bind:open={overviewOpen}>
      <summary class="mx-4 my-2 cursor-pointer text-ink-muted">Overview · {windowLabel}</summary>
      {@render overviewCards()}
    </details>
  <SessionGridControls {isWide} {groupByRepository} {flattenSubagents} hasSelection={selectedSessionId !== null}
    ongroupchange={(value) => { groupByRepository = value; sessionGridStore.setGroupByRepository(value); }}
    onflatchange={(value) => { flattenSubagents = value; sessionGridStore.setFlattenSubagents(value); }} />
  {#if filtered.some(s => s.harness === 'antigravity' && s.tokens_total.total_tokens === 0)}
    <p class="px-4 pb-1 text-ink-muted">Some Antigravity sessions have no recorded token usage. Totals include recorded usage only.</p>
  {/if}
  {#if combinedUsage.size > 0}<p class="px-4 pb-1 text-ink-muted">Per-thread values are primary. Σ totals include visible descendants.</p>{/if}

  <!-- Main split: table + detail pane -->
  <div class="flex-1 flex min-h-32 border-t border-edge" data-testid="session-grid-region">
    <div class="flex-1 min-w-0 flex flex-col bg-tablebg {isWide && detailShown ? 'border-r border-edge' : ''}">
      {#if allSessions.length === 0}
        <div class="flex flex-col items-center justify-center h-full gap-3 text-ink-faint px-6 text-center">
          {#if !scanStore.status.complete}
            <p class="text-base text-ink-muted">Scanning your sessions…</p>
            <p class="text-xs">Results appear as files are parsed. The first launch reads everything; later launches use a cache and are much faster.</p>
          {:else}
            <p class="text-base text-ink-muted">No sessions found</p>
            {#if harness === 'codex'}
              <p class="text-xs">Start a Codex task in ChatGPT or check your config roots.</p>
            {:else if harness === 'all'}
              <p class="text-xs">Start a session with a connected provider, or check your session roots in Settings.</p>
            {:else}
              <p class="text-xs">Start a {providersStore.displayName(harness)} session or check your session roots in Settings.</p>
            {/if}
          {/if}
        </div>
      {:else if displayed.length === 0}
        <div class="flex flex-col items-center justify-center h-full gap-3 text-ink-faint">
          <p class="text-base text-ink-muted">No sessions match the current filters.</p>
          <button
            onclick={() => onfilterschange(defaultFilters())}
            class="text-xs text-accent-chipfg hover:underline underline-offset-2"
          >
            Clear filters
          </button>
        </div>
      {:else}
        {#if focusedParent}
          <div class="px-5 py-1.5 border-b border-edge bg-card flex items-center gap-2 text-xs">
            <span class="text-ink-muted">Showing</span>
            <span class="text-ink font-medium truncate max-w-[28rem]">{sessionName(focusedParent)}</span>
            <span class="text-ink-faint">and its subagent runs</span>
            <button
              type="button"
              class="ml-auto text-accent-chipfg hover:underline underline-offset-2"
              onclick={() => { focusedParentId = null; }}
            >
              Show all sessions
            </button>
          </div>
        {/if}
        <div
          class="flex-1 grid auto-rows-max content-start gap-x-4 overflow-auto min-h-0 relative"
          style={gridCols}
          bind:this={listViewport}
          onscroll={(event) => { if (sessionsVisible) listScrollTop = event.currentTarget.scrollTop; }}
        >
          <!-- Column header -->
          <div
            class="grid grid-cols-subgrid col-span-full px-5 py-2 border-b border-edge bg-panel sticky top-0 z-10 section-label"
            role="row"
          >
            {#each visibleColumns as column (column.id)}
              <span role="columnheader" aria-sort={ariaSortAttr(column.id)} class={column.align === 'right' ? 'text-right' : 'text-left'}>
                <button class="uppercase tracking-[0.07em] hover:text-ink transition-colors" title={column.id === 'cost' && showApiCost ? 'Current API base rate reference; excludes request-specific long-context premiums' : undefined} onclick={() => toggleSort(column.id)}>{column.id === 'cost' ? costColumnHeader : column.label}{caretFor(column.id)}</button>
              </span>
            {/each}
          </div>

          <div class="col-span-full" aria-hidden="true" style:height={`${virtualList.top}px`}></div>
          {#each virtualList.rows as row (row.key)}
            {#if row.kind === 'group'}
              <div class="col-span-full h-7 px-5 pb-[3px] flex items-end section-label">{row.label}</div>
            {:else}
              {@const session = row.session}
              {@const name = sessionName(session)}
              {@const sibling = siblingDisplay.get(session.storage_id)}
              {@const display = sessionDisplayMap.get(session.storage_id)}
              {@const rowTokens = display?.tokens ?? unavailableTokens()}
              {@const sub = isSubagent(session)}
              {@const kids = childCounts.get(session.storage_id) ?? 0}
              {@const combined = combinedUsage.get(session.storage_id)}
              {@const collapsed = collapsedParents.has(session.storage_id)}
              {@const selected = selectedSessionId === session.storage_id}
              {@const providerVisual = modelProviderVisual(session)}
              <div
                role="button"
                tabindex="0"
                class="grid grid-cols-subgrid col-span-full h-12 px-5 py-1 border-b border-edgerow items-center cursor-pointer transition-colors
                       {session.archived ? 'opacity-55' : ''}
                       {selected
                         ? 'bg-accent-rowbg shadow-[inset_2px_0_0_var(--accent)]'
                         : isPulsing(session.lastUpdatedAt)
                           ? 'bg-accent-rowbg animate-pulse'
                           : 'hover:bg-(--row-hover)'}"
                data-session-id={session.storage_id}
                style:background-image={sessionGridStore.colorByModelProvider ? `linear-gradient(90deg, ${providerVisual.tint}, transparent 24%)` : undefined}
                data-model-provider={providerVisual.key}
                onclick={(event) => { event.currentTarget.focus(); selectSession(session.storage_id); }}
                oncontextmenu={(event) => openSessionContextMenuFromPointer(event, session)}
                onkeydown={(event) => handleSessionRowKeydown(event, session)}
                aria-haspopup="menu"
                aria-label="Select session {name}"
              >
                {#each visibleColumns as column (column.id)}
                  {#if column.id === 'name'}
                    <span class="flex items-center min-w-0 whitespace-nowrap {sub ? 'pl-7' : ''} {selected ? 'font-semibold text-ink' : 'text-(--row-name)'}" title={name}>
                      {#if combined !== undefined}<button class="text-ink-faint hover:text-ink w-4 -ml-1 mr-0.5 text-center shrink-0" onclick={(e) => { e.stopPropagation(); toggleCollapsed(session.storage_id); }} aria-expanded={!collapsed} aria-label="{collapsed ? 'Expand' : 'Collapse'} subagent rows for {name}">{collapsed ? '▸' : '▾'}</button>{/if}
                      {#if sub}<span class="text-(--subagent-chip-fg) font-semibold mr-1.5 shrink-0" aria-hidden="true">↳</span>{/if}<span class="truncate">{truncate(sibling?.label ?? name, 90)}</span>
                      {#if sub}<span class="text-[10px] font-semibold px-[7px] py-px rounded-full bg-(--subagent-chip-bg) text-(--subagent-chip-fg) ml-1 whitespace-nowrap shrink-0" title={sibling ? `Run ${sibling.ordinal} of ${sibling.total} spawned by this parent, in start order` : undefined}>subagent{#if sibling}&nbsp;{sibling.ordinal}/{sibling.total}{/if}</span>{:else if kids > 0}<button type="button" class="text-[10px] font-semibold px-[7px] py-px rounded-full bg-(--subagent-chip-bg) text-(--subagent-chip-fg) ml-1 whitespace-nowrap shrink-0 hover:ring-1 hover:ring-accent focus:outline-hidden focus:ring-1 focus:ring-accent" onclick={(e) => { e.stopPropagation(); focusedParentId = session.storage_id; }} title="Show only this session and its subagent runs" aria-label="Show only {name} and its {kids} subagent {kids === 1 ? 'run' : 'runs'}">{kids} {kids === 1 ? 'subagent' : 'subagents'}</button>{/if}{#if session.source_availability === 'missing'}<span class="text-[10px] font-semibold px-[7px] py-px rounded-full bg-amber-500/10 text-amber-500 ml-1 whitespace-nowrap shrink-0" title="Local history remains until a confirmed purge; provider archival status is separate">{session.lifecycle === 'superseded' ? 'superseded' : 'retained'}</span>{/if}
                      {#if session.archived}<span class="text-[10px] font-semibold px-[7px] py-px rounded-full bg-(--archived-chip-bg) text-(--archived-chip-fg) ml-1 whitespace-nowrap shrink-0">archived</span>{/if}
                      {#if harness === 'all'}<span class="text-[10px] font-semibold px-[7px] py-px rounded-full bg-panel text-ink-muted ml-1 whitespace-nowrap shrink-0">{providersStore.displayName(session.harness)}</span>{/if}
                      {#if session.harness === 'antigravity' && session.originator}<span class="text-[10px] font-semibold px-[7px] py-px rounded-full bg-panel text-ink-muted ml-1 whitespace-nowrap shrink-0">{session.originator}</span>{/if}
                    </span>
                  {:else if column.id === 'started'}
                    <span class="text-ink-muted font-mono text-xs truncate" title={`UTC: ${session.started_at}`}>{formatStartedLocal(session.startedMs)}</span>
                  {:else if column.id === 'duration'}
                    <span class="text-right text-ink-muted font-mono text-xs" title={`Ended ${session.last_event_at}`}>{formatDuration(durationMs(session))}</span>
                  {:else if column.id === 'agent'}
                    <span class="text-ink-muted text-xs truncate" title={session.agent_path ?? (session.agent_nickname ?? 'Not a subagent run')}>{agentLabel(session) || '—'}</span>
                  {:else if column.id === 'parent'}
                    <span class="text-ink-muted text-xs truncate" title={parentLabel(session) || 'Top-level session'}>{parentLabel(session) || '—'}</span>
                  {:else if column.id === 'turns'}
                    <span class="text-right font-mono text-xs text-ink">{fmt.format(session.total_turns)}</span>
                  {:else if column.id === 'tools'}
                    <span class="text-right font-mono text-xs text-ink" title={session.tool_metrics ? `${session.tool_metrics.reads} read · ${session.tool_metrics.searches} search · ${session.tool_metrics.mutations} mutation · ${session.tool_metrics.commands} command` : undefined}>{fmt.format(session.tool_metrics?.calls ?? 0)}</span>
                  {:else if column.id === 'repository'}
                    {@const project = projectStore.forSession(session)}
                    {@const label = project?.label ?? session.project_label ?? ''}
                    {@const provenance = project?.provenance ?? session.project_provenance}
                    {@const repoSplit = provenance === 'repository_root' ? splitRepositoryLabel(label) : null}
                    {#if !project && !session.project_key}
                      <span class="text-ink-faint text-xs truncate" title="No working directory recorded for this session">—</span>
                    {:else if repoSplit}
                      <span class="flex items-center min-w-0 whitespace-nowrap text-xs" title={`${label}${session.working_directory ? ` · ${session.working_directory}` : ''}`}>
                        <span class="text-emerald-500 font-medium truncate">{repoSplit.name}</span>{#if repoSplit.rest}<span class="text-ink-faint truncate">/{repoSplit.rest}</span>{/if}
                      </span>
                    {:else}
                      <span class="text-ink-muted text-xs truncate" title={session.working_directory ?? label}>{label || '—'}</span>
                    {/if}
                  {:else if column.id === 'model'}
                    <span class="text-ink-muted font-mono text-xs truncate flex items-center gap-1.5" title={`${session.model ?? 'Unknown model'} · ${providerVisual.label}`}>
                      {#if sessionGridStore.colorByModelProvider}<span class="inline-block size-2 rounded-full shrink-0" style:background-color={providerVisual.tint} aria-hidden="true"></span>{/if}
                      <span class="truncate">{session.model ?? '—'}</span>
                    </span>
                  {:else if session.harness === 'antigravity' && session.tokens_total.total_tokens === 0 && ['input', 'cached', 'output', 'total', 'cost'].includes(column.id)}
                    <span class="text-right text-xs text-ink-muted" title="No token usage was recorded for this session">unavailable</span>
                  {:else if column.id === 'input'}
                    <span class="text-right font-mono text-xs text-ink" >{rowTokens.input_tokens === 0 ? '0' : formatTokenCategory(rowTokens.input_tokens)}</span>
                  {:else if column.id === 'cached'}
                    <span class="text-right font-mono text-xs text-ink" >{rowTokens.cached_input_tokens === 0 ? '0' : formatTokenCategory(rowTokens.cached_input_tokens)}</span>
                  {:else if column.id === 'output'}
                    <span class="text-right font-mono text-xs text-ink" >{rowTokens.output_tokens === 0 ? '0' : formatTokenCategory(rowTokens.output_tokens)}</span>
                  {:else if column.id === 'total'}
                    <span class="text-right font-mono text-xs text-ink">{Number.isFinite(rowTokens.total_tokens) ? fmt.format(rowTokens.total_tokens) : 'unavailable'}{#if combined !== undefined}<span class="block text-[10px] text-ink-faint font-normal cursor-help" title="Including visible descendants"><span class="sr-only">Including visible descendants: </span>Σ {Number.isFinite(combined.tokens) ? fmt.format(combined.tokens) : 'unavailable'}</span>{/if}</span>
                  {:else if column.id === 'cost'}
                    {@const unpricedOnly = costIsUnmeasured(display?.unpricedModels, costOf(session.storage_id))}
                    <span class="text-right font-mono text-xs leading-[13px] text-accent-cost {!allUsdAvailable || unpricedOnly || !Number.isFinite(costOf(session.storage_id)) ? 'text-ink-faint!' : ''} {selected ? 'font-semibold' : ''}">
                      {#if !allUsdAvailable || unpricedOnly}unavailable{:else}{fmtAmount(costOf(session.storage_id))}{/if}
                      {#if allUsdAvailable && display && (display.unpricedModels.length > 0 || display.missingModels.length > 0)}
                        <span class="block font-sans text-xs font-normal text-amber-500" title={`Excluded: ${display.unpricedModels.join(', ') || 'none'}; fallback rates: ${display.missingModels.join(', ') || 'none'}`}>
                          {#if display.unpricedModels.length > 0}{display.unpricedModels.length} excluded{/if}{#if display.unpricedModels.length > 0 && display.missingModels.length > 0} · {/if}{#if display.missingModels.length > 0}{display.missingModels.length} fallback{/if}
                        </span>
                      {/if}
                      {#if allUsdAvailable && combined !== undefined}<span class="block text-[10px] {combined.unpriced ? 'text-amber-500' : 'text-ink-muted'} font-normal cursor-help" title={combined.unpriced ? 'At least one thread in this subtree ran an unpriced model, so this is a floor, not a total.' : 'Including visible descendants'}><span class="sr-only">Including visible descendants: </span>Σ {fmtAmount(combined.cost)}{combined.unpriced ? '+' : ''}</span>{/if}
                    </span>
                  {/if}
                {/each}
              </div>
            {/if}
          {/each}
          <div class="col-span-full" aria-hidden="true" style:height={`${virtualList.bottom}px`}></div>

          <!-- Pinned totals -->
          <div
            class="grid grid-cols-subgrid col-span-full px-5 py-2 items-center border-t border-edge bg-panel font-semibold sticky bottom-0"
          >
            {#each visibleColumns as column (column.id)}
              {#if column.id === 'name'}<span class="section-label">Totals · in view</span>
              {:else if column.id === 'input'}<span class="text-right font-mono text-xs text-ink truncate" title={fmt.format(filteredTokenTotals.input_tokens)}>{formatTokenTotal(filteredTokenTotals.input_tokens)}</span>
              {:else if column.id === 'cached'}<span class="text-right font-mono text-xs text-ink truncate" title={fmt.format(filteredTokenTotals.cached_input_tokens)}>{formatTokenTotal(filteredTokenTotals.cached_input_tokens)}</span>
              {:else if column.id === 'output'}<span class="text-right font-mono text-xs text-ink truncate" title={fmt.format(filteredTokenTotals.output_tokens)}>{formatTokenTotal(filteredTokenTotals.output_tokens)}</span>
              {:else if column.id === 'total'}<span class="text-right font-mono text-xs text-ink truncate" title={fmt.format(filteredTotal)}>{formatTokenTotal(filteredTotal)}</span>
              {:else if column.id === 'cost'}<span class="text-right font-mono text-xs text-accent-cost">{allUsdAvailable ? fmtAmount(costTotal) : 'unavailable'}</span>
              {:else}<span></span>{/if}
            {/each}
          </div>
        </div>
      {/if}
    </div>

    {#if isWide}
      {#if detailShown}
        <!-- The WAI-ARIA window splitter pattern makes this separator interactive. -->
        <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
        <div role="separator" tabindex="0" aria-label="Resize session details" aria-orientation="vertical"
          aria-valuemin={410} aria-valuemax={maxDetailWidth} aria-valuenow={detailWidth}
          class="detail-resizer shrink-0 bg-panel hover:bg-accent focus-visible:bg-accent"
          onpointerdown={(event) => { dragStart = { x: event.clientX, width: detailWidth }; event.currentTarget.setPointerCapture(event.pointerId); }}
          onpointermove={resizeDetails} onpointerup={() => dragStart = null} onpointercancel={() => dragStart = null}
          onkeydown={resizeDetailsKey}></div>
      {/if}
      <div id="session-detail-pane" class="shrink-0 min-h-0 overflow-hidden" style:width={detailShown ? `${detailWidth}px` : '0px'} inert={!detailShown}>
        <div class="h-full flex flex-col" style:width={`${detailWidth}px`}>
          {#if selectedSessionId && !filteredIds.includes(selectedSessionId)}<p class="px-4 py-2 text-ink-muted border-b border-edge">Outside current filter</p>{/if}
          <DetailPane session={selectedSession} detailState={selectedDetailState} onretry={retrySelectedDetails} turnTarget={comparisonTurn}
            childCount={selectedSessionId ? (childCounts.get(selectedSessionId) ?? 0) : 0} onclose={closeDetails} />
        </div>
      </div>
    {/if}
  </div>
  </div>
</div>

{#if sessionContextMenu}
  <SessionContextMenu
    sessionName={sessionContextMenu.sessionName}
    x={sessionContextMenu.x}
    y={sessionContextMenu.y}
    descendantCount={sessionContextMenu.descendantCount}
    includeDescendants={sessionContextMenu.includeDescendants}
    busy={sessionExportBusy}
    error={sessionExportError}
    onincludechange={setSessionExportDescendants}
    onexport={(format) => void exportSession(format)}
    oncompare={() => { executionBoardInitialId = sessionContextMenu!.sessionId; sessionContextMenu = null; }}
    onclose={() => { if (!sessionExportBusy) sessionContextMenu = null; }}
  />
{/if}

<style>
  .sessions-view [hidden] { display: none !important; }
  .workspace-tab { padding: 0.45rem 0.75rem; border-radius: 6px; color: var(--muted); }
  .workspace-tab:hover { background: var(--row-hover); color: var(--text); }
  .workspace-tab[aria-pressed="true"], .workspace-tab[aria-current="page"] { color: var(--text); background: var(--accent-row-bg); font-weight: 600; }
  .workspace-index { width: 180px; }
  .overview-grid { grid-template-columns: minmax(0, 1.8fr) minmax(0, 1fr) minmax(0, 0.9fr); }
  .analytics-content .overview-grid { padding: 0; }
  .detail-resizer { width: 8px; cursor: col-resize; touch-action: none; }
  .session-dialog { position: fixed; inset: 0; margin: 0; width: 100%; max-width: none; height: 100%; max-height: none; padding: 0; border: 0; color: var(--text); background: var(--bg); }
  .session-dialog[open] { display: flex; flex-direction: column; }
  .session-dialog::backdrop { background: rgb(0 0 0 / 0.5); }
  @media (max-width: 1099px) {
    .overview-grid { grid-template-columns: 1fr; }
    .analytics-workspace { flex-direction: column; }
    .workspace-index { width: auto; display: flex; overflow-x: auto; padding: 0.5rem; border-right: 0; border-bottom: 1px solid var(--border); }
    .workspace-index .workspace-tab { width: auto; white-space: nowrap; }
  }
</style>

{#if active && contentSearchSelection}<TranscriptSearch selection={contentSearchSelection} onclose={() => { contentSearchSelection = null; }} />{/if}
{#if executionBoardInitialId}<ExecutionBoard sessions={Array.from(sessionsStore.map.values())} initialId={executionBoardInitialId} onclose={() => { executionBoardInitialId = null; }} />{/if}
{#if !isWide}
  <dialog bind:this={detailDialog} class="session-dialog" aria-label="Session details" oncancel={(event) => { event.preventDefault(); closeDetails(); }}>
    {#if selectedSessionId && !filteredIds.includes(selectedSessionId)}<p class="px-4 py-2 text-ink-muted border-b border-edge">Outside current filter</p>{/if}
    <DetailPane session={selectedSession} detailState={selectedDetailState} onretry={retrySelectedDetails} turnTarget={comparisonTurn}
      childCount={selectedSessionId ? (childCounts.get(selectedSessionId) ?? 0) : 0} onclose={closeDetails} />
  </dialog>
{/if}

{/if}
