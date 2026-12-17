<script lang="ts">
  import { onDestroy } from 'svelte';
  import { discoverBackupSessions } from '../lib/ipc';
  import type { BackupDiscovery, BackupDiscoveryProgress, BackupRoot, BackupRootKind } from '../lib/types';

  let { watchedRoots, onadd, disabled = false }: {
    watchedRoots: Record<BackupRootKind, string[]>;
    onadd: (root: BackupRoot) => void;
    disabled?: boolean;
  } = $props();

  function normalizeRootPath(path: string): string {
    const slashed = path.replaceAll('\\', '/').replace(/\/+$/, '');
    return /^[a-zA-Z]:/.test(slashed) ? slashed.toLowerCase() : slashed;
  }

  function isWatched(root: BackupRoot): boolean {
    const target = normalizeRootPath(root.path);
    return watchedRoots[root.kind].some((existing) => normalizeRootPath(existing) === target);
  }

  const labels: Record<BackupRootKind, string> = {
    codex_sessions: 'Codex sessions',
    codex_archive: 'Codex archived sessions',
    claude_code: 'Claude Code',
    gemini_cli: 'Gemini CLI',
    antigravity: 'Antigravity',
  };

  let searching = $state(false);
  let stopping = $state(false);
  let progress = $state<BackupDiscoveryProgress | null>(null);
  let result = $state<BackupDiscovery | null>(null);
  let error = $state<string | null>(null);
  let request: ReturnType<typeof discoverBackupSessions> | null = null;

  onDestroy(() => { void request?.cancel().catch(() => {}); });

  async function chooseFolder() {
    searching = true;
    progress = null;
    error = null;
    let acceptProgress = true;
    try {
      request = discoverBackupSessions((status) => {
        if (acceptProgress) progress = status;
      });
      const found = await request.result;
      if (found) result = found;
    } catch (cause) {
      result = null;
      error = String(cause);
    } finally {
      acceptProgress = false;
      request = null;
      searching = false;
      stopping = false;
    }
  }

  async function cancelSearch() {
    const search = request;
    if (!search || stopping) return;
    stopping = true;
    try {
      await search.cancel();
    } catch (cause) {
      if (request === search) {
        error = String(cause);
        stopping = false;
      }
    }
  }
</script>

<details class="mb-3 rounded-lg border border-edge bg-card px-4 py-2 text-xs">
  <summary class="cursor-pointer font-medium text-ink">Find backed-up sessions</summary>
  <p class="my-2 text-ink-muted">
    Choose a folder or a whole drive to find standard session folders for Codex, Claude Code,
    Gemini CLI, and Antigravity. Add the folders you want, then save changes.
  </p>
  <button
    type="button"
    onclick={chooseFolder}
    disabled={searching}
    class="rounded-sm border border-edge bg-app px-2 py-1 text-ink hover:bg-(--row-hover) disabled:opacity-40"
  >Choose folder or drive</button>
  {#if searching && progress}
    <div class="mt-2 flex flex-wrap items-center gap-2">
      <p class="text-ink-muted" role="status">
        {progress.entries_checked.toLocaleString()} items checked.
        {progress.roots_found.toLocaleString()} session {progress.roots_found === 1 ? 'folder' : 'folders'} found.
      </p>
      <button
        type="button"
        onclick={cancelSearch}
        disabled={stopping}
        class="rounded-sm border border-edge bg-app px-2 py-1 text-ink hover:bg-(--row-hover) disabled:opacity-40"
      >{stopping ? 'Stopping search…' : 'Stop search'}</button>
    </div>
  {:else if searching}
    <p class="mt-2 text-ink-muted" role="status">Waiting for folder selection.</p>
  {/if}
  {#if error}
    <p class="mt-2 text-neg" role="alert">{error}</p>
  {/if}
  {#if result && !searching}
    {#if result.cancelled}
      <p class="mt-2 text-ink-muted" role="status">Search stopped. You can add any folders found so far.</p>
    {/if}
    {#if result.incomplete}
      <p class="mt-2 text-ink-muted" role="status">Search was partial. Some locations could not be read.</p>
    {/if}
    {#if result.roots.length === 0}
      <p class="mt-2 text-ink-muted" role="status">
        {result.cancelled ? 'No session folders found so far.' : 'No standard session folders found.'}
        If your session folder was renamed, add its path to the
        corresponding watched roots list.
      </p>
    {:else}
      <ul class="mt-2 divide-y divide-edge">
        {#each result.roots as root (root.path)}
          {@const added = isWatched(root)}
          <li class="flex items-center justify-between gap-2 py-2">
            <div class="min-w-0">
              <p class="font-medium text-ink">{labels[root.kind]}</p>
              <p class="break-all font-mono text-ink-muted">{root.path}</p>
            </div>
            <button
              type="button"
              disabled={disabled || added}
              onclick={() => onadd(root)}
              aria-label={added ? undefined : `Add ${root.path}`}
              class="shrink-0 rounded-sm border border-edge bg-app px-2 py-1 text-ink hover:bg-(--row-hover) disabled:opacity-50"
            >{added ? 'In watched roots' : 'Add'}</button>
          </li>
        {/each}
      </ul>
    {/if}
  {/if}
</details>
