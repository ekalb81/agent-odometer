<script lang="ts">
  import { onDestroy } from 'svelte';
  import { getRepeatedPrompts } from '../lib/ipc';
  import type { RepeatedPrompt, RepeatedPromptsReport } from '../lib/types';
  import TranscriptInspector from './TranscriptInspector.svelte';

  interface Props {
    projects: { key: string; label: string }[];
    projectLoaded: boolean;
    projectError: string | null;
    projectRevision: number;
    provider: string | null;
  }
  let { projects, projectLoaded, projectError, projectRevision, provider }: Props = $props();
  let open = $state(false);
  let projectKey = $state('');
  let busy = $state(false);
  let report = $state<RepeatedPromptsReport | null>(null);
  let error = $state<string | null>(null);
  let copyStatus = $state('');
  let source = $state<RepeatedPrompt | null>(null);
  let epoch = 0;
  const canScan = $derived(open && projectLoaded && !projectError && projects.some(project => project.key === projectKey));
  const coverage = $derived(report?.coverage);
  const partial = $derived(coverage && (!coverage.scope_complete || coverage.partial_sessions > 0 ||
    coverage.unavailable_sessions > 0 || coverage.unscanned_sessions > 0 || coverage.limit_reached));

  function resetReport() {
    epoch += 1;
    report = null;
    error = null;
    copyStatus = '';
    source = null;
  }

  $effect(() => {
    // Assignment changes invalidate a visible result, including merges which keep the same key.
    void projectRevision;
    void provider;
    if (!canScan && !projectLoaded) projectKey = '';
    resetReport();
  });
  onDestroy(() => { epoch += 1; });

  async function scan() {
    if (!canScan || busy) return;
    resetReport();
    const current = epoch;
    busy = true;
    try {
      const result = await getRepeatedPrompts({ project_key: projectKey, provider });
      if (current === epoch) report = result;
    } catch (cause) {
      if (current === epoch) error = String(cause);
    } finally {
      busy = false;
    }
  }

  async function copyPrompt(text: string) {
    const current = epoch;
    copyStatus = '';
    try {
      await navigator.clipboard.writeText(text);
      if (current === epoch) copyStatus = 'Prompt copied.';
    } catch {
      if (current === epoch) copyStatus = 'Could not access the clipboard.';
    }
  }
</script>

<details class="bg-card border border-edge rounded-lg px-3 py-2" bind:open>
  <summary class="cursor-pointer text-xs font-semibold text-ink">Repeated prompts</summary>
  {#if open}
    <div class="space-y-3 py-2 text-xs">
      <p class="text-ink-muted">Scan the full history of one project on this provider tab. Examples come from original local transcripts and may contain sensitive text.</p>
      {#if !projectLoaded}
        <p role="status" class="text-ink-muted">Loading projects…</p>
      {:else if projectError}
        <p role="alert" class="text-ink">Could not load projects.</p>
      {:else if projects.length === 0}
        <p role="status" class="text-ink-muted">No projects available on this tab.</p>
      {:else}
        <div class="flex flex-wrap items-end gap-2">
          <label class="block min-w-0 max-w-full text-ink">
            <span class="mb-1 block">Project</span>
            <select aria-label="Project" class="max-w-full rounded-sm border border-edge bg-panel px-2 py-1 text-ink" bind:value={projectKey} onchange={resetReport}>
              <option value="">Choose a project</option>
              {#each projects as project (project.key)}
                <option value={project.key}>{project.label}</option>
              {/each}
            </select>
          </label>
          <button type="button" class="rounded-sm border border-edge bg-panel px-3 py-1 text-ink hover:bg-(--row-hover) disabled:opacity-50" disabled={!canScan || busy} onclick={() => void scan()}>
            Scan prompts
          </button>
        </div>
      {/if}
      {#if busy}
        <p role="status" class="text-ink-muted">Reading project transcripts…</p>
      {/if}
      {#if error}
        <p role="alert" class="text-ink">{error}</p>
      {/if}
      {#if report && coverage}
        <p class="text-ink-muted">
          {#if partial}<strong class="text-ink">Partial coverage.</strong>{/if}
          {coverage.complete_sessions} of {coverage.project_sessions} project sessions fully read (excluding subagents).
          {#if coverage.partial_sessions > 0}{coverage.partial_sessions} partially read.{/if}
          {#if coverage.unavailable_sessions > 0}{coverage.unavailable_sessions} unavailable.{/if}
          {#if coverage.unscanned_sessions > 0}{coverage.unscanned_sessions} unscanned.{/if}
          {#if !coverage.scope_complete}Session history coverage is incomplete.{/if}
          {#if coverage.limit_reached}The scan reached a read limit.{/if}
        </p>
        {#if report.groups.length === 0}
          <p role="status" class="text-ink">No repeated prompts found in the records read.</p>
        {:else}
          <p class="text-ink-muted">
            {#if report.repeated_groups > report.groups.length}Showing {report.groups.length} of {/if}
            {report.repeated_groups} repeated {report.repeated_groups === 1 ? 'prompt' : 'prompts'}.
            Matches preserve case and internal whitespace. Outer whitespace and line endings are normalized.
          </p>
          <ol class="space-y-2">
            {#each report.groups as group (group.record_id)}
              <li class="min-w-0 rounded-sm border border-edge bg-panel p-2">
                <p class="font-medium text-ink">
                  {group.occurrences} occurrences · {group.sessions} {group.sessions === 1 ? 'session' : 'sessions'}
                </p>
                <textarea aria-label="Original prompt example" readonly rows="3" class="my-2 block w-full resize-y rounded-sm border border-edge px-2 py-1 font-mono text-ink" value={group.text}></textarea>
                <div class="flex flex-wrap gap-3">
                  <button type="button" class="text-accent hover:underline" onclick={() => void copyPrompt(group.text)}>Copy prompt</button>
                  <button type="button" class="text-accent hover:underline" onclick={() => { source = group; }}>Open source record</button>
                </div>
              </li>
            {/each}
          </ol>
          <p role="status" class="text-ink-muted">{copyStatus}</p>
        {/if}
      {/if}
    </div>
  {/if}
</details>

{#if source}
  <TranscriptInspector sessionId={source.session_id} recordId={source.record_id} onclose={() => { source = null; }} />
{/if}
