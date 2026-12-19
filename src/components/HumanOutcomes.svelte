<script lang="ts">
  import type { SessionSummary } from '../lib/types';
  import { humanOutcomeReport } from '../lib/humanOutcomes';
  import { organizationStore } from '../lib/stores/organization.svelte';
  import { writeExport } from '../lib/ipc';
  import CuratedDataset from './CuratedDataset.svelte';
  let { sessions }: { sessions: SessionSummary[] } = $props();
  const report = $derived(humanOutcomeReport(sessions, organizationStore.summaries, organizationStore.recoveryUnrestored));
  let busy = $state(false);
  let error = $state<string | null>(null);
  let datasetOpen = $state(false);
  async function exportOutcomes() {
    busy = true; error = null;
    try {
      await writeExport('odometer-human-outcomes.json', 'json', JSON.stringify({
        measurement: 'Explicit human labels. One root session plus linked subagent work forms a task; subagent labels are excluded from this denominator. Repair minutes are user-reported; observed session duration and accepted end-to-end delivery time are not measured here.',
        recovery_backup_unrestored: organizationStore.recoveryUnrestored, ...report,
      }, null, 2) + '\n');
    } catch (cause) { error = String(cause); }
    finally { busy = false; }
  }
</script>

<details class="bg-card border border-edge rounded-lg px-3 py-2" aria-label="Recorded task outcomes">
  <summary class="cursor-pointer text-xs font-semibold text-ink">Recorded task outcomes · whole-task ratings for selected sessions</summary>
  <div class="space-y-2 mt-3 text-xs">
    <p class="text-ink-muted">To add or edit labels, select a session in the Sessions tab and open <strong>Edit organization</strong>. One root session and its linked subagent work form one task. Subagent labels remain local and are excluded from this summary.</p>
    {#if organizationStore.busy}<p role="status">Loading recorded task outcomes…</p>
    {:else if organizationStore.error}<p role="alert">Recorded task outcomes unavailable: {organizationStore.error}</p>
    {:else}
      {#if organizationStore.recoveryUnrestored}<p class="text-amber-500">Earlier labels and repair notes remain in the recovery backup. Unrestored ratings are unavailable, not unrated.</p>{/if}
      {#if report.tasks_omitted}<p class="text-amber-500">Limited to the first {report.tasks} filtered tasks; {report.tasks_omitted} tasks are outside these counts. Narrow filters for a complete report.</p>{/if}
      <div class="grid grid-cols-2 sm:grid-cols-4 gap-2">
        <div class="rounded-sm border border-edge bg-panel px-2.5 py-1.5"><span class="block text-[10px] text-ink-faint uppercase">Labeled</span><span class="font-mono font-semibold text-ink">{report.labelled} / {report.tasks}</span></div>
        <div class="rounded-sm border border-edge bg-panel px-2.5 py-1.5"><span class="block text-[10px] text-ink-faint uppercase">Accepted</span><span class="font-mono font-semibold text-pos">{report.accepted}</span></div>
        <div class="rounded-sm border border-edge bg-panel px-2.5 py-1.5"><span class="block text-[10px] text-ink-faint uppercase">Rejected</span><span class="font-mono font-semibold text-neg">{report.rejected}</span></div>
        <div class="rounded-sm border border-edge bg-panel px-2.5 py-1.5"><span class="block text-[10px] text-ink-faint uppercase">Unresolved</span><span class="font-mono font-semibold text-ink">{report.unresolved}</span></div>
      </div>
      <p class="text-ink-muted">{report.not_rated} not rated · {report.metadata_missing} ratings unavailable · {report.subagents_excluded} subagent {report.subagents_excluded === 1 ? 'session' : 'sessions'} excluded</p>
      <p>First-pass acceptance: {report.first_pass_reported ? `${report.first_pass_accepted} / ${report.first_pass_reported} explicitly reported` : 'Unavailable — no explicit reports'}. {report.labelled - report.first_pass_reported} labeled {report.labelled - report.first_pass_reported === 1 ? 'task lacks' : 'tasks lack'} first-pass evidence.</p>
      <p>User-reported repair time: {report.repair_minutes == null ? 'Unavailable' : `${report.repair_minutes} minutes`} · reported for {report.repair_reported} / {report.tasks} tasks.</p>
      <p class="text-ink-muted">Ratings apply to the entire task, even when the date filter selects part of its activity. Repair time is separate from observed session duration. Accepted end-to-end delivery time is not measured. These labels produce no productivity score or causal claim.</p>
      <div class="flex flex-wrap gap-2">
        <button class="px-2.5 py-1 rounded-sm border border-edge bg-app text-accent-cost font-medium hover:bg-panel disabled:opacity-45" disabled={busy || !report.tasks} onclick={() => void exportOutcomes()}>Export recorded task outcomes JSON</button>
        <button class="px-2.5 py-1 rounded-sm border border-edge bg-app text-accent-cost font-medium hover:bg-panel" onclick={() => { datasetOpen = true; }}>Review local dataset</button>
      </div>
      <p class="text-ink-muted">This explicit export contains labels, optional effort, and coverage counts. Private notes stay out of all exports, diagnostics, logs, and MCP; ordinary session exports omit human outcomes.</p>
    {/if}
    {#if error}<p role="alert">{error}</p>{/if}
  </div>
</details>
{#if datasetOpen}<CuratedDataset onclose={() => { datasetOpen = false; }} />{/if}
