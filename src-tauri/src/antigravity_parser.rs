//! Antigravity CLI and desktop share the same trajectory layout. The full
//! transcript supplies turns, and the conversation SQLite store supplies
//! generation usage, including calls omitted by older transcript exporters.
mod database;

use crate::model::{storage_id_for_session, Session, TokenHistoryPoint, TurnInfo, TurnStatus};
use crate::provider::{antigravity_provider_id, IncrementalProviderParser};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};

pub(crate) const UNREPORTED_MODEL: &str = "Unreported model";
const TRANSCRIPT: &str = "transcript_full.jsonl";

fn conversation_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, byte)| match i {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

pub(crate) fn conversation(path: &Path) -> Option<(&Path, &str)> {
    let logs = path.parent()?;
    let generated = logs.parent()?;
    let conversation = generated.parent()?;
    let brain = conversation.parent()?;
    let id = conversation.file_name()?.to_str()?;
    (path.file_name()? == TRANSCRIPT
        && logs.file_name()? == "logs"
        && generated.file_name()? == ".system_generated"
        && brain.file_name()? == "brain"
        && conversation_id(id))
    .then_some((brain.parent()?, id))
}

pub(crate) fn transcript_for_database(path: &Path) -> Option<PathBuf> {
    let dir = path.parent()?;
    if dir.file_name()? != "conversations" {
        return None;
    }
    let file = path.file_name()?.to_str()?;
    let id = file
        .strip_suffix(".db")
        .or_else(|| file.strip_suffix(".db-wal"))
        .or_else(|| file.strip_suffix(".db-shm"))?;
    let root = dir.parent()?;
    conversation_id(id).then(|| {
        root.join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs")
            .join(TRANSCRIPT)
    })
}

fn collect_from_brain_dir(brain_dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(brain_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        if !conversation_id(id) {
            continue;
        }
        // Skip symlinks to match `scanner`'s `follow_links(false)` invariant.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let candidate = entry
            .path()
            .join(".system_generated")
            .join("logs")
            .join(TRANSCRIPT);
        if std::fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.is_file())
            && conversation(&candidate).is_some()
        {
            out.push(candidate);
        }
    }
}

/// Discovers Antigravity transcripts directly from `<root>/brain/<uuid>/…`
/// without traversing sibling `worktrees/`, `scratch/`, `cache/`, or other
/// non-transcript subtrees that can contain tens of thousands of entries.
pub(crate) fn discover_files(root: &Path) -> Vec<PathBuf> {
    if !root.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if root.file_name().and_then(|name| name.to_str()) == Some("brain") {
        collect_from_brain_dir(root, &mut out);
        return out;
    }
    let brain = root.join("brain");
    if brain.is_dir() {
        collect_from_brain_dir(&brain, &mut out);
        return out;
    }
    // Support 1-level wrapper roots (e.g. a backup parent holding
    // `antigravity/` and `antigravity-cli/`).
    let Ok(children) = std::fs::read_dir(root) else {
        return out;
    };
    for child in children.flatten() {
        let Ok(file_type) = child.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let nested_brain = child.path().join("brain");
        if nested_brain.is_dir() {
            collect_from_brain_dir(&nested_brain, &mut out);
        }
    }
    out
}

/// Scopes filesystem watches to Antigravity's `brain` (recursive) and
/// `conversations` (non-recursive) subtrees so unrelated `worktrees/`,
/// `scratch/`, and `cache/` activity never floods or stalls the watcher.
pub(crate) fn watch_targets(root: &Path) -> Vec<(PathBuf, notify::RecursiveMode)> {
    use notify::RecursiveMode;
    if root.file_name().and_then(|name| name.to_str()) == Some("brain") {
        return vec![(root.to_path_buf(), RecursiveMode::Recursive)];
    }
    let brain = root.join("brain");
    let conversations = root.join("conversations");
    let mut targets = Vec::new();
    if brain.is_dir() {
        targets.push((brain, RecursiveMode::Recursive));
    }
    if conversations.is_dir() {
        targets.push((conversations, RecursiveMode::NonRecursive));
    }
    if targets.is_empty() {
        targets.push((root.to_path_buf(), RecursiveMode::Recursive));
    }
    targets
}

pub(crate) struct AntigravityParser {
    path: PathBuf,
    session: Option<Session>,
}

impl AntigravityParser {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            session: None,
        }
    }
}

impl IncrementalProviderParser for AntigravityParser {
    fn parse_to_end(&mut self) -> anyhow::Result<bool> {
        // Antigravity can regenerate its transcript and update SQLite
        // independently. Re-read this one conversation on either change, but
        // avoid reporting an update when the materialized session is unchanged.
        let next = parse_file(&self.path)?;
        let changed = match (&self.session, &next) {
            (None, None) => false,
            (Some(prev), Some(curr)) => {
                prev.last_event_at != curr.last_event_at
                    || prev.tokens_total != curr.tokens_total
                    || prev.turns.len() != curr.turns.len()
                    || prev.tool_observations.len() != curr.tool_observations.len()
                    || prev.tokens_history.len() != curr.tokens_history.len()
                    || prev.model != curr.model
                    || prev.total_turns != curr.total_turns
            }
            _ => true,
        };
        if changed {
            self.session = next;
        }
        Ok(changed && self.session.is_some())
    }

    fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }
}

#[derive(Deserialize)]
struct Step {
    step_index: u64,
    #[serde(rename = "type")]
    kind: String,
    source: Option<String>,
    status: Option<String>,
    created_at: DateTime<Utc>,
    content: Option<String>,
    model: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ToolCall {
    name: String,
}

impl Step {
    fn agrees_with(&self, generation: &database::Generation) -> bool {
        let usage = &generation.tokens;
        self.input_tokens.is_none_or(|n| {
            n == usage.input_tokens - usage.cached_input_tokens - usage.cache_creation_input_tokens
        }) && self
            .cache_read_tokens
            .is_none_or(|n| n == usage.cached_input_tokens)
            && self.output_tokens.is_none_or(|n| n == usage.output_tokens)
    }
}

pub(crate) fn parse_file(path: &Path) -> anyhow::Result<Option<Session>> {
    let Some((root, id)) = conversation(path) else {
        return Ok(None);
    };
    let mut reader = BufReader::new(crate::transcript::open_source(path, root)?);
    let mut buffer = Vec::new();
    let mut generations = match database::read_generations(root, id) {
        Ok(map) => map,
        Err(database::ReadGenerationsError::InvalidLayout(err)) => return Err(err),
        Err(database::ReadGenerationsError::Unavailable(err)) => {
            tracing::warn!(
                "Antigravity usage database unavailable for {}; keeping transcript turns: {}",
                id,
                err
            );
            HashMap::new()
        }
    };
    let mut consumed = HashSet::new();
    let mut session = None;
    let mut ordinal = 0;
    loop {
        match crate::parser::read_bounded_line(&mut reader, &mut buffer)? {
            crate::parser::BoundedLine::Eof | crate::parser::BoundedLine::Partial => break,
            crate::parser::BoundedLine::Oversized(_) => {
                tracing::warn!("skipping oversized Antigravity step in {}", id);
                continue;
            }
            crate::parser::BoundedLine::Complete(_) => {}
        }
        if let Ok(step) = serde_json::from_slice::<Step>(&buffer) {
            let session =
                session.get_or_insert_with(|| new_session(path, root, id, step.created_at));
            session.last_event_at = session.last_event_at.max(step.created_at);
            match step.kind.as_str() {
                "USER_INPUT" if step.source.as_deref() == Some("USER_EXPLICIT") => {
                    open_turn(session, &step, ordinal);
                }
                "PLANNER_RESPONSE" => {
                    let generation = generations
                        .get(&step.step_index)
                        .filter(|g| step.agrees_with(g))
                        .cloned();
                    let effective_model = step
                        .model
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| generation.as_ref().and_then(|g| g.model.clone()));
                    if let Some(model) = &effective_model {
                        session.model = Some(model.clone());
                    }
                    if let Some(generation) = generation {
                        if consumed.insert(generation.row) {
                            apply_generation(session, &step, generation, effective_model.clone());
                        }
                        generations.remove(&step.step_index);
                    }
                    apply_response(session, step, ordinal, effective_model);
                }
                _ => {}
            }
            ordinal += 1;
        }
    }
    if let Some(session) = session.as_mut() {
        session.total_turns = session
            .turns
            .iter()
            .filter(|turn| turn.status == TurnStatus::Completed)
            .count() as u32;
        crate::telemetry::refresh_session(session);
    }
    Ok(session)
}

fn new_session(path: &Path, root: &Path, id: &str, started_at: DateTime<Utc>) -> Session {
    let harness = antigravity_provider_id();
    Session {
        id: id.to_owned(),
        storage_id: storage_id_for_session(&harness, id),
        harness,
        thread_name: None,
        forked_from_id: None,
        parent_thread_id: None,
        agent_path: None,
        agent_nickname: None,
        file_path: path.to_string_lossy().into_owned(),
        gemini_source: None,
        source_availability: Default::default(),
        lifecycle: Default::default(),
        archived: false,
        started_at,
        last_event_at: started_at,
        working_directory: None,
        originator: match root.file_name().and_then(|name| name.to_str()) {
            Some("antigravity-cli") => Some("CLI".into()),
            Some("antigravity") => Some("Desktop".into()),
            _ => None,
        },
        source: None,
        subagent_id_is_path_fallback: false,
        history_mode: None,
        memory_mode: None,
        cli_version: None,
        model_provider: None,
        model: None,
        service_tier: None,
        plan_type: None,
        credits_unlimited: None,
        credits_balance: None,
        context_window: None,
        latest_context_tokens: None,
        total_turns: 0,
        first_user_message: None,
        tokens_total: Default::default(),
        tokens_by_model: HashMap::new(),
        tokens_history: Vec::new(),
        claude_worktree_history: None,
        legacy_token_deltas: Default::default(),
        codex_usage_lineage: None,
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
    }
}

pub(crate) fn user_request(content: &str) -> &str {
    content
        .split_once("<USER_REQUEST>")
        .and_then(|(_, rest)| rest.split_once("</USER_REQUEST>"))
        .map_or(content, |(request, _)| request)
        .trim()
}

fn open_turn(session: &mut Session, step: &Step, ordinal: usize) {
    let prompt = user_request(step.content.as_deref().unwrap_or_default());
    if let Some(turn) = session.turns.last_mut() {
        if turn.status == TurnStatus::InProgress {
            turn.status = TurnStatus::Aborted;
        }
    }
    if session.first_user_message.is_none() && !prompt.is_empty() {
        session.first_user_message = Some(prompt.chars().take(200).collect());
    }
    session.turns.push(TurnInfo {
        turn_id: format!("{}:{ordinal}", step.step_index),
        index: session.turns.len() as u32 + 1,
        started_at: Some(step.created_at),
        user_message: (!prompt.is_empty()).then(|| prompt.chars().take(500).collect()),
        ..Default::default()
    });
}

fn apply_generation(
    session: &mut Session,
    step: &Step,
    generation: database::Generation,
    effective_model: Option<String>,
) {
    let delta = generation.tokens;
    let total = session
        .tokens_total
        .total_tokens
        .checked_add(delta.total_tokens);
    if total.is_none_or(|total| i64::try_from(total).is_err()) {
        return;
    }
    let bucket = effective_model.unwrap_or_else(|| UNREPORTED_MODEL.to_owned());
    session.tokens_total += &delta;
    session.latest_context_tokens = Some(delta.total_tokens);
    *session.tokens_by_model.entry(bucket.clone()).or_default() += &delta;
    if let Some(turn) = session.turns.last_mut() {
        if turn.tokens.total_tokens == 0 {
            turn.model = Some(bucket.clone());
        } else if turn.model.as_deref() != Some(&bucket) {
            turn.model = None;
        }
        turn.tokens += &delta;
    }
    session.tokens_history.push(TokenHistoryPoint {
        timestamp: step.created_at,
        model: Some(bucket),
        service_tier: None,
        request_input_tokens: Some(delta.input_tokens),
        total_tokens: session.tokens_total.total_tokens,
        delta,
    });
}

fn apply_response(
    session: &mut Session,
    step: Step,
    ordinal: usize,
    effective_model: Option<String>,
) {
    let turn_id = session.turns.last().map(|turn| turn.turn_id.clone());
    let has_tools = !step.tool_calls.is_empty();
    for (i, tool) in step.tool_calls.into_iter().enumerate() {
        if !tool.name.is_empty() {
            crate::telemetry::observe_call(
                &mut session.tool_observations,
                crate::telemetry::ToolCallInput {
                    call_id: format!("{}:{ordinal}:{i}", step.step_index),
                    turn_id: turn_id.clone(),
                    harness: session.harness.clone(),
                    model: effective_model.clone(),
                    timestamp: step.created_at,
                    name: tool.name,
                    namespace: None,
                    arguments: &serde_json::Value::Null,
                },
            );
        }
    }
    if let Some(turn) = session.turns.last_mut() {
        if turn.model.is_none() && turn.tokens.total_tokens == 0 {
            turn.model = effective_model;
        }
        if let Some(reply) = step.content.filter(|text| !text.trim().is_empty()) {
            turn.last_agent_message = Some(reply.chars().take(500).collect());
        }
        if step.status.as_deref() == Some("DONE") && !has_tools {
            turn.status = TurnStatus::Completed;
            turn.completed_at = Some(step.created_at);
            turn.duration_ms = turn
                .started_at
                .and_then(|start| (step.created_at - start).num_milliseconds().try_into().ok());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_files_scopes_to_brain_uuid_logs_and_skips_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let id_a = "11111111-2222-3333-4444-555555555555";
        let id_b = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

        let make_transcript = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}\n").unwrap();
        };

        // Direct antigravity root layout.
        let desktop = dir.path().join("antigravity");
        let valid_a = desktop
            .join("brain")
            .join(id_a)
            .join(".system_generated/logs")
            .join(TRANSCRIPT);
        make_transcript(&valid_a);
        // Decoy transcripts under worktrees, scratch, non-UUID brain dir, and non-logs path.
        make_transcript(
            &desktop
                .join("worktrees/repo/brain")
                .join(id_a)
                .join(".system_generated/logs")
                .join(TRANSCRIPT),
        );
        make_transcript(
            &desktop
                .join("scratch/proj/brain")
                .join(id_a)
                .join(".system_generated/logs")
                .join(TRANSCRIPT),
        );
        make_transcript(
            &desktop
                .join("brain/not-a-uuid/.system_generated/logs")
                .join(TRANSCRIPT),
        );
        make_transcript(
            &desktop
                .join("brain")
                .join(id_a)
                .join("other")
                .join(TRANSCRIPT),
        );

        assert_eq!(discover_files(&desktop), vec![valid_a.clone()]);
        assert_eq!(
            discover_files(&desktop.join("brain")),
            vec![valid_a.clone()]
        );

        // 1-level wrapper root holding both `antigravity/` and `antigravity-cli/`.
        let cli = dir.path().join("antigravity-cli");
        let valid_b = cli
            .join("brain")
            .join(id_b)
            .join(".system_generated/logs")
            .join(TRANSCRIPT);
        make_transcript(&valid_b);

        let mut discovered = discover_files(dir.path());
        discovered.sort();
        let mut expected = vec![valid_a, valid_b];
        expected.sort();
        assert_eq!(discovered, expected);
    }
}
