use chrono::{DateTime, Utc};
use odometer_lib::history_store::HistoryStore;
use odometer_lib::model::Session;
use odometer_lib::parser::{self, SessionParser};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;

const THREAD: &str = "019b76da-a800-7000-8000-000000000001";
const SESSION: &str = "019b76da-a800-7000-8000-000000000002";
const FIRST_TURN: &str = "019b76da-a800-7000-8000-000000000003";
const LAST_TURN: &str = "019b76da-a800-7000-8000-000000000004";
const PARENT: &str = "019b76da-a800-7000-8000-000000000005";

fn usage(input: u64, cached: u64, write: u64, output: u64, thinking: u64) -> Value {
    json!({
        "input_tokens": input, "cached_input_tokens": cached, "cache_write_input_tokens": write,
        "output_tokens": output, "reasoning_output_tokens": thinking, "total_tokens": input + output
    })
}

fn event(at: &str, kind: &str, payload: Value) -> Value {
    json!({"timestamp": at, "type": kind, "payload": payload})
}

fn header(forked_from: Option<&str>) -> Value {
    event(
        "2026-01-01T00:00:00Z",
        "session_meta",
        json!({
            "id": THREAD, "timestamp": "2026-01-01T00:00:00Z",
            "cli_version": "0.172.0", "forked_from_id": forked_from,
        }),
    )
}

fn turn(at: &str, id: &str, model: &str) -> Value {
    event(at, "turn_context", json!({"turn_id": id, "model": model}))
}

fn native(
    at: &str,
    turn_id: &str,
    response_id: &str,
    request: Value,
    turn_total: Value,
    thread_total: Value,
) -> Value {
    event(
        at,
        "token_usage_record",
        json!({
            "thread_id": THREAD, "session_id": SESSION, "turn_id": turn_id, "root_turn_id": turn_id,
            "response_id": response_id, "usage": request, "turn_token_usage": turn_total,
            "thread_token_usage": thread_total,
        }),
    )
}

fn checkpoint(at: &str, total: Option<Value>, last: Option<Value>) -> Value {
    event(
        at,
        "event_msg",
        json!({"type":"token_count", "info":{
            "total_token_usage":total, "last_token_usage":last, "model_context_window":128000,
        }}),
    )
}

fn mixed() -> Vec<Value> {
    let first = usage(40, 8, 4, 4, 1);
    let second = usage(20, 4, 2, 2, 1);
    let third = usage(10, 2, 1, 1, 0);
    let first_two = usage(60, 12, 6, 6, 2);
    let all = usage(70, 14, 7, 7, 2);
    vec![
        header(None),
        turn("2026-01-01T00:00:01Z", FIRST_TURN, "gpt-5.4"),
        native(
            "2026-01-01T00:00:02Z",
            FIRST_TURN,
            "resp_1",
            first.clone(),
            first.clone(),
            first.clone(),
        ),
        checkpoint("2026-01-01T00:00:03Z", Some(first.clone()), Some(first)),
        // Resume repeats metadata without changing ownership or the accounting baseline.
        header(None),
        native(
            "2026-01-01T01:00:05Z",
            FIRST_TURN,
            "resp_2",
            second,
            first_two.clone(),
            first_two,
        ),
        turn("2026-01-01T02:00:01Z", LAST_TURN, "gpt-5.4-mini"),
        native(
            "2026-01-01T02:00:02Z",
            LAST_TURN,
            "resp_3",
            third.clone(),
            third.clone(),
            all.clone(),
        ),
        checkpoint("2026-01-01T02:00:03Z", Some(all), Some(third)),
    ]
}

fn lines(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

fn parse(path: &Path, rows: &[Value]) -> Session {
    std::fs::write(path, lines(rows)).unwrap();
    parser::parse_file(path, false).unwrap().unwrap()
}

fn time(at: &str) -> DateTime<Utc> {
    at.parse().unwrap()
}

fn assert_mixed(session: &Session) {
    assert_eq!(session.tokens_total.total_tokens, 77);
    assert_eq!(session.tokens_total.cache_creation_input_tokens, 7);
    let events = &session.tokens_history;
    assert_eq!(events.len(), 3);
    assert_eq!(
        events
            .iter()
            .map(|event| (
                event.timestamp,
                event.delta.total_tokens,
                event.total_tokens
            ))
            .collect::<Vec<_>>(),
        [
            (time("2026-01-01T00:00:02Z"), 44, 44),
            (time("2026-01-01T01:00:05Z"), 22, 66),
            (time("2026-01-01T02:00:02Z"), 11, 77),
        ]
    );
    assert_eq!(session.tokens_by_model["gpt-5.4"].total_tokens, 66);
    assert_eq!(session.tokens_by_model["gpt-5.4-mini"].total_tokens, 11);
    assert_eq!(session.turns[0].tokens.total_tokens, 66);
    assert_eq!(session.turns[1].tokens.total_tokens, 11);
}

#[test]
fn native_response_carry_reconciles_once_at_every_append_boundary() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("mixed.jsonl");
    let rows = mixed();
    let expected = parse(&path, &rows);
    assert_mixed(&expected);
    let serialized = lines(&rows);
    for split in serialized
        .match_indices('\n')
        .map(|(offset, _)| offset + 1)
        .chain([serialized.len() - 1])
    {
        std::fs::write(&path, &serialized[..split]).unwrap();
        let mut incremental = SessionParser::new(path.clone(), false);
        incremental.parse_to_end().unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&serialized.as_bytes()[split..])
            .unwrap();
        incremental.parse_to_end().unwrap();
        let actual = incremental.session.unwrap();
        assert_eq!(
            actual.tokens_history, expected.tokens_history,
            "split at {split}"
        );
        assert_eq!(
            actual.codex_usage_lineage, expected.codex_usage_lineage,
            "split at {split}"
        );
        assert_mixed(&actual);
    }
}

#[test]
fn equal_requests_remain_distinct_but_replayed_response_ids_only_charge_once() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("equal.jsonl");
    let piece = usage(10, 2, 1, 2, 0);
    let sum = usage(20, 4, 2, 4, 0);
    let one = native(
        "2026-01-01T00:00:09Z",
        FIRST_TURN,
        "resp_equal_1",
        piece.clone(),
        piece.clone(),
        piece.clone(),
    );
    let two = native(
        "2026-01-01T00:00:09Z",
        FIRST_TURN,
        "resp_equal_2",
        piece.clone(),
        sum.clone(),
        sum.clone(),
    );
    let rows = [
        header(None),
        turn("2026-01-01T00:00:01Z", FIRST_TURN, "gpt-5.4"),
        one.clone(),
        checkpoint("2026-01-01T00:00:10Z", None, Some(piece.clone())),
        two,
        checkpoint("2026-01-01T00:00:11Z", Some(sum), Some(piece)),
        one,
    ];
    let parsed = parse(&path, &rows);
    assert_eq!(parsed.tokens_total.total_tokens, 24);
    assert_eq!(parsed.tokens_history.len(), 2);
    let store = HistoryStore::open(&directory.path().join("ledger.sqlite")).unwrap();
    let saved = store
        .observe(&path, &parsed, store.begin_scan().unwrap())
        .unwrap();
    let bounds = [(
        Some(time("2026-01-01T00:00:00Z")),
        Some(time("2026-01-01T00:59:59Z")),
    )];
    let actual = store
        .range_totals_multi(std::slice::from_ref(&saved.key), &bounds)
        .unwrap();
    assert_eq!(actual[0][&saved.key].tokens.total_tokens, 24);
}

#[test]
fn fork_replay_is_baseline_and_a_foreign_response_does_not_own_a_child_turn() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fork.jsonl");
    let parent = usage(200, 50, 0, 10, 1);
    let child = usage(25, 9, 3, 2, 0);
    let through_child = usage(225, 59, 3, 12, 1);
    let mut replay = native(
        "2026-01-01T00:00:02Z",
        FIRST_TURN,
        "resp_parent",
        parent.clone(),
        parent.clone(),
        parent.clone(),
    );
    replay["payload"]["thread_id"] = json!(PARENT);
    let mut other = replay.clone();
    other["payload"]["thread_id"] = json!("019b76da-a800-7000-8000-000000000099");
    let rows = [
        header(Some(PARENT)),
        turn("2026-01-01T00:00:01Z", FIRST_TURN, "gpt-5.4"),
        replay.clone(),
        checkpoint("2026-01-01T00:00:03Z", Some(parent.clone()), Some(parent)),
        event(
            "2026-01-01T00:01:00Z",
            "event_msg",
            json!({ "type": "thread_settings_applied", "thread_id": THREAD, "thread_settings": {"model": "gpt-5.4-mini"}}),
        ),
        turn("2026-01-01T00:01:01Z", LAST_TURN, "gpt-5.4-mini"),
        other,
        replay,
        native(
            "2026-01-01T00:01:02Z",
            LAST_TURN,
            "resp_child",
            child.clone(),
            child.clone(),
            through_child.clone(),
        ),
        checkpoint("2026-01-01T00:01:03Z", Some(through_child), Some(child)),
    ];
    let parsed = parse(&path, &rows);
    assert_eq!(parsed.tokens_total.total_tokens, 27);
    assert_eq!(parsed.tokens_history.len(), 1);
    assert_eq!(parsed.tokens_by_model["gpt-5.4-mini"].total_tokens, 27);
    assert_eq!(parsed.turns[0].tokens.total_tokens, 0);
    assert_eq!(parsed.turns[1].tokens.total_tokens, 27);
}

#[test]
fn legacy_upgrade_replaces_window_facts_in_place_and_a_stale_copy_cannot_undo_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("upgrade.jsonl");
    let rows = mixed();
    let legacy: Vec<_> = rows
        .iter()
        .filter(|row| row["type"] != "token_usage_record")
        .cloned()
        .collect();
    let old = parse(&path, &legacy);
    assert!(old.codex_usage_lineage.is_none());
    assert_eq!(old.tokens_total.total_tokens, 77);
    assert_eq!(old.tokens_by_model["gpt-5.4-mini"].total_tokens, 33);
    let old_path = directory.path().join("old-copy.jsonl");
    let old_copy = parse(&old_path, &legacy);

    let store = HistoryStore::open(&directory.path().join("ledger.sqlite")).unwrap();
    let generation = store.begin_scan().unwrap();
    let before = store.observe(&path, &old, generation).unwrap();
    let corrected = parse(&path, &rows);
    let current = store.observe(&path, &corrected, generation).unwrap();
    assert_eq!(current.key, before.key);
    assert_eq!(
        current.first_event_fingerprint,
        before.first_event_fingerprint
    );
    assert_mixed(&current.session);
    let stale = store.observe(&old_path, &old_copy, generation).unwrap();
    assert_eq!(stale.key, before.key);
    assert!(!stale.collision);
    assert_mixed(&stale.session);
    assert!(store.dirty_session_keys().unwrap().is_empty());

    let bound = |at| Some(time(at));
    let windows = [
        (bound("2026-01-01T00:00:01Z"), bound("2026-01-01T02:00:10Z")),
        (
            bound("2026-01-01T01:00:00Z"),
            bound("2026-01-01T01:59:59.999Z"),
        ),
        (bound("2026-01-01T02:00:00Z"), bound("2026-01-01T02:30:00Z")),
    ];
    let expected = corrected.range_totals_multi(&windows);
    let actual = store
        .range_totals_multi(std::slice::from_ref(&current.key), &windows)
        .unwrap();
    for (ledger, parsed) in actual.iter().zip(&expected) {
        let ledger = &ledger[&current.key];
        assert_eq!(ledger.tokens, parsed.tokens);
        assert_eq!(ledger.buckets, parsed.buckets);
    }
    assert_eq!(actual[1][&current.key].tokens.total_tokens, 22);
    assert_eq!(actual[2][&current.key].tokens.total_tokens, 11);
}

#[test]
fn a_legacy_checkpoint_can_cover_an_earlier_native_request_on_its_own() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("legacy-ending.jsonl");
    let mut rows = mixed();
    rows.remove(7); // The last request appears only in the legacy checkpoint.
    let session = parse(&path, &rows);
    assert_eq!(session.tokens_total.total_tokens, 77);
    assert_eq!(session.tokens_by_model["gpt-5.4"].total_tokens, 66);
    assert_eq!(session.tokens_by_model["gpt-5.4-mini"].total_tokens, 11);
    assert_eq!(session.tokens_history[2].request_input_tokens, Some(10));
    assert_eq!(
        session.tokens_history[2].timestamp,
        time("2026-01-01T02:00:03Z")
    );
}

#[test]
fn a_legacy_confirmation_can_describe_different_splits_of_the_same_request() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("different-splits.jsonl");
    let request = usage(20, 5, 2, 4, 2);
    let legacy = usage(20, 7, 0, 4, 0);
    let rows = [
        header(None),
        turn("2026-01-01T00:00:01Z", FIRST_TURN, "gpt-5.4"),
        native(
            "2026-01-01T00:00:02Z",
            FIRST_TURN,
            "resp_split",
            request.clone(),
            request.clone(),
            request,
        ),
        checkpoint("2026-01-01T00:00:03Z", Some(legacy.clone()), Some(legacy)),
    ];
    let session = parse(&path, &rows);
    assert_eq!(session.tokens_history.len(), 1);
    assert_eq!(session.tokens_total.total_tokens, 24);
    assert_eq!(session.tokens_total.cached_input_tokens, 5);
    assert_eq!(session.tokens_total.cache_creation_input_tokens, 2);
    assert_eq!(session.tokens_total.reasoning_output_tokens, 2);
}

#[test]
fn nonadvancing_context_checkpoint_does_not_charge_or_hide_compaction() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("compaction.jsonl");
    let mut rows = mixed();
    let before = usage(40, 8, 4, 4, 1);
    let without_compaction = usage(50, 10, 5, 5, 1);
    rows.insert(
        6,
        event(
            "2026-01-01T01:00:06Z",
            "compacted",
            json!({"replacement_history": []}),
        ),
    );
    rows.insert(
        7,
        checkpoint("2026-01-01T01:00:07Z", Some(before.clone()), Some(before)),
    );
    rows[10]["payload"]["info"]["total_token_usage"] = without_compaction;
    assert_mixed(&parse(&path, &rows));
}

#[test]
fn an_upgrade_with_unproved_indexed_facts_does_not_replace_them() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("upgrade-unproved.jsonl");
    let ledger_path = directory.path().join("ledger.sqlite");
    let rows = mixed();
    let legacy: Vec<_> = rows
        .iter()
        .filter(|row| row["type"] != "token_usage_record")
        .cloned()
        .collect();
    let old = parse(&path, &legacy);
    let store = HistoryStore::open(&ledger_path).unwrap();
    let generation = store.begin_scan().unwrap();
    let saved = store.observe(&path, &old, generation).unwrap();

    let connection = rusqlite::Connection::open(&ledger_path).unwrap();
    connection.execute(
        "UPDATE durable_token_events SET event_key = 'unproved-example' WHERE session_key=?1 AND event_index=1",
        [&saved.key],
    ).unwrap();
    let corrected = parse(&path, &rows);
    let error = store.observe(&path, &corrected, generation).unwrap_err();
    assert!(error
        .to_string()
        .contains("source does not cover retained token facts"));
    let remaining: i64 = connection.query_row(
        "SELECT COUNT(*) FROM durable_token_events WHERE session_key=?1 AND event_key='unproved-example'",
        [&saved.key],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(remaining, 1);
}

#[test]
fn referenced_fork_excludes_omitted_inherited_cumulative_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("reference-fork.jsonl");
    let first_child = usage(25, 9, 3, 2, 0);
    let through_first = usage(225, 59, 3, 12, 1);
    let second_child = usage(5, 0, 0, 1, 0);
    let through_second = usage(230, 59, 3, 13, 1);
    let rows = [
        header(Some(PARENT)),
        event(
            "2026-01-01T00:00:01Z",
            "event_msg",
            json!({ "type": "thread_settings_applied", "thread_id": THREAD, "thread_settings": {"model":"gpt-5.4-mini"}}),
        ),
        turn("2026-01-01T00:00:02Z", LAST_TURN, "gpt-5.4-mini"),
        native(
            "2026-01-01T00:00:03Z",
            LAST_TURN,
            "resp_child_1",
            first_child.clone(),
            first_child.clone(),
            through_first.clone(),
        ),
        checkpoint(
            "2026-01-01T00:00:04Z",
            Some(through_first),
            Some(first_child),
        ),
        native(
            "2026-01-01T00:00:05Z",
            LAST_TURN,
            "resp_child_2",
            second_child.clone(),
            usage(30, 9, 3, 3, 0),
            through_second.clone(),
        ),
        checkpoint(
            "2026-01-01T00:00:06Z",
            Some(through_second),
            Some(second_child),
        ),
    ];
    let session = parse(&path, &rows);
    assert_eq!(session.tokens_total.total_tokens, 33);
    assert_eq!(session.tokens_history.len(), 2);
    assert_eq!(session.turns[0].tokens.total_tokens, 33);
    assert_eq!(session.tokens_by_model["gpt-5.4-mini"].total_tokens, 33);
}

#[test]
fn fork_with_copied_parent_turn_and_root_turn_id_does_not_double_count() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fork-root-turn.jsonl");
    let child_usage = usage(166_276, 164_864, 0, 327, 0);
    let mut rows = vec![
        event(
            "2026-12-10T15:52:45.212Z",
            "session_meta",
            json!({
                "id": "01a260a8-3057-7e91-b7cb-2a51becaca66",
                "timestamp": "2026-12-10T15:52:45.212Z",
                "cli_version": "0.174.0-alpha.17",
                "forked_from_id": "01a26052-18d2-72f0-8b9e-a2c75b3f07aa",
            }),
        ),
        turn(
            "2026-12-10T15:52:45.213Z",
            "01a26052-1a5a-7ed1-8566-b1c609fb62fe",
            "gpt-6.2-astra",
        ),
        event(
            "2026-12-10T15:52:45.314Z",
            "event_msg",
            json!({
                "type": "thread_settings_applied",
                "thread_id": "01a260a8-3057-7e91-b7cb-2a51becaca66",
                "thread_settings": {"model": "gpt-6.2-astra"},
            }),
        ),
        turn(
            "2026-12-10T15:52:46.424Z",
            "01a260a8-3209-78d1-907f-bec701d1a4a4",
            "gpt-6.2-astra",
        ),
        event(
            "2026-12-10T15:52:57.005Z",
            "token_usage_record",
            json!({
                "thread_id": "01a260a8-3057-7e91-b7cb-2a51becaca66",
                "session_id": "01a26052-18d2-72f0-8b9e-a2c75b3f07aa",
                "turn_id": "01a260a8-3209-78d1-907f-bec701d1a4a4",
                "root_turn_id": "01a26052-1a5a-7ed1-8566-b1c609fb62fe",
                "response_id": "resp_child_root",
                "model": "gpt-6.2-astra",
                "usage": child_usage,
                "turn_token_usage": child_usage,
                "thread_token_usage": child_usage,
            }),
        ),
        checkpoint(
            "2026-12-10T15:52:59.496Z",
            Some(child_usage.clone()),
            Some(child_usage.clone()),
        ),
    ];
    let corrected = parse(&path, &rows);
    assert_eq!(corrected.tokens_total.total_tokens, 166_603);
    assert_eq!(corrected.tokens_history.len(), 1);
    assert_eq!(corrected.turns[0].tokens.total_tokens, 0);
    assert_eq!(corrected.turns[1].tokens.total_tokens, 166_603);

    // Simulate a prior format-3 snapshot where the response and checkpoint were both counted.
    let mut doubled = corrected.clone();
    let mut duplicate_point = corrected.tokens_history[0].clone();
    duplicate_point.timestamp = time("2026-12-10T15:52:59.496Z");
    duplicate_point.request_input_tokens = Some(166_276);
    duplicate_point.total_tokens = 333_206;
    doubled.tokens_history.push(duplicate_point);
    doubled.tokens_total += &corrected.tokens_history[0].delta;
    doubled
        .tokens_by_model
        .entry("gpt-6.2-astra".into())
        .and_modify(|t| *t += &corrected.tokens_history[0].delta);

    let ledger_path = directory.path().join("format3-upgrade.sqlite");
    let store = HistoryStore::open(&ledger_path).unwrap();
    let generation = store.begin_scan().unwrap();
    let before = store.observe(&path, &doubled, generation).unwrap();
    // Downgrade the stored snapshot's format_version to 3 (prior response format).
    rusqlite::Connection::open(&ledger_path)
        .unwrap()
        .execute(
            "UPDATE session_snapshots SET format_version = 3 WHERE session_key = ?1",
            [&before.key],
        )
        .unwrap();
    let after = store.observe(&path, &corrected, generation).unwrap();
    assert_eq!(after.key, before.key);
    assert!(!after.collision);
    assert_eq!(after.session.tokens_total.total_tokens, 166_603);
    let ranged = store
        .range_totals_multi(std::slice::from_ref(&after.key), &[(None, None)])
        .unwrap();
    assert_eq!(ranged[0][&after.key].tokens.total_tokens, 166_603);

    // Re-observing the same source with a stale checkpoint-only parse cannot undo format 4.
    rows.remove(4);
    let stale_checkpoint_only = parse(&path, &rows);
    assert!(stale_checkpoint_only.codex_usage_lineage.is_none());
    let kept = store
        .observe(&path, &stale_checkpoint_only, generation)
        .unwrap();
    assert_eq!(kept.key, after.key);
    assert!(!kept.collision);
    assert_eq!(kept.session.tokens_total.total_tokens, 166_603);
}

#[test]
fn legacy_pre_0172_fork_strips_copied_parent_history_and_upgrades_ledger() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("legacy-fork.jsonl");
    let inherited_first = usage(2_420_000_000, 0, 0, 1_050_761, 0);
    let inherited_second = usage(2_420_020_000, 0, 0, 1_055_927, 0);
    let child_delta = usage(20_000, 15_000, 0, 1_000, 0);
    let through_child = usage(2_420_040_000, 15_000, 0, 1_056_927, 0);
    let rows = [
        event(
            "2026-08-03T12:29:08.121Z",
            "session_meta",
            json!({
                "id": "019fc799-555c-7b90-9425-a407653490ff",
                "timestamp": "2026-08-03T12:29:02.765Z",
                "cli_version": "0.146.0-alpha.9.2",
                "forked_from_id": "019fb61a-a310-7e00-8388-8cf543bb2782",
            }),
        ),
        checkpoint(
            "2026-08-03T12:29:08.121Z",
            Some(inherited_first.clone()),
            Some(usage(20_000, 0, 0, 5_166, 0)),
        ),
        event(
            "2026-08-03T12:29:08.121Z",
            "event_msg",
            json!({
                "type": "task_started",
                "turn_id": "rollout-2",
                "started_at": 1_785_760_148,
            }),
        ),
        event(
            "2026-08-03T12:29:08.121Z",
            "event_msg",
            json!({
                "type": "task_started",
                "turn_id": "019fc78c-4df3-7dc3-b45a-238397457182",
                "started_at": 1_785_759_288,
            }),
        ),
        checkpoint(
            "2026-08-03T12:29:08.121Z",
            Some(inherited_second),
            Some(usage(20_000, 0, 0, 5_166, 0)),
        ),
        event(
            "2026-08-03T12:29:08.121Z",
            "event_msg",
            json!({
                "type": "task_started",
                "turn_id": "019fc799-6ed4-7912-a93f-ce72961cd612",
                "started_at": 1_785_760_149,
            }),
        ),
        turn(
            "2026-08-03T12:29:08.121Z",
            "019fc799-6ed4-7912-a93f-ce72961cd612",
            "gpt-5.6-sol",
        ),
        checkpoint(
            "2026-08-03T12:29:09.000Z",
            Some(through_child),
            Some(child_delta),
        ),
    ];
    let parsed = parse(&path, &rows);
    assert_eq!(parsed.tokens_total.total_tokens, 21_000);
    assert_eq!(parsed.tokens_history.len(), 1);
    assert!(!parsed.tokens_by_model.contains_key("unknown"));
    assert_eq!(parsed.tokens_by_model["gpt-5.6-sol"].total_tokens, 21_000);
    assert!(parsed.codex_usage_lineage.is_some());

    // Build the exact legacy format-2 snapshot from the raw checkpoints and prove in-place upgrade.
    let mut legacy = parsed.clone();
    legacy.tokens_history = parsed
        .codex_usage_lineage
        .as_ref()
        .unwrap()
        .checkpoint_events
        .clone();
    legacy.codex_usage_lineage = None;
    legacy.tokens_total = legacy.tokens_history.iter().fold(
        odometer_lib::model::TokenTotals::default(),
        |mut acc, p| {
            acc += &p.delta;
            acc
        },
    );

    let ledger_path = directory.path().join("legacy-fork.sqlite");
    let store = HistoryStore::open(&ledger_path).unwrap();
    let generation = store.begin_scan().unwrap();
    let before = store.observe(&path, &legacy, generation).unwrap();
    let after = store.observe(&path, &parsed, generation).unwrap();
    assert_eq!(after.key, before.key);
    assert!(!after.collision);
    assert_eq!(after.session.tokens_total.total_tokens, 21_000);
    let ranged = store
        .range_totals_multi(std::slice::from_ref(&after.key), &[(None, None)])
        .unwrap();
    assert_eq!(ranged[0][&after.key].tokens.total_tokens, 21_000);
}

#[test]
fn legacy_compacted_fork_strips_omitted_parent_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("legacy-compacted-fork.jsonl");
    let first_last = usage(160_000, 140_000, 0, 7_991, 0);
    let first_total = usage(580_000_000, 140_000, 0, 1_164_334, 0);
    let second_last = usage(160_000, 140_000, 0, 8_323, 0);
    let second_total = usage(580_160_000, 280_000, 0, 1_172_657, 0);
    let rows = [
        event(
            "2026-07-17T10:17:54.971Z",
            "session_meta",
            json!({
                "id": "019f6f95-0466-7e73-a445-8c2a0d961c05",
                "timestamp": "2026-07-17T10:17:49.823Z",
                "cli_version": "0.144.2",
                "forked_from_id": "019f6953-6d3b-78c0-8313-07d3da12dbb9",
            }),
        ),
        event(
            "2026-07-17T10:17:54.971Z",
            "event_msg",
            json!({
                "type": "task_started",
                "turn_id": "019f6fd9-a48a-7cd0-8c22-7645e4dce498",
                "started_at": 1_784_287_962,
            }),
        ),
        turn(
            "2026-07-17T10:17:54.971Z",
            "019f6fd9-a48a-7cd0-8c22-7645e4dce498",
            "gpt-5.6-sol",
        ),
        checkpoint(
            "2026-07-17T10:17:54.971Z",
            Some(first_total),
            Some(first_last),
        ),
        checkpoint(
            "2026-07-17T10:17:54.971Z",
            Some(second_total),
            Some(second_last),
        ),
    ];
    let parsed = parse(&path, &rows);
    assert_eq!(parsed.tokens_total.total_tokens, 336_314);
    assert_eq!(parsed.tokens_history.len(), 2);
    assert_eq!(parsed.tokens_by_model["gpt-5.6-sol"].total_tokens, 336_314);

    let mut legacy = parsed.clone();
    legacy.tokens_history = parsed
        .codex_usage_lineage
        .as_ref()
        .unwrap()
        .checkpoint_events
        .clone();
    legacy.codex_usage_lineage = None;
    legacy.tokens_total = legacy.tokens_history.iter().fold(
        odometer_lib::model::TokenTotals::default(),
        |mut acc, p| {
            acc += &p.delta;
            acc
        },
    );

    let ledger_path = directory.path().join("legacy-compacted.sqlite");
    let store = HistoryStore::open(&ledger_path).unwrap();
    let generation = store.begin_scan().unwrap();
    let before = store.observe(&path, &legacy, generation).unwrap();
    let after = store.observe(&path, &parsed, generation).unwrap();
    assert_eq!(after.key, before.key);
    assert!(!after.collision);
    assert_eq!(after.session.tokens_total.total_tokens, 336_314);
    let ranged = store
        .range_totals_multi(std::slice::from_ref(&after.key), &[(None, None)])
        .unwrap();
    assert_eq!(ranged[0][&after.key].tokens.total_tokens, 336_314);
}

#[test]
fn nested_turn_in_non_forked_session_reconciles_root_turn_id_without_double_count() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("nested-root-turn.jsonl");
    let child_usage = usage(120, 40, 0, 20, 0);
    let rows = [
        header(None),
        turn("2026-01-01T00:00:01Z", FIRST_TURN, "gpt-5.4"),
        turn("2026-01-01T00:00:02Z", LAST_TURN, "gpt-5.4"),
        event(
            "2026-01-01T00:00:03Z",
            "token_usage_record",
            json!({
                "thread_id": THREAD,
                "session_id": SESSION,
                "turn_id": LAST_TURN,
                "root_turn_id": FIRST_TURN,
                "response_id": "resp_nested",
                "usage": child_usage,
                "turn_token_usage": child_usage,
                "thread_token_usage": child_usage,
            }),
        ),
        checkpoint(
            "2026-01-01T00:00:04Z",
            Some(child_usage.clone()),
            Some(child_usage),
        ),
    ];
    let parsed = parse(&path, &rows);
    assert_eq!(parsed.tokens_total.total_tokens, 140);
    assert_eq!(parsed.tokens_history.len(), 1);
}

#[test]
fn format2_and_format3_fork_upgrades_succeed_when_turn0_started_at_changed_from_event_ts_to_unix_seconds(
) {
    let directory = tempfile::tempdir().unwrap();

    // Part 1: pre-v0.10.3 format-2 fork whose turns[0].started_at was envelope event_ts (with ms).
    let fmt2_path = directory.path().join("legacy-fork-ms-turn-start.jsonl");
    let first_last = usage(160_000, 140_000, 0, 7_991, 0);
    let first_total = usage(580_000_000, 140_000, 0, 1_164_334, 0);
    let second_last = usage(160_000, 140_000, 0, 8_323, 0);
    let second_total = usage(580_160_000, 280_000, 0, 1_172_657, 0);
    let fmt2_rows = [
        event(
            "2026-07-17T10:17:54.971Z",
            "session_meta",
            json!({
                "id": "019f6f95-0466-7e73-a445-8c2a0d961c05",
                "timestamp": "2026-07-17T10:17:49.823Z",
                "cli_version": "0.144.2",
                "forked_from_id": "019f6953-6d3b-78c0-8313-07d3da12dbb9",
            }),
        ),
        event(
            "2026-07-17T10:17:54.971Z",
            "event_msg",
            json!({
                "type": "task_started",
                "turn_id": "019f6fd9-a48a-7cd0-8c22-7645e4dce498",
                "started_at": 1_784_287_962,
            }),
        ),
        turn(
            "2026-07-17T10:17:54.971Z",
            "019f6fd9-a48a-7cd0-8c22-7645e4dce498",
            "gpt-5.6-sol",
        ),
        checkpoint(
            "2026-07-17T10:17:54.971Z",
            Some(first_total),
            Some(first_last),
        ),
        checkpoint(
            "2026-07-17T10:17:54.971Z",
            Some(second_total),
            Some(second_last),
        ),
    ];
    let fmt2_parsed = parse(&fmt2_path, &fmt2_rows);
    assert_eq!(fmt2_parsed.tokens_total.total_tokens, 336_314);
    assert_eq!(
        fmt2_parsed.turns[0].started_at,
        Some(time("2026-07-17T11:32:42Z"))
    );

    let mut fmt2_legacy = fmt2_parsed.clone();
    fmt2_legacy.turns[0].started_at = Some(time("2026-07-17T10:17:54.971Z"));
    fmt2_legacy.tokens_history = fmt2_parsed
        .codex_usage_lineage
        .as_ref()
        .unwrap()
        .checkpoint_events
        .clone();
    fmt2_legacy.codex_usage_lineage = None;
    fmt2_legacy.tokens_total = fmt2_legacy.tokens_history.iter().fold(
        odometer_lib::model::TokenTotals::default(),
        |mut acc, point| {
            acc += &point.delta;
            acc
        },
    );
    assert!(fmt2_legacy.tokens_total.total_tokens > fmt2_parsed.tokens_total.total_tokens);

    let fmt2_ledger = directory.path().join("fmt2-ms-upgrade.sqlite");
    let store = HistoryStore::open(&fmt2_ledger).unwrap();
    let generation = store.begin_scan().unwrap();
    let before = store.observe(&fmt2_path, &fmt2_legacy, generation).unwrap();
    let after = store.observe(&fmt2_path, &fmt2_parsed, generation).unwrap();
    assert_eq!(after.key, before.key);
    assert!(!after.collision);
    assert_eq!(after.session.tokens_total.total_tokens, 336_314);
    let fmt2_stored_format: i64 = rusqlite::Connection::open(&fmt2_ledger)
        .unwrap()
        .query_row(
            "SELECT format_version FROM session_snapshots WHERE session_key = ?1",
            [&after.key],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fmt2_stored_format, 4);
    let ranged = store
        .range_totals_multi(std::slice::from_ref(&after.key), &[(None, None)])
        .unwrap();
    assert_eq!(ranged[0][&after.key].tokens.total_tokens, 336_314);

    // Part 2: format-3 fork with doubled root_turn_id usage and millisecond turns[0].started_at.
    let fmt3_path = directory.path().join("format3-fork-ms-turn-start.jsonl");
    let child_usage = usage(166_276, 150_000, 0, 327, 0);
    let fmt3_rows = [
        event(
            "2026-12-10T15:52:46.424Z",
            "session_meta",
            json!({
                "id": "01a260a8-3057-7e91-b7cb-2a51becaca66",
                "timestamp": "2026-12-10T15:52:45.912Z",
                "cli_version": "0.171.0-alpha.13.2",
                "forked_from_id": "01a26052-18d2-72f0-8b9e-a2c75b3f07aa",
            }),
        ),
        event(
            "2026-12-10T15:52:46.424Z",
            "event_msg",
            json!({
                "type": "task_started",
                "turn_id": "01a26052-1a5a-7ed1-8566-b1c609fb62fe",
                "started_at": 1_796_917_903,
            }),
        ),
        event(
            "2026-12-10T15:52:46.424Z",
            "event_msg",
            json!({
                "type": "thread_settings_applied",
                "thread_id": "01a260a8-3057-7e91-b7cb-2a51becaca66",
                "thread_settings": {"model": "gpt-6.2-astra"},
            }),
        ),
        turn(
            "2026-12-10T15:52:46.424Z",
            "01a260a8-3209-78d1-907f-bec701d1a4a4",
            "gpt-6.2-astra",
        ),
        event(
            "2026-12-10T15:52:57.005Z",
            "token_usage_record",
            json!({
                "thread_id": "01a260a8-3057-7e91-b7cb-2a51becaca66",
                "session_id": "01a26052-18d2-72f0-8b9e-a2c75b3f07aa",
                "turn_id": "01a260a8-3209-78d1-907f-bec701d1a4a4",
                "root_turn_id": "01a26052-1a5a-7ed1-8566-b1c609fb62fe",
                "response_id": "resp_child_root_ms",
                "model": "gpt-6.2-astra",
                "usage": child_usage,
                "turn_token_usage": child_usage,
                "thread_token_usage": child_usage,
            }),
        ),
        checkpoint(
            "2026-12-10T15:52:59.496Z",
            Some(child_usage.clone()),
            Some(child_usage),
        ),
    ];
    let fmt3_parsed = parse(&fmt3_path, &fmt3_rows);
    assert_eq!(fmt3_parsed.tokens_total.total_tokens, 166_603);
    assert_ne!(
        fmt3_parsed.turns[0].started_at,
        Some(time("2026-12-10T15:52:46.424Z"))
    );

    let mut fmt3_doubled = fmt3_parsed.clone();
    fmt3_doubled.turns[0].started_at = Some(time("2026-12-10T15:52:46.424Z"));
    let mut duplicate_point = fmt3_parsed.tokens_history[0].clone();
    duplicate_point.timestamp = time("2026-12-10T15:52:59.496Z");
    duplicate_point.request_input_tokens = Some(166_276);
    duplicate_point.total_tokens = 333_206;
    fmt3_doubled.tokens_history.push(duplicate_point);
    fmt3_doubled.tokens_total += &fmt3_parsed.tokens_history[0].delta;
    fmt3_doubled
        .tokens_by_model
        .entry("gpt-6.2-astra".into())
        .and_modify(|totals| *totals += &fmt3_parsed.tokens_history[0].delta);

    let fmt3_ledger = directory.path().join("fmt3-ms-upgrade.sqlite");
    let store = HistoryStore::open(&fmt3_ledger).unwrap();
    let generation = store.begin_scan().unwrap();
    let before = store
        .observe(&fmt3_path, &fmt3_doubled, generation)
        .unwrap();
    rusqlite::Connection::open(&fmt3_ledger)
        .unwrap()
        .execute(
            "UPDATE session_snapshots SET format_version = 3 WHERE session_key = ?1",
            [&before.key],
        )
        .unwrap();
    let after = store.observe(&fmt3_path, &fmt3_parsed, generation).unwrap();
    assert_eq!(after.key, before.key);
    assert!(!after.collision);
    assert_eq!(after.session.tokens_total.total_tokens, 166_603);
    let fmt3_stored_format: i64 = rusqlite::Connection::open(&fmt3_ledger)
        .unwrap()
        .query_row(
            "SELECT format_version FROM session_snapshots WHERE session_key = ?1",
            [&after.key],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fmt3_stored_format, 4);
    let ranged = store
        .range_totals_multi(std::slice::from_ref(&after.key), &[(None, None)])
        .unwrap();
    assert_eq!(ranged[0][&after.key].tokens.total_tokens, 166_603);
}

#[test]
fn compacted_pre_model_unknown_tokens_backfill_and_upgrade_ledger_in_place() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("compacted-guardian.jsonl");
    let baseline = usage(159_000_000, 150_000_000, 0, 228_820, 0);
    let baseline_last = usage(81_000, 70_000, 0, 551, 0);
    let next_last = usage(79_000, 70_000, 0, 179, 0);
    let next_total = usage(159_079_000, 150_070_000, 0, 228_999, 0);
    let rows = [
        json!({
            "timestamp": "2026-07-31T20:37:21.640Z",
            "ordinal": 0,
            "type": "session_meta",
            "payload": {
                "id": "019fb9e5-50fa-7563-9b7a-d3ea0f91bd03",
                "parent_thread_id": "019fb61a-a310-7e00-8388-8cf543bb2782",
                "timestamp": "2026-07-31T20:37:21.379Z",
                "cli_version": "0.146.0-alpha.9.2",
                "source": {"subagent": {"other": "guardian"}},
            },
        }),
        json!({
            "timestamp": "2026-07-31T20:37:21.640Z",
            "ordinal": 1,
            "type": "compacted",
            "payload": {"message": "", "replacement_history": []},
        }),
        checkpoint(
            "2026-07-31T20:37:21.640Z",
            Some(baseline.clone()),
            Some(baseline_last),
        ),
        event(
            "2026-07-31T20:37:21.640Z",
            "event_msg",
            json!({
                "type": "task_started",
                "turn_id": "rollout-2",
                "started_at": 1_785_530_241,
            }),
        ),
        turn(
            "2026-07-31T20:37:21.640Z",
            "019fc3bb-1bcd-7792-9ad9-edb5ad21a244",
            "codex-auto-review",
        ),
        checkpoint(
            "2026-07-31T20:37:21.640Z",
            Some(next_total.clone()),
            Some(next_last),
        ),
    ];

    let expected_total = next_total["total_tokens"].as_u64().unwrap();
    let parsed = parse(&path, &rows);
    assert!(!parsed.tokens_by_model.contains_key("unknown"));
    assert_eq!(
        parsed.tokens_by_model["codex-auto-review"].total_tokens,
        expected_total
    );
    assert_eq!(
        parsed
            .codex_usage_lineage
            .as_ref()
            .unwrap()
            .checkpoint_events[0]
            .model
            .as_deref(),
        Some("unknown")
    );
    assert_eq!(
        parsed.tokens_history[0].model.as_deref(),
        Some("codex-auto-review")
    );

    // Build the old format-2 snapshot (unknown on event 0, ms timestamp on turns[0].started_at).
    let mut legacy = parsed.clone();
    legacy.turns[0].started_at = Some(time("2026-07-31T20:37:21.640Z"));
    legacy.tokens_history = parsed
        .codex_usage_lineage
        .as_ref()
        .unwrap()
        .checkpoint_events
        .clone();
    legacy.codex_usage_lineage = None;
    legacy.tokens_by_model.clear();
    for point in &legacy.tokens_history {
        let model = point.model.as_deref().unwrap_or("unknown");
        *legacy.tokens_by_model.entry(model.to_owned()).or_default() += &point.delta;
    }
    assert!(legacy.tokens_by_model.contains_key("unknown"));

    let ledger_path = directory.path().join("compacted-guardian.sqlite");
    let store = HistoryStore::open(&ledger_path).unwrap();
    let generation = store.begin_scan().unwrap();
    let before = store.observe(&path, &legacy, generation).unwrap();
    let after = store.observe(&path, &parsed, generation).unwrap();
    assert_eq!(after.key, before.key);
    assert!(!after.collision);
    assert_eq!(after.session.tokens_total.total_tokens, expected_total);
    let conn = rusqlite::Connection::open(&ledger_path).unwrap();
    let (format_version, unknown_events, review_tokens): (i64, i64, i64) = (
        conn.query_row(
            "SELECT format_version FROM session_snapshots WHERE session_key = ?1",
            [&after.key],
            |row| row.get(0),
        )
        .unwrap(),
        conn.query_row(
            "SELECT COUNT(*) FROM durable_token_events WHERE session_key = ?1 AND (model IS NULL OR model = 'unknown')",
            [&after.key],
            |row| row.get(0),
        )
        .unwrap(),
        conn.query_row(
            "SELECT COALESCE(SUM(total_tokens), 0) FROM durable_token_events WHERE session_key = ?1 AND model = 'codex-auto-review'",
            [&after.key],
            |row| row.get(0),
        )
        .unwrap(),
    );
    assert_eq!(format_version, 4);
    assert_eq!(unknown_events, 0);
    assert_eq!(review_tokens, expected_total as i64);
}
