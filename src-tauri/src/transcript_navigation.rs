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
        |mut file, source_id, observed, _, limited, is_zst| {
            if is_zst {
                return ToolLookup::Unavailable;
            }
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
    fn tool_continuations_reject_mid_record_and_out_of_range_offsets() {
        let mut source = file("{}\n{}\n");
        assert_eq!(scan(source.as_file_mut(), 1), ToolLookup::Unavailable);
        assert_eq!(scan(source.as_file_mut(), 7), ToolLookup::Incomplete);
        assert_eq!(
            scan(source.as_file_mut(), 3),
            ToolLookup::Scanned {
                calls: vec![],
                results: vec![],
                next_offset: None,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn verified_disk_sources_link_tools_and_children_without_guessing() {
        use crate::{config::Config, provider::codex_provider_id};
        use std::{fs, path::Path};

        let Some(root) = std::env::var_os("ODOMETER_NAVIGATION_TEST_ROOT") else {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "transcript_navigation::tests::verified_disk_sources_link_tools_and_children_without_guessing", "--nocapture"])
                .env("ODOMETER_NAVIGATION_TEST_ROOT", root.path())
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .env("XDG_CACHE_HOME", root.path().join("cache"))
                .env("HOME", root.path().join("home"))
                .env("CODEX_HOME", root.path().join("codex"))
                .env("CLAUDE_CONFIG_DIR", root.path().join("claude"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };

        let root = Path::new(&root);
        let config_root = root.join("config");
        assert_eq!(dirs::config_dir().as_ref(), Some(&config_root));
        let sources = root.join("sources");
        fs::create_dir(&sources).unwrap();
        let mut config = Config::default().normalized();
        config.config_version = crate::config::CONFIG_VERSION;
        for settings in config.providers.values_mut() {
            settings.live_roots.clear();
            settings.archive_roots.clear();
        }
        config
            .providers
            .get_mut(&codex_provider_id())
            .unwrap()
            .live_roots = vec![sources.clone()];
        config.save().unwrap();

        let state = AppState::new();
        let publish = |name: &str, parent: Option<&str>, records: &[Value]| {
            let path = sources.join(format!("{name}.jsonl"));
            let meta = json!({"type":"session_meta","payload":{
                "id":name, "timestamp":"2026-01-01T00:00:00Z", "parent_thread_id":parent
            }});
            let mut file = File::create(&path).unwrap();
            writeln!(file, "{meta}").unwrap();
            for record in records {
                writeln!(file, "{record}").unwrap();
            }
            drop(file);
            let session = crate::parser::parse_file(&path, false).unwrap().unwrap();
            let id = session.effective_storage_id();
            assert!(state.publish_watched_session(&path, session));
            state.record_transcript_observation(
                state.current_scan_generation(),
                &path,
                transcript::source_generation(&path),
            );
            (id, path)
        };
        let (parent, _) = publish(
            "parent",
            None,
            &[
                json!({"type":"response_item","payload":{
                    "type":"custom_tool_call","call_id":"synthetic-call","name":"write","input":"tool body"
                }}),
                json!({"type":"response_item","payload":{
                    "type":"custom_tool_call_output","call_id":"synthetic-call","output":"tool result"
                }}),
                json!({"type":"event_msg","payload":{
                    "type":"collab_agent_spawn_end","sender_thread_id":"someone-else","new_thread_id":"child"
                }}),
                json!({"type":"event_msg","payload":{
                    "type":"sub_agent_activity","kind":"started","agent_thread_id":"child"
                }}),
            ],
        );
        let page = transcript::read_for_session(
            &state,
            TranscriptRequest {
                session_id: parent.clone(),
                ..Default::default()
            },
        );
        assert_eq!(page.availability, TranscriptAvailability::Available);
        let source = page.source.unwrap();
        let tool = |source, call_id: &str| {
            find_tool(
                &state,
                ToolLookupRequest {
                    session_id: parent.clone(),
                    source,
                    call_id: call_id.into(),
                    offset: 0,
                },
            )
        };
        let ToolLookup::Scanned {
            calls,
            results,
            next_offset: None,
        } = tool(source.clone(), "synthetic-call")
        else {
            panic!("expected verified tool anchors")
        };
        assert_eq!(
            calls,
            vec![ToolAnchor {
                record_id: page.records[1].id.clone(),
                block_index: 0
            }]
        );
        assert_eq!(
            results,
            vec![ToolAnchor {
                record_id: page.records[2].id.clone(),
                block_index: 0
            }]
        );
        assert_eq!(tool(source.clone(), ""), ToolLookup::Unavailable);
        let mut stale = source.clone();
        stale.generation.push_str("-stale");
        assert_eq!(tool(stale, "synthetic-call"), ToolLookup::SourceChanged);

        let child = |record: usize| {
            find_child(
                &state,
                ChildLookupRequest {
                    session_id: parent.clone(),
                    source: source.clone(),
                    record_id: page.records[record].id.clone(),
                },
            )
        };
        assert_eq!(child(1), ChildLookup::Unidentified);
        assert_eq!(child(3), ChildLookup::Unidentified);
        assert_eq!(child(4), ChildLookup::Pending);
        state.set_history_ready(None);
        state.scanned.store(true, Ordering::Release);
        assert_eq!(child(4), ChildLookup::Missing);
        let (child_id, child_path) = publish("child", Some("parent"), &[]);
        let ChildLookup::Found { session_id, source } = child(4) else {
            panic!("expected the verified child source");
        };
        assert_eq!(session_id, child_id);
        let reopened = transcript::read_for_session(
            &state,
            TranscriptRequest {
                session_id: child_id,
                expected_source: Some(source),
                ..Default::default()
            },
        );
        assert_eq!(reopened.availability, TranscriptAvailability::Available);
        fs::remove_file(child_path).unwrap();
        assert_eq!(child(4), ChildLookup::Unavailable);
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
