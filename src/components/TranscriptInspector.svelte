<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { getTranscriptPage, getRecordBookmarks, editRecordBookmark, findTranscriptTool, findTranscriptChild } from '../lib/ipc';
  import { formatShortDateTime } from '../lib/format';
  import { organizationStore } from '../lib/stores/organization.svelte';
  import type { TranscriptCursor, TranscriptPage, TranscriptRecord, RecordBookmark, RecordBookmarkList, TranscriptStamp, TranscriptToolAnchor } from '../lib/types';
  let { sessionId, sessionTitle = null, recordId = null, blockIndex = null, embedded = false, onclose }: { sessionId: string; sessionTitle?: string | null; recordId?: string | null; blockIndex?: number | null; embedded?: boolean; onclose: () => void } = $props();
  let dialog: HTMLElement;
  let page = $state<TranscriptPage | null>(null);
  let loading = $state(false);
  let error = $state<string | null>(null);
  let anchor = $state('');
  let selected = $state<string | null>(null);
  let expanded = $state(new Set<string>());
  type Location = {
    session: string;
    cursor: TranscriptCursor | null;
    recordId: string | null;
    source?: TranscriptStamp;
    blockIndex?: number | null;
  };
  let activeSession = $state('');
  let currentLocation: Location | null = null;
  let previous = $state<Location[]>([]);
  let generation = 0;
  let bookmarks = $state<RecordBookmarkList | null>(null);
  let bookmarkLoading = $state(false);
  let bookmarkBusy = $state(false);
  let bookmarkError = $state<string | null>(null);
  let bookmarkGeneration = 0;
  const savedBookmarks = $derived(bookmarks?.bookmarks.filter(row => row.bookmarked) ?? []);
  let lookupGeneration = 0;
  let lookupBusy = $state(false);
  let lookupMessage = $state<string | null>(null);
  const unavailable = $derived(page && !['available', 'partial'].includes(page.availability));

  function cancelLookup(): void {
    lookupGeneration++;
    lookupBusy = false;
    lookupMessage = null;
  }

  async function read(location: Location, remember: boolean | Location = false): Promise<void> {
    const { session, cursor, recordId: target, source, blockIndex: targetBlock } = location;
    const request = ++generation;
    cancelLookup();
    loading = true; error = null;
    try {
      const result = await getTranscriptPage({
        session_id: session, cursor, record_id: target, max_records: 25, max_bytes: 131_072,
        ...(source ? { expected_source: source } : {}),
      });
      if (request !== generation) return;
      if (remember && currentLocation) {
        previous = [...previous.slice(-99), remember === true ? currentLocation : remember];
      }
      currentLocation = location;
      if (session !== activeSession) {
        activeSession = session;
        selected = null;
        anchor = target ?? '';
      }
      page = result;
      if (target) { selected = target; expanded = new Set([target]); }
      else { expanded = new Set([...expanded].filter(id => result.records.some(record => record.id === id))); }
      await tick();
      if (request === generation && target) focusRecord(target, targetBlock);
      else if (request === generation && typeof remember === 'object') dialog.querySelector<HTMLElement>('h2')?.focus();
    } catch { if (request === generation) { error = 'The transcript could not be read. Retry or reopen it.'; page = null; } }
    finally { if (request === generation) loading = false; }
  }

  function focusRecord(id: string, index?: number | null): void {
    const recordId = 'transcript-' + id;
    const blockId = index != null ? recordId + '-block-' + index : null;
    const elements = Array.from(dialog.querySelectorAll<HTMLElement>('[tabindex="-1"]'));
    (elements.find(element => element.id === blockId) ?? elements.find(element => element.id === recordId))?.focus();
  }
  onMount(() => { if (!embedded) (dialog as HTMLDialogElement).showModal(); return () => { generation++; bookmarkGeneration++; lookupGeneration++; }; });
  $effect(() => {
    const key = activeSession;
    if (!key) return;
    const epoch = organizationStore.epoch;
    void epoch;
    bookmarks = null; bookmarkBusy = false;
    void loadBookmarks(key);
    return () => { bookmarkGeneration++; };
  });

  async function loadBookmarks(key = activeSession): Promise<void> {
    const request = ++bookmarkGeneration;
    bookmarkLoading = true; bookmarkError = null;
    try {
      const result = await getRecordBookmarks(key);
      if (request === bookmarkGeneration) bookmarks = result;
    } catch { if (request === bookmarkGeneration) bookmarkError = 'Private bookmarks are unavailable. Reload bookmarks after history is ready.'; }
    finally { if (request === bookmarkGeneration) bookmarkLoading = false; }
  }
  async function setBookmark(id: string, bookmarked: boolean): Promise<void> {
    if (embedded || !bookmarks || bookmarkBusy || bookmarkLoading) return;
    const request = bookmarkGeneration;
    const epoch = organizationStore.epoch;
    const existing = bookmarks.bookmarks.find(row => row.identity.anchor === id);
    const edit: RecordBookmark = { identity: { ...bookmarks.identity, anchor: id }, revision: existing?.revision ?? 0, bookmarked };
    bookmarkBusy = true; bookmarkError = null;
    try {
      const result = await editRecordBookmark(edit);
      if (request === bookmarkGeneration && epoch === organizationStore.epoch && bookmarks) {
        bookmarks = { ...bookmarks, bookmarks: [...bookmarks.bookmarks.filter(row => row.identity.anchor !== id), result] };
      }
    } catch (cause) { if (request === bookmarkGeneration && epoch === organizationStore.epoch) bookmarkError = String(cause); }
    finally { if (request === bookmarkGeneration) bookmarkBusy = false; }
  }
  $effect(() => {
    const key = sessionId;
    const target = recordId;
    const targetBlock = blockIndex;
    activeSession = key;
    page = null; anchor = target ?? '';
    previous = []; currentLocation = null; expanded = new Set(); selected = target;
    // The read begins independently of state it will change.
    void read({ session: key, cursor: null, recordId: target, blockIndex: targetBlock });
    return () => { generation++; lookupGeneration++; };
  });
  async function jump(id: string): Promise<void> {
    if (!id.trim() || loading) return;
    anchor = id.trim();
    await read({ session: activeSession, cursor: null, recordId: anchor }, true);
  }
  function toggle(id: string): void {
    selected = id;
    const next = new Set(expanded);
    if (next.has(id)) next.delete(id); else next.add(id);
    expanded = next;
  }
  function back(): void {
    const destination = previous.at(-1);
    if (!destination) return;
    previous = previous.slice(0, -1);
    void read(destination);
  }

  const lookupErrors = {
    ambiguous: 'This source contains ambiguous matches.',
    incomplete: 'The lookup could not cover the entire transcript. The match remains unverified.',
    source_changed: 'The transcript changed. Reload the source before trying again.',
    unavailable: 'The source is unavailable for lookup.',
    unidentified: 'This spawn record has no verified child thread ID.',
    pending: 'Session discovery is still running. Try again after it finishes.',
    missing: 'The recorded child session could not be located.',
  } as const;

  async function followTool(id: string, index: number, callId: string, isCall: boolean): Promise<void> {
    const source = page?.source;
    if (!source || loading || lookupBusy) return;
    const request = ++lookupGeneration;
    const session = activeSession;
    lookupBusy = true; lookupMessage = null;
    let call: TranscriptToolAnchor | undefined;
    let result: TranscriptToolAnchor | undefined;
    let offset = 0;
    try {
      while (true) {
        const batch = await findTranscriptTool({ session_id: session, source, call_id: callId, offset });
        if (request !== lookupGeneration) return;
        if (batch.status !== 'scanned') { lookupMessage = lookupErrors[batch.status]; return; }
        if ((call && batch.calls.length) || (result && batch.results.length)) {
          lookupMessage = lookupErrors.ambiguous;
          return;
        }
        call ??= batch.calls[0];
        result ??= batch.results[0];
        if (batch.next_offset === null) break;
        offset = batch.next_offset;
      }
      const origin = isCall ? call : result;
      const destination = isCall ? result : call;
      if (origin?.record_id !== id || origin.block_index !== index) {
        lookupMessage = lookupErrors.source_changed;
      } else if (!destination) {
        lookupMessage = isCall ? 'No tool result is recorded for this call.' : 'No tool call is recorded for this result.';
      } else {
        anchor = destination.record_id;
        await read({ session, cursor: null, recordId: destination.record_id, source, blockIndex: destination.block_index }, true);
      }
    } catch { if (request === lookupGeneration) lookupMessage = lookupErrors.unavailable; }
    finally { if (request === lookupGeneration) lookupBusy = false; }
  }

  async function followChild(id: string): Promise<void> {
    const source = page?.source;
    if (!source || loading || lookupBusy) return;
    const request = ++lookupGeneration;
    lookupBusy = true; lookupMessage = null;
    try {
      const child = await findTranscriptChild({ session_id: activeSession, source, record_id: id });
      if (request !== lookupGeneration) return;
      if (child.status === 'found') {
        await read(
          { session: child.session_id, cursor: null, recordId: null, source: child.source },
          { session: activeSession, cursor: null, recordId: id, source },
        );
      } else {
        lookupMessage = lookupErrors[child.status];
      }
    } catch { if (request === lookupGeneration) lookupMessage = lookupErrors.unavailable; }
    finally { if (request === lookupGeneration) lookupBusy = false; }
  }

  function title(record: TranscriptRecord): string {
    return record.presentation?.role ?? record.kind ?? 'Source record';
  }
  function issueLabel(value: string): string { return value.replaceAll('_', ' '); }
</script>

<svelte:element this={embedded ? 'section' : 'dialog'} role={embedded ? 'group' : 'dialog'} class="inspector-surface" class:embedded bind:this={dialog} onclose={onclose} onkeydown={(event: KeyboardEvent) => { if (event.key === 'Escape') { event.stopPropagation(); if (embedded) { event.preventDefault(); onclose(); } } }} aria-labelledby={`transcript-heading-${sessionId}`}>
  <div class="inspector">
    <header>
      <div><h2 tabindex="-1" id={`transcript-heading-${sessionId}`}>Transcript inspector{#if sessionTitle} · {sessionTitle}{/if}</h2><p>Source order · loaded only while this inspector is open</p>{#if activeSession !== sessionId}<p>Spawned agent transcript</p>{/if}</div>
      <button type="button" onclick={() => embedded ? onclose() : (dialog as HTMLDialogElement).close()}>Close inspector</button>
    </header>
    <form onsubmit={(event) => { event.preventDefault(); void jump(anchor); }}>
      <label>Record anchor <input bind:value={anchor} placeholder="Paste a record anchor" maxlength="1024" /></label>
      <button type="submit" disabled={loading || !anchor.trim()}>Jump to record</button>
    </form>
    <div class="toolbar">
      <button type="button" disabled={loading || previous.length === 0} onclick={back}>{previous.length && previous.at(-1)?.session !== activeSession ? 'Return to parent transcript' : 'Previous page'}</button>
      <button type="button" disabled={loading || !page?.next_cursor} onclick={() => page?.next_cursor && read({ session: activeSession, cursor: page.next_cursor, recordId: null }, true)}>Next page</button>
      <button type="button" disabled={loading} onclick={() => { previous = previous.filter(location => location.session !== activeSession); void read({ session: activeSession, cursor: null, recordId: null }); }}>Reload from start</button>
      {#if selected && !page?.records.some(record => record.id === selected)}<button type="button" disabled={loading} onclick={() => selected && jump(selected)}>Return to selected record</button>{/if}
    </div>
    <details class="bookmarks" aria-label="Local record bookmarks">
      <summary>Record bookmarks ({bookmarkLoading ? 'loading' : bookmarks ? savedBookmarks.length : 'unavailable'})</summary>
      <p>Private and local. Bookmarks retain anchors only. Missing or changed sources stay unavailable; confirmed history purge removes their bookmarks.</p>
      {#if bookmarks?.recovery_backup_unrestored}<p role="status">Earlier bookmarks remain in the preserved database backup and were not restored.</p>{/if}
      {#if bookmarkLoading}<p role="status">Loading bookmarks…</p>{/if}
      {#if bookmarkBusy}<p role="status">Saving bookmark…</p>{/if}
      {#if bookmarkError}<p role="alert">{bookmarkError}</p>{/if}
      <button type="button" disabled={bookmarkLoading || bookmarkBusy} onclick={() => void loadBookmarks()}>Reload bookmarks</button>
      {#if bookmarks && savedBookmarks.length === 0}<p>No bookmarked records.</p>{/if}
      <ul>
        {#each savedBookmarks as bookmark, index (bookmark.identity.anchor)}
          <li>
            <button type="button" disabled={loading} onclick={() => jump(bookmark.identity.anchor)}>Open bookmarked record {index + 1}</button>
            {#if !embedded}<button type="button" disabled={bookmarkBusy || bookmarkLoading} onclick={() => void setBookmark(bookmark.identity.anchor, false)}>Remove bookmark {index + 1}</button>{/if}
            <code>{bookmark.identity.anchor}</code>
          </li>
        {/each}
      </ul>
    </details>
    {#if lookupBusy}<div class="toolbar" role="status">Checking transcript links… <button type="button" onclick={cancelLookup}>Cancel lookup</button></div>{/if}
    {#if lookupMessage}<div class="toolbar" role="status">{lookupMessage}</div>{/if}
    <div class="records" aria-busy={loading}>
      {#if loading}<p role="status">Loading transcript page…</p>{/if}
      {#if error}<p role="alert">{error}</p>{/if}
      {#if unavailable}<p role="status">Transcript {issueLabel(page!.availability)}. Retained usage totals do not guarantee the source content is still available.</p>{/if}
      {#if page?.issues.length}<p role="status">Source limitations: {page.issues.map(issueLabel).join('; ')}. No missing content is reconstructed.</p>{/if}
      {#if page?.availability === 'partial'}<p role="status">This transcript view is partial. Earlier or omitted records may not be shown; inspect the source limitations and marked records.</p>{/if}
      {#if page && !loading && !unavailable && page.records.length === 0}<p>No records in this page.</p>{/if}
      {#each page?.records ?? [] as record (record.id)}
        <article id={`transcript-${record.id}`} tabindex="-1" class:selected={selected === record.id}>
          <div class="record-heading">
            <div class="record-actions">
              <button type="button" aria-expanded={expanded.has(record.id)} onclick={() => toggle(record.id)}>{expanded.has(record.id) ? 'Collapse' : 'Expand'} {title(record)}</button>
              <button type="button" onclick={() => { selected = record.id; anchor = record.id; }}>Select anchor</button>
              {#if !embedded}<button type="button" disabled={!bookmarks || bookmarkLoading || bookmarkBusy || loading || !record.raw_json} onclick={() => void setBookmark(record.id, !savedBookmarks.some(row => row.identity.anchor === record.id))}>{savedBookmarks.some(row => row.identity.anchor === record.id) ? 'Remove record bookmark' : 'Bookmark record'}</button>{/if}
              <code class="anchor-code">{record.id}</code>
            </div>
            <span>{record.presentation?.timestamp ? formatShortDateTime(record.presentation.timestamp) : 'Timestamp not recorded'}</span>
          </div>
          {#if record.issue}<p role="status">{issueLabel(record.issue)} · payload unavailable</p>{/if}
          {#if expanded.has(record.id)}
            {#each record.presentation?.blocks ?? [] as block, index (index)}
              <section class="block" id={`transcript-${record.id}-block-${index}`} tabindex="-1">
                <h3>{issueLabel(block.kind)}{block.name ? ` · ${block.name}` : ''}</h3>
                {#if block.call_id}
                  <p>Call ID <code>{block.call_id}</code>
                    {#if ['tool_call', 'tool_result', 'tool_error'].includes(block.kind)}
                      <button type="button" disabled={loading || lookupBusy || !page?.source} onclick={() => followTool(record.id, index, block.call_id!, block.kind === 'tool_call')}>Find tool {block.kind === 'tool_call' ? 'result' : 'call'}</button>
                    {/if}
                  </p>
                {/if}
                {#if block.kind === 'agent_spawn'}
                  <button type="button" disabled={loading || lookupBusy || !page?.source} onclick={() => followChild(record.id)}>Open spawned agent transcript</button>
                {/if}
                {#if block.edit}
                  <p>Recorded replacement{block.edit.path ? ` · ${block.edit.path}` : ''}</p>
                  <div class="replacement"><div><h4>Before</h4><pre>{block.edit.before}</pre></div><div><h4>After</h4><pre>{block.edit.after}</pre></div></div>
                {:else if block.kind !== 'agent_spawn'}<pre>{block.text || 'No presentation text. Inspect the raw source record for recorded fields.'}</pre>{/if}
              </section>
            {/each}
            <details><summary>Raw source record</summary><pre>{record.raw_json ?? 'Raw payload unavailable'}</pre></details>
          {/if}
        </article>
      {/each}
      {#if page?.source_complete}<p>Reached the current source end. Earlier pages may contain marked omissions.</p>
      {:else if page?.next_cursor}<p>More source records are available.</p>{/if}
    </div>
  </div>
</svelte:element>

<style>
  .inspector-surface:not(.embedded) { width: min(960px, calc(100vw - 24px)); height: min(820px, calc(100vh - 24px)); max-width: none; max-height: none; margin: auto; padding: 0; border: 1px solid var(--border); border-radius: 10px; background: var(--panel); color: var(--text); }
  .inspector-surface::backdrop { background: #0008; }
  .embedded { height: 560px; min-width: 0; border: 1px solid var(--border); border-radius: 6px; }
  .inspector { display: flex; flex-direction: column; height: 100%; min-width: 0; font-size: 12px; }
  header, form, .toolbar { display: flex; align-items: center; flex-wrap: wrap; gap: 8px; padding: 10px 14px; border-bottom: 1px solid var(--border); }
  header { justify-content: space-between; }
  h2 { font-weight: 600; font-size: 16px; } h3, h4 { font-weight: 600; }
  p { margin: 5px 0; } header p, .record-heading span { color: var(--muted); font-size: 11px; }
  label { display: flex; align-items: center; gap: 8px; flex: 1; min-width: 180px; }
  input { min-width: 0; flex: 1; padding: 5px; border: 1px solid var(--border); border-radius: 4px; }
  button { color: var(--accent-action, var(--accent-cost)); border: 1px solid var(--border); background: var(--card); border-radius: 4px; padding: 3px 8px; font-weight: 500; } button:disabled { color: var(--faint); background: var(--bg); opacity: .7; cursor: not-allowed; }
  .record-actions { display: flex; align-items: center; flex-wrap: wrap; gap: 6px; min-width: 0; }
  .anchor-code { font-size: 10px; color: var(--muted); }
  button:focus-visible, input:focus-visible, article:focus-visible, .block:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .records { overflow: auto; padding: 12px; min-height: 0; }
  .bookmarks { flex-shrink: 0; padding: 8px 14px; border-bottom: 1px solid var(--border); max-height: 220px; overflow: auto; }
  .bookmarks li { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; margin-top: 6px; }
  .bookmarks code { min-width: 0; font-size: 10px; }
  article { padding: 10px; border: 1px solid var(--border); border-radius: 6px; margin-bottom: 8px; background: var(--card); }
  article.selected { border-color: var(--accent); }
  .record-heading { display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap; gap: 8px; }
  code { overflow-wrap: anywhere; }
  .block { border-top: 1px solid var(--border); margin-top: 8px; padding-top: 8px; }
  pre { white-space: pre-wrap; overflow-wrap: anywhere; font-family: var(--font-mono); margin-top: 6px; padding: 8px; background: var(--panel); max-height: 400px; overflow: auto; }
  .replacement { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 8px; } summary { cursor: pointer; margin-top: 8px; }
  @media (max-width: 600px) { .replacement { grid-template-columns: minmax(0, 1fr); } }
</style>
