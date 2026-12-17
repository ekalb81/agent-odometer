//! Incremental parser for Gemini CLI session logs
//! (`~/.gemini/tmp/<project-hash>/chats/session-*.jsonl`).
//!
//! Only the JSONL session format (Gemini CLI >= 0.39) is supported; see
//! `provider::GEMINI_CLI_DESCRIPTOR` for why the earlier single-JSON-document
//! format is deliberately out of scope. The shape below is not documented by
//! Google as a stable on-disk schema; it is reconstructed from Gemini CLI's
//! own session-management documentation plus two independent third-party
//! local-usage tools (`ccusage`, `codeburn`) that read real installs. Every
//! field this parser reads is corroborated by at least one of those sources;
//! see the issue #40 PR body for citations. Fields those tools observe but do
//! not attribute a stable meaning to (`tokens.tool`) are intentionally left
//! unread rather than guessed at.
//!
//! Two invariants specific to this format:
//! - The first line is a header record (`sessionId`, `startTime`, and
//!   optionally `projectHash`/`lastUpdated`/`kind`) with no `type` field.
//!   Every later line is a message record (`id`, `timestamp`, `type`) with no
//!   `sessionId`/`startTime`. A session has no identity until its header line
//!   has been read in full.
//! - Gemini's `tokens.input` is the gross prompt-token count and already
//!   INCLUDES `tokens.cached`, matching the viewer's convention that cached
//!   input is a subset of input (same mapping already used for Claude Code).
//!   `tokens.thoughts` (extended-thinking tokens) is a subset of output and
//!   billed at the output rate, so it is folded into `output_tokens` and also
//!   reported as `reasoning_output_tokens`. Gemini has no cache-creation
//!   ("cache write") token dimension, so that field is always 0.

use crate::model::{
    storage_id_for_session, GeminiSourceProof, Session, SourceAvailability, TokenHistoryPoint,
    TokenTotals, TurnStatus,
};
use crate::provider::gemini_cli_provider_id;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Max characters retained for per-turn prompt previews, matching the limit
/// Claude Code's parser uses for the same purpose.
const TURN_MESSAGE_LIMIT: usize = 500;

pub struct GeminiSessionParser {
    pub session: Option<Session>,
    pub byte_offset: u64,
    pub file_path: PathBuf,
    /// A repeated id revises the message in its original source position.
    message_index: HashMap<String, usize>,
    messages: Vec<GeminiMessage>,
    source_digest: Sha256,
    first_legacy_event: Option<TokenHistoryPoint>,
    /// Tool-call `id`s already observed (Gemini logs one record per call, so
    /// this guards against a line being re-applied after a watcher restart).
    seen_tool_ids: HashSet<String>,
}

struct GeminiMessage {
    turn_index: Option<usize>,
    timestamp: Option<DateTime<Utc>>,
    model: Option<String>,
    text: Option<String>,
    usage: Option<TokenTotals>,
}

impl GeminiSessionParser {
    pub fn new(file_path: PathBuf) -> Self {
        Self {
            session: None,
            byte_offset: 0,
            file_path,
            message_index: HashMap::new(),
            messages: Vec::new(),
            source_digest: Sha256::new(),
            first_legacy_event: None,
            seen_tool_ids: HashSet::new(),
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
            match crate::parser::read_bounded_line(&mut reader, &mut line)? {
                crate::parser::BoundedLine::Eof | crate::parser::BoundedLine::Partial => break,
                crate::parser::BoundedLine::Oversized(n) => {
                    self.byte_offset = start + n as u64;
                    tracing::warn!("skipping oversized line ({} bytes) at offset {}", n, start);
                    continue;
                }
                crate::parser::BoundedLine::Complete(n) => {
                    self.byte_offset = start + n as u64;
                    self.source_digest.update(&line);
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

            match self.apply_line(trimmed) {
                Ok(()) => updated = true,
                Err(e) => tracing::warn!("skipping unparseable line at offset {}: {}", start, e),
            }
        }

        if updated {
            self.refresh_session();
        }
        Ok(updated)
    }

    fn reset_for_replaced_file(&mut self) {
        self.session = None;
        self.byte_offset = 0;
        self.message_index.clear();
        self.messages.clear();
        self.source_digest = Sha256::new();
        self.first_legacy_event = None;
        self.seen_tool_ids.clear();
    }

    fn apply_line(&mut self, line: &str) -> anyhow::Result<()> {
        let root: Value = serde_json::from_str(line)?;

        let has_type = root.get("type").and_then(Value::as_str);
        let has_header_fields = root.get("sessionId").and_then(Value::as_str).is_some()
            && root.get("startTime").is_some();

        if self.session.is_none() {
            if has_type.is_none() && has_header_fields {
                self.ensure_session(&root);
            }
            return Ok(());
        }

        let Some(record_type) = has_type else {
            return Ok(());
        };

        let timestamp: Option<DateTime<Utc>> = root
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| s.parse().ok());

        if let (Some(s), Some(ts)) = (self.session.as_mut(), timestamp) {
            if ts > s.last_event_at {
                s.last_event_at = ts;
            }
        }

        match record_type {
            "user" => self.handle_user(&root, timestamp),
            "gemini" => self.handle_gemini(&root, timestamp),
            // "info" and any future record types carry no aggregate data.
            _ => {}
        }

        Ok(())
    }

    fn ensure_session(&mut self, header: &Value) {
        let Some(session_id) = header.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        if session_id.is_empty() {
            return;
        }
        let Some(started_at) = header
            .get("startTime")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<DateTime<Utc>>().ok())
        else {
            return;
        };

        self.session = Some(Session {
            id: session_id.to_owned(),
            storage_id: storage_id_for_session(&gemini_cli_provider_id(), session_id),
            harness: gemini_cli_provider_id(),
            thread_name: None,
            forked_from_id: None,
            parent_thread_id: None,
            agent_path: None,
            agent_nickname: None,
            file_path: self.file_path.to_string_lossy().into_owned(),
            gemini_source: None,
            source_availability: SourceAvailability::Present,
            lifecycle: crate::model::SessionLifecycle::Present,
            archived: false,
            started_at,
            last_event_at: started_at,
            // Gemini CLI's session log does not record the working
            // directory. `projectHash` is an opaque hash of the project
            // root, not a decodable path, so it cannot fill this field
            // either — left None rather than guessed at.
            working_directory: None,
            originator: None,
            source: None,
            subagent_id_is_path_fallback: false,
            history_mode: None,
            memory_mode: None,
            // Gemini CLI does not stamp a CLI version on session records.
            cli_version: None,
            model_provider: Some("google".into()),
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
            tokens_by_model: Default::default(),
            claude_worktree_history: None,
            legacy_token_deltas: Default::default(),
            codex_usage_lineage: None,
            tokens_history: Vec::new(),
            rate_limits_history: Vec::new(),
            turns: Vec::new(),
            tool_catalog: Default::default(),
            tool_observations: Vec::new(),
            tool_metrics: Default::default(),
            tool_metrics_by_model: Default::default(),
            category_totals: Default::default(),
            optimization_findings: Vec::new(),
            project_key: None,
            project_label: None,
            project_provenance: None,
        });
    }

    fn handle_user(&mut self, root: &Value, timestamp: Option<DateTime<Utc>>) {
        let Some(prompt) = user_message_text(root) else {
            return;
        };
        let turn_id = root
            .get("id")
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

        if s.first_user_message.is_none() {
            s.first_user_message = Some(truncated.chars().take(200).collect());
        }

        let index = s.turns.len() as u32 + 1;
        s.turns.push(crate::model::TurnInfo {
            turn_id,
            index,
            started_at: timestamp,
            user_message: Some(truncated),
            ..Default::default()
        });
    }

    fn handle_gemini(&mut self, root: &Value, timestamp: Option<DateTime<Utc>>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let id = root
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let index = id
            .map(|id| {
                *self
                    .message_index
                    .entry(id.to_owned())
                    .or_insert(self.messages.len())
            })
            .unwrap_or(self.messages.len());
        let record_model = root.get("model").and_then(Value::as_str);
        let usage = usage_to_totals(root);
        if index == self.messages.len() {
            if self.first_legacy_event.is_none() && id.is_some() {
                if let (Some(delta), Some(ts)) =
                    (usage.as_ref().filter(|usage| has_usage(usage)), timestamp)
                {
                    let model = record_model.map(str::to_owned);
                    self.first_legacy_event =
                        Some(usage_point(&mut TokenTotals::default(), delta, ts, model));
                }
            }
            self.messages.push(GeminiMessage {
                turn_index: session.turns.len().checked_sub(1),
                timestamp,
                model: None,
                text: None,
                usage: None,
            });
        }
        let message = &mut self.messages[index];
        // The provider retains the message timestamp when appending revisions.
        // Keep the original date and turn for delayed usage.
        message.timestamp = message.timestamp.or(timestamp);
        if let Some(model) = record_model {
            message.model = Some(model.to_owned());
        }
        if let Some(text) = last_text(root) {
            message.text = Some(text);
        }
        if let (Some(_), Some(usage)) = (id, usage) {
            message.usage = Some(usage);
        }

        if let Some(ts) = timestamp {
            let turn_id = session.turns.last().map(|turn| turn.turn_id.clone());
            for (call_id, name, args, status) in tool_calls_of(root) {
                if call_id.is_empty() || !self.seen_tool_ids.insert(call_id.clone()) {
                    continue;
                }
                crate::telemetry::observe_call(
                    &mut session.tool_observations,
                    crate::telemetry::ToolCallInput {
                        call_id: call_id.clone(),
                        turn_id: turn_id.clone(),
                        harness: gemini_cli_provider_id(),
                        model: record_model.map(str::to_owned),
                        timestamp: ts,
                        name,
                        namespace: None,
                        arguments: &args,
                    },
                );
                // Gemini logs settled tool calls alongside the message.
                crate::telemetry::observe_result(
                    &mut session.tool_observations,
                    &call_id,
                    outcome_from_status(status.as_deref()),
                    None,
                    Some(ts),
                    0,
                );
            }
        }
    }

    fn refresh_session(&mut self) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        session.gemini_source = Some(GeminiSourceProof {
            bytes: self.byte_offset,
            sha256: self.source_digest.clone().finalize().into(),
            first_legacy_event: self.first_legacy_event.clone(),
        });
        session.model = None;
        session.total_turns = 0;
        session.tokens_total = TokenTotals::default();
        session.tokens_by_model.clear();
        session.tokens_history.clear();
        session.latest_context_tokens = None;
        let turn_count = session.turns.len();
        for (index, turn) in session.turns.iter_mut().enumerate() {
            turn.tokens = TokenTotals::default();
            turn.status = if index + 1 == turn_count {
                TurnStatus::InProgress
            } else {
                TurnStatus::Aborted
            };
            turn.model = None;
            turn.completed_at = None;
            turn.duration_ms = None;
            turn.last_agent_message = None;
        }
        for message in &self.messages {
            let model = &message.model;
            if model.is_some() {
                session.model.clone_from(model);
            }
            let turn = message.turn_index.map(|index| &mut session.turns[index]);
            let usage = message.usage.as_ref().filter(|delta| has_usage(delta));
            if let (Some(delta), Some(ts)) = (usage, message.timestamp) {
                let point = usage_point(&mut session.tokens_total, delta, ts, model.clone());
                session.latest_context_tokens = Some(delta.total_tokens);
                if let Some(model) = model {
                    let entry = session.tokens_by_model.entry(model.clone()).or_default();
                    crate::model::add_totals(entry, delta);
                }
                session.tokens_history.push(point);
            }
            if let Some(turn) = turn {
                if turn.status != TurnStatus::Completed {
                    turn.status = TurnStatus::Completed;
                    session.total_turns += 1;
                }
                if model.is_some() {
                    turn.model.clone_from(model);
                }
                if let Some(ts) = message.timestamp {
                    turn.completed_at = Some(ts);
                    if let Some(started) = turn.started_at {
                        turn.duration_ms = (ts - started).num_milliseconds().try_into().ok();
                    }
                    if let Some(delta) = usage {
                        crate::model::add_totals(&mut turn.tokens, delta);
                    }
                }
                if message.text.is_some() {
                    turn.last_agent_message.clone_from(&message.text);
                }
            }
        }
        crate::telemetry::refresh_session(session);
    }
}

fn has_usage(delta: &TokenTotals) -> bool {
    delta.total_tokens > 0 || delta.cached_input_tokens > 0
}

fn usage_point(
    total: &mut TokenTotals,
    delta: &TokenTotals,
    timestamp: DateTime<Utc>,
    model: Option<String>,
) -> TokenHistoryPoint {
    crate::model::add_totals(total, delta);
    TokenHistoryPoint {
        timestamp,
        model,
        service_tier: None,
        request_input_tokens: Some(delta.input_tokens),
        total_tokens: total.total_tokens,
        delta: delta.clone(),
    }
}

/// Extracts the plain-text prompt from a `user` record's `content`, which is
/// either a bare string or an array of `{"text": "..."}` parts.
pub(crate) fn user_message_text(root: &Value) -> Option<String> {
    match root.get("content")? {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Array(parts) => {
            let joined = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            (!joined.trim().is_empty()).then_some(joined)
        }
        _ => None,
    }
}

/// Truncated text of a `gemini` record's `content`, same shape as the user
/// message content field.
fn last_text(root: &Value) -> Option<String> {
    let text = user_message_text(root)?;
    Some(text.trim().chars().take(TURN_MESSAGE_LIMIT).collect())
}

fn tool_calls_of(root: &Value) -> Vec<(String, String, Value, Option<String>)> {
    root.get("toolCalls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|call| {
            let id = call.get("id").and_then(Value::as_str)?.to_owned();
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            let args = call.get("args").cloned().unwrap_or(Value::Null);
            let status = call
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some((id, name, args, status))
        })
        .collect()
}

fn outcome_from_status(status: Option<&str>) -> crate::model::ToolOutcome {
    match status.map(str::to_ascii_lowercase).as_deref() {
        None => crate::model::ToolOutcome::Unknown,
        Some(s) if s.contains("pending") || s.contains("running") || s.contains("in_progress") => {
            crate::model::ToolOutcome::Pending
        }
        Some(s)
            if s.contains("error")
                || s.contains("fail")
                || s.contains("cancel")
                || s.contains("reject")
                || s.contains("denied") =>
        {
            crate::model::ToolOutcome::Failure
        }
        Some(s)
            if s == "success"
                || s == "ok"
                || s == "completed"
                || s == "succeeded"
                || s == "done" =>
        {
            crate::model::ToolOutcome::Success
        }
        Some(_) => crate::model::ToolOutcome::Unknown,
    }
}

fn tokens_field(tokens: &Value, key: &str) -> u64 {
    tokens.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Maps Gemini's token fields onto the viewer's TokenTotals convention.
/// `input` is already gross (inclusive of `cached`); `thoughts` is a subset
/// of output and billed at the output rate, so it is folded into
/// `output_tokens` and separately reported as `reasoning_output_tokens`.
/// Gemini has no cache-creation dimension, so that field is always 0. The
/// `tool` field Gemini also reports has no corroborated meaning across the
/// sources this parser is built from, so it is intentionally not read.
fn usage_to_totals(root: &Value) -> Option<TokenTotals> {
    let tokens = root.get("tokens")?;
    let fields = tokens.as_object()?;
    if !["input", "output", "cached", "thoughts"]
        .iter()
        .any(|key| fields.get(*key).is_some_and(Value::is_u64))
    {
        return None;
    }
    let input = tokens_field(tokens, "input");
    let cached = tokens_field(tokens, "cached").min(input);
    let thoughts = tokens_field(tokens, "thoughts");
    let output = tokens_field(tokens, "output").saturating_add(thoughts);
    Some(TokenTotals {
        input_tokens: input,
        cached_input_tokens: cached,
        cache_creation_input_tokens: 0,
        output_tokens: output,
        reasoning_output_tokens: thoughts.min(output),
        total_tokens: input.saturating_add(output),
        ..Default::default()
    })
}

/// Verify that both parsed observations are of the same raw append-only source.
pub(crate) fn proves_append(
    path: &Path,
    older: &GeminiSourceProof,
    newer: &GeminiSourceProof,
) -> std::io::Result<bool> {
    if older.bytes >= newer.bytes {
        return Ok(false);
    }
    let mut file = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let size = std::io::copy(&mut (&mut file).take(older.bytes), &mut digest)?;
    if size != older.bytes || <[u8; 32]>::from(digest.clone().finalize()) != older.sha256 {
        return Ok(false);
    }
    let suffix = newer.bytes - older.bytes;
    let size = std::io::copy(&mut file.take(suffix), &mut digest)?;
    Ok(size == suffix && <[u8; 32]>::from(digest.finalize()) == newer.sha256)
}

/// Recover the pre-revision parser's projection from the exact parsed bytes.
/// This is only needed to verify an older snapshot that predates source digests.
pub(crate) fn verified_legacy_history(
    path: &Path,
    source: &GeminiSourceProof,
) -> std::io::Result<Option<Vec<TokenHistoryPoint>>> {
    let mut reader = BufReader::new(std::fs::File::open(path)?.take(source.bytes));
    let mut digest = Sha256::new();
    let mut line = Vec::new();
    let mut message_ids = HashSet::new();
    let mut has_header = false;
    let mut events = Vec::new();
    let mut total = TokenTotals::default();
    while reader.read_until(b'\n', &mut line)? != 0 {
        digest.update(&line);
        let root = serde_json::from_slice::<Value>(&line);
        line.clear();
        let Ok(root) = root else { continue };
        let record_type = root.get("type").and_then(Value::as_str);
        if !has_header {
            has_header = record_type.is_none()
                && root
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
                && root
                    .get("startTime")
                    .and_then(Value::as_str)
                    .is_some_and(|timestamp| timestamp.parse::<DateTime<Utc>>().is_ok());
            continue;
        }
        if record_type != Some("gemini") {
            continue;
        }
        let Some(id) = root
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if !message_ids.insert(id.to_owned()) {
            continue;
        }
        let timestamp = root
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|ts| ts.parse().ok());
        if let (Some(delta), Some(ts)) = (usage_to_totals(&root).filter(has_usage), timestamp) {
            let model = root.get("model").and_then(Value::as_str).map(str::to_owned);
            events.push(usage_point(&mut total, &delta, ts, model));
        }
    }
    let matches =
        reader.get_ref().limit() == 0 && <[u8; 32]>::from(digest.finalize()) == source.sha256;
    Ok(matches.then_some(events))
}

pub fn parse_file(path: &Path) -> anyhow::Result<Option<Session>> {
    let mut parser = GeminiSessionParser::new(path.to_path_buf());
    parser.parse_to_end()?;
    Ok(parser.session)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_lines(path: &Path, lines: &[&str]) {
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
    }

    const HEADER: &str = r#"{"sessionId":"gsess-1","startTime":"2026-01-01T00:00:00Z","projectHash":"abc123","kind":"chat"}"#;
    const USER_TURN: &str = r#"{"id":"u1","timestamp":"2026-01-01T00:00:01Z","type":"user","content":"Add a helper function"}"#;
    const GEMINI_TURN: &str = r#"{"id":"g1","timestamp":"2026-01-01T00:00:02Z","type":"gemini","model":"gemini-2.5-pro","content":"Done.","tokens":{"input":120,"output":40,"cached":20,"thoughts":10,"tool":5,"total":170},"toolCalls":[{"id":"call-1","name":"write_file","args":{"path":"a.rs"},"status":"success"}]}"#;

    #[test]
    fn parses_header_turn_and_usage_with_cached_and_thoughts_subsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session-gsess-1.jsonl");
        write_lines(&path, &[HEADER, USER_TURN, GEMINI_TURN]);

        let session = parse_file(&path).unwrap().unwrap();
        assert_eq!(session.id, "gsess-1");
        assert_eq!(session.harness, gemini_cli_provider_id());
        assert_eq!(session.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(session.total_turns, 1);
        assert_eq!(session.turns.len(), 1);
        assert_eq!(session.turns[0].status, TurnStatus::Completed);

        let tokens = &session.tokens_total;
        assert_eq!(tokens.input_tokens, 120);
        assert_eq!(tokens.cached_input_tokens, 20);
        assert_eq!(tokens.cache_creation_input_tokens, 0);
        assert_eq!(tokens.output_tokens, 50); // 40 + 10 thoughts
        assert_eq!(tokens.reasoning_output_tokens, 10);
        assert_eq!(tokens.total_tokens, 170);

        assert_eq!(session.tool_observations.len(), 1);
        assert_eq!(
            session.tool_observations[0].outcome,
            crate::model::ToolOutcome::Success
        );
    }

    #[test]
    fn streamed_repeated_message_id_is_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session-gsess-2.jsonl");
        let header = r#"{"sessionId":"gsess-2","startTime":"2026-01-01T00:00:00Z"}"#;
        let user = r#"{"id":"u1","timestamp":"2026-01-01T00:00:01Z","type":"user","content":"hi"}"#;
        let reply = r#"{"id":"g1","timestamp":"2026-01-01T00:00:02Z","type":"gemini","model":"gemini-2.5-flash","tokens":{"input":10,"output":5}}"#;
        write_lines(&path, &[header, user, reply, reply]);

        let session = parse_file(&path).unwrap().unwrap();
        assert_eq!(session.tokens_total.input_tokens, 10);
        assert_eq!(session.tokens_history.len(), 1);
    }

    #[test]
    fn incremental_parse_matches_full_parse_and_tracks_partial_trailing_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session-gsess-3.jsonl");
        write_lines(&path, &[HEADER, USER_TURN, GEMINI_TURN]);
        let full = parse_file(&path).unwrap().unwrap();

        let bytes = std::fs::read(&path).unwrap();
        let first_newline = bytes.iter().position(|b| *b == b'\n').unwrap();
        // Truncate mid-header (before its terminating newline): no complete
        // record has been written yet, so no session should exist.
        std::fs::write(&path, &bytes[..first_newline - 5]).unwrap();
        let mut parser = GeminiSessionParser::new(path.clone());
        parser.parse_to_end().unwrap();
        assert!(
            parser.session.is_none(),
            "partial header line yields no session yet"
        );

        std::fs::write(&path, &bytes).unwrap();
        parser.parse_to_end().unwrap();
        let incremental = parser.session.unwrap();
        assert_eq!(incremental.tokens_total, full.tokens_total);
        assert_eq!(incremental.tokens_history, full.tokens_history);
        assert_eq!(incremental.total_turns, full.total_turns);
    }

    #[test]
    fn info_records_and_missing_content_are_ignored_without_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session-gsess-4.jsonl");
        let info =
            r#"{"id":"i1","timestamp":"2026-01-01T00:00:01Z","type":"info","content":"connected"}"#;
        write_lines(&path, &[HEADER, info]);
        let session = parse_file(&path).unwrap().unwrap();
        assert_eq!(session.total_turns, 0);
        assert_eq!(session.tokens_total.total_tokens, 0);
    }
}
