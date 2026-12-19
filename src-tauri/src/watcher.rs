use crate::model::SessionSummary;
use crate::paths::normalized_path_key;
use crate::provider::{
    IncrementalProviderParser, ProviderAdapter, ProviderRegistry, ProviderSourceKind,
    ProviderSourceSet,
};
use crate::store::AppState;
use dashmap::DashMap;
use notify::{
    event::{ModifyKind, RenameMode},
    EventKind,
};
use notify_debouncer_full::{
    new_debouncer_opt,
    notify::{Config as NotifyConfig, RecommendedWatcher, RecursiveMode},
    DebounceEventResult, NoCache,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::AppHandle;

/// Opaque handle that keeps the debouncer alive. Dropping it stops the watcher.
pub struct WatcherHandle {
    _inner: Box<dyn std::any::Any + Send + Sync>,
    identity: Arc<()>,
}

impl WatcherHandle {
    #[cfg(test)]
    pub(crate) fn dummy_for_test() -> Self {
        Self {
            _inner: Box::new(()),
            identity: Arc::new(()),
        }
    }
}

/// A parser plus when it last saw activity. Each parser holds a full Session
/// accumulator (a second copy of the session besides AppState), so idle
/// entries are evicted; the only cost of eviction is one full re-parse if
/// that file ever changes again.
struct ParserSlot {
    parser: Box<dyn IncrementalProviderParser>,
    last_touch: Instant,
    transcript_identity: Option<String>,
}

impl ParserSlot {
    fn ensure_source_identity(
        &mut self,
        adapter: &dyn ProviderAdapter,
        path: &std::path::Path,
        kind: ProviderSourceKind,
        generation: Option<&str>,
    ) -> anyhow::Result<()> {
        let identity = generation.map(crate::transcript::generation_identity);
        if self.transcript_identity.as_deref() != identity {
            self.parser = adapter.incremental_parser(path.to_path_buf(), kind)?;
            self.transcript_identity = identity.map(str::to_owned);
        }
        Ok(())
    }
}

/// Idle parsers are dropped after this long without file activity.
const PARSER_IDLE_TTL: Duration = Duration::from_secs(30 * 60);

/// Starts a debounced recursive watcher on the given roots.
///
/// On Create/Modify of a *.jsonl file: get-or-insert a parser for the file's
/// harness, call parse_to_end(), and if the session is Some upsert it into
/// state and emit "session-updated".
///
/// On Remove: drop the parser, retain its durable history, mark its source
/// missing, and emit a refreshed "session-updated" summary.
pub fn start(
    app: AppHandle,
    state: Arc<AppState>,
    sources: ProviderSourceSet,
    session_index_path: PathBuf,
) -> anyhow::Result<WatcherHandle> {
    let identity = Arc::new(());
    let callback = event_handler(
        Arc::downgrade(&state),
        sources.clone(),
        session_index_path.clone(),
        identity.clone(),
        move |state, summary| crate::commands::emit_session_summary(&app, state, summary),
    );
    // Use `NoCache` instead of the platform default `FileIdMap` on Windows and
    // macOS: `FileIdMap::add_path` synchronously runs `WalkDir::follow_links(true)`
    // + `get_file_id` on every file under every watched root (and rescans on
    // dropped events), which stalls startup for tens of seconds on large trees.
    // `event_handler` already handles separate `RenameMode::From`/`To` and
    // `RenameMode::Both` events without a file-ID map (matching Linux's default).
    let mut debouncer = new_debouncer_opt::<_, RecommendedWatcher, NoCache>(
        Duration::from_millis(250),
        None,
        callback,
        NoCache::new(),
        NotifyConfig::default(),
    )
    .map_err(|e| anyhow::anyhow!("failed to create debouncer: {}", e))?;

    // Watch all roots using each provider's scoped watch targets. Skip targets
    // that don't exist yet — the user may not have a provider installed, or the
    // directory will be created later.
    let registry = ProviderRegistry::builtin();
    for source in sources.iter() {
        let root = source.root();
        if !root.exists() {
            tracing::info!("watch root {:?} does not exist yet, skipping", root);
            continue;
        }
        let targets = match registry.adapter(source.provider_id()) {
            Some(adapter) => adapter.watch_targets(root),
            None => vec![(root.to_path_buf(), RecursiveMode::Recursive)],
        };
        for (target, mode) in targets {
            if !target.exists() {
                tracing::info!("watch target {:?} does not exist yet, skipping", target);
                continue;
            }
            if let Err(e) = debouncer.watch(&target, mode) {
                tracing::warn!("could not watch {:?}: {}", target, e);
            }
        }
    }

    // Watch the directory containing the session index non-recursively. We can't
    // watch a single file directly across platforms — atomic renames replace the
    // inode and the watch is lost — so we watch the parent and filter in the callback.
    if let Some(index_parent) = session_index_path.parent() {
        if index_parent.exists() {
            if let Err(e) = debouncer.watch(index_parent, RecursiveMode::NonRecursive) {
                tracing::warn!(
                    "could not watch session-index parent {:?}: {}",
                    index_parent,
                    e
                );
            }
        }
    }

    Ok(WatcherHandle {
        _inner: Box::new(debouncer),
        identity,
    })
}

fn event_handler(
    state: std::sync::Weak<AppState>,
    sources: ProviderSourceSet,
    session_index_path: PathBuf,
    identity: Arc<()>,
    emit: impl Fn(&AppState, &SessionSummary) -> tauri::Result<()> + Send + 'static,
) -> impl FnMut(DebounceEventResult) + Send {
    let parsers: DashMap<PathBuf, ParserSlot> = DashMap::new();
    move |result| {
        let Some(state_cb) = state.upgrade() else {
            return;
        };
        let events = match result {
            Ok(evts) => evts,
            Err(errors) => {
                for e in errors {
                    tracing::warn!("watcher error: {}", e);
                }
                return;
            }
        };

        for event in events {
            let kind = event.kind;
            if matches!(kind, EventKind::Access(_)) {
                continue;
            }
            let is_rename_both =
                matches!(kind, EventKind::Modify(ModifyKind::Name(RenameMode::Both)));
            for (path_index, path) in event.paths.iter().enumerate() {
                // Dropping a debouncer only signals shutdown. Serialize this path's
                // observations, durable writes and events with source replacement.
                let installed = state_cb.watcher.lock().unwrap();
                if !installed
                    .as_ref()
                    .is_some_and(|handle| Arc::ptr_eq(&handle.identity, &identity))
                {
                    return;
                }
                // The session index lives next to the per-session files; handle it first
                // so we don't try to parse it as a rollout JSONL.
                // Use component-wise equality so mixed separators (notify on Windows
                // delivers backslash paths; PathBuf::join from a slash literal does not
                // normalize) still match.
                if paths_equivalent(path, session_index_path.as_path()) {
                    let started = Instant::now();
                    let names = crate::session_index::read(path);
                    let changed = crate::session_index::apply(&state_cb.sessions, &names);
                    state_cb.performance.record_backend(
                        "watcher.session_index_refresh",
                        started,
                        true,
                        std::collections::BTreeMap::from([
                            ("names".into(), names.len().to_string()),
                            ("changed".into(), changed.len().to_string()),
                        ]),
                    );
                    let mut overlay_batch = Vec::with_capacity(changed.len());
                    let mut changed_summaries = Vec::with_capacity(changed.len());
                    for id in changed {
                        if let Some(summary) = state_cb
                            .sessions
                            .get(&id)
                            .map(|entry| entry.summary.clone())
                        {
                            overlay_batch.push((id, summary.thread_name.clone()));
                            changed_summaries.push(summary);
                        }
                    }
                    if !overlay_batch.is_empty() {
                        // Issue #141 field regression: write `thread_name` straight from the
                        // resident summary instead of loading the full session from the ledger.
                        state_cb.persist_thread_name_overlay_batch(&overlay_batch);
                    }
                    for summary in &changed_summaries {
                        if let Err(e) = emit(&state_cb, summary) {
                            tracing::warn!("emit session-updated failed: {}", e);
                        }
                    }
                    continue;
                }

                let Some(source) = sources.resolve(path) else {
                    continue;
                };
                let provider_id = source.provider_id().clone();
                let source_kind = source.kind();
                let adapter = ProviderRegistry::builtin()
                    .adapter(&provider_id)
                    .expect("validated provider source has a registered adapter");
                let companion_transcript;
                let (path, removed) = if adapter.accepts_path(path) {
                    let removed = if is_rename_both {
                        path_index == 0
                    } else {
                        is_remove(&kind)
                    };
                    (path, removed)
                } else {
                    companion_transcript = adapter.transcript_for_companion(path);
                    let Some(transcript) = companion_transcript.as_ref() else {
                        continue;
                    };
                    if !transcript.is_file()
                        || sources.resolve(transcript).map(|owner| owner.provider_id())
                            != Some(&provider_id)
                    {
                        continue;
                    }
                    (transcript, false)
                };

                if removed {
                    // Bulk-scanned and idle-evicted files may not have a
                    // parser slot, so path ownership in AppState is the
                    // source of truth for removal.
                    let _ = parsers.remove(path);
                    if let Some(summary) = state_cb.mark_source_missing(path) {
                        if let Err(e) = emit(&state_cb, &summary) {
                            tracing::warn!("emit session-updated failed: {}", e);
                        }
                    }
                } else {
                    // Create or Modify — parse incrementally.
                    let transcript_before = crate::transcript::source_generation(path);
                    let mut entry = match parsers.entry(path.clone()).or_try_insert_with(
                        || -> anyhow::Result<ParserSlot> {
                            Ok(ParserSlot {
                                parser: adapter.incremental_parser(path.clone(), source_kind)?,
                                last_touch: Instant::now(),
                                transcript_identity: transcript_before
                                    .as_deref()
                                    .map(crate::transcript::generation_identity)
                                    .map(str::to_owned),
                            })
                        },
                    ) {
                        Ok(entry) => entry,
                        Err(error) => {
                            tracing::warn!(
                                "could not create '{}' parser for {:?}: {}",
                                provider_id,
                                path,
                                error
                            );
                            continue;
                        }
                    };
                    if let Err(error) = entry.ensure_source_identity(
                        adapter,
                        path,
                        source_kind,
                        transcript_before.as_deref(),
                    ) {
                        state_cb.record_transcript_observation(
                            state_cb.current_scan_generation(),
                            path,
                            None,
                        );
                        tracing::warn!("could not reset replaced source parser: {}", error);
                        continue;
                    }
                    entry.last_touch = Instant::now();

                    let parse_started = Instant::now();
                    let parse_result = entry.parser.parse_to_end();
                    let transcript_after = crate::transcript::source_generation(path);
                    let transcript_stamp = transcript_before.filter(|before| {
                        Some(before) == transcript_after.as_ref()
                            && entry.transcript_identity.as_deref()
                                == Some(crate::transcript::generation_identity(before))
                    });
                    state_cb.record_transcript_observation(
                        state_cb.current_scan_generation(),
                        path,
                        parse_result.as_ref().ok().and(transcript_stamp),
                    );
                    state_cb.performance.record_backend(
                        "watcher.incremental_parse",
                        parse_started,
                        parse_result.is_ok(),
                        std::collections::BTreeMap::from([
                            ("harness".into(), provider_id.as_str().into()),
                            // Corpus size makes cost-vs-corpus scaling
                            // measurable inside a single recording.
                            ("corpus".into(), state_cb.sessions.len().to_string()),
                        ]),
                    );
                    match parse_result {
                        Ok(true) => {}
                        Ok(false) => continue,
                        Err(e) => {
                            tracing::warn!("parse error for {:?}: {}", path, e);
                            continue;
                        }
                    }

                    if let Some(session) = entry.parser.session() {
                        let reconciled = state_cb.reconcile_observed_session(path, session.clone());
                        let summary = SessionSummary::of(&reconciled.session);
                        if !state_cb.publish_watched_session(path, reconciled.session) {
                            continue;
                        }
                        if let Err(e) = emit(&state_cb, &summary) {
                            tracing::warn!("emit session-updated failed: {}", e);
                        }
                        if let Some(displaced) = reconciled.displaced {
                            if let Err(e) = emit(&state_cb, &SessionSummary::of(&displaced)) {
                                tracing::warn!("emit displaced session-updated failed: {}", e);
                            }
                        }
                    }
                }
            }
        }

        // Sweep idle parsers so long-running apps don't hold a second
        // copy of every session ever touched. AppState keeps the parsed
        // session; only the incremental byte-offset state is lost.
        parsers.retain(|_, slot| slot.last_touch.elapsed() < PARSER_IDLE_TTL);
    }
}

fn is_remove(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From))
    )
}

/// Path equality that's robust against separator differences, Windows verbatim
/// prefixes (`\\?\`), and Windows case insensitivity.
fn paths_equivalent(a: &std::path::Path, b: &std::path::Path) -> bool {
    normalized_path_key(a, true) == normalized_path_key(b, true)
}

#[cfg(test)]
mod tests {
    use super::paths_equivalent;
    use std::path::Path;

    #[test]
    fn retired_watcher_cannot_reconcile_publish_or_emit_after_source_reset() {
        use super::*;
        use crate::history_store::HistoryStore;
        use crate::provider::{codex_provider_id, ProviderSource};
        use notify_debouncer_full::DebouncedEvent;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout-synthetic.jsonl");
        std::fs::write(&path, "{\"type\":\"session_meta\",\"payload\":{\"id\":\"synthetic\",\"timestamp\":\"2026-01-01T00:00:00Z\"}}\n").unwrap();
        let history = Arc::new(HistoryStore::open(&dir.path().join("ledger.sqlite")).unwrap());
        let state = Arc::new(crate::store::isolated_test_state());
        state.set_history_ready(Some(history.clone()));
        let sources = ProviderSourceSet::try_new([ProviderSource::new(
            codex_provider_id(),
            dir.path().to_owned(),
            ProviderSourceKind::Live,
        )])
        .unwrap();
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let watcher = || {
            let identity = Arc::new(());
            let events = emitted.clone();
            let callback = event_handler(
                Arc::downgrade(&state),
                sources.clone(),
                dir.path().join("index.jsonl"),
                identity.clone(),
                move |_, summary| {
                    events.lock().unwrap().push(summary.source_availability);
                    Ok(())
                },
            );
            (
                WatcherHandle {
                    identity,
                    _inner: Box::new(()),
                },
                callback,
            )
        };
        let (old, mut retired) = watcher();
        let (new, mut current) = watcher();
        let event = |kind| {
            Ok(vec![DebouncedEvent::new(
                notify::Event::new(kind).add_path(path.clone()),
                Instant::now(),
            )])
        };
        let changed = EventKind::Modify(notify::event::ModifyKind::Any);
        let removed = EventKind::Remove(notify::event::RemoveKind::Any);
        *state.watcher.lock().unwrap() = Some(old);
        current(event(changed)); // Staged but not yet committed.
        state.replace_session_watcher(new);
        retired(event(changed)); // Delivered after the original handle was dropped.
        let key = "codex:thread:synthetic";
        assert_eq!(history.stats().unwrap().sessions, 0);
        assert!(state.sessions.is_empty());
        assert!(emitted.lock().unwrap().is_empty());

        current(event(changed));
        retired(event(removed));
        use crate::model::SourceAvailability::{Missing, Present};
        assert_eq!(
            history.load_one(key).unwrap().session.source_availability,
            Present
        );
        assert_eq!(
            state.sessions.get(key).unwrap().summary.source_availability,
            Present
        );
        current(event(removed));
        assert_eq!(*emitted.lock().unwrap(), [Present, Missing]);
    }

    #[test]
    fn replaced_parser_slot_resets_same_size_and_larger_sources_without_remove() {
        use crate::provider::{codex_provider_id, ProviderRegistry, ProviderSourceKind};
        use std::io::Write;
        for larger in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rollout-synthetic.jsonl");
            let header = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"synthetic\",\"timestamp\":\"2026-01-01T00:00:00Z\"}}\n";
            let user = |message: &str| {
                format!("{{\"type\":\"event_msg\",\"timestamp\":\"2026-01-01T00:00:01Z\",\"payload\":{{\"type\":\"user_message\",\"message\":\"{message}\"}}}}\n")
            };
            std::fs::write(&path, format!("{header}{}", user("alpha"))).unwrap();
            let adapter = ProviderRegistry::builtin()
                .adapter(&codex_provider_id())
                .unwrap();
            let before = crate::transcript::source_generation(&path).unwrap();
            let mut slot = super::ParserSlot {
                parser: adapter
                    .incremental_parser(path.clone(), ProviderSourceKind::Live)
                    .unwrap(),
                last_touch: std::time::Instant::now(),
                transcript_identity: Some(crate::transcript::generation_identity(&before).into()),
            };
            assert!(slot.parser.parse_to_end().unwrap());
            assert_eq!(
                slot.parser.session().unwrap().first_user_message.as_deref(),
                Some("alpha")
            );
            let partial = serde_json::json!({"type":"event_msg","timestamp":"2026-01-01T00:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":5,"total_tokens":5},"last_token_usage":{"input_tokens":5,"total_tokens":5}}}}).to_string();
            let mut replacement = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            replacement
                .write_all(format!("{header}{}", user("bravo")).as_bytes())
                .unwrap();
            if larger {
                replacement.write_all(partial.as_bytes()).unwrap();
            }
            replacement.persist(&path).unwrap();
            let after = crate::transcript::source_generation(&path).unwrap();
            slot.ensure_source_identity(adapter, &path, ProviderSourceKind::Live, Some(&after))
                .unwrap();
            assert!(slot.parser.parse_to_end().unwrap());
            assert_eq!(
                slot.parser.session().unwrap().first_user_message.as_deref(),
                Some("bravo")
            );
            assert_eq!(slot.parser.session().unwrap().tokens_total.total_tokens, 0);
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            if !larger {
                file.write_all(partial.as_bytes()).unwrap();
                assert!(!slot.parser.parse_to_end().unwrap());
            }
            file.write_all(b"\n").unwrap();
            let appended = crate::transcript::source_generation(&path).unwrap();
            slot.ensure_source_identity(adapter, &path, ProviderSourceKind::Live, Some(&appended))
                .unwrap();
            assert!(slot.parser.parse_to_end().unwrap());
            let session = slot.parser.session().unwrap();
            assert_eq!(session.first_user_message.as_deref(), Some("bravo"));
            assert_eq!(session.tokens_total.total_tokens, 5);
        }
    }

    /// The session-index watcher compares a notify event path against the
    /// configured path. On a UNC root with long-path support active, notify
    /// delivers the verbatim spelling while configuration carries the plain
    /// one; a prefix strip that is not UNC-aware turns the former into a
    /// relative-looking `UNC\server\share\…` and the comparison fails, so
    /// index changes go undetected.
    #[test]
    fn verbatim_unc_event_paths_match_their_plain_configured_form() {
        assert!(paths_equivalent(
            Path::new(r"\\?\UNC\server\share\.codex\sessions.json"),
            Path::new(r"\\server\share\.codex\sessions.json"),
        ));
    }

    #[test]
    fn verbatim_disk_event_paths_match_their_plain_configured_form() {
        assert!(paths_equivalent(
            Path::new(r"\\?\C:\Users\dev\.codex\sessions.json"),
            Path::new(r"C:\Users\dev\.codex\sessions.json"),
        ));
    }

    #[test]
    fn distinct_paths_still_compare_unequal() {
        assert!(!paths_equivalent(
            Path::new(r"\\?\UNC\server\share\.codex\sessions.json"),
            Path::new(r"\\server\other\.codex\sessions.json"),
        ));
    }

    #[test]
    fn rename_from_is_treated_as_remove_and_windows_paths_ignore_case() {
        use super::is_remove;
        use notify::{
            event::{ModifyKind, RemoveKind, RenameMode},
            EventKind,
        };
        assert!(is_remove(&EventKind::Remove(RemoveKind::File)));
        assert!(is_remove(&EventKind::Modify(ModifyKind::Name(
            RenameMode::From
        ))));
        assert!(!is_remove(&EventKind::Modify(ModifyKind::Name(
            RenameMode::To
        ))));
        #[cfg(windows)]
        assert!(paths_equivalent(
            Path::new(r"C:\Users\Dev\.codex\session_index.jsonl"),
            Path::new(r"c:\users\dev\.codex\session_index.jsonl"),
        ));
    }

    #[test]
    fn antigravity_watch_targets_exclude_worktrees_scratch_and_cache() {
        use crate::provider::{antigravity_provider_id, ProviderRegistry};
        use notify::RecursiveMode;

        let dir = tempfile::tempdir().unwrap();
        let brain = dir.path().join("brain");
        let conversations = dir.path().join("conversations");
        std::fs::create_dir_all(&brain).unwrap();
        std::fs::create_dir_all(&conversations).unwrap();
        std::fs::create_dir_all(dir.path().join("worktrees")).unwrap();
        std::fs::create_dir_all(dir.path().join("scratch")).unwrap();
        std::fs::create_dir_all(dir.path().join("cache")).unwrap();

        let adapter = ProviderRegistry::builtin()
            .adapter(&antigravity_provider_id())
            .unwrap();
        let targets = adapter.watch_targets(dir.path());
        assert_eq!(
            targets,
            vec![
                (brain.clone(), RecursiveMode::Recursive),
                (conversations, RecursiveMode::NonRecursive),
            ]
        );
        assert_eq!(
            adapter.watch_targets(&brain),
            vec![(brain, RecursiveMode::Recursive)]
        );
    }

    #[test]
    fn nocache_debouncer_delivers_create_modify_and_remove_events() {
        use super::*;
        use std::sync::mpsc;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nested").join("event.jsonl");
        // Create the nested directory before starting the watcher so Linux
        // inotify installs a watch on it before the file write races ahead.
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut debouncer = new_debouncer_opt::<_, RecommendedWatcher, NoCache>(
            Duration::from_millis(80),
            None,
            move |result: DebounceEventResult| {
                if let Ok(events) = result {
                    for event in events {
                        let _ = tx.send((event.kind, event.paths.clone()));
                    }
                }
            },
            NoCache::new(),
            NotifyConfig::default(),
        )
        .unwrap();
        debouncer
            .watch(dir.path(), RecursiveMode::Recursive)
            .unwrap();

        std::fs::write(&file, "first\n").unwrap();
        std::fs::write(&file, "first\nsecond\n").unwrap();
        let mut saw_write = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_write {
            if let Ok((kind, paths)) = rx.recv_timeout(Duration::from_millis(200)) {
                if matches!(kind, EventKind::Create(_) | EventKind::Modify(_))
                    && paths.iter().any(|path| paths_equivalent(path, &file))
                {
                    saw_write = true;
                }
            }
        }
        assert!(saw_write, "expected create or modify event with NoCache");

        std::fs::remove_file(&file).unwrap();
        let mut saw_remove = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_remove {
            if let Ok((kind, paths)) = rx.recv_timeout(Duration::from_millis(200)) {
                if is_remove(&kind) && paths.iter().any(|path| paths_equivalent(path, &file)) {
                    saw_remove = true;
                }
            }
        }
        assert!(saw_remove, "expected remove event with NoCache");
    }
}
