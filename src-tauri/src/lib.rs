// Cargo library tests do not inherit the application manifest. MSVC creates
// an adjacent test-executable manifest from this test-only linker directive.
#[cfg(all(test, target_os = "windows", target_env = "msvc"))]
#[used]
#[unsafe(link_section = ".drectve")]
static TEST_COMMON_CONTROLS: [u8; 168] = *b" \"/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'\" ";

pub mod action_contract;
mod action_executor;
mod action_guard_preflight;
#[cfg(windows)]
mod action_windows_privacy;
mod ambient;
mod antigravity_parser;
pub mod attention;
mod backup_discovery;
pub mod claude_parser;
pub mod commands;
pub mod config;
pub mod config_events;
mod context_evidence;
pub mod correlation;
pub mod diagnostics;
pub mod execution_board;
pub mod gemini_parser;
pub mod git_outcomes;
pub mod harness_integration;
pub mod headless;
pub mod history_store;
pub mod instructions;
pub mod integration_activity;
pub mod integration_status;
pub mod mcp_integration;
pub mod mcp_server;
pub mod memory;
pub mod model;
pub mod model_comparison;
pub mod parser;
pub mod paths;
pub mod performance;
pub mod project_identity;
pub mod provider;
pub mod provider_status;
pub mod query;
pub mod query_control;
mod query_desktop;
mod query_reports;
pub mod quota;
mod quota_account_alerts;
pub mod quota_accounts;
pub mod quota_live;
pub mod quota_store;
pub mod rates;
mod repeated_prompts;
pub mod report_cli;
mod report_output;
pub mod scan_cache;
pub mod scanner;
pub mod session_index;
pub mod speed;
mod stable_hash;
pub mod store;
pub mod telemetry;
pub mod tool_catalog;
pub mod tool_impact;
pub mod transcript;
mod transcript_navigation;
pub mod transcript_search;
mod transcript_view;
pub mod tray;
pub mod turn_receipts;
pub mod verify;
pub mod watcher;
mod widget;
pub mod workflow;

use commands::{
    add_defender_exclusions, apply_integration_change, approve_quota_account,
    cancel_history_rebuild, cancel_instruction_scan, change_organization_tag, change_quota_account,
    check_quota_alerts, check_quota_budgets, clear_session_project_override, compare_model_turns,
    compare_tool_impact, correlate_events, delete_saved_search, edit_record_bookmark,
    edit_session_annotation, export_performance_data, get_bundled_rates, get_config,
    get_history_rebuild_status, get_history_recovery_status, get_history_status,
    get_integration_status, get_live_quota_status, get_organization_recovery_state,
    get_organization_summaries, get_performance_live_status, get_performance_status,
    get_project_worktree_spend, get_provider_diagnostics, get_quota_config, get_quota_snapshots,
    get_rates, get_record_bookmarks, get_retention_status, get_scan_status, get_session_annotation,
    get_session_details, get_session_pricing, get_speed_report, get_subscription_usage,
    get_transcript_page, get_turn_receipt_status, get_widget_settings, get_widget_snapshot,
    get_workflow_report, identify_quota_account, list_external_events, list_instruction_files,
    list_organization_tags, list_providers, list_saved_searches, list_sessions,
    list_tool_impact_targets, merge_projects, open_instruction_file,
    open_integration_configuration, open_task_in_chatgpt, prepare_session_summary_export,
    preview_controlled_action, preview_history_purge, preview_integration_change,
    publish_activity_summary_export, publish_session_summary_export, publish_tool_dimension_export,
    purge_retained_history, read_instruction_file, reassign_session_project, rebuild_history,
    record_frontend_performance, record_workflow_measurement, recover_history,
    repair_turn_receipt_integrations, resolve_projects, resolve_retained_search_target,
    resolve_working_directories, retry_history_open, reveal_in_file_manager, save_search,
    scan_git_outcomes, search_across_session_content, search_session_content, sessions_in_ranges,
    set_config, set_project_alias, set_quota_config, set_rates, set_retention_policy,
    set_tray_totals, set_widget_settings, set_workflow_finding_suppression,
    test_integration_client, unmerge_project, write_export,
};
use config::Config;
use std::sync::Arc;
use std::time::Instant;
use store::AppState;
use tauri::Manager;
use tracing_subscriber::EnvFilter;

/// This crate's sole global allocator (see `memory.rs`'s doc comment for why
/// there can only be one, and why this replaces the `#[cfg(test)]`-only
/// counting allocator earlier probes used to define locally). Behavior is
/// identical to the default system allocator unless heap tracking is
/// explicitly enabled via `memory::configure_heap_tracking` — off by
/// default, matching every other opt-in in this app.
///
/// Do not add another `#[global_allocator]` anywhere in this crate or its
/// tests: a binary may declare at most one, and a second one — even a
/// `#[cfg(test)]`-only one, which is exactly how this crate had two before
/// this instrumentation unified them — fails the build with a "duplicate
/// lang item" error that does not point back at this line. If a probe needs
/// exact heap-byte deltas, drive this allocator via
/// `memory::configure_heap_tracking` and its raw accessors instead.
#[global_allocator]
static GLOBAL_ALLOCATOR: memory::TrackingAllocator = memory::TrackingAllocator;

pub fn run() {
    // Init tracing once. A second call would panic, so guard against hot-reload.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .try_init();

    let state: Arc<AppState> = Arc::new(AppState::new());
    let state_for_setup = state.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            get_organization_recovery_state,
            get_organization_summaries,
            get_session_annotation,
            edit_session_annotation,
            get_record_bookmarks,
            edit_record_bookmark,
            list_organization_tags,
            change_organization_tag,
            list_saved_searches,
            save_search,
            delete_saved_search,
            commands::get_curated_dataset,
            commands::export_curated_dataset,
            commands::export_offline_experiment,
            commands::get_offline_experiments,
            commands::get_offline_experiment,
            commands::preview_offline_experiment,
            commands::commit_offline_experiment,
            commands::preview_offline_import,
            commands::commit_offline_import,
            commands::remove_offline_experiment,
            commands::get_curated_candidates,
            commands::preview_curated_case,
            commands::commit_curated_case,
            commands::remove_curated_case,
            list_sessions,
            get_widget_settings,
            set_widget_settings,
            get_widget_snapshot,
            get_session_details,
            get_transcript_page,
            commands::get_repeated_prompts,
            commands::find_transcript_tool,
            commands::find_transcript_child,
            commands::get_execution_page,
            search_session_content,
            search_across_session_content,
            resolve_retained_search_target,
            get_session_pricing,
            get_subscription_usage,
            sessions_in_ranges,
            get_project_worktree_spend,
            list_tool_impact_targets,
            compare_tool_impact,
            compare_model_turns,
            get_scan_status,
            get_speed_report,
            get_config,
            commands::discover_backup_sessions,
            commands::cancel_backup_search,
            list_providers,
            resolve_working_directories,
            resolve_projects,
            set_project_alias,
            merge_projects,
            unmerge_project,
            reassign_session_project,
            clear_session_project_override,
            set_config,
            get_turn_receipt_status,
            get_integration_status,
            preview_integration_change,
            apply_integration_change,
            test_integration_client,
            open_integration_configuration,
            repair_turn_receipt_integrations,
            get_rates,
            get_bundled_rates,
            set_rates,
            reveal_in_file_manager,
            open_task_in_chatgpt,
            add_defender_exclusions,
            write_export,
            prepare_session_summary_export,
            publish_session_summary_export,
            publish_activity_summary_export,
            publish_tool_dimension_export,
            list_external_events,
            get_workflow_report,
            preview_controlled_action,
            record_workflow_measurement,
            set_workflow_finding_suppression,
            list_instruction_files,
            cancel_instruction_scan,
            read_instruction_file,
            open_instruction_file,
            correlate_events,
            scan_git_outcomes,
            set_tray_totals,
            get_performance_status,
            get_performance_live_status,
            record_frontend_performance,
            export_performance_data,
            get_provider_diagnostics,
            get_quota_snapshots,
            get_quota_config,
            set_quota_config,
            check_quota_alerts,
            commands::get_attention_status,
            commands::check_ambient_alerts,
            commands::get_ambient_status,
            commands::get_quota_budget_statuses,
            commands::set_attention_preferences,
            check_quota_budgets,
            get_live_quota_status,
            commands::get_provider_service_status,
            commands::set_provider_status_enabled,
            identify_quota_account,
            approve_quota_account,
            change_quota_account,
            get_history_status,
            get_history_recovery_status,
            recover_history,
            retry_history_open,
            get_retention_status,
            set_retention_policy,
            preview_history_purge,
            purge_retained_history,
            rebuild_history,
            cancel_history_rebuild,
            get_history_rebuild_status,
        ])
        .setup(move |app| {
            let setup_started = Instant::now();
            quota_accounts::LiveQuotaService::start(
                &state_for_setup.live_quota,
                app.handle().clone(),
            );
            let config_started = Instant::now();
            let config_result = Config::load();
            let config_loaded = config_result.is_ok();
            let config = config_result.unwrap_or_else(|e| {
                tracing::warn!("failed to load config: {}; using defaults", e);
                Config::default()
            });
            state_for_setup
                .provider_status
                .configure(config.provider_status_enabled);
            state_for_setup.performance.configure(
                config.performance_tracking_enabled,
                config.performance_log_max_mb,
            );
            memory::configure_heap_tracking(config.memory_heap_tracking_enabled);
            state_for_setup.performance.record_backend(
                "startup.config_load",
                config_started,
                config_loaded,
                Default::default(),
            );

            // Opens (and migrates, if needed) the durable history archive on
            // a background thread (#116). AppState starts `Pending`, so a
            // window can appear before a chained schema migration on an
            // existing install completes; `spawn_scan` and the ledger-backed
            // IPC commands wait on or check that readiness instead of
            // treating `Pending` like a permanently unavailable archive.
            // Dispatched after `performance.configure` above so every step's
            // instrumentation is captured even on a very fast (near-instant)
            // open.
            commands::spawn_history_open(app.handle().clone(), state_for_setup.clone());

            // Start the live watcher first so changes made during the initial
            // scan are not missed; store the handle so set_config can restart it.
            let (provider_sources, source_configuration_valid) = match config.provider_sources() {
                Ok(sources) => (sources, true),
                Err(error) => {
                    // Legacy configs could express overlapping ownership.
                    // Keep Settings reachable while declining all source
                    // access until the user saves a valid configuration.
                    tracing::error!(
                        "session source configuration is invalid; scanning is disabled: {}",
                        error
                    );
                    (provider::ProviderSourceSet::empty(), false)
                }
            };
            let watcher_started = Instant::now();
            let handle_result = watcher::start(
                app.handle().clone(),
                state_for_setup.clone(),
                provider_sources.clone(),
                config.session_index_path.clone(),
            );
            state_for_setup.performance.record_backend(
                "startup.session_watcher",
                watcher_started,
                handle_result.is_ok(),
                Default::default(),
            );
            let handle = handle_result?;
            *state_for_setup.watcher.lock().unwrap() = Some(handle);

            let config_watcher_started = Instant::now();
            match config_events::start(app.handle().clone(), state_for_setup.clone(), &config) {
                Ok(handle) => {
                    *state_for_setup.config_watcher.lock().unwrap() = Some(handle);
                    state_for_setup.performance.record_backend(
                        "startup.config_watcher",
                        config_watcher_started,
                        true,
                        Default::default(),
                    );
                }
                Err(error) => {
                    state_for_setup.performance.record_backend(
                        "startup.config_watcher",
                        config_watcher_started,
                        false,
                        Default::default(),
                    );
                    tracing::warn!("config watcher unavailable: {}", error);
                }
            }

            let tray_started = Instant::now();
            if let Err(error) = tray::start(app.handle(), &state_for_setup) {
                state_for_setup.performance.record_backend(
                    "startup.system_tray",
                    tray_started,
                    false,
                    Default::default(),
                );
                tracing::warn!("system tray unavailable: {}", error);
            } else {
                state_for_setup.performance.record_backend(
                    "startup.system_tray",
                    tray_started,
                    true,
                    Default::default(),
                );
            }

            // Restore only an explicitly enabled local widget.
            widget::restore_window(app.handle());

            // Bulk-load existing sessions on a background thread, emitting a
            // summary per parsed file. Keeping this out of setup means the
            // window is interactive immediately instead of after ~10s of
            // parsing on a large corpus.
            commands::spawn_scan(
                app.handle().clone(),
                state_for_setup.clone(),
                config,
                provider_sources,
                source_configuration_valid,
            );
            state_for_setup.performance.record_backend(
                "startup.setup",
                setup_started,
                true,
                Default::default(),
            );

            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<Arc<AppState>>();
                if state
                    .tray_available
                    .load(std::sync::atomic::Ordering::Acquire)
                    && window.hide().is_ok()
                {
                    api.prevent_close();
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running Tauri application");
}
