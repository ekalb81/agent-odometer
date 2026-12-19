<script lang="ts">
  import { accountingUnavailable } from '../lib/accountingAvailability';
  import { onMount } from 'svelte';
  import { getWidgetSettings, getWidgetSnapshot, onWidgetSettingsUpdated, onWidgetDataChanged, onRatesUpdated } from '../lib/ipc';
  import { formatCredits } from '../lib/currency';
  import { formatRelativeAge, formatShortDateTime } from '../lib/format';
  import { themeStore } from '../lib/stores/theme.svelte';
  import type { WidgetSettings, WidgetSnapshot } from '../lib/types';
  void themeStore;
  let settings = $state<WidgetSettings | null>(null);
  let snapshot = $state<WidgetSnapshot | null>(null);
  let error = $state<string | null>(null);
  let pending = $state(false);
  let generation = 0; let alive = true; let busy = false;
  let scheduled: ReturnType<typeof setTimeout> | null = null;
  let interval: ReturnType<typeof setInterval> | null = null;
  let lastRead = 0;
  let settingsGeneration = 0;
  const labels: Record<string, string> = { codex: 'Codex', claude_code: 'Claude Code', gemini_cli: 'Gemini CLI', antigravity: 'Antigravity' };
  const windowLabels: Record<string, string> = { burst: '5-hour window', weekly: 'Weekly window' };
  function windowTitle(kind: string): string { return windowLabels[kind] ?? kind.replaceAll('_', ' '); }
  function isPast(iso: string | null): boolean { if (!iso) return false; const t = Date.parse(iso); return Number.isFinite(t) && t < Date.now(); }
  function usedBarPct(used: number | null, remaining: number | null, unit: string): number | null {
    if (unit === 'percent' && used !== null) return Math.max(0, Math.min(100, used));
    if (unit === 'percent' && remaining !== null) return Math.max(0, Math.min(100, 100 - remaining));
    if (used !== null && remaining !== null && used + remaining > 0) return Math.max(0, Math.min(100, (used / (used + remaining)) * 100));
    return null;
  }
  function stopTimers() { if (scheduled) clearTimeout(scheduled); if (interval) clearInterval(interval); scheduled = null; interval = null; }
  function configure(next: WidgetSettings) {
    if (!alive) return;
    settingsGeneration++;
    generation++; settings = next; snapshot = null; error = null; pending = false; stopTimers();
    if (!next.preferences.visible) return;
    void refresh(); interval = setInterval(() => invalidate(), 60_000);
  }
  function invalidate(clearPrices = false) {
    if (!alive || !settings?.preferences.visible) return;
    generation++; pending = true;
    if (!clearPrices && snapshot?.usage) snapshot = null;
    if (clearPrices && snapshot?.usage) snapshot = { ...snapshot, usage: { ...snapshot.usage, plan_amount: null, api_amount_usd: null } };
    if (!settings?.preferences.visible || scheduled) return;
    const wait = Math.max(0, Math.min(5_000, 5_000 - (Date.now() - lastRead)));
    scheduled = setTimeout(() => { scheduled = null; void refresh(); }, wait);
  }
  async function refresh() {
    if (!settings?.preferences.visible || !alive) return;
    if (busy) { invalidate(); return; }
    busy = true; lastRead = Date.now(); const request = generation;
    try {
      const next = await getWidgetSnapshot();
      if (alive && request === generation && next.settings.revision === settings.revision) {
        snapshot = next; error = null; pending = false;
      }
    } catch (reason) { if (alive && request === generation) { if (settings.preferences.kind === 'usage') { snapshot = null; error = accountingUnavailable(reason); } else error = 'Local snapshot unavailable. Previous quota observations remain dated.'; pending = false; } }
    finally { busy = false; if (alive && request !== generation && settings?.preferences.visible && !scheduled) invalidate(); }
  }
  onMount(() => {
    const unsubscribers: (() => void)[] = [];
    const retain = (unsubscribe: () => void) => { if (alive) unsubscribers.push(unsubscribe); else unsubscribe(); };
    const initialSettingsGeneration = settingsGeneration;
    void Promise.all([
      onWidgetSettingsUpdated(configure).then(retain),
      onWidgetDataChanged(() => invalidate()).then(all => all.forEach(retain)),
      onRatesUpdated(() => invalidate(true)).then(retain),
    ]).then(() => alive ? getWidgetSettings() : null).then(value => { if (alive && value && initialSettingsGeneration === settingsGeneration) configure(value); })
      .catch(() => { if (alive && initialSettingsGeneration === settingsGeneration) error = 'Widget settings unavailable. Configure the widget in Odometer Settings.'; });
    return () => { alive = false; generation++; stopTimers(); unsubscribers.forEach(fn => fn()); };
  });
</script>

<main class="widget bg-panel text-ink" aria-label="Local quota and usage widget">
  <header><strong>Odometer</strong><span>Local widget</span></header>
  <p class="subtitle text-ink-muted">{settings ? labels[settings.preferences.provider] : 'Loading settings…'} · {settings?.preferences.kind === 'usage' ? 'Local session usage' : 'Quota observations'}</p>
  <div class="widget-body">
  {#if settings && !settings.preferences.visible}<p>Widget disabled. Enable it in Odometer Settings.</p>{/if}
  {#if error}<p role="alert" class="text-amber-500">{error}</p>{/if}
  {#if pending}<p role="status" class="text-ink-muted">Local updates pending…</p>{/if}
  {#if !snapshot && settings?.preferences.visible && !error}<p role="status">Loading local snapshot…</p>{/if}
  {#if snapshot}
    {#if snapshot.quota}
      <p class="meta text-ink-faint">{snapshot.quota.provenance === 'live_provider' ? 'Saved consented provider observation' : 'Local transcript observation; account unattributed'}</p>
      {#if snapshot.quota.unavailable}<p>No usable quota observation: {snapshot.quota.unavailable.replaceAll('_', ' ')}.</p>{/if}
      {#each snapshot.quota.windows as window}
        {@const resetPassed = isPast(window.resets_at)}
        {@const muted = window.stale || resetPassed}
        {@const pct = usedBarPct(window.used, window.remaining, window.unit)}
        <section class="bg-card border border-edge rounded-md">
          <div class="card-head">
            <h2>{windowTitle(window.kind)}</h2>
            {#if window.stale}<span class="stale-pill">Stale · {formatRelativeAge(window.observed_at)}</span>{/if}
          </div>
          {#if window.unavailable}<p>Unavailable · {window.unavailable.replaceAll('_', ' ')}</p>
          {:else if window.unlimited}<p class="value">Unlimited</p>
          {:else}
            <p class="value" class:muted={muted}>{window.remaining === null ? 'Remaining unavailable' : `${window.remaining.toLocaleString(undefined, { maximumFractionDigits: 1 })}${window.unit === 'percent' ? '%' : ' credits'} left`}</p>
            {#if pct !== null}<div class="bar-track" aria-hidden="true"><div class="bar-fill" class:bar-stale={muted} style:width={`${pct}%`}></div></div>{/if}
            <p class="meta">{window.used === null ? 'Used unavailable' : `${window.used.toLocaleString(undefined, { maximumFractionDigits: 1 })}${window.unit === 'percent' ? '%' : ' credits'} used`}</p>
          {/if}
          <p class="meta text-ink-faint">Observed {formatShortDateTime(window.observed_at)}</p>
          <p class="meta text-ink-faint">Reset: {window.resets_at ? `${formatShortDateTime(window.resets_at)}${resetPassed ? ` (passed ${formatRelativeAge(window.resets_at)} — likely reset)` : ''}` : 'not recorded'}</p>
        </section>
      {/each}
      {#if snapshot.quota.windows_omitted}<p class="meta">{snapshot.quota.windows_omitted} further windows omitted; see the main dashboard.</p>{/if}
    {/if}
    {#if snapshot.usage}
      {@const usage = snapshot.usage}
      <section class="bg-card border border-edge rounded-md">
        <h2>Cumulative local usage</h2>
        <p class="value">{usage.total_tokens.toLocaleString()} tokens</p>
        <p class="meta">{usage.session_count} available-source sessions · retained missing sources excluded</p>
        {#if !usage.scan_complete}<p class="meta text-amber-500">Partial snapshot: local scan is still preparing or incomplete.</p>{/if}
        <p class="meta">Plan estimate: {usage.plan_amount === null ? 'unavailable' : formatCredits(usage.plan_amount, usage.plan_currency)}</p>
        <p class="meta">API base reference: {usage.api_amount_usd === null ? 'unavailable' : formatCredits(usage.api_amount_usd, 'USD')}</p>
        {#if usage.estimate_partial}<p class="meta text-amber-500">Partial or fallback estimate; see main dashboard.</p>{/if}
        <p class="meta text-ink-faint">Latest activity: {usage.latest_activity_at ? formatShortDateTime(usage.latest_activity_at) : 'none'}</p>
        <p class="meta text-ink-faint">Cumulative usage (no reset window)</p>
      </section>
    {/if}
    <p class="meta text-ink-faint">Updated {formatShortDateTime(snapshot.computed_at)}</p>
  {/if}
  </div>
  <footer class="text-ink-faint">Local evidence only · configure or hide in Odometer → Settings.</footer>
</main>

<style>
  .widget { height: 100vh; display: flex; flex-direction: column; padding: 10px 12px; font-size: 11px; overflow-wrap: anywhere; box-sizing: border-box; }
  header { display: flex; justify-content: space-between; align-items: baseline; gap: 8px; flex-shrink: 0; } header strong { font-size: 15px; } header span { color: var(--muted); font-size: 10px; }
  .subtitle { margin: 2px 0 6px; font-size: 11px; flex-shrink: 0; }
  .widget-body { flex: 1; min-height: 0; overflow-y: auto; padding-right: 2px; }
  p { margin: 4px 0; } .meta { font-size: 10.5px; margin: 3px 0; }
  section { margin: 6px 0; padding: 8px 10px; }
  .card-head { display: flex; align-items: center; justify-content: space-between; gap: 6px; flex-wrap: wrap; }
  h2 { font-weight: 600; font-size: 12px; margin: 0; }
  .value { font-size: 18px; font-weight: 600; line-height: 1.25; margin: 3px 0 5px; font-variant-numeric: tabular-nums; }
  .value.muted { color: var(--muted); font-weight: 500; }
  .stale-pill { font-size: 10px; font-weight: 600; padding: 1px 6px; border-radius: 999px; background: rgba(217, 119, 6, 0.14); color: #d97706; border: 1px solid rgba(217, 119, 6, 0.3); }
  :global(:root[data-theme='light']) .stale-pill { color: #9a4d00; }
  .bar-track { height: 5px; border-radius: 999px; background: var(--track); overflow: hidden; margin: 4px 0; }
  .bar-fill { height: 100%; border-radius: 999px; background: var(--accent, #2b58c9); }
  .bar-fill.bar-stale { background: var(--muted); opacity: 0.65; }
  footer { margin-top: 6px; padding-top: 4px; border-top: 1px solid var(--border); font-size: 10px; flex-shrink: 0; }
</style>
