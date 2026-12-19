<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { searchAcrossSessionContent, searchSessionContent, resolveRetainedSearchTarget } from '../lib/ipc';
  import type { AcrossTranscriptSearchCursor, AcrossTranscriptSearchPage, AcrossTranscriptSearchSelection, TranscriptSearchCursor, TranscriptSearchPage, TranscriptSearchHit, TranscriptSearchTarget, RetainedSearchLanding } from '../lib/types';
  import TranscriptInspector from './TranscriptInspector.svelte';
  type Props = ({ sessionId: string; selection?: never } | { selection: AcrossTranscriptSearchSelection; sessionId?: never }) & { onclose: () => void };
  let { sessionId, selection, onclose }: Props = $props();
  const batchSize = 16; // Matches the Rust request limit.
  let provider = $state('');
  let project = $state('');
  let acrossPage = $state<AcrossTranscriptSearchPage | null>(null);
  let acrossCursor = $state<AcrossTranscriptSearchCursor | null>(null);
  let batchStart = $state(0);
  let finished = $state(0);
  let incomplete = $state(0);
  let matches = $state(0);
  const providers = $derived(new Map(selection?.candidates.map(candidate => [candidate.provider, candidate.providerLabel])));
  const providersCandidates = $derived(selection?.candidates.filter(candidate => !provider || candidate.provider === provider) ?? []);
  const projects = $derived([...new Map(providersCandidates.map(candidate => [candidate.project, candidate.projectLabel])).entries()]
    .sort((a, b) => a[1].localeCompare(b[1])));
  const candidates = $derived(providersCandidates.filter(candidate => !project || candidate.project === project));
  const candidateById = $derived(new Map(candidates.map(candidate => [candidate.id, candidate])));
  const hasMoreAcross = $derived(Boolean(acrossCursor) || batchStart < candidates.length);
  let dialog: HTMLDialogElement;
  let landingElement = $state<HTMLElement>();
  let acrossHeading = $state<HTMLHeadingElement>();
  let query = $state('');
  let conversation = $state(true);
  let toolCalls = $state(false);
  let toolResults = $state(false);
  let page = $state<TranscriptSearchPage | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let sourceTarget = $state<Extract<TranscriptSearchTarget, { kind: 'source_record' }> | null>(null);
  let landing = $state<RetainedSearchLanding | null>(null);
  let opening = $state(false);
  let landingError = $state(false);
  let generation = 0;
  const emptyScope = $derived(!conversation && !toolCalls && !toolResults);

  function invalidate(): void {
    generation++;
    page = null; loading = false; error = null;
    acrossPage = null; acrossCursor = null; batchStart = 0; finished = 0; incomplete = 0; matches = 0;
    sourceTarget = null; landing = null; opening = false; landingError = false;
  }
  $effect(() => {
    void sessionId; void selection;
    provider = ''; project = '';
    query = ''; conversation = true; toolCalls = false; toolResults = false;
    invalidate();
    return () => { generation++; };
  });
  onMount(() => { dialog.showModal(); return () => { generation++; }; });

  async function search(cursor: TranscriptSearchCursor | null = null): Promise<void> {
    if (!sessionId || !query.trim() || emptyScope) return;
    const request = ++generation;
    page = null; landing = null; landingError = false; opening = false; error = null; loading = true;
    try {
      const result = await searchSessionContent({ session_id: sessionId, query, scope: { conversation, tool_calls: toolCalls, tool_results: toolResults }, cursor });
      if (request === generation) page = result;
    } catch {
      if (request === generation) error = 'The search could not finish. The source or retained snapshot may have changed. Search again from the start.';
    } finally { if (request === generation) loading = false; }
  }
  async function searchAcross(reset = false): Promise<void> {
    if (!query.trim() || emptyScope || !candidates.length || loading || opening) return;
    if (reset) invalidate();
    const request = ++generation;
    const session_ids = candidates.slice(batchStart, batchStart + batchSize).map(candidate => candidate.id);
    landing = null; landingError = false; error = null; loading = true;
    try {
      const result = await searchAcrossSessionContent({
        session_ids, query, scope: { conversation, tool_calls: toolCalls, tool_results: toolResults }, cursor: acrossCursor,
      });
      if (request !== generation) return;
      acrossPage = result;
      finished += result.finished_sessions;
      incomplete += result.incomplete_unmatched_sessions;
      matches += result.hits.length;
      acrossCursor = result.next_cursor;
      if (!acrossCursor) batchStart += session_ids.length;
      if (!reset && !hasMoreAcross) {
        await tick();
        if (request === generation) acrossHeading?.focus();
      }
    } catch {
      if (request === generation) error = 'This search pass could not finish. Retry it or search again from the start.';
    } finally { if (request === generation) loading = false; }
  }

  async function open(hit: TranscriptSearchHit): Promise<void> {
    if (hit.target.kind === 'source_record') { sourceTarget = hit.target; return; }
    const request = ++generation;
    opening = true; landing = null; landingError = false;
    try {
      const result = await resolveRetainedSearchTarget(hit.target);
      if (request !== generation) return;
      landing = result;
      await tick();
      if (request === generation) landingElement?.focus();
    } catch { if (request === generation) landingError = true; }
    finally { if (request === generation) opening = false; }
  }
  function label(kind: string): string { return kind.replaceAll('_', ' '); }
  function issueLabel(issue: string): string {
    const labels: Record<string, string> = {
      retained_prompt_and_final_reply_only: 'Only retained prompt and final reply fields are searched; these can be truncated',
      retained_matches_may_overlap_source: 'Retained matches are separate from source records and may overlap them',
      retained_fields_truncated: 'Retained fields may omit content after 500 characters; full fields were not searched',
      retained_snapshot_too_large: 'The retained snapshot exceeds the 8 MiB search limit and was not searched',
      retained_snapshot_unsupported: 'This retained snapshot format cannot be searched',
      retained_messages_unavailable: 'Retained messages are unavailable',
      retained_history_unavailable: 'Retained history is unavailable',
      unrecognized_content_not_searched: 'Unrecognized content was not searched',
      record_too_large: 'An oversized source record was not searched',
    };
    return labels[issue] ?? label(issue);
  }
</script>

{#snippet result(hit: TranscriptSearchHit, title?: string, detail?: string)}
  <article>
    {#if title}<h3>{title}</h3>{/if}
    {#if detail}<p>{detail}</p>{/if}
    <button type="button" disabled={opening || loading} onclick={() => open(hit)}>Open {hit.target.kind === 'source_record' ? 'source record' : 'retained message'} · {label(hit.content_kind)}</button>
    <pre>{hit.snippet.truncated_before ? '…' : ''}{hit.snippet.text.slice(0, hit.snippet.match_start)}<mark>{hit.snippet.text.slice(hit.snippet.match_start, hit.snippet.match_end)}</mark>{hit.snippet.text.slice(hit.snippet.match_end)}{hit.snippet.truncated_after ? '…' : ''}</pre>
  </article>
{/snippet}

<dialog bind:this={dialog} onclose={onclose} onkeydown={(event) => { if (event.key === 'Escape') event.stopPropagation(); }} aria-labelledby="content-search-heading">
  <div class="search">
    <header><div><h2 id="content-search-heading">{selection ? 'Search transcripts' : 'Search session content'}</h2><p>Local, literal search · conversation messages selected by default</p></div><button type="button" onclick={() => dialog.close()}>Close search</button></header>
    <form onsubmit={(event) => { event.preventDefault(); if (selection) void searchAcross(true); else void search(); }}>
      <div class="query-row">
        <label class="query">Find text <input bind:value={query} oninput={invalidate} maxlength="256" placeholder={selection ? 'Search messages in matching sessions' : 'Search this session’s messages'} /></label>
        <button type="submit" class="primary" disabled={!query.trim() || emptyScope || (selection && (!candidates.length || loading || opening))}>Search</button>
      </div>
      {#if selection}
        <div class="search-filters">
          <label>Provider <select bind:value={provider} onchange={() => { project = ''; invalidate(); }}><option value="">Any visible provider</option>{#each providers as [id, name] (id)}<option value={id}>{name}</option>{/each}</select></label>
          <label>Project <select bind:value={project} onchange={invalidate}><option value="">All projects</option>{#each projects as [id, name] (id)}<option value={id}>{name}</option>{/each}</select></label>
        </div>
        <p class="scope">{selection.dateLabel} · {candidates.length} {candidates.length === 1 ? 'session' : 'sessions'} in the current Sessions filters. Date filters select sessions by overlap.</p>
      {/if}
      <fieldset><legend>Content to search</legend>
        <label><input type="checkbox" bind:checked={conversation} onchange={invalidate} /> Conversation messages</label>
        <label><input type="checkbox" bind:checked={toolCalls} onchange={invalidate} /> Tool call arguments</label>
        <label><input type="checkbox" bind:checked={toolResults} onchange={invalidate} /> Tool results and errors</label>
      </fieldset>
    </form>
    <div class="results" aria-busy={loading}>
      {#if loading}<p role="status">{selection ? 'Searching transcripts…' : 'Searching a bounded content page…'}</p>{/if}
      {#if error}<p role="alert">{error}</p>{/if}
      {#if selection && !selection.discoveryComplete}<p role="status">Session discovery or history was still loading when this search opened. Reopen it to include newly available sessions.</p>{/if}
      {#if selection && candidates.length === 0}<p>No sessions are in this search scope.</p>{/if}
      {#if acrossPage}
        <h3 bind:this={acrossHeading} tabindex="-1">Matching sessions</h3>
        <p role="status">{finished} of {candidates.length} sessions checked · {matches} {matches === 1 ? 'matching session' : 'matching sessions'}{hasMoreAcross ? ' so far' : ''}. Shows one match per session.</p>
        <p>Examined {acrossPage.scanned_records} source records and {acrossPage.scanned_messages} retained fields in this pass.</p>
        {#if incomplete}<p>Incomplete source coverage in {incomplete} {incomplete === 1 ? 'session' : 'sessions'} without a match. Unsearched content may contain additional matches.</p>{/if}
        {#if acrossPage.hits.length === 0}<p>No matches in this search pass.</p>{/if}
        {#each acrossPage.hits as hit (hit.target.session_id)}
          {@const candidate = candidateById.get(hit.target.session_id)}
          {@render result(hit, candidate?.title, candidate ? candidate.providerLabel + ' · ' + candidate.projectLabel : undefined)}
        {/each}
        {#if hasMoreAcross}
          <button type="button" disabled={loading || opening} onclick={() => searchAcross()}>Continue search</button>
        {/if}
      {/if}
      {#if page}
        <h3>{page.phase === 'source' ? 'Source record matches' : 'Retained message matches'}</h3>
        <p>{page.phase === 'source' ? 'Matching records' : 'Matching retained fields'} on this page: {page.hits.length}. Examined {page.phase === 'source' ? `${page.scanned_records} source records` : `${page.scanned_messages} retained fields`}.</p>
        {#if page.issues.length}<p role="status">{page.issues.map(issueLabel).join('; ')}.</p>{/if}
        {#if page.hits.length === 0}<p>No matches in the examined {page.phase === 'source' ? 'source' : 'retained'} page.</p>{/if}
        {#each page.hits as hit, index (index)}
          {@render result(hit)}
        {/each}
        {#if page.source_complete}<p>Reached the current source end for this search. Match counts describe each page, not every occurrence.</p>
        {:else}<p>Source coverage is partial. Unsearched or unavailable content may contain more matches.</p>{/if}
        {#if page.retained_complete}<p>Reached the end of retained prompt and final reply fields. Other messages and tool bodies are not retained.</p>{/if}
        {#if page.next_cursor}<button type="button" disabled={opening} onclick={() => search(page!.next_cursor)}>Search {page.next_cursor.position.phase === 'retained' && page.phase === 'source' ? 'retained messages' : 'next page'}</button>{/if}
      {/if}
      {#if opening}<p role="status">Opening the exact retained message…</p>{/if}
      {#if landingError}<p role="alert">This retained message is no longer available in the reviewed snapshot. Search again; no other message was selected.</p>{/if}
      {#if landing}
        <section bind:this={landingElement} tabindex="-1" class="landing" aria-label="Selected retained message">
          <h3>Retained {landing.target.kind === 'retained_turn' ? label(landing.target.field) : 'message'}</h3>
          <p>Snapshot field · source content may be missing{landing.truncated ? ' · text may be truncated' : ''}</p><pre>{landing.text}</pre>
        </section>
      {/if}
    </div>
  </div>
</dialog>
{#if sourceTarget}<TranscriptInspector sessionId={sourceTarget.session_id} recordId={sourceTarget.record_id} blockIndex={sourceTarget.block_index} onclose={() => { sourceTarget = null; }} />{/if}

<style>
  dialog { width: min(960px, calc(100vw - 32px)); height: min(820px, calc(100vh - 32px)); max-width: none; max-height: none; margin: auto; padding: 0; overflow: hidden; border: 1px solid var(--border); border-radius: 12px; background: var(--panel); color: var(--text); }
  dialog::backdrop { background: #0009; }
  .search { padding: 20px; height: 100%; min-height: 0; display: flex; flex-direction: column; }
  .results { overflow: auto; min-height: 0; flex: 1; }
  header { display: flex; justify-content: space-between; align-items: start; gap: 16px; flex-shrink: 0; }
  h2 { font-size: 18px; font-weight: 600; } h3 { font-size: 14px; font-weight: 600; }
  p { margin: 8px 0; font-size: 12px; color: var(--muted); }
  form { display: grid; gap: 12px; margin: 16px 0; flex-shrink: 0; }
  .query-row { display: flex; align-items: end; gap: 8px; }
  .query { display: grid; gap: 6px; font-size: 13px; flex: 1; min-width: 0; }
  .search-filters { display: flex; flex-wrap: wrap; gap: 8px 16px; }
  .search-filters label { display: grid; gap: 4px; min-width: 0; max-width: 100%; }
  .search-filters select { max-width: min(100%, 20rem); }
  .scope { margin: 0; }
  input:not([type]), select { background: var(--card); border: 1px solid var(--border); border-radius: 6px; padding: 8px; }
  fieldset { display: flex; gap: 14px; flex-wrap: wrap; font-size: 12px; } legend { margin-bottom: 6px; color: var(--muted); } fieldset label { display: flex; gap: 6px; align-items: center; }
  button { font-size: 12px; color: var(--accent-action, var(--accent-cost)); background: var(--card); border: 1px solid var(--border); padding: 6px 10px; border-radius: 6px; width: fit-content; font-weight: 500; } button.primary { background: var(--accent-tab); color: #fff; border-color: transparent; padding: 8px 14px; } button:disabled { opacity: .55; cursor: not-allowed; } button:hover:enabled { background: var(--panel); } button.primary:hover:enabled { opacity: .9; background: var(--accent-tab); }
  article, .landing { background: var(--card); border: 1px solid var(--border); padding: 12px; margin: 12px 0; border-radius: 8px; }
  pre { white-space: pre-wrap; overflow-wrap: anywhere; font-size: 12px; margin: 10px 0 0; font-family: inherit; }
  mark { background: #a68e2440; color: inherit; }
  .landing:focus, button:focus-visible, input:focus-visible, select:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  @media (max-height: 570px) { .search { overflow: auto; } .results { overflow: visible; flex: none; } }
  @media (max-width: 600px) { .search { padding: 14px; } header { flex-wrap: wrap; } fieldset { flex-direction: column; gap: 8px; } }
</style>
