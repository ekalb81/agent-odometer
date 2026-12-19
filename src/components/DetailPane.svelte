<script lang="ts">
  import type { PricedSurface, PricingBasis, Session } from '../lib/types';
  import { tick } from 'svelte';
  import { costIsUnmeasured, sessionName } from '../lib/sessionProjection';
  import { rates } from '../lib/stores/rates';
  import { formatCredits, harnessCurrency } from '../lib/currency';
  import ConvertedCost from './ConvertedCost.svelte';
  import { onDestroy } from 'svelte';
  import { openUrl } from '@tauri-apps/plugin-opener';
  import { formatCompactTokens, formatShortDate, formatShortDateTime, formatTimeOnly, safeHttpsUrl } from '../lib/format';
  import { openTaskInChatGPT, revealInFileManager } from '../lib/ipc';
  import { providersStore } from '../lib/stores/providers.svelte';
  import { projectStore } from '../lib/stores/projects.svelte';
  import {
    findingAvoidableCalls,
    findingConfidence,
    groupOptimizationFindings,
    summarizeOptimizationFindings,
  } from '../lib/optimization';
  import Sparkline from './Sparkline.svelte';
  import ToolCatalog from './ToolCatalog.svelte';
  import TranscriptInspector from './TranscriptInspector.svelte';
  import TranscriptExport from './TranscriptExport.svelte';
  import TranscriptHandoff from './TranscriptHandoff.svelte';
  import TranscriptSearch from './TranscriptSearch.svelte';
  import ContextExplanation from './ContextExplanation.svelte';
  import SessionProjectEditor from './SessionProjectEditor.svelte';
  import SessionOrganizationEditor from './SessionOrganizationEditor.svelte';

  interface Props {
    session: Session | null;
    /** Subagent sessions spawned by this one (for the "N subagents" pill). */
    childCount?: number;
    detailState?: 'empty' | 'loading' | 'updating' | 'error' | 'ready';
    onretry?: () => void;
    onclose: () => void;
    /** Stable source record target for search/bookmark navigation. */
    transcriptAnchor?: string | null;
    turnTarget?: { sessionId: string; turnId: string } | null;
  }

  let { session, childCount = 0, detailState = 'empty', onretry = () => {}, onclose, transcriptAnchor = null, turnTarget = null }: Props = $props();
  let inspectorOpen = $state(false);
  let exportOpen = $state(false);
  let handoffOpen = $state(false);
  let contentSearchOpen = $state(false);
  let contextOpen = $state(false);
  let contextAnchor = $state<string | null>(null);
  let pane: HTMLDivElement | undefined;


  const numFmt = new Intl.NumberFormat();
  const pctFmt = new Intl.NumberFormat(undefined, { maximumFractionDigits: 0 });
  const fmtCredit = (amount: number) =>
    formatCredits(
      amount,
      session && $rates ? harnessCurrency($rates, session.harness) : ($rates?.currency ?? 'credits'),
    );

  /** Whether this session's provider supports opening its transcript via a
   *  native deep link. Only Codex does today; capability-driven so a future
   *  provider with its own deep link does not require another id check. */
  const hasDeepLink = $derived(
    session ? (providersStore.byId(session.harness)?.deep_link ?? false) : false,
  );

  function fmt(n: number): string {
    return numFmt.format(n);
  }

  function fmtK(n: number): string {
    return n >= 1000 ? `${Math.round(n / 1000)}k` : String(n);
  }

  function fmtDatetime(iso: string): string {
    return formatShortDateTime(iso);
  }

  function fmtTime(iso: string | null): string {
    return formatTimeOnly(iso);
  }

  function fmtPricingWindow(from: string, to: string | null): string {
    return `Effective ${formatShortDate(from, true)} – ${to ? formatShortDate(to, true) : 'present'}`;
  }

  const TIER_LABELS: Record<string, string> = {
    standard: 'Standard',
    priority: 'Fast (2×)',
    fast: 'Fast',
    ultrafast: 'Ultrafast',
  };
  const ORIGIN_LABELS: Record<string, string> = {
    codex_cli_rs: 'Codex CLI',
    codex_exec: 'Codex Exec',
    exec: 'Exec',
    cli: 'CLI',
    desktop: 'Desktop app',
  };
  function formatTier(tier: string): string {
    return TIER_LABELS[tier.toLowerCase()] ?? tier.replaceAll('_', ' ');
  }
  function formatOrigin(value: string): string {
    return ORIGIN_LABELS[value.toLowerCase()] ?? value.replaceAll('_', ' ');
  }
  function billingDisclaimer(harness: string): string {
    if (harness === 'codex') return 'not a claim about Codex or ChatGPT subscription billing.';
    if (harness === 'claude_code') return 'not a claim about Claude subscription or API billing.';
    if (harness === 'gemini_cli' || harness === 'antigravity') return 'not a claim about Google AI subscription or API billing.';
    return 'not a claim about provider subscription or API billing.';
  }

  function fmtDurationMs(ms: number | null): string {
    if (ms == null) return '—';
    if (ms < 1000) return `${ms} ms`;
    const roundedTenths = Math.round(ms / 100);
    if (roundedTenths < 600) return `${(roundedTenths / 10).toFixed(1)}s`;
    const totalSeconds = Math.round(ms / 1000);
    const totalMinutes = Math.floor(totalSeconds / 60);
    if (totalMinutes < 60) return `${totalMinutes}m ${totalSeconds % 60}s`;
    const hours = Math.floor(totalMinutes / 60);
    return `${hours}h ${totalMinutes % 60}m`;
  }

  const sessionDuration = $derived(
    session
      ? fmtDurationMs(new Date(session.last_event_at).getTime() - new Date(session.started_at).getTime())
      : '—',
  );

  const isSubagent = $derived(
    Boolean(session && (session.parent_thread_id || session.agent_path || session.source === 'subagent')),
  );
  const sourceMissing = $derived(session?.source_availability === 'missing');

  // Newest turn first.
  const turnsDesc = $derived(session ? [...session.turns].sort((a, b) => b.index - a.index) : []);
  const turnsAsc = $derived(session ? [...session.turns].sort((a, b) => a.index - b.index) : []);
  const findingGroups = $derived(
    session ? groupOptimizationFindings(session.optimization_findings ?? []) : [],
  );
  const findingSummary = $derived(
    summarizeOptimizationFindings(session?.optimization_findings ?? []),
  );
  const detailProjectLabel = $derived(
    session ? (projectStore.forSession(session)?.label ?? session.project_label) : null,
  );
  const turnIndexById = $derived(
    new Map((session?.turns ?? []).map((turn) => [turn.turn_id, turn.index])),
  );

  let expandedTurn = $state<string | null>(null);
  function toggleTurn(id: string) {
    expandedTurn = expandedTurn === id ? null : id;
  }

  let copyTimer: ReturnType<typeof setTimeout> | null = null;
  onDestroy(() => {
    if (copyTimer !== null) clearTimeout(copyTimer);
  });

  function turnElement(id: string) {
    return Array.from(pane?.querySelectorAll<HTMLElement>('[data-turn-row]') ?? []).find(row => row.id === `turn-${id}`);
  }

  function focusFindingTurn(id: string) {
    expandedTurn = id;
    void tick().then(() => turnElement(id)?.scrollIntoView?.({ behavior: 'smooth', block: 'start' }));
  }
  // Collapse the expanded turn when switching sessions — but not on live
  // refreshes of the same session, which replace the object while it's busy.
  let lastSessionId: string | null = null;
  $effect(() => {
    const id = session?.storage_id ?? null;
    if (id !== lastSessionId) {
      lastSessionId = id;
      expandedTurn = null;
      inspectorOpen = !!transcriptAnchor;
      exportOpen = false;
      handoffOpen = false;
      contentSearchOpen = false;
      contextOpen = false;
      contextAnchor = null;
    }
  });

  $effect(() => { if (transcriptAnchor) { contextAnchor = null; inspectorOpen = true; } });

  let lastTurnTarget: Props['turnTarget'];
  $effect(() => {
    const target = turnTarget;
    if (!target || session?.storage_id !== target.sessionId || !turnIndexById.has(target.turnId) || target === lastTurnTarget) return;
    lastTurnTarget = target;
    expandedTurn = target.turnId;
    void tick().then(() => {
      const element = turnElement(target.turnId);
      element?.querySelector('button')?.focus({ preventScroll: true });
      element?.scrollIntoView?.({ block: 'start' });
    });
  });

  let copied = $state(false);
  function copyId() {
    if (!session) return;
    navigator.clipboard?.writeText(session.id).then(() => {
      copied = true;
      if (copyTimer !== null) clearTimeout(copyTimer);
      copyTimer = setTimeout(() => { copyTimer = null; copied = false; }, 1500);
    }).catch(() => {});
  }

  function handleRevealWorkspace() {
    if (!session?.working_directory) return;
    revealInFileManager(session.working_directory).catch(() => {});
  }

  function handleRevealTranscript() {
    if (!session || sourceMissing) return;
    revealInFileManager(session.file_path).catch(() => {});
  }

  function handleOpenTask() {
    if (!session) return;
    openTaskInChatGPT(session.parent_thread_id ?? session.id).catch(() => {});
  }

  // Context window usage: the LAST call's context fill, not cumulative
  // session throughput (which exceeds the window many times over).
  const ctxPercent = $derived(
    session && session.context_window && session.latest_context_tokens != null
      ? (session.latest_context_tokens / session.context_window) * 100
      : null,
  );
  const ctxBarWidth = $derived(ctxPercent !== null ? Math.min(ctxPercent, 100) : 0);

  const sessionCredits = $derived(session?.pricing?.plan ?? null);

  // What the same usage would cost à la carte at OpenAI API rates —
  // informational for subscription users; codex sessions only.
  const flatApiReference = $derived(session?.pricing?.flat_api ?? null);
  const sessionApiCost = $derived(session?.harness === 'codex' ? session.pricing?.current?.api_estimate ?? flatApiReference : null);
  const timeAwareApiScenario = $derived(session?.pricing?.time_aware_api ?? null);
  const timeAwarePricingRules = $derived(timeAwareApiScenario?.rules ?? []);

  // The headline money figure: Codex shows the API-rate estimate, Claude the
  // Anthropic-rate cost.
  function surfaceMoney(surface: PricedSurface, api = false, unit?: string): string {
    if (costIsUnmeasured(surface.unpriced_models, surface.total)) return 'Unavailable';
    const amount = unit ? formatCredits(surface.total, unit) : api ? formatCredits(surface.total, 'USD') : fmtCredit(surface.total);
    return amount
      + (surface.unpriced_models.length > 0 ? ` · excludes unpriced: ${surface.unpriced_models.join(', ')}` : '')
      + (surface.missing_models.length > 0 ? ` · fallback rate used: ${surface.missing_models.join(', ')}` : '');
  }
  const heroCost = $derived(
    session?.harness === 'codex'
      ? (sessionApiCost ? { label: 'API base estimate', text: surfaceMoney(sessionApiCost, true) } :
         sessionCredits ? { label: 'Legacy credits', text: surfaceMoney(sessionCredits) } : null)
      : (sessionCredits ? { label: `${providersStore.displayName(session!.harness)} API estimate`, text: surfaceMoney(sessionCredits) } : null),
  );
  const heroSurface = $derived(session?.harness === 'codex' ? sessionApiCost ?? sessionCredits : sessionCredits);
  const priceQualifications = $derived(heroSurface ? [
    heroSurface.unpriced_models.length ? `${heroSurface.unpriced_models.length} unpriced ${heroSurface.unpriced_models.length === 1 ? 'model' : 'models'} excluded` : '',
    heroSurface.missing_models.length ? `${heroSurface.missing_models.length} fallback ${heroSurface.missing_models.length === 1 ? 'rate' : 'rates'} used` : '',
    ...new Set(heroSurface.by_model.filter(row => !row.unpriced && row.basis !== 'direct' && row.basis !== 'fallback').map(row => row.basis === 'estimated' ? 'cache writes estimated at base input rate' : row.basis.replace(/_/g, ' '))),
  ].filter(Boolean).join(' · ') : 'Pricing unavailable');
  const hasCacheWrites = $derived(session ? Object.values(session.tokens_by_model).some((t) => (t.cache_creation_input_tokens ?? 0) > 0) : false);

  // Per-turn costs, priced from the same table as the headline figure —
  // api_models when the pane is in API-USD mode, plan credits otherwise —
  // so per-turn amounts reconcile with the displayed total.
  const turnCostById = $derived((() => {
    const m = new Map<string, { cost: number; fallbackUsed: boolean; unpriced: boolean; basis: PricingBasis }>();
    if (!session?.pricing) return m;
    for (const t of session.turns) {
      const prices = session.pricing.turn_prices[t.turn_id];
      const price = session.harness === 'codex' && sessionApiCost ? prices?.current?.api_estimate ?? prices?.api : prices?.current?.purchased_credits ?? prices?.plan;
      if (price) m.set(t.turn_id, { ...price, fallbackUsed: price.fallback_used });
    }
    return m;
  })());

  // Mini bar chart series (turn order, oldest → newest).
  const turnCosts = $derived(
    turnsAsc.flatMap((t) => {
      const price = turnCostById.get(t.turn_id);
      return price ? [{ index: t.index, cost: price.cost }] : [];
    }),
  );
  const maxTurnCost = $derived(turnCosts.reduce((m, t) => Math.max(m, t.cost), 0));

  function turnCost(turnId: string): { cost: number; fallbackUsed: boolean; unpriced: boolean; basis: PricingBasis } | null {
    return turnCostById.get(turnId) ?? null;
  }

  const fmtMoney = $derived((n: number) =>
    session?.harness === 'codex' && sessionApiCost ? formatCredits(n, 'USD') : fmtCredit(n),
  );
</script>

<div bind:this={pane} class="flex flex-col h-full bg-panel overflow-hidden" aria-label="Session details">
  {#if !session}
    <div class="flex-1 flex flex-col items-center justify-center gap-2 text-ink-faint text-xs p-6 text-center relative">
      <button type="button" class="absolute right-3 top-3 p-1 text-ink-muted hover:text-ink" aria-label="Close session details" title="Close details" onclick={onclose}>Close</button>
      {#if detailState === 'loading'}
        <div class="h-5 w-5 rounded-full border-2 border-ink-faint/30 border-t-ink-faint animate-spin" role="status" aria-label="Loading session details"></div>
        <p>Loading session details…</p>
      {:else if detailState === 'error'}
        <p class="text-ink-muted" role="alert">Could not load session details.</p>
        <button type="button" class="text-accent hover:underline" onclick={onretry}>Retry</button>
      {:else}
        <p>Select a session to see its details</p>
      {/if}
    </div>
  {:else}
    <!-- Header -->
    <div class="px-5 py-4 border-b border-edge shrink-0">
      <div class="flex items-start justify-between gap-2">
        <div class="font-semibold text-[15px] text-ink min-w-0 truncate" title={sessionName(session)}>
          {sessionName(session)}
        </div>
        <button
          onclick={onclose}
          class="shrink-0 px-2.5 py-1 rounded-sm border border-edge bg-card text-xs text-ink-muted hover:text-ink hover:bg-app transition-colors"
          aria-label="Close session details"
          title="Close details"
        >
          Close
        </button>
      </div>
      <div class="flex items-center gap-2 mt-[5px] flex-wrap">
        <button
          onclick={copyId}
          class="font-mono text-[11px] text-ink-faint hover:text-ink-2 transition-colors"
          title={copied ? 'Copied!' : `${session.id} — click to copy`}
          aria-label="Copy session ID"
        >{copied ? 'copied ✓' : session.id.slice(0, 18)}</button>
        {#if session.credits_unlimited}
          <span class="text-[10px] font-semibold px-[9px] py-[2px] rounded-full bg-(--positive-chip-bg) text-pos border border-(--positive-chip-border)">
            Included{#if session.plan_type}&nbsp;· {session.plan_type.charAt(0).toUpperCase() + session.plan_type.slice(1)}{/if}
          </span>
        {/if}
        {#if childCount > 0}
          <span class="text-[10px] font-semibold px-[9px] py-[2px] rounded-full bg-(--subagent-chip-bg) text-(--subagent-chip-fg)">
            {childCount} {childCount === 1 ? 'subagent' : 'subagents'}
          </span>
        {/if}
        {#if isSubagent}
          <span class="text-[10px] font-semibold px-[9px] py-[2px] rounded-full bg-(--subagent-chip-bg) text-(--subagent-chip-fg)">subagent</span>
        {/if}
        {#if session.archived}
          <span class="text-[10px] font-semibold px-[9px] py-[2px] rounded-full bg-(--archived-chip-bg) text-(--archived-chip-fg)">archived</span>
        {/if}
        {#if sourceMissing}
          <span class="text-[10px] font-semibold px-[9px] py-[2px] rounded-full bg-amber-500/10 text-amber-500 border border-amber-500/20">{session.lifecycle === 'superseded' ? 'superseded · source missing' : 'retained · source missing'}</span>
        {/if}
        {#if hasDeepLink}
          <button
            onclick={handleOpenTask}
            class="ml-auto text-[10px] font-medium px-2 py-[2px] rounded-full border border-edge text-ink-muted hover:text-ink transition-colors whitespace-nowrap"
            title={session.parent_thread_id ? 'Open parent task in ChatGPT web' : 'Opens this thread in ChatGPT web (Codex desktop app does not expose a local thread URL)'}
            aria-label={session.parent_thread_id ? 'Open parent task in ChatGPT' : 'Open task in ChatGPT'}
          >
            {session.parent_thread_id ? 'Open parent ↗' : 'Open in ChatGPT web ↗'}
          </button>
        {/if}
      </div>
      <p class="mt-2 text-xs text-ink-muted break-words">
        {detailProjectLabel ? `${detailProjectLabel} · ` : ''}{fmtDatetime(session.started_at)}
        {#if session.agent_nickname || session.agent_path} · {session.agent_nickname ?? session.agent_path}{/if}
      </p>
    </div>
    {#if detailState === 'updating'}
      <p class="px-5 py-2 border-b border-edge text-xs text-ink-muted" role="status">Updating session details · showing the latest received snapshot.</p>
    {:else if detailState === 'error'}
      <div class="px-5 py-2 flex items-center justify-between gap-3 border-b border-amber-500/30 bg-amber-500/5 text-xs" role="alert">
        <span class="text-ink-muted">Could not refresh session details. Showing previous details.</span>
        <button type="button" class="shrink-0 text-accent hover:underline" onclick={onretry}>Retry</button>
      </div>
    {/if}

    <div class="px-5 py-2 border-b border-edge shrink-0 flex flex-wrap gap-x-4 gap-y-1"><button type="button" class="text-xs text-accent-cost hover:underline disabled:opacity-45 disabled:no-underline disabled:cursor-not-allowed" disabled={sourceMissing} title={sourceMissing ? 'Original transcript source is missing' : undefined} onclick={() => { contextAnchor = null; inspectorOpen = true; }}>Inspect transcript</button><button type="button" class="text-xs text-accent-cost hover:underline" onclick={() => { contentSearchOpen = true; }}>Search content</button><button type="button" class="text-xs text-accent-cost hover:underline disabled:opacity-45 disabled:no-underline disabled:cursor-not-allowed" disabled={sourceMissing} title={sourceMissing ? 'Original transcript source is missing' : undefined} onclick={() => { contextOpen = true; }}>Explain context</button><button type="button" class="text-xs text-accent-cost hover:underline disabled:opacity-45 disabled:no-underline disabled:cursor-not-allowed" disabled={sourceMissing} title={sourceMissing ? 'Original transcript source is missing' : undefined} onclick={() => { exportOpen = true; }}>Export transcript</button><button type="button" class="text-xs text-accent-cost hover:underline" onclick={() => handoffOpen = true}>Prepare handoff</button></div>
    {#if contextOpen}<ContextExplanation sessionId={session.storage_id} onclose={() => { contextOpen = false; }} oninspect={(anchor) => { contextOpen = false; contextAnchor = anchor; inspectorOpen = true; }} />{/if}
    {#if exportOpen}
      <TranscriptExport sessionId={session.storage_id} sessionTitle={sessionName(session)} onclose={() => { exportOpen = false; }} />
    {/if}
    {#if handoffOpen}<TranscriptHandoff {session} onclose={() => handoffOpen = false} />{/if}
    {#if contentSearchOpen}<TranscriptSearch sessionId={session.storage_id} onclose={() => { contentSearchOpen = false; }} />{/if}
    {#if inspectorOpen}
      <TranscriptInspector sessionId={session.storage_id} sessionTitle={sessionName(session)} recordId={contextAnchor ?? transcriptAnchor} onclose={() => { inspectorOpen = false; }} />
    {/if}

    <!-- Keep the stat grid in the body so short windows can still reach turns. -->
    <div class="flex-1 overflow-y-auto min-h-0">
    <!-- 2×2 stat grid -->
    <div class="grid grid-cols-2 gap-px bg-edge border-b border-edge shrink-0">
      <div class="bg-panel px-5 py-2.5">
        <div class="section-label">Tokens</div>
        <div class="font-mono font-semibold mt-0.5 text-ink">{session.harness === 'antigravity' && session.tokens_history.length === 0 ? 'Unavailable' : fmt(session.tokens_total.total_tokens)}</div>
      </div>
      <div class="bg-panel px-5 py-2.5">
        <div class="section-label" title={session.harness === 'codex' ? 'Current rate reference; excludes request-specific long-context premiums. Dated API scenarios appear in More details.' : undefined}>{heroCost?.label ?? 'Cost'}</div>
        <div class="font-mono font-semibold mt-0.5 text-accent-cost">{heroSurface && !(session.harness === 'antigravity' && session.tokens_history.length === 0) && !costIsUnmeasured(heroSurface.unpriced_models, heroSurface.total) ? (session.harness === 'codex' && sessionApiCost ? formatCredits(heroSurface.total, 'USD') : fmtCredit(heroSurface.total)) : 'Unavailable'}</div>
        <p class="mt-1 text-xs text-ink-muted">{session.harness === 'codex' && !sessionApiCost ? 'Legacy credit reference; not a billed charge.' : 'API-rate estimate; not an invoice.'}{#if priceQualifications}{' '}{priceQualifications}.{/if}</p>
        {#if session.tokens_by_model['claude-haiku-5-5']}
          <p class="mt-2 text-[13px] text-ink-muted">Haiku 5.5 base reference covers requests up to 100k tokens. Larger requests cost 5×. See More details for request-size pricing.</p>
        {/if}
      </div>
      <div class="bg-panel px-5 py-2.5">
        <div class="section-label">Turns</div>
        <div class="font-mono font-semibold mt-0.5 text-ink">{session.total_turns}</div>
      </div>
      <div class="bg-panel px-5 py-2.5">
        <div class="section-label">Duration</div>
        <div class="font-mono font-semibold mt-0.5 text-ink">{sessionDuration}</div>
      </div>
    </div>

      {#key session.storage_id}
        <SessionProjectEditor {session} />
        <SessionOrganizationEditor sessionKey={session.storage_id} />
      {/key}
      {#if (session.harness === 'codex' ? sessionApiCost : sessionCredits)?.converted}
        {@const displayedPrice = (session.harness === 'codex' ? sessionApiCost : sessionCredits)!}
        <div class="px-5 py-3 border-b border-edge"><ConvertedCost value={displayedPrice.converted} incomplete={displayedPrice.unpriced_models.length > 0} /></div>
      {/if}
      <!-- Context bar -->
      {#if ctxPercent !== null}
        <div class="px-5 py-3 border-b border-edge">
          <div class="flex justify-between text-[11px] text-ink-muted mb-1.5">
            <span>Context · last request</span>
            <span class="font-mono text-ink-2">
              {fmtK(session.latest_context_tokens!)} / {fmtK(session.context_window!)} · {pctFmt.format(ctxPercent)}%
            </span>
          </div>
          <div class="relative h-[6px] bg-track rounded-[3px] overflow-visible">
            <div
              class="h-[6px] rounded-[3px] {ctxPercent > 90 ? 'bg-amber-500' : 'bg-accent'}"
              style="width: {ctxBarWidth}%"
            ></div>
            {#if session.harness === 'codex' && (session.context_window ?? 0) > 272_000}
              <div
                class="absolute top-[-3px] bottom-[-3px] w-[1.5px] bg-amber-500"
                style:left={`${(272_000 / session.context_window!) * 100}%`}
                title="272K OpenAI API long-context threshold (2× input / 1.5× output on API; does not apply to Codex credits)"
              ></div>
            {/if}
          </div>
        </div>
      {/if}

      <!-- Cost per turn -->
      {#if turnCosts.length > 0 && maxTurnCost > 0}
        <div class="px-5 py-3 border-b border-edge">
          <div class="flex justify-between items-baseline mb-2">
            <span class="section-label">Cost per turn</span>
            {#if sessionCredits}
              <span class="text-[10px] font-mono text-ink-faint">{fmtMoney(session.harness === 'codex' && sessionApiCost ? sessionApiCost.total : sessionCredits.total)} total</span>
            {/if}
          </div>
          <div class="flex items-end gap-[5px] h-10">
            {#each turnCosts as t (t.index)}
              <div
                class="flex-1 rounded-t-[3px] {t.cost >= maxTurnCost * 0.8 ? 'bg-accent' : 'bg-accent-dim'}"
                style="height: {Math.max(2, Math.round((t.cost / maxTurnCost) * 38))}px"
                title={`#${t.index} · ${fmtMoney(t.cost)}`}
              ></div>
            {/each}
          </div>
          <div class="flex justify-between text-[10px] text-ink-faint font-mono mt-1">
            <span>#{turnCosts[0].index} · {fmtMoney(turnCosts[0].cost)}</span>
            {#if turnCosts.length >= 4}
              {@const mid = turnCosts[Math.floor(turnCosts.length / 2)]}
              <span>#{mid.index} · {fmtMoney(mid.cost)}</span>
            {/if}
            <span>#{turnCosts[turnCosts.length - 1].index} · {fmtMoney(turnCosts[turnCosts.length - 1].cost)}</span>
          </div>
        </div>
      {/if}

      {#if session.tool_catalog || session.tool_observations?.length}
        <div class="px-5 py-3 border-b border-edge">
          {#key session.storage_id}
            <ToolCatalog catalog={session.tool_catalog} observations={session.tool_observations ?? []} />
          {/key}
        </div>
      {/if}

      {#if (session.tool_metrics?.calls ?? 0) > 0 || (session.optimization_findings?.length ?? 0) > 0}
        <div class="px-5 py-3 border-b border-edge space-y-2">
          <div class="section-label">Tool efficiency</div>
          <div class="grid grid-cols-4 gap-2 text-[11px]">
            <div><span class="text-ink-faint">Calls</span><div class="font-mono text-ink">{session.tool_metrics.calls}</div></div>
            <div><span class="text-ink-faint">One-shot</span><div class="font-mono text-ink">{session.tool_metrics.mutation_targets > 0 ? `${Math.round((session.tool_metrics.one_shot_mutations / session.tool_metrics.mutation_targets) * 100)}%` : '—'}</div></div>
            <div><span class="text-ink-faint">Retries</span><div class="font-mono text-ink">{session.tool_metrics.retry_count}</div></div>
            <div><span class="text-ink-faint">Failures</span><div class="font-mono text-ink">{session.tool_metrics.failures}</div></div>
          </div>
          {#if session.optimization_findings?.length > 0}
            <details class="rounded-lg border border-edge bg-card px-2.5 py-2">
              <summary class="cursor-pointer text-[11px] text-ink">
                <span class="font-semibold">Optimization opportunities</span>
                <span class="ml-1 text-amber-500">· {findingSummary.findings}</span>
                {#if findingSummary.likely_avoidable_calls > 0}
                  <span class="ml-1 text-ink-muted">· ~{fmt(findingSummary.likely_avoidable_calls)} calls</span>
                {/if}
              </summary>
              <div class="mt-2 space-y-2">
                <p class="text-[10px] leading-relaxed text-ink-faint">
                  Deterministic local heuristics, not a quality score. Each item links the observed evidence to a specific next step.
                </p>
                <div class="flex flex-wrap gap-1 text-[10px]">
                  {#if findingSummary.warnings > 0}
                    <span class="rounded-full bg-amber-500/10 px-2 py-0.5 text-amber-500">{findingSummary.warnings} need attention</span>
                  {/if}
                  <span class="rounded-full bg-panel px-2 py-0.5 text-ink-muted">{findingGroups.length} pattern{findingGroups.length === 1 ? '' : 's'}</span>
                </div>
                {#each findingGroups as group (group.ruleId)}
                  <details class="rounded-sm border border-edgerow bg-panel px-2 py-1.5">
                    <summary class="cursor-pointer text-[11px]">
                      <span class="font-semibold text-ink">{group.title}</span>
                      <span class="text-ink-muted"> · {group.findings.length}</span>
                      {#if group.avoidableCalls > 0}
                        <span class="text-amber-500"> · ~{fmt(group.avoidableCalls)} calls</span>
                      {/if}
                    </summary>
                    <div class="mt-1.5 max-h-72 space-y-1.5 overflow-y-auto pr-1">
                      {#each group.findings as finding (`${finding.rule_id}:${finding.turn_id ?? 'session'}:${finding.evidence}`)}
                        {@const turnIndex = finding.turn_id ? turnIndexById.get(finding.turn_id) : undefined}
                        {@const avoidableCalls = findingAvoidableCalls(finding)}
                        <div class="rounded-sm border border-edgerow bg-card px-2 py-2 text-[11px]">
                          <div class="mb-1 flex flex-wrap items-center gap-1.5 text-[10px]">
                            <span class="rounded-full px-1.5 py-px {finding.severity === 'warning' ? 'bg-amber-500/10 text-amber-500' : 'bg-accent-chipbg text-accent-chipfg'}">
                              {finding.severity === 'warning' ? 'Needs attention' : 'Opportunity'}
                            </span>
                            <span class="text-ink-faint">{findingConfidence(finding)} confidence</span>
                            {#if avoidableCalls > 0}<span class="text-amber-500">~{fmt(avoidableCalls)} avoidable call{avoidableCalls === 1 ? '' : 's'}</span>{/if}
                            {#if turnIndex !== undefined && finding.turn_id}
                              <button type="button" class="ml-auto text-accent hover:underline" onclick={() => focusFindingTurn(finding.turn_id!)}>Turn #{turnIndex}</button>
                            {/if}
                          </div>
                          <div class="text-ink-muted"><span class="font-medium text-ink-2">Evidence:</span> {finding.evidence}</div>
                          <div class="mt-0.5 text-ink-2"><span class="font-medium text-ink">Try:</span> {finding.remediation}</div>
                        </div>
                      {/each}
                    </div>
                  </details>
                {/each}
              </div>
            </details>
          {/if}
        </div>
      {/if}

      <!-- Turns, newest first -->
      {#if turnsDesc.length > 0}
        <div class="px-5 py-3">
          <div class="section-label mb-2">Turns · newest first</div>
          <div class="flex flex-col gap-1.5">
            {#each turnsDesc as turn (turn.turn_id)}
              {@const credit = turnCost(turn.turn_id)}
              {@const isOpen = expandedTurn === turn.turn_id}
              <div id={`turn-${turn.turn_id}`} data-turn-row class="bg-card border border-edge rounded-lg overflow-hidden scroll-mt-3">
                <button
                  type="button"
                  class="w-full text-left px-3 py-2 hover:bg-(--row-hover) transition-colors"
                  onclick={() => toggleTurn(turn.turn_id)}
                  aria-expanded={isOpen}
                >
                  <div class="flex items-center justify-between gap-2 text-[11px]">
                    <span class="font-semibold text-ink">
                      #{turn.index}
                      <span class="text-ink-faint font-normal">{fmtTime(turn.started_at)}</span>
                      {#if turn.classification}
                        <span class="ml-1 font-medium px-1.5 py-px rounded-full bg-panel text-ink-muted">{turn.classification.category}</span>
                      {/if}
                      {#if turn.status !== 'completed'}
                        <span class="ml-1 font-medium px-1.5 py-px rounded-full
                          {turn.status === 'aborted'
                            ? 'bg-amber-500/15 text-amber-500'
                            : turn.status === 'rolled_back'
                              ? 'bg-(--archived-chip-bg) text-(--archived-chip-fg)'
                              : 'bg-accent-chipbg text-accent-chipfg'}">
                          {turn.status.replace('_', ' ')}
                        </span>
                      {/if}
                    </span>
                    <span class="flex items-center gap-1.5 shrink-0">
                      {#if credit}
                        <span class="font-mono text-accent-cost">{credit.unpriced && credit.cost === 0 ? 'Unavailable' : fmtMoney(credit.cost)}</span>
                        {#if credit.unpriced && turn.tokens.total_tokens > 0}
                          <span class="text-amber-500" title="Excluded because the model, service tier, or pricing period has no supported rate">◇</span>
                        {:else if credit.basis === 'aliased' && turn.tokens.total_tokens > 0}
                          <span class="text-sky-500" title="Priced via a model-id alias, not a direct rate-card match">↝</span>
                        {:else if credit.basis === 'floating_alias' && turn.tokens.total_tokens > 0}
                          <span class="text-sky-500" title="Priced via a floating provider alias — correct as of the rate card's fetch, but the provider repoints these without renaming, so it expires and falls back to a flagged fallback rate">↝*</span>
                        {:else if credit.basis === 'estimated' && turn.tokens.total_tokens > 0}
                          <span class="text-sky-500" title="Includes cache-write tokens priced at the ordinary input rate — no published cache-write premium for this model">≈</span>
                        {:else if credit.fallbackUsed && turn.tokens.total_tokens > 0}
                          <span class="text-amber-500" title="Fallback rate used (model not in rate card)">⚠</span>
                        {/if}
                      {:else}
                        <span class="font-mono text-ink-muted">{fmt(turn.tokens.total_tokens)} tok</span>
                      {/if}
                    </span>
                  </div>
                  {#if turn.user_message}
                    <p class="text-[11px] text-ink-muted truncate mt-0.5" title={turn.user_message}>
                      {turn.user_message}
                    </p>
                  {/if}
                </button>

                {#if isOpen}
                  <div class="px-3 py-2 border-t border-edge space-y-2 text-[11px]">
                    <!-- Token breakdown -->
                    <div class="grid grid-cols-2 gap-x-4 gap-y-0.5 text-ink-muted">
                      <span>Input <span class="text-ink-2 font-mono float-right">{fmt(turn.tokens.input_tokens)}</span></span>
                      <span>Cached <span class="text-ink-2 font-mono float-right">{fmt(turn.tokens.cached_input_tokens)}</span></span>
                      <span>Output <span class="text-ink-2 font-mono float-right">{fmt(turn.tokens.output_tokens)}</span></span>
                      <span>Reasoning <span class="text-ink-2 font-mono float-right">{fmt(turn.tokens.reasoning_output_tokens)}</span></span>
                    </div>
                    <!-- Timing / metadata -->
                    <div class="flex flex-wrap gap-x-4 gap-y-0.5 text-ink-muted">
                      <span>Total <span class="text-ink-2 font-mono">{fmt(turn.tokens.total_tokens)} tok</span></span>
                      <span>Duration <span class="text-ink-2">{fmtDurationMs(turn.duration_ms)}</span></span>
                      {#if turn.time_to_first_token_ms != null}
                        <span>TTFT <span class="text-ink-2">{fmtDurationMs(turn.time_to_first_token_ms)}</span></span>
                      {/if}
                      {#if turn.model}
                        <span>Model <span class="text-ink-2 font-mono">{turn.model}</span></span>
                      {/if}
                      {#if turn.reasoning_effort}
                        <span>Effort <span class="text-ink-2">{turn.reasoning_effort}</span></span>
                      {/if}
                      {#if turn.collaboration_mode}
                        <span>Mode <span class="text-ink-2">{turn.collaboration_mode}</span></span>
                      {/if}
                      {#if turn.service_tier}
                        <span>Tier <span class="text-ink-2">{turn.service_tier}</span></span>
                      {/if}
                      {#if turn.tool_metrics?.calls > 0}
                        <span>Tools <span class="text-ink-2 font-mono">{turn.tool_metrics.calls}</span></span>
                        <span>Retries <span class="text-ink-2 font-mono">{turn.tool_metrics.retry_count}</span></span>
                        <span>Failures <span class="text-ink-2 font-mono">{turn.tool_metrics.failures}</span></span>
                      {/if}
                    </div>
                    {#if turn.abort_reason}
                      <p class="text-amber-500">Stopped: {turn.abort_reason}</p>
                    {/if}
                    {#if turn.user_message}
                      <div>
                        <div class="text-ink-faint mb-0.5">Prompt</div>
                        <p class="whitespace-pre-wrap text-ink-2 bg-app rounded-sm px-2 py-1.5">{turn.user_message}</p>
                      </div>
                    {/if}
                    {#if turn.last_agent_message}
                      <div>
                        <div class="text-ink-faint mb-0.5">Final reply</div>
                        <p class="whitespace-pre-wrap text-ink-2 bg-app rounded-sm px-2 py-1.5">{turn.last_agent_message}</p>
                      </div>
                    {/if}
                  </div>
                {/if}
              </div>
            {/each}
          </div>
        </div>
      {/if}

      <!-- Everything the compact layout doesn't surface, tucked away but kept. -->
      <details class="px-5 py-3 border-t border-edge group">
        <summary class="section-label cursor-pointer select-none list-none flex items-center gap-1">
          <span class="inline-block transition-transform group-open:rotate-90">▸</span> More details
        </summary>
        <div class="mt-3 space-y-4 text-xs">
          {#if session.harness === 'claude_code' && session.tokens_total.cache_creation_input_tokens > 0}
            {@const fiveMinutes = session.tokens_total.cache_creation_5m_input_tokens ?? 0}
            {@const oneHour = session.tokens_total.cache_creation_1h_input_tokens ?? 0}
            {@const unclassified = session.tokens_total.cache_creation_input_tokens - fiveMinutes - oneHour}
            <div>
              <div class="section-label mb-2">Prompt cache writes</div>
              <dl class="grid grid-cols-2 gap-x-3 gap-y-1 text-xs">
                <dt>5-minute writes</dt><dd class="font-mono text-right">{fmt(fiveMinutes)}</dd>
                <dt>1-hour writes</dt><dd class="font-mono text-right">{fmt(oneHour)}</dd>
                {#if unclassified > 0}
                  <dt>Duration unclassified</dt><dd class="font-mono text-right">{fmt(unclassified)}</dd>
                {/if}
              </dl>
              {#if unclassified > 0}
                <p class="mt-1 text-xs text-ink-muted">Writes without duration evidence use the 5-minute rate for the estimate.</p>
              {/if}
            </div>
          {/if}

          <!-- Tokens by model -->
          <div>
            <div class="section-label mb-2">Tokens by model</div>
            <table class="w-full text-[11px] border-collapse">
              <thead>
                <tr class="border-b border-edge text-ink-muted">
                  <th class="text-left py-1 pr-2 font-medium">Model</th>
                  <th class="text-right py-1 px-1 font-medium">Input</th>
                  <th class="text-right py-1 px-1 font-medium">Cached</th>
                  {#if hasCacheWrites}<th class="text-right py-1 px-1 font-medium">Cache write</th>{/if}
                  <th class="text-right py-1 px-1 font-medium">Output</th>
                  <th class="text-right py-1 pl-1 font-medium">Total</th>
                  <th class="text-right py-1 pl-1 font-medium">Cost</th>
                </tr>
              </thead>
              <tbody>
                {#each Object.entries(session.tokens_by_model) as [modelName, t]}
                  {@const modelCredit = sessionCredits?.by_model.find((mc) => mc.model === modelName)}
                  <tr class="border-b border-edgerow">
                    <td class="py-1 pr-2 font-mono text-ink-2 max-w-[110px] truncate" title={modelName}>
                      {modelName}
                      {#if modelCredit?.unpriced}
                        <span class="text-amber-500" title="Excluded because the model, service tier, or pricing period has no supported rate">◇</span>
                      {:else if modelCredit?.basis === 'aliased'}
                        <span class="text-sky-500" title="Priced via a model-id alias, not a direct rate-card match">↝</span>
                      {:else if modelCredit?.basis === 'floating_alias'}
                        <span class="text-sky-500" title="Priced via a floating provider alias — correct as of the rate card's fetch, but the provider repoints these without renaming, so it expires and falls back to a flagged fallback rate">↝*</span>
                      {:else if modelCredit?.basis === 'estimated'}
                        <span class="text-sky-500" title="Includes cache-write tokens priced at the ordinary input rate — no published cache-write premium for this model">≈</span>
                      {:else if modelCredit?.basis === 'fallback'}
                        <span class="text-amber-500" title="Fallback rate used">⚠</span>
                      {/if}
                    </td>
                    <td class="py-1 px-1 text-right font-mono text-ink-2">{fmt(t.input_tokens)}</td>
                    <td class="py-1 px-1 text-right font-mono text-ink-muted">{fmt(t.cached_input_tokens)}</td>
                    {#if hasCacheWrites}<td class="py-1 px-1 text-right font-mono text-ink-muted">{fmt(t.cache_creation_input_tokens ?? 0)}</td>{/if}
                    <td class="py-1 px-1 text-right font-mono text-ink-2">{fmt(t.output_tokens)}</td>
                    <td class="py-1 pl-1 text-right font-mono text-ink">{fmt(t.total_tokens)}</td>
                    <td class="py-1 pl-1 text-right font-mono text-ink-2">{modelCredit ? (modelCredit.unpriced ? 'Unavailable' : fmtCredit(modelCredit.cost)) : '—'}</td>
                  </tr>
                {/each}
              </tbody>
            </table>
            {#if sessionCredits?.by_model.some((mc) => mc.basis === 'estimated')}
              <p class="mt-1 text-[10px] text-ink-faint"><span class="text-sky-500">≈</span> Includes cache-write tokens estimated at the base input rate.</p>
            {/if}
            {#if session.credits_unlimited === true && sessionCredits}
              <p class="mt-1.5 text-[11px] text-ink-faint">
                Reference: {surfaceMoney(sessionCredits)} à-la-carte equivalent
              </p>
            {/if}
            {#if session.harness === 'codex'}
              <div class="mt-3 space-y-1" aria-label="Billing surface scenarios">
                <p class="text-ink-muted">Billing scenarios · not a bill or observed allowance usage</p>
                {#if session.pricing?.current}
                  {@const current = session.pricing.current}
                  <p class="text-ink-faint">Current rules as of {current.as_of.slice(0, 10)} UTC applied to this usage:</p>
                  {#each [
                    { label: 'Purchased credits', value: current.purchased_credits, unit: 'purchased credits' },
                    { label: 'Included allowance', value: current.included_allowance, unit: 'Standard-credit equivalents' },
                    { label: 'API base estimate', value: current.api_estimate, unit: 'USD' },
                  ] as scenario}
                    <p>{scenario.label}: <span class="font-mono">{surfaceMoney(scenario.value, scenario.unit === 'USD', scenario.unit)}</span></p>
                    <ConvertedCost value={scenario.value.converted} incomplete={scenario.value.unpriced_models.length > 0} />
                  {/each}
                {:else}
                  <p>Current purchased-credit and included-allowance estimates: Unavailable</p>
                {/if}
                {#each [
                  { label: 'Dated purchased credits', value: session.pricing?.dated_purchased_credits, unit: 'purchased credits' },
                  { label: 'Dated included allowance', value: session.pricing?.dated_included_allowance, unit: 'Standard-credit equivalents' },
                ] as scenario}
                  <p>{scenario.label}: <span class="font-mono">{scenario.value ? surfaceMoney(scenario.value, false, scenario.unit) : 'Unavailable'}</span></p>
                {/each}
                <p class="text-ink-faint">Included allowance uses Standard-credit equivalents, not a quota percentage or inferred plan size. Dated estimates require covered event dates. API request-size premiums never apply to Codex allowances.</p>
              </div>
            {/if}
            {#if flatApiReference}
              <p class="mt-1.5 text-[11px] text-ink-faint">
                Flat {session.harness === 'codex' ? 'OpenAI ' : session.harness === 'gemini_cli' ? 'Gemini ' : session.harness === 'claude_code' ? 'Anthropic ' : ''}API reference: <span class="text-accent-cost">{surfaceMoney(flatApiReference, true)}</span>
                using the bundled rate card{#if session.harness === 'codex' && session.plan_type}&nbsp;— informational on the {session.plan_type} plan{/if}
              </p>
              {#if flatApiReference.unpriced_models.length > 0}
                <p class="mt-1 text-[11px] text-amber-500">
                  Excludes models without a published rate: {flatApiReference.unpriced_models.join(', ')}
                </p>
              {/if}
            {/if}
            {#if timeAwareApiScenario}
              <p class="mt-1.5 text-[11px] text-ink-faint">
                Time-aware API scenario: <span class="text-accent-cost">{surfaceMoney(timeAwareApiScenario, true)}</span>
                — {billingDisclaimer(session.harness)}
              </p>
              {#if timeAwarePricingRules.length > 0}
                <p class="mt-1 text-[11px] text-ink-faint">
                  {#each timeAwarePricingRules as rule (rule.id)}
                    <span>
                      {rule.label} · {fmtPricingWindow(rule.from, rule.to)} · verified {rule.provenance.verified_at.slice(0, 10)} UTC
                      {#if safeHttpsUrl(rule.provenance.source_url)}
                        {@const safeSourceUrl = safeHttpsUrl(rule.provenance.source_url)!}
                        <a class="ml-1 text-accent-cost hover:underline" href={safeSourceUrl} target="_blank" rel="noopener noreferrer" onclick={(event) => { event.preventDefault(); void openUrl(safeSourceUrl).catch(() => {}); }} title={rule.provenance.note ?? rule.provenance.evidence}>source</a>
                      {/if}{#if rule !== timeAwarePricingRules[timeAwarePricingRules.length - 1]}<span class="mx-1.5">·</span>{/if}
                    </span>
                  {/each}
                </p>
              {/if}
              {#if timeAwareApiScenario.conditional_evidence_missing.length > 0}
                <p class="mt-1 text-[11px] text-amber-500">
                  Conditional rule not applied without direct per-request input evidence:
                  {timeAwareApiScenario.conditional_evidence_missing.join(', ')}. The dated base rate remains included.
                </p>
              {/if}
              {#if timeAwareApiScenario.cache_write_pricing_unmodeled}
                <p class="mt-1 text-[11px] text-ink-faint">
                  {#if timeAwareApiScenario.unobserved_cache_write_input_multipliers.length > 0}
                    Documented {timeAwareApiScenario.unobserved_cache_write_input_multipliers.map((multiplier) => `${multiplier}×`).join(', ')} cache-write input premium remains unmodeled:
                  {:else}
                    Cache-write premiums remain unmodeled:
                  {/if}
                  parsed usage does not distinguish cache writes from uncached input.
                </p>
              {/if}
            {:else if session.pricing && session.tokens_history.length > 0 && ($rates?.pricing_catalog.rate_periods.length ?? 0) > 0}
              <p class="mt-1 text-[11px] text-ink-faint">
                Time-aware API scenario unavailable: this session has a model or time outside the catalog’s dated coverage. The flat reference above is retained.
              </p>
            {/if}
          </div>

          <!-- Tokens over time -->
          {#if session.tokens_history && session.tokens_history.length > 0}
            {@const maxHist = Math.max(...session.tokens_history.map((p) => p.total_tokens))}
            <div>
              <div class="flex items-baseline justify-between mb-2">
                <span class="section-label">Tokens over time</span>
                <span class="text-[10px] font-mono text-ink-faint">0 – {formatCompactTokens(maxHist)} tok</span>
              </div>
              <div class="text-accent">
                <Sparkline points={session.tokens_history} width={368} height={48} />
              </div>
              <div class="flex justify-between text-[10px] text-ink-faint font-mono mt-1">
                <span>{fmtTime(session.tokens_history[0].timestamp)}</span>
                <span>{fmtTime(session.tokens_history[session.tokens_history.length - 1].timestamp)}</span>
              </div>
            </div>
          {/if}

          <!-- Identity / lifecycle -->
          <dl class="space-y-1.5 text-[11px]">
            {#if session.working_directory}
              <div class="flex items-start gap-2">
                <dt class="text-ink-faint w-20 shrink-0">Workspace</dt>
                <dd class="font-mono text-ink-2 break-all min-w-0">{session.working_directory}</dd>
                <button onclick={handleRevealWorkspace} class="shrink-0 px-1.5 py-0.5 rounded-sm border border-edge bg-card text-[10px] text-ink-muted hover:text-ink transition-colors" title="Open in file manager">Reveal</button>
              </div>
            {/if}
            <div class="flex items-start gap-2">
              <dt class="text-ink-faint w-20 shrink-0">Transcript</dt>
              <dd class="font-mono text-ink-2 break-all min-w-0">{session.file_path}</dd>
              {#if sourceMissing}
                <span class="shrink-0 text-amber-500" title="The saved transcript source is currently unavailable">Missing</span>
              {:else}
                <button onclick={handleRevealTranscript} class="shrink-0 px-1.5 py-0.5 rounded-sm border border-edge bg-card text-[10px] text-ink-muted hover:text-ink transition-colors" title="Reveal in file manager">Reveal</button>
              {/if}
            </div>
            {#if session.agent_path || session.agent_nickname}
              <div class="flex items-start gap-2">
                <dt class="text-ink-faint w-20 shrink-0">Agent</dt>
                <dd class="text-ink-2">{session.agent_nickname ?? session.agent_path}</dd>
              </div>
            {/if}
            {#if session.model}
              <div class="flex items-start gap-2">
                <dt class="text-ink-faint w-20 shrink-0">Model</dt>
                <dd class="font-mono text-ink-2">
                  {session.model}{#if session.service_tier}&nbsp;· {formatTier(session.service_tier)}{/if}
                  {#if session.model_provider}&nbsp;({session.model_provider}){/if}
                </dd>
              </div>
            {/if}
            {#if session.plan_type}
              <div class="flex items-start gap-2">
                <dt class="text-ink-faint w-20 shrink-0">Plan</dt>
                <dd class="text-ink-2">{session.plan_type}{#if session.credits_balance !== null}&nbsp;· balance {session.credits_balance}{/if}</dd>
              </div>
            {/if}
            {#if session.originator || session.source || session.cli_version}
              <div class="flex items-start gap-2">
                <dt class="text-ink-faint w-20 shrink-0">Source</dt>
                <dd class="text-ink-2">
                  {[session.originator, session.source].filter(Boolean).map((v) => formatOrigin(String(v))).join(' · ')}
                  {#if session.cli_version}<span class="font-mono">&nbsp;· {session.cli_version}</span>{/if}
                </dd>
              </div>
            {/if}
            <div class="flex items-start gap-2">
              <dt class="text-ink-faint w-20 shrink-0">Started</dt>
              <dd class="text-ink-2">{fmtDatetime(session.started_at)}</dd>
            </div>
            <div class="flex items-start gap-2">
              <dt class="text-ink-faint w-20 shrink-0">Last event</dt>
              <dd class="text-ink-2">{fmtDatetime(session.last_event_at)}</dd>
            </div>
            {#if session.forked_from_id}
              <div class="flex items-start gap-2">
                <dt class="text-ink-faint w-20 shrink-0">Forked from</dt>
                <dd class="font-mono text-ink-muted break-all">{session.forked_from_id}</dd>
              </div>
            {/if}
          </dl>

          <!-- First prompt -->
          {#if session.first_user_message}
            <div>
              <div class="section-label mb-2">First prompt</div>
              <p class="whitespace-pre-wrap text-ink-2 text-[11px] leading-relaxed bg-card border border-edge rounded-lg px-3 py-2">{session.first_user_message}</p>
            </div>
          {/if}
        </div>
      </details>
    </div>
  {/if}
</div>
