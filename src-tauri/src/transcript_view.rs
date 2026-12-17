//! Bounded presentation of explicitly opened source records. Never used by accounting.
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Serialize)]
pub struct TranscriptPresentation {
    pub role: Option<String>,
    pub timestamp: Option<String>,
    pub blocks: Vec<TranscriptBlock>,
}
#[derive(Debug, Serialize)]
pub struct TranscriptBlock {
    pub kind: &'static str,
    pub text: String,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub edit: Option<TranscriptEdit>,
}
#[derive(Debug, Serialize)]
pub struct TranscriptEdit {
    pub path: Option<String>,
    pub before: String,
    pub after: String,
}
fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}
fn body(value: &Value, include_payload: bool) -> String {
    if !include_payload {
        return String::new();
    }
    value.as_str().map(str::to_owned).unwrap_or_else(|| {
        if value.is_null() {
            String::new()
        } else {
            serde_json::to_string_pretty(value).unwrap_or_default()
        }
    })
}
fn block(kind: &'static str, text: String) -> TranscriptBlock {
    TranscriptBlock {
        kind,
        text,
        call_id: None,
        name: None,
        edit: None,
    }
}
fn tool(
    kind: &'static str,
    value: &Value,
    name: Option<String>,
    id: Option<String>,
    payload: &Value,
    include_payload: bool,
) -> TranscriptBlock {
    let mut result = block(kind, body(payload, include_payload));
    result.name = name;
    result.call_id = id;
    // This is a provider-recorded replacement, not a reconstructed file diff.
    if kind == "tool_call" && include_payload {
        if let (Some(before), Some(after)) = (
            payload.get("old_string").and_then(Value::as_str),
            payload.get("new_string").and_then(Value::as_str),
        ) {
            result.edit = Some(TranscriptEdit {
                path: string(&payload["file_path"]),
                before: before.into(),
                after: after.into(),
            });
        }
        // Codex arguments may themselves be a JSON string. Parsing belongs here.
        if result.edit.is_none()
            && result
                .name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case("edit"))
        {
            if let Some(input) = payload
                .as_str()
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
            {
                if let (Some(before), Some(after)) =
                    (input["old_string"].as_str(), input["new_string"].as_str())
                {
                    result.edit = Some(TranscriptEdit {
                        path: string(&input["file_path"]),
                        before: before.into(),
                        after: after.into(),
                    });
                }
            }
        }
    }
    if value["is_error"] == true {
        result.kind = "tool_error";
    }
    result
}
fn content(value: &Value, blocks: &mut Vec<TranscriptBlock>, include_payload: bool) {
    if let Some(text) = value.as_str() {
        blocks.push(block(
            "text",
            if include_payload {
                text.into()
            } else {
                String::new()
            },
        ));
        return;
    }
    let Some(parts) = value.as_array() else {
        return;
    };
    for part in parts {
        match part["type"].as_str().unwrap_or("") {
            "text" | "input_text" | "output_text" => {
                blocks.push(block("text", body(&part["text"], include_payload)))
            }
            "thinking" | "reasoning" => {
                blocks.push(block("reasoning", body(&part["thinking"], include_payload)))
            }
            "tool_use" => blocks.push(tool(
                "tool_call",
                part,
                string(&part["name"]),
                string(&part["id"]),
                &part["input"],
                include_payload,
            )),
            "tool_result" => blocks.push(tool(
                "tool_result",
                part,
                None,
                string(&part["tool_use_id"]),
                &part["content"],
                include_payload,
            )),
            _ => blocks.push(block("source_block", body(part, include_payload))),
        }
    }
}
pub fn present(value: &Value) -> TranscriptPresentation {
    project(value, true)
}

pub(crate) fn link_blocks(value: &Value) -> Vec<TranscriptBlock> {
    project(value, false).blocks
}

fn project(value: &Value, include_payload: bool) -> TranscriptPresentation {
    let mut result = TranscriptPresentation {
        role: None,
        timestamp: string(&value["timestamp"]),
        blocks: vec![],
    };
    let record_type = value["type"].as_str().unwrap_or("");
    if record_type == "response_item" {
        let item = &value["payload"];
        result.role = string(&item["role"]);
        match item["type"].as_str().unwrap_or("") {
            "message" => content(&item["content"], &mut result.blocks, include_payload),
            "function_call" => result.blocks.push(tool(
                "tool_call",
                item,
                string(&item["name"]),
                string(&item["call_id"]),
                &item["arguments"],
                include_payload,
            )),
            "custom_tool_call" => result.blocks.push(tool(
                "tool_call",
                item,
                string(&item["name"]),
                string(&item["call_id"]),
                &item["input"],
                include_payload,
            )),
            "function_call_output" | "custom_tool_call_output" => result.blocks.push(tool(
                "tool_result",
                item,
                None,
                string(&item["call_id"]),
                &item["output"],
                include_payload,
            )),
            "reasoning" => {
                content(&item["summary"], &mut result.blocks, include_payload);
                // The envelope is authoritative even when a provider spells a
                // summary part as generic text or supplies an assistant role.
                for block in &mut result.blocks {
                    if block.kind == "text" {
                        block.kind = "reasoning";
                    }
                }
            }
            _ => (),
        }
    } else if record_type == "user" || record_type == "assistant" {
        result.role = Some(record_type.into());
        content(
            &value["message"]["content"],
            &mut result.blocks,
            include_payload,
        );
    } else if record_type == "event_msg" {
        let payload = &value["payload"];
        if spawn_event(value).is_some() {
            result.blocks.push(block("agent_spawn", String::new()));
        }
        match payload["type"].as_str().unwrap_or("") {
            "user_message" => {
                result.role = Some("user".into());
                result
                    .blocks
                    .push(block("text", body(&payload["message"], include_payload)));
            }
            "agent_message" => {
                result.role = Some("assistant".into());
                result
                    .blocks
                    .push(block("text", body(&payload["message"], include_payload)));
            }
            _ => (),
        }
    } else if value["step_index"].is_u64() && value["created_at"].is_string() {
        match record_type {
            "USER_INPUT" if value["source"] == "USER_EXPLICIT" => {
                result.role = Some("user".into());
                if let Some(text) = value["content"].as_str() {
                    result.blocks.push(block(
                        "text",
                        if include_payload {
                            crate::antigravity_parser::user_request(text).into()
                        } else {
                            String::new()
                        },
                    ));
                }
            }
            "PLANNER_RESPONSE" => {
                result.role = Some("assistant".into());
                content(&value["content"], &mut result.blocks, include_payload);
                if let Some(calls) = value["tool_calls"].as_array() {
                    for call in calls {
                        if let Some(name) = call.get("name").and_then(Value::as_str) {
                            let mut item = block("tool_use", name.to_owned());
                            item.name = Some(name.to_owned());
                            result.blocks.push(item);
                        }
                    }
                }
            }
            _ => {}
        }
        result.timestamp = string(&value["created_at"]);
    }
    // Unknown records remain fully inspectable via raw_json; never infer a role.
    result
}

pub(crate) enum SpawnEvent<'a> {
    Child(Option<&'a str>),
    Ambiguous,
}

/// The verified parent source scopes Started events that omit the sender.
/// Older Codex formats explicitly include the sender thread as well.
pub(crate) fn spawn_event(value: &Value) -> Option<SpawnEvent<'_>> {
    if value["type"] != "event_msg" {
        return None;
    }
    let payload = &value["payload"];
    let item = &payload["item"];
    match payload["type"].as_str()? {
        "collab_agent_spawn_end" => Some(SpawnEvent::Child(payload["new_thread_id"].as_str())),
        "sub_agent_activity" if payload["kind"] == "started" => {
            Some(SpawnEvent::Child(payload["agent_thread_id"].as_str()))
        }
        "item_completed" if item["type"] == "SubAgentActivity" && item["kind"] == "started" => {
            Some(SpawnEvent::Child(item["agent_thread_id"].as_str()))
        }
        "item_completed"
            if item["type"] == "CollabAgentToolCall" && item["tool"] == "spawn_agent" =>
        {
            let child = match item["receiver_thread_ids"].as_array().map(Vec::as_slice) {
                Some([one]) if item["status"] == "completed" => one.as_str(),
                Some(ids) if ids.len() > 1 => return Some(SpawnEvent::Ambiguous),
                _ => None,
            };
            Some(SpawnEvent::Child(child))
        }
        _ => None,
    }
}

pub(crate) fn spawn_sender_matches(value: &Value, parent: &str) -> bool {
    let payload = &value["payload"];
    let item = &payload["item"];
    if payload["type"] == "collab_agent_spawn_end" {
        payload["sender_thread_id"] == parent
    } else if item["type"] == "CollabAgentToolCall" {
        item["sender_thread_id"] == parent
    } else {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn navigation_blocks_keep_order_and_ids_without_materializing_bodies() {
        let mixed = json!({"type":"assistant","message":{"content":[
            {"type":"thinking","thinking":"private reasoning"},
            {"type":"tool_use","id":"edit-id","name":"Edit","input":{
                "file_path":"private.rs","old_string":"private before","new_string":"private after"
            }},
            {"type":"future_block","value":"private future data"},
            {"type":"tool_result","tool_use_id":"edit-id","is_error":true,"content":"private error"}
        ]}});
        let links = link_blocks(&mixed);
        assert_eq!(
            links
                .iter()
                .map(|block| (block.kind, block.call_id.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("reasoning", None),
                ("tool_call", Some("edit-id")),
                ("source_block", None),
                ("tool_error", Some("edit-id"))
            ]
        );
        assert!(links
            .iter()
            .all(|block| block.text.is_empty() && block.edit.is_none()));
        assert!(present(&mixed).blocks[1].edit.is_some());

        let prompt = json!({"type":"user","message":{"content":"private plain-text prompt"}});
        let blocks = link_blocks(&prompt);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind, "text");
        assert!(blocks[0].text.is_empty());

        let spawn = json!({"type":"event_msg","payload":{
            "type":"sub_agent_activity","kind":"started","agent_thread_id":"child"
        }});
        assert_eq!(link_blocks(&spawn)[0].kind, "agent_spawn");
        assert!(
            link_blocks(&json!({"type":"future_event","payload":{"call_id":"edit-id"}})).is_empty()
        );
    }

    #[test]
    fn reasoning_summary_text_never_becomes_conversation_text() {
        for role in [serde_json::Value::Null, json!("assistant")] {
            let view = present(
                &json!({"type":"response_item","payload":{"type":"reasoning","role":role,"summary":[{"type":"text","text":"private reasoning"}]}}),
            );
            assert_eq!(view.blocks.len(), 1);
            assert_eq!(view.blocks[0].kind, "reasoning");
            assert_eq!(view.blocks[0].text, "private reasoning");
        }
    }
    #[test]
    fn interleaved_claude_blocks_preserve_order_identity_and_recorded_edit() {
        let view = present(
            &json!({"type":"assistant","timestamp":"2026-01-01T00:00:00Z","message":{"content":[{"type":"text","text":"Before"},{"type":"tool_use","id":"call-1","name":"Edit","input":{"file_path":"synthetic.rs","old_string":"old","new_string":"new"}},{"type":"text","text":"After"}]}}),
        );
        assert_eq!(view.role.as_deref(), Some("assistant"));
        assert_eq!(
            view.blocks.iter().map(|b| b.kind).collect::<Vec<_>>(),
            ["text", "tool_call", "text"]
        );
        assert_eq!(view.blocks[1].call_id.as_deref(), Some("call-1"));
        assert_eq!(view.blocks[1].edit.as_ref().unwrap().before, "old");
        let view = present(
            &json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"call-1","content":"failed","is_error":true}]}}),
        );
        assert_eq!(view.blocks[0].kind, "tool_error");
        assert_eq!(view.blocks[0].call_id.as_deref(), Some("call-1"));
    }
    #[test]
    fn codex_calls_outputs_and_unknown_records_remain_source_backed() {
        let call = present(
            &json!({"type":"response_item","payload":{"type":"function_call","name":"Read","call_id":"read-1","arguments":"{\"file\":\"synthetic.rs\"}"}}),
        );
        let output = present(
            &json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"read-1","output":"first\nsecond"}}),
        );
        assert_eq!(call.blocks[0].call_id, output.blocks[0].call_id);
        assert_eq!(output.blocks[0].text, "first\nsecond");
        let unknown = present(&json!({"type":"unknown","payload":{"text":"must not be invented"}}));
        assert!(unknown.blocks.is_empty());
        assert!(unknown.role.is_none());
    }
    #[test]
    fn antigravity_planner_response_renders_tool_calls() {
        let view = present(&json!({
            "step_index": 2,
            "type": "PLANNER_RESPONSE",
            "created_at": "2026-01-01T00:00:02Z",
            "content": "Checking files.",
            "tool_calls": [{"name": "list_dir"}]
        }));
        assert_eq!(view.role.as_deref(), Some("assistant"));
        assert!(view.blocks.iter().any(|b| b.kind == "text"));
        assert!(view
            .blocks
            .iter()
            .any(|b| b.kind == "tool_use" && b.name.as_deref() == Some("list_dir")));
    }
}
