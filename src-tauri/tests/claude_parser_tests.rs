use odometer_lib::claude_parser::{self, ClaudeSessionParser};
use odometer_lib::model::TurnStatus;
use odometer_lib::provider::claude_code_provider_id;
use serde_json::json;
use std::io::Write;
use std::path::PathBuf;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-session.jsonl")
}

#[test]
fn parses_session_identity() {
    let s = claude_parser::parse_file(&fixture()).unwrap().unwrap();
    assert_eq!(s.id, "11111111-2222-3333-4444-555555555555");
    assert_eq!(
        s.storage_id,
        "claude_code:session:11111111-2222-3333-4444-555555555555"
    );
    assert_eq!(s.harness, claude_code_provider_id());
    assert_eq!(
        s.working_directory.as_deref(),
        Some("D:\\projects\\demo-app")
    );
    assert_eq!(s.cli_version.as_deref(), Some("2.1.209"));
    assert_eq!(s.originator.as_deref(), Some("cli"));
    assert_eq!(s.model_provider.as_deref(), Some("anthropic"));
    assert!(!s.archived);
    assert_eq!(s.started_at.to_rfc3339(), "2026-07-01T10:00:00+00:00");
    assert_eq!(s.last_event_at.to_rfc3339(), "2026-07-01T10:02:31+00:00");
}

#[test]
fn custom_title_becomes_thread_name() {
    let s = claude_parser::parse_file(&fixture()).unwrap().unwrap();
    assert_eq!(s.thread_name.as_deref(), Some("Healthcheck endpoint"));
}

#[test]
fn dedupes_streamed_usage_by_message_id() {
    // msg_aaa appears on two lines with identical usage; it must count once.
    let s = claude_parser::parse_file(&fixture()).unwrap().unwrap();
    let t = &s.tokens_total;
    // input = uncached + cache_read + cache_creation summed across the four
    // real messages (msg_aaa, msg_bbb, msg_side, msg_ccc).
    assert_eq!(t.input_tokens, 6_320);
    assert_eq!(t.cached_input_tokens, 5_600);
    assert_eq!(t.cache_creation_input_tokens, 550);
    assert_eq!(t.cache_creation_5m_input_tokens, 0);
    assert_eq!(t.cache_creation_1h_input_tokens, 0);
    assert_eq!(t.output_tokens, 155);
    assert_eq!(t.reasoning_output_tokens, 0);
    assert_eq!(t.total_tokens, 6_475);
    assert_eq!(s.tokens_history.len(), 4);
    // Last counted message (msg_ccc): input 40+50+2000 = 2090, output 60.
    assert_eq!(s.latest_context_tokens, Some(2_150));
    assert_eq!(
        s.tokens_history.last().unwrap().request_input_tokens,
        Some(2_090)
    );
}

#[test]
fn classifies_cache_writes_without_changing_the_charged_token_counts() {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    let prompt = json!({
        "type": "user", "uuid": "prompt", "sessionId": "cache-usage",
        "timestamp": "2026-07-01T10:00:00Z",
        "message": { "role": "user", "content": "Run the check" }
    });
    writeln!(file, "{prompt}").unwrap();

    for (index, mut usage) in [
        json!({
            "cache_creation_input_tokens": 80,
            "cache_creation": { "ephemeral_5m_input_tokens": 30, "ephemeral_1h_input_tokens": 50 },
            "iterations": [
                { "type": "message", "cache_creation": { "ephemeral_1h_input_tokens": 80 } }
            ]
        }),
        json!({
            "cache_creation_input_tokens": 90,
            "cache_creation": { "ephemeral_1h_input_tokens": 60 },
            "iterations": [
                { "type": "message", "cache_creation": { "ephemeral_1h_input_tokens": 60 } },
                { "type": "advisor_message", "cache_creation": { "ephemeral_1h_input_tokens": 1000 } },
                { "type": "message", "cache_creation": { "ephemeral_5m_input_tokens": 30 } }
            ]
        }),
        json!({
            "cache_creation_input_tokens": 55,
            "iterations": [
                { "type": "message", "cache_creation": { "ephemeral_5m_input_tokens": 15 } },
                { "type": "message", "cache_creation": { "ephemeral_1h_input_tokens": 40 } }
            ]
        }),
        json!({
            "cache_creation_input_tokens": 100,
            "cache_creation": { "ephemeral_5m_input_tokens": 10, "ephemeral_1h_input_tokens": 30 },
            "iterations": [
                { "type": "message", "cache_creation": { "ephemeral_5m_input_tokens": 10, "ephemeral_1h_input_tokens": 30 } },
                { "type": "message", "cache_creation_input_tokens": 60 }
            ]
        }),
        json!({
            "cache_creation_input_tokens": 20,
            "cache_creation": { "ephemeral_5m_input_tokens": 4, "ephemeral_1h_input_tokens": 30 }
        }),
    ]
    .into_iter()
    .enumerate()
    {
        usage["input_tokens"] = json!(10);
        usage["cache_read_input_tokens"] = json!(20);
        usage["output_tokens"] = json!(5);
        let assistant = json!({
            "type": "assistant", "uuid": format!("assistant-{index}"), "sessionId": "cache-usage",
            "timestamp": format!("2026-07-01T10:00:0{}Z", index + 1),
            "message": {
                "id": format!("msg-{index}"), "role": "assistant", "model": "claude-opus-4-8",
                "usage": usage
            }
        });
        writeln!(file, "{assistant}").unwrap();
        if index == 0 {
            writeln!(file, "{assistant}").unwrap();
        }
    }
    file.flush().unwrap();

    let session = claude_parser::parse_file(file.path()).unwrap().unwrap();
    let splits: Vec<_> = session
        .tokens_history
        .iter()
        .map(|point| {
            (
                point.delta.cache_creation_input_tokens,
                point.delta.cache_creation_5m_input_tokens,
                point.delta.cache_creation_1h_input_tokens,
            )
        })
        .collect();
    assert_eq!(
        splits,
        [
            (80, 30, 50),
            (90, 30, 60),
            (55, 15, 40),
            (100, 10, 30),
            (20, 0, 0)
        ]
    );
    for total in [
        &session.tokens_total,
        &session.tokens_by_model["claude-opus-4-8"],
        &session.turns[0].tokens,
    ] {
        assert_eq!(total.input_tokens, 495);
        assert_eq!(total.cached_input_tokens, 100);
        assert_eq!(total.cache_creation_input_tokens, 345);
        assert_eq!(total.cache_creation_5m_input_tokens, 85);
        assert_eq!(total.cache_creation_1h_input_tokens, 180);
        assert_eq!(total.total_tokens, 520);
    }
}

#[test]
fn buckets_tokens_by_model_and_skips_synthetic() {
    let s = claude_parser::parse_file(&fixture()).unwrap().unwrap();
    assert_eq!(s.tokens_by_model.len(), 2);
    let opus = &s.tokens_by_model["claude-opus-4-8"];
    assert_eq!(opus.input_tokens, 6_110);
    assert_eq!(opus.output_tokens, 140);
    let haiku = &s.tokens_by_model["claude-haiku-4-5"];
    assert_eq!(haiku.input_tokens, 210);
    assert_eq!(haiku.output_tokens, 15);
    assert!(!s.tokens_by_model.contains_key("<synthetic>"));
    assert_eq!(s.model.as_deref(), Some("claude-opus-4-8"));
}

#[test]
fn pairs_deduplicated_tool_use_and_results() {
    let s = claude_parser::parse_file(&fixture()).unwrap().unwrap();
    assert_eq!(s.tool_observations.len(), 1);
    assert_eq!(s.tool_observations[0].call_id, "toolu_1");
    assert_eq!(s.tool_metrics.calls, 1);
    assert_eq!(s.tool_metrics.successes, 1);
    assert_eq!(s.turns[0].tool_metrics.calls, 1);
}

#[test]
fn derives_turns_from_user_prompts() {
    let s = claude_parser::parse_file(&fixture()).unwrap().unwrap();
    // Tool results, meta caveats, slash-command echoes, and sidechain prompts
    // must not open turns.
    assert_eq!(s.turns.len(), 2);
    assert_eq!(s.total_turns, 2);

    let t1 = &s.turns[0];
    assert_eq!(t1.index, 1);
    assert_eq!(t1.status, TurnStatus::Completed);
    assert_eq!(
        t1.user_message.as_deref(),
        Some("Add a healthcheck endpoint to the server")
    );
    assert_eq!(
        t1.last_agent_message.as_deref(),
        Some("Done. The healthcheck endpoint is live at /healthz.")
    );
    assert_eq!(t1.tokens.input_tokens, 4_020);
    assert_eq!(t1.tokens.output_tokens, 80);
    assert!(t1.duration_ms.is_some());

    let t2 = &s.turns[1];
    assert_eq!(t2.user_message.as_deref(), Some("Now write a test for it"));
    // Sidechain (subagent) usage is attributed to the enclosing turn.
    assert_eq!(t2.tokens.input_tokens, 2_300);
    assert_eq!(t2.tokens.output_tokens, 75);
    // But a sidechain reply must not become the turn's final message.
    assert_eq!(
        t2.last_agent_message.as_deref(),
        Some("Test added and passing.")
    );

    assert_eq!(
        s.first_user_message.as_deref(),
        Some("Add a healthcheck endpoint to the server")
    );
}

#[test]
fn incremental_append_with_partial_trailing_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let full = std::fs::read_to_string(fixture()).unwrap();
    let lines: Vec<&str> = full.lines().collect();

    let mut file = std::fs::File::create(&path).unwrap();
    // First two complete lines plus half of the third.
    write!(file, "{}\n{}\n{}", lines[0], lines[1], &lines[2][..40]).unwrap();
    file.flush().unwrap();

    let mut parser = ClaudeSessionParser::new(path.clone());
    parser.parse_to_end().unwrap();
    let s = parser.session.as_ref().unwrap();
    assert_eq!(s.tokens_history.len(), 0); // partial assistant line not consumed
    assert_eq!(s.turns.len(), 1);

    // Complete the file.
    writeln!(file, "{}", &lines[2][40..]).unwrap();
    for line in &lines[3..] {
        writeln!(file, "{}", line).unwrap();
    }
    file.flush().unwrap();

    parser.parse_to_end().unwrap();
    let s = parser.session.as_ref().unwrap();
    assert_eq!(s.tokens_total.total_tokens, 6_475);
    assert_eq!(s.turns.len(), 2);
    assert_eq!(s.thread_name.as_deref(), Some("Healthcheck endpoint"));
}

#[test]
fn malformed_utf8_record_does_not_abort_later_records() {
    let bytes = std::fs::read(fixture()).unwrap();
    let split = bytes.iter().position(|byte| *byte == b'\n').unwrap() + 1;
    let mut with_bad_record = Vec::with_capacity(bytes.len() + 2);
    with_bad_record.extend_from_slice(&bytes[..split]);
    with_bad_record.extend_from_slice(&[0xff, b'\n']);
    with_bad_record.extend_from_slice(&bytes[split..]);

    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), with_bad_record).unwrap();
    let parsed = claude_parser::parse_file(tmp.path()).unwrap().unwrap();
    let expected = claude_parser::parse_file(&fixture()).unwrap().unwrap();
    assert_eq!(parsed.tokens_total, expected.tokens_total);
    assert_eq!(parsed.total_turns, expected.total_turns);
}

#[test]
fn incremental_parser_resets_after_file_truncation() {
    let bytes = std::fs::read(fixture()).unwrap();
    let split = bytes.iter().position(|byte| *byte == b'\n').unwrap() + 1;
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), &bytes).unwrap();

    let mut parser = ClaudeSessionParser::new(tmp.path().to_path_buf());
    parser.parse_to_end().unwrap();
    assert!(parser.session.as_ref().unwrap().tokens_total.total_tokens > 0);

    std::fs::write(tmp.path(), &bytes[..split]).unwrap();
    parser.parse_to_end().unwrap();
    let session = parser.session.as_ref().unwrap();
    assert_eq!(parser.byte_offset, split as u64);
    assert_eq!(session.tokens_total.total_tokens, 0);
    assert!(session.tool_observations.is_empty());
}

#[test]
fn subagent_transcript_gets_own_identity_and_parent_link() {
    // agent-*.jsonl files reuse the PARENT session's sessionId on every
    // record; they must not collide with the parent in the session map.
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agent-fixture123.jsonl");
    let s = claude_parser::parse_file(&path).unwrap().unwrap();
    // Prefer the transcript's stable provider agentId; the filename stem is
    // only a compatibility fallback for older subagent records.
    assert_eq!(s.id, "fixture123");
    assert_eq!(
        s.storage_id,
        "claude_code:subagent:11111111-2222-3333-4444-555555555555:fixture123"
    );
    assert_eq!(
        s.parent_thread_id.as_deref(),
        Some("11111111-2222-3333-4444-555555555555")
    );
    assert_eq!(s.source.as_deref(), Some("subagent"));
    assert_eq!(s.harness, claude_code_provider_id());
    // Sidechain records form turns inside a subagent transcript.
    assert_eq!(s.turns.len(), 1);
    assert_eq!(
        s.first_user_message.as_deref(),
        Some("Search the codebase for the config loader")
    );
    assert_eq!(s.turns[0].status, TurnStatus::Completed);
    assert_eq!(
        s.turns[0].last_agent_message.as_deref(),
        Some("Found it in src/config.rs.")
    );
    assert_eq!(s.tokens_total.input_tokens, 540);
    assert_eq!(s.tokens_total.output_tokens, 20);
}

#[test]
fn renamed_claude_subagent_with_agent_id_keeps_storage_identity() {
    let original =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agent-fixture123.jsonl");
    let dir = tempfile::tempdir().unwrap();
    let subagents = dir.path().join("subagents");
    std::fs::create_dir(&subagents).unwrap();
    let renamed = subagents.join("agent-renamed.jsonl");
    std::fs::copy(&original, &renamed).unwrap();

    let original_session = claude_parser::parse_file(&original).unwrap().unwrap();
    let renamed_session = claude_parser::parse_file(&renamed).unwrap().unwrap();
    let parent_session = claude_parser::parse_file(&fixture()).unwrap().unwrap();

    assert_eq!(original_session.id, "fixture123");
    assert_eq!(renamed_session.id, "fixture123");
    assert!(!original_session.subagent_id_is_path_fallback);
    assert!(!renamed_session.subagent_id_is_path_fallback);
    assert_eq!(original_session.storage_id, renamed_session.storage_id);
    assert_ne!(parent_session.storage_id, renamed_session.storage_id);
}

#[test]
fn legacy_claude_subagent_without_agent_id_uses_file_stem() {
    let original =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agent-fixture123.jsonl");
    let raw = std::fs::read_to_string(original)
        .unwrap()
        .replace(r#""agentId":"fixture123","#, "");
    let dir = tempfile::tempdir().unwrap();
    let subagents = dir.path().join("subagents");
    std::fs::create_dir(&subagents).unwrap();
    let legacy = subagents.join("agent-legacy.jsonl");
    std::fs::write(&legacy, raw).unwrap();

    let session = claude_parser::parse_file(&legacy).unwrap().unwrap();
    assert_eq!(session.id, "agent-legacy");
    assert!(session.subagent_id_is_path_fallback);
    assert_eq!(
        session.storage_id,
        "claude_code:subagent:11111111-2222-3333-4444-555555555555:agent-legacy"
    );
}

#[test]
fn parent_transcript_still_ignores_sidechain_prompts() {
    // The main fixture has an in-file sidechain prompt; it must not open a
    // turn there (only subagent transcript files waive the filter).
    let s = claude_parser::parse_file(&fixture()).unwrap().unwrap();
    assert!(s
        .turns
        .iter()
        .all(|t| t.user_message.as_deref() != Some("You are a subagent. Find the test file.")));
    assert!(s.parent_thread_id.is_none());
    assert!(s.source.is_none());
}

#[test]
fn classifies_shell_family_language_and_mcp_server_for_claude_tool_calls() {
    // Issue #44: shell command family, language, and MCP server identity
    // are computed generically in `telemetry.rs` from data every provider's
    // tool call already carries, so a synthetic session exercising Claude's
    // own tool-name/argument shapes (direct `mcp__<server>__<tool>` naming,
    // a `command` string on `Bash`, a `file_path` string on `Read`) proves
    // the dimension actually flows end to end for this provider, not just
    // through the shared telemetry unit tests.
    let lines = [
        r#"{"parentUuid":null,"isSidechain":false,"userType":"external","cwd":"D:\\projects\\demo-app","sessionId":"22222222-3333-4444-5555-666666666666","version":"2.1.209","gitBranch":"main","entrypoint":"cli","type":"user","message":{"role":"user","content":"Check status and read main.rs"},"uuid":"u-turn-1","timestamp":"2026-07-01T10:00:01.000Z"}"#,
        r#"{"parentUuid":"u-turn-1","isSidechain":false,"userType":"external","cwd":"D:\\projects\\demo-app","sessionId":"22222222-3333-4444-5555-666666666666","version":"2.1.209","gitBranch":"main","type":"assistant","requestId":"req_1","message":{"id":"msg_dims","type":"message","role":"assistant","model":"claude-opus-4-8","content":[{"type":"tool_use","id":"toolu_shell","name":"Bash","input":{"command":"git status"}},{"type":"tool_use","id":"toolu_read","name":"Read","input":{"file_path":"D:\\projects\\demo-app\\src\\main.rs"}},{"type":"tool_use","id":"toolu_mcp","name":"mcp__code_search__query","input":{"query":"healthcheck"}}],"stop_reason":"tool_use","usage":{"input_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":50,"service_tier":"standard","speed":"standard"}},"uuid":"a-1","timestamp":"2026-07-01T10:00:02.000Z"}"#,
        r#"{"parentUuid":"a-1","isSidechain":false,"userType":"external","cwd":"D:\\projects\\demo-app","sessionId":"22222222-3333-4444-5555-666666666666","version":"2.1.209","gitBranch":"main","type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_shell","content":"clean"},{"type":"tool_result","tool_use_id":"toolu_read","content":"fn main() {}"},{"type":"tool_result","tool_use_id":"toolu_mcp","content":"[]"}]},"uuid":"u-toolres-1","timestamp":"2026-07-01T10:00:03.000Z"}"#,
    ];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();

    let s = claude_parser::parse_file(&path).unwrap().unwrap();
    assert_eq!(s.tool_observations.len(), 3, "{:?}", s.tool_observations);

    let shell = s
        .tool_observations
        .iter()
        .find(|o| o.call_id == "toolu_shell")
        .unwrap();
    assert_eq!(shell.shell_family.as_deref(), Some("git"));
    assert_eq!(shell.language, None);
    assert!(shell.providers.is_empty());

    let read = s
        .tool_observations
        .iter()
        .find(|o| o.call_id == "toolu_read")
        .unwrap();
    assert_eq!(read.language.as_deref(), Some("rust"));
    assert_eq!(read.shell_family, None);

    let mcp = s
        .tool_observations
        .iter()
        .find(|o| o.call_id == "toolu_mcp")
        .unwrap();
    assert_eq!(mcp.providers, vec!["code_search"]);
    assert_eq!(mcp.shell_family, None);
    assert_eq!(mcp.language, None);
}
