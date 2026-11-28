use odometer_lib::{
    claude_parser::ClaudeSessionParser,
    parser::SessionParser,
    tool_catalog::{CatalogSource, ToolLoading},
};
use serde_json::{json, Value};

fn codex_line(kind: &str, payload: Value) -> String {
    json!({"timestamp": "2026-08-15T12:00:00Z", "type": kind, "payload": payload}).to_string()
}

#[test]
fn codex_keeps_namespace_and_catalog_evidence_across_resume() {
    let mut parser = SessionParser::new("synthetic.jsonl".into(), false);
    let metadata = json!({
        "id":"synthetic",
        "timestamp":"2026-08-15T12:00:00Z",
        "dynamic_tools":[
            {"name":"inspect","namespace":"fixture","exposeToContext":false,
             "description":"PRIVATE_SCHEMA_DESCRIPTION","inputSchema":{"private":"PRIVATE_SCHEMA_BODY"}},
            {"name":"eager_legacy"}
        ]
    });
    parser
        .apply_line(&codex_line("session_meta", metadata))
        .unwrap();
    // Canonical compact payload order exercises the fast path's discriminator.
    parser.apply_line(r#"{"timestamp":"2026-08-15T12:00:01Z","type":"response_item","payload":{"type":"additional_tools","role":"developer","tools":[{"type":"namespace","name":"fixture","tools":[{"type":"function","name":"inspect"},{"type":"custom","name":"patch"}]},{"type":"function","name":"bad/tool"}]}}"#).unwrap();
    parser.apply_line(r#"{"timestamp":"2026-08-15T12:00:02Z","type":"response_item","payload":{"type" : "tool_search_output","status":"completed","tools":[{"type":"function","name":"deferred","defer_loading":true},{"type":"function","name":"unspecified"}]}}"#).unwrap();
    parser.apply_line(r#"{"timestamp":"2026-08-15T12:00:03Z","type":"response_item","payload":{"type" : "function_call","call_id":"call-1","namespace":"fixture","name":"inspect","arguments":"{}"}}"#).unwrap();
    parser
        .apply_line(&codex_line("session_meta", json!({"id":"synthetic"})))
        .unwrap();

    let session = parser.session.as_ref().unwrap();
    let catalog = &session.tool_catalog;
    assert_eq!(
        catalog.sources,
        [
            CatalogSource::CodexDynamicTools,
            CatalogSource::CodexAdditionalTools,
            CatalogSource::CodexToolSearch,
        ]
        .into()
    );
    assert_eq!(catalog.offers["fixture/inspect"], ToolLoading::Mixed);
    assert_eq!(catalog.offers["fixture/patch"], ToolLoading::Eager);
    assert_eq!(catalog.offers["eager_legacy"], ToolLoading::Eager);
    assert_eq!(catalog.offers["deferred"], ToolLoading::Deferred);
    assert_eq!(catalog.offers["unspecified"], ToolLoading::Unknown);
    assert!(!catalog.offers.contains_key("bad/tool"));
    assert_eq!(session.tool_observations.len(), 1);
    assert_eq!(
        session.tool_observations[0].namespace.as_deref(),
        Some("fixture")
    );
    let serialized = serde_json::to_string(session).unwrap();
    assert!(!serialized.contains("PRIVATE_SCHEMA"));
}

#[test]
fn claude_collects_only_declared_names_and_keeps_unknown_distinct_from_eager() {
    let mut parser = ClaudeSessionParser::new("synthetic.jsonl".into());
    for line in [
        r#"{"type":"system","subtype":"init","session_id":"fixture","tools":["Listed"]}"#,
        r#"{"type":"api-request-shape","timestamp":"2026-08-15T12:00:00Z","sessionId":"fixture","shape":{"tools":[{"name":"Read","eager_input_streaming":true},{"name":"Search","defer_loading":true},{"name":"Ambiguous","defer_loading":"bad"},{"name":"Read","input_schema":{"secret":"PRIVATE_SCHEMA_BODY"}}]}}"#,
        r#"{"type":"attachment","timestamp":"2026-08-15T12:00:01Z","sessionId":"fixture","attachment":{"type":"deferred_tools_delta","addedNames":["Read"],"readdedNames":["Returning"],"removedNames":["Removed"],"addedLines":["PRIVATE_SCHEMA_BODY"],"wireHiddenNames":["Hidden"]}}"#,
        r#"{"type":"attachment","timestamp":"2026-08-15T12:00:02Z","sessionId":"fixture","attachment":{"type":"deferred_tools_record","entries":[{"name":"Deferred","defer_loading":true}],"toolInputCopies":[{"copy":"PRIVATE_SCHEMA_BODY"}]}}"#,
        r#"{"type":"tools-used","sessionId":"fixture","tools":["OnlyUsed"]}"#,
    ] {
        parser.apply_line(line).unwrap();
    }
    let session = parser.session.as_ref().unwrap();
    let catalog = &session.tool_catalog;
    assert_eq!(
        catalog.sources,
        [
            CatalogSource::ClaudeInit,
            CatalogSource::ClaudeRequestShape,
            CatalogSource::ClaudeDeferredTools,
        ]
        .into()
    );
    assert_eq!(
        catalog.offers,
        [
            ("Ambiguous".into(), ToolLoading::Unknown),
            ("Deferred".into(), ToolLoading::Deferred),
            ("Listed".into(), ToolLoading::Unknown),
            ("Read".into(), ToolLoading::Mixed),
            ("Returning".into(), ToolLoading::Deferred),
            ("Search".into(), ToolLoading::Deferred),
        ]
        .into()
    );
    assert!(!serde_json::to_string(session)
        .unwrap()
        .contains("PRIVATE_SCHEMA"));
}

#[test]
fn missing_catalog_is_omitted_and_truncated_catalog_still_updates_known_entries() {
    let mut parser = SessionParser::new("synthetic.jsonl".into(), false);
    parser
        .apply_line(&codex_line(
            "session_meta",
            json!({"id":"synthetic","timestamp":"2026-08-15T12:00:00Z"}),
        ))
        .unwrap();
    let wire = serde_json::to_value(parser.session.as_ref().unwrap()).unwrap();
    assert!(wire.get("tool_catalog").is_none());
    let restored: odometer_lib::model::Session = serde_json::from_value(wire).unwrap();
    assert!(restored.tool_catalog.sources.is_empty());

    let definitions: Vec<_> = (0..2100)
        .map(|i| json!({"name": format!("tool_{i}")}))
        .collect();
    parser
        .apply_line(&codex_line(
            "session_meta",
            json!({"id":"synthetic","dynamic_tools": definitions}),
        ))
        .unwrap();
    parser.apply_line(&codex_line(
        "session_meta",
        json!({"id":"synthetic","dynamic_tools":[{"type":"function","name":"tool_0","deferLoading":true}]}),
    )).unwrap();
    let catalog = &parser.session.unwrap().tool_catalog;
    assert!(catalog.limited);
    assert_eq!(catalog.offers.len(), 2048);
    assert_eq!(catalog.offers["tool_0"], ToolLoading::Mixed);
}
