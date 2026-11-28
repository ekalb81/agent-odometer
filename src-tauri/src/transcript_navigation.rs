//! Explicit transcript navigation. Lookup results contain anchor metadata only.
use crate::{
    store::{AppState, HistoryReadinessKind},
    transcript::{
        self, TranscriptAvailability, TranscriptRequest, TranscriptStamp, MAX_RECORD_BYTES,
        MAX_SCAN_BYTES,
    },
    transcript_view::{spawn_event, spawn_sender_matches, SpawnEvent},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    sync::atomic::Ordering,
};

const LOOKUP_LIMIT: u64 = 32 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolLookupRequest {
    pub session_id: String,
    pub source: TranscriptStamp,
    pub call_id: String,
    pub offset: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ToolAnchor {
    pub record_id: String,
    pub block_index: usize,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ToolLookup {
    Scanned {
        calls: Vec<ToolAnchor>,
        results: Vec<ToolAnchor>,
        next_offset: Option<u64>,
    },
    Incomplete,
    Ambiguous,
    SourceChanged,
    Unavailable,
}

pub fn find_tool(state: &AppState, request: ToolLookupRequest) -> ToolLookup {
    if request.call_id.is_empty() || request.call_id.len() > MAX_RECORD_BYTES {
        return ToolLookup::Unavailable;
    }
    transcript::with_verified_source(
        state,
        &request.session_id,
        Some(&request.source.source_id),
        |mut file, source_id, observed, _, limited| {
            if observed != request.source.generation {
                return ToolLookup::SourceChanged;
            }
            if limited {
                return ToolLookup::Incomplete;
            }
            let result = scan_tool(
                &mut file,
                source_id,
                observed,
                &request.call_id,
                request.offset,
            );
            if transcript::generation(&file).ok().as_deref() != Some(observed) {
                return ToolLookup::SourceChanged;
            }
            result.unwrap_or(ToolLookup::Unavailable)
        },
    )
    .unwrap_or_else(|(availability, issue)| match availability {
        TranscriptAvailability::CursorInvalid if issue == "ambiguous_source_identity" => {
            ToolLookup::Ambiguous
        }
        TranscriptAvailability::CursorInvalid => ToolLookup::SourceChanged,
        TranscriptAvailability::Partial => ToolLookup::Incomplete,
        _ => ToolLookup::Unavailable,
    })
}

/// One bounded batch. The caller can stop without starting another batch.
/// No record bodies, queries, or lookup state are retained between batches.
fn scan_tool(
    file: &mut File,
    source_id: &str,
    generation: &str,
    call_id: &str,
    start: u64,
) -> std::io::Result<ToolLookup> {
    let length = file.metadata()?.len();
    if start > length || start >= LOOKUP_LIMIT {
        return Ok(ToolLookup::Incomplete);
    }
    if start > 0 {
        file.seek(SeekFrom::Start(start - 1))?;
        let mut preceding = [0];
        file.read_exact(&mut preceding)?;
        if preceding[0] != b'\n' {
            return Ok(ToolLookup::Unavailable);
        }
    }
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file);
    let mut position = start;
    let end = (start + MAX_SCAN_BYTES as u64)
        .min(LOOKUP_LIMIT)
        .min(length);
    let mut raw = Vec::new();
    let mut calls = Vec::new();
    let mut results = Vec::new();

    while position < end {
        raw.clear();
        let budget = (end - position).min((MAX_RECORD_BYTES + 1) as u64);
        let count = reader.by_ref().take(budget).read_until(b'\n', &mut raw)?;
        if count > MAX_RECORD_BYTES {
            return Ok(ToolLookup::Incomplete);
        }
        if raw.last() != Some(&b'\n') {
            // Resume at this full record boundary in the next batch.
            if count as u64 == budget && end < length && end < LOOKUP_LIMIT && position > start {
                break;
            }
            return Ok(ToolLookup::Incomplete);
        }
        let Ok(value) = serde_json::from_slice::<Value>(&raw) else {
            return Ok(ToolLookup::Incomplete);
        };
        for (block_index, block) in crate::transcript_view::link_blocks(&value)
            .iter()
            .enumerate()
        {
            if block.call_id.as_deref() != Some(call_id) {
                continue;
            }
            let matching = match block.kind {
                "tool_call" => &mut calls,
                "tool_result" | "tool_error" => &mut results,
                _ => continue,
            };
            if !matching.is_empty() {
                return Ok(ToolLookup::Ambiguous);
            }
            let identity = transcript::generation_identity(generation);
            let hash = crate::stable_hash::fnv1a64(&raw);
            matching.push(ToolAnchor {
                record_id: format!("{source_id}:{identity}:{position}:{hash:016x}"),
                block_index,
            });
        }
        position += count as u64;
    }
    if position == LOOKUP_LIMIT && position < length {
        return Ok(ToolLookup::Incomplete);
    }
    Ok(ToolLookup::Scanned {
        calls,
        results,
        next_offset: (position < length).then_some(position),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildLookupRequest {
    pub session_id: String,
    pub source: TranscriptStamp,
    pub record_id: String,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ChildLookup {
    Found {
        session_id: String,
        source: TranscriptStamp,
    },
    Unidentified,
    Pending,
    Missing,
    Ambiguous,
    SourceChanged,
    Unavailable,
}

pub fn find_child(state: &AppState, request: ChildLookupRequest) -> ChildLookup {
    let page = transcript::read_for_session(
        state,
        TranscriptRequest {
            session_id: request.session_id.clone(),
            expected_source: Some(request.source),
            record_id: Some(request.record_id),
            max_records: Some(1),
            max_bytes: Some(256 * 1024),
            ..Default::default()
        },
    );
    if page.availability == TranscriptAvailability::CursorInvalid {
        return ChildLookup::SourceChanged;
    }
    if !matches!(
        page.availability,
        TranscriptAvailability::Available | TranscriptAvailability::Partial
    ) || page
        .issues
        .iter()
        .any(|issue| issue == "source_location_limit")
    {
        return ChildLookup::Unavailable;
    }
    if page.provider.as_deref() != Some("codex") {
        return ChildLookup::Unidentified;
    }
    let Some(event) = page
        .records
        .first()
        .and_then(|record| record.raw_json.as_ref())
        .and_then(|quoted| serde_json::from_str::<Value>(quoted).ok())
    else {
        return ChildLookup::Unavailable;
    };
    let Some(parent) = state.sessions.get(&request.session_id) else {
        return ChildLookup::Unavailable;
    };
    let parent_id = parent.summary.id.clone();
    drop(parent);
    if !spawn_sender_matches(&event, &parent_id) {
        return ChildLookup::Unidentified;
    }
    let child_id = match spawn_event(&event) {
        Some(SpawnEvent::Child(Some(id)))
            if !id.is_empty() && id.len() <= 256 && id != parent_id =>
        {
            id
        }
        Some(SpawnEvent::Ambiguous) => return ChildLookup::Ambiguous,
        _ => return ChildLookup::Unidentified,
    };
    let scan_generation = state.current_scan_generation();
    if state.history_readiness() == HistoryReadinessKind::Pending
        || !state.scanned.load(Ordering::Acquire)
    {
        return ChildLookup::Pending;
    }

    let mut candidates = state.sessions.iter().filter(|entry| {
        let summary = &entry.summary;
        summary.harness.as_str() == "codex" && summary.id == child_id
    });
    let candidate = candidates.next().map(|entry| {
        (
            entry.key().clone(),
            entry.summary.parent_thread_id.as_deref() == Some(parent_id.as_str()),
        )
    });
    if candidates.next().is_some() {
        return ChildLookup::Ambiguous;
    }
    drop(candidates);
    let Some((session_id, true)) = candidate else {
        return ChildLookup::Missing;
    };
    // Recheck the candidate's source ownership and its generation. The next
    // inspector page uses this stamp so a displaced file cannot be opened.
    let page = transcript::read_for_session(
        state,
        TranscriptRequest {
            session_id: session_id.clone(),
            max_records: Some(1),
            max_bytes: Some(256 * 1024),
            ..Default::default()
        },
    );
    if scan_generation != state.current_scan_generation() || !state.scanned.load(Ordering::Acquire)
    {
        return ChildLookup::Pending;
    }
    if page
        .issues
        .iter()
        .any(|issue| issue == "ambiguous_source_identity")
    {
        return ChildLookup::Ambiguous;
    }
    if let (TranscriptAvailability::Available | TranscriptAvailability::Partial, Some(source)) =
        (page.availability, page.source)
    {
        return ChildLookup::Found { session_id, source };
    }
    ChildLookup::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn file(records: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(records.as_bytes()).unwrap();
        file
    }

    fn scan(file: &mut File, offset: u64) -> ToolLookup {
        let generation = transcript::generation(file).unwrap();
        scan_tool(file, "source", &generation, "synthetic-call", offset).unwrap()
    }

    #[test]
    fn tool_anchors_cross_batches_and_keep_exact_block_index() {
        let call = json!({"type":"assistant","message":{"content":[
            {"type":"text","text":"before"},
            {"type":"tool_use","id":"synthetic-call","input":{"body":"private"}}
        ]}});
        let result = json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"synthetic-call","is_error":true,"content":"private"}
        ]}});
        let padding = format!("{}\n", json!({"ignored": "x".repeat(32 * 1024)}));
        let records = format!("{call}\n{}{result}\n", padding.repeat(33));
        let mut source = file(&records);
        let ToolLookup::Scanned {
            calls,
            results,
            next_offset: Some(offset),
        } = scan(source.as_file_mut(), 0)
        else {
            panic!("expected a bounded first batch");
        };
        assert!(results.is_empty());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].block_index, 1);
        let generation = transcript::generation(source.as_file()).unwrap();
        let identity = transcript::generation_identity(&generation);
        let hash = crate::stable_hash::fnv1a64(format!("{call}\n").as_bytes());
        assert_eq!(
            calls[0].record_id,
            format!("source:{identity}:0:{hash:016x}")
        );
        let ToolLookup::Scanned {
            calls,
            results,
            next_offset: None,
        } = scan(source.as_file_mut(), offset)
        else {
            panic!("expected the completed second batch");
        };
        assert!(calls.is_empty());
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].block_index, 0);
        let result_offset = records.find(&result.to_string()).unwrap();
        let hash = crate::stable_hash::fnv1a64(format!("{result}\n").as_bytes());
        assert_eq!(
            results[0].record_id,
            format!("source:{identity}:{result_offset}:{hash:016x}")
        );
    }

    #[test]
    fn incomplete_records_never_prove_absence_and_duplicate_blocks_are_ambiguous() {
        let block = json!({"type":"tool_use","id":"synthetic-call","input":{}});
        let duplicate = json!({"type":"assistant","message":{"content":[block,block]}});
        let mut source = file(&format!("{duplicate}\n"));
        assert_eq!(scan(source.as_file_mut(), 0), ToolLookup::Ambiguous);
        assert_eq!(scan(file("{}\n{").as_file_mut(), 0), ToolLookup::Incomplete);
        assert_eq!(
            scan(file("malformed\n").as_file_mut(), 0),
            ToolLookup::Incomplete
        );
        let oversized = format!("{}\n", json!({"body": "x".repeat(MAX_RECORD_BYTES)}));
        assert_eq!(
            scan(file(&oversized).as_file_mut(), 0),
            ToolLookup::Incomplete
        );
    }

    #[test]
    fn child_evidence_requires_the_exact_spawn_event_and_matching_sender() {
        let event = json!({"type":"event_msg","payload":{
            "type":"collab_agent_spawn_end","sender_thread_id":"parent","new_thread_id":"child"
        }});
        assert!(matches!(
            spawn_event(&event),
            Some(SpawnEvent::Child(Some("child")))
        ));
        assert!(spawn_sender_matches(&event, "parent"));
        assert!(!spawn_sender_matches(&event, "different-parent"));
        let mut event = event;
        event["payload"]["type"] = json!("collab_agent_spawn_begin");
        assert!(spawn_event(&event).is_none());
    }

    #[test]
    fn current_codex_records_link_started_children_and_refuse_multiple_v1_receivers() {
        let mut event = json!({"type":"event_msg","payload":{"type":"item_completed","item":{
            "type":"SubAgentActivity","kind":"started","agent_thread_id":"child"
        }}});
        assert!(matches!(
            spawn_event(&event),
            Some(SpawnEvent::Child(Some("child")))
        ));
        assert!(spawn_sender_matches(&event, "parent"));
        event["payload"]["item"]["kind"] = json!("interacted");
        assert!(spawn_event(&event).is_none());
        event["payload"]["item"] = json!({
            "type":"CollabAgentToolCall","tool":"spawn_agent","status":"completed",
            "sender_thread_id":"parent","receiver_thread_ids":["child"]
        });
        assert!(matches!(
            spawn_event(&event),
            Some(SpawnEvent::Child(Some("child")))
        ));
        assert!(!spawn_sender_matches(&event, "other-parent"));
        event["payload"]["item"]["receiver_thread_ids"] = json!(["child", "other-child"]);
        assert!(matches!(spawn_event(&event), Some(SpawnEvent::Ambiguous)));
    }
}
