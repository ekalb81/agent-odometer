<script lang="ts">
  import { untrack } from 'svelte';
  import { compareModelTurns } from '../lib/ipc';
  import { isSubagent, sessionName } from '../lib/sessionProjection';
  import { organizationStore } from '../lib/stores/organization.svelte';
  import { projectStore } from '../lib/stores/projects.svelte';
  import { providersStore } from '../lib/stores/providers.svelte';
  import { sessionsStore } from '../lib/stores/sessions.svelte';
  import type { ModelComparison, ModelComparisonSample } from '../lib/types';

  interface Props {
    active: boolean;
    ready: boolean;
    analyticsSessionIds: string[];
    fromUtc?: string | null;
    toUtc?: string | null;
    onopen: (sessionId: string, turnId: string) => void;
  }

  let { active, ready, analyticsSessionIds, fromUtc, toUtc, onopen }: Props = $props();
  let report = $state.raw<ModelComparison | null>(null);
  let refreshedAt = $state('');
  let error = $state<string | null>(null);
  let revision = $state(0);
  let category = $state('');
  let inspected = $state<string | null>(null);
  let page = $state(0);
  let loaded: { ids: string[]; from?: string | null; to?: string | null; revision: number } | null = null;

  $effect(() => {
    const ids = analyticsSessionIds;
    const from = fromUtc;
    const to = toUtc;
    const request = revision;
    if (!active || !ready) return;
    if (untrack(() => loaded?.ids === ids && loaded.from === from && loaded.to === to && loaded.revision === request)) return;
    report = null;
    error = null;
    let current = true;
    void compareModelTurns(from, to, ids).then(value => {
      if (!current) return;
      loaded = { ids, from, to, revision: request };
      report = value;
      refreshedAt = new Date().toLocaleString();
    }).catch(reason => {
      if (current) error = String(reason);
    });
    return () => { current = false; };
  });

  const count = new Intl.NumberFormat();
  const percentile = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });
  const pageSize = 20;
  const categoryOf = (sample: ModelComparisonSample) => sample.category ?? 'unclassified';
  const categories = $derived([...new Set(report?.samples.map(categoryOf) ?? [])].sort());
  const categoryFilter = $derived(categories.some(option => option === category) ? category : '');
  const labels: [keyof ModelComparison['exclusions'], string][] = [
    ['no_recorded_edit', 'No successful recorded edit'],
    ['incomplete', 'Edit turn not completed'],
    ['crosses_window', 'Edit turn only partly inside date range'],
    ['missing_or_ambiguous_usage', 'Missing or ambiguous turn usage'],
    ['mixed_models', 'Mixed models'],
    ['unknown_model', 'Unclassified model'],
  ];

  // Interpolate at (n - 1) × p, including the one-observation case.
  function quantile(sorted: number[], p: number): number {
    const index = (sorted.length - 1) * p;
    const low = Math.floor(index);
    return sorted[low] + (sorted[Math.ceil(index)] - sorted[low]) * (index - low);
  }

  const groups = $derived.by(() => {
    const grouped = new Map<string, ModelComparisonSample[]>();
    for (const sample of report?.samples ?? []) {
      if (categoryFilter && categoryOf(sample) !== categoryFilter) continue;
      const key = JSON.stringify([sample.harness, sample.model]);
      const list = grouped.get(key);
      if (list) list.push(sample);
      else grouped.set(key, [sample]);
    }
    return [...grouped].map(([key, samples]) => {
      const tokens = samples.map(sample => sample.tokens).sort((a, b) => a - b);
      return {
        key, samples, harness: samples[0].harness, model: samples[0].model,
        sessions: new Set(samples.map(sample => sample.session_id)).size,
        median: quantile(tokens, 0.5), p90: quantile(tokens, 0.9),
      };
    }).sort((a, b) => b.samples.length - a.samples.length || a.key.localeCompare(b.key));
  });

  const evidence = $derived(groups.find(group => group.key === inspected));
  const lastPage = $derived(Math.max(0, Math.ceil((evidence?.samples.length ?? 0) / pageSize) - 1));
  const visiblePage = $derived(Math.min(page, lastPage));

  function rating(key: string, subagent: boolean): string {
    if (subagent) return 'Subagent';
    if (organizationStore.busy) return 'Loading';
    const summary = organizationStore.summaries[key];
    if (organizationStore.error || !summary || (organizationStore.recoveryUnrestored && !summary.outcome)) return 'Unavailable';
    const outcome = summary.outcome;
    const labels = { accepted: 'Accepted', rejected: 'Rejected', unresolved: 'Unresolved', not_rated: 'Not rated' };
    const label = labels[outcome?.label ?? 'not_rated'];
    if (outcome?.first_pass_accepted == null) return label;
    return outcome.first_pass_accepted ? label + ' · first pass' : label + ' · first pass: no';
  }
</script>

{#if active}
  <section class="mt-3 space-y-2 text-xs" aria-label="Editing turn comparison">
    <div class="flex flex-wrap items-center gap-x-3 gap-y-1">
      <h3 class="font-semibold text-ink">Editing turns</h3>
      {#if report || error}<button type="button" class="text-accent underline" onclick={() => revision++}>Refresh editing turns</button>{/if}
    </div>
    <p class="text-ink-muted">Measures total recorded tokens for completed turns wholly inside the date range, with a successful tool call classified as a mutation and usage attributable to one model. Task categories and whole-task human ratings provide context.</p>
    {#if !ready}
      <p role="status">Preparing recorded turn history…</p>
    {:else if error}
      <p role="alert">Editing turns unavailable. Narrow the date or project filters and retry. {error}</p>
    {:else if !report}
      <p role="status">Loading editing turns…</p>
    {:else}
      <p>{count.format(report.samples.length)} eligible / {count.format(report.examined)} examined turns · {count.format(report.sessions)} sessions checked · {refreshedAt}</p>
      <dl class="flex flex-wrap gap-x-4 gap-y-1 text-ink-muted" aria-label="Exclusion counts">
        {#each labels.filter(([key]) => report!.exclusions[key] > 0) as [key, label] (key)}
          <div class="flex gap-1"><dt>{label}</dt><dd class="font-mono text-ink">{count.format(report.exclusions[key])}</dd></div>
        {/each}
      </dl>
      {#if groups.length === 0}
        <p class="py-2 text-ink-muted">No eligible editing turns in this scope.</p>
      {:else}
        <label class="flex flex-wrap items-center gap-2">
          Task category
          <select class="bg-panel border border-edge rounded-sm px-2 py-1" value={categoryFilter} onchange={(event) => { category = event.currentTarget.value; page = 0; }}>
            <option value="">All categories</option>
            {#each categories as option (option)}<option value={option}>{option}</option>{/each}
          </select>
        </label>
        <div class="overflow-x-auto">
          <table class="w-full [&_td]:px-2 [&_th]:px-2 [&_td]:py-1.5">
            <thead class="text-ink-muted"><tr><th class="text-left">Harness / model</th><th class="text-right">Turns</th><th class="text-right">Sessions</th><th class="text-right">Median tokens</th><th class="text-right">P90 tokens</th><th class="text-left">Evidence</th></tr></thead>
            <tbody>
              {#each groups as group (group.key)}
                <tr class="border-t border-edgerow">
                  <th scope="row" class="text-left font-medium">{providersStore.displayName(group.harness)} · {group.model}</th>
                  <td class="text-right font-mono">{count.format(group.samples.length)}</td>
                  <td class="text-right font-mono">{count.format(group.sessions)}</td>
                  <td class="text-right font-mono">{percentile.format(group.median)}</td>
                  <td class="text-right font-mono">{percentile.format(group.p90)}</td>
                  <td><button type="button" class="text-accent underline" aria-expanded={inspected === group.key} aria-label={'Inspect turns for ' + providersStore.displayName(group.harness) + ' · ' + group.model} onclick={() => { inspected = inspected === group.key ? null : group.key; page = 0; }}>Inspect turns</button></td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}

      {#if evidence}
        <div class="overflow-x-auto pt-2">
          <table class="w-full [&_td]:px-2 [&_th]:px-2 [&_td]:py-1.5">
            <caption class="text-left font-semibold pb-2">Supporting turns · {evidence.model}</caption>
            <thead class="text-ink-muted"><tr><th class="text-left">Session / turn</th><th class="text-left">Project</th><th class="text-left">Completed</th><th class="text-left">Category</th><th class="text-right">Tokens</th><th class="text-left">Human task rating</th></tr></thead>
            <tbody>
              {#each evidence.samples.slice(visiblePage * pageSize, (visiblePage + 1) * pageSize) as sample (JSON.stringify([sample.session_id, sample.turn_id]))}
                {@const session = sessionsStore.map.get(sample.session_id)}
                {@const project = session ? projectStore.forSession(session)?.label ?? session.project_label : null}
                <tr class="border-t border-edgerow">
                  <td><button type="button" class="text-left text-accent underline" onclick={() => onopen(sample.session_id, sample.turn_id)}>{session ? sessionName(session) : sample.session_id} · Turn {sample.turn_index}</button></td>
                  <td>{project ?? '—'}</td>
                  <td>{new Date(sample.completed_at).toLocaleString()}</td>
                  <td>{categoryOf(sample)}</td>
                  <td class="text-right font-mono">{count.format(sample.tokens)}</td>
                  <td>{session ? rating(sample.session_id, isSubagent(session)) : 'Unavailable'}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
        {#if lastPage > 0}
          <div class="flex flex-wrap items-center gap-3">
            <button type="button" onclick={() => { page = visiblePage - 1; }} disabled={visiblePage === 0} class="underline disabled:opacity-50">Previous turns</button>
            <span>Page {visiblePage + 1} / {lastPage + 1}</span>
            <button type="button" onclick={() => { page = visiblePage + 1; }} disabled={visiblePage === lastPage} class="underline disabled:opacity-50">Next turns</button>
          </div>
        {/if}
      {/if}
    {/if}
  </section>
{/if}
