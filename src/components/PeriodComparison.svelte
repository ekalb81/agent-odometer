<script lang="ts">
  import { untrack } from 'svelte';
  import { accountingUnavailable } from '../lib/accountingAvailability';
  import { calendarEvidence } from '../lib/calendarActivity';
  import { formatCredits } from '../lib/currency';
  import { comparePeriods, costDifference, defaultPeriods, periodBounds, type CurrencyComparison, type PeriodProject, type PeriodValue } from '../lib/periodComparison';
  import { compareUsagePeriods } from '../lib/ipc';
  import { historyStore } from '../lib/stores/history.svelte';
  import { rates } from '../lib/stores/rates';
  import { scanStore } from '../lib/stores/scan.svelte';
  import { sessionsStore } from '../lib/stores/sessions.svelte';
  import type { RangeTotals, RateCard, SessionSummary } from '../lib/types';
  import PeriodContributors from './PeriodContributors.svelte';

  let { active, sessionIds, sessions, projects, projectLoaded, projectError, onReview }: {
    active: boolean; sessionIds: string[]; sessions: SessionSummary[]; projects: PeriodProject[];
    projectLoaded: boolean; projectError: string | null; onReview: (id: string) => void;
  } = $props();
  let opened = $state(false);
  let draft = $state(defaultPeriods());
  let selected = $state.raw({ ...draft });
  let attempt = $state(0);
  let dateError = $state('');
  type Snapshot = { maps: [Record<string, RangeTotals>, Record<string, RangeTotals>]; rateCard: RateCard; proof: unknown[]; attempt: number };
  let snapshot = $state.raw<Snapshot | null>(null);
  let error = $state('');
  let loading = $state(false);
  const coverage = $derived(calendarEvidence(historyStore.status, scanStore.status.complete));
  const dataProof = $derived([selected, sessionIds, sessionsStore.mutationLog.generation, historyStore.status, scanStore.status.complete]);
  const usableSnapshot = $derived(snapshot?.proof.every((value, index) => value === dataProof[index]) ? snapshot : null);
  const pricesCurrent = $derived(usableSnapshot !== null && usableSnapshot.rateCard === $rates);
  const result = $derived.by(() => {
    if (!usableSnapshot) return { rows: [] as CurrencyComparison[], error: '' };
    try { return { rows: comparePeriods(sessions, usableSnapshot.maps, projects, usableSnapshot.rateCard), error: '' }; }
    catch { return { rows: [] as CurrencyComparison[], error: 'Some range totals could not be verified. Retry the comparison.' }; }
  });
  const overlapping = $derived(selected.startA <= selected.endB && selected.startB <= selected.endA);
  const number = new Intl.NumberFormat();

  $effect(() => {
    const proof = dataProof;
    const rateCard = $rates;
    const dates = selected;
    const readiness = coverage.state;
    const currentAttempt = attempt;
    const ids = sessionIds;
    if (!active || !opened || !rateCard || readiness === 'pending' || readiness === 'unavailable') return;
    if (untrack(() => pricesCurrent && usableSnapshot?.attempt === currentAttempt)) return;
    let live = true;
    const current = () => live && untrack(() => proof === dataProof && rateCard === $rates && currentAttempt === attempt);
    loading = true; error = '';
    const timer = setTimeout(() => {
      void compareUsagePeriods(periodBounds(dates), ids).then((maps) => {
        if (!current()) return;
        if (maps.length !== 2) throw new Error('Incomplete period response');
        snapshot = { maps: [maps[0], maps[1]], rateCard, proof, attempt: currentAttempt };
      }).catch((reason) => {
        if (!current()) return;
        error = accountingUnavailable(reason);
      }).finally(() => {
        if (current()) loading = false;
      });
    }, 150);
    return () => { live = false; clearTimeout(timer); };
  });

  function applyDates(event: SubmitEvent) {
    event.preventDefault();
    try { periodBounds(draft); }
    catch (reason) { dateError = String(reason).replace(/^Error: /, ''); return; }
    dateError = '';
    selected = { ...draft };
  }

  function money(value: number | null, currency: string) {
    return pricesCurrent && value !== null ? formatCredits(value, currency) : 'Unavailable';
  }

  function per100(value: PeriodValue): number | null {
    return coverage.state === 'complete' && value.callCoverage && value.modelCalls > 0 && value.cost !== null
      ? value.cost * 100 / value.modelCalls : null;
  }
</script>

<details class="rounded-lg border border-edge bg-card px-3 py-2" bind:open={opened}>
  <summary class="cursor-pointer text-xs font-semibold text-ink">Compare periods</summary>
  {#if opened}
    <div class="mt-3 space-y-3 text-xs">
      <p class="text-ink-muted">Compare any two local date ranges. Provider and session filters apply. These dates replace the workspace date filter for this comparison.</p>
      <form class="flex flex-wrap items-end gap-3" onsubmit={applyDates}>
        <fieldset class="flex min-w-0 flex-wrap gap-2">
          <legend class="mb-1 font-semibold">Period A</legend>
          <label class="grid gap-1">Start <input required type="date" aria-label="Period A start" bind:value={draft.startA} class="rounded-sm border border-edge bg-panel px-2 py-1" /></label>
          <label class="grid gap-1">End <input required type="date" aria-label="Period A end" bind:value={draft.endA} class="rounded-sm border border-edge bg-panel px-2 py-1" /></label>
        </fieldset>
        <fieldset class="flex min-w-0 flex-wrap gap-2">
          <legend class="mb-1 font-semibold">Period B</legend>
          <label class="grid gap-1">Start <input required type="date" aria-label="Period B start" bind:value={draft.startB} class="rounded-sm border border-edge bg-panel px-2 py-1" /></label>
          <label class="grid gap-1">End <input required type="date" aria-label="Period B end" bind:value={draft.endB} class="rounded-sm border border-edge bg-panel px-2 py-1" /></label>
        </fieldset>
        <button type="submit" class="rounded-sm border border-edge bg-accent-chipbg px-3 py-1 text-accent-chipfg">Compare</button>
      </form>
      {#if dateError}<p role="alert">{dateError}</p>{/if}
      {#if coverage.state === 'pending' || coverage.state === 'unavailable'}
        <p role={coverage.state === 'pending' ? 'status' : 'alert'}>{coverage.message}</p>
      {:else if (!usableSnapshot && error) || result.error}
        <p role="alert">{error || result.error} <button type="button" class="text-accent-chipfg underline" onclick={() => attempt += 1}>Retry</button></p>
      {:else if !usableSnapshot}
        <p role="status">{!$rates ? 'Waiting for pricing rules…' : 'Loading period comparison…'}</p>
      {:else}
        <p class="text-ink-muted">A {selected.startA} to {selected.endA} · B {selected.startB} to {selected.endB} · Change is B − A.{#if overlapping} Overlapping dates contribute to both periods.{/if}</p>
        {#if coverage.state === 'partial'}<p role="status">{coverage.message}</p>{/if}
        {#if loading && !pricesCurrent}<p role="status">Refreshing prices…</p>{/if}
        {#if error}<p role="alert">{error} <button type="button" class="text-accent-chipfg underline" onclick={() => attempt += 1}>Retry</button></p>{/if}
        {#if result.rows.length === 0}<p>No recorded activity in these periods.</p>{/if}
        {#if projectError || !projectLoaded}<p class="text-ink-muted">Project grouping is {projectError ? 'unavailable' : 'loading'}.</p>{/if}
        {#each result.rows as comparison (comparison.currency)}
          {@const [a, b] = comparison.values}
          {@const per100A = per100(a)}
          {@const per100B = per100(b)}
          <section class="space-y-2 rounded-sm border border-edge bg-panel p-2" aria-label={`Period comparison in ${comparison.currency}`}>
            <h3 class="font-semibold">{comparison.currency} cost estimate</h3>
            <div class="overflow-x-auto">
              <table class="w-full text-left" aria-label={`Period totals in ${comparison.currency}`}>
                <thead class="text-ink-muted"><tr><th scope="col" class="px-2 py-1">Metric</th><th scope="col" class="px-2 py-1 text-end">A</th><th scope="col" class="px-2 py-1 text-end">B</th><th scope="col" class="px-2 py-1 text-end">Change</th></tr></thead>
                <tbody>
                  <tr class="border-t border-edge"><th scope="row" class="px-2 py-1 font-medium">Estimated cost</th><td class="px-2 py-1 text-end font-mono">{money(a.cost, comparison.currency)}</td><td class="px-2 py-1 text-end font-mono">{money(b.cost, comparison.currency)}</td><td class="px-2 py-1 text-end font-mono">{money(costDifference(comparison.values), comparison.currency)}</td></tr>
                  <tr class="border-t border-edge"><th scope="row" class="px-2 py-1 font-medium">Recorded tokens</th><td class="px-2 py-1 text-end font-mono">{number.format(a.tokens)}</td><td class="px-2 py-1 text-end font-mono">{number.format(b.tokens)}</td><td class="px-2 py-1 text-end font-mono">{number.format(b.tokens - a.tokens)}</td></tr>
                  <tr class="border-t border-edge"><th scope="row" class="px-2 py-1 font-medium">Cost per 100 recorded model calls</th><td class="px-2 py-1 text-end font-mono">{money(per100A, comparison.currency)}</td><td class="px-2 py-1 text-end font-mono">{money(per100B, comparison.currency)}</td><td class="px-2 py-1 text-end font-mono">{money(per100A === null || per100B === null ? null : per100B - per100A, comparison.currency)}</td></tr>
                </tbody>
              </table>
            </div>
            <p class="text-ink-muted">Recorded model calls with usage · A {a.callCoverage && coverage.state === 'complete' ? number.format(a.modelCalls) : 'unavailable'} · B {b.callCoverage && coverage.state === 'complete' ? number.format(b.modelCalls) : 'unavailable'}.</p>
            {#if !a.callCoverage || !b.callCoverage}<p class="text-ink-muted">Call counts require request-level usage evidence. Claude Code and Gemini CLI supply this evidence where recorded.</p>{/if}
            {#if pricesCurrent && (a.fallback || b.fallback)}<p class="text-ink-muted">Some costs use fallback rates. Asterisks mark affected contributors.</p>{/if}
            <PeriodContributors {comparison} {pricesCurrent} showProjects={projectLoaded && !projectError} {onReview} />
          </section>
        {/each}
      {/if}
    </div>
  {/if}
</details>
