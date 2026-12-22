use crate::model::{
    storage_id_for_session, CodexUsageLineage, LegacyTokenDelta, RateLimitSnapshotPoint,
    RateLimitWindow, Session, SourceAvailability, TokenHistoryPoint, TokenTotals, TurnStatus,
};
use crate::provider::codex_provider_id;
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Maximum single JSONL line size buffered by session parsers (32 MiB).
pub(crate) const MAX_LINE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum decompressed bytes read from a single `.jsonl.zst` Codex rollout (512 MiB).
pub(crate) const MAX_ZST_DECOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;

pub(crate) fn is_zst_jsonl_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            lower.ends_with(".jsonl.zst")
        })
}

pub(crate) enum BoundedLine {
    Eof,
    Partial,
    Complete(usize),
    Oversized(usize),
}

/// Reads one newline-terminated line up to `MAX_LINE_BYTES`. If a line exceeds
/// the cap, drains and discards the remainder through the next `\n` while
/// returning the total byte count consumed so caller offsets remain exact.
pub(crate) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    let mut consumed = 0usize;
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if consumed == 0 {
                BoundedLine::Eof
            } else {
                BoundedLine::Partial
            });
        }
        let (take, found_newline) = match available.iter().position(|&b| b == b'\n') {
            Some(idx) => (idx + 1, true),
            None => (available.len(), false),
        };
        if !oversized {
            if buf.len() + take <= MAX_LINE_BYTES {
                buf.extend_from_slice(&available[..take]);
            } else {
                oversized = true;
                buf.clear();
                buf.shrink_to(64 * 1024);
            }
        }
        reader.consume(take);
        consumed += take;
        if found_newline {
            return Ok(if oversized {
                BoundedLine::Oversized(consumed)
            } else {
                BoundedLine::Complete(consumed)
            });
        }
    }
}

pub struct SessionParser {
    pub session: Option<Session>,
    pub byte_offset: u64,
    pub current_model: Option<String>,
    pub current_service_tier: Option<String>,
    pub current_turn_id: Option<String>,
    pub file_path: PathBuf,
    pub archived: bool,
    seen_tool_ids: HashSet<String>,
    seen_pre_model_compaction: bool,
    // Only the historical identity calculation uses these pre-schema-17 counters.
    legacy_reported: TokenTotals,
    legacy_attributed: TokenTotals,
    response_usage: ResponseAccounting,
    last_zst_stamp: Option<(u64, u128)>,
}

/// The public rollout writer persists a response before its legacy token-count
/// event. Keep that response's time and attribution even if the latter is late.
#[derive(Default)]
struct ResponseAccounting {
    checkpoint_totals: TokenTotals,
    pending: VecDeque<PendingResponse>,
    anchor: Option<(TokenTotals, TokenTotals)>,
    seen: HashSet<String>,
    inherited: Option<TokenTotals>,
    copied_fork_baseline: TokenTotals,
    omitted_fork_baseline: Option<TokenTotals>,
    waiting_for_fork_owner: bool,
    legacy_fork_owner_wait: bool,
    seen_fork_checkpoint: bool,
    inherited_turns: HashSet<String>,
}

struct PendingResponse {
    turn_id: String,
    request_turn_id: String,
    usage: TokenTotals,
    thread_checkpoint: TokenTotals,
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
            seen_pre_model_compaction: false,
            legacy_reported: TokenTotals::default(),
            legacy_attributed: TokenTotals::default(),
            response_usage: ResponseAccounting::default(),
            last_zst_stamp: None,
        }
    }

    pub fn parse_to_end(&mut self) -> anyhow::Result<bool> {
        let file = std::fs::File::open(&self.file_path)
            .with_context(|| format!("opening {:?}", self.file_path))?;
        let metadata = file.metadata()?;
        if is_zst_jsonl_path(&self.file_path) {
            let modified_nanos = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let stamp = (metadata.len(), modified_nanos);
            if self.last_zst_stamp == Some(stamp) && self.session.is_some() {
                return Ok(false);
            }
            self.reset_for_replaced_file();
            let decoder = ruzstd::decoding::StreamingDecoder::new(file).map_err(|e| {
                anyhow::anyhow!("decoding zstd rollout {:?}: {}", self.file_path, e)
            })?;
            let mut reader = BufReader::new(decoder.take(MAX_ZST_DECOMPRESSED_BYTES));
            let updated = self.parse_reader(&mut reader)?;
            if self.byte_offset >= MAX_ZST_DECOMPRESSED_BYTES {
                tracing::warn!(
                    "zstd rollout {:?} exceeded decompressed cap of {} bytes; stopping cleanly",
                    self.file_path,
                    MAX_ZST_DECOMPRESSED_BYTES
                );
            }
            self.last_zst_stamp = Some(stamp);
            return Ok(updated);
        }
        if metadata.len() < self.byte_offset {
            self.reset_for_replaced_file();
        }
        let mut reader = BufReader::new(file);
        reader.seek(SeekFrom::Start(self.byte_offset))?;
        self.parse_reader(&mut reader)
    }

    fn parse_reader<R: BufRead>(&mut self, reader: &mut R) -> anyhow::Result<bool> {
        let mut updated = false;
        let mut line = Vec::new();

        loop {
            let start = self.byte_offset;
            match read_bounded_line(reader, &mut line)? {
                BoundedLine::Eof | BoundedLine::Partial => break,
                BoundedLine::Oversized(n) => {
                    self.byte_offset = start + n as u64;
                    tracing::warn!(
                        "skipping oversized line ({} bytes) at offset {} in {:?}",
                        n,
                        start,
                        self.file_path
                    );
                    continue;
                }
                BoundedLine::Complete(n) => {
                    self.byte_offset = start + n as u64;
                }
            }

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
        self.seen_pre_model_compaction = false;
        self.legacy_reported = TokenTotals::default();
        self.legacy_attributed = TokenTotals::default();
        self.response_usage = ResponseAccounting::default();
        self.last_zst_stamp = None;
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
        if let Some((ts, is_compacted)) = fast_skip_timestamp(line) {
            if is_compacted && self.current_model.is_none() {
                self.seen_pre_model_compaction = true;
            }
            if let Ok(last_event_at) = ts.parse::<DateTime<Utc>>() {
                if let Some(s) = self.session.as_mut() {
                    if last_event_at > s.last_event_at {
                        s.last_event_at = last_event_at;
                    }
                }
            }
            return Ok(());
        }

        let mut root: Value = serde_json::from_str(line)?;

        let parsed_timestamp: Option<DateTime<Utc>> = root
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok());
        let timestamp = parsed_timestamp;

        if let (Some(ts), Some(s)) = (parsed_timestamp, self.session.as_mut()) {
            if ts > s.last_event_at {
                s.last_event_at = ts;
            }
        }
        let last_event_at = parsed_timestamp
            .or_else(|| self.session.as_ref().map(|s| s.last_event_at))
            .unwrap_or_else(Utc::now);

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
            "compacted" => {
                if self.current_model.is_none() {
                    self.seen_pre_model_compaction = true;
                }
            }
            "token_usage_record" => {
                if let Some(timestamp) = timestamp {
                    self.handle_token_usage_record(&payload, timestamp);
                }
            }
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

        // Codex v0.172.0 writes copied fork history before an explicit child
        // thread-settings marker. Older Codex forks copy parent lines without
        // thread_id on thread_settings_applied or emit compacted baselines;
        // keep 0.172+ on explicit ownership while legacy forks also recognize
        // child turn boundaries.
        let explicit_fork_boundary =
            forked_from_id.is_some() && cli_version.as_deref().is_some_and(has_owned_fork_boundary);
        let legacy_fork_boundary = forked_from_id.is_some() && !explicit_fork_boundary;
        self.response_usage.waiting_for_fork_owner = explicit_fork_boundary || legacy_fork_boundary;
        self.response_usage.legacy_fork_owner_wait = legacy_fork_boundary;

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
            claude_worktree_history: None,
            legacy_token_deltas: Default::default(),
            codex_usage_lineage: None,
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
            self.backfill_compacted_unknown_model(m);
            self.current_model = Some(m.clone());
        }
        if let Some(t) = &turn_id {
            self.current_turn_id = Some(t.clone());
            if self.response_usage.legacy_fork_owner_wait
                && self
                    .session
                    .as_ref()
                    .is_some_and(|session| is_legacy_child_turn(session, t, None))
            {
                self.response_usage.waiting_for_fork_owner = false;
                self.response_usage.legacy_fork_owner_wait = false;
            }
            if self.response_usage.waiting_for_fork_owner {
                self.response_usage.inherited_turns.insert(t.clone());
            }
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
        if self.session.as_ref().is_some_and(|session| {
            payload.get("thread_id").and_then(Value::as_str) == Some(session.id.as_str())
        }) {
            self.response_usage.waiting_for_fork_owner = false;
            self.response_usage.legacy_fork_owner_wait = false;
            self.response_usage.inherited = None;
        }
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
            self.backfill_compacted_unknown_model(value);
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
                let parsed_started_at = parse_task_started_timestamp(&payload);
                if let Some(t) = &turn_id {
                    self.current_turn_id = Some(t.clone());
                    if self.response_usage.legacy_fork_owner_wait
                        && self.session.as_ref().is_some_and(|session| {
                            is_legacy_child_turn(session, t, parsed_started_at)
                        })
                    {
                        self.response_usage.waiting_for_fork_owner = false;
                        self.response_usage.legacy_fork_owner_wait = false;
                    }
                    if self.response_usage.waiting_for_fork_owner {
                        self.response_usage.inherited_turns.insert(t.clone());
                    }
                }
                let cw = payload.get("model_context_window").and_then(Value::as_u64);
                let started_at = parsed_started_at.unwrap_or(event_ts);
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

    fn handle_token_usage_record(&mut self, payload: &Value, timestamp: DateTime<Utc>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let Some(thread_id) = payload.get("thread_id").and_then(Value::as_str) else {
            return;
        };
        let Some(response_id) = nonempty_string(payload, "response_id") else {
            return;
        };
        let Some(turn_id) = nonempty_string(payload, "turn_id") else {
            return;
        };
        let Some(usage) = payload.get("usage").and_then(parse_response_totals) else {
            return;
        };
        if usage.total_tokens == 0 {
            return;
        }
        if thread_id != session.id {
            if session.forked_from_id.as_deref() == Some(thread_id) {
                self.response_usage.inherited = Some(usage);
            }
            return;
        }
        let Some(thread_checkpoint) = payload
            .get("thread_token_usage")
            .and_then(parse_response_totals)
        else {
            return;
        };
        if !covers_counts(&thread_checkpoint, &usage)
            || !self.response_usage.seen.insert(response_id.to_owned())
        {
            return;
        }

        if session.forked_from_id.is_some() && self.response_usage.seen.len() == 1 {
            // A referenced fork omits the parent's JSONL while Codex seeds
            // its thread counters from that history. Preserve the portion
            // of the inherited baseline we didn't see in copied events.
            let native_baseline = subtract_totals_saturating(&thread_checkpoint, &usage);
            let omitted = subtract_totals_saturating(
                &native_baseline,
                &self.response_usage.copied_fork_baseline,
            );
            if omitted.total_tokens != 0 {
                self.response_usage.omitted_fork_baseline = Some(omitted);
            }
        }
        self.response_usage.waiting_for_fork_owner = false;
        self.response_usage.legacy_fork_owner_wait = false;
        self.response_usage.inherited = None;
        initialize_response_lineage(session);
        // A nested response belongs to the user-visible root turn when it is
        // present in this thread and was not copied from a fork parent. Root
        // IDs from a different thread or inherited fork prefix cannot override
        // the explicit local turn.
        let request_turn_id = turn_id.to_owned();
        let root_turn = nonempty_string(payload, "root_turn_id");
        let turn_id = root_turn
            .filter(|root| {
                !self.response_usage.inherited_turns.contains(*root)
                    && session.turns.iter().any(|turn| turn.turn_id == *root)
            })
            .unwrap_or(turn_id)
            .to_owned();
        let explicit_model = nonempty_string(payload, "model");
        if let Some(m) = explicit_model {
            backfill_compacted_unknown_model_in_session(
                session,
                &mut self.seen_pre_model_compaction,
                self.current_model.is_none(),
                m,
            );
        }
        let recorded_turn = session.turns.iter().find(|turn| turn.turn_id == turn_id);
        let model = explicit_model
            .map(str::to_owned)
            .or_else(|| recorded_turn.and_then(|turn| turn.model.clone()))
            .or_else(|| {
                self.current_model.clone().filter(|_| {
                    self.current_turn_id
                        .as_deref()
                        .is_none_or(|current| current == turn_id)
                })
            });
        let service_tier = nonempty_string(payload, "service_tier")
            .map(str::to_owned)
            .or_else(|| self.current_service_tier.clone());

        let index = session.tokens_history.len();
        let opaque_id = crate::stable_hash::fnv1a64(response_id.as_bytes());
        session
            .codex_usage_lineage
            .as_mut()
            .expect("initialized")
            .response_ids
            .insert(index, format!("{opaque_id:016x}"));
        self.response_usage.pending.push_back(PendingResponse {
            turn_id: turn_id.clone(),
            request_turn_id,
            usage: usage.clone(),
            thread_checkpoint,
        });
        session.latest_context_tokens = Some(usage.total_tokens);
        ensure_turn_index(session, &turn_id);
        let point = TokenHistoryPoint {
            timestamp,
            model: Some(model.unwrap_or_else(|| "unknown".to_owned())),
            service_tier,
            request_input_tokens: Some(usage.input_tokens),
            total_tokens: session.tokens_total.total_tokens + usage.total_tokens,
            delta: usage,
        };
        publish_token_point(session, point, Some(&turn_id));
    }

    fn account_token_checkpoint(
        &mut self,
        timestamp: DateTime<Utc>,
        total: Option<TokenTotals>,
        last: Option<TokenTotals>,
    ) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let imported = self.response_usage.inherited.take();
        let inherited = self.response_usage.waiting_for_fork_owner
            || imported
                .as_ref()
                .zip(last.as_ref())
                .is_some_and(|(foreign, last)| same_counts(foreign, last));
        let first_fork_checkpoint = !self.response_usage.seen_fork_checkpoint;
        if total.is_some() {
            self.response_usage.seen_fork_checkpoint = true;
        }
        let omitted_legacy_baseline = if !inherited
            && first_fork_checkpoint
            && session.forked_from_id.is_some()
            && self.response_usage.seen.is_empty()
        {
            total
                .as_ref()
                .zip(last.as_ref())
                .filter(|(t, l)| {
                    l.total_tokens > 0 && covers_counts(t, l) && t.total_tokens > l.total_tokens
                })
                .map(|(t, l)| subtract_totals_saturating(t, l))
        } else {
            None
        };
        if inherited || omitted_legacy_baseline.is_some() {
            initialize_response_lineage(session);
        }

        // Reproduce the previous parser's checkpoint projection, including its
        // old event order, for provable history upgrades and purge identities.
        let previous = &self.response_usage.checkpoint_totals;
        let gross = match &total {
            Some(total) => subtract_totals_saturating(total, previous),
            None => last.clone().unwrap_or_default(),
        };
        let mut gross = gross;
        let empty = TokenTotals::default();
        let direct = last.as_ref().unwrap_or(&empty);
        let available = gross.input_tokens.saturating_sub(gross.cached_input_tokens);
        let direct_writes = direct.cache_creation_input_tokens.min(available);
        let remainder = subtract_totals_saturating(&gross, direct);
        gross.cache_creation_input_tokens = direct_writes
            + remainder
                .cache_creation_input_tokens
                .min(
                    remainder
                        .input_tokens
                        .saturating_sub(remainder.cached_input_tokens),
                )
                .min(available - direct_writes);
        self.response_usage.checkpoint_totals += &gross;
        let model = self.current_model.clone();
        let mut point = TokenHistoryPoint {
            timestamp,
            model: Some(model.clone().unwrap_or_else(|| "unknown".to_owned())),
            service_tier: self.current_service_tier.clone(),
            request_input_tokens: last.as_ref().map(|usage| usage.input_tokens),
            total_tokens: total
                .as_ref()
                .unwrap_or(&self.response_usage.checkpoint_totals)
                .total_tokens,
            delta: gross.clone(),
        };
        let index = if let Some(lineage) = session.codex_usage_lineage.as_mut() {
            let index = lineage.checkpoint_events.len();
            lineage.checkpoint_events.push(point.clone());
            index
        } else {
            session.tokens_history.len()
        };
        if let Some(total) = &total {
            self.legacy_reported = total.clone();
        }
        let mut legacy = last.clone().unwrap_or_default();
        if model.is_some() {
            self.legacy_attributed += &legacy;
            let remainder =
                subtract_totals_saturating(&self.legacy_reported, &self.legacy_attributed);
            self.legacy_attributed += &remainder;
            legacy += &remainder;
        }
        // Cache-write enrichment never participated in durable event identity.
        legacy.cache_creation_input_tokens = gross.cache_creation_input_tokens;
        if total.is_none() {
            session.legacy_token_deltas.insert(index, None);
        } else if model.is_none() || legacy != gross {
            session.legacy_token_deltas.insert(
                index,
                Some(LegacyTokenDelta {
                    model_was_missing: model.is_none(),
                    delta: legacy,
                }),
            );
        }

        if inherited {
            self.response_usage.copied_fork_baseline += &gross;
            return;
        }
        let gross = if let Some(baseline) = omitted_legacy_baseline {
            self.response_usage.copied_fork_baseline += &baseline;
            subtract_totals_saturating(&gross, &baseline)
        } else {
            gross
        };
        if session.codex_usage_lineage.is_some() {
            let gross =
                self.response_usage
                    .remove_fork_baseline(gross, total.as_ref(), last.as_ref());
            let (covered, matches_request) = self.response_usage.confirm(
                &gross,
                total.as_ref(),
                last.as_ref(),
                self.current_turn_id.as_deref(),
            );
            point.delta = subtract_totals_saturating(&gross, &covered);
            point.delta.cached_input_tokens = point
                .delta
                .cached_input_tokens
                .min(point.delta.input_tokens);
            point.delta.reasoning_output_tokens = point
                .delta
                .reasoning_output_tokens
                .min(point.delta.output_tokens);
            point.delta.cache_creation_input_tokens = point.delta.cache_creation_input_tokens.min(
                point
                    .delta
                    .input_tokens
                    .saturating_sub(point.delta.cached_input_tokens),
            );
            if point.delta == TokenTotals::default() {
                return;
            }
            if matches_request {
                point.request_input_tokens = None;
            }
            point.total_tokens = session.tokens_total.total_tokens + point.delta.total_tokens;
        }
        publish_token_point(session, point, self.current_turn_id.as_deref());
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
        let context_window = info
            .and_then(|value| value.get("model_context_window"))
            .and_then(Value::as_u64)
            .map(|v| v as u32);
        let turn_id = self.current_turn_id.clone();

        if let Some(s) = self.session.as_mut() {
            if let Some(cw) = context_window {
                s.context_window = Some(cw);
            }
            // Raw (pre-reconciliation) last call: input already includes
            // cached tokens, so input+output approximates current context fill.
            if let Some(last) = &last_usage {
                s.latest_context_tokens =
                    Some(last.input_tokens.saturating_add(last.output_tokens));
            }
        }

        if total_usage.is_some() || last_usage.is_some() {
            self.account_token_checkpoint(event_ts, total_usage, last_usage);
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
fn fast_skip_timestamp(line: &str) -> Option<(&str, bool)> {
    if !line.trim_end().ends_with('}')
        || line.contains("\"type\":\"function_call")
        || line.contains("\"type\":\"custom_tool_call")
    {
        return None;
    }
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
        "compacted" => Some((ts, true)),
        // Only skip known non-tool payloads with the exact compact wire
        // prefix. Other field orders and whitespace use the full parser.
        "response_item" => {
            let payload = after[ty_end + 1..].strip_prefix(",\"payload\":{\"type\":\"")?;
            let kind_end = payload.find('"')?;
            matches!(
                &payload[..kind_end],
                "message" | "agent_message" | "reasoning"
            )
            .then_some((ts, false))
        }
        _ => None,
    }
}

fn serialized_len(value: &Value) -> u64 {
    struct ByteCounter(u64);
    impl std::io::Write for ByteCounter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len() as u64);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    match value {
        Value::Null => 0,
        Value::String(text) => text.len() as u64,
        _ => {
            let mut counter = ByteCounter(0);
            let _ = serde_json::to_writer(&mut counter, value);
            counter.0
        }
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

impl ResponseAccounting {
    fn remove_fork_baseline(
        &mut self,
        gross: TokenTotals,
        cumulative: Option<&TokenTotals>,
        last: Option<&TokenTotals>,
    ) -> TokenTotals {
        let (Some(baseline), Some(total)) = (&self.omitted_fork_baseline, cumulative) else {
            return gross;
        };
        // Require the cumulative report to line up with a native thread
        // counter. A legacy last-only report cannot establish inheritance.
        let aligned = self.pending.iter().any(|response| {
            same_counts(total, &response.thread_checkpoint)
                || last.is_some_and(|last| {
                    covers_counts(total, last)
                        && same_counts(
                            &subtract_totals_saturating(total, last),
                            &response.thread_checkpoint,
                        )
                })
        });
        if aligned && covers_counts(&gross, baseline) {
            let owned = subtract_totals_saturating(&gross, baseline);
            self.omitted_fork_baseline = None;
            return owned;
        }
        gross
    }

    fn confirm(
        &mut self,
        gross: &TokenTotals,
        cumulative: Option<&TokenTotals>,
        last: Option<&TokenTotals>,
        turn_id: Option<&str>,
    ) -> (TokenTotals, bool) {
        let thread_aligned = |candidate: &PendingResponse| {
            cumulative.is_some_and(|total| {
                same_counts(total, &candidate.thread_checkpoint)
                    || self
                        .anchor
                        .as_ref()
                        .is_some_and(|(native_checkpoint, legacy_checkpoint)| {
                            covers_counts(&candidate.thread_checkpoint, native_checkpoint)
                                && covers_counts(total, legacy_checkpoint)
                                && same_counts(
                                    &subtract_totals_saturating(
                                        &candidate.thread_checkpoint,
                                        native_checkpoint,
                                    ),
                                    &subtract_totals_saturating(total, legacy_checkpoint),
                                )
                        })
            })
        };
        let explicit_last = last.filter(|last| last.total_tokens != 0);
        let matched_direct = explicit_last
            .filter(|last| {
                gross.input_tokens >= last.input_tokens
                    && gross.output_tokens >= last.output_tokens
                    && gross.total_tokens >= last.total_tokens
            })
            .and_then(|last| {
                self.pending
                    .iter()
                    .enumerate()
                    .filter(|(_, candidate)| {
                        turn_id.is_none_or(|turn| {
                            turn == candidate.turn_id || turn == candidate.request_turn_id
                        }) && same_request(last, &candidate.usage)
                    })
                    .max_by_key(|(_, candidate)| thread_aligned(candidate))
                    .map(|(index, _)| index)
            });
        // If the last delta belongs to a legacy-only request, search for an
        // earlier native endpoint using the cumulative prefix before that delta.
        let cumulative_prefix = cumulative.map(|total| {
            explicit_last.map_or_else(
                || total.clone(),
                |last| subtract_totals_saturating(total, last),
            )
        });
        let mut available = gross.clone();
        if matched_direct.is_none() {
            if let Some(last) = explicit_last {
                available = subtract_totals_saturating(gross, last);
            }
        }
        let aligned_prefix = |candidate: &PendingResponse| {
            cumulative_prefix
                .as_ref()
                .is_some_and(|total| same_counts(total, &candidate.thread_checkpoint))
        };
        let index = matched_direct.or_else(|| {
            self.pending.iter().rposition(|candidate| {
                covers_counts(&available, &candidate.usage)
                    && if explicit_last.is_some() {
                        aligned_prefix(candidate)
                    } else {
                        thread_aligned(candidate)
                    }
            })
        });
        let Some(index) = index else {
            return (TokenTotals::default(), false);
        };
        let candidate = &self.pending[index];
        let mut covered = if matched_direct.is_some() {
            explicit_last.cloned().expect("matched existing last delta")
        } else {
            candidate.usage.clone()
        };
        let mut start = index;
        // A cumulative checkpoint can include prior requests with missing
        // direct confirmations. Only absorb a contiguous native checkpoint
        // chain and only when the legacy checkpoint aligns with its endpoint.
        if (matched_direct.is_some() && thread_aligned(candidate))
            || (matched_direct.is_none() && aligned_prefix(candidate))
        {
            let mut after = &candidate.thread_checkpoint;
            let mut request = &candidate.usage;
            while start > 0 {
                let prior = &self.pending[start - 1];
                if !same_counts(
                    &subtract_totals_saturating(after, request),
                    &prior.thread_checkpoint,
                ) {
                    break;
                }
                let mut expanded = covered.clone();
                expanded += &prior.usage;
                if !covers_counts(&available, &expanded) {
                    break;
                }
                covered = expanded;
                start -= 1;
                after = &prior.thread_checkpoint;
                request = &prior.usage;
            }
        }
        let endpoint = if matched_direct.is_some() {
            cumulative.cloned()
        } else {
            cumulative_prefix
        };
        if let Some(endpoint) = endpoint {
            self.anchor = Some((candidate.thread_checkpoint.clone(), endpoint));
        }
        self.pending.drain(start..=index);
        (covered, matched_direct.is_some())
    }
}

impl SessionParser {
    fn backfill_compacted_unknown_model(&mut self, model: &str) {
        if let Some(session) = self.session.as_mut() {
            backfill_compacted_unknown_model_in_session(
                session,
                &mut self.seen_pre_model_compaction,
                self.current_model.is_none(),
                model,
            );
        } else if self.seen_pre_model_compaction
            && self.current_model.is_none()
            && model != "unknown"
        {
            self.seen_pre_model_compaction = false;
        }
    }
}

fn backfill_compacted_unknown_model_in_session(
    session: &mut Session,
    seen_pre_model_compaction: &mut bool,
    current_model_missing: bool,
    model: &str,
) {
    if !*seen_pre_model_compaction || !current_model_missing || model == "unknown" {
        return;
    }
    *seen_pre_model_compaction = false;
    if !session
        .tokens_history
        .iter()
        .any(|point| point.model.as_deref() == Some("unknown"))
    {
        return;
    }
    // Keep raw "unknown" checkpoints intact so format-2 -> format-4 ledger
    // upgrades still prove exact historical lineage without collisions.
    initialize_response_lineage(session);
    for point in &mut session.tokens_history {
        if point.model.as_deref() == Some("unknown") {
            point.model = Some(model.to_owned());
        }
    }
    session.tokens_by_model.clear();
    for point in &session.tokens_history {
        let bucket = point.model.as_deref().unwrap_or("unknown");
        *session
            .tokens_by_model
            .entry(bucket.to_owned())
            .or_default() += &point.delta;
    }
}

fn initialize_response_lineage(session: &mut Session) {
    if session.codex_usage_lineage.is_none() {
        session.codex_usage_lineage = Some(CodexUsageLineage {
            checkpoint_events: session.tokens_history.clone(),
            response_ids: Default::default(),
        });
    }
}

fn publish_token_point(session: &mut Session, point: TokenHistoryPoint, turn_id: Option<&str>) {
    session.tokens_total += &point.delta;
    let model = point.model.as_deref().unwrap_or("unknown");
    *session.tokens_by_model.entry(model.to_owned()).or_default() += &point.delta;
    if let Some(turn_id) = turn_id {
        if let Some(turn) = session
            .turns
            .iter_mut()
            .find(|turn| turn.turn_id == turn_id)
        {
            add_token_totals(&mut turn.tokens, &point.delta);
            if point.service_tier.is_some() {
                turn.service_tier = point.service_tier.clone();
            }
        }
    }
    session.tokens_history.push(point);
}

fn has_owned_fork_boundary(version: &str) -> bool {
    let mut components = version.split(['.', '-']);
    let major = components
        .next()
        .and_then(|major| major.parse::<u64>().ok());
    let minor = components
        .next()
        .and_then(|minor| minor.parse::<u64>().ok());
    major.zip(minor).is_some_and(|version| version >= (0, 172))
}

fn uuid7_timestamp_ms(id: &str) -> Option<u64> {
    if id.len() != 36 {
        return None;
    }
    let bytes = id.as_bytes();
    if bytes[8] != b'-'
        || bytes[13] != b'-'
        || bytes[18] != b'-'
        || bytes[23] != b'-'
        || bytes[14] != b'7'
    {
        return None;
    }
    if !bytes
        .iter()
        .enumerate()
        .all(|(idx, byte)| matches!(idx, 8 | 13 | 18 | 23) || byte.is_ascii_hexdigit())
    {
        return None;
    }
    let hi = u64::from_str_radix(&id[0..8], 16).ok()?;
    let lo = u64::from_str_radix(&id[9..13], 16).ok()?;
    Some((hi << 16) | lo)
}

fn parse_task_started_timestamp(payload: &Value) -> Option<DateTime<Utc>> {
    timestamp_field(payload, "started_at").or_else(|| {
        payload
            .get("started_at")
            .and_then(Value::as_i64)
            .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
    })
}

fn is_legacy_child_turn(
    session: &Session,
    turn_id: &str,
    started_at: Option<DateTime<Utc>>,
) -> bool {
    if let (Some(session_ms), Some(turn_ms)) =
        (uuid7_timestamp_ms(&session.id), uuid7_timestamp_ms(turn_id))
    {
        return turn_ms >= session_ms;
    }
    if !turn_id.starts_with("rollout-") {
        return started_at.is_some_and(|at| at >= session.started_at);
    }
    false
}

fn nonempty_string<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn parse_response_totals(value: &Value) -> Option<TokenTotals> {
    for field in [
        "input_tokens",
        "cached_input_tokens",
        "output_tokens",
        "reasoning_output_tokens",
        "total_tokens",
    ] {
        value.get(field)?.as_u64()?;
    }
    let usage = parse_token_totals(value);
    (usage.input_tokens.checked_add(usage.output_tokens) == Some(usage.total_tokens)
        && usage.cached_input_tokens <= usage.input_tokens
        && usage.reasoning_output_tokens <= usage.output_tokens)
        .then_some(usage)
}

// The ready-context legacy event can have a different cache or reasoning
// split than the provider's response record while reporting the same request.
fn same_request(left: &TokenTotals, right: &TokenTotals) -> bool {
    left.input_tokens == right.input_tokens
        && left.output_tokens == right.output_tokens
        && left.total_tokens == right.total_tokens
}

// Cache-write enrichment has varied independently between the two wire records.
fn covers_counts(total: &TokenTotals, part: &TokenTotals) -> bool {
    total.input_tokens >= part.input_tokens
        && total.cached_input_tokens >= part.cached_input_tokens
        && total.output_tokens >= part.output_tokens
        && total.reasoning_output_tokens >= part.reasoning_output_tokens
        && total.total_tokens >= part.total_tokens
}

fn same_counts(left: &TokenTotals, right: &TokenTotals) -> bool {
    covers_counts(left, right) && covers_counts(right, left)
}

fn parse_token_totals(v: &Value) -> TokenTotals {
    let input_tokens = v.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cached_input_tokens = v
        .get("cached_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(input_tokens);
    let output_tokens = v.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    TokenTotals {
        input_tokens,
        cached_input_tokens,
        cache_creation_input_tokens: v
            .get("cache_write_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(input_tokens.saturating_sub(cached_input_tokens)),
        output_tokens,
        reasoning_output_tokens: v
            .get("reasoning_output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(output_tokens),
        total_tokens: v.get("total_tokens").and_then(Value::as_u64).unwrap_or(0),
        ..Default::default()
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
        ..Default::default()
    }
}

pub fn parse_file(path: &Path, archived: bool) -> anyhow::Result<Option<Session>> {
    let mut p = SessionParser::new(path.to_path_buf(), archived);
    p.parse_to_end()?;
    Ok(p.session)
}
