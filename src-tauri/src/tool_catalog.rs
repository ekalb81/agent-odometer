use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const MAX_OFFERS: usize = 2_048;

/// Evidence about tool availability, limited to explicitly recorded metadata.
/// This is the union across a transcript, which is always partial for a session.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCatalog {
    pub sources: BTreeSet<CatalogSource>,
    pub offers: BTreeMap<String, ToolLoading>,
    pub limited: bool,
}

#[derive(Debug, Clone, Copy, Ord, PartialOrd, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    CodexDynamicTools,
    CodexAdditionalTools,
    CodexToolSearch,
    ClaudeInit,
    ClaudeRequestShape,
    ClaudeDeferredTools,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolLoading {
    Unknown,
    Eager,
    Deferred,
    Mixed,
}

impl ToolLoading {
    fn from_deferred(flag: Option<bool>) -> Self {
        match flag {
            Some(true) => Self::Deferred,
            Some(false) => Self::Eager,
            None => Self::Unknown,
        }
    }

    fn merge(self, next: Self) -> Self {
        match (self, next) {
            (Self::Unknown, next) => next,
            (previous, Self::Unknown) => previous,
            (previous, next) if previous == next => previous,
            _ => Self::Mixed,
        }
    }
}

pub(crate) fn safe_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

impl ToolCatalog {
    pub(crate) fn is_unreported(&self) -> bool {
        self.sources.is_empty()
    }

    fn offer(&mut self, name: &str, namespace: Option<&str>, deferred: Option<bool>) {
        if !safe_identifier(name) || namespace.is_some_and(|value| !safe_identifier(value)) {
            return;
        }
        // Slash is outside the accepted identifier alphabet, so a qualified
        // and an unqualified name cannot collide.
        let key = match namespace {
            Some(namespace) => format!("{namespace}/{name}"),
            None => name.to_owned(),
        };
        let loading = ToolLoading::from_deferred(deferred);
        if let Some(current) = self.offers.get_mut(&key) {
            *current = current.merge(loading);
        } else if self.offers.len() < MAX_OFFERS {
            self.offers.insert(key, loading);
        } else {
            self.limited = true;
        }
    }

    pub(crate) fn codex_dynamic_tools(&mut self, meta: &Value) {
        self.codex_definitions(meta.get("dynamic_tools"), CatalogSource::CodexDynamicTools);
    }

    pub(crate) fn codex_response(&mut self, kind: &str, payload: &Value) {
        let source = match kind {
            "additional_tools"
                if payload.get("role").and_then(Value::as_str) == Some("developer") =>
            {
                CatalogSource::CodexAdditionalTools
            }
            "tool_search_output"
                if payload.get("status").and_then(Value::as_str) == Some("completed") =>
            {
                CatalogSource::CodexToolSearch
            }
            _ => return,
        };
        self.codex_definitions(payload.get("tools"), source);
    }

    fn codex_definitions(&mut self, definitions: Option<&Value>, source: CatalogSource) {
        let Some(tools) = definitions.and_then(Value::as_array) else {
            return;
        };
        self.sources.insert(source);
        for tool in tools {
            if tool.get("type").and_then(Value::as_str) == Some("namespace") {
                let Some(namespace) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                for nested in tool
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    self.codex_offer(nested, Some(namespace), source);
                }
            } else {
                let namespace = match tool.get("namespace") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(namespace)) => Some(namespace.as_str()),
                    _ => continue,
                };
                self.codex_offer(tool, namespace, source);
            }
        }
    }

    fn codex_offer(&mut self, tool: &Value, namespace: Option<&str>, source: CatalogSource) {
        let Some(name) = tool.get("name").and_then(Value::as_str) else {
            return;
        };
        let deferred = if let Some(flag) = tool
            .get("defer_loading")
            .or_else(|| tool.get("deferLoading"))
        {
            flag.as_bool()
        } else if let Some(visible) = tool.get("exposeToContext") {
            visible.as_bool().map(|value| !value)
        } else {
            match source {
                // The dynamic-tool spec defaults to eager. Additional tools
                // are declarations added to context.
                CatalogSource::CodexDynamicTools | CatalogSource::CodexAdditionalTools => {
                    Some(false)
                }
                _ => None,
            }
        };
        self.offer(name, namespace, deferred);
    }

    pub(crate) fn claude_record(&mut self, kind: &str, root: &Value) {
        match kind {
            "system" if root.get("subtype").and_then(Value::as_str) == Some("init") => {
                self.claude_names(root.get("tools"), CatalogSource::ClaudeInit, None);
            }
            "api-request-shape" => {
                self.claude_definitions(
                    root.pointer("/shape/tools"),
                    CatalogSource::ClaudeRequestShape,
                    false,
                );
            }
            "attachment" => {
                let attachment = &root["attachment"];
                match attachment.get("type").and_then(Value::as_str) {
                    Some("deferred_tools_delta") => {
                        for field in ["addedNames", "readdedNames"] {
                            self.claude_names(
                                attachment.get(field),
                                CatalogSource::ClaudeDeferredTools,
                                Some(true),
                            );
                        }
                    }
                    Some("deferred_tools_record") => {
                        self.claude_definitions(
                            attachment.get("entries"),
                            CatalogSource::ClaudeDeferredTools,
                            true,
                        );
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn claude_names(
        &mut self,
        names: Option<&Value>,
        source: CatalogSource,
        deferred: Option<bool>,
    ) {
        let Some(names) = names.and_then(Value::as_array) else {
            return;
        };
        self.sources.insert(source);
        for name in names.iter().filter_map(Value::as_str) {
            self.offer(name, None, deferred);
        }
    }

    fn claude_definitions(&mut self, tools: Option<&Value>, source: CatalogSource, default: bool) {
        let Some(tools) = tools.and_then(Value::as_array) else {
            return;
        };
        self.sources.insert(source);
        for tool in tools {
            if let Some(name) = tool.get("name").and_then(Value::as_str) {
                let deferred = tool
                    .get("defer_loading")
                    .map_or(Some(default), Value::as_bool);
                self.offer(name, None, deferred);
            }
        }
    }
}
