<script lang="ts">
  import AttentionSettings from './AttentionSettings.svelte';
  import AmbientSettings from './AmbientSettings.svelte';
  import BackupSessionDiscovery from './BackupSessionDiscovery.svelte';
  import { config } from '../lib/stores/config';
  import { defenderActionStore } from '../lib/stores/defender.svelte';
  import { rates } from '../lib/stores/rates';
  import { updaterStore } from '../lib/stores/updater.svelte';
  import FxSettings from './FxSettings.svelte';
  import { FX_CURRENCIES } from '../lib/currency';
  import { themeStore, type ThemePreference } from '../lib/stores/theme.svelte';
  import { setConfig, setRates, getBundledRates, exportPerformanceData, getPerformanceStatus, getTurnReceiptStatus, repairTurnReceiptIntegrations, rebuildHistory, cancelHistoryRebuild, getHistoryRebuildStatus, onHistoryRebuildProgress } from '../lib/ipc';
  import ProjectManagement from './ProjectManagement.svelte';
  import HistoryManagement from './HistoryManagement.svelte';
  import IntegrationCenter from './IntegrationCenter.svelte';
  import ProviderStatus from './ProviderStatus.svelte';
  import WidgetSettings from './WidgetSettings.svelte';

  /**
   * Matches `provider::gemini_cli_provider_id()`. Gemini CLI's roots live in
   * the authoritative `providers` map with no flat mirror on `Config`, so
   * this is the only key that reaches them (issue #40).
   */
  const GEMINI_CLI_PROVIDER_ID = 'gemini_cli';

  import DiagnosticsPanel from './DiagnosticsPanel.svelte';
  import { getVersion } from '@tauri-apps/api/app';
  import { isTauri } from '@tauri-apps/api/core';
  import { formatBytes, formatShortDate, safeHttpsUrl } from '../lib/format';
  import { openUrl } from '@tauri-apps/plugin-opener';
  import { onMount, tick, untrack } from 'svelte';
  import type { RateCard, ModelRate, PerformanceStatus, InstructionRoot, HarnessIntegrationStatus, TurnReceiptIntegrationStatus, PricingCatalog, HistoryRebuildStatus, BackupRoot } from '../lib/types';
  import { configurePerformanceTracking } from '../lib/performance';
  import { defenderReceiptStatus, isWindowsDefenderSurface } from '../lib/defenderStatus';

  const RELEASE_NOTES_URL = 'https://github.com/ekalb81/agent-odometer/releases';

  type SettingsSection = 'general' | 'integrations' | 'pricing' | 'projects' | 'alerts' | 'diagnostics';
  const sections: { id: SettingsSection; label: string }[] = [{ id: 'general', label: 'General & sources' }, { id: 'projects', label: 'Projects & history' }, { id: 'pricing', label: 'Pricing' }, { id: 'integrations', label: 'Integrations' }, { id: 'alerts', label: 'Alerts & widget' }, { id: 'diagnostics', label: 'Diagnostics' }];
  interface Props { active?: boolean; request?: { section: SettingsSection; target?: string; revision: number }; onopeninstructions?: () => void; onAmbientEvidence?: (route: import("../lib/types").AmbientRoute) => void; }
  let { active = true, request, onopeninstructions = () => {}, onAmbientEvidence }: Props = $props();
  let selectedSection = $state<SettingsSection>('general');
  let visited = $state<SettingsSection[]>(['general']);
  async function selectSection(section: SettingsSection, target?: string) {
    selectedSection = section;
    if (!visited.includes(section)) visited = [...visited, section];
    await tick();
    if (!active || selectedSection !== section) return;
    const element = document.querySelector(target ?? `#settings-${section}`);
    if (element instanceof HTMLElement) { element.tabIndex = -1; element.focus({ preventScroll: true }); element.scrollIntoView?.({ block: 'start' }); }
  }
  $effect(() => { const next = request; if (next) void untrack(() => selectSection(next.section, next.target)); });
  $effect(() => {
    if (!active) return;
    if (selectedSection === 'diagnostics') void untrack(refreshPerformanceStatus);
    if (selectedSection === 'integrations') void untrack(refreshTurnReceiptStatus);
  });

  let appVersion = $state('');
  let releaseNotesError = $state<string | null>(null);
  onMount(() => {
    void getVersion().then((v) => (appVersion = v)).catch(() => {});
  });

  async function handleReleaseNotes() {
    releaseNotesError = null;
    try {
      if (isTauri()) {
        await openUrl(RELEASE_NOTES_URL);
      } else {
        window.open(RELEASE_NOTES_URL, '_blank', 'noopener,noreferrer');
      }
    } catch (error) {
      releaseNotesError = String(error);
    }
  }

  const themeOptions: { value: ThemePreference; label: string }[] = [
    { value: 'system', label: 'System' },
    { value: 'dark', label: 'Dark' },
    { value: 'light', label: 'Light' },
  ];

  // ---------------------------------------------------------------------------
  // Editable watched roots — local copies diverge from the store until saved.
  // ---------------------------------------------------------------------------

  let editedSessionRoots = $state<string[]>([]);
  let editedArchiveRoots = $state<string[]>([]);
  let editedClaudeRoots = $state<string[]>([]);
  // Gemini CLI has no legacy flat mirror on `Config` — the `providers` map
  // has been authoritative for it from the start (config_version 1), so
  // this reads and writes that map directly rather than a top-level field
  // (issue #40).
  let editedGeminiRoots = $state<string[]>([]);
  let editedAntigravityRoots = $state<string[]>([]);
  let editedIndexPath = $state('');
  let newSessionRoot = $state('');
  let newArchiveRoot = $state('');
  let newClaudeRoot = $state('');
  let newGeminiRoot = $state('');
  let newAntigravityRoot = $state('');

  let rootsDirty = $state(false);
  let rootsSaving = $state(false);
  let rootsSavedAt = $state<string | null>(null);
  let rootsSaveError = $state<string | null>(null);

  // Sync editable roots from the config store whenever config changes, but
  // only when there are no pending edits (don't clobber user's in-progress work).
  $effect(() => {
    const c = $config;
    if (!rootsDirty) {
      editedSessionRoots = [...c.session_roots];
      editedArchiveRoots = [...c.archive_roots];
      editedClaudeRoots = [...(c.claude_session_roots ?? [])];
      editedGeminiRoots = [...(c.providers?.[GEMINI_CLI_PROVIDER_ID]?.live_roots ?? [])];
      editedAntigravityRoots = [...(c.providers?.antigravity?.live_roots ?? [])];
      editedIndexPath = c.session_index_path ?? '';
    }
  });

  const hasDuplicateRoots = $derived(
    new Set(editedSessionRoots).size !== editedSessionRoots.length ||
    new Set(editedArchiveRoots).size !== editedArchiveRoots.length ||
    new Set(editedClaudeRoots).size !== editedClaudeRoots.length ||
    new Set(editedGeminiRoots).size !== editedGeminiRoots.length ||
    new Set(editedAntigravityRoots).size !== editedAntigravityRoots.length,
  );

  function markRootsDirty() {
    rootsDirty = true;
    rootsSavedAt = null;
    rootsSaveError = null;
  }

  function addSessionRoot() {
    const v = newSessionRoot.trim();
    if (!v) return;
    editedSessionRoots = [...editedSessionRoots, v];
    newSessionRoot = '';
    markRootsDirty();
  }

  function removeSessionRoot(i: number) {
    editedSessionRoots = editedSessionRoots.filter((_, idx) => idx !== i);
    markRootsDirty();
  }

  function addArchiveRoot() {
    const v = newArchiveRoot.trim();
    if (!v) return;
    editedArchiveRoots = [...editedArchiveRoots, v];
    newArchiveRoot = '';
    markRootsDirty();
  }

  function removeArchiveRoot(i: number) {
    editedArchiveRoots = editedArchiveRoots.filter((_, idx) => idx !== i);
    markRootsDirty();
  }

  function addClaudeRoot() {
    const v = newClaudeRoot.trim();
    if (!v) return;
    editedClaudeRoots = [...editedClaudeRoots, v];
    newClaudeRoot = '';
    markRootsDirty();
  }

  function removeClaudeRoot(i: number) {
    editedClaudeRoots = editedClaudeRoots.filter((_, idx) => idx !== i);
    markRootsDirty();
  }

  function addGeminiRoot() {
    const v = newGeminiRoot.trim();
    if (!v) return;
    editedGeminiRoots = [...editedGeminiRoots, v];
    newGeminiRoot = '';
    markRootsDirty();
  }

  function removeGeminiRoot(i: number) {
    editedGeminiRoots = editedGeminiRoots.filter((_, idx) => idx !== i);
    markRootsDirty();
  }

  function addAntigravityRoot() {
    const path = newAntigravityRoot.trim();
    if (!path) return;
    editedAntigravityRoots = [...editedAntigravityRoots, path];
    newAntigravityRoot = '';
    markRootsDirty();
  }

  function removeAntigravityRoot(index: number) {
    editedAntigravityRoots = editedAntigravityRoots.filter((_, i) => i !== index);
    markRootsDirty();
  }

  function resetRoots() {
    rootsDirty = false;
    rootsSavedAt = null;
    rootsSaveError = null;
    // Let the $effect above re-sync from the store.
  }

  const backupWatchedRoots = $derived({
    codex_sessions: editedSessionRoots,
    codex_archive: editedArchiveRoots,
    claude_code: editedClaudeRoots,
    gemini_cli: editedGeminiRoots,
    antigravity: editedAntigravityRoots,
  });

  function addBackupRoot({ kind, path }: BackupRoot) {
    if (rootsSaving || backupWatchedRoots[kind].includes(path)) return;
    switch (kind) {
      case 'codex_sessions':
        editedSessionRoots = [...editedSessionRoots, path];
        break;
      case 'codex_archive':
        editedArchiveRoots = [...editedArchiveRoots, path];
        break;
      case 'claude_code':
        editedClaudeRoots = [...editedClaudeRoots, path];
        break;
      case 'gemini_cli':
        editedGeminiRoots = [...editedGeminiRoots, path];
        break;
      case 'antigravity':
        editedAntigravityRoots = [...editedAntigravityRoots, path];
        break;
    }
    markRootsDirty();
  }

  // ---------------------------------------------------------------------------
  // Performance: Windows Defender exclusions (Windows only).
  // ---------------------------------------------------------------------------
  const isWindows = isWindowsDefenderSurface();
  const defenderStatus = $derived(defenderReceiptStatus($config));
  const defenderReceipt = $derived($config.defender_exclusion_receipt);
  const defenderVerifiedAt = $derived.by(() => {
    if (!defenderReceipt) return null;
    const parsed = new Date(defenderReceipt.verified_at);
    return Number.isNaN(parsed.getTime()) ? 'an unknown time' : parsed.toLocaleString();
  });
  const defenderConfiguredCount = $derived(defenderReceipt?.configured_roots.length ?? 0);
  const defenderVerifiedCount = $derived(defenderReceipt?.verified_roots.length ?? 0);
  const defenderUnverifiedCount = $derived(
    Math.max(0, defenderConfiguredCount - defenderVerifiedCount),
  );

  function handleDefenderExclusions() {
    void defenderActionStore.request('settings').catch(() => {});
  }

  async function saveRoots() {
    rootsSaving = true;
    rootsSaveError = null;
    try {
      await setConfig({
        ...$config,
        session_roots: editedSessionRoots,
        archive_roots: editedArchiveRoots,
        session_index_path: editedIndexPath.trim(),
        claude_session_roots: editedClaudeRoots,
        // Merged into the existing entry rather than replacing it, so a
        // Gemini `archive_roots` (or any field a later build adds) is not
        // dropped by an edit that only touched live roots.
        providers: {
          ...$config.providers,
          [GEMINI_CLI_PROVIDER_ID]: {
            ...($config.providers?.[GEMINI_CLI_PROVIDER_ID] ?? { live_roots: [], archive_roots: [] }),
            live_roots: editedGeminiRoots,
          },
          antigravity: {
            ...($config.providers?.antigravity ?? { archive_roots: [], session_index_path: null }),
            live_roots: editedAntigravityRoots,
          },
        },
      });
      rootsDirty = false;
      rootsSavedAt = new Date().toLocaleTimeString();
    } catch (e) {
      rootsSaveError = String(e);
    } finally {
      rootsSaving = false;
    }
  }

  // ---------------------------------------------------------------------------
  // Opt-in read-only instruction inventory.
  // ---------------------------------------------------------------------------
  let instructionsEnabled = $state(false);
  let instructionsTabVisible = $state(true);
  let editedInstructionRoots = $state<InstructionRoot[]>([]);
  let newInstructionRoot = $state('');
  let newInstructionRootRecursive = $state(true);
  let instructionsDirty = $state(false);
  let instructionsSaving = $state(false);
  let instructionsSavedAt = $state<string | null>(null);
  let instructionsError = $state<string | null>(null);

  $effect(() => {
    const current = $config;
    if (!instructionsDirty) {
      instructionsEnabled = current.instructions_enabled ?? false;
      instructionsTabVisible = current.instructions_tab_visible ?? true;
      editedInstructionRoots = (current.instruction_roots ?? []).map((root) => ({ ...root }));
    }
  });

  const hasDuplicateInstructionRoots = $derived((() => {
    const normalized = editedInstructionRoots.map((root) =>
      root.path.replaceAll('\\', '/').replace(/\/$/, '').toLocaleLowerCase(),
    );
    return new Set(normalized).size !== normalized.length;
  })());

  function markInstructionsDirty() {
    instructionsDirty = true;
    instructionsSavedAt = null;
    instructionsError = null;
  }

  function addInstructionRoot() {
    const path = newInstructionRoot.trim();
    if (!path) return;
    editedInstructionRoots = [
      ...editedInstructionRoots,
      { path, recursive: newInstructionRootRecursive },
    ];
    newInstructionRoot = '';
    markInstructionsDirty();
  }

  function removeInstructionRoot(index: number) {
    editedInstructionRoots = editedInstructionRoots.filter((_, candidate) => candidate !== index);
    markInstructionsDirty();
  }

  function setInstructionRootRecursive(index: number, recursive: boolean) {
    editedInstructionRoots = editedInstructionRoots.map((root, candidate) =>
      candidate === index ? { ...root, recursive } : root,
    );
    markInstructionsDirty();
  }

  async function saveInstructionSettings() {
    if (hasDuplicateInstructionRoots) {
      instructionsError = 'Remove duplicate instruction roots before saving.';
      return;
    }
    instructionsSaving = true;
    instructionsError = null;
    try {
      const beforeConfig = $config;
      const updated = {
        ...beforeConfig,
        instructions_enabled: instructionsEnabled,
        instructions_tab_visible: instructionsTabVisible,
        instruction_roots: editedInstructionRoots,
      };
      await setConfig(updated);
      if ($config === beforeConfig) config.set(updated);
      instructionsDirty = false;
      instructionsSavedAt = new Date().toLocaleTimeString();
    } catch (reason) {
      instructionsError = String(reason);
    } finally {
      instructionsSaving = false;
    }
  }

  // Opt-in harness turn receipts.
  // ---------------------------------------------------------------------------
  let turnReceiptsEnabled = $state(false);
  let turnReceiptsCodex = $state(true);
  let turnReceiptsClaude = $state(true);
  let turnReceiptsGemini = $state(false);
  let turnReceiptsDirty = $state(false);
  let turnReceiptsSaving = $state(false);
  let turnReceiptsSavedAt = $state<string | null>(null);
  let turnReceiptsError = $state<string | null>(null);
  let turnReceiptStatus = $state<TurnReceiptIntegrationStatus | null>(null);

  $effect(() => {
    const current = $config;
    if (!turnReceiptsDirty) {
      turnReceiptsEnabled = current.turn_receipts_enabled ?? false;
      turnReceiptsCodex = current.turn_receipts_codex ?? true;
      turnReceiptsClaude = current.turn_receipts_claude ?? true;
      turnReceiptsGemini = current.turn_receipts_gemini ?? false;
    }
  });

  function markTurnReceiptsDirty() {
    turnReceiptsDirty = true;
    turnReceiptsSavedAt = null;
    turnReceiptsError = null;
  }

  async function refreshTurnReceiptStatus() {
    try {
      turnReceiptStatus = await getTurnReceiptStatus();
    } catch {
      turnReceiptStatus = null;
    }
  }

  async function saveTurnReceipts() {
    if (turnReceiptsEnabled && !turnReceiptsCodex && !turnReceiptsClaude && !turnReceiptsGemini) {
      turnReceiptsError = 'Select at least one harness, or turn the feature off.';
      return;
    }
    turnReceiptsSaving = true;
    turnReceiptsError = null;
    try {
      const updatedConfig = {
        ...$config,
        turn_receipts_enabled: turnReceiptsEnabled,
        turn_receipts_codex: turnReceiptsCodex,
        turn_receipts_claude: turnReceiptsClaude,
        turn_receipts_gemini: turnReceiptsGemini,
      };
      await setConfig(updatedConfig);
      config.set(updatedConfig);
      turnReceiptsDirty = false;
      turnReceiptsSavedAt = new Date().toLocaleTimeString();
      await refreshTurnReceiptStatus();
    } catch (error) {
      turnReceiptsError = String(error);
      await refreshTurnReceiptStatus();
    } finally {
      turnReceiptsSaving = false;
    }
  }

  async function repairTurnReceipts() {
    turnReceiptsSaving = true;
    turnReceiptsError = null;
    try {
      turnReceiptStatus = await repairTurnReceiptIntegrations();
    } catch (error) {
      turnReceiptsError = String(error);
      await refreshTurnReceiptStatus();
    } finally {
      turnReceiptsSaving = false;
    }
  }

  function formatHookRun(value: string | null): string {
    if (!value) return 'No receipt observed yet';
    const date = new Date(value);
    return Number.isNaN(date.getTime()) ? value : `Last observed ${date.toLocaleString()}`;
  }

  const receiptAttentionCodes = new Set([
    'hook_cleanup_needed',
    'hooks_disabled',
    'hook_stale',
    'hook_missing',
    'hook_duplicate',
    'receipt_failed',
    'configuration_invalid',
  ]);

  function receiptNeedsAttention(value: HarnessIntegrationStatus): boolean {
    return receiptAttentionCodes.has(value.diagnostic_code);
  }

  function receiptStatusLabel(value: HarnessIntegrationStatus): string {
    if (value.receipt_observed) return 'Receipt observed';
    if (receiptNeedsAttention(value)) return 'Needs attention';
    if (value.configured) return 'Configured';
    return value.requested ? 'Not configured' : 'Off';
  }

  function receiptSourceLabel(source: string): string {
    switch (source) {
      case 'codex_inline_toml': return 'Inline Codex config.toml';
      case 'codex_hooks_json': return 'Codex hooks.json';
      case 'claude_settings_json': return 'Claude Code user settings.json';
      case 'gemini_settings_json': return 'Gemini CLI user settings.json';
      default: return 'Harness configuration';
    }
  }

  function receiptNextStep(value: HarnessIntegrationStatus, harness: string): string | null {
    const steps: string[] = [];
    if (value.trust_review_recommended) steps.push('Review and trust the command in /hooks.');
    if (value.restart_recommended) {
      steps.push(harness === 'claude'
        ? 'Start a fresh CLI or local Desktop Code task to load and verify it.'
        : harness === 'gemini' ? 'Start a fresh Gemini CLI session to load and verify it.'
        : 'Start a fresh Codex task to load and verify it.');
    }
    return steps.length > 0 ? steps.join(' ') : null;
  }

  // ---------------------------------------------------------------------------
  // Opt-in local performance measurements.
  // ---------------------------------------------------------------------------
  let performanceEnabled = $state(false);
  let performanceMaxMb = $state(64);
  let heapTrackingEnabled = $state(false);
  let performanceDirty = $state(false);
  let performanceSaving = $state(false);
  let performanceSavedAt = $state<string | null>(null);
  let performanceError = $state<string | null>(null);
  let performanceStatus = $state<PerformanceStatus | null>(null);
  let performanceExporting = $state(false);

  $effect(() => {
    const current = $config;
    if (!performanceDirty) {
      performanceEnabled = current.performance_tracking_enabled ?? false;
      performanceMaxMb = current.performance_log_max_mb ?? 64;
      heapTrackingEnabled = current.memory_heap_tracking_enabled ?? false;
    }
  });

  function markPerformanceDirty() {
    performanceDirty = true;
    performanceSavedAt = null;
    performanceError = null;
  }

  async function refreshPerformanceStatus() {
    try {
      performanceStatus = await getPerformanceStatus();
    } catch {
      performanceStatus = null;
    }
  }

  async function savePerformanceSettings() {
    const maxMb = Math.round(Number(performanceMaxMb));
    if (!Number.isFinite(maxMb) || maxMb < 1 || maxMb > 1024) {
      performanceError = 'Log size must be between 1 and 1024 MiB.';
      return;
    }
    performanceSaving = true;
    performanceError = null;
    try {
      const updatedConfig = {
        ...$config,
        performance_tracking_enabled: performanceEnabled,
        performance_log_max_mb: maxMb,
        memory_heap_tracking_enabled: heapTrackingEnabled,
      };
      await setConfig(updatedConfig);
      config.set(updatedConfig);
      configurePerformanceTracking(performanceEnabled);
      performanceDirty = false;
      performanceSavedAt = new Date().toLocaleTimeString();
      await refreshPerformanceStatus();
    } catch (error) {
      performanceError = String(error);
    } finally {
      performanceSaving = false;
    }
  }

  async function exportPerformance(format: 'jsonl' | 'csv') {
    performanceExporting = true;
    performanceError = null;
    try {
      await exportPerformanceData(format);
      await refreshPerformanceStatus();
    } catch (error) {
      performanceError = String(error);
    } finally {
      performanceExporting = false;
    }
  }

  // ---------------------------------------------------------------------------
  // Issue #162: user-triggered history rebuild (re-parse every archived
  // session from its source transcript, then VACUUM and checkpoint — issue
  // #167). Confirmation happens
  // here, in the frontend, before rebuildHistory() is ever called — the
  // backend command does not confirm again. Progress is self-contained to
  // this component: navigating away and back re-syncs from
  // getHistoryRebuildStatus() on the next mount, the same "call once on
  // mount, then follow events" contract get_scan_status/get_history_status
  // already establish, rather than routing through a global store.
  // ---------------------------------------------------------------------------

  let rebuildStatus = $state<HistoryRebuildStatus>({
    phase: 'idle',
    done: 0,
    total: 0,
    elapsed_ms: null,
    error: null,
    sessions_reparsed: null,
    sessions_missing_transcript: null,
    sessions_failed: null,
    rate_limit_points_before: null,
    rate_limit_points_after: null,
    session_json_bytes_before: null,
    session_json_bytes_after: null,
    file_size_before: null,
    file_size_after: null,
  });
  let rebuildStarting = $state(false);
  let rebuildActionError = $state<string | null>(null);

  const rebuildInProgress = $derived(
    rebuildStatus.phase === 'running' || rebuildStatus.phase === 'vacuuming',
  );

  onMount(() => {
    let disposed = false;
    let rebuildEventSeen = false;
    let unlisten: (() => void) | undefined;
    void getHistoryRebuildStatus()
      .then((status) => { if (!disposed && !rebuildEventSeen) rebuildStatus = status; })
      .catch(() => {});
    void onHistoryRebuildProgress((status) => {
      rebuildEventSeen = true;
      rebuildStatus = status;
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    }).catch(() => {});
    return () => { disposed = true; unlisten?.(); };
  });

  async function confirmAndStartRebuild() {
    rebuildActionError = null;
    if (rebuildInProgress || rebuildStarting) return;
    const proceed = window.confirm(
      'Rebuild history? Every archived session is re-parsed from its original transcript, and ' +
      'the archive file is then compacted. This rewrites the whole archive and can take several ' +
      'minutes on a large history. It is safe to interrupt: anything already rewritten stays ' +
      'rewritten, and a session whose source transcript no longer exists on disk keeps its ' +
      'current stored copy rather than being touched.',
    );
    if (!proceed) return;
    rebuildStarting = true;
    try {
      await rebuildHistory();
    } catch (error) {
      rebuildActionError = String(error);
    } finally {
      rebuildStarting = false;
    }
  }

  async function requestCancelRebuild() {
    try {
      await cancelHistoryRebuild();
    } catch (error) {
      rebuildActionError = String(error);
    }
  }

  function formatCount(value: number | null): string {
    return value === null ? '—' : value.toLocaleString();
  }

  function formatBytesLarge(value: number | null): string {
    if (value === null) return '—';
    if (value < 1024) return `${value} B`;
    if (value < 1024 * 1024) return `${(value / 1024).toFixed(1)} KiB`;
    if (value < 1024 * 1024 * 1024) return `${(value / (1024 * 1024)).toFixed(1)} MiB`;
    return `${(value / (1024 * 1024 * 1024)).toFixed(2)} GiB`;
  }

  const rebuildPhaseLabel = $derived.by(() => {
    switch (rebuildStatus.phase) {
      case 'running':
        return rebuildStatus.total > 0
          ? `Rebuilding ${rebuildStatus.done.toLocaleString()}/${rebuildStatus.total.toLocaleString()} sessions…`
          : 'Rebuilding…';
      case 'vacuuming':
        return 'Reclaiming disk space…';
      case 'complete':
        return 'Rebuild complete.';
      case 'cancelled':
        return 'Rebuild cancelled — everything already rewritten stays rewritten.';
      case 'failed':
        return 'Rebuild failed.';
      default:
        return '';
    }
  });

  // ---------------------------------------------------------------------------
  // Local editable copy of the rate card, kept in sync with the store on mount.
  // ---------------------------------------------------------------------------

  // Each row in the editor includes the model name and editable token rates.
  interface RateRow {
    name: string;
    input: string;
    cached_input: string;
    cache_creation_input: string;
    cache_creation_1h_input: string;
    output: string;
    reasoning: string;
  }

  let rows = $state<RateRow[]>([]);
  let fallbackModel = $state('');
  let sourceUrl = $state('');
  let fetchedAt = $state<string | null>(null);
  let ratesVersion = $state(1);
  let ratesCurrency = $state('credits');
  let ratesUnit = $state('per_1m_tokens');
  // Per-harness maps are not editable here yet; carry them through saves.
  let ratesCurrencies = $state<Record<string, string>>({});
  let ratesFallbackModels = $state<Record<string, string>>({});
  // API USD rates for Codex models; not editable here yet, carried through.
  let ratesApiModels = $state<Record<string, ModelRate>>({});
  let ratesUnpricedModels = $state<string[]>([]);
  // Catalog rules have their own provenance and validation contract. The
  // editor does not modify them yet, so preserve the complete object verbatim.
  let pricingCatalog = $state<PricingCatalog>({ rate_periods: [], conditional_modifiers: [], notes: [] });
  // Alias table, free/local declarations, subscription plans, display
  // currency and refresh bookkeeping survive base-rate edits. FX editing is
  // separate from token rates and is saved in the same explicit transaction.
  let ratesModelAliases = $state<RateCard['model_aliases']>({});
  let ratesFloatingAliases = $state<RateCard['floating_model_aliases']>({});
  let rateProvenance = $state<NonNullable<RateCard['rate_provenance']>>({});
  let upgradeReview = $state<string[]>([]);
  let flatRateExpiresAt = $state<NonNullable<RateCard['flat_rate_expires_at']>>({});
  let ratesFreeLocalModels = $state<string[]>([]);
  let ratesSubscriptionPlans = $state<RateCard['subscription_plans']>({});
  let ratesDisplayCurrency = $state<RateCard['display_currency']>(null);
  let ratesRefresh = $state<RateCard['refresh']>({
    last_success_at: null,
    last_attempt_at: null,
    last_failure_reason: null,
    max_cache_age_secs: 604_800,
  });

  // New-model form.
  let newName = $state('');
  let newInput = $state('');
  let newCachedInput = $state('');
  let newCacheCreationInput = $state('');
  let newCacheCreation1hInput = $state('');
  let newOutput = $state('');
  let newReasoning = $state('');

  // UI state.
  let dirty = $state(false);
  let ratesConflict = $state(false);
  let loadedRates: RateCard | null = null;
  let pricingSearch = $state('');
  let pricingUnitFilter = $state<'all' | 'credits' | 'USD'>('all');
  function rowUnit(modelName: string): 'credits' | 'USD' {
    const lower = modelName.toLowerCase();
    if (lower.startsWith('claude') || lower.startsWith('gemini')) return 'USD';
    return 'credits';
  }
  function matchesPricingFilter(modelName: string): boolean {
    if (pricingUnitFilter !== 'all' && rowUnit(modelName) !== pricingUnitFilter) return false;
    const q = pricingSearch.trim().toLowerCase();
    return !q || modelName.toLowerCase().includes(q);
  }
  const FALLBACK_HARNESSES: { id: string; label: string; unit: string }[] = [
    { id: 'codex', label: 'Codex fallback', unit: 'credits' },
    { id: 'claude_code', label: 'Claude Code fallback', unit: 'USD' },
    { id: 'gemini_cli', label: 'Gemini CLI fallback', unit: 'USD' },
    { id: 'antigravity', label: 'Antigravity fallback', unit: 'USD' },
  ];
  const PROVIDER_PRICING_LINKS: { label: string; url: string }[] = [
    { label: 'OpenAI Codex', url: 'https://learn.chatgpt.com/docs/pricing?codex-pricing-plans=individual#token-rates' },
    { label: 'OpenAI API', url: 'https://developers.openai.com/api/docs/pricing' },
    { label: 'Anthropic Claude', url: 'https://platform.claude.com/docs/en/about-claude/pricing' },
    { label: 'Google Gemini', url: 'https://ai.google.dev/gemini-api/docs/pricing' },
  ];
  const pricingEvidenceModels = $derived([...new Set([...pricingCatalog.rate_periods, ...pricingCatalog.conditional_modifiers].map(rule => rule.model))].sort());
  let saving = $state(false);
  let savedAt = $state<string | null>(null);
  let saveError = $state<string | null>(null);
  let validationError = $state<string | null>(null);

  // Populate local state from the store whenever the rates store changes.
  $effect(() => {
    const r = $rates;
    if (!r) return;
    if (untrack(() => dirty) && r !== loadedRates) { ratesConflict = true; return; }
    loadedRates = r;
    ratesConflict = false;
    rows = Object.entries(r.models).map(([name, rate]) => ({
      name,
      input: String(rate.input),
      cached_input: String(rate.cached_input),
      cache_creation_input: rate.cache_creation_input === null || rate.cache_creation_input === undefined
        ? ''
        : String(rate.cache_creation_input),
      cache_creation_1h_input: rate.cache_creation_1h_input == null ? '' : String(rate.cache_creation_1h_input),
      output: String(rate.output),
      reasoning: String(rate.reasoning),
    }));
    fallbackModel = r.fallback_model;
    sourceUrl = r.source_url;
    fetchedAt = r.fetched_at;
    ratesVersion = r.version;
    ratesCurrency = r.currency;
    ratesUnit = r.unit;
    ratesCurrencies = { ...(r.currencies ?? {}) };
    ratesFallbackModels = { ...(r.fallback_models ?? {}) };
    ratesApiModels = { ...(r.api_models ?? {}) };
    ratesUnpricedModels = [...(r.unpriced_models ?? [])];
    pricingCatalog = r.pricing_catalog;
    ratesModelAliases = { ...(r.model_aliases ?? {}) };
    ratesFloatingAliases = { ...(r.floating_model_aliases ?? {}) };
    rateProvenance = { ...(r.rate_provenance ?? {}) };
    upgradeReview = [...(r.upgrade_review ?? [])];
    flatRateExpiresAt = { ...(r.flat_rate_expires_at ?? {}) };
    ratesFreeLocalModels = [...(r.free_local_models ?? [])];
    ratesSubscriptionPlans = { ...(r.subscription_plans ?? {}) };
    ratesDisplayCurrency = r.display_currency ?? null;
    ratesRefresh = r.refresh ?? {
      last_success_at: null,
      last_attempt_at: null,
      last_failure_reason: null,
      max_cache_age_secs: 604_800,
    };
    dirty = false;
  });

  function markDirty() {
    dirty = true;
    savedAt = null;
    saveError = null;
    validationError = null;
  }

  function parseRate(s: string): number | null {
    const n = parseFloat(s);
    if (isNaN(n) || n < 0) return null;
    return n;
  }

  /** Blank uses the applicable pricing fallback. Zero is an explicit rate. */
  function parseCacheCreationRate(value: string | number | undefined): number | null | 'invalid' {
    const trimmed = String(value ?? '').trim();
    if (trimmed === '') return null;
    const rate = Number(trimmed);
    return Number.isFinite(rate) && rate >= 0 ? rate : 'invalid';
  }

  /** Catalog intervals are intentionally shown as UTC half-open windows so a
   * temporary price does not look like a current default. */
  function fmtPricingWindow(from: string, to: string | null): string {
    return `Effective ${formatShortDate(from, true)} – ${to ? formatShortDate(to, true) : 'present'}`;
  }

  function fmtPricingSurface(surface: PricingCatalog['rate_periods'][number]['surface']): string {
    if (surface === 'codex_plan_credits') return 'Codex legacy plan reference';
    if (surface === 'codex_purchased_credits') return 'Codex purchased credits';
    if (surface === 'codex_included_allowance') return 'Codex included allowance (Standard-credit equivalents)';
    if (surface === 'openai_api_usd') return 'OpenAI API USD';
    if (surface === 'gemini_api_usd') return 'Gemini API USD';
    return 'Anthropic API USD';
  }

  function buildRateCard(): RateCard | null {
    const conversion = ratesDisplayCurrency;
    if (conversion && (!FX_CURRENCIES.includes(conversion.from_currency ?? ratesCurrency)
      || !FX_CURRENCIES.includes(conversion.target_currency)
      || !Number.isFinite(conversion.rate) || conversion.rate <= 0
      || !Number.isFinite(Date.parse(conversion.as_of)) || !conversion.source.trim()
      || new TextEncoder().encode(conversion.source).length > 256)) {
      validationError = 'FX requires supported monetary currencies, a finite positive rate, UTC timestamp and source of at most 256 bytes.';
      return null;
    }
    // Validate fallback model.
    if (!fallbackModel) {
      validationError = 'A fallback model must be selected.';
      return null;
    }
    // Validate rows.
    const models: Record<string, ModelRate> = {};
    for (const row of rows) {
      if (!row.name.trim()) {
        validationError = 'All model names must be non-empty.';
        return null;
      }
      const input = parseRate(row.input);
      const cached_input = parseRate(row.cached_input);
      const output = parseRate(row.output);
      const reasoning = parseRate(row.reasoning);
      if (input === null || cached_input === null || output === null || reasoning === null) {
        validationError = `Rates for "${row.name}" must be non-negative numbers.`;
        return null;
      }
      const cacheCreationParsed = parseCacheCreationRate(row.cache_creation_input);
      const cacheCreation1h = parseCacheCreationRate(row.cache_creation_1h_input);
      if (cacheCreationParsed === 'invalid' || cacheCreation1h === 'invalid') {
        validationError = `Cache-write rates for "${row.name}" must be blank or non-negative numbers.`;
        return null;
      }
      models[row.name.trim()] = {
        input,
        cached_input,
        cache_creation_input: cacheCreationParsed,
        ...(cacheCreation1h === null ? {} : { cache_creation_1h_input: cacheCreation1h }),
        output,
        reasoning,
      };
    }
    if (!models[fallbackModel]) {
      validationError = `Fallback model "${fallbackModel}" is not in the model list.`;
      return null;
    }
    // User edits do not inherit the bundled row's verification evidence.
    const evidence = { ...rateProvenance };
    const expiries = { ...flatRateExpiresAt };
    const review = new Set(upgradeReview);
    for (const [model, rate] of Object.entries(models)) {
      const previous = $rates?.models[model];
      if (!previous || rate.input !== previous.input || rate.cached_input !== previous.cached_input
        || (rate.cache_creation_input ?? null) !== (previous.cache_creation_input ?? null)
        || (rate.cache_creation_1h_input ?? null) !== (previous.cache_creation_1h_input ?? null)
        || rate.output !== previous.output || rate.reasoning !== previous.reasoning) {
        delete evidence[`models/${model}`];
        // A deliberate custom reference supersedes that row's promo expiry.
        delete expiries[model];
        review.add(`models/${model}`);
      }
    }
    validationError = null;
    return {
      version: ratesVersion,
      currency: ratesCurrency,
      unit: ratesUnit,
      source_url: sourceUrl,
      fetched_at: fetchedAt,
      models,
      fallback_model: fallbackModel,
      currencies: ratesCurrencies,
      fallback_models: ratesFallbackModels,
      api_models: ratesApiModels,
      unpriced_models: ratesUnpricedModels,
      pricing_catalog: pricingCatalog,
      model_aliases: ratesModelAliases,
      floating_model_aliases: ratesFloatingAliases,
      rate_provenance: evidence,
      upgrade_review: [...review].sort(),
      flat_rate_expires_at: expiries,
      free_local_models: ratesFreeLocalModels,
      subscription_plans: ratesSubscriptionPlans,
      display_currency: ratesDisplayCurrency,
      refresh: ratesRefresh,
    };
  }

  async function handleSave() {
    if (ratesConflict) return;
    const card = buildRateCard();
    if (!card) return;
    saving = true;
    saveError = null;
    try {
      const saved = await setRates(card);
      // The command and event carry the same validated backend provenance.
      dirty = false;
      ratesConflict = false;
      loadedRates = saved;
      if ($rates !== saved) rates.set(saved);
      const now = new Date();
      savedAt = now.toLocaleTimeString();
    } catch (e) {
      saveError = String(e);
    } finally {
      saving = false;
    }
  }

  async function handleReset() {
    if (!window.confirm('Reset to shipped defaults? This will overwrite your current rates.')) return;
    saving = true;
    saveError = null;
    try {
      const bundled = await getBundledRates();
      const saved = await setRates(bundled);
      dirty = false;
      ratesConflict = false;
      loadedRates = saved;
      if ($rates !== saved) rates.set(saved);
      const now = new Date();
      savedAt = now.toLocaleTimeString();
    } catch (e) {
      saveError = String(e);
    } finally {
      saving = false;
    }
  }

  function removeRow(index: number) {
    // Capture the name before filtering — afterwards rows[index] is a different row.
    const removedName = rows[index]?.name;
    rows = rows.filter((_, i) => i !== index);
    if (fallbackModel === removedName) fallbackModel = '';
    markDirty();
  }

  function addModel() {
    const name = newName.trim();
    if (!name) {
      validationError = 'Model name is required.';
      return;
    }
    const input = parseRate(newInput);
    const cached_input = parseRate(newCachedInput);
    const output = parseRate(newOutput);
    const reasoning = parseRate(newReasoning);
    if (input === null || cached_input === null || output === null || reasoning === null) {
      validationError = 'Input, cached, output, and reasoning rates must be non-negative numbers.';
      return;
    }
    const cacheCreationParsed = parseCacheCreationRate(newCacheCreationInput);
    const cacheCreation1h = parseCacheCreationRate(newCacheCreation1hInput);
    if (cacheCreationParsed === 'invalid' || cacheCreation1h === 'invalid') {
      validationError = 'Cache-write rates must be blank or non-negative numbers.';
      return;
    }
    rows = [...rows, {
      name,
      input: String(input),
      cached_input: String(cached_input),
      cache_creation_input: cacheCreationParsed === null ? '' : String(cacheCreationParsed),
      cache_creation_1h_input: cacheCreation1h === null ? '' : String(cacheCreation1h),
      output: String(output),
      reasoning: String(reasoning),
    }];
    newName = '';
    newInput = '';
    newCachedInput = '';
    newCacheCreationInput = '';
    newCacheCreation1hInput = '';
    newOutput = '';
    newReasoning = '';
    validationError = null;
    markDirty();
  }
</script>

<div class="settings-layout h-full">
  <nav class="settings-index" aria-label="Settings sections">{#each sections as section}<button type="button" aria-current={selectedSection === section.id ? 'page' : undefined} onclick={() => void selectSection(section.id)}>{section.label}</button>{/each}</nav>
  <label class="settings-select">Settings section<select aria-label="Settings section" value={selectedSection} onchange={(event) => void selectSection(event.currentTarget.value as SettingsSection)}>{#each sections as section}<option value={section.id}>{section.label}</option>{/each}</select></label>
  <div class="settings-content overflow-auto min-h-0">
  {#if visited.includes('general')}<div id="settings-general" tabindex="-1" class="settings-group" hidden={selectedSection !== 'general'}>

  <!-- About & updates -->
  <section>
    <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-2">About &amp; updates</h2>
    <div class="flex items-center gap-3 flex-wrap text-sm text-ink-2">
      <span>Odometer <span class="font-mono">{appVersion ? `v${appVersion}` : '…'}</span></span>
      <button
        type="button"
        onclick={() => void handleReleaseNotes()}
        class="text-xs text-accent-chipfg hover:opacity-80 underline underline-offset-2 transition-colors"
        aria-label="Open release notes in the default browser"
      >release notes</button>
      {#if updaterStore.available}
        <button
          onclick={() => void updaterStore.install()}
          disabled={updaterStore.phase === 'installing'}
          class="px-3 py-1.5 text-xs font-medium rounded-sm bg-accent-tab hover:opacity-90 disabled:opacity-40 text-white transition-colors"
        >
          {updaterStore.phase === 'installing'
            ? `Downloading v${updaterStore.available.version}…`
            : `Update to v${updaterStore.available.version} & restart`}
        </button>
      {:else}
        <button
          onclick={() => void updaterStore.checkNow(true)}
          disabled={updaterStore.phase === 'checking'}
          class="px-3 py-1.5 text-xs font-medium rounded-sm bg-app hover:bg-(--row-hover) disabled:opacity-40 text-ink transition-colors"
        >
          {updaterStore.phase === 'checking'
            ? 'Checking…'
            : updaterStore.lastManualResult === 'uptodate'
              ? 'Up to date'
              : 'Check for updates'}
        </button>
        {#if updaterStore.lastManualResult === 'uptodate'}
          <span class="text-xs text-pos" role="status" aria-live="polite">
            Odometer {appVersion ? `v${appVersion}` : ''} is the latest version.
          </span>
        {:else if updaterStore.lastManualResult === 'failed'}
          <span class="text-xs text-red-500" role="alert">Check failed: {updaterStore.error}</span>
        {/if}
      {/if}
      {#if releaseNotesError}
        <span class="text-xs text-red-500" role="alert">Could not open release notes: {releaseNotesError}</span>
      {/if}
    </div>
  </section>

  <!-- Appearance -->
  <section>
    <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-2">Appearance</h2>
    <div class="flex items-center gap-3">
      <span class="text-xs text-ink-faint">Theme</span>
      <div class="flex bg-app rounded-lg p-[2px] gap-[2px] border border-edge">
        {#each themeOptions as opt (opt.value)}
          <button
            onclick={() => themeStore.set(opt.value)}
            class="px-3.5 py-1 rounded-md text-xs transition-colors {themeStore.preference === opt.value
              ? 'bg-ink text-app font-semibold'
              : 'text-ink-muted hover:text-ink'}"
            aria-pressed={themeStore.preference === opt.value}
          >
            {opt.label}
          </button>
        {/each}
      </div>
      {#if themeStore.preference === 'system'}
        <span class="text-xs text-ink-faint">following OS ({themeStore.resolved})</span>
      {/if}
    </div>
  </section>

  <!-- Editable watched roots -->
  <section>
    <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-3">Watched roots</h2>

    <!-- Action bar -->
    <div class="flex items-center gap-3 mb-3 flex-wrap">
      <button
        onclick={saveRoots}
        disabled={!rootsDirty || rootsSaving}
        class="px-3 py-1.5 text-xs font-medium rounded-sm bg-accent-tab hover:opacity-90 disabled:opacity-40 disabled:cursor-not-allowed text-white transition-colors"
      >
        {rootsSaving ? 'Saving…' : 'Save changes'}
      </button>
      <button
        onclick={resetRoots}
        disabled={!rootsDirty || rootsSaving}
        class="px-3 py-1.5 text-xs font-medium rounded-sm bg-app hover:bg-(--row-hover) disabled:opacity-40 disabled:cursor-not-allowed text-ink transition-colors"
      >
        Reset
      </button>
      {#if rootsSavedAt && !rootsDirty}
        <span class="text-xs text-pos">Saved at {rootsSavedAt} · scanning…</span>
      {/if}
      {#if rootsSaveError}
        <span class="text-xs text-red-500">{rootsSaveError}</span>
      {/if}
    </div>

    <BackupSessionDiscovery watchedRoots={backupWatchedRoots} onadd={addBackupRoot} disabled={rootsSaving} />

    <!-- Codex session roots -->
    <h3 class="text-xs text-ink-faint uppercase tracking-wider mb-1">Codex session roots</h3>
    <p class="text-[11px] text-ink-faint mb-1.5">Folders containing live Codex JSONL rollout logs (default: ~/.codex/sessions).</p>
    <ul class="bg-card border border-edge rounded-lg divide-y divide-edge overflow-hidden mb-2">
      {#if editedSessionRoots.length === 0}
        <li class="px-4 py-2 text-xs text-ink-faint italic">None configured</li>
      {:else}
        {#each editedSessionRoots as root, i}
          <li class="flex items-center justify-between gap-2 px-4 py-2">
            <span class="font-mono text-xs text-ink-2 break-all">{root}</span>
            <button
              onclick={() => removeSessionRoot(i)}
              class="shrink-0 text-ink-faint hover:text-red-500 transition-colors text-xs px-1.5 py-0.5 rounded-sm hover:bg-(--row-hover)"
              aria-label="Remove {root}"
              title="Remove"
            >Remove</button>
          </li>
        {/each}
      {/if}
      <li class="flex items-center gap-2 px-4 py-2">
        <input
          type="text"
          placeholder="/absolute/path/to/sessions"
          bind:value={newSessionRoot}
          onkeydown={(e) => { if (e.key === 'Enter') addSessionRoot(); }}
          class="flex-1 bg-app border border-edge rounded-sm px-2 py-0.5 text-xs text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) font-mono"
        />
        <button
          onclick={addSessionRoot}
          class="shrink-0 text-xs px-2 py-0.5 rounded-sm bg-accent-tab hover:opacity-90 text-white transition-colors"
        >Add</button>
      </li>
    </ul>

    <!-- Codex archive roots -->
    <h3 class="text-xs text-ink-faint uppercase tracking-wider mb-1">Codex archive roots</h3>
    <p class="text-[11px] text-ink-faint mb-1.5">Folders containing archived Codex rollouts, including compressed .jsonl.zst files.</p>
    <ul class="bg-card border border-edge rounded-lg divide-y divide-edge overflow-hidden mb-2">
      {#if editedArchiveRoots.length === 0}
        <li class="px-4 py-2 text-xs text-ink-faint italic">None configured</li>
      {:else}
        {#each editedArchiveRoots as root, i}
          <li class="flex items-center justify-between gap-2 px-4 py-2">
            <span class="font-mono text-xs text-ink-2 break-all">{root}</span>
            <button
              onclick={() => removeArchiveRoot(i)}
              class="shrink-0 text-ink-faint hover:text-red-500 transition-colors text-xs px-1.5 py-0.5 rounded-sm hover:bg-(--row-hover)"
              aria-label="Remove {root}"
              title="Remove"
            >Remove</button>
          </li>
        {/each}
      {/if}
      <li class="flex items-center gap-2 px-4 py-2">
        <input
          type="text"
          placeholder="/absolute/path/to/archives"
          bind:value={newArchiveRoot}
          onkeydown={(e) => { if (e.key === 'Enter') addArchiveRoot(); }}
          class="flex-1 bg-app border border-edge rounded-sm px-2 py-0.5 text-xs text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) font-mono"
        />
        <button
          onclick={addArchiveRoot}
          class="shrink-0 text-xs px-2 py-0.5 rounded-sm bg-accent-tab hover:opacity-90 text-white transition-colors"
        >Add</button>
      </li>
    </ul>

    <!-- Claude Code session roots -->
    <h3 class="text-xs text-ink-faint uppercase tracking-wider mb-1">Claude Code session roots</h3>
    <p class="text-xs text-ink-faint mb-1">
      Directories containing Claude Code session files. Claude Code writes them under
      <span class="font-mono">~/.claude/projects</span> by default.
    </p>
    <ul class="bg-card border border-edge rounded-lg divide-y divide-edge overflow-hidden mb-2">
      {#if editedClaudeRoots.length === 0}
        <li class="px-4 py-2 text-xs text-ink-faint italic">None configured</li>
      {:else}
        {#each editedClaudeRoots as root, i}
          <li class="flex items-center justify-between gap-2 px-4 py-2">
            <span class="font-mono text-xs text-ink-2 break-all">{root}</span>
            <button
              onclick={() => removeClaudeRoot(i)}
              class="shrink-0 text-ink-faint hover:text-red-500 transition-colors text-xs px-1.5 py-0.5 rounded-sm hover:bg-(--row-hover)"
              aria-label="Remove {root}"
              title="Remove"
            >Remove</button>
          </li>
        {/each}
      {/if}
      <li class="flex items-center gap-2 px-4 py-2">
        <input
          type="text"
          placeholder="/absolute/path/to/.claude/projects"
          bind:value={newClaudeRoot}
          onkeydown={(e) => { if (e.key === 'Enter') addClaudeRoot(); }}
          class="flex-1 bg-app border border-edge rounded-sm px-2 py-0.5 text-xs text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) font-mono"
        />
        <button
          onclick={addClaudeRoot}
          class="shrink-0 text-xs px-2 py-0.5 rounded-sm bg-accent-tab hover:opacity-90 text-white transition-colors"
        >Add</button>
      </li>
    </ul>

    <!-- Gemini CLI session roots (issue #40) -->
    <h3 class="text-xs text-ink-faint uppercase tracking-wider mb-1">Gemini CLI session roots</h3>
    <p class="text-xs text-ink-faint mb-1">
      Directories containing Gemini CLI session logs. Gemini CLI writes one directory per project
      under <span class="font-mono">~/.gemini/tmp</span> by default. Removing every root here stops
      Odometer reading Gemini CLI sessions without affecting the files themselves.
    </p>
    <ul class="bg-card border border-edge rounded-lg divide-y divide-edge overflow-hidden mb-2">
      {#if editedGeminiRoots.length === 0}
        <li class="px-4 py-2 text-xs text-ink-faint italic">None configured</li>
      {:else}
        {#each editedGeminiRoots as root, i}
          <li class="flex items-center justify-between gap-2 px-4 py-2">
            <span class="font-mono text-xs text-ink-2 break-all">{root}</span>
            <button
              onclick={() => removeGeminiRoot(i)}
              class="shrink-0 text-ink-faint hover:text-red-500 transition-colors text-xs px-1.5 py-0.5 rounded-sm hover:bg-(--row-hover)"
              aria-label="Remove {root}"
              title="Remove"
            >Remove</button>
          </li>
        {/each}
      {/if}
      <li class="flex items-center gap-2 px-4 py-2">
        <input
          type="text"
          placeholder="/absolute/path/to/.gemini/tmp"
          bind:value={newGeminiRoot}
          onkeydown={(e) => { if (e.key === 'Enter') addGeminiRoot(); }}
          class="flex-1 bg-app border border-edge rounded-sm px-2 py-0.5 text-xs text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) font-mono"
        />
        <button
          onclick={addGeminiRoot}
          class="shrink-0 text-xs px-2 py-0.5 rounded-sm bg-accent-tab hover:opacity-90 text-white transition-colors"
        >Add</button>
      </li>
    </ul>

    <h3 class="text-xs text-ink-faint uppercase tracking-wider mb-1">Antigravity session roots</h3>
    <p class="text-xs text-ink-faint mb-1">
      Choose the CLI or desktop data folder containing <span class="font-mono">brain</span>
      and <span class="font-mono">conversations</span>.
    </p>
    <ul class="bg-card border border-edge rounded-lg divide-y divide-edge overflow-hidden mb-2">
      {#if editedAntigravityRoots.length === 0}
        <li class="px-4 py-2 text-xs text-ink-faint italic">None configured</li>
      {/if}
      {#each editedAntigravityRoots as root, index}
        <li class="flex items-center justify-between gap-2 px-4 py-2">
          <span class="font-mono text-xs text-ink-2 break-all">{root}</span>
          <button onclick={() => removeAntigravityRoot(index)} aria-label="Remove {root}"
            class="shrink-0 text-ink-faint hover:text-red-500 transition-colors text-xs px-1.5 py-0.5 rounded-sm hover:bg-(--row-hover)">Remove</button>
        </li>
      {/each}
      <li class="flex items-center gap-2 px-4 py-2">
        <input type="text" aria-label="Antigravity session root" placeholder="/absolute/path/to/.gemini/antigravity"
          bind:value={newAntigravityRoot} onkeydown={(event) => { if (event.key === 'Enter') addAntigravityRoot(); }}
          class="flex-1 min-w-0 bg-app border border-edge rounded-sm px-2 py-0.5 text-xs text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) font-mono" />
        <button onclick={addAntigravityRoot}
          class="shrink-0 text-xs px-2 py-0.5 rounded-sm bg-accent-tab hover:opacity-90 text-white transition-colors">Add</button>
      </li>
    </ul>

    <!-- Session index file -->
    <h3 class="text-xs text-ink-faint uppercase tracking-wider mb-1">Session index file</h3>
    <p class="text-xs text-ink-faint mb-1">
      JSONL file mapping session ids to thread names. Codex writes this at
      <span class="font-mono">~/.codex/session_index.jsonl</span> by default.
    </p>
    <input
      type="text"
      placeholder="/absolute/path/to/session_index.jsonl"
      bind:value={editedIndexPath}
      oninput={markRootsDirty}
      class="w-full bg-card border border-edge rounded-sm px-3 py-2 text-xs text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) font-mono mb-2"
    />

    {#if hasDuplicateRoots}
      <p class="text-xs text-amber-500">Warning: duplicate paths detected in the lists above.</p>
    {/if}
  </section>

  <!-- Opt-in instruction inventory -->
  </div>{/if}
  {#if visited.includes('integrations')}<div id="settings-integrations" tabindex="-1" class="settings-group" hidden={selectedSection !== 'integrations'}>
  <section>
    <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-2">Instruction inventory</h2>
    <p class="text-xs text-ink-faint mb-3 max-w-3xl">
      Finds supported agent instruction files locally and provides a read-only hierarchy, effective
      chain, warnings, Markdown preview, and change-impact history. Global harness folders and
      projects already observed in session history are included automatically. Add container roots
      below for projects that have not appeared in Odometer yet.
    </p>
    <div class="bg-card border border-edge rounded-lg px-4 py-3 max-w-4xl">
      <div class="flex items-center gap-5 flex-wrap">
        <label class="flex items-center gap-2 text-xs text-ink-2">
          <input
            type="checkbox"
            bind:checked={instructionsEnabled}
            onchange={markInstructionsDirty}
          />
          Enable instruction inventory
        </label>
        <label class="flex items-center gap-2 text-xs text-ink-muted">
          <input
            type="checkbox"
            bind:checked={instructionsTabVisible}
            onchange={markInstructionsDirty}
          />
          Show Instructions tab
        </label>
        <button
          onclick={saveInstructionSettings}
          disabled={!instructionsDirty || instructionsSaving}
          class="px-3 py-1.5 text-xs font-medium rounded-sm bg-accent-tab hover:opacity-90 disabled:opacity-40 text-white transition-colors"
        >{instructionsSaving ? 'Saving…' : 'Save'}</button>
        <button
          onclick={onopeninstructions}
          disabled={!$config.instructions_enabled || !$config.instructions_tab_visible || instructionsDirty}
          class="px-3 py-1.5 text-xs rounded-sm border border-edge bg-app hover:bg-(--row-hover) disabled:opacity-40"
        >Open Instructions</button>
        {#if instructionsSavedAt && !instructionsDirty}
          <span class="text-xs text-pos">Saved at {instructionsSavedAt}</span>
        {/if}
      </div>
      <p class="text-[11px] text-ink-faint mt-2">
        Turning this off hides the tab, stops configured-root instruction watching, and denies file
        preview/open requests. Hiding only the tab leaves discovery and change tracking enabled.
      </p>

      <div class="mt-4 pt-3 border-t border-edgerow">
        <div class="flex items-baseline justify-between gap-3 mb-2">
          <div>
            <h3 class="text-xs font-semibold text-ink">Additional discovery roots</h3>
            <p class="text-[11px] text-ink-faint">Choose folder-only or recursive discovery per path. Generated and dependency folders are skipped.</p>
          </div>
          <span class="text-[10px] text-ink-faint">AGENTS.md · CLAUDE.md</span>
        </div>
        <ul class="border border-edge rounded-lg divide-y divide-edge overflow-hidden">
          {#if editedInstructionRoots.length === 0}
            <li class="px-3 py-2 text-xs text-ink-faint italic">No additional roots configured</li>
          {:else}
            {#each editedInstructionRoots as root, index}
              <li class="flex items-center gap-3 px-3 py-2">
                <span class="flex-1 min-w-0 font-mono text-xs text-ink-2 break-all">{root.path}</span>
                <label class="flex items-center gap-1.5 text-[11px] text-ink-muted shrink-0">
                  <input
                    type="checkbox"
                    checked={root.recursive}
                    onchange={(event) => setInstructionRootRecursive(index, event.currentTarget.checked)}
                  />
                  Include subfolders
                </label>
                <button
                  onclick={() => removeInstructionRoot(index)}
                  class="px-1.5 py-0.5 text-xs text-ink-faint hover:text-red-500"
                  aria-label="Remove {root.path}"
                >Remove</button>
              </li>
            {/each}
          {/if}
          <li class="flex items-center gap-2 px-3 py-2 flex-wrap">
            <input
              type="text"
              bind:value={newInstructionRoot}
              onkeydown={(event) => { if (event.key === 'Enter') addInstructionRoot(); }}
              placeholder="D:\projects"
              class="flex-1 min-w-[260px] bg-app border border-edge rounded-sm px-2 py-1 text-xs text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) font-mono"
            />
            <label class="flex items-center gap-1.5 text-[11px] text-ink-muted">
              <input type="checkbox" bind:checked={newInstructionRootRecursive} /> Include subfolders
            </label>
            <button
              onclick={addInstructionRoot}
              class="px-2.5 py-1 text-xs rounded-sm bg-accent-tab text-white hover:opacity-90"
            >Add</button>
          </li>
        </ul>
        {#if hasDuplicateInstructionRoots}
          <p class="text-xs text-amber-500 mt-2">Duplicate paths must be removed before saving.</p>
        {/if}
        {#if instructionsError}
          <p class="text-xs text-red-500 mt-2" role="alert">{instructionsError}</p>
        {/if}
      </div>
    </div>
  </section>

  <!-- Opt-in harness turn receipts -->
  <IntegrationCenter />
  <section>
    <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-2">Turn receipts</h2>
    <p class="text-xs text-ink-faint mb-3 max-w-3xl">
      Show a compact token, estimated cost, and available subscription-usage receipt after each
      completed agent turn. Odometer adds an identifiable completion hook
      only for the harnesses you select. This is off by default; while off, Odometer does not run a
      receipt helper, read extra transcript data, poll accounts, or change harness behavior.
    </p>
    <div class="bg-card border border-edge rounded-lg px-4 py-3 max-w-3xl space-y-3">
      <label class="flex items-start gap-2 text-xs text-ink-2">
        <input
          type="checkbox"
          bind:checked={turnReceiptsEnabled}
          onchange={markTurnReceiptsDirty}
          class="mt-0.5"
        />
        <span>
          <span class="font-medium text-ink">Enable turn receipts</span>
          <span class="block text-[11px] text-ink-faint mt-0.5">
            Hook failures are fail-open: they never keep an agent turn running or block completion.
          </span>
        </span>
      </label>

      <div class="flex items-center gap-5 pl-5 flex-wrap">
        <label class="flex items-center gap-2 text-xs text-ink-2">
          <input
            type="checkbox"
            bind:checked={turnReceiptsCodex}
            onchange={markTurnReceiptsDirty}
            disabled={!turnReceiptsEnabled}
          />
          Codex
        </label>
        <label class="flex items-center gap-2 text-xs text-ink-2">
          <input
            type="checkbox"
            bind:checked={turnReceiptsClaude}
            onchange={markTurnReceiptsDirty}
            disabled={!turnReceiptsEnabled}
          />
          Claude Code (CLI + local Desktop Code)
        </label>
        <label class="flex items-center gap-2 text-xs text-ink-2">
          <input type="checkbox" bind:checked={turnReceiptsGemini} onchange={markTurnReceiptsDirty} disabled={!turnReceiptsEnabled} />
          Gemini CLI
        </label>
      </div>
      <p class="text-[11px] text-ink-faint pl-5">
        Local Desktop Code sessions share Claude Code user settings. Direct setup requires Claude
        Code 2.1.139 or later. Gemini CLI receipts use AfterAgent and require JSONL sessions (0.39+); quota usage is unavailable. Remote and SSH sessions use the settings on that host.
      </p>

      <div class="flex items-center gap-3 flex-wrap">
        <button
          onclick={saveTurnReceipts}
          disabled={!turnReceiptsDirty || turnReceiptsSaving}
          class="px-3 py-1.5 text-xs font-medium rounded-sm bg-accent-tab hover:opacity-90 disabled:opacity-40 text-white transition-colors"
        >{turnReceiptsSaving ? 'Saving…' : 'Save setup'}</button>
        <button
          onclick={repairTurnReceipts}
          disabled={turnReceiptsSaving || turnReceiptsDirty}
          class="px-3 py-1.5 text-xs rounded-sm bg-app border border-edge hover:bg-(--row-hover) disabled:opacity-40"
        >Repair setup</button>
        <button
          onclick={refreshTurnReceiptStatus}
          disabled={turnReceiptsSaving}
          class="px-2 py-1 text-xs text-accent-chipfg hover:underline disabled:opacity-40"
        >Refresh status</button>
        {#if turnReceiptsSavedAt && !turnReceiptsDirty}
          <span class="text-xs text-pos">Saved at {turnReceiptsSavedAt}</span>
        {/if}
      </div>

      {#if turnReceiptsError}
        <p class="text-xs text-red-500">{turnReceiptsError}</p>
      {/if}

      {#if turnReceiptStatus}
        <div class="grid grid-cols-1 md:grid-cols-2 gap-2 pt-1">
          {#each [
            { label: 'Codex', harness: 'codex', value: turnReceiptStatus.codex },
            { label: 'Claude Code', harness: 'claude', value: turnReceiptStatus.claude_code },
            ...(turnReceiptStatus.gemini_cli ? [{ label: 'Gemini CLI', harness: 'gemini', value: turnReceiptStatus.gemini_cli }] : []),
          ] as item}
            <div class="bg-app border border-edgerow rounded-md px-3 py-2 min-w-0">
              <div class="flex items-center justify-between gap-2">
                <span class="text-xs font-medium text-ink">{item.label}</span>
                <span class:text-pos={item.value.receipt_observed}
                  class:text-red-500={receiptNeedsAttention(item.value)}
                  class:text-amber-500={item.value.requested && item.value.configured && !item.value.receipt_observed && !receiptNeedsAttention(item.value)}
                  class:text-ink-faint={!item.value.receipt_observed && !receiptNeedsAttention(item.value) && (!item.value.requested || !item.value.configured)}
                  class="text-[11px]">
                  {receiptStatusLabel(item.value)}
                </span>
              </div>
              <p class="text-[11px] text-ink-faint mt-1">{item.value.detail}</p>
              <p class="text-[11px] text-ink-muted mt-1">{receiptSourceLabel(item.value.config_source)}</p>
              <p class="text-[11px] text-ink-faint font-mono break-all">{item.value.config_path}</p>
              {#if receiptNextStep(item.value, item.harness)}
                <p class="text-[11px] text-amber-500 mt-1">{receiptNextStep(item.value, item.harness)}</p>
              {/if}
              <p class="text-[11px] mt-2"
                class:text-pos={item.value.receipt_observed}
                class:text-red-500={item.value.diagnostic_code === 'receipt_failed'}
                class:text-ink-faint={!item.value.receipt_observed && item.value.diagnostic_code !== 'receipt_failed'}>
                {formatHookRun(item.value.last_run_at)}
              </p>
              {#if item.value.last_run_detail}
                <p class="text-[11px] mt-1"
                  class:text-red-500={item.value.diagnostic_code === 'receipt_failed'}
                  class:text-ink-faint={item.value.diagnostic_code !== 'receipt_failed'}>
                  {item.value.last_run_detail}
                </p>
              {/if}
              {#if item.value.last_receipt}
                <p class="text-[10px] uppercase tracking-wide text-ink-faint mt-1">
                  {item.value.receipt_observed ? 'Latest observed receipt' : 'Previous stored receipt'}
                </p>
                <pre class="text-[11px] text-ink-2 whitespace-pre-wrap mt-1 font-mono">{item.value.last_receipt}</pre>
              {/if}
            </div>
          {/each}
        </div>
      {:else}
         <p class="text-[11px] text-ink-faint">Status is available in the installed desktop app.</p>
       {/if}
    </div>
  </section>

  <!-- Opt-in application performance tracking -->
  </div>{/if}
  {#if visited.includes('diagnostics')}<div id="settings-diagnostics" tabindex="-1" class="settings-group" hidden={selectedSection !== 'diagnostics'}>
  <section>
    <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-2">Performance tracking</h2>
    <p class="text-xs text-ink-faint mb-3 max-w-3xl">
      Records local timings and aggregate counts for startup, scans, cache behavior, parsing,
      watchers, analytics IPC, exports, and UI loading/rendering. It never stores prompts, tool
      arguments, session IDs, repository paths, or command output. Recording is off by default.
      Also records process memory (OS-reported working set) at a handful of startup phase
      boundaries while enabled. Heap tracking below adds allocator-tracked byte counts alongside
      that; it is a separate, also off-by-default toggle because it costs a little more.
    </p>
    <div class="bg-card border border-edge rounded-lg px-4 py-3 max-w-3xl">
      <div class="flex items-center gap-4 flex-wrap">
        <label class="flex items-center gap-2 text-xs text-ink-2">
          <input
            type="checkbox"
            bind:checked={performanceEnabled}
            onchange={markPerformanceDirty}
          />
          Enable local performance tracking
        </label>
        <label class="flex items-center gap-2 text-xs text-ink-muted">
          Segment size
          <input
            type="number"
            min="1"
            max="1024"
            step="1"
            bind:value={performanceMaxMb}
            oninput={markPerformanceDirty}
            class="w-20 text-right bg-app border border-edge rounded-sm px-2 py-1 text-ink font-mono"
          />
          MiB
        </label>
        <label class="flex items-center gap-2 text-xs text-ink-2">
          <input
            type="checkbox"
            bind:checked={heapTrackingEnabled}
            onchange={markPerformanceDirty}
          />
          Track allocator heap (current + peak)
        </label>
        <button
          onclick={savePerformanceSettings}
          disabled={!performanceDirty || performanceSaving}
          class="px-3 py-1.5 text-xs font-medium rounded-sm bg-accent-tab hover:opacity-90 disabled:opacity-40 text-white transition-colors"
        >{performanceSaving ? 'Saving…' : 'Save'}</button>
        {#if performanceSavedAt && !performanceDirty}
          <span class="text-xs text-pos">Saved at {performanceSavedAt}</span>
        {/if}
      </div>
      <p class="text-[11px] text-ink-faint mt-2">
        The recorder keeps a current and previous segment, so storage is bounded to approximately
        twice the configured segment size.
      </p>
      <div class="flex items-center gap-2 flex-wrap mt-3 pt-3 border-t border-edgerow">
        <button
          onclick={() => exportPerformance('jsonl')}
          disabled={performanceExporting || (performanceStatus?.stored_bytes ?? 0) === 0}
          class="px-3 py-1.5 text-xs rounded-sm bg-app border border-edge hover:bg-(--row-hover) disabled:opacity-40"
        >Export JSONL…</button>
        <button
          onclick={() => exportPerformance('csv')}
          disabled={performanceExporting || (performanceStatus?.stored_bytes ?? 0) === 0}
          class="px-3 py-1.5 text-xs rounded-sm bg-app border border-edge hover:bg-(--row-hover) disabled:opacity-40"
        >Export CSV…</button>
        <button
          onclick={refreshPerformanceStatus}
          disabled={performanceExporting}
          class="px-2 py-1 text-xs text-accent-chipfg hover:underline"
        >Refresh status</button>
        {#if performanceStatus}
          <span class="text-[11px] text-ink-faint ml-auto">
            {formatBytes(performanceStatus.stored_bytes)} stored ·
            {performanceStatus.recorded_this_run.toLocaleString()} recorded this run
            {#if performanceStatus.dropped_this_run > 0}
              · {performanceStatus.dropped_this_run.toLocaleString()} dropped
            {/if}
          </span>
        {/if}
      </div>
      {#if performanceError}
        <p class="text-xs text-red-500 mt-2">{performanceError}</p>
      {/if}
    </div>
  </section>

  {#if isWindows}
    <!-- Windows scan performance -->
    <section>
      <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-2">Windows scan performance</h2>
      <p class="text-xs text-ink-faint mb-2 max-w-2xl">
        Windows Defender scans every session file as it's read, which usually dominates the first
        load of a large history. You can exclude the watched session folders configured in
        <button type="button" class="text-accent-chipfg underline hover:opacity-80" onclick={() => void selectSection('general')}>General &amp; sources</button>
        from Defender's real-time scanning. Trade-off: files in those folders are no longer scanned
        for threats — they normally contain only text session logs written by Codex, Claude Code,
        Gemini CLI, and Antigravity. Windows will
        ask for administrator approval. Odometer verifies the effective exclusion immediately after
        the change; Windows or device policy can change it later.
      </p>
      <div class="flex items-center gap-3 flex-wrap">
        <button
          onclick={handleDefenderExclusions}
          disabled={defenderActionStore.phase === 'pending'}
          class="px-3 py-1.5 text-xs font-medium rounded-sm bg-card border border-edge hover:bg-(--row-hover) text-ink transition-colors disabled:opacity-50"
        >
          {defenderStatus === 'never_requested'
            ? 'Exclude session folders from Defender…'
            : defenderStatus === 'stale'
              ? 'Update Defender exclusions…'
              : 'Reapply Defender exclusions…'}
        </button>
        {#if defenderActionStore.phase === 'pending'}
          <span class="text-xs text-ink-muted" role="status" aria-live="polite">
            Waiting for approval and Windows Defender verification…
          </span>
        {:else if defenderStatus === 'current' && defenderVerifiedAt}
          <span class="text-xs text-pos" role="status">
            Last verified {defenderVerifiedAt} for {defenderVerifiedCount}
            {defenderVerifiedCount === 1 ? 'session folder' : 'session folders'}.
          </span>
        {:else if defenderStatus === 'partial' && defenderVerifiedAt}
          <span class="text-xs text-amber-500" role="status">
            Verified {defenderVerifiedCount} existing
            {defenderVerifiedCount === 1 ? 'folder' : 'folders'} {defenderVerifiedAt};
            {defenderUnverifiedCount} configured
            {defenderUnverifiedCount === 1 ? 'folder was' : 'folders were'} not present and could not be verified.
          </span>
        {:else if defenderStatus === 'stale' && defenderVerifiedAt}
          <span class="text-xs text-amber-500" role="status">
            Session folders changed since the last verification at {defenderVerifiedAt}. Reapply to verify the current folders.
          </span>
        {/if}
        {#if defenderActionStore.phase === 'error'}
          <span class="text-xs text-red-500" role="alert">{defenderActionStore.error}</span>
        {/if}
      </div>
    </section>
  {/if}

  <DiagnosticsPanel active={active && selectedSection === 'diagnostics'} />
  <!-- Rate card editor -->
  </div>{/if}
  {#if visited.includes('pricing')}<div id="settings-pricing" tabindex="-1" class="settings-group" hidden={selectedSection !== 'pricing'}>
  {#if $rates}
    <section>
      <fieldset disabled={saving} class="min-w-0" aria-label="Rate card editor">
      <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-2">Rate card</h2>

      <!-- Metadata row -->
      <div class="flex flex-wrap items-center gap-x-4 gap-y-1 mb-3 text-xs text-ink-faint">
        <span>v{ratesVersion} · {ratesUnit.replaceAll('_', ' ')}</span>
        {#if fetchedAt}
          <span>bundled reference {formatShortDate(fetchedAt, true)}</span>
        {/if}
        <span class="flex flex-wrap items-center gap-2">
          Sources:
          {#each PROVIDER_PRICING_LINKS as link (link.label)}
            <a
              href={link.url}
              target="_blank"
              rel="noopener noreferrer"
              onclick={(event) => { event.preventDefault(); void openUrl(link.url).catch(() => {}); }}
              class="text-accent-chipfg hover:opacity-80 underline underline-offset-2 transition-colors"
            >{link.label} ↗</a>
          {/each}
        </span>
      </div>

      <!-- Action bar -->
      <div class="flex items-center gap-3 mb-4 flex-wrap">
        <button
          onclick={handleSave}
          disabled={!dirty || saving || ratesConflict}
          class="px-3 py-1.5 text-xs font-medium rounded-sm bg-accent-tab hover:opacity-90 disabled:opacity-40 disabled:cursor-not-allowed text-white transition-colors"
        >
          {saving ? 'Saving…' : 'Save'}
        </button>
        <button
          onclick={handleReset}
          disabled={saving}
          class="px-3 py-1.5 text-xs font-medium rounded-sm bg-app hover:bg-(--row-hover) disabled:opacity-40 disabled:cursor-not-allowed text-ink transition-colors"
        >
          Reset to shipped defaults
        </button>
        {#if savedAt && !dirty}
          <span class="text-xs text-pos">Saved at {savedAt}</span>
        {/if}
        {#if saveError}
          <span class="text-xs text-red-500">{saveError}</span>
        {/if}
        {#if validationError}
          <span class="text-xs text-amber-500">{validationError}</span>
        {/if}
      </div>

      <p class="mb-3 text-xs text-ink-faint">Price cards ship inside app updates through the existing signed installer channel. There is no independent card or FX download. Loaded source: {$rates.delivery?.source.replaceAll('_', ' ') ?? 'saved or embedded card'}{#if $rates.delivery} · card v{$rates.delivery.card_version} · app v{$rates.delivery.app_version}{/if}.</p>
      {#if $rates.delivery?.last_failure_reason}<p role="status" class="mb-3 text-xs text-amber-500">{$rates.delivery.last_failure_reason}</p>{/if}
      {#if ratesRefresh.last_failure_reason}<p role="status" class="mb-3 text-xs text-amber-500">Last candidate rejected: {ratesRefresh.last_failure_reason}</p>{/if}
      <FxSettings bind:conversion={ratesDisplayCurrency} originalCurrency={ratesCurrency} onchange={markDirty} />

      {#if upgradeReview.length > 0}
        <p class="mb-3 text-xs text-amber-600" role="status">
          Retained custom or unverified entries: {upgradeReview.join(', ')}.
          Review these values; the card reference date does not verify them.
          Reset to shipped defaults replaces the entire card, including custom rates and aliases.
        </p>
      {/if}
      <p class="mb-3 text-xs text-ink-faint">Flat rates estimate Standard paid text at the current reference price. Dated scenarios use event dates. Other tiers, modalities, storage and tool charges may be unavailable or estimated.</p>
      {#each Object.entries(flatRateExpiresAt) as [model, end]}
        <p class="mb-3 text-xs text-ink-faint">{model}: flat reference expires {end} UTC. Published doubled rates are in the dated catalog; review the flat reference after that date.</p>
      {/each}
      {#each Object.entries(ratesFloatingAliases ?? {}) as [alias, mapping]}
        <p class="mb-1 text-xs text-ink-faint">{alias} → {mapping.target}; trusted through {mapping.expires_at} UTC.
          {#if rateProvenance[`floating_model_aliases/${alias}`] && !upgradeReview.includes(`floating_model_aliases/${alias}`)}
            Verified {rateProvenance[`floating_model_aliases/${alias}`].verified_at.slice(0, 10)}.
          {/if}
        </p>
      {/each}

      {#if ratesConflict}<p role="alert" class="text-xs text-neg">The rate card changed while you were editing. Reload the current card before saving. <button class="underline" onclick={() => { dirty = false; ratesConflict = false; rates.set($rates); }}>Reload current card</button></p>{/if}
      <div class="flex flex-wrap items-center gap-3 mb-3">
        <label class="text-xs text-ink-muted">Search pricing models<input class="ml-2 bg-card border border-edge rounded-lg px-3 py-1.5 text-ink" type="search" bind:value={pricingSearch} placeholder="Filter models…" /></label>
        <div class="flex items-center gap-1 bg-app border border-edge rounded-lg p-[2px]" role="group" aria-label="Filter by pricing unit">
          {#each [['all', 'All'], ['credits', 'Codex (credits)'], ['USD', 'USD (Claude / Gemini / AGY)']] as [val, label]}
            <button
              type="button"
              onclick={() => (pricingUnitFilter = val as 'all' | 'credits' | 'USD')}
              class="px-2.5 py-1 rounded-md text-[11px] transition-colors {pricingUnitFilter === val ? 'bg-ink text-app font-semibold' : 'text-ink-muted hover:text-ink'}"
            >{label}</button>
          {/each}
        </div>
      </div>
      <!-- Per-harness fallback model selectors -->
      <div class="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-2.5 mb-4">
        {#each FALLBACK_HARNESSES as h (h.id)}
          <label class="flex flex-col gap-1 text-xs text-ink-muted">
            <span>{h.label} <span class="text-[10px] text-ink-faint">({h.unit})</span></span>
            <select
              id={`fallback-model-${h.id}`}
              value={ratesFallbackModels[h.id] ?? (h.id === 'codex' ? fallbackModel : '')}
              onchange={(e) => {
                const next = e.currentTarget.value;
                ratesFallbackModels = { ...ratesFallbackModels, [h.id]: next };
                if (h.id === 'codex') fallbackModel = next;
                markDirty();
              }}
              class="bg-card border border-edge rounded-sm px-2 py-1 text-xs text-ink focus:outline-hidden focus:ring-1 focus:ring-(--accent)"
            >
              <option value="">— select —</option>
              {#each rows.filter((r) => rowUnit(r.name) === h.unit) as row}
                <option value={row.name}>{row.name}</option>
              {/each}
            </select>
          </label>
        {/each}
      </div>

      <p class="text-xs text-ink-muted mb-1.5" aria-live="polite">{rows.filter(row => matchesPricingFilter(row.name)).length} of {rows.length} base-rate models · Codex rows are in credits (baseline ~$0.04/credit); Claude, Gemini, and Antigravity rows are in USD.</p>
      {#if !rows.some(row => matchesPricingFilter(row.name))}<p class="text-xs text-ink-muted">No base-rate models match this filter.</p>{/if}
      <!-- Rate table -->
      <div class="overflow-auto max-h-[62vh] rounded-lg border border-edge">
        <table class="w-full text-xs border-collapse bg-card">
          <thead class="sticky top-0 z-10 bg-panel shadow-[0_1px_0_var(--border)]">
            <tr class="border-b border-edge">
              <th class="text-left px-3 py-2 text-ink-muted font-medium">Model</th>
              <th class="text-left px-2 py-2 text-ink-muted font-medium">Unit</th>
              <th class="text-right px-3 py-2 text-ink-muted font-medium">Input / 1M</th>
              <th class="text-right px-3 py-2 text-ink-muted font-medium">Cached / 1M</th>
              <th class="text-right px-3 py-2 text-ink-muted font-medium" title="Standard cache-write rate. For Claude, this is the five-minute rate and the estimate for writes with unknown duration. A blank uses the input rate.">Cache write / 1M</th>
              <th class="text-right px-3 py-2 text-ink-muted font-medium" title="Claude one-hour cache-write rate. A blank estimates these writes at the standard cache-write rate.">Claude 1h write / 1M</th>
              <th class="text-right px-3 py-2 text-ink-muted font-medium">Output / 1M</th>
              <th class="text-right px-3 py-2 text-ink-muted font-medium">Reasoning / 1M</th>
              <th class="px-3 py-2"></th>
            </tr>
          </thead>
          <tbody>
              {#each rows as row, i (row.name)}
              {@const unit = rowUnit(row.name)}
              {@const hasThreshold = pricingCatalog.conditional_modifiers.some((m) => m.model === row.name && m.condition.kind === 'request_input_token_threshold')}
              <tr class="border-b border-edgerow" hidden={!matchesPricingFilter(row.name)}>
                <td class="px-3 py-1.5 font-mono text-ink-2">{row.name}
                  {#if hasThreshold}
                    <span class="ml-1 inline-block px-1 py-px rounded-sm bg-amber-500/10 border border-amber-500/30 text-amber-500 font-sans text-[10px]" title="Has request-size tiered multiplier in the effective-dated catalog below">tiered</span>
                  {/if}
                  {#if upgradeReview.includes(`models/${row.name}`)}
                    <span class="block text-xs font-sans text-amber-600">Retained · review needed</span>
                  {:else if rateProvenance[`models/${row.name}`] && safeHttpsUrl(rateProvenance[`models/${row.name}`].source_url)}
                    {@const safeProvUrl = safeHttpsUrl(rateProvenance[`models/${row.name}`].source_url)!}
                    <a class="block text-xs font-sans text-ink-faint underline" href={safeProvUrl} target="_blank" rel="noopener noreferrer" onclick={(event) => { event.preventDefault(); void openUrl(safeProvUrl).catch(() => {}); }} title={rateProvenance[`models/${row.name}`].evidence}>Evidence {rateProvenance[`models/${row.name}`].verified_at.slice(0, 10)}</a>
                  {/if}
                </td>
                <td class="px-2 py-1.5 whitespace-nowrap">
                  <span
                    class="px-1.5 py-0.5 rounded-full text-[10px] font-medium border {unit === 'credits' ? 'bg-accent-chipbg text-accent-chipfg border-edge' : 'bg-(--positive-chip-bg) text-pos border-(--positive-chip-border)'}"
                    title={unit === 'credits' ? 'Codex credits (baseline ~$0.04 per credit; not USD)' : 'US dollars per 1M tokens'}
                  >{unit}</span>
                </td>
                <td class="px-3 py-1.5">
                  <input
                    type="number"
                    min="0"
                    step="0.001"
                    bind:value={row.input}
                    oninput={markDirty}
                    class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                  />
                </td>
                <td class="px-3 py-1.5">
                  <input
                    type="number"
                    min="0"
                    step="0.001"
                    bind:value={row.cached_input}
                    oninput={markDirty}
                    class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                  />
                </td>
                <td class="px-3 py-1.5">
                  <input
                    type="number"
                    min="0"
                    step="0.001"
                    placeholder="unknown"
                    aria-label={"Cache-write rate for " + row.name}
                    bind:value={row.cache_creation_input}
                    oninput={markDirty}
                    class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                  />
                </td>
                <td class="px-3 py-1.5">
                  <input
                    type="number"
                    min="0"
                    step="0.001"
                    placeholder="—"
                    aria-label={"Claude 1-hour cache-write rate for " + row.name}
                    bind:value={row.cache_creation_1h_input}
                    oninput={markDirty}
                    class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                  />
                </td>
                <td class="px-3 py-1.5">
                  <input
                    type="number"
                    min="0"
                    step="0.001"
                    bind:value={row.output}
                    oninput={markDirty}
                    class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                  />
                </td>
                <td class="px-3 py-1.5">
                  <input
                    type="number"
                    min="0"
                    step="0.001"
                    bind:value={row.reasoning}
                    oninput={markDirty}
                    class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                  />
                </td>
                <td class="px-3 py-1.5 text-center">
                  <button
                    onclick={() => removeRow(i)}
                    class="text-ink-faint hover:text-red-500 transition-colors"
                    title="Remove model"
                    aria-label="Remove {row.name}"
                  >
                    <!-- Trash icon -->
                    <svg class="w-4 h-4" fill="none" stroke="currentColor" viewBox="0 0 24 24">
                      <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2"
                        d="M19 7l-.867 12.142A2 2 0 0116.138 21H7.862a2 2 0 01-1.995-1.858L5 7m5 4v6m4-6v6m1-10V4a1 1 0 00-1-1h-4a1 1 0 00-1 1v3M4 7h16"/>
                    </svg>
                  </button>
                </td>
              </tr>
            {/each}

            <!-- Add model inline row -->
            <tr class="border-t border-edge bg-card">
              <td class="px-3 py-1.5">
                <input
                  type="text"
                  placeholder="model-name"
                  bind:value={newName}
                  class="w-full bg-app border border-edge rounded-sm px-2 py-0.5 text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) font-mono text-xs"
                />
              </td>
              <td class="px-2 py-1.5 text-[10px] text-ink-faint whitespace-nowrap">{newName.trim() ? rowUnit(newName) : 'auto'}</td>
              <td class="px-3 py-1.5">
                <input
                  type="number"
                  min="0"
                  step="0.001"
                  placeholder="0"
                  bind:value={newInput}
                  class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                />
              </td>
              <td class="px-3 py-1.5">
                <input
                  type="number"
                  min="0"
                  step="0.001"
                  placeholder="0"
                  bind:value={newCachedInput}
                  class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                />
              </td>
              <td class="px-3 py-1.5">
                <input
                  type="number"
                  min="0"
                  step="0.001"
                  placeholder="unknown"
                  aria-label="New model cache-write rate"
                  bind:value={newCacheCreationInput}
                  class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                />
              </td>
              <td class="px-3 py-1.5">
                <input
                  type="number"
                  min="0"
                  step="0.001"
                  placeholder="unknown"
                  aria-label="New model Claude 1-hour cache-write rate"
                  bind:value={newCacheCreation1hInput}
                  class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                />
              </td>
              <td class="px-3 py-1.5">
                <input
                  type="number"
                  min="0"
                  step="0.001"
                  placeholder="0"
                  bind:value={newOutput}
                  class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                />
              </td>
              <td class="px-3 py-1.5">
                <input
                  type="number"
                  min="0"
                  step="0.001"
                  placeholder="0"
                  bind:value={newReasoning}
                  class="w-24 text-right bg-app border border-edge rounded-sm px-2 py-0.5 text-ink placeholder-ink-faint focus:outline-hidden focus:ring-1 focus:ring-(--accent) tabular-nums"
                />
              </td>
              <td class="px-3 py-1.5 text-center">
                <button
                  onclick={addModel}
                  disabled={!newName.trim()}
                  class="text-xs px-2 py-0.5 rounded-sm bg-accent-tab hover:opacity-90 disabled:opacity-40 disabled:cursor-not-allowed text-white transition-colors"
                >
                  Add
                </button>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <!-- Managed, read-only catalog. Rule provenance and stable IDs are
           deliberately not editable in the base rate editor. -->
      <details class="mt-5 rounded-lg border border-edge bg-card px-4 py-3">
        <summary class="cursor-pointer text-xs font-semibold">Pricing evidence · {pricingCatalog.rate_periods.length + pricingCatalog.conditional_modifiers.length} rules</summary>
        <h3 class="text-xs font-semibold uppercase tracking-wider text-ink-muted">Effective-dated pricing catalog</h3>
        <p class="mt-1 text-[11px] text-ink-faint max-w-3xl">
          Read-only managed rules refresh by stable ID when a newer Odometer bundled card ships. “Reset to shipped defaults” reloads the currently shipped card; saving the base-rate editor preserves this catalog unchanged.
        </p>
        {#if pricingCatalog.rate_periods.length === 0 && pricingCatalog.conditional_modifiers.length === 0}
          <p class="mt-2 text-xs text-ink-faint">No effective-dated rules are available in this rate card.</p>
        {:else}
          <div class="mt-3 space-y-2">
            {#each pricingEvidenceModels as model (model)}
            <details class="border-t border-edgerow pt-2 text-xs" hidden={!!pricingSearch.trim() && !model.toLowerCase().includes(pricingSearch.trim().toLowerCase())}>
              <summary class="cursor-pointer font-medium text-ink">{model}</summary>
            {#each pricingCatalog.rate_periods.filter(rule => rule.model === model) as period (period.id)}
              <div class="pt-2 text-[11px] text-ink-2">
                <div class="font-medium text-ink">Base rate · {fmtPricingSurface(period.surface)}</div>
                <div class="mt-0.5 font-mono text-ink-2">
                  In {period.rate.input} · Cached {period.rate.cached_input}{#if period.rate.cache_creation_input != null} · Write {period.rate.cache_creation_input}{/if} · Out {period.rate.output} {period.surface.includes('usd') ? 'USD' : 'credits'}/1M
                </div>
                <div class="mt-0.5 font-mono text-ink-faint break-all">{period.id}</div>
                <div class="mt-0.5 text-ink-faint">Applies {fmtPricingWindow(period.from, period.to)} · verified {period.provenance.verified_at.slice(0, 10)} UTC</div>
                <div class="mt-0.5">
                  {#if safeHttpsUrl(period.provenance.source_url)}
                    {@const safePeriodUrl = safeHttpsUrl(period.provenance.source_url)!}
                    <a class="text-accent hover:underline" href={safePeriodUrl} target="_blank" rel="noopener noreferrer" onclick={(event) => { event.preventDefault(); void openUrl(safePeriodUrl).catch(() => {}); }}>{period.label} · source</a>
                  {:else}
                    <span>{period.label}</span>
                  {/if}
                  {#if period.cache_write_input_multiplier !== null && period.cache_write_input_multiplier !== undefined}
                    <span class="text-ink-faint"> · {period.cache_write_input_multiplier}× cache-write input (unobserved)</span>
                  {/if}
                </div>
              </div>
            {/each}
            {#each pricingCatalog.conditional_modifiers.filter(rule => rule.model === model) as modifier (modifier.id)}
              <div class="pt-2 text-[11px] text-ink-2">
                <div class="font-medium text-ink">Conditional rule · {fmtPricingSurface(modifier.surface)}</div>
                <div class="mt-0.5 font-mono text-ink-faint break-all">{modifier.id}</div>
                <div class="mt-0.5 text-ink-faint">Applies {fmtPricingWindow(modifier.from, modifier.to)} · verified {modifier.provenance.verified_at.slice(0, 10)} UTC</div>
                <div class="mt-0.5 text-ink-faint">{#if modifier.condition.kind === 'request_input_token_threshold'}When request input exceeds {modifier.condition.greater_than.toLocaleString()} tokens{:else}Service tier: {modifier.condition.tier}{/if} · input {modifier.multipliers.input}× · output {modifier.multipliers.output}×</div>
                <div class="mt-0.5">
                  {#if safeHttpsUrl(modifier.provenance.source_url)}
                    {@const safeModUrl = safeHttpsUrl(modifier.provenance.source_url)!}
                    <a class="text-accent hover:underline" href={safeModUrl} target="_blank" rel="noopener noreferrer" onclick={(event) => { event.preventDefault(); void openUrl(safeModUrl).catch(() => {}); }}>{modifier.label} · source</a>
                  {:else}
                    <span>{modifier.label}</span>
                  {/if}
                </div>
              </div>
            {/each}
            </details>
            {/each}
          </div>
          {#if pricingCatalog.notes.length > 0}
            <div class="mt-3 space-y-1 text-[11px] text-ink-faint">
              {#each pricingCatalog.notes as note}
                <p>{note}</p>
              {/each}
            </div>
          {/if}
        {/if}
      </details>
      </fieldset>
    </section>
  {:else}
    <section>
      <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-2">Rate card</h2>
      <p class="text-xs text-ink-faint italic">Loading…</p>
    </section>
  {/if}

  </div>{/if}
  {#if visited.includes('projects')}<div id="settings-projects" tabindex="-1" class="settings-group" hidden={selectedSection !== 'projects'}>
  <!-- Issue #41: local alias/merge management for the project dimension -->
  <ProjectManagement />

  <!-- Issue #162: user-triggered history rebuild -->
  <HistoryManagement />

  <section>
    <h2 class="text-sm font-semibold uppercase tracking-wider text-ink-muted mb-2">History archive</h2>
    <p class="text-xs text-ink-faint mb-3 max-w-3xl">
      Re-parses every archived session from its original transcript, so already-archived history
      picks up whatever the parser does differently today — for example, de-duplicating repeated
      rate-limit readings — then compacts the archive file to reclaim the space that frees. This
      rewrites the whole archive and can take several minutes on a large history. It never runs
      automatically. A session whose source transcript no longer exists on disk keeps its current
      stored copy rather than being touched, and it is safe to interrupt: anything already
      rewritten stays rewritten, and nothing not yet reached is changed.
    </p>
    <div class="bg-card border border-edge rounded-lg px-4 py-3 max-w-3xl">
      <div class="flex items-center gap-3 flex-wrap">
        <button
          onclick={confirmAndStartRebuild}
          disabled={rebuildStarting || rebuildInProgress}
          class="px-3 py-1.5 text-xs font-medium rounded-sm bg-card border border-edge hover:bg-(--row-hover) text-ink transition-colors disabled:opacity-50"
        >{rebuildInProgress ? 'Rebuilding…' : 'Rebuild history…'}</button>
        {#if rebuildInProgress}
          <button
            onclick={requestCancelRebuild}
            class="px-2 py-1 text-xs text-accent-chipfg hover:underline"
          >Cancel</button>
        {/if}
        {#if rebuildPhaseLabel}
          <span class="text-[11px] text-ink-faint">{rebuildPhaseLabel}</span>
        {/if}
      </div>
      {#if rebuildStatus.phase === 'running' && rebuildStatus.total > 0}
        <progress value={rebuildStatus.done} max={rebuildStatus.total} class="w-full h-1.5 mt-2"
        ></progress>
      {/if}
      {#if rebuildActionError}
        <p class="text-xs text-red-500 mt-2">{rebuildActionError}</p>
      {/if}
      {#if rebuildStatus.error}
        <p class="text-xs text-red-500 mt-2">{rebuildStatus.error}</p>
      {/if}
      {#if rebuildStatus.phase === 'complete' || rebuildStatus.phase === 'cancelled'}
        <div class="mt-3 pt-3 border-t border-edgerow text-[11px] text-ink-faint space-y-1">
          <p>
            {formatCount(rebuildStatus.sessions_reparsed)} re-parsed ·
            {formatCount(rebuildStatus.sessions_missing_transcript)} missing transcript ·
            {formatCount(rebuildStatus.sessions_failed)} failed
            {#if rebuildStatus.elapsed_ms !== null}
              · {Math.round(rebuildStatus.elapsed_ms / 1000)}s
            {/if}
          </p>
          <p>
            Rate-limit points: {formatCount(rebuildStatus.rate_limit_points_before)} →
            {formatCount(rebuildStatus.rate_limit_points_after)}
          </p>
          <p>
            Session content: {formatBytesLarge(rebuildStatus.session_json_bytes_before)} →
            {formatBytesLarge(rebuildStatus.session_json_bytes_after)}
          </p>
          <p>
            Total on disk (database + WAL): {formatBytesLarge(rebuildStatus.file_size_before)} →
            {formatBytesLarge(rebuildStatus.file_size_after)}
          </p>
        </div>
      {/if}
    </div>
  </section>

  </div>{/if}
  {#if visited.includes('alerts')}<div id="settings-alerts" tabindex="-1" class="settings-group" hidden={selectedSection !== 'alerts'}>
  <AmbientSettings onOpen={onAmbientEvidence} />
  <ProviderStatus active={active && selectedSection === 'alerts'} />
  <AttentionSettings />
  <WidgetSettings />

  </div>{/if}
  </div>
</div>
<style>
  .settings-layout { display: grid; grid-template-columns: 180px minmax(0, 1fr); }
  .settings-index { display: flex; flex-direction: column; gap: 4px; padding: 24px 12px; border-right: 1px solid var(--border); }
  .settings-index button { text-align: left; padding: 8px 12px; border-radius: 8px; color: var(--muted); }
  .settings-index button:hover, .settings-index button[aria-current] { background: var(--card); color: var(--text); }
  .settings-index button:focus-visible, .settings-select select:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .settings-select { display: none; }
  .settings-group { padding: 24px; }
  .settings-group:not(#settings-pricing) { max-width: 58rem; }
  .settings-group:not([hidden]) { display: flex; flex-direction: column; gap: 24px; }
  .settings-group[hidden] { display: none; }
  @media (max-width: 800px) {
    .settings-layout { grid-template-columns: minmax(0, 1fr); grid-template-rows: auto minmax(0, 1fr); }
    .settings-index { display: none; }
    .settings-select { display: flex; align-items: center; gap: 12px; padding: 12px 16px; border-bottom: 1px solid var(--border); }
    .settings-select select { background: var(--card); color: var(--text); border: 1px solid var(--border); border-radius: 8px; padding: 6px; }
    .settings-group { padding: 16px; }
  }
</style>
