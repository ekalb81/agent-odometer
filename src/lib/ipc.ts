// Thin typed wrappers around @tauri-apps/api invoke + event.listen.
// All IPC between the Svelte frontend and Rust backend goes through this module.

import { Channel, invoke } from '@tauri-apps/api/core';
import type { AnnotationIdentity, AnnotationEdit, OrganizationSummary, SessionAnnotation, SavedSearch, SavedSearchDefinition, RecordBookmark, RecordBookmarkList } from './types';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import type { SummaryPricing } from './types';
import type { BackupDiscovery, BackupDiscoveryProgress } from './types';
import type { TranscriptPage, TranscriptRequest, ExecutionPage, TranscriptToolLookupRequest, TranscriptToolLookup, TranscriptChildLookupRequest, TranscriptChildLookup } from './types';
import type { AcrossTranscriptSearchRequest, AcrossTranscriptSearchPage, TranscriptSearchRequest, TranscriptSearchPage, TranscriptSearchTarget, RetainedSearchLanding } from './types';
import type { IntegrationClient, IntegrationScope, IntegrationChange, IntegrationCenterReport, IntegrationPreview, IntegrationApplyResult, IntegrationVerifyReport } from './types';
import type { SpeedQuery, SpeedReport } from './types';
import type { WorkflowReport, WorkflowRequest, FindingSuppressionEdit, ControlledActionDraft, ControlledActionPreview } from './types';
import type { Session, SessionSummary, RangeTotals, ScanStatus, HistoryStatus, HistoryRebuildStatus, Config, RateCard, ExternalEvent, CorrelationQuery, CorrelationResult, GitOutcome, PerformanceStatus, PerformanceLiveStatus, ToolImpactResult, ToolImpactTarget, ToolImpactTargetKind, InstructionInventory, InstructionScanProgress, InstructionContent, ProviderDescriptor, TurnReceiptIntegrationStatus, DefenderExclusionReceipt, SubscriptionUsageEntry, WorkingDirectoryInfo, DiagnosticsReport, ProjectInfo, QuotaSnapshot, QuotaConfigWire, QuotaAlert, QuotaBudgetCheck } from './types';

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

export function getWidgetSettings(): Promise<import('./types').WidgetSettings> { return invoke('get_widget_settings'); }
export function setWidgetSettings(revision: number, preferences: import('./types').WidgetPreferences): Promise<import('./types').WidgetSettings> { return invoke('set_widget_settings', { revision, preferences }); }
export function getWidgetSnapshot(): Promise<import('./types').WidgetSnapshot> { return invoke('get_widget_snapshot'); }
export function onWidgetSettingsUpdated(cb: (settings: import('./types').WidgetSettings) => void): Promise<UnlistenFn> { return listen<import('./types').WidgetSettings>('widget-settings-updated', event => cb(event.payload)); }
export function onWidgetSettingsError(cb: (message: string) => void): Promise<UnlistenFn> { return listen<string>('widget-settings-error', event => cb(event.payload)); }
export function onWidgetDataChanged(cb: () => void): Promise<UnlistenFn[]> { return Promise.all(['session-updated', 'session-removed', 'scan-progress', 'history-progress', 'live-quota-updated', 'config-updated'].map(name => listen(name, cb))); }

export function listSessions(): Promise<SessionSummary[]> {
  return invoke<SessionSummary[]>('list_sessions');
}

export function getWorkflowReport(request: WorkflowRequest): Promise<WorkflowReport> {
  return invoke<WorkflowReport>('get_workflow_report', { request });
}
export function recordWorkflowMeasurement(request: WorkflowRequest): Promise<WorkflowReport> {
  return invoke<WorkflowReport>('record_workflow_measurement', { request });
}
export function setWorkflowFindingSuppression(edit: FindingSuppressionEdit): Promise<void> {
  return invoke('set_workflow_finding_suppression', { edit });
}
/** Read-only proposal; no apply or undo action is exposed. */
export function previewControlledAction(action: ControlledActionDraft): Promise<ControlledActionPreview> {
  return invoke<ControlledActionPreview>('preview_controlled_action', {
    request: { contract_version: 1, action },
  });
}

/** Explicit private desktop reads; never called by export or MCP flows. */
export function getRecordBookmarks(sessionKey: string): Promise<RecordBookmarkList> { return invoke('get_record_bookmarks', { sessionKey }); }
export function editRecordBookmark(edit: RecordBookmark): Promise<RecordBookmark> { return invoke('edit_record_bookmark', { edit }); }
export function getOrganizationRecoveryState(): Promise<boolean> { return invoke('get_organization_recovery_state'); }
export function getOrganizationSummaries(keys: string[]): Promise<OrganizationSummary[]> {
  return invoke('get_organization_summaries', { keys });
}
export function getSessionAnnotation(identity: AnnotationIdentity): Promise<SessionAnnotation> {
  return invoke('get_session_annotation', { identity });
}
export function editSessionAnnotation(edit: AnnotationEdit): Promise<SessionAnnotation> {
  return invoke('edit_session_annotation', { edit });
}
export function listOrganizationTags(): Promise<string[]> { return invoke('list_organization_tags'); }
export function changeOrganizationTag(label: string, replacement: string | null): Promise<void> {
  return invoke('change_organization_tag', { label, replacement });
}
export function listSavedSearches(): Promise<SavedSearch[]> { return invoke('list_saved_searches'); }
export function saveSearch(id: number | null, revision: number, definition: SavedSearchDefinition): Promise<SavedSearch> {
  return invoke('save_search', { id, revision, definition });
}
export function deleteSavedSearch(id: number, revision: number): Promise<void> {
  return invoke('delete_saved_search', { id, revision });
}

export function getSpeedReport(query: SpeedQuery): Promise<SpeedReport> {
  return invoke<SpeedReport>('get_speed_report', { query });
}

export function getProjectWorktreeSpend(
  sessionIds: string[],
  range: { from: string | null; to: string | null },
  grouping: import('./types').WorktreeSpendGrouping,
): Promise<import('./types').ProjectWorktreeSpend> {
  return invoke('get_project_worktree_spend', { sessionIds, range, grouping });
}

/** Cumulative totals and category pricing proved in one durable snapshot for the full aggregate scope. */
export function getSessionPricing(sessionIds: string[], aggregateSessionIds?: string[]): Promise<Record<string, SummaryPricing>> {
  return invoke<Record<string, SummaryPricing>>('get_session_pricing', { sessionIds, aggregateSessionIds: aggregateSessionIds ?? sessionIds });
}

export function prepareSessionSummaryExport(request: import('./types').SessionSummaryExportRequest): Promise<import('./types').PreparedSessionSummaryExport> {
  return invoke('prepare_session_summary_export', { request });
}

/** Backend re-proves the prepared scope after the picker, then publishes atomically. */
export function publishSessionSummaryExport(prepared: import('./types').PreparedSessionSummaryExport, filename: string): Promise<boolean> {
  return invoke('publish_session_summary_export', { prepared, filename });
}

/** Rechecks every captured day and archive coverage after the native picker. */
export function publishActivitySummaryExport(request: import('./types').ActivitySummaryExportRequest, filename: string): Promise<boolean> {
  return invoke('publish_activity_summary_export', { request, filename });
}

/** Rechecks the complete dimension scope and serializes verified rows in Rust. */
export function publishToolDimensionExport(request: import('./types').ToolDimensionExportRequest, filename: string): Promise<boolean> {
  return invoke('publish_tool_dimension_export', { request, filename });
}

/** Full session (turns + token history) for the detail drawer. */
export function getSessionDetails(sessionId: string): Promise<Session | null> {
  return invoke<Session | null>('get_session_details', { sessionId });
}

/** Explicit source inspection; never called by list, pricing, diagnostics or MCP flows. */
export function getTranscriptPage(request: TranscriptRequest): Promise<TranscriptPage> {
  return invoke<TranscriptPage>('get_transcript_page', { request });
}
/** Explicit desktop-only report for one project. Prompt examples remain ephemeral. */
export function getRepeatedPrompts(request: import('./types').RepeatedPromptsRequest): Promise<import('./types').RepeatedPromptsReport> {
  return invoke('get_repeated_prompts', { request });
}

export function findTranscriptTool(request: TranscriptToolLookupRequest): Promise<TranscriptToolLookup> {
  return invoke('find_transcript_tool', { request });
}

export function findTranscriptChild(request: TranscriptChildLookupRequest): Promise<TranscriptChildLookup> {
  return invoke('find_transcript_child', { request });
}

/** Explicit bounded execution metadata; source bodies remain in Rust. */
export function getExecutionPage(request: TranscriptRequest): Promise<ExecutionPage> {
  return invoke<ExecutionPage>('get_execution_page', { request });
}

/** Opt-in bounded content search; query and snippets remain ephemeral. */
export function searchSessionContent(request: TranscriptSearchRequest): Promise<TranscriptSearchPage> {
  return invoke<TranscriptSearchPage>('search_session_content', { request });
}

/** Resolve a retained field by its lineage and snapshot, never a nearby turn. */
export function searchAcrossSessionContent(request: AcrossTranscriptSearchRequest): Promise<AcrossTranscriptSearchPage> {
  return invoke<AcrossTranscriptSearchPage>('search_across_session_content', { request });
}

export function resolveRetainedSearchTarget(target: TranscriptSearchTarget): Promise<RetainedSearchLanding> {
  return invoke<RetainedSearchLanding>('resolve_retained_search_target', { target });
}

/** Date-scoped rollups for all sessions, one result map per requested window.
 *  Bounds are inclusive UTC ISO strings; null = open bound. Sessions with no
 *  usage in a window are omitted from that window's map. */
export function sessionsInRanges(
  ranges: { from: string | null; to: string | null }[],
  sessionIds?: string[],
  aggregateSessionIds?: string[],
): Promise<Record<string, RangeTotals>[]> {
  return invoke<Record<string, RangeTotals>[]>('sessions_in_ranges', {
    ranges,
    sessionIds: sessionIds ?? null,
    aggregateSessionIds: aggregateSessionIds ?? sessionIds ?? null,
  });
}

export function compareUsagePeriods(
  ranges: { from: string; to: string }[],
  sessionIds: string[],
): Promise<Record<string, RangeTotals>[]> {
  return invoke<Record<string, RangeTotals>[]>('sessions_in_ranges', { ranges, sessionIds, includeRecordedModelCalls: true });
}

/** Most-recent provider-reported subscription-usage snapshot per harness.
 *  Omits harnesses with no rate-limit history (Claude Code transcripts, today). */
export function getSubscriptionUsage(): Promise<SubscriptionUsageEntry[]> {
  return invoke<SubscriptionUsageEntry[]>('get_subscription_usage');
}

export function compareModelTurns(
  from: string | null | undefined,
  to: string | null | undefined,
  sessionIds: string[],
): Promise<import('./types').ModelComparison> {
  return invoke('compare_model_turns', { query: { from, to, session_ids: sessionIds } });
}

export function listToolImpactTargets(
  from: string | null,
  to: string | null,
  sessionIds?: string[],
): Promise<ToolImpactTarget[]> {
  return invoke<ToolImpactTarget[]>('list_tool_impact_targets', {
    query: { from, to, session_ids: sessionIds ?? null },
  });
}

export function compareToolImpact(
  targetKind: ToolImpactTargetKind,
  targetKey: string,
  from: string | null,
  to: string | null,
  sessionIds?: string[],
): Promise<ToolImpactResult> {
  return invoke<ToolImpactResult>('compare_tool_impact', {
    query: {
      target_kind: targetKind,
      target_key: targetKey,
      from,
      to,
      session_ids: sessionIds ?? null,
    },
  });
}

/** Current bulk-scan progress (call once on mount, then follow events). */
export function getScanStatus(): Promise<ScanStatus> {
  return invoke<ScanStatus>('get_scan_status');
}

/** Current durable-history open/migration status (call once on mount, then follow events). */
export function getHistoryStatus(): Promise<HistoryStatus> {
  return invoke<HistoryStatus>('get_history_status');
}

export function getHistoryRecoveryStatus(): Promise<import('./types').HistoryRecoveryStatus> {
  return invoke('get_history_recovery_status');
}
export function recoverHistory(confirmation: string): Promise<import('./types').RecoveryReceipt> {
  return invoke('recover_history', { confirmation });
}
export function retryHistoryOpen(): Promise<void> {
  return invoke('retry_history_open');
}

export function getRetentionStatus(): Promise<import('./types').RetentionStatus> {
  return invoke('get_retention_status');
}
export function setRetentionPolicy(policy: import('./types').RetentionPolicy): Promise<import('./types').RetentionStatus> {
  return invoke('set_retention_policy', { policy });
}
export function previewHistoryPurge(): Promise<import('./types').PurgePreview> {
  return invoke('preview_history_purge');
}
export function purgeRetainedHistory(revision: string, confirmation: string): Promise<import('./types').PurgeResult> {
  return invoke('purge_retained_history', { revision, confirmation });
}

/** Issue #162: starts the history rebuild (re-parse every archived session
 *  from its transcript, then VACUUM and checkpoint the WAL back down —
 *  issue #167) on a background thread. Rejects if one is already running.
 *  Progress arrives via getHistoryRebuildStatus / onHistoryRebuildProgress,
 *  not this call's return value — call the frontend's own confirmation
 *  before this, not after. */
export function rebuildHistory(): Promise<void> {
  return invoke<void>('rebuild_history');
}

/** Requests that a running rebuildHistory stop before its next session.
 *  Everything already durably written stays written. No-op if none is
 *  running. */
export function cancelHistoryRebuild(): Promise<void> {
  return invoke<void>('cancel_history_rebuild');
}

/** Current history-rebuild status (call once on mount, then follow events). */
export function getHistoryRebuildStatus(): Promise<HistoryRebuildStatus> {
  return invoke<HistoryRebuildStatus>('get_history_rebuild_status');
}

/** Windows only: opens the UAC flow to exclude session folders from Defender scanning. */
export function addDefenderExclusions(): Promise<DefenderExclusionReceipt> {
  return invoke<DefenderExclusionReceipt>('add_defender_exclusions');
}

export function getConfig(): Promise<Config> {
  return invoke<Config>('get_config');
}

export function discoverBackupSessions(onProgress: (status: BackupDiscoveryProgress) => void) {
  const channel = new Channel(onProgress);
  return {
    result: invoke<BackupDiscovery | null>('discover_backup_sessions', { onProgress: channel }),
    cancel: () => invoke<void>('cancel_backup_search', { id: channel.id }),
  };
}

/** Registered providers with display names and capability flags. */
export function listProviders(): Promise<ProviderDescriptor[]> {
  return invoke<ProviderDescriptor[]>('list_providers');
}

/** On-demand provider-registry diagnostics report (issue #39): capability
 *  flags, roots, discovery/parse/cache counters, ledger health, pricing
 *  coverage, retention risk, and quota status, per provider. Local paths are
 *  included for on-screen display; redact before exporting (see
 *  lib/diagnosticsExport.ts). Not fetched automatically on startup. */
export function getProviderDiagnostics(): Promise<DiagnosticsReport> {
  return invoke<DiagnosticsReport>('get_provider_diagnostics');
}

export function resolveWorkingDirectories(): Promise<WorkingDirectoryInfo[]> {
  return invoke<WorkingDirectoryInfo[]>('resolve_working_directories');
}

/** Every registered provider's current quota snapshot (issue #43),
 *  transcript-derived. Always one entry per provider — "no data" is always
 *  an explicit `unavailable` reason, never an absent row. */
export function getQuotaSnapshots(): Promise<QuotaSnapshot[]> {
  return invoke<QuotaSnapshot[]>('get_quota_snapshots');
}

/** Current soft-budget/notification configuration. */
export function getQuotaConfig(): Promise<QuotaConfigWire> {
  return invoke<QuotaConfigWire>('get_quota_config');
}

/** Replaces the whole soft-budget/notification configuration. */
export function setQuotaConfig(config: QuotaConfigWire): Promise<QuotaConfigWire> {
  return invoke<QuotaConfigWire>('set_quota_config', { config });
}

/** Recomputes quota against configured soft budgets and returns any newly
 *  crossed thresholds (already deduplicated/reset-aware/quiet-hours-gated
 *  server-side — see quota.rs::evaluate_alerts). Safe to poll. */
export function checkQuotaAlerts(): Promise<QuotaAlert[]> {
  return invoke<QuotaAlert[]>('check_quota_alerts');
}

/** One backend-owned budget evaluation and its newly crossed alerts. */
export function checkQuotaBudgets(): Promise<QuotaBudgetCheck> {
  return invoke<QuotaBudgetCheck>('check_quota_budgets');
}

/** Every resolved project (#41), after local alias/merge/split overrides —
 *  the one map every project-scoped surface (grid label/grouping, cards,
 *  export) joins a session's `project_key` against. Fetch-once-until-refreshed,
 *  like `resolveWorkingDirectories`: overrides change rarely. */
export function resolveProjects(): Promise<ProjectInfo[]> {
  return invoke<ProjectInfo[]>('resolve_projects');
}

/** Sets (`label`) or clears (`null`) a local display-label alias for a project. */
export function setProjectAlias(projectKey: string, displayLabel: string | null): Promise<void> {
  return invoke<void>('set_project_alias', { projectKey, displayLabel });
}

/** Merges `sourceProjectKey` to display under `canonicalProjectKey`. Rejects a self-merge or a cycle. */
export function mergeProjects(sourceProjectKey: string, canonicalProjectKey: string): Promise<void> {
  return invoke<void>('merge_projects', { sourceProjectKey, canonicalProjectKey });
}

/** Reverses a previous `mergeProjects` call for `projectKey`. */
export function unmergeProject(projectKey: string): Promise<void> {
  return invoke<void>('unmerge_project', { projectKey });
}

/** Manually reassigns one session to `projectKey` (or, when `null`, splits it into a fresh
 *  standalone project). Returns the effective project key applied. */
export function reassignSessionProject(sessionKey: string, projectKey: string | null): Promise<string> {
  return invoke<string>('reassign_session_project', { sessionKey, projectKey });
}

/** Reverses a previous `reassignSessionProject` call for `sessionKey`. */
export function clearSessionProjectOverride(sessionKey: string): Promise<void> {
  return invoke<void>('clear_session_project_override', { sessionKey });
}

export function setConfig(config: Config): Promise<void> {
  return invoke<void>('set_config', { config });
}

export function listInstructionFiles(): Promise<InstructionInventory> {
  return invoke<InstructionInventory>('list_instruction_files');
}

export function cancelInstructionScan(): Promise<number> {
  return invoke<number>('cancel_instruction_scan');
}

export function readInstructionFile(path: string): Promise<InstructionContent> {
  return invoke<InstructionContent>('read_instruction_file', { path });
}

export function openInstructionFile(path: string): Promise<void> {
  return invoke<void>('open_instruction_file', { path });
}

export function getTurnReceiptStatus(): Promise<TurnReceiptIntegrationStatus> {
  return invoke<TurnReceiptIntegrationStatus>('get_turn_receipt_status');
}

export function getIntegrationStatus(scope: IntegrationScope, project: string | null): Promise<IntegrationCenterReport> {
  return invoke<IntegrationCenterReport>('get_integration_status', { scope, project });
}
export function previewIntegrationChange(client: IntegrationClient, scope: IntegrationScope, action: IntegrationChange, project: string | null): Promise<IntegrationPreview> {
  return invoke<IntegrationPreview>('preview_integration_change', { client, scope, action, project });
}
export function applyIntegrationChange(id: string): Promise<IntegrationApplyResult> {
  return invoke<IntegrationApplyResult>('apply_integration_change', { id });
}
export function testIntegrationClient(client: IntegrationClient, scope: IntegrationScope, project: string | null): Promise<IntegrationVerifyReport> {
  return invoke<IntegrationVerifyReport>('test_integration_client', { client, scope, project });
}
export function openIntegrationConfiguration(client: IntegrationClient, scope: IntegrationScope, project: string | null): Promise<void> {
  return invoke<void>('open_integration_configuration', { client, scope, project });
}

export function repairTurnReceiptIntegrations(): Promise<TurnReceiptIntegrationStatus> {
  return invoke<TurnReceiptIntegrationStatus>('repair_turn_receipt_integrations');
}

export function getRates(): Promise<RateCard> {
  return invoke<RateCard>('get_rates');
}

export function getBundledRates(): Promise<RateCard> {
  return invoke<RateCard>('get_bundled_rates');
}

export function setRates(rates: RateCard): Promise<RateCard> {
  return invoke<RateCard>('set_rates', { rates });
}

export function revealInFileManager(path: string): Promise<void> {
  return invoke<void>('reveal_in_file_manager', { path });
}

export function openTaskInChatGPT(sessionId: string): Promise<void> {
  return invoke<void>('open_task_in_chatgpt', { sessionId });
}

/** Opens a backend-owned native save dialog and writes only its selected path. */
export function writeExport(
  defaultName: string,
  format: 'csv' | 'json' | 'html' | 'svg',
  content: string,
): Promise<boolean> {
  return invoke<boolean>('write_export', { defaultName, format, content });
}

export function listExternalEvents(): Promise<ExternalEvent[]> {
  return invoke<ExternalEvent[]>('list_external_events');
}

export function correlateEvents(query: CorrelationQuery): Promise<CorrelationResult> {
  return invoke<CorrelationResult>('correlate_events', { query });
}

export function scanGitOutcomes(postWindowHours = 24): Promise<GitOutcome[]> {
  return invoke<GitOutcome[]>('scan_git_outcomes', { postWindowHours });
}

export interface TrayTotals {
  quota?: string;
  gemini_plan?: string;
  antigravity_usd?: string;
  provider?: string;
  recent?: string;
  tokens: string;
  codex_credits: string;
  codex_api_usd: string;
  claude_usd: string;
}

export function setTrayTotals(totals: TrayTotals): Promise<void> {
  return invoke<void>('set_tray_totals', { totals });
}

export function getPerformanceStatus(): Promise<PerformanceStatus> {
  return invoke<PerformanceStatus>('get_performance_status');
}

/** Live process/phase/database telemetry for `DiagnosticsPanel` (issue #163).
 *  Cheap to call while tracking is disabled (returns the `enabled: false`
 *  shape immediately, no sampling) — safe for the panel's slow poll. */
export function getPerformanceLiveStatus(): Promise<PerformanceLiveStatus> {
  return invoke<PerformanceLiveStatus>('get_performance_live_status');
}

export function recordFrontendPerformance(
  operation: string,
  durationMs: number,
  success: boolean,
  metadata: Record<string, string>,
): Promise<void> {
  return invoke<void>('record_frontend_performance', { operation, durationMs, success, metadata });
}

export function exportPerformanceData(format: 'jsonl' | 'csv'): Promise<boolean> {
  return invoke<boolean>('export_performance_data', { format });
}

export function onOpenSettings(cb: () => void): Promise<UnlistenFn> {
  return listen('open-settings', cb);
}

// ---------------------------------------------------------------------------
// Events  (Phase 3 will emit these from the watcher)
// ---------------------------------------------------------------------------

export function onSessionUpdated(cb: (session: SessionSummary) => void): Promise<UnlistenFn> {
  return listen<SessionSummary>('session-updated', (event) => cb(event.payload));
}

export function onSessionRemoved(cb: (sessionId: string) => void): Promise<UnlistenFn> {
  return listen<string>('session-removed', (event) => cb(event.payload));
}

export function onScanProgress(cb: (status: ScanStatus) => void): Promise<UnlistenFn> {
  return listen<ScanStatus>('scan-progress', (event) => cb(event.payload));
}

export function onHistoryProgress(cb: (status: HistoryStatus) => void): Promise<UnlistenFn> {
  return listen<HistoryStatus>('history-progress', (event) => cb(event.payload));
}

export function onHistoryRebuildProgress(
  cb: (status: HistoryRebuildStatus) => void,
): Promise<UnlistenFn> {
  return listen<HistoryRebuildStatus>('history-rebuild-progress', (event) => cb(event.payload));
}

export function onInstructionScanProgress(
  cb: (status: InstructionScanProgress) => void,
): Promise<UnlistenFn> {
  return listen<InstructionScanProgress>('instruction-scan-progress', (event) => cb(event.payload));
}

/** Fresh inventory from a background rescan behind a stale-while-revalidate read. */
export function onInstructionInventoryUpdated(
  cb: (inventory: InstructionInventory) => void,
): Promise<UnlistenFn> {
  return listen<InstructionInventory>('instruction-inventory-updated', (event) => cb(event.payload));
}

/** Terminal failure of a background rescan (never emitted for cancellations). */
export function onInstructionInventoryError(cb: (error: string) => void): Promise<UnlistenFn> {
  return listen<string>('instruction-inventory-error', (event) => cb(event.payload));
}

export function onRatesUpdated(cb: (rates: RateCard) => void): Promise<UnlistenFn> {
  return listen<RateCard>('rates-updated', (event) => cb(event.payload));
}

export function onConfigUpdated(cb: (config: Config) => void): Promise<UnlistenFn> {
  return listen<Config>('config-updated', (event) => cb(event.payload));
}

export function onConfigEvent(cb: (event: ExternalEvent) => void): Promise<UnlistenFn> {
  return listen<ExternalEvent>('config-event', (event) => cb(event.payload));
}

export function getCuratedDataset(): Promise<import('./types').CuratedDataset> { return invoke('get_curated_dataset'); }
export function getCuratedCandidates(sessionKey: string, cursor: import('./types').TranscriptCursor | null): Promise<import('./types').CuratedCandidates> { return invoke('get_curated_candidates', { sessionKey, cursor }); }
export function previewCuratedCase(request: import('./types').CuratedRequest): Promise<import('./types').CuratedPreview> { return invoke('preview_curated_case', { request }); }
export function commitCuratedCase(token: string, reviewed: boolean): Promise<import('./types').CuratedDataset> { return invoke('commit_curated_case', { token, reviewed }); }
export function removeCuratedCase(caseId: number, revision: number): Promise<import('./types').CuratedDataset> { return invoke('remove_curated_case', { caseId, revision }); }

export function getOfflineExperiments(): Promise<import('./types').ExperimentHeader[]> { return invoke('get_offline_experiments'); }
export function getOfflineExperiment(id: number): Promise<import('./types').ExperimentReport> { return invoke('get_offline_experiment', { id }); }
export function previewOfflineExperiment(request: import('./types').FreezeRequest): Promise<import('./types').FreezePreview> { return invoke('preview_offline_experiment', { request }); }
export function commitOfflineExperiment(token: string, reviewed: boolean): Promise<import('./types').ExperimentReport> { return invoke('commit_offline_experiment', { token, reviewed }); }
export function previewOfflineImport(request: import('./types').ImportRequest): Promise<import('./types').ImportPreview> { return invoke('preview_offline_import', { request }); }
export function commitOfflineImport(token: string, reviewed: boolean): Promise<import('./types').ExperimentReport> { return invoke('commit_offline_import', { token, reviewed }); }
export function removeOfflineExperiment(id: number, revision: number): Promise<void> { return invoke('remove_offline_experiment', { id, revision }); }

export function exportCuratedDataset(revision: number, digest: string): Promise<boolean> { return invoke('export_curated_dataset', { revision, digest }); }
export function exportOfflineExperiment(id: number, revision: number, digest: string): Promise<boolean> { return invoke('export_offline_experiment', { id, revision, digest }); }

/** Public status has no authority over usage, pricing, quota, or budget data. */
export function getProviderServiceStatus(): Promise<import('./types').ProviderServiceStatusSnapshot> {
  return invoke('get_provider_service_status');
}
export function setProviderStatusEnabled(enabled: boolean): Promise<Config> {
  return invoke('set_provider_status_enabled', { enabled });
}
export function getAttentionStatus(): Promise<import('./types').AttentionSnapshot> { return invoke('get_attention_status'); }
export function setAttentionPreferences(preferences: import('./types').AttentionPreferences): Promise<import('./types').AttentionPreferences> { return invoke('set_attention_preferences', { preferences }); }

export function checkAmbientAlerts(): Promise<import("./types").AmbientSnapshot> { return invoke("check_ambient_alerts"); }
export function getQuotaBudgetStatuses(): Promise<import("./types").QuotaBudgetCheck> { return invoke("get_quota_budget_statuses"); }

export function onTrayProviderSelected(cb: (provider: string) => void): Promise<UnlistenFn> { return listen<string>("tray-provider-selected", event => cb(event.payload)); }

export function getAmbientStatus(): Promise<import("./types").AmbientSnapshot> { return invoke("get_ambient_status"); }
export function onQuotaPolicyUpdated(cb: () => void): Promise<UnlistenFn> { return listen("quota-policy-updated", cb); }
export function getLiveQuotaStatus(): Promise<import("./liveQuota").LiveQuotaStatus> { return invoke("get_live_quota_status"); }
export function onLiveQuotaUpdated(cb: () => void): Promise<UnlistenFn> { return listen("live-quota-updated", cb); }
