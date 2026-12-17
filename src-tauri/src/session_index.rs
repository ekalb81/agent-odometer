use serde::Deserialize;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

#[derive(Deserialize)]
struct IndexEntry {
    id: String,
    thread_name: Option<String>,
}

/// Reads the Codex session index (`~/.codex/session_index.jsonl` by default) and
/// returns a map of session id → thread_name. Missing file returns an empty map;
/// malformed lines are logged and skipped.
pub fn read(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    const MAX_INDEX_BYTES: u64 = 32 * 1024 * 1024;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            tracing::warn!("could not read session index {:?}: {}", path, e);
            return out;
        }
    };
    let mut raw = String::new();
    if let Err(e) = file.take(MAX_INDEX_BYTES).read_to_string(&mut raw) {
        tracing::warn!("could not read session index {:?}: {}", path, e);
        return out;
    }
    for (i, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<IndexEntry>(line) {
            Ok(entry) => {
                if let Some(name) = entry.thread_name {
                    if !name.is_empty() {
                        out.insert(entry.id, name);
                    }
                }
            }
            Err(e) => {
                tracing::warn!("session index {:?} line {}: {}", path, i + 1, e);
            }
        }
    }
    out
}

/// Patches `thread_name` on every resident session summary whose provider ID
/// appears in `names`. Returns the durable storage keys that were actually
/// updated, so callers can both emit fine-grained `session-updated` events
/// and persist the corresponding full session's metadata overlay (issue
/// #139: the resident projection no longer carries full session content, so
/// callers must reload it — via `AppState::full_session` — to write the
/// overlay durably).
pub fn apply(
    sessions: &dashmap::DashMap<String, std::sync::Arc<crate::model::ResidentSession>>,
    names: &HashMap<String, String>,
) -> Vec<String> {
    if names.is_empty() {
        return Vec::new();
    }
    let codex = crate::provider::codex_provider_id();
    let mut updated = Vec::new();
    for mut entry in sessions.iter_mut() {
        if entry.value().summary.harness != codex {
            continue;
        }
        let Some(name) = names.get(&entry.value().summary.id) else {
            continue;
        };
        if entry.value().summary.thread_name.as_ref() != Some(name) {
            std::sync::Arc::make_mut(entry.value_mut())
                .summary
                .thread_name = Some(name.clone());
            updated.push(entry.key().clone());
        }
    }
    updated
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn reads_well_formed_entries() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session_index.jsonl");
        std::fs::write(
            &path,
            r#"{"id":"a","thread_name":"Alpha","updated_at":"2026-01-01T00:00:00Z"}
{"id":"b","thread_name":"Beta","updated_at":"2026-01-02T00:00:00Z"}
"#,
        )
        .unwrap();
        let map = read(&path);
        assert_eq!(map.len(), 2);
        assert_eq!(map["a"], "Alpha");
        assert_eq!(map["b"], "Beta");
    }

    #[test]
    fn missing_file_returns_empty_map() {
        let dir = tempdir().unwrap();
        let map = read(&dir.path().join("nope.jsonl"));
        assert!(map.is_empty());
    }

    #[test]
    fn skips_malformed_lines_and_empty_names() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session_index.jsonl");
        std::fs::write(
            &path,
            r#"{"id":"a","thread_name":"Alpha"}
not-json
{"id":"b"}
{"id":"c","thread_name":""}
{"id":"d","thread_name":"Delta"}
"#,
        )
        .unwrap();
        let map = read(&path);
        assert_eq!(map.len(), 2);
        assert_eq!(map["a"], "Alpha");
        assert_eq!(map["d"], "Delta");
    }
}
