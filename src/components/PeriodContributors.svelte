<script lang="ts">
  import { formatCredits } from '../lib/currency';
  import { costDifference, orderContributors, type CurrencyComparison, type PeriodValue } from '../lib/periodComparison';

  let { comparison, pricesCurrent, showProjects, onReview }: {
    comparison: CurrencyComparison; pricesCurrent: boolean; showProjects: boolean; onReview: (id: string) => void;
  } = $props();
  let dimension = $state<'projects' | 'models'>('projects');
  let selected = $state<string | null>(null);
  let groupLimit = $state(20);
  let limit = $state(20);
  const effectiveDimension = $derived(showProjects ? dimension : 'models');
  const groups = $derived(orderContributors(comparison[effectiveDimension].values()));
  const group = $derived(selected === null ? null : comparison[effectiveDimension].get(selected));
  const sessions = $derived(group ? orderContributors(group.sessions.values()) : []);
  const money = (value: number | null) => pricesCurrent && value !== null ? formatCredits(value, comparison.currency) : 'Unavailable';
  function changeDimension(next: typeof dimension) {
    dimension = next;
    selected = null;
    groupLimit = 20;
  }
</script>

{#snippet costs(values: [PeriodValue, PeriodValue])}
  <td class="px-2 py-1 text-end font-mono">{money(values[0].cost)}{#if pricesCurrent && values[0].fallback}<span aria-label="Fallback rates used">*</span>{/if}</td>
  <td class="px-2 py-1 text-end font-mono">{money(values[1].cost)}{#if pricesCurrent && values[1].fallback}<span aria-label="Fallback rates used">*</span>{/if}</td>
  <td class="px-2 py-1 text-end font-mono">{money(costDifference(values))}</td>
{/snippet}

<div class="flex flex-wrap gap-2" role="group" aria-label={`Cost breakdown in ${comparison.currency}`}>
  {#if showProjects}
    <button type="button" class="rounded-sm border border-edge px-2 py-1 aria-pressed:bg-accent-chipbg aria-pressed:text-accent-chipfg" aria-pressed={effectiveDimension === 'projects'} onclick={() => changeDimension('projects')}>By project</button>
  {/if}
  <button type="button" class="rounded-sm border border-edge px-2 py-1 aria-pressed:bg-accent-chipbg aria-pressed:text-accent-chipfg" aria-pressed={effectiveDimension === 'models'} onclick={() => changeDimension('models')}>By model</button>
</div>
{#if groups.length > 0}
  <div class="overflow-x-auto">
    <table class="w-full text-left" aria-label={`Costs by ${effectiveDimension === 'projects' ? 'project' : 'model'} in ${comparison.currency}`}>
      <thead class="text-ink-muted"><tr><th scope="col" class="px-2 py-1">{effectiveDimension === 'projects' ? 'Project' : 'Model'}</th><th scope="col" class="px-2 py-1 text-end">A</th><th scope="col" class="px-2 py-1 text-end">B</th><th scope="col" class="px-2 py-1 text-end">Change</th></tr></thead>
      <tbody>
        {#each groups.slice(0, groupLimit) as row (row.id)}
          <tr class="border-t border-edge">
            <th scope="row" class="px-2 py-1 font-medium">
              <button type="button" class="break-all text-left text-accent-chipfg underline" aria-expanded={row.id === selected} onclick={() => { selected = row.id === selected ? null : row.id; limit = 20; }}>{row.label}</button>
            </th>
            {@render costs(row.values)}
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
  {#if groups.length > groupLimit}
    <button type="button" class="text-accent-chipfg underline" onclick={() => groupLimit += 20}>Show more {effectiveDimension} ({groups.length - groupLimit} remaining)</button>
  {/if}
{:else}
  <p class="text-ink-muted">No {effectiveDimension === 'projects' ? 'project' : 'model'} contributions in these periods.</p>
{/if}
{#if group}
  <div class="space-y-2 rounded-sm border border-edge p-2">
    <h4 class="font-semibold">Contributing sessions · {group.label}</h4>
    <p class="text-ink-muted">Costs are the session’s contribution to this row in each period.</p>
    <div class="overflow-x-auto">
      <table class="w-full text-left" aria-label={`Contributing sessions for ${group.label}`}>
        <thead class="text-ink-muted"><tr><th scope="col" class="px-2 py-1">Session</th><th scope="col" class="px-2 py-1 text-end">A</th><th scope="col" class="px-2 py-1 text-end">B</th><th scope="col" class="px-2 py-1 text-end">Change</th></tr></thead>
        <tbody>
          {#each sessions.slice(0, limit) as row (row.id)}
            <tr class="border-t border-edge">
              <th scope="row" class="px-2 py-1 font-medium"><button type="button" class="max-w-72 truncate text-left text-accent-chipfg underline" title={row.label} onclick={() => onReview(row.id)}>{row.label}</button></th>
              {@render costs(row.values)}
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    {#if sessions.length > limit}
      <button type="button" class="text-accent-chipfg underline" onclick={() => limit += 20}>Show more sessions ({sessions.length - limit} remaining)</button>
    {/if}
  </div>
{/if}
