use crate::model::{
    storage_id_for_session, LegacyTokenDelta, RateLimitSnapshotPoint, RateLimitWindow, Session,
    SourceAvailability, TokenHistoryPoint, TokenTotals, TurnStatus,
};
use crate::provider::codex_provider_id;
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub struct SessionParser {
    pub session: Option<Session>,
    pub byte_offset: u64,
    pub current_model: Option<String>,
    pub current_service_tier: Option<String>,
    pub current_turn_id: Option<String>,
    pub file_path: PathBuf,
    pub archived: bool,
    seen_tool_ids: HashSet<String>,
    // Only the historical identity calculation uses these pre-schema-17 counters.
    legacy_reported: TokenTotals,
    legacy_attributed: TokenTotals,
}

/// Max characters retained for per-turn prompt / agent-message previews.
const TURN_MESSAGE_LIMIT: usize = 500;

impl SessionParser {
    pub fn new(file_path: PathBuf, archived: bool) -> Self {
        Self {
            session: None,
            byte_offset: 0,
            current_model: None,
            current_service_tier: None,
            current_turn_id: None,
            file_path,
            archived,
            seen_tool_ids: HashSet::new(),
            legacy_reported: TokenTotals::default(),
            legacy_attributed: TokenTotals::default(),
        }
    }

    pub fn parse_to_end(&mut self) -> anyhow::Result<bool> {
        let file = std::fs::File::open(&self.file_path)
            .with_context(|| format!("opening {:?}", self.file_path))?;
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
        self.current_model = None;
        self.current_service_tier = None;
        self.current_turn_id = None;
        self.seen_tool_ids.clear();
        self.legacy_reported = TokenTotals::default();
        self.legacy_attributed = TokenTotals::default();
    }

    pub fn apply_line(&mut self, line: &str) -> anyhow::Result<()> {
        self.apply_line_without_refresh(line)?;
        if let Some(session) = self.session.as_mut() {
            crate::telemetry::refresh_session(session);
        }
        Ok(())
    }

    fn apply_line_without_refresh(&mut self, line: &str) -> anyhow::Result<()> {
        // Fast path: non-tool response_item records and compacted records account
        // for the vast majority of bytes in a rollout file. When the line has the
        // exact leading shape Codex writes — {"timestamp":"<ts>","type":"<t>"
        // — we can extract the timestamp and skip the full JSON parse entirely.
        // These lines must still advance last_event_at, hence the extraction.
        if let Some(ts) = fast_skip_timestamp(line) {
            let last_event_at: DateTime<Utc> = ts.parse().unwrap_or_else(|_| Utc::now());
            if let Some(s) = self.session.as_mut() {
                if last_event_at > s.last_event_at {
                    s.last_event_at = last_event_at;
                }
            }
            return Ok(());
        }

        let mut root: Value = serde_json::from_str(line)?;

        let timestamp_str = root
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let last_event_at: DateTime<Utc> = timestamp_str.parse().unwrap_or_else(|_| Utc::now());

        if let Some(s) = self.session.as_mut() {
            if last_event_at > s.last_event_at {
                s.last_event_at = last_event_at;
            }
        }

        let event_type = root
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        // Inspect only tool calls/results; all other response items are ignored.
        if event_type == "response_item" {
            self.handle_response_item(&root["payload"], last_event_at);
            return Ok(());
        }

        let payload = root
            .get_mut("payload")
            .map(Value::take)
            .unwrap_or(Value::Null);

        match event_type.as_str() {
            "session_meta" => self.handle_session_meta(payload, last_event_at)?,
            "turn_context" => self.handle_turn_context(payload)?,
            "event_msg" => self.handle_event_msg(payload, last_event_at)?,
            _ => {}
        }

        Ok(())
    }

    fn handle_response_item(&mut self, payload: &Value, timestamp: DateTime<Utc>) {
        let item_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
        match item_type {
            "function_call" | "custom_tool_call" => {
                let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
                if call_id.is_empty() || !self.seen_tool_ids.insert(call_id.to_owned()) {
                    return;
                }
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let arguments = if item_type == "custom_tool_call" {
                    payload.get("input").cloned().unwrap_or(Value::Null)
                } else {
                    payload
                        .get("arguments")
                        .and_then(Value::as_str)
                        .and_then(|raw| serde_json::from_str(raw).ok())
                        .unwrap_or(Value::Null)
                };
                if let Some(session) = self.session.as_mut() {
                    crate::telemetry::observe_call(
                        &mut session.tool_observations,
                        crate::telemetry::ToolCallInput {
                            call_id: call_id.to_owned(),
                            turn_id: self.current_turn_id.clone(),
                            harness: codex_provider_id(),
                            model: self.current_model.clone(),
                            timestamp,
                            name: name.to_owned(),
                            namespace: match payload.get("namespace") {
                                None | Some(Value::Null) => None,
                                Some(namespace) => Some(namespace.as_str().unwrap_or_default()),
                            },
                            arguments: &arguments,
                        },
                    );
                }
            }
            "function_call_output" | "custom_tool_call_output" => {
                let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
                let output = payload.get("output").unwrap_or(&Value::Null);
                let failed = payload.get("status").and_then(Value::as_str) == Some("failed")
                    || tool_output_failed(output);
                if let Some(session) = self.session.as_mut() {
                    crate::telemetry::observe_result(
                        &mut session.tool_observations,
                        call_id,
                        if failed {
                            crate::model::ToolOutcome::Failure
                        } else {
                            crate::model::ToolOutcome::Success
                        },
                        None,
                        Some(timestamp),
                        serialized_len(output),
                    );
                }
            }
            _ => {
                if let Some(session) = self.session.as_mut() {
                    session.tool_catalog.codex_response(item_type, payload);
                }
            }
        }
    }

    fn handle_session_meta(
        &mut self,
        payload: Value,
        last_event_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let id = payload
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        // If we've already built a Session from a prior session_meta event in
        // this file, do NOT recreate it — Codex Desktop emits session_meta
        // again on resume / re-open within the same rollout file, and
        // recreating the Session here would wipe tokens_by_model,
        // tokens_history, total_turns, etc. that we've accumulated. Refresh
        // only the identity/metadata fields that can legitimately change.
        if let Some(s) = self.session.as_mut() {
            if !id.is_empty() && s.id != id {
                tracing::warn!(
                    "session_meta id changed mid-file (was {}, now {}); keeping prior session state",
                    s.id, id
                );
            } else {
                s.tool_catalog.codex_dynamic_tools(&payload);
            }
            if let Some(name) = payload.get("thread_name").and_then(Value::as_str) {
                s.thread_name = Some(name.to_owned());
            }
            if let Some(cli) = payload.get("cli_version").and_then(Value::as_str) {
                s.cli_version = Some(cli.to_owned());
            }
            if let Some(value) = payload.get("forked_from_id").and_then(Value::as_str) {
                s.forked_from_id = Some(value.to_owned());
            }
            if let Some(value) = payload.get("parent_thread_id").and_then(Value::as_str) {
                s.parent_thread_id = Some(value.to_owned());
            }
            if let Some(value) = payload.get("agent_path").and_then(Value::as_str) {
                s.agent_path = Some(value.to_owned());
            }
            if let Some(value) = payload.get("agent_nickname").and_then(Value::as_str) {
                s.agent_nickname = Some(value.to_owned());
            }
            if let Some(value) = parse_session_source(&payload) {
                s.source = Some(value);
            }
            if let Some(value) = payload.get("history_mode").and_then(Value::as_str) {
                s.history_mode = Some(value.to_owned());
            }
            if let Some(value) = payload.get("memory_mode").and_then(Value::as_str) {
                s.memory_mode = Some(value.to_owned());
            }
            if last_event_at > s.last_event_at {
                s.last_event_at = last_event_at;
            }
            return Ok(());
        }

        let started_at: DateTime<Utc> = payload
            .get("timestamp")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("missing session_meta.payload.timestamp"))?
            .parse()
            .context("parsing session_meta timestamp")?;

        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let originator = payload
            .get("originator")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let source = parse_session_source(&payload);

        let cli_version = payload
            .get("cli_version")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let model_provider = payload
            .get("model_provider")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let thread_name = payload
            .get("thread_name")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let forked_from_id = payload
            .get("forked_from_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let parent_thread_id = payload
            .get("parent_thread_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let agent_path = payload
            .get("agent_path")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let agent_nickname = payload
            .get("agent_nickname")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let history_mode = payload
            .get("history_mode")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let memory_mode = payload
            .get("memory_mode")
            .and_then(Value::as_str)
            .map(str::to_owned);

        let mut tool_catalog = crate::tool_catalog::ToolCatalog::default();
        tool_catalog.codex_dynamic_tools(&payload);
        self.session = Some(Session {
            storage_id: storage_id_for_session(&codex_provider_id(), &id),
            id,
            harness: codex_provider_id(),
            thread_name,
            forked_from_id,
            parent_thread_id,
            agent_path,
            agent_nickname,
            file_path: self.file_path.to_string_lossy().into_owned(),
            gemini_source: None,
            source_availability: SourceAvailability::Present,
            lifecycle: crate::model::SessionLifecycle::Present,
            archived: self.archived,
            started_at,
            last_event_at,
            working_directory: cwd,
            originator,
            source,
            subagent_id_is_path_fallback: false,
            history_mode,
            memory_mode,
            cli_version,
            model_provider,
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
            legacy_token_deltas: Default::default(),
            tokens_history: Vec::new(),
            rate_limits_history: Vec::new(),
            turns: Vec::new(),
            tool_catalog,
            tool_observations: Vec::new(),
            tool_metrics: Default::default(),
            tool_metrics_by_model: Default::default(),
            category_totals: Default::default(),
            optimization_findings: Vec::new(),
            project_key: None,
            project_label: None,
            project_provenance: None,
        });

        Ok(())
    }

    fn handle_turn_context(&mut self, payload: Value) -> anyhow::Result<()> {
        let model = payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let turn_id = payload
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let reasoning_effort = payload
            .get("effort")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let collaboration_mode = payload
            .get("collaboration_mode")
            .and_then(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("mode").and_then(Value::as_str))
            })
            .map(str::to_owned);
        let explicit_service_tier = payload
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::to_owned);

        if let Some(m) = &model {
            self.current_model = Some(m.clone());
        }
        if let Some(t) = &turn_id {
            self.current_turn_id = Some(t.clone());
        }
        if let Some(tier) = &explicit_service_tier {
            self.current_service_tier = Some(tier.clone());
        }
        let service_tier = self.current_service_tier.clone();

        if let Some(s) = self.session.as_mut() {
            if let Some(m) = &model {
                s.model = Some(m.clone());
            }
            if service_tier.is_some() {
                s.service_tier = service_tier.clone();
            }
            if let Some(tid) = &turn_id {
                let idx = ensure_turn_index(s, tid);
                if model.is_some() {
                    s.turns[idx].model = model;
                }
                if reasoning_effort.is_some() {
                    s.turns[idx].reasoning_effort = reasoning_effort;
                }
                if collaboration_mode.is_some() {
                    s.turns[idx].collaboration_mode = collaboration_mode;
                }
                if service_tier.is_some() {
                    s.turns[idx].service_tier = service_tier;
                }
            }
        }

        Ok(())
    }

    fn handle_thread_settings(&mut self, payload: &Value) {
        let Some(settings) = payload.get("thread_settings") else {
            return;
        };
        let model = settings
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let service_tier = settings
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let reasoning_effort = settings
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let collaboration_mode = settings
            .get("collaboration_mode")
            .and_then(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("mode").and_then(Value::as_str))
            })
            .map(str::to_owned);

        if let Some(value) = &model {
            self.current_model = Some(value.clone());
        }
        self.current_service_tier = service_tier.clone();

        if let Some(session) = self.session.as_mut() {
            if model.is_some() {
                session.model = model;
            }
            session.service_tier = service_tier.clone();
            if let Some(turn_id) = &self.current_turn_id {
                let idx = ensure_turn_index(session, turn_id);
                session.turns[idx].service_tier = service_tier;
                if reasoning_effort.is_some() {
                    session.turns[idx].reasoning_effort = reasoning_effort;
                }
                if collaboration_mode.is_some() {
                    session.turns[idx].collaboration_mode = collaboration_mode;
                }
            }
        }
    }

    fn handle_event_msg(&mut self, payload: Value, event_ts: DateTime<Utc>) -> anyhow::Result<()> {
        let msg_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        match msg_type.as_str() {
            "task_started" => {
                let turn_id = payload
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(t) = &turn_id {
                    self.current_turn_id = Some(t.clone());
                }
                let cw = payload.get("model_context_window").and_then(Value::as_u64);
                let started_at = timestamp_field(&payload, "started_at").unwrap_or(event_ts);
                let collaboration_mode = payload
                    .get("collaboration_mode_kind")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(s) = self.session.as_mut() {
                    if let Some(cw) = cw {
                        s.context_window = Some(cw as u32);
                    }
                    if let Some(tid) = &turn_id {
                        let idx = ensure_turn_index(s, tid);
                        if s.turns[idx].started_at.is_none() {
                            s.turns[idx].started_at = Some(started_at);
                        }
                        if collaboration_mode.is_some() {
                            s.turns[idx].collaboration_mode = collaboration_mode;
                        }
                    }
                }
            }
            "user_message" => {
                let msg = payload.get("message").and_then(Value::as_str).map(|m| {
                    let trimmed = m.trim_end();
                    trimmed.chars().take(TURN_MESSAGE_LIMIT).collect::<String>()
                });
                let turn_id = self.current_turn_id.clone();
                if let Some(s) = self.session.as_mut() {
                    if s.first_user_message.is_none() {
                        if let Some(m) = &msg {
                            s.first_user_message = Some(m.chars().take(200).collect());
                        }
                    }
                    if let Some(tid) = &turn_id {
                        let idx = ensure_turn_index(s, tid);
                        if s.turns[idx].user_message.is_none() {
                            s.turns[idx].user_message = msg;
                        }
                    }
                }
            }
            "token_count" => {
                self.handle_token_count(payload, event_ts)?;
            }
            "thread_settings_applied" => {
                self.handle_thread_settings(&payload);
            }
            "task_complete" => {
                let turn_id = payload
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| self.current_turn_id.clone());
                let duration_ms = payload.get("duration_ms").and_then(Value::as_u64);
                let ttft = payload
                    .get("time_to_first_token_ms")
                    .and_then(Value::as_u64);
                let last_agent = payload
                    .get("last_agent_message")
                    .and_then(Value::as_str)
                    .map(|m| {
                        m.trim()
                            .chars()
                            .take(TURN_MESSAGE_LIMIT)
                            .collect::<String>()
                    });
                let completed_at = timestamp_field(&payload, "completed_at").unwrap_or(event_ts);
                if let Some(s) = self.session.as_mut() {
                    s.total_turns += 1;
                    if let Some(tid) = &turn_id {
                        let idx = ensure_turn_index(s, tid);
                        let turn = &mut s.turns[idx];
                        turn.completed_at = Some(completed_at);
                        turn.duration_ms = duration_ms;
                        turn.time_to_first_token_ms = ttft;
                        turn.status = TurnStatus::Completed;
                        if turn.last_agent_message.is_none() {
                            turn.last_agent_message = last_agent;
                        }
                    }
                }
                self.current_turn_id = None;
            }
            "turn_aborted" => {
                let turn_id = payload
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| self.current_turn_id.clone());
                let completed_at = timestamp_field(&payload, "completed_at").unwrap_or(event_ts);
                let duration_ms = payload.get("duration_ms").and_then(Value::as_u64);
                let reason = payload
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let (Some(s), Some(tid)) = (self.session.as_mut(), turn_id.as_deref()) {
                    let idx = ensure_turn_index(s, tid);
                    let turn = &mut s.turns[idx];
                    turn.completed_at = Some(completed_at);
                    turn.duration_ms = duration_ms;
                    turn.status = TurnStatus::Aborted;
                    turn.abort_reason = reason;
                }
                self.current_turn_id = None;
            }
            "thread_rolled_back" => {
                let count = payload
                    .get("num_turns")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                if let Some(s) = self.session.as_mut() {
                    for turn in s
                        .turns
                        .iter_mut()
                        .rev()
                        .filter(|turn| turn.status != TurnStatus::RolledBack)
                        .take(count)
                    {
                        turn.status = TurnStatus::RolledBack;
                    }
                }
            }
            "exec_command_end" => {
                let call_id = payload.get("call_id").and_then(Value::as_str).unwrap_or("");
                let failed = payload
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .is_some_and(|code| code != 0)
                    || payload.get("status").and_then(Value::as_str) == Some("failed");
                let duration_ms = payload.get("duration").map(|duration| {
                    let secs = duration.get("secs").and_then(Value::as_u64).unwrap_or(0);
                    let nanos = duration.get("nanos").and_then(Value::as_u64).unwrap_or(0);
                    secs.saturating_mul(1000).saturating_add(nanos / 1_000_000)
                });
                let output_bytes = payload
                    .get("aggregated_output")
                    .and_then(Value::as_str)
                    .map(|value| value.len() as u64)
                    .unwrap_or_else(|| {
                        ["stdout", "stderr"]
                            .iter()
                            .filter_map(|key| payload.get(*key).and_then(Value::as_str))
                            .map(|value| value.len() as u64)
                            .sum()
                    });
                if let Some(session) = self.session.as_mut() {
                    crate::telemetry::observe_result(
                        &mut session.tool_observations,
                        call_id,
                        if failed {
                            crate::model::ToolOutcome::Failure
                        } else {
                            crate::model::ToolOutcome::Success
                        },
                        duration_ms,
                        Some(event_ts),
                        output_bytes,
                    );
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn handle_token_count(
        &mut self,
        payload: Value,
        event_ts: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        // The first token_count event commonly has info:null while still
        // carrying an account rate-limit snapshot. Keep quota parsing live in
        // that case instead of returning early.
        let info = payload.get("info").filter(|value| !value.is_null());
        let total_usage = info
            .and_then(|value| value.get("total_token_usage"))
            .filter(|usage| usage.is_object())
            .map(parse_token_totals);
        let last_usage = info
            .and_then(|value| value.get("last_token_usage"))
            .filter(|usage| usage.is_object())
            .map(parse_token_totals);
        let request_input_tokens = last_usage.as_ref().map(|usage| usage.input_tokens);
        let context_window = info
            .and_then(|value| value.get("model_context_window"))
            .and_then(Value::as_u64)
            .map(|v| v as u32);
        let model = self.current_model.clone();
        let service_tier = self.current_service_tier.clone();
        let turn_id = self.current_turn_id.clone();

        if let Some(s) = self.session.as_mut() {
            if let Some(cw) = context_window {
                s.context_window = Some(cw);
            }
            // Raw (pre-reconciliation) last call: input already includes
            // cached tokens, so input+output approximates current context fill.
            if let Some(last) = &last_usage {
                s.latest_context_tokens = Some(last.input_tokens + last.output_tokens);
            }

            if total_usage.is_some() || last_usage.is_some() {
                let last = last_usage.unwrap_or_default();
                let mut contribution = match &total_usage {
                    Some(total) => subtract_totals_saturating(total, &s.tokens_total),
                    None => last.clone(),
                };
                // Delayed writes can only attach to uncached input beyond the direct call.
                let available = contribution
                    .input_tokens
                    .saturating_sub(contribution.cached_input_tokens);
                let direct = last.cache_creation_input_tokens.min(available);
                let remainder = subtract_totals_saturating(&contribution, &last);
                contribution.cache_creation_input_tokens = direct
                    + remainder
                        .cache_creation_input_tokens
                        .min(
                            remainder
                                .input_tokens
                                .saturating_sub(remainder.cached_input_tokens),
                        )
                        .min(available - direct);
                s.tokens_total += &contribution;
                let attributed_model = model.as_deref().unwrap_or("unknown");
                *s.tokens_by_model
                    .entry(attributed_model.to_owned())
                    .or_default() += &contribution;

                let index = s.tokens_history.len();
                if let Some(total) = &total_usage {
                    self.legacy_reported = total.clone();
                }
                let mut legacy = last;
                if model.is_some() {
                    self.legacy_attributed += &legacy;
                    let remainder =
                        subtract_totals_saturating(&self.legacy_reported, &self.legacy_attributed);
                    self.legacy_attributed += &remainder;
                    legacy += &remainder;
                }
                // Cache-write enrichment never participated in durable event identity.
                legacy.cache_creation_input_tokens = contribution.cache_creation_input_tokens;
                if total_usage.is_none() {
                    s.legacy_token_deltas.insert(index, None);
                } else if model.is_none() || legacy != contribution {
                    s.legacy_token_deltas.insert(
                        index,
                        Some(LegacyTokenDelta {
                            model_was_missing: model.is_none(),
                            delta: legacy,
                        }),
                    );
                }
                s.tokens_history.push(TokenHistoryPoint {
                    timestamp: event_ts,
                    model: Some(attributed_model.to_owned()),
                    service_tier: service_tier.clone(),
                    request_input_tokens,
                    total_tokens: total_usage
                        .as_ref()
                        .map_or(s.tokens_total.total_tokens, |total| total.total_tokens),
                    delta: contribution.clone(),
                });

                if let Some(tid) = &turn_id {
                    if let Some(turn) = s.turns.iter_mut().find(|t| &t.turn_id == tid) {
                        add_token_totals(&mut turn.tokens, &contribution);
                        if service_tier.is_some() {
                            turn.service_tier = service_tier;
                        }
                    }
                }
            }
        }

        if let Some(rate_limits) = payload.get("rate_limits") {
            if let Some(s) = self.session.as_mut() {
                if let Some(plan) = rate_limits.get("plan_type").and_then(Value::as_str) {
                    s.plan_type = Some(plan.to_owned());
                }
                if let Some(credits) = rate_limits.get("credits") {
                    if let Some(unlimited) = credits.get("unlimited").and_then(Value::as_bool) {
                        s.credits_unlimited = Some(unlimited);
                    }
                    match credits.get("balance") {
                        Some(Value::Null) | None => s.credits_balance = None,
                        Some(v) => {
                            if let Some(bal) = v.as_f64() {
                                s.credits_balance = Some(bal);
                            }
                        }
                    }
                }
                let primary = rate_limits.get("primary").and_then(parse_rate_limit_window);
                let secondary = rate_limits
                    .get("secondary")
                    .and_then(parse_rate_limit_window);
                if primary.is_some() || secondary.is_some() {
                    let limit_id = rate_limits
                        .get("limit_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    // Issue #153: token-count events fire far more often than
                    // the rate-limit window values change (81.6% of points
                    // measured byte-identical to their predecessor across a
                    // 600-transcript corpus). `record` collapses a run of
                    // consecutive, field-identical observations into one
                    // stored point instead of pushing one per event.
                    RateLimitSnapshotPoint::record(
                        &mut s.rate_limits_history,
                        event_ts,
                        turn_id,
                        limit_id,
                        primary,
                        secondary,
                    );
                }
            }
        }

        Ok(())
    }
}

/// If `line` starts with the exact shape `{"timestamp":"<ts>","type":"<t>"` and
/// `<t>` is a record type the parser discards without inspecting its payload,
/// returns the raw timestamp string so the caller can skip full JSON parsing.
///
/// Returns `None` — falling back to the full parse — the moment the structure
/// deviates: no prefix match, a backslash escape inside the timestamp value, a
/// missing `","type":"` separator, or any other record type. Correctness over
/// cleverness: the fast path only fires when the line shape is unambiguous.
fn fast_skip_timestamp(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("{\"timestamp\":\"")?;
    let ts_end = rest.find('"')?;
    let ts = &rest[..ts_end];
    // Codex timestamps contain no escapes; a backslash means the closing quote
    // we found may be escaped, so bail to the full parse.
    if ts.contains('\\') {
        return None;
    }
    let after = rest[ts_end + 1..].strip_prefix(",\"type\":\"")?;
    let ty_end = after.find('"')?;
    match &after[..ty_end] {
        "compacted" => Some(ts),
        // Only skip known non-tool payloads with the exact compact wire
        // prefix. Other field orders and whitespace use the full parser.
        "response_item" => {
            let payload = after[ty_end + 1..].strip_prefix(",\"payload\":{\"type\":\"")?;
            let kind_end = payload.find('"')?;
            matches!(
                &payload[..kind_end],
                "message" | "agent_message" | "reasoning"
            )
            .then_some(ts)
        }
        _ => None,
    }
}

fn serialized_len(value: &Value) -> u64 {
    match value {
        Value::Null => 0,
        Value::String(text) => text.len() as u64,
        _ => serde_json::to_vec(value)
            .map(|bytes| bytes.len() as u64)
            .unwrap_or(0),
    }
}

fn tool_output_failed(value: &Value) -> bool {
    match value {
        Value::String(text) => {
            text.lines()
                .find_map(|line| line.strip_prefix("Exit code: "))
                .and_then(|code| code.trim().parse::<i32>().ok())
                .is_some_and(|code| code != 0)
                || text.trim_start().starts_with("Error:")
        }
        Value::Array(items) => items.iter().any(tool_output_failed),
        Value::Object(map) => {
            map.get("isError").and_then(Value::as_bool) == Some(true)
                || map.get("is_error").and_then(Value::as_bool) == Some(true)
                || map.get("text").is_some_and(tool_output_failed)
        }
        _ => false,
    }
}

fn parse_session_source(payload: &Value) -> Option<String> {
    match payload.get("source") {
        Some(Value::String(source)) => Some(source.clone()),
        Some(Value::Object(source)) if source.contains_key("subagent") => Some("subagent".into()),
        _ => payload
            .get("thread_source")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

fn timestamp_field(payload: &Value, key: &str) -> Option<DateTime<Utc>> {
    payload.get(key).and_then(Value::as_str)?.parse().ok()
}

/// Finds the index of the turn with the given id, creating it (with the next
/// 1-based ordinal) if absent.
fn ensure_turn_index(s: &mut Session, turn_id: &str) -> usize {
    if let Some(pos) = s.turns.iter().position(|t| t.turn_id == turn_id) {
        return pos;
    }
    // A new turn starting while an earlier one is still InProgress means the
    // earlier one ended without a task_complete/turn_aborted record (common
    // in interrupted or steered sessions) — otherwise it shows "in progress"
    // forever. A late task_complete still overwrites this with Completed.
    for turn in s.turns.iter_mut() {
        if turn.status == TurnStatus::InProgress {
            turn.status = TurnStatus::Aborted;
        }
    }
    let index = s.turns.len() as u32 + 1;
    s.turns.push(crate::model::TurnInfo {
        turn_id: turn_id.to_owned(),
        index,
        ..Default::default()
    });
    s.turns.len() - 1
}

fn parse_token_totals(v: &Value) -> TokenTotals {
    let input_tokens = v.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cached_input_tokens = v
        .get("cached_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    TokenTotals {
        input_tokens,
        cached_input_tokens,
        cache_creation_input_tokens: v
            .get("cache_write_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(input_tokens.saturating_sub(cached_input_tokens)),
        output_tokens: v.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
        reasoning_output_tokens: v
            .get("reasoning_output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        total_tokens: v.get("total_tokens").and_then(Value::as_u64).unwrap_or(0),
    }
}

fn parse_rate_limit_window(value: &Value) -> Option<RateLimitWindow> {
    let used_percent = value
        .get("used_percent")
        .or_else(|| value.get("used_percentage"))
        .or_else(|| value.get("usedPercent"))
        .and_then(Value::as_f64)?;
    if !used_percent.is_finite() {
        return None;
    }
    let window_minutes = value
        .get("window_minutes")
        .or_else(|| value.get("window_duration_mins"))
        .or_else(|| value.get("windowDurationMins"))
        .and_then(Value::as_u64);
    let resets_at = value
        .get("resets_at")
        .or_else(|| value.get("resetsAt"))
        .and_then(parse_rate_limit_reset);
    Some(RateLimitWindow {
        used_percent,
        window_minutes,
        resets_at,
    })
}

fn parse_rate_limit_reset(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(seconds) = value.as_i64() {
        return DateTime::from_timestamp(seconds, 0);
    }
    value.as_str()?.parse().ok()
}

fn add_token_totals(dst: &mut TokenTotals, src: &TokenTotals) {
    *dst += src;
}

fn subtract_totals_saturating(a: &TokenTotals, b: &TokenTotals) -> TokenTotals {
    TokenTotals {
        input_tokens: a.input_tokens.saturating_sub(b.input_tokens),
        cached_input_tokens: a.cached_input_tokens.saturating_sub(b.cached_input_tokens),
        cache_creation_input_tokens: a
            .cache_creation_input_tokens
            .saturating_sub(b.cache_creation_input_tokens),
        output_tokens: a.output_tokens.saturating_sub(b.output_tokens),
        reasoning_output_tokens: a
            .reasoning_output_tokens
            .saturating_sub(b.reasoning_output_tokens),
        total_tokens: a.total_tokens.saturating_sub(b.total_tokens),
    }
}

pub fn parse_file(path: &Path, archived: bool) -> anyhow::Result<Option<Session>> {
    let mut p = SessionParser::new(path.to_path_buf(), archived);
    p.parse_to_end()?;
    Ok(p.session)
}
