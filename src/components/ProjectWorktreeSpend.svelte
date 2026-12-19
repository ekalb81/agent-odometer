<script lang="ts">
  import { accountingUnavailable } from '../lib/accountingAvailability';
  import { calendarEvidence } from '../lib/calendarActivity';
  import { formatCredits } from '../lib/currency';
  import { getProjectWorktreeSpend } from '../lib/ipc';
  import { historyStore } from '../lib/stores/history.svelte';
  import { providersStore } from '../lib/stores/providers.svelte';
  import { rates } from '../lib/stores/rates';
  import { scanStore } from '../lib/stores/scan.svelte';
  import { sessionsStore } from '../lib/stores/sessions.svelte';
  import type { BranchEvidence, ProjectWorktreeSpend, WorktreeSpendCost, WorktreeSpendGrouping } from '../lib/types';

  let { active, from, to, projects, projectLoaded, projectError }: {
    active: boolean;
    from: string | null;
    to: string | null;
    projects: { key: string; label: string; sessionIds: string[] }[];
    projectLoaded: boolean;
    projectError: string | null;
  } = $props();

  let open = $state(false);
  let projectKey = $state('');
  let grouping = $state<WorktreeSpendGrouping>('branch_and_directory');
  let report = $state<ProjectWorktreeSpend | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let retry = $state(0);
  const project = $derived(projects.find(({ key }) => projectKey === key));
  const scope = $derived(project ? JSON.stringify(project.sessionIds) : '');
  const coverage = $derived(calendarEvidence(historyStore.status, scanStore.status.complete));

  const branchLabels: Record<BranchEvidence, string> = {
    recorded: 'Recorded branch',
    before_first_branch: 'Before first observed branch',
    branch_unavailable: 'Branch unavailable',
    history_not_captured: 'Historical branch evidence unavailable',
    provider_unsupported: 'Provider does not record branch evidence',
  };

  $effect(() => {
    const rateCard = $rates;
    const mutation = sessionsStore.mutationLog.generation;
    const history = historyStore.status;
    const range = { from, to };
    const selection = projectKey;
    const requestedGrouping = grouping;
    const sessionScope = scope;
    void retry;
    report = null;
    error = null;
    loading = false;
    if (!active || !open || !sessionScope || !projectLoaded || projectError
      || coverage.state === 'pending' || coverage.state === 'unavailable') return;
    loading = true;
    let cancelled = false;
    const current = () => !cancelled && active && open && selection === projectKey
      && grouping === requestedGrouping
      && range.from === from && range.to === to && scope === sessionScope
      && mutation === sessionsStore.mutationLog.generation && rateCard === $rates
      && history === historyStore.status;
    const timer = setTimeout(async () => {
      if (!current()) return;
      try {
        const result = await getProjectWorktreeSpend(JSON.parse(sessionScope), range, requestedGrouping);
        if (current()) report = result;
      } catch (reason) {
        if (current()) error = accountingUnavailable(reason);
      } finally {
        if (current()) loading = false;
      }
    }, 200);
    return () => { cancelled = true; clearTimeout(timer); };
  });

  const showApi = $derived(report?.totals.some(({ api }) => api !== null) ?? false);
  const showBranch = $derived(grouping !== 'directory');
  const showCwd = $derived(grouping !== 'branch');
</script>

{#snippet cost(value: WorktreeSpendCost | null)}
  {#if value?.amount != null}
    {formatCredits(value.amount, value.currency)}
    {#if value.partial}<span class="text-ink-muted"> · partial</span>{/if}
    {#if value.estimated}<span class="text-ink-muted"> · estimated</span>{/if}
  {:else}
    <span class="text-ink-muted">{value ? 'Unavailable' : '—'}</span>
  {/if}
{/snippet}

<details class="bg-card border border-edge rounded-lg px-3 py-2" bind:open>
  <summary class="cursor-pointer text-xs font-semibold text-ink">Project branch &amp; worktree spend</summary>
  {#if open}
    <div class="space-y-2 mt-2">
      <div class="flex flex-wrap items-center gap-3">
        <label class="flex min-w-0 flex-wrap items-center gap-2 text-ink-muted">
          Project
          <select class="min-w-0 max-w-full bg-panel border border-edge rounded-sm text-ink"
            bind:value={projectKey} disabled={!projectLoaded || !!projectError}>
            <option value="">Select a project</option>
            {#if projectKey && !project}<option value={projectKey}>Unavailable project</option>{/if}
            {#each projects as choice (choice.key)}<option value={choice.key}>{choice.label}</option>{/each}
          </select>
        </label>
        <label class="flex flex-wrap items-center gap-2 text-ink-muted">
          Group by
          <select class="bg-panel border border-edge rounded-sm text-ink" bind:value={grouping}>
            <option value="branch_and_directory">Branch &amp; working directory</option>
            <option value="branch">Branch</option>
            <option value="directory">Working directory</option>
          </select>
        </label>
      </div>
      {#if projectError}
        <p role="alert" class="text-neg">Project choices unavailable. {projectError}</p>
      {:else if !projectLoaded}
        <p role="status" class="text-ink-muted">Loading project assignments…</p>
      {:else if projectKey && !project}
        <p role="status" class="text-ink-muted">The selected project is outside the current filters.</p>
      {:else if !projects.length}
        <p class="text-ink-muted">No projects match the current session filters.</p>
      {:else if project}
        <p class="text-ink-muted">Uses the current provider, session, and date filters. Branch and directory labels come from recorded session metadata where the provider supplies them.</p>
        {#if coverage.state === 'partial'}
          <p class="text-ink-muted" role="status">History coverage is partial. Totals reflect recorded usage.</p>
        {:else if coverage.state === 'pending'}
          <p class="text-ink-muted" role="status">Preparing session history…</p>
        {:else if coverage.state === 'unavailable'}
          <p class="text-ink-muted" role="status">{historyStore.status.failure?.message ?? 'History coverage is unavailable.'}</p>
        {/if}
        {#if error}
          <p role="alert" class="text-neg">{error} <button class="underline" type="button" onclick={() => retry++}>Retry</button></p>
        {:else if loading}
          <p role="status" class="text-ink-muted">Loading verified project spend…</p>
        {:else if report && !report.rows.length}
          <p class="text-ink-muted">No token usage recorded for this project in the selected scope.</p>
        {:else if report}
          <p class="text-ink-muted">{report.sessions} distinct {report.sessions === 1 ? 'session' : 'sessions'} · {report.retained_sessions} retained</p>
          <div class="overflow-x-auto">
            <table class="w-full text-left [&_th]:px-2 [&_td]:px-2 [&_tr]:border-b [&_tr]:border-edge [&_td]:py-1.5">
              <thead class="text-ink-muted"><tr>
                <th scope="col">Provider</th>
                {#if showBranch}<th scope="col">Branch</th>{/if}
                {#if showCwd}<th scope="col">Recorded working directory</th>{/if}
                <th scope="col" class="text-right">Sessions</th><th scope="col" class="text-right">Tokens</th>
                <th scope="col" class="text-right">Plan / API estimate</th>
                {#if showApi}<th scope="col" class="text-right">Codex API estimate</th>{/if}
              </tr></thead>
              <tbody>
                {#each report.rows as row}
                  <tr>
                    <td>{providersStore.displayName(row.harness)}</td>
                    {#if showBranch}<td>{row.branch ?? (row.evidence ? branchLabels[row.evidence] : 'Unavailable')}</td>{/if}
                    {#if showCwd}<td class="break-all">{row.cwd ?? 'Unavailable'}</td>{/if}
                    <td class="text-right font-mono">{row.sessions}</td>
                    <td class="text-right font-mono">{row.tokens.total_tokens.toLocaleString()}</td>
                    <td class="text-right whitespace-nowrap">{@render cost(row.plan)}</td>
                    {#if showApi}<td class="text-right whitespace-nowrap">{@render cost(row.api)}</td>{/if}
                  </tr>
                {/each}
              </tbody>
              <tfoot>
                {#each report.totals as total (total.harness)}
                  <tr class="font-semibold">
                    <th scope="row" colspan={1 + Number(showBranch) + Number(showCwd)}>{providersStore.displayName(total.harness)} total</th>
                    <td class="text-right font-mono">{total.sessions}</td>
                    <td class="text-right font-mono">{total.tokens.total_tokens.toLocaleString()}</td>
                    <td class="text-right whitespace-nowrap">{@render cost(total.plan)}</td>
                    {#if showApi}<td class="text-right whitespace-nowrap">{@render cost(total.api)}</td>{/if}
                  </tr>
                {/each}
              </tfoot>
            </table>
          </div>
          <p class="text-ink-muted">A session can contribute to multiple rows. Totals count each session once. Retained sessions keep any branch evidence captured while their sources were available.</p>
        {/if}
      {/if}
    </div>
  {/if}
</details>
