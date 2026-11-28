<script lang="ts">
  import type { CatalogSource, ToolCatalog, ToolLoading, ToolObservation } from '../lib/types';

  let { catalog, observations }: { catalog?: ToolCatalog; observations: ToolObservation[] } = $props();
  let open = $state(false);

  const sourceLabels: Record<CatalogSource, string> = {
    codex_dynamic_tools: 'Codex dynamic tools',
    codex_additional_tools: 'Codex additional tools',
    codex_tool_search: 'Codex tool search results',
    claude_init: 'Claude Code initialization',
    claude_request_shape: 'Claude Code request shapes',
    claude_deferred_tools: 'Claude Code deferred tools',
  };

  const loadingLabels: Record<ToolLoading, string> = {
    eager: 'Eager',
    deferred: 'Deferred',
    mixed: 'Eager and deferred',
    unknown: 'Unknown',
  };

  const identifier = /^[a-zA-Z0-9_.-]{1,128}$/;
  const numberFormat = new Intl.NumberFormat();

  const rows = $derived.by(() => {
    const tools = new Map<string, { name: string; loading?: ToolLoading; calls: number }>();
    for (const [name, loading] of Object.entries(catalog?.offers ?? {})) {
      tools.set(name, { name, loading, calls: 0 });
    }
    for (const { name, namespace } of observations) {
      if (name === 'unknown' || !identifier.test(name) || (namespace != null && !identifier.test(namespace))) continue;
      const key = namespace == null ? name : `${namespace}/${name}`;
      const row = tools.get(key);
      if (row) row.calls += 1;
      else tools.set(key, { name: key, calls: 1 });
    }
    return [...tools.values()].sort((a, b) => b.calls - a.calls || a.name.localeCompare(b.name));
  });

  const offerCount = $derived(Object.keys(catalog?.offers ?? {}).length);
  const calledCount = $derived(rows.filter(({ calls }) => calls > 0).length);
  const matchedCount = $derived(rows.filter(({ calls, loading }) => calls > 0 && loading !== undefined).length);
</script>

<details class="rounded-lg border border-edge bg-card px-2.5 py-2" bind:open>
  <summary class="cursor-pointer text-[11px] text-ink">
    <span class="font-semibold">Tool catalog and calls</span>
    <span class="ml-1 text-ink-muted">· {catalog ? 'Partial coverage' : 'Coverage unknown'}</span>
  </summary>

  {#if open}
    <div class="mt-2 space-y-2 text-[11px] text-ink-muted">
      {#if catalog}
        <p>
          Recorded by {catalog.sources.map((source) => sourceLabels[source]).join(', ')}.
          {#if catalog.limited}The catalog reached its storage limit.{/if}
        </p>
        <p>
          {numberFormat.format(offerCount)} distinct tools reported.
          {numberFormat.format(matchedCount)} of those had an observed call.
        </p>
      {:else}
        <p>This session has no recorded catalog evidence.</p>
      {/if}
      <p>{numberFormat.format(calledCount)} distinct tools had an observed named call across the session.</p>
      {#if rows.length > 0}
        <div class="max-h-72 overflow-auto">
          <table class="w-full border-collapse text-left">
            <thead class="sticky top-0 bg-card text-ink-muted">
              <tr class="border-b border-edge">
                <th scope="col" class="py-1 pr-2">Tool</th>
                <th scope="col" class="py-1 pr-2">Reported loading</th>
                <th scope="col" class="py-1 text-right">Observed calls</th>
              </tr>
            </thead>
            <tbody>
              {#each rows as row (row.name)}
                <tr class="border-b border-edge last:border-b-0">
                  <th scope="row" class="break-all py-1 pr-2 text-left font-mono font-normal text-ink">{row.name}</th>
                  <td class="py-1 pr-2">{row.loading === undefined ? 'Unreported' : loadingLabels[row.loading]}</td>
                  <td class="py-1 text-right font-mono">{numberFormat.format(row.calls)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </div>
  {/if}
</details>
