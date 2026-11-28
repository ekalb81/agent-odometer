//! Ephemeral project report over verified original transcript records.
use crate::{
    commands::ProjectBudgetScope,
    model::SessionSummary,
    store::{AppState, HistoryReadinessKind},
    transcript::{
        self, TranscriptAvailability, TranscriptCursor, TranscriptPage, TranscriptRequest,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::{atomic::Ordering, Mutex},
    time::{Duration, Instant},
};

const MAX_SESSIONS: usize = 512;
const MAX_PAGES: usize = 4096;
const MAX_SESSION_PAGES: usize = 96;
const MAX_SOURCE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_GROUPS: usize = 32_768;
const MAX_GROUP_TEXT_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESULTS: usize = 30;
const SCAN_DURATION: Duration = Duration::from_secs(10);
static REPORT_RUNNING: Mutex<()> = Mutex::new(());

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepeatedPromptsRequest {
    pub project_key: String,
    pub provider: Option<String>,
}

#[derive(Serialize)]
pub struct RepeatedPrompt {
    pub text: String,
    pub occurrences: usize,
    pub sessions: usize,
    pub session_id: String,
    pub record_id: String,
}

#[derive(Default, Serialize)]
pub struct PromptCoverage {
    pub project_sessions: usize,
    pub complete_sessions: usize,
    pub partial_sessions: usize,
    pub unavailable_sessions: usize,
    pub unscanned_sessions: usize,
    pub scope_complete: bool,
    pub limit_reached: bool,
}

#[derive(Serialize)]
pub struct RepeatedPromptsReport {
    pub groups: Vec<RepeatedPrompt>,
    pub repeated_groups: usize,
    pub coverage: PromptCoverage,
}

pub fn report(
    state: &AppState,
    request: RepeatedPromptsRequest,
) -> Result<RepeatedPromptsReport, String> {
    let _exclusive = REPORT_RUNNING
        .try_lock()
        .map_err(|_| "A repeated-prompt report is already running. Try again shortly.")?;
    if request.project_key.is_empty() || request.project_key.len() > 4096 {
        return Err("Choose a project before scanning prompts.".into());
    }
    if state.history_readiness() == HistoryReadinessKind::Pending {
        return Err("Session history is still preparing. Try again shortly.".into());
    }
    let scan_generation = state.current_scan_generation();
    let scan_complete = state.scanned.load(Ordering::Acquire);
    let summaries = state.session_summaries()?;
    let scope = project_scope(state)?;
    let mut sessions: Vec<_> = summaries
        .iter()
        .filter(|session| {
            session.parent_thread_id.is_none()
                && request
                    .provider
                    .as_ref()
                    .is_none_or(|id| session.harness.as_str() == id)
                && scope.includes(session, &request.project_key)
        })
        .collect();
    sessions.sort_unstable_by(|a, b| {
        b.last_event_at
            .cmp(&a.last_event_at)
            .then_with(|| a.storage_id.cmp(&b.storage_id))
    });
    let mut result = scan(sessions, |request| {
        transcript::read_for_session(state, request)
    });
    if scope != project_scope(state)? {
        return Err("Project assignments changed during the scan. Run it again.".into());
    }
    result.coverage.scope_complete = scan_complete
        && scan_generation == state.current_scan_generation()
        && state.scanned.load(Ordering::Acquire)
        && state
            .history_ready()
            .is_some_and(|history| history.has_complete_coverage().unwrap_or(false))
        && state.history_failure.lock().unwrap().is_none();
    Ok(result)
}

fn project_scope(state: &AppState) -> Result<ProjectBudgetScope, String> {
    let mut scope = ProjectBudgetScope {
        projects: HashMap::new(),
        sessions: HashMap::new(),
    };
    if let Some(history) = state.history_ready() {
        let unavailable = |_| "Project assignments are unavailable.".to_owned();
        scope.sessions = history
            .list_session_project_overrides()
            .map_err(unavailable)?;
        scope.projects = history
            .list_project_overrides()
            .map_err(unavailable)?
            .into_iter()
            .map(|row| (row.project_key.clone(), row))
            .collect();
    }
    Ok(scope)
}

struct Group {
    example: RepeatedPrompt,
    last_session: usize,
}

fn scan(
    sessions: Vec<&SessionSummary>,
    mut read: impl FnMut(TranscriptRequest) -> TranscriptPage,
) -> RepeatedPromptsReport {
    let mut coverage = PromptCoverage {
        project_sessions: sessions.len(),
        ..Default::default()
    };
    let mut groups = HashMap::<String, Group>::new();
    let mut text_bytes = 0;
    let mut source_bytes = 0;
    let mut pages = 0;
    let deadline = Instant::now() + SCAN_DURATION;
    for (ordinal, session) in sessions.into_iter().enumerate() {
        if ordinal >= MAX_SESSIONS
            || source_bytes >= MAX_SOURCE_BYTES
            || pages >= MAX_PAGES
            || groups.len() >= MAX_GROUPS
            || text_bytes >= MAX_GROUP_TEXT_BYTES
            || Instant::now() >= deadline
        {
            coverage.limit_reached = true;
            break;
        }
        let mut seen_ids = HashSet::new();
        let mut cursor: Option<TranscriptCursor> = None;
        let mut available = false;
        let mut partial = false;
        let mut complete = false;
        'source: for session_page in 1..=MAX_SESSION_PAGES {
            pages += 1;
            let offset = cursor.as_ref().map_or(0, |position| position.offset);
            let page = read(TranscriptRequest {
                session_id: session.storage_id.clone(),
                cursor,
                max_records: Some(100),
                max_bytes: Some(256 * 1024),
                ..Default::default()
            });
            if !matches!(
                page.availability,
                TranscriptAvailability::Available | TranscriptAvailability::Partial
            ) {
                break 'source;
            }
            available = true;
            partial |= page.availability == TranscriptAvailability::Partial
                || !page.issues.is_empty()
                || page.records.iter().any(|record| record.issue.is_some());
            let end = page.next_cursor.as_ref().map_or_else(
                || {
                    page.records
                        .last()
                        .map_or(offset, |record| record.byte_offset + record.byte_length)
                },
                |position| position.offset,
            );
            source_bytes += end.saturating_sub(offset);

            for record in page.records {
                let Some(text) = prompt_text(session.harness.as_str(), &record, &mut seen_ids)
                else {
                    continue;
                };
                let key = normalized(&text);
                if key.is_empty() {
                    continue;
                }
                if let Some(group) = groups.get_mut(&key) {
                    group.example.occurrences += 1;
                    if group.last_session != ordinal {
                        group.last_session = ordinal;
                        group.example.sessions += 1;
                    }
                } else {
                    text_bytes += key.len() + text.len();
                    if text_bytes >= MAX_GROUP_TEXT_BYTES || groups.len() >= MAX_GROUPS {
                        coverage.limit_reached = true;
                        break 'source;
                    }
                    groups.insert(
                        key,
                        Group {
                            example: RepeatedPrompt {
                                text,
                                occurrences: 1,
                                sessions: 1,
                                session_id: session.storage_id.clone(),
                                record_id: record.id,
                            },
                            last_session: ordinal,
                        },
                    );
                }
            }
            let Some(next) = page.next_cursor else {
                complete = page.source_complete && !partial;
                break 'source;
            };
            if next.offset <= offset
                || session_page == MAX_SESSION_PAGES
                || source_bytes >= MAX_SOURCE_BYTES
                || pages >= MAX_PAGES
                || Instant::now() >= deadline
            {
                coverage.limit_reached = true;
                break 'source;
            }
            cursor = Some(next);
        }
        if complete {
            coverage.complete_sessions += 1;
        } else if available {
            coverage.partial_sessions += 1;
        } else {
            coverage.unavailable_sessions += 1;
        }
    }
    coverage.unscanned_sessions = coverage.project_sessions
        - coverage.complete_sessions
        - coverage.partial_sessions
        - coverage.unavailable_sessions;
    let mut groups: Vec<_> = groups
        .into_iter()
        .filter(|(_, group)| group.example.occurrences > 1)
        .collect();
    groups.sort_unstable_by(|(a_key, a), (b_key, b)| {
        b.example
            .occurrences
            .cmp(&a.example.occurrences)
            .then_with(|| b.example.sessions.cmp(&a.example.sessions))
            .then_with(|| a_key.cmp(b_key))
    });
    RepeatedPromptsReport {
        repeated_groups: groups.len(),
        groups: groups
            .into_iter()
            .take(MAX_RESULTS)
            .map(|(_, group)| group.example)
            .collect(),
        coverage,
    }
}

fn normalized(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned()
}

fn prompt_text(
    provider: &str,
    record: &transcript::TranscriptRecord,
    seen_ids: &mut HashSet<String>,
) -> Option<String> {
    let kind = record.kind.as_deref()?;
    if !matches!(
        (provider, kind),
        ("codex", "event_msg") | ("claude_code" | "gemini_cli", "user")
    ) {
        return None;
    }
    let value: Value = serde_json::from_str(record.raw_json.as_deref()?).ok()?;
    let (text, id) = match provider {
        "codex" => {
            let payload = value.get("payload")?;
            if payload.get("type")?.as_str()? != "user_message" {
                return None;
            }
            (payload.get("message")?.as_str()?.to_owned(), None)
        }
        "claude_code" => (
            crate::claude_parser::extract_user_prompt(&value, false)?,
            value.get("uuid").and_then(Value::as_str),
        ),
        "gemini_cli" => (
            crate::gemini_parser::user_message_text(&value)?,
            value.get("id").and_then(Value::as_str),
        ),
        _ => return None,
    };
    if id.is_some_and(|id| !seen_ids.insert(id.to_owned())) {
        return None;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn session(id: &str, provider: &str) -> SessionSummary {
        let mut source = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            source,
            "{}",
            json!({"type":"session_meta","payload":{"id":id,"timestamp":"2026-01-01T00:00:00Z"}})
        )
        .unwrap();
        let mut session = crate::parser::parse_file(source.path(), false)
            .unwrap()
            .unwrap();
        session.harness = crate::provider::ProviderId::new(provider).unwrap();
        session.storage_id = format!("{provider}:thread:{id}");
        session.first_user_message = Some("This retained preview is never evidence.".into());
        SessionSummary::of(&session)
    }

    fn record(id: &str, raw: Value) -> transcript::TranscriptRecord {
        transcript::TranscriptRecord {
            id: id.into(),
            byte_offset: 0,
            byte_length: 100,
            raw_json: Some(raw.to_string()),
            kind: raw.get("type").and_then(Value::as_str).map(str::to_owned),
            message_id: None,
            issue: None,
            presentation: None,
            context_evidence: None,
        }
    }

    fn codex(id: &str, text: &str) -> transcript::TranscriptRecord {
        record(
            id,
            json!({"type":"event_msg","payload":{"type":"user_message","message":text}}),
        )
    }

    fn page(
        availability: TranscriptAvailability,
        records: Vec<transcript::TranscriptRecord>,
    ) -> TranscriptPage {
        TranscriptPage {
            provider: None,
            source: None,
            availability,
            issues: vec![],
            records,
            next_cursor: None,
            source_complete: availability == TranscriptAvailability::Available,
        }
    }

    #[test]
    fn project_report_honors_merges_and_provider_scope_without_counting_retained_text() {
        use crate::{history_store::HistoryStore, model::ResidentSession};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let history = Arc::new(HistoryStore::open(&temp.path().join("history.sqlite")).unwrap());
        history.merge_project("repo:old", "repo:current").unwrap();
        let state = AppState::new();
        state.set_history_ready(Some(history));
        state.scanned.store(true, Ordering::Release);

        for (id, provider, project, parent) in [
            ("live", "codex", "repo:current", None),
            ("merged", "codex", "repo:old", None),
            ("other-provider", "claude_code", "repo:current", None),
            ("subagent", "codex", "repo:old", Some("live")),
            ("other-project", "codex", "repo:unrelated", None),
        ] {
            let mut summary = session(id, provider);
            summary.project_key = Some(project.into());
            summary.parent_thread_id = parent.map(str::to_owned);
            state.sessions.insert(
                summary.storage_id.clone(),
                Arc::new(ResidentSession {
                    summary,
                    newest_rate_limit_point: None,
                    rate_limits_history_len: 0,
                }),
            );
        }

        let result = report(
            &state,
            RepeatedPromptsRequest {
                project_key: "repo:current".into(),
                provider: Some("codex".into()),
            },
        )
        .unwrap();
        assert!(
            result.groups.is_empty(),
            "retained previews are not exact prompt evidence"
        );
        assert_eq!(result.coverage.project_sessions, 2);
        assert_eq!(result.coverage.unavailable_sessions, 2);
        assert_eq!(result.coverage.unscanned_sessions, 0);
        assert!(!result.coverage.limit_reached);
    }

    #[test]
    fn counts_exact_complete_text_and_distinct_sessions_only() {
        let codex_session = session("first", "codex");
        let claude = session("second", "claude_code");
        let gemini = session("third", "gemini_cli");
        let retained = session("missing", "codex");
        let prefix = "x".repeat(700);
        let original = "  Review 🧪\r\nnext  line  ";
        let result = scan(
            vec![&codex_session, &claude, &gemini, &retained],
            |request| {
                if request.session_id == codex_session.storage_id {
                    page(
                        TranscriptAvailability::Available,
                        vec![
                            codex("original", original),
                            codex("same-session", "Review 🧪\nnext  line"),
                            codex("other-case", "review 🧪\nnext  line"),
                            codex("other-space", "Review 🧪\nnext line"),
                            codex("long-first", &format!("{prefix} alpha")),
                            codex("long-second", &format!("{prefix} beta")),
                            record(
                                "echo",
                                json!({"type":"response_item","payload":{"role":"user","content":original}}),
                            ),
                        ],
                    )
                } else if request.session_id == claude.storage_id {
                    let user = json!({"type":"user","uuid":"human","message":{"content":[
                        {"type":"text","text":"Review 🧪"},{"type":"text","text":"next  line"}
                    ]}});
                    page(
                        TranscriptAvailability::Partial,
                        vec![
                            record("human", user.clone()),
                            record("duplicate", user),
                            record(
                                "tool",
                                json!({"type":"user","message":{"content":[
                                    {"type":"text","text":original},{"type":"tool_result","content":"tool"}
                                ]}}),
                            ),
                            record(
                                "sidechain",
                                json!({"type":"user","isSidechain":true,"message":{"content":original}}),
                            ),
                            record(
                                "meta",
                                json!({"type":"user","isMeta":true,"message":{"content":original}}),
                            ),
                        ],
                    )
                } else if request.session_id == gemini.storage_id {
                    page(
                        TranscriptAvailability::Available,
                        vec![record(
                            "gemini",
                            json!({"type":"user","id":"gem","content":[{"text":"Review 🧪\nnext  line"}]}),
                        )],
                    )
                } else {
                    page(TranscriptAvailability::Missing, vec![])
                }
            },
        );
        assert_eq!(result.groups.len(), 1);
        let group = &result.groups[0];
        assert_eq!(group.text, original);
        assert_eq!(group.occurrences, 4);
        assert_eq!(group.sessions, 3);
        assert_eq!(group.session_id, codex_session.storage_id);
        assert_eq!(group.record_id, "original");
        assert_eq!(result.coverage.complete_sessions, 2);
        assert_eq!(result.coverage.partial_sessions, 1);
        assert_eq!(result.coverage.unavailable_sessions, 1);
        assert_eq!(result.coverage.unscanned_sessions, 0);
        assert!(!result.coverage.limit_reached);
    }

    #[test]
    fn later_complete_page_cannot_hide_an_earlier_omitted_record() {
        let session = session("omitted", "codex");
        let result = scan(vec![&session], |request| {
            if request.cursor.is_some() {
                return page(
                    TranscriptAvailability::Available,
                    vec![codex("second", "again")],
                );
            }
            let mut limited = page(
                TranscriptAvailability::Partial,
                vec![codex("first", "again")],
            );
            limited.issues.push("invalid_json".into());
            limited.next_cursor = Some(TranscriptCursor {
                session_id: request.session_id,
                source_id: "source".into(),
                generation: "synthetic".into(),
                offset: 100,
                record_start: 100,
                partial: true,
            });
            limited
        });
        assert_eq!(result.groups[0].occurrences, 2);
        assert_eq!(result.coverage.complete_sessions, 0);
        assert_eq!(result.coverage.partial_sessions, 1);
        assert!(!result.coverage.limit_reached);
    }

    #[test]
    fn bounds_paging_per_session_without_losing_later_sessions() {
        let busy = session("busy", "codex");
        let small = session("small", "codex");
        let mut reads = 0;
        let result = scan(vec![&busy, &small], |request| {
            if request.session_id == busy.storage_id {
                reads += 1;
                let mut page = page(TranscriptAvailability::Available, vec![]);
                page.source_complete = false;
                page.next_cursor = Some(TranscriptCursor {
                    session_id: request.session_id,
                    source_id: "busy".into(),
                    generation: "synthetic".into(),
                    offset: reads as u64,
                    record_start: reads as u64,
                    partial: false,
                });
                page
            } else {
                page(TranscriptAvailability::Available, vec![])
            }
        });
        assert_eq!(reads, MAX_SESSION_PAGES);
        assert!(result.coverage.limit_reached);
        assert_eq!(result.coverage.partial_sessions, 1);
        assert_eq!(result.coverage.complete_sessions, 1);
        assert_eq!(result.coverage.unscanned_sessions, 0);
    }
}
