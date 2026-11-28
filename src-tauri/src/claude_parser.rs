//! Incremental parser for Claude Code session JSONL files
//! (`~/.claude/projects/<project>/<session-uuid>.jsonl`).
//!
//! Unlike Codex rollouts there is no `session_meta` envelope: every line is a
//! self-describing record (`user`, `assistant`, `system`, `custom-title`, …)
//! carrying `sessionId`, `timestamp`, `cwd`, and `version` fields. Assistant
//! records embed the Anthropic API message, including `message.usage`.
//!
//! Two invariants specific to this format:
//! - A streamed assistant message is written as several JSONL lines that share
//!   one `message.id` and repeat the same usage snapshot. Usage must be
//!   counted once per `message.id` or totals roughly double.
//! - Anthropic reports ordinary input, cache reads, and cache writes separately.
//!   `TokenTotals::input_tokens` includes all three, with cache reads and writes
//!   tracked as disjoint subsets. Cache writes can carry a further split between
//!   5-minute and 1-hour durations. Writes without duration evidence remain in
//!   the aggregate cache-write count.
//!
//! Subagent transcripts (`.../<session>/subagents/agent-<id>.jsonl`) carry
//! the PARENT session's `sessionId` on every record and mark everything
//! `isSidechain`. They are parsed as their own sessions — identified by the
//! file stem, linked via `parent_thread_id` — otherwise they'd collide with
//! (and clobber) the parent in the session map.

use crate::model::{
    storage_id_for_claude_subagent, storage_id_for_session, RecordedWorktree, Session,
    SourceAvailability, TokenHistoryPoint, TokenTotals, TurnStatus,
};
use crate::provider::claude_code_provider_id;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Max characters retained for per-turn prompt / agent-message previews.
const TURN_MESSAGE_LIMIT: usize = 500;

pub struct ClaudeSessionParser {
    pub session: Option<Session>,
    pub byte_offset: u64,
    pub file_path: PathBuf,
    /// True when this file is a subagent transcript (agent-*.jsonl or under
    /// a `subagents` directory): all its records are sidechain, and its
    /// `sessionId` names the parent session rather than this transcript.
    is_subagent: bool,
    /// Assistant `message.id`s whose usage has already been counted.
    seen_message_ids: HashSet<String>,
    /// Tool ids whose `tool_use` block has already been observed in streamed records.
    seen_tool_ids: HashSet<String>,
    /// uuid of the user prompt that opened the current turn.
    current_turn_id: Option<String>,
    /// Thread name seen before the session object existed.
    pending_thread_name: Option<String>,
    pending_tool_catalog: crate::tool_catalog::ToolCatalog,
    worktree_observation: Option<(DateTime<Utc>, RecordedWorktree)>,
}

impl ClaudeSessionParser {
    pub fn new(file_path: PathBuf) -> Self {
        let is_subagent = file_path.components().any(|c| c.as_os_str() == "subagents")
            || file_path
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("agent-"));
        Self {
            session: None,
            byte_offset: 0,
            file_path,
            is_subagent,
            seen_message_ids: HashSet::new(),
            seen_tool_ids: HashSet::new(),
            current_turn_id: None,
            pending_thread_name: None,
            pending_tool_catalog: Default::default(),
            worktree_observation: None,
        }
    }

    pub fn parse_to_end(&mut self) -> anyhow::Result<bool> {
        let file = std::fs::File::open(&self.file_path)?;
        if file.metadata()?.len() < self.byte_offset {
            self.reset_for_replaced_file();
        }
        let mut reader = BufReader::new(file);
        reader.seek(SeekFrom::Start(self.byte_offset))?;

        let mut updated = false;
        let mut line = Vec::new();

        loop {
            let start = self.byte_offset;
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }

            // A partial trailing line has no terminating newline — leave byte_offset at its start.
            if !line.ends_with(b"\n") {
                break;
            }

            self.byte_offset = start + n as u64;

            let trimmed = match std::str::from_utf8(&line) {
                Ok(line) => line.trim(),
                Err(error) => {
                    tracing::warn!("skipping non-UTF-8 line at offset {}: {}", start, error);
                    continue;
                }
            };
            if trimmed.is_empty() {
                continue;
            }

            match self.apply_line_without_refresh(trimmed) {
                Ok(()) => updated = true,
                Err(e) => tracing::warn!("skipping unparseable line at offset {}: {}", start, e),
            }
        }

        if updated {
            if let Some(session) = self.session.as_mut() {
                crate::telemetry::refresh_session(session);
            }
        }
        Ok(updated)
    }

    fn reset_for_replaced_file(&mut self) {
        self.session = None;
        self.byte_offset = 0;
        self.seen_message_ids.clear();
        self.seen_tool_ids.clear();
        self.current_turn_id = None;
        self.pending_thread_name = None;
        self.pending_tool_catalog = Default::default();
        self.worktree_observation = None;
    }

    pub fn apply_line(&mut self, line: &str) -> anyhow::Result<()> {
        self.apply_line_without_refresh(line)?;
        if let Some(session) = self.session.as_mut() {
            crate::telemetry::refresh_session(session);
        }
        Ok(())
    }

    fn apply_line_without_refresh(&mut self, line: &str) -> anyhow::Result<()> {
        let root: Value = serde_json::from_str(line)?;

        let record_type = root.get("type").and_then(Value::as_str).unwrap_or("");

        // Timestamp is absent on some record types (custom-title, last-prompt);
        // never fall back to "now" — only parsed timestamps move the clock.
        let timestamp: Option<DateTime<Utc>> = root
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok());

        // Metadata records can precede the timestamped record that
        // establishes identity, including the SDK's undated system init.
        if let Some(session) = self.session.as_mut() {
            session.tool_catalog.claude_record(record_type, &root);
        } else {
            self.pending_tool_catalog.claude_record(record_type, &root);
        }
        self.ensure_session(&root, timestamp);

        if let (Some(s), Some(ts)) = (self.session.as_mut(), timestamp) {
            if ts > s.last_event_at {
                s.last_event_at = ts;
            }
        }

        match record_type {
            "user" => {
                self.observe_worktree(&root, timestamp);
                self.handle_tool_results(&root, timestamp);
                self.handle_user(&root, timestamp);
            }
            "assistant" => {
                let worktree = self.observe_worktree(&root, timestamp);
                self.handle_assistant(&root, timestamp, worktree);
            }
            "custom-title" => {
                let title = root
                    .get("customTitle")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(title) = title {
                    match self.session.as_mut() {
                        Some(s) => s.thread_name = Some(title),
                        None => self.pending_thread_name = Some(title),
                    }
                }
            }
            "summary" => {
                // Continuation summaries; use as a name only when nothing better exists.
                let summary = root
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(summary) = summary {
                    match self.session.as_mut() {
                        Some(s) => {
                            if s.thread_name.is_none() {
                                s.thread_name = Some(summary);
                            }
                        }
                        None => {
                            if self.pending_thread_name.is_none() {
                                self.pending_thread_name = Some(summary);
                            }
                        }
                    }
                }
            }
            // queue-operation, attachment, system, mode, pr-link, last-prompt,
            // file-history-snapshot, progress, … carry no aggregate data.
            _ => {}
        }

        Ok(())
    }

    fn observe_worktree(
        &mut self,
        root: &Value,
        timestamp: Option<DateTime<Utc>>,
    ) -> RecordedWorktree {
        let (Some(session), Some(timestamp)) = (self.session.as_mut(), timestamp) else {
            return RecordedWorktree::default();
        };
        let is_inline_sidechain =
            !self.is_subagent && root.get("isSidechain").and_then(Value::as_bool) == Some(true);
        let can_carry = !is_inline_sidechain
            && self
                .worktree_observation
                .as_ref()
                .is_none_or(|(observed_at, _)| *observed_at <= timestamp);
        let mut context = self
            .worktree_observation
            .as_ref()
            .filter(|_| can_carry)
            .map(|(_, context)| context.clone())
            .unwrap_or_default();
        let cwd = root
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty());
        let branch_field = root.get("gitBranch");
        if let Some(cwd) = cwd {
            if context
                .cwd
                .as_deref()
                .is_some_and(|previous| previous != cwd)
            {
                // The observed branch of one checkout does not describe a different checkout.
                context.branch = None;
            }
            context.cwd = Some(cwd.to_owned());
        }
        if let Some(value) = branch_field {
            context.branch = value
                .as_str()
                .filter(|branch| !branch.trim().is_empty())
                .map(str::to_owned);
            if context.branch.is_some() {
                if let Some(history) = &mut session.claude_worktree_history {
                    history
                        .first_branch_at
                        .get_or_insert(session.tokens_history.len());
                }
            }
        }
        if can_carry && (cwd.is_some() || branch_field.is_some()) {
            self.worktree_observation = Some((timestamp, context.clone()));
        }
        context
    }

    /// Creates the Session lazily: the first record carrying a parseable
    /// timestamp establishes identity and started_at.
    fn ensure_session(&mut self, root: &Value, timestamp: Option<DateTime<Utc>>) {
        if self.session.is_some() {
            self.refresh_metadata(root);
            return;
        }
        let Some(started_at) = timestamp else {
            return;
        };

        let record_session_id = root
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let file_stem = self
            .file_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();

        // Subagent transcripts reuse the parent's sessionId; their agentId
        // is stable across source moves. Filename stems remain a fallback for
        // older transcripts that do not provide agentId.
        let (id, storage_id, parent_thread_id, source, subagent_id_is_path_fallback) = if self
            .is_subagent
        {
            let parent_thread_id = record_session_id;
            let provider_agent_id = root
                .get("agentId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let subagent_id_is_path_fallback = provider_agent_id.is_none();
            let agent_id = provider_agent_id.unwrap_or_else(|| file_stem.clone());
            let storage_id = parent_thread_id
                .as_deref()
                .map(|parent| storage_id_for_claude_subagent(parent, &agent_id))
                .unwrap_or_else(|| storage_id_for_session(&claude_code_provider_id(), &agent_id));
            (
                agent_id,
                storage_id,
                parent_thread_id,
                Some("subagent".to_owned()),
                subagent_id_is_path_fallback,
            )
        } else {
            let id = record_session_id.unwrap_or(file_stem);
            let storage_id = storage_id_for_session(&claude_code_provider_id(), &id);
            (id, storage_id, None, None, false)
        };
        if id.is_empty() {
            return;
        }

        self.session = Some(Session {
            id,
            storage_id,
            harness: claude_code_provider_id(),
            thread_name: self.pending_thread_name.take(),
            forked_from_id: None,
            parent_thread_id,
            agent_path: None,
            agent_nickname: None,
            file_path: self.file_path.to_string_lossy().into_owned(),
            gemini_source: None,
            source_availability: SourceAvailability::Present,
            lifecycle: crate::model::SessionLifecycle::Present,
            archived: false,
            started_at,
            last_event_at: started_at,
            working_directory: None,
            originator: None,
            source,
            subagent_id_is_path_fallback,
            history_mode: None,
            memory_mode: None,
            cli_version: None,
            model_provider: Some("anthropic".into()),
            model: None,
            service_tier: None,
            plan_type: None,
            credits_unlimited: None,
            credits_balance: None,
            context_window: None,
            latest_context_tokens: None,
            total_turns: 0,
            first_user_message: None,
            tokens_total: TokenTotals::default(),
            tokens_by_model: HashMap::new(),
            claude_worktree_history: Some(Default::default()),
            legacy_token_deltas: Default::default(),
            codex_usage_lineage: None,
            tokens_history: Vec::new(),
            rate_limits_history: Vec::new(),
            turns: Vec::new(),
            tool_catalog: std::mem::take(&mut self.pending_tool_catalog),
            tool_observations: Vec::new(),
            tool_metrics: Default::default(),
            tool_metrics_by_model: Default::default(),
            category_totals: Default::default(),
            optimization_findings: Vec::new(),
            project_key: None,
            project_label: None,
            project_provenance: None,
        });
        self.refresh_metadata(root);
    }

    /// Picks up cwd / CLI version / entrypoint from whichever record first
    /// carries them (most records repeat these fields).
    fn refresh_metadata(&mut self, root: &Value) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if s.working_directory.is_none() {
            s.working_directory = root
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
        }
        if s.cli_version.is_none() {
            s.cli_version = root
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        if s.originator.is_none() {
            s.originator = root
                .get("entrypoint")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
    }

    fn handle_user(&mut self, root: &Value, timestamp: Option<DateTime<Utc>>) {
        let Some(prompt) = extract_user_prompt(root, self.is_subagent) else {
            return;
        };
        let turn_id = root
            .get("uuid")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if turn_id.is_empty() {
            return;
        }

        let truncated: String = prompt.trim_end().chars().take(TURN_MESSAGE_LIMIT).collect();

        let Some(s) = self.session.as_mut() else {
            return;
        };

        // A new prompt closes the previous turn; a turn that never saw an
        // assistant response was interrupted before the agent replied.
        if let Some(prev_id) = self.current_turn_id.take() {
            if let Some(prev) = s.turns.iter_mut().find(|t| t.turn_id == prev_id) {
                if prev.status == TurnStatus::InProgress {
                    prev.status = TurnStatus::Aborted;
                }
            }
        }

        if s.first_user_message.is_none() {
            s.first_user_message = Some(truncated.chars().take(200).collect());
        }

        let index = s.turns.len() as u32 + 1;
        s.turns.push(crate::model::TurnInfo {
            turn_id: turn_id.clone(),
            index,
            started_at: timestamp,
            user_message: Some(truncated),
            ..Default::default()
        });
        self.current_turn_id = Some(turn_id);
    }

    fn handle_tool_results(&mut self, root: &Value, timestamp: Option<DateTime<Utc>>) {
        let Some(blocks) = root
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
        else {
            return;
        };
        let Some(session) = self.session.as_mut() else {
            return;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let call_id = block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let failed = block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || root
                    .get("toolUseResult")
                    .and_then(|result| result.get("is_error"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            let output_bytes = match block.get("content") {
                Some(Value::String(value)) => value.len() as u64,
                Some(value) => serialized_len(value),
                None => 0,
            };
            crate::telemetry::observe_result(
                &mut session.tool_observations,
                call_id,
                if failed {
                    crate::model::ToolOutcome::Failure
                } else {
                    crate::model::ToolOutcome::Success
                },
                None,
                timestamp,
                output_bytes,
            );
        }
    }

    fn handle_assistant(
        &mut self,
        root: &Value,
        timestamp: Option<DateTime<Utc>>,
        worktree: RecordedWorktree,
    ) {
        let Some(message) = root.get("message") else {
            return;
        };
        let model = message
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned);
        // "<synthetic>" is an error placeholder, not a real API call.
        if model.as_deref() == Some("<synthetic>") {
            return;
        }
        let is_sidechain = root
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // Streamed content blocks repeat the same message id with identical
        // usage — count only the first occurrence.
        let first_occurrence = !message_id.is_empty() && self.seen_message_ids.insert(message_id);

        let usage = message.get("usage");
        let service_tier = usage.and_then(|u| {
            let speed = u.get("speed").and_then(Value::as_str);
            match speed {
                Some(s) if s != "standard" => Some(s.to_owned()),
                _ => u
                    .get("service_tier")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            }
        });
        let last_agent_message = last_text_block(message);

        let tool_calls: Vec<(String, String, Value)> =
            if timestamp.is_some() && self.session.is_some() {
                message
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
                    .filter_map(|block| {
                        let id = block.get("id").and_then(Value::as_str)?;
                        if id.is_empty() || !self.seen_tool_ids.insert(id.to_owned()) {
                            return None;
                        }
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_owned();
                        let input = block.get("input").cloned().unwrap_or(Value::Null);
                        Some((id.to_owned(), name, input))
                    })
                    .collect()
            } else {
                Vec::new()
            };

        let Some(s) = self.session.as_mut() else {
            return;
        };

        if let Some(model) = &model {
            s.model = Some(model.clone());
        }
        if service_tier.is_some() {
            s.service_tier = service_tier.clone();
        }

        if let Some(ts) = timestamp {
            for (call_id, name, input) in tool_calls {
                crate::telemetry::observe_call(
                    &mut s.tool_observations,
                    crate::telemetry::ToolCallInput {
                        call_id,
                        turn_id: self.current_turn_id.clone(),
                        harness: claude_code_provider_id(),
                        model: model.clone(),
                        timestamp: ts,
                        name,
                        namespace: None,
                        arguments: &input,
                    },
                );
            }
        }

        if first_occurrence {
            if let Some(delta) = usage.map(usage_to_totals) {
                if totals_any_positive(&delta) {
                    add_token_totals(&mut s.tokens_total, &delta);
                    // input already folds in cache reads/writes, so this is
                    // the context fill of the latest call.
                    s.latest_context_tokens = Some(delta.input_tokens + delta.output_tokens);
                    if let Some(model) = &model {
                        let entry = s.tokens_by_model.entry(model.clone()).or_default();
                        add_token_totals(entry, &delta);
                    }
                    if let Some(ts) = timestamp {
                        if let Some(history) = &mut s.claude_worktree_history {
                            history.record(s.tokens_history.len(), worktree);
                        }
                        s.tokens_history.push(TokenHistoryPoint {
                            timestamp: ts,
                            model: model.clone(),
                            service_tier: service_tier.clone(),
                            request_input_tokens: Some(delta.input_tokens),
                            total_tokens: s.tokens_total.total_tokens,
                            delta: delta.clone(),
                        });
                    }
                    if let Some(tid) = &self.current_turn_id {
                        if let Some(turn) = s.turns.iter_mut().find(|t| &t.turn_id == tid) {
                            add_token_totals(&mut turn.tokens, &delta);
                        }
                    }
                }
            }
        }

        // Update the active turn's lifecycle regardless of usage dedup.
        if let Some(tid) = &self.current_turn_id {
            if let Some(turn) = s.turns.iter_mut().find(|t| &t.turn_id == tid) {
                if model.is_some() {
                    turn.model = model;
                }
                if service_tier.is_some() {
                    turn.service_tier = service_tier;
                }
                if turn.status == TurnStatus::InProgress {
                    turn.status = TurnStatus::Completed;
                    s.total_turns += 1;
                }
                if let Some(ts) = timestamp {
                    turn.completed_at = Some(ts);
                    if let Some(started) = turn.started_at {
                        turn.duration_ms = (ts - started).num_milliseconds().try_into().ok();
                    }
                }
                if !is_sidechain || self.is_subagent {
                    if let Some(text) = last_agent_message {
                        turn.last_agent_message = Some(text);
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct ByteCounter(u64);

impl Write for ByteCounter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buffer.len() as u64);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_len(value: &Value) -> u64 {
    let mut counter = ByteCounter::default();
    serde_json::to_writer(&mut counter, value)
        .map(|()| counter.0)
        .unwrap_or(0)
}

/// Returns the prompt text when a `user` record is a real human prompt:
/// not a tool result, not meta/caveat noise, not subagent (sidechain)
/// traffic, and not local slash-command echo. Inside a subagent transcript
/// every record is sidechain, so the filter is waived there.
pub(crate) fn extract_user_prompt(root: &Value, allow_sidechain: bool) -> Option<String> {
    if !allow_sidechain && root.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if root.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if root.get("toolUseResult").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let content = root.get("message")?.get("content")?;
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            if blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            {
                return None;
            }
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            texts.join("\n")
        }
        _ => return None,
    };
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<command-")
        || trimmed.starts_with("<local-command")
        || trimmed.starts_with("[Request interrupted")
        || trimmed.starts_with("Caveat:")
    {
        return None;
    }
    Some(text)
}

/// Truncated text of the last text block in an assistant message, if any.
fn last_text_block(message: &Value) -> Option<String> {
    let blocks = message.get("content")?.as_array()?;
    blocks
        .iter()
        .rev()
        .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|b| b.get("text").and_then(Value::as_str))
        .map(|t| t.trim().chars().take(TURN_MESSAGE_LIMIT).collect())
}

/// Maps Anthropic usage fields onto the viewer's Codex-style TokenTotals,
/// where cached input is a subset of input (see module docs).
fn usage_to_totals(usage: &Value) -> TokenTotals {
    let field = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let uncached_input = field("input_tokens");
    let cache_read = field("cache_read_input_tokens");
    let cache_creation = field("cache_creation_input_tokens");
    let split = cache_creation_split(usage, cache_creation);
    let output = field("output_tokens");
    let input = uncached_input + cache_read + cache_creation;
    TokenTotals {
        input_tokens: input,
        cached_input_tokens: cache_read,
        // A distinct subset of input_tokens from cached_input_tokens: never
        // add both a second time when pricing (see query::token_cost).
        cache_creation_input_tokens: cache_creation,
        cache_creation_5m_input_tokens: split.five_minutes,
        cache_creation_1h_input_tokens: split.one_hour,
        output_tokens: output,
        // Anthropic bills thinking as output and does not break it out.
        reasoning_output_tokens: 0,
        total_tokens: input + output,
    }
}

#[derive(Clone, Copy, Default)]
struct CacheCreationSplit {
    five_minutes: u64,
    one_hour: u64,
}

impl CacheCreationSplit {
    fn from_usage(usage: &Value) -> Option<Self> {
        let split = usage.get("cache_creation")?.as_object()?;
        let field = |key: &str| split.get(key).map_or(Some(0), Value::as_u64);
        Some(Self {
            five_minutes: field("ephemeral_5m_input_tokens")?,
            one_hour: field("ephemeral_1h_input_tokens")?,
        })
    }

    fn sum(self) -> Option<u64> {
        self.five_minutes.checked_add(self.one_hour)
    }
}

fn cache_creation_split(usage: &Value, writes: u64) -> CacheCreationSplit {
    if writes == 0 {
        return CacheCreationSplit::default();
    }

    let direct = CacheCreationSplit::from_usage(usage)
        .filter(|split| split.sum().is_some_and(|count| count <= writes));
    if let Some(split) = direct.filter(|split| split.sum() == Some(writes)) {
        return split;
    }

    // Advisor turns can report only the first message's split at the top
    // level. Use the nested breakdown when the ordinary message iterations
    // reconcile to the aggregate. Advisor-model usage has its own scope.
    message_iteration_cache_creation(usage)
        .filter(|split| split.sum() == Some(writes))
        .or(direct)
        .unwrap_or_default()
}

fn message_iteration_cache_creation(usage: &Value) -> Option<CacheCreationSplit> {
    let mut messages = usage
        .get("iterations")?
        .as_array()?
        .iter()
        .filter(|iteration| iteration.get("type").and_then(Value::as_str) == Some("message"));
    let first = CacheCreationSplit::from_usage(messages.next()?)?;
    messages.try_fold(first, |total, iteration| {
        let split = CacheCreationSplit::from_usage(iteration)?;
        Some(CacheCreationSplit {
            five_minutes: total.five_minutes.checked_add(split.five_minutes)?,
            one_hour: total.one_hour.checked_add(split.one_hour)?,
        })
    })
}

fn add_token_totals(dst: &mut TokenTotals, src: &TokenTotals) {
    *dst += src;
}

fn totals_any_positive(t: &TokenTotals) -> bool {
    t.input_tokens > 0
        || t.cached_input_tokens > 0
        || t.cache_creation_input_tokens > 0
        || t.output_tokens > 0
        || t.reasoning_output_tokens > 0
        || t.total_tokens > 0
}

pub fn parse_file(path: &Path) -> anyhow::Result<Option<Session>> {
    let mut p = ClaudeSessionParser::new(path.to_path_buf());
    p.parse_to_end()?;
    Ok(p.session)
}
