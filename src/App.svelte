<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import SessionsView from './components/SessionsView.svelte';
  import SettingsView from './components/SettingsView.svelte';
  import AttentionMonitor from './components/AttentionMonitor.svelte';
  import InstructionsView from './components/InstructionsView.svelte';
  import Filters from './components/Filters.svelte';
  import OrganizationToolbar from './components/OrganizationToolbar.svelte';
  import { organizationStore } from './lib/stores/organization.svelte';
  import type { FilterState } from './components/Filters.svelte';
  import { defaultFilters, type ViewScope } from './lib/sessionProjection';
  import { listSessions, onSessionUpdated, onSessionRemoved, getRates, getConfig, onRatesUpdated, onConfigUpdated, getScanStatus, onScanProgress, getHistoryStatus, onHistoryProgress, onInstructionScanProgress, sessionsInRanges, getQuotaSnapshots, setTrayTotals, onOpenSettings, onTrayProviderSelected, setConfig, getLiveQuotaStatus, onLiveQuotaUpdated } from './lib/ipc';
  import { sessionsStore } from './lib/stores/sessions.svelte';
  import { scanStore } from './lib/stores/scan.svelte';
  import { projectStore } from './lib/stores/projects.svelte';
  import { historyStore } from './lib/stores/history.svelte';
  import { instructionScanStore } from './lib/stores/instructionScan.svelte';
  import { updaterStore } from './lib/stores/updater.svelte';
  import './lib/stores/theme.svelte'; // applies data-theme on import
  import { rates } from './lib/stores/rates';
  import { config } from './lib/stores/config';
  import { defenderActionStore } from './lib/stores/defender.svelte';
  import { defenderReceiptStatus, isWindowsDefenderSurface } from './lib/defenderStatus';
  import { getVersion } from '@tauri-apps/api/app';
  import type { InstructionScanProgress, RateCard, ScanStatus, SessionSummary } from './lib/types';
  import type { UnlistenFn } from '@tauri-apps/api/event';
  import { computeScopedTrayTotals } from './lib/trayTotals';
  import { ambientQuotaLabel } from './lib/ambientTray';
  import { ambient, ambientLabels } from './lib/stores/ambient';
  import { MutationAccumulator, RangeDataCache } from './lib/rangeData';
  import { computeFlushDelay, recordFlush } from './lib/flushCadence';
  import { configurePerformanceTracking, measureAsync, measureNextPaint, measureSync } from './lib/performance';
  import { renderedSessionRows } from './lib/paintContext';
  import { appViews, providerIdForTab, tabIdForProvider, type AppView } from './lib/appViews';
  import { providersStore } from './lib/stores/providers.svelte';
  import { providerAccent } from './lib/providerAccents';

  let activeView: AppView = $state('all');
  let trayProvider = $state('all');
  let settingsVisited = $state(false);
  let settingsRequest = $state<{ section: 'general' | 'integrations' | 'pricing' | 'projects' | 'alerts' | 'diagnostics'; target?: string; revision: number }>();
  let analyticsRequest = $state<{ target: string; revision: number }>();
  let navigationRevision = 0;
  $effect(() => { if (activeView === 'settings') settingsVisited = true; });
  function openSettings(section: NonNullable<typeof settingsRequest>['section'], target?: string): void {
    settingsRequest = { section, target, revision: ++navigationRevision };
    settingsVisited = true;
    activeView = 'settings';
  }
  function openAmbientEvidence(route: import('./lib/types').AmbientRoute): void {
    if (route === 'budgets' || route === 'quota') {
      analyticsRequest = { target: '[data-testid=quota-budgets-panel]', revision: ++navigationRevision };
      activeView = 'all';
      return;
    }
    const targets = { attention: '#attention-settings', provider_status: '#provider-status-settings', retention: '#history-retention-settings' };
    openSettings(route === 'retention' ? 'projects' : 'alerts', targets[route]);
  }
  let appVersion = $state('');
  const appStarted = performance.now();

  $effect(() => {
    void projectStore.observeScanComplete(sessionsReady && scanStore.status.complete);
  });

  // Filter state lives here per view scope so the toolbar can drive the
  // active tab while every sessions view remains mounted. 'all' is always
  // present; a provider's entry is added the first time its descriptor is
  // observed and then persists for the life of the app.
  let organizationFilters = $state<Record<string, { pinned: boolean; tags: string[] }>>({});
  $effect(() => {
    const readiness = historyStore.status.status;
    const keys = [...sessionsStore.map.values()].map(session => session.storage_id);
    untrack(() => {
      if (readiness === 'ready') void organizationStore.syncKeys(keys);
      else organizationStore.invalidate('Private organization requires ready durable history.');
    });
  });

  let filtersByScope = $state<Record<string, FilterState>>({
    all: defaultFilters(),
  });

  $effect(() => {
    for (const descriptor of providersStore.descriptors) {
      if (!(descriptor.id in filtersByScope)) filtersByScope[descriptor.id] = defaultFilters();
    }
  });

  // Tabs are generated from descriptors, so the active scope is just the
  // active view's provider id (identity for every provider except the one
  // legacy short tab id) — except for the two static, non-provider views.
  const activeScope = $derived<ViewScope | null>(
    activeView === 'instructions' || activeView === 'settings' ? null : providerIdForTab(activeView),
  );

  const toolbarSessions = $derived(
    activeScope
      ? [...sessionsStore.map.values()].filter(
          (session) => activeScope === 'all' || session.harness === activeScope,
        )
      : [],
  );

  $effect(() => {
    const current = $config;
    if (activeView === 'instructions' && (!current.instructions_enabled || !current.instructions_tab_visible)) {
      openSettings('integrations');
    }
  });

  async function hideInstructionsTab() {
    const beforeConfig = $config;
    const updated = { ...beforeConfig, instructions_tab_visible: false };
    await setConfig(updated);
    if ($config === beforeConfig) config.set(updated);
    activeView = 'all';
  }

  let trayRefreshGeneration = $state(0);
  let trayTimer: ReturnType<typeof setTimeout> | null = null;
  let trayJobGeneration = 0;
  let trayEpoch = 0;
  let trayProof: { mutation: number; provider: string; day: string; ids: string; history: unknown } | null = null;
  let lastTrayRates: RateCard | null = null;
  let trayQueue: Promise<void> = Promise.resolve();
  const trayCache = new RangeDataCache();
  const trayMutations = new MutationAccumulator();

  // The queue serializes refresh jobs so a drain/plan never runs against a
  // cache that an in-flight fetch hasn't updated yet. A superseded job skips
  // before draining, leaving its pending mutations to the newer job.
  async function runTrayRefresh(generation: number, epoch: number, rateCard: RateCard): Promise<void> {
    if (generation !== trayJobGeneration) return;
    const start = new Date(); start.setHours(0, 0, 0, 0);
    const end = new Date(start); end.setDate(end.getDate() + 1); end.setMilliseconds(-1);
    const trayRange = [{ from: start.toISOString(), to: end.toISOString() }];
    // The day is the only variable in the range, so rollover forces a full fetch.
    const rangesKey = `tray:${trayRange[0].from}|${trayProvider}`;
    const provider = trayProvider;
    const ids = [...sessionsStore.map.values()].filter(s => provider === 'all' || s.harness === provider).map(s => s.storage_id);
    const mutation = sessionsStore.mutationLog.generation;
    const history = historyStore.status;
    const valid = () => sessionsReady && epoch === trayEpoch && generation === trayJobGeneration && mutation === sessionsStore.mutationLog.generation && provider === trayProvider && history === historyStore.status;
    const drained = trayMutations.drain();
    const plan = trayCache.plan({
      rangesKey,
      ids,
      changedIds: drained.changedIds,
      removedIds: drained.removedIds,
    });
    try {
      let results = trayCache.current();
      if (plan.mode === 'full') {
        const fetched = await measureAsync(
          'frontend.tray_range_fetch',
          () => sessionsInRanges(trayRange, ids, ids),
          { sessions: ids.length, fetched: ids.length, mode: 'full' },
        );
        if (epoch !== trayEpoch) return;
      if (!valid()) { trayCache.invalidate(); return; }
        results = trayCache.applyFull(rangesKey, ids, fetched);
      } else if (plan.mode === 'delta') {
        const fetched = await measureAsync(
              'frontend.tray_range_fetch',
              () => sessionsInRanges(trayRange, plan.fetchIds, ids),
              { sessions: ids.length, fetched: plan.fetchIds.length, mode: 'delta' },
            );
        if (epoch !== trayEpoch) return;
      if (!valid()) { trayCache.invalidate(); return; }
        results = trayCache.applyDelta(plan.fetchIds, drained.removedIds, fetched);
      } else {
        await sessionsInRanges(trayRange, [], ids);
        if (epoch !== trayEpoch) return;
      if (!valid()) { trayCache.invalidate(); return; }
      }
      if (!results) return;
      trayProof = { mutation, provider, day: trayRange[0].from, ids: ids.join('|'), history: historyStore.status };

      // Best-effort: a quota-fetch failure must never block the existing
      // token/credit tray update, so it's fetched and formatted (via the
      // same helper the dashboard panel uses) outside the cache/plan path
      // above and defaults to no label on failure.
      let quotaLabel: string | null = null;
      try {
        const [snapshots, live] = await Promise.all([getQuotaSnapshots(), getLiveQuotaStatus()]);
        quotaLabel = ambientQuotaLabel(trayProvider, snapshots, live, Date.now());
      } catch (error) {
        if (epoch !== trayEpoch) return;
      if (!valid()) { trayCache.invalidate(); return; }
        console.error('quota tray label refresh failed:', error);
      }
      if (epoch !== trayEpoch) return;
      if (!valid()) { trayCache.invalidate(); return; }
      const totals = computeScopedTrayTotals(sessionsStore.map.values(), results[0], rateCard, trayProvider, quotaLabel);
      const latest = $ambient?.recent[0];
      await setTrayTotals({ ...totals, provider: trayProvider, recent: latest ? `${latest.provider}: ${ambientLabels[latest.code] ?? "Local alert"}` : "none" });
    } catch (error) {
      if (epoch !== trayEpoch) return;
      if (!valid()) { trayCache.invalidate(); return; }
      trayCache.invalidate(); trayProof = null;
      let quota = 'unavailable';
      try { const [snapshots, live] = await Promise.all([getQuotaSnapshots(), getLiveQuotaStatus()]); quota = ambientQuotaLabel(provider, snapshots, live, Date.now()) ?? 'unavailable'; } catch { /* Cached external observations remain independent of accounting. */ }
      if (!valid()) return;
      const latest = $ambient?.recent[0];
      const recent = latest ? `${latest.provider}: ${ambientLabels[latest.code] ?? "Local alert"}` : "none";
      await setTrayTotals({ tokens: 'unavailable', codex_credits: 'unavailable', codex_api_usd: 'unavailable', claude_usd: 'unavailable', gemini_plan: 'unavailable', antigravity_usd: 'unavailable', quota, provider, recent });
      console.error('tray totals refresh failed:', error);
    }
  }

  $effect(() => {
    void historyStore.status;
    trayMutations.observe(sessionsStore.mutationLog);
    const generation = ++trayJobGeneration;
    const rateCard = $rates;
    void trayRefreshGeneration;
    void trayProvider;
    void $ambient?.recent;
    if (!sessionsReady) {
      trayProof = null;
      trayCache.invalidate();
      if (rateCard) {
        const status = sessionListFailed ? 'unavailable' : 'verifying';
        void setTrayTotals({ tokens: status, codex_credits: status, codex_api_usd: status, claude_usd: status, gemini_plan: status, quota: '', provider: trayProvider }).catch(() => {});
      }
      return;
    }
    const ratesChanged = rateCard !== lastTrayRates;
    lastTrayRates = rateCard;
    let retainRaw = false;
    if (ratesChanged) {
      const previous = trayCache.current();
      trayCache.invalidate();
      trayEpoch += 1;
      const today = new Date(); today.setHours(0, 0, 0, 0);
      const ids = [...sessionsStore.map.values()].filter(s => trayProvider === 'all' || s.harness === trayProvider).map(s => s.storage_id).join('|');
      const rawVerified = trayProof?.mutation === sessionsStore.mutationLog.generation && trayProof.provider === trayProvider && trayProof.day === today.toISOString() && trayProof.ids === ids && trayProof.history === historyStore.status;
      retainRaw = !!previous && !!rateCard && rawVerified;
      if (previous && rateCard && retainRaw) {
        const raw = Object.fromEntries(Object.entries(previous[0]).map(([id, totals]) => [id, { ...totals, pricing: undefined }]));
        const epoch = trayEpoch;
        const latest = $ambient?.recent[0];
        const recent = latest ? `${latest.provider}: ${ambientLabels[latest.code] ?? "Local alert"}` : "none";
        void setTrayTotals({ ...computeScopedTrayTotals(sessionsStore.map.values(), raw, rateCard, trayProvider), provider: trayProvider, recent })
          .catch((error) => { if (epoch === trayEpoch) console.error('tray pricing invalidation failed:', error); });
      }
    }
    if (!rateCard) return;
    const requestEpoch = trayEpoch;
    const latestRecent = $ambient?.recent[0];
    const recentLabel = latestRecent ? `${latestRecent.provider}: ${ambientLabels[latestRecent.code] ?? "Local alert"}` : "none";
    if (!retainRaw) void setTrayTotals({ tokens: 'verifying', codex_credits: 'verifying', codex_api_usd: 'verifying', claude_usd: 'verifying', gemini_plan: 'verifying', antigravity_usd: 'verifying', quota: '', provider: trayProvider, recent: recentLabel }).catch(() => {});
    if (trayTimer !== null) clearTimeout(trayTimer);
    trayTimer = setTimeout(() => {
      trayTimer = null;
      trayQueue = trayQueue
        .then(() => runTrayRefresh(generation, requestEpoch, rateCard))
        .catch(() => {});
    }, ratesChanged ? 0 : 250);
    const now = new Date(); const next = new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1, 0, 0, 1, 0);
    const boundary = setTimeout(() => { trayRefreshGeneration += 1; }, next.getTime() - now.getTime());
    return () => { if (generation === trayJobGeneration) trayJobGeneration++; clearTimeout(boundary); if (trayTimer !== null) clearTimeout(trayTimer); };
  });

  $effect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void onLiveQuotaUpdated(() => { trayRefreshGeneration += 1; }).then((stop) => {
      if (disposed) stop(); else unlisten = stop;
    }).catch(() => {});
    return () => { disposed = true; unlisten?.(); };
  });

  // ---------------------------------------------------------------------------
  // Auto-update: check at startup, then hourly and whenever the window
  // regains focus — the app tends to stay open for days. State lives in
  // updaterStore so Settings can offer a manual check against the same
  // update object.
  // ---------------------------------------------------------------------------
  const UPDATE_CHECK_INTERVAL_MS = 60 * 60 * 1000;
  let updateCheckTimer: ReturnType<typeof setInterval> | null = null;

  function onFocusCheck() {
    void updaterStore.checkNow();
  }

  // ---------------------------------------------------------------------------
  // Defender-exclusion suggestion: Windows scans every session file on read,
  // which usually dominates a slow first load. Offer a one-click, UAC-gated
  // exclusion of the session folders when a scan was slow; fully dismissible.
  // ---------------------------------------------------------------------------
  const SLOW_SCAN_MS = 20_000;
  const DEFENDER_DISMISSED_KEY = 'defenderPromptDismissed';
  const visualScenario = document.documentElement.dataset.visualScenario ?? null;
  const isWindows = isWindowsDefenderSurface(navigator.userAgent, visualScenario);
  let defenderDismissed = $state((() => {
    try { return localStorage.getItem(DEFENDER_DISMISSED_KEY) === '1'; } catch { return false; }
  })());
  const defenderStatus = $derived(defenderReceiptStatus($config));
  const showDefenderConfirmation = $derived(
    defenderActionStore.phase === 'success' && defenderActionStore.origin === 'banner',
  );

  const showDefenderBanner = $derived(
    isWindows &&
      !defenderDismissed &&
      scanStore.status.complete &&
      (scanStore.status.elapsed_ms ?? 0) > SLOW_SCAN_MS &&
      (defenderStatus !== 'current' || showDefenderConfirmation),
  );

  function requestDefenderExclusion() {
    void defenderActionStore.request('banner').catch(() => {});
  }

  function dismissDefenderBanner() {
    defenderDismissed = true;
    try { localStorage.setItem(DEFENDER_DISMISSED_KEY, '1'); } catch { /* ignore storage errors */ }
    defenderActionStore.clearFeedback();
  }

  // During the initial scan, session-updated events arrive by the hundred.
  // Coalesce every id to its last ordered mutation. Removals share the same
  // batch so a pending stale upsert cannot resurrect a removed session.
  type PendingMutation =
    | { kind: 'upsert'; session: SessionSummary }
    | { kind: 'remove' };
  let pendingMutations = new Map<string, PendingMutation>();
  let flushTimer: ReturnType<typeof setTimeout> | null = null;
  let sessionsReady = $state(false);
  let sessionListFailed = $state(false);
  let retrySessionList = $state<() => void>();
  const flushHistory: number[] = [];

  function flushMutations() {
    if (!sessionsReady || pendingMutations.size === 0) return;
    recordFlush(flushHistory, Date.now());
    const batch = pendingMutations;
    pendingMutations = new Map();
    const upserts: SessionSummary[] = [];
    const removals: string[] = [];
    for (const [id, mutation] of batch) {
      if (mutation.kind === 'upsert') upserts.push(mutation.session);
      else removals.push(id);
    }
    const started = performance.now();
    measureSync(
      'frontend.session_batch_apply',
      () => sessionsStore.applyMutations(upserts, removals),
      { sessions: batch.size },
    );
    // Metadata as a thunk, evaluated after the paint rather than now:
    // `rows_rendered` has to describe the paint this measures, and the
    // sessions list re-renders between here and then.
    //
    // Without these two fields, a `session_batch_paint` number is not
    // comparable across runs — it splits into a ~110-140 ms regime with a
    // sessions list on screen and a ~5-6 ms one without, and which regime a
    // recording lands in depends only on which tab the user happened to
    // leave open (issue #184).
    measureNextPaint('frontend.session_batch_paint', started, () => ({
      sessions: batch.size,
      rows_rendered: renderedSessionRows(),
      view: activeView,
    }));
  }

  function scheduleMutationFlush() {
    if (!sessionsReady || flushTimer !== null || pendingMutations.size === 0) return;
    // The window widens under sustained streaming so continuous agent output
    // coalesces into ~1Hz-or-slower paints instead of one per parse.
    flushTimer = setTimeout(() => {
      flushTimer = null;
      flushMutations();
    }, computeFlushDelay(flushHistory, Date.now()));
  }

  function queueUpsert(s: SessionSummary) {
    pendingMutations.set(s.storage_id, { kind: 'upsert', session: s });
    scheduleMutationFlush();
  }

  function queueRemove(id: string) {
    pendingMutations.set(id, { kind: 'remove' });
    scheduleMutationFlush();
  }

  // ---------------------------------------------------------------------------
  // Status bar: watched-root count, freshness of the newest event, rate card.
  // ---------------------------------------------------------------------------
  const watchedRoots = $derived(
    new Set([
      ...$config.session_roots,
      ...$config.archive_roots,
      ...($config.claude_session_roots ?? []),
      ...Object.values($config.providers ?? {}).flatMap((source) => [
        ...source.live_roots,
        ...source.archive_roots,
      ]),
    ].filter(Boolean)).size,
  );

  // A parser-version bump forces one cold rescan of every transcript; say so
  // explicitly rather than leaving the user staring at an unexplained delay.
  const scanningLabel = $derived(
    scanStore.status.cold_reason === 'parse_version_changed'
      ? 'Re-indexing after update'
      : 'Scanning sessions',
  );

  // Shown instead of the scan indicator while the durable-history archive is
  // still opening/migrating (#116): the bulk scan itself waits on that same
  // readiness signal before it starts, so without this the status bar would
  // otherwise sit at "Scanning sessions… 0/0" with no explanation for a
  // possibly multi-second wait on the first launch after an update.
  const historyLabel = $derived(
    historyStore.status.step_total
      ? `Preparing history… step ${historyStore.status.step_index}/${historyStore.status.step_total}`
      : 'Preparing history',
  );

  const instructionScanStatus = $derived(instructionScanStore.status);
  const instructionScanActive = $derived(
    instructionScanStatus !== null &&
      instructionScanStatus.phase !== 'complete' &&
      instructionScanStatus.phase !== 'cancelled',
  );

  function instructionScanLabel(status: InstructionScanProgress): string {
    if (status.phase === 'preparing') return 'Scanning instructions… preparing roots';
    if (status.phase === 'analyzing') {
      return `Scanning instructions… analyzing ${status.files_found.toLocaleString()} files`;
    }
    if (status.roots_total === 0) return 'Scanning instructions…';
    const root = Math.min(status.roots_done + 1, status.roots_total);
    return `Scanning instructions… root ${root}/${status.roots_total} · ${status.entries_visited.toLocaleString()} entries · ${status.files_found.toLocaleString()} files`;
  }

  // Ticks every 5s so "Last event 12s ago" stays fresh without any events.
  let nowTick = $state(Date.now());
  let tickTimer: ReturnType<typeof setInterval> | null = null;

  const lastEventMs = $derived((() => {
    let max = 0;
    for (const s of sessionsStore.map.values()) {
      if (s.lastEventMs > max) max = s.lastEventMs;
    }
    return max;
  })());

  const lastEventLabel = $derived((() => {
    if (lastEventMs === 0) return null;
    const secs = Math.max(0, Math.round((nowTick - lastEventMs) / 1000));
    if (secs < 60) return `${secs}s ago`;
    const mins = Math.floor(secs / 60);
    if (mins < 60) return `${mins}m ago`;
    const hours = Math.floor(mins / 60);
    if (hours < 24) return `${hours}h ago`;
    return new Date(lastEventMs).toLocaleDateString();
  })());

  const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const rateCardLabel = $derived((() => {
    const r = $rates;
    if (!r) return null;
    let label = `Rate card v${r.version}`;
    if (r.fetched_at) {
      const d = new Date(r.fetched_at);
      if (!isNaN(d.getTime())) label += ` · bundled ${MONTHS[d.getUTCMonth()]} ${d.getUTCDate()}`;
    }
    return label;
  })());

  const rateCardNotice = $derived((() => {
    const r = $rates;
    if (!r) return null;
    const now = Date.now();
    const soonMs = 30 * 86_400_000;
    const expiries = [
      ...Object.values(r.flat_rate_expires_at ?? {}),
      ...Object.values(r.floating_model_aliases ?? {}).map((a) => a.expires_at),
    ]
      .map((s) => Date.parse(s))
      .filter((t) => Number.isFinite(t));
    if (expiries.some((t) => t > now && t - now <= soonMs)) return 'Rates expiring soon';
    if (r.fetched_at) {
      const fetched = Date.parse(r.fetched_at);
      if (Number.isFinite(fetched) && now - fetched > 60 * 86_400_000) return 'Rates >60d old';
    }
    return null;
  })());

  let dismissedUpdateVersion = $state<string | null>(null);

  onMount(() => {
    let disposed = false;
    let reloadGeneration = 0;
    let configEventRevision = 0;
    let scanEventRevision = 0;
    let historyEventRevision = 0;
    let ratesEventRevision = 0;
    let terminalScanStatus: ScanStatus | null = null;
    const unlisteners: UnlistenFn[] = [];
    sessionsReady = false;

    function installScanStatus(status: ScanStatus) {
      terminalScanStatus = null;
      if (status.complete) {
        if (!sessionsReady) {
          terminalScanStatus = status;
          return;
        }
        if (flushTimer !== null) {
          clearTimeout(flushTimer);
          flushTimer = null;
        }
        flushMutations();
      }
      scanStore.set(status);
    }

    async function attach(label: string, listener: Promise<UnlistenFn>): Promise<void> {
      try {
        const unlisten = await listener;
        if (disposed) unlisten();
        else unlisteners.push(unlisten);
      } catch (error) {
        console.error(`${label} listener failed:`, error);
      }
    }

    async function reloadSessions(operation: string): Promise<void> {
      const generation = ++reloadGeneration;
      if (flushTimer !== null) {
        clearTimeout(flushTimer);
        flushTimer = null;
      }
      // Finish mutations from the prior source before taking a replacement
      // snapshot; only events arriving during this request are replayed onto it.
      if (sessionsReady) flushMutations();
      sessionsReady = false;
      sessionListFailed = false;
      if (scanStore.status.complete) {
        terminalScanStatus = scanStore.status;
        scanStore.set({ ...terminalScanStatus, complete: false, done: 0 });
      }
      try {
        const sessions = await measureAsync(operation, listSessions);
        if (disposed || generation !== reloadGeneration) return;
        sessionsStore.replaceAll(sessions);
        sessionsReady = true;
        flushMutations();
        if (terminalScanStatus) installScanStatus(terminalScanStatus);
      } catch (error) {
        if (!disposed && generation === reloadGeneration) {
          sessionListFailed = true;
          console.error(`${operation} failed:`, error);
        }
      }
    }

    retrySessionList = () => void reloadSessions('frontend.retry_list_sessions');
    void (async () => {
      // Establish event delivery before taking snapshots. Session mutations
      // remain buffered until the latest snapshot is installed.
      await Promise.all([
        attach('session-updated', onSessionUpdated((session) => {
          if (!disposed) queueUpsert(session);
        })),
        attach('session-removed', onSessionRemoved((id) => {
          if (!disposed) queueRemove(id);
        })),
        attach('scan-progress', onScanProgress((status) => {
          if (disposed) return;
          scanEventRevision += 1;
          installScanStatus(status);
        })),
        attach('history-progress', onHistoryProgress((status) => {
          if (disposed) return;
          historyEventRevision += 1;
          historyStore.set(status);
          if (status.status === 'ready') void reloadSessions('frontend.history_list_sessions');
        })),
        attach('instruction-scan-progress', onInstructionScanProgress((status) => {
          if (!disposed) instructionScanStore.set(status);
        })),
        attach('rates-updated', onRatesUpdated((card) => {
          if (disposed) return;
          ratesEventRevision += 1;
          rates.set(card);
        })),
        attach('config-updated', onConfigUpdated((newConfig) => {
          if (disposed) return;
          configEventRevision += 1;
          const previous = $config;
          const sourcesChanged = JSON.stringify([
            previous.session_roots,
            previous.archive_roots,
            previous.session_index_path,
            previous.claude_session_roots,
            previous.providers ?? {},
          ]) !== JSON.stringify([
            newConfig.session_roots,
            newConfig.archive_roots,
            newConfig.session_index_path,
            newConfig.claude_session_roots,
            newConfig.providers ?? {},
          ]);
          const instructionSourcesChanged =
            previous.instructions_enabled !== newConfig.instructions_enabled ||
            JSON.stringify(previous.instruction_roots) !== JSON.stringify(newConfig.instruction_roots);
          config.set(newConfig);
          if (instructionSourcesChanged) instructionScanStore.clearCurrent();
          configurePerformanceTracking(newConfig.performance_tracking_enabled);
          if (sourcesChanged) void reloadSessions('frontend.config_list_sessions');
        })),
        attach('tray-provider-selected', onTrayProviderSelected(provider => {
          const allowed = new Set(['all', 'codex', 'claude_code', 'gemini_cli', 'antigravity', ...providersStore.descriptors.map(d => d.id)]);
          if (!disposed && allowed.has(provider)) { trayProvider = provider; trayEpoch++; trayRefreshGeneration++; }
        })),
        attach('open-settings', onOpenSettings(() => {
          if (!disposed) openSettings('general');
        })),
      ]);
      if (disposed) return;

      const configRevision = configEventRevision;
      try {
        const cfg = await getConfig();
        if (!disposed && configRevision === configEventRevision) {
          config.set(cfg);
          configurePerformanceTracking(cfg.performance_tracking_enabled);
        }
      } catch (error) {
        console.error('getConfig failed:', error);
      }
      if (disposed) return;

      const scanRevision = scanEventRevision;
      const historyRevision = historyEventRevision;
      const rateRevision = ratesEventRevision;
      await Promise.allSettled([
        reloadSessions('frontend.initial_list_sessions'),
        providersStore.init(),
        measureAsync('frontend.initial_scan_status', getScanStatus).then((status) => {
          if (!disposed && scanRevision === scanEventRevision) installScanStatus(status);
        }).catch((error) => console.error('getScanStatus failed:', error)),
        measureAsync('frontend.initial_history_status', getHistoryStatus).then((status) => {
          if (!disposed && historyRevision === historyEventRevision) historyStore.set(status);
        }).catch((error) => console.error('getHistoryStatus failed:', error)),
        measureAsync('frontend.initial_rates', getRates).then((card) => {
          if (!disposed && rateRevision === ratesEventRevision) rates.set(card);
        }).catch((error) => console.error('getRates failed:', error)),
      ]);
      if (disposed) return;

      void getVersion().then((version) => {
        if (!disposed) appVersion = version;
      }).catch(() => {});
      void updaterStore.checkNow();
      updateCheckTimer = setInterval(() => void updaterStore.checkNow(), UPDATE_CHECK_INTERVAL_MS);
      window.addEventListener('focus', onFocusCheck);
      tickTimer = setInterval(() => (nowTick = Date.now()), 5000);
      measureNextPaint('frontend.app_ready', appStarted, { sessions: sessionsStore.map.size });
    })();

    return () => {
      disposed = true;
      reloadGeneration += 1;
      sessionsReady = false;
      pendingMutations.clear();
      if (flushTimer !== null) {
        clearTimeout(flushTimer);
        flushTimer = null;
      }
      if (updateCheckTimer !== null) clearInterval(updateCheckTimer);
      if (tickTimer !== null) clearInterval(tickTimer);
      window.removeEventListener('focus', onFocusCheck);
      for (const unlisten of unlisteners) unlisten();
    };
  });

  const tabClass = (isActive: boolean, fill: string) =>
    `px-4 py-[5px] rounded-md text-xs transition-colors ${
      isActive ? `${fill} text-white font-semibold` : 'text-ink-muted hover:text-ink font-normal'
    }`;
</script>

<div
  class="flex flex-col h-screen bg-app text-ink text-[13px] {providerAccent(activeScope ?? 'codex').accentClass ?? 'accent-codex'}"
  data-visual-scenario={visualScenario ?? undefined}
>
  <!-- Update banner -->
  {#if updaterStore.available && dismissedUpdateVersion !== updaterStore.available.version}
    <div class="flex items-center justify-center gap-3 px-4 py-1.5 bg-chrome border-b border-edge text-xs text-ink-2 shrink-0">
      {#if updaterStore.phase === 'installing'}
        <span>
          Downloading v{updaterStore.available.version}…
          {#if updaterStore.total > 0}
            {Math.min(100, Math.round((updaterStore.progress / updaterStore.total) * 100))}%
          {/if}
        </span>
      {:else}
        <span>Version {updaterStore.available.version} is available.</span>
        <button
          onclick={() => void updaterStore.install()}
          class="px-2.5 py-0.5 rounded-lg bg-accent-tab text-white text-xs font-medium hover:opacity-90 transition-opacity"
        >
          Update &amp; restart
        </button>
        <button
          onclick={() => (dismissedUpdateVersion = updaterStore.available?.version ?? null)}
          class="px-2 py-0.5 rounded-sm text-xs text-ink-muted hover:text-ink transition-colors"
        >
          Later
        </button>
        {#if updaterStore.phase === 'error'}
          <span class="text-xs text-red-400">Install failed — see console; you can retry.</span>
        {/if}
      {/if}
    </div>
  {/if}

  <!-- Defender-exclusion suggestion (Windows, slow scan only) -->
  {#if showDefenderBanner}
    <div class="flex flex-wrap items-center justify-center gap-x-3 gap-y-1 px-4 py-1.5 bg-chrome border-b border-edge text-xs text-ink-2 shrink-0">
      {#if defenderActionStore.phase === 'pending'}
        <span role="status" aria-live="polite">Waiting for approval and Windows Defender verification…</span>
      {:else if showDefenderConfirmation}
        <span role="status" aria-live="polite">Verified — the existing session folders are excluded. Future scans can use the change.</span>
        <button onclick={dismissDefenderBanner} class="px-2 py-0.5 rounded-sm text-xs text-ink-muted hover:text-ink transition-colors">Done</button>
      {:else}
        <span>
          That scan took {Math.round((scanStore.status.elapsed_ms ?? 0) / 1000)}s — antivirus scanning of session files is usually the biggest cost.
          You can exclude your session folders (Codex, Claude Code, Gemini CLI &amp; Antigravity data) from Windows Defender.
        </span>
        <button
          onclick={requestDefenderExclusion}
          class="px-2.5 py-0.5 rounded-lg bg-card border border-edge text-ink text-xs font-medium hover:bg-app transition-colors"
          title="Opens a Windows administrator prompt; excluded folders are no longer scanned for threats"
        >
          Add exclusions…
        </button>
        <button onclick={dismissDefenderBanner} class="px-2 py-0.5 rounded-sm text-xs text-ink-muted hover:text-ink transition-colors">No thanks</button>
        {#if defenderActionStore.phase === 'error' && defenderActionStore.origin === 'banner'}
          <span class="text-xs text-red-400" role="alert">{defenderActionStore.error}</span>
        {/if}
      {/if}
    </div>
  {/if}

  <!-- Toolbar -->
  <header class="flex items-center gap-5 px-4 h-12 bg-chrome border-b border-edge shrink-0 max-[1100px]:flex-wrap max-[1100px]:h-auto max-[1100px]:py-2 max-[1100px]:gap-y-2">
    <!-- Gauge-O wordmark. The ring/hub follow the text color; the needle is
         always brand orange (#e8935a). -->
    <span class="font-bold text-[15px] tracking-[-0.015em] leading-none text-ink whitespace-nowrap">
      <svg width="12.5" height="12.5" viewBox="0 0 96 96" class="align-[-1px] mr-[0.5px] inline" aria-hidden="true">
        <circle cx="48" cy="48" r="38" fill="none" stroke="currentColor" stroke-width="14" stroke-dasharray="4.6 5.8"/>
        <line x1="41" y1="55" x2="80.9" y2="15.1" stroke="#e8935a" stroke-width="10" stroke-linecap="round"/>
        <circle cx="48" cy="48" r="10" fill="currentColor"/>
      </svg><span class="sr-only">O</span>dometer
      {#if appVersion}
        <span class="ml-1 text-[10px] font-mono font-normal text-ink-faint align-middle">v{appVersion}</span>
      {/if}
    </span>

    <nav class="flex shrink-0 max-w-full overflow-x-auto bg-app rounded-lg p-[2px] gap-[2px] border border-edge" aria-label="Views">
      {#each appViews(providersStore.descriptors) as view (view.id)}
        {#if view.id !== 'instructions' || ($config.instructions_enabled && $config.instructions_tab_visible)}
          <button class={tabClass(activeView === view.id, providerAccent(providerIdForTab(view.id)).tabFill)} aria-current={activeView === view.id ? 'page' : undefined} onclick={() => (activeView = view.id)}>
            {view.label}
          </button>
        {/if}
      {/each}
    </nav>

    {#if activeScope}
      <div class="ml-auto flex items-center gap-1 max-[1100px]:basis-full max-[1100px]:justify-end">
        {#key activeScope}
          <OrganizationToolbar scope={activeScope} filters={filtersByScope[activeScope] ?? defaultFilters()}
            pinnedOnly={organizationFilters[activeScope]?.pinned ?? false}
            selectedTags={organizationFilters[activeScope]?.tags ?? []}
            scopes={['all', ...providersStore.descriptors.map(provider => provider.id)]}
            onchange={(pinned, tags) => { if (activeScope) organizationFilters[activeScope] = { pinned, tags }; }}
            onrestore={(scope, filters, pinned, tags) => {
              filtersByScope[scope] = filters; organizationFilters[scope] = { pinned, tags };
              activeView = scope === 'all' ? 'all' : tabIdForProvider(scope);
            }} />
          <Filters
            filters={filtersByScope[activeScope] ?? defaultFilters()}
            sessions={toolbarSessions}
            onchange={(f) => { if (activeScope) filtersByScope[activeScope] = f; }}
          />
        {/key}
      </div>
    {/if}
  </header>

  <AttentionMonitor onOpen={openAmbientEvidence} />

  <!-- Main content. Harness views stay mounted so filters/sort survive tab switches. -->
  <main class="flex-1 overflow-hidden">
    {#if !sessionsReady && activeScope}
      <div class="p-5 text-sm">
        {#if sessionListFailed}
          <p role="alert">Session list unavailable. <button class="ml-2 underline" onclick={retrySessionList}>Retry session list</button></p>
        {:else}
          <p role="status">Loading session list…</p>
        {/if}
      </div>
    {/if}
    <div class="h-full {sessionsReady && activeView === 'all' ? '' : 'hidden'}">
      <SessionsView
        harness="all"
        {analyticsRequest}
        active={sessionsReady && activeView === 'all'}
        filters={filtersByScope.all}
        pinnedOnly={organizationFilters.all?.pinned ?? false}
        organizationTags={organizationFilters.all?.tags ?? []}
        onfilterschange={(f) => (filtersByScope.all = f)}
      />
    </div>
    {#each providersStore.descriptors as descriptor (descriptor.id)}
      <div class="h-full {providerAccent(descriptor.id).accentClass ?? ''} {sessionsReady && activeScope === descriptor.id ? '' : 'hidden'}">
        <SessionsView
          harness={descriptor.id}
          active={sessionsReady && activeScope === descriptor.id}
          filters={filtersByScope[descriptor.id] ?? defaultFilters()}
          pinnedOnly={organizationFilters[descriptor.id]?.pinned ?? false}
          organizationTags={organizationFilters[descriptor.id]?.tags ?? []}
          onfilterschange={(f) => (filtersByScope[descriptor.id] = f)}
        />
      </div>
    {/each}
    {#if activeView === 'instructions'}
      <InstructionsView onhide={hideInstructionsTab} />
    {/if}
    {#if settingsVisited}
      <div class="h-full" hidden={activeView !== 'settings'}>
        <SettingsView active={activeView === 'settings'} request={settingsRequest} onAmbientEvidence={openAmbientEvidence} onopeninstructions={() => (activeView = 'instructions')} />
      </div>
    {/if}
  </main>

  <!-- Status bar -->
  <footer class="flex items-center gap-4 px-4 h-7 bg-chrome border-t border-edge text-[11px] text-ink-faint shrink-0">
    {#if historyStore.status.status === 'pending'}
      <span class="flex items-center gap-1.5" role="status">
        <svg class="w-3 h-3 animate-spin" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <circle cx="12" cy="12" r="10" stroke="currentColor" stroke-opacity="0.25" stroke-width="4" />
          <path d="M22 12a10 10 0 0 0-10-10" stroke="currentColor" stroke-width="4" stroke-linecap="round" />
        </svg>
        {historyLabel}
      </span>
    {:else if historyStore.status.status === 'unavailable' || historyStore.status.coverage_complete === false}
      <button class="text-amber-500 hover:underline" onclick={() => openSettings('projects', '#history-retention-settings')}>
        {historyStore.status.status === 'unavailable' ? 'History unavailable — recovery settings' : 'Historical coverage incomplete — history settings'}
      </button>
    {:else if sessionListFailed}
      <span>Session list unavailable</span>
    {:else if !sessionsReady || !scanStore.status.complete}
      <span class="flex items-center gap-1.5" role="status">
        <svg class="w-3 h-3 animate-spin" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <circle cx="12" cy="12" r="10" stroke="currentColor" stroke-opacity="0.25" stroke-width="4" />
          <path d="M22 12a10 10 0 0 0-10-10" stroke="currentColor" stroke-width="4" stroke-linecap="round" />
        </svg>
        {#if scanStore.status.total > 0}
          {scanningLabel}… {scanStore.status.done}/{scanStore.status.total} files
        {:else}
          {scanningLabel}…
        {/if}
      </span>
    {:else}
      <span class="flex items-center gap-[5px]">
        <span class="w-1.5 h-1.5 rounded-full bg-pos"></span>
        Watching {watchedRoots} {watchedRoots === 1 ? 'root' : 'roots'}
      </span>
    {/if}
    {#if instructionScanActive && instructionScanStatus}
      <span class="flex items-center gap-1.5 min-w-0" role="status">
        <svg class="w-3 h-3 animate-spin shrink-0" viewBox="0 0 24 24" fill="none" aria-hidden="true">
          <circle cx="12" cy="12" r="10" stroke="currentColor" stroke-opacity="0.25" stroke-width="4" />
          <path d="M22 12a10 10 0 0 0-10-10" stroke="currentColor" stroke-width="4" stroke-linecap="round" />
        </svg>
        <span class="truncate">{instructionScanLabel(instructionScanStatus)}</span>
      </span>
    {/if}
    {#if lastEventLabel}
      <span>Last event {lastEventLabel}</span>
    {/if}
    {#if rateCardLabel}
      <span class="ml-auto flex items-center gap-2 font-mono">
        {#if rateCardNotice}
          <button
            type="button"
            onclick={() => openSettings('pricing')}
            class="px-1.5 py-px rounded-full text-[10px] font-sans font-semibold bg-amber-500/15 text-amber-500 border border-amber-500/30 hover:opacity-90"
            title="Review bundled rate card and upcoming expiries in Settings → Pricing"
          >{rateCardNotice}</button>
        {/if}
        <span>{rateCardLabel}</span>
      </span>
    {/if}
  </footer>
</div>
