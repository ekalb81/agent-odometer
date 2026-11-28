use crate::model::{
    Harness, Session, TaskCategory, TokenTotals, ToolKind, ToolOutcome, TurnStatus,
};
use crate::query_control::QueryControl;
use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

type Window = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);
const MAX_SAMPLES: usize = 10_000;

#[derive(Default, Serialize)]
pub struct ModelComparison {
    pub sessions: usize,
    pub examined: usize,
    pub exclusions: ModelComparisonExclusions,
    pub samples: Vec<ModelComparisonSample>,
}

#[derive(Default, Serialize)]
pub struct ModelComparisonExclusions {
    incomplete: usize,
    no_recorded_edit: usize,
    missing_or_ambiguous_usage: usize,
    crosses_window: usize,
    mixed_models: usize,
    unknown_model: usize,
}

#[derive(Serialize)]
pub struct ModelComparisonSample {
    session_id: String,
    turn_id: String,
    turn_index: u32,
    harness: Harness,
    model: String,
    category: Option<TaskCategory>,
    completed_at: DateTime<Utc>,
    tokens: u64,
}

fn known_model(model: &str) -> bool {
    !model.trim().is_empty() && model != "unknown" && model != "<synthetic>"
}

pub(crate) fn compare(
    sessions: &[Arc<Session>],
    (from, to): Window,
    control: &QueryControl,
) -> Result<ModelComparison> {
    let mut result = ModelComparison {
        sessions: sessions.len(),
        ..Default::default()
    };
    for session in sessions {
        control.check()?;
        let mut edits = BTreeSet::new();
        let mut tool_models: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for observation in &session.tool_observations {
            control.consume_row()?;
            if let Some(id) = observation.turn_id.as_deref() {
                if observation.kind == ToolKind::Mutation
                    && observation.outcome == ToolOutcome::Success
                {
                    edits.insert(id);
                }
                if let Some(model) = observation
                    .model
                    .as_deref()
                    .filter(|model| known_model(model))
                {
                    tool_models.entry(id).or_default().insert(model);
                }
            }
        }

        // Token events don't carry turn IDs. Prove a unique, non-overlapping
        // timestamp window and require its usage to reconcile to the recorded turn.
        let mut turns: Vec<_> = session.turns.iter().collect();
        turns.sort_unstable_by_key(|turn| {
            (turn.started_at.unwrap_or(session.started_at), turn.index)
        });
        let mut events: Vec<_> = session
            .tokens_history
            .iter()
            .filter(|event| event.delta != TokenTotals::default())
            .collect();
        events.sort_unstable_by_key(|event| event.timestamp);
        let mut previous_end = None::<DateTime<Utc>>;
        for (index, turn) in turns.iter().enumerate() {
            control.consume_row()?;
            let start = turn.started_at.unwrap_or(session.started_at);
            let next_start = turns
                .get(index + 1)
                .map(|next| next.started_at.unwrap_or(session.started_at));
            let end = turn
                .completed_at
                .or(next_start)
                .unwrap_or(session.last_event_at)
                .max(start);
            let overlaps_turn = previous_end.is_some_and(|end| end >= start)
                || next_start.is_some_and(|next| next <= end);
            previous_end = Some(previous_end.map_or(end, |previous| previous.max(end)));

            if from.is_some_and(|from| end < from) || to.is_some_and(|to| start > to) {
                continue;
            }
            result.examined += 1;
            if !edits.contains(turn.turn_id.as_str()) {
                result.exclusions.no_recorded_edit += 1;
                continue;
            }
            if turn.status != TurnStatus::Completed {
                result.exclusions.incomplete += 1;
                continue;
            }
            let (Some(start), Some(end)) = (turn.started_at, turn.completed_at) else {
                result.exclusions.missing_or_ambiguous_usage += 1;
                continue;
            };
            if from.is_some_and(|from| start < from) || to.is_some_and(|to| end > to) {
                result.exclusions.crosses_window += 1;
                continue;
            }
            if overlaps_turn || end < start || turn.tokens.total_tokens == 0 {
                result.exclusions.missing_or_ambiguous_usage += 1;
                continue;
            }

            let first = events.partition_point(|event| event.timestamp < start);
            let last = events.partition_point(|event| event.timestamp <= end);
            let mut models = tool_models
                .remove(turn.turn_id.as_str())
                .unwrap_or_default();
            if let Some(model) = turn.model.as_deref().filter(|model| known_model(model)) {
                models.insert(model);
            }
            let mut totals = TokenTotals::default();
            let mut unknown = false;
            for event in &events[first..last] {
                control.consume_row()?;
                totals += &event.delta;
                if let Some(model) = event.model.as_deref().filter(|model| known_model(model)) {
                    models.insert(model);
                } else {
                    unknown = true;
                }
            }
            if totals != turn.tokens {
                result.exclusions.missing_or_ambiguous_usage += 1;
            } else if models.len() > 1 {
                result.exclusions.mixed_models += 1;
            } else if let Some(model) = models.first().filter(|_| !unknown) {
                if result.samples.len() == MAX_SAMPLES {
                    bail!("More than {MAX_SAMPLES} eligible turns. Narrow the date or project filters.");
                }
                result.samples.push(ModelComparisonSample {
                    session_id: session.effective_storage_id(),
                    turn_id: turn.turn_id.clone(),
                    turn_index: turn.index,
                    harness: session.harness.clone(),
                    model: (*model).to_owned(),
                    category: (turn.classification.confidence > 0.0)
                        .then_some(turn.classification.category),
                    completed_at: end,
                    tokens: totals.total_tokens,
                });
            } else {
                result.exclusions.unknown_model += 1;
            }
        }
    }
    result.samples.sort_unstable_by(|a, b| {
        b.completed_at
            .cmp(&a.completed_at)
            .then_with(|| a.session_id.cmp(&b.session_id))
            .then_with(|| a.turn_index.cmp(&b.turn_index))
    });
    control.check()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{TokenHistoryPoint, ToolObservation, ToolOrigin, TurnInfo};
    use crate::parser::SessionParser;
    use chrono::Duration;

    fn session(models: &[Option<&str>]) -> Session {
        let mut parser = SessionParser::new("synthetic.jsonl".into(), false);
        parser.apply_line(
            r#"{"timestamp":"2026-07-27T12:00:00Z","type":"session_meta","payload":{"id":"edits","timestamp":"2026-07-27T12:00:00Z"}}"#,
        ).unwrap();
        let mut session = parser.session.unwrap();
        let start = session.started_at;
        let end = start + Duration::seconds(4);
        session.last_event_at = end;
        session.turns.push(TurnInfo {
            turn_id: "edit-1".into(),
            index: 1,
            model: Some("model-a".into()),
            status: TurnStatus::Completed,
            started_at: Some(start),
            completed_at: Some(end),
            ..Default::default()
        });
        for (i, model) in models.iter().enumerate() {
            let delta = TokenTotals {
                input_tokens: 10,
                total_tokens: 10,
                ..Default::default()
            };
            session.turns[0].tokens += &delta;
            session.tokens_history.push(TokenHistoryPoint {
                timestamp: start + Duration::seconds(i as i64 + 1),
                model: model.map(str::to_owned),
                service_tier: None,
                request_input_tokens: Some(10),
                total_tokens: session.turns[0].tokens.total_tokens,
                delta,
            });
        }
        session.tool_observations.push(ToolObservation {
            call_id: "call-1".into(),
            turn_id: Some("edit-1".into()),
            harness: session.harness.clone(),
            model: Some("model-a".into()),
            timestamp: start + Duration::seconds(2),
            kind: ToolKind::Mutation,
            name: "apply_patch".into(),
            namespace: None,
            providers: Vec::new(),
            effective_tools: Vec::new(),
            target: None,
            resource_id: None,
            origin: ToolOrigin::Core,
            shell_family: None,
            language: None,
            outcome: ToolOutcome::Success,
            duration_ms: None,
            output_bytes: 0,
        });
        session
    }

    #[test]
    fn requires_reconciled_single_model_usage_and_successful_recorded_edits() {
        let eligible = session(&[Some("model-a"), Some("model-a")]);
        let mixed = session(&[Some("model-b"), Some("model-a")]);
        let unknown = session(&[None, Some("model-a")]);
        let mut missing = session(&[Some("model-a")]);
        missing.tokens_history.clear();
        let mut failed = session(&[Some("model-a")]);
        failed.tool_observations[0].outcome = ToolOutcome::Failure;
        let mut aborted = session(&[Some("model-a")]);
        aborted.turns[0].status = TurnStatus::Aborted;
        let sessions = [eligible, mixed, unknown, missing, failed, aborted].map(Arc::new);
        let report = compare(&sessions, (None, None), &QueryControl::default()).unwrap();
        assert_eq!(report.examined, 6);
        assert_eq!(report.samples.len(), 1);
        assert_eq!(report.samples[0].turn_id, "edit-1");
        assert_eq!(report.samples[0].tokens, 20);
        assert_eq!(report.exclusions.mixed_models, 1);
        assert_eq!(report.exclusions.unknown_model, 1);
        assert_eq!(report.exclusions.missing_or_ambiguous_usage, 1);
        assert_eq!(report.exclusions.no_recorded_edit, 1);
        assert_eq!(report.exclusions.incomplete, 1);
    }

    #[test]
    fn excludes_partial_turns_and_ambiguous_boundaries() {
        let mut session = session(&[Some("model-a"), Some("model-a")]);
        let from = session.started_at + Duration::seconds(1);
        let report = compare(
            &[Arc::new(session.clone())],
            (Some(from), None),
            &QueryControl::default(),
        )
        .unwrap();
        assert!(report.samples.is_empty());
        assert_eq!(report.exclusions.crosses_window, 1);

        session.turns.push(TurnInfo {
            index: 2,
            turn_id: "another-turn".into(),
            started_at: session.turns[0].completed_at,
            ..Default::default()
        });
        let report = compare(&[Arc::new(session)], (None, None), &QueryControl::default()).unwrap();
        assert!(report.samples.is_empty());
        assert_eq!(report.exclusions.missing_or_ambiguous_usage, 1);
    }
}
