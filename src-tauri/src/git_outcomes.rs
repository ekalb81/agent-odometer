use crate::correlation::ExternalEvent;
use crate::model::Session;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GitOutcomeKind {
    Kept,
    Reverted,
    Abandoned,
    Ambiguous,
    NotEvaluated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitOutcome {
    /// Durable, harness-namespaced session storage identity. The field name is
    /// retained for wire compatibility; it is not the provider-facing ID.
    pub session_id: String,
    pub repository_scope: Option<String>,
    pub kind: GitOutcomeKind,
    pub commit_ids: Vec<String>,
    pub evidence: String,
}

#[derive(Clone)]
struct CommitInfo {
    id: String,
    timestamp: DateTime<Utc>,
    reverts: Option<String>,
}

fn repository_scope(repo: &gix::Repository) -> PathBuf {
    repo.workdir()
        .unwrap_or_else(|| repo.git_dir())
        .to_path_buf()
}

/// The working tree root of the repository containing `path`, if any.
///
/// Three call sites previously each open-coded `gix::discover` followed by the
/// same workdir/git-dir fallback; they now share this one.
pub(crate) fn discover_repository_root(path: &Path) -> Option<PathBuf> {
    if crate::paths::is_unc_or_device_path(path) {
        return None;
    }
    gix::discover(path).ok().map(|repo| repository_scope(&repo))
}

/// Richer discovery result used by the project-identity dimension (#41),
/// alongside [`discover_repository_root`] rather than a second `gix::discover`
/// call site.
pub(crate) struct RepositoryIdentity {
    /// The shared repository root: for a linked worktree this resolves
    /// through its `commondir` file to the *main* worktree's repository, so
    /// every linked worktree of one repository collapses to the same
    /// project identity instead of fragmenting per checkout.
    pub common_root: PathBuf,
}

/// Resolves the repository containing `path`, if any, exposing the
/// worktree-shared `common_root` used for project-identity grouping.
pub(crate) fn discover_repository_identity(path: &Path) -> Option<RepositoryIdentity> {
    if crate::paths::is_unc_or_device_path(path) {
        return None;
    }
    let repo = gix::discover(path).ok()?;
    let common_dir = repo.common_dir();
    // A linked worktree's `commondir` file is conventionally a *relative*
    // path (e.g. `../..`) read straight off disk with no normalization: its
    // literal final component is `..`, not `.git`, even though it resolves
    // to the shared `.git` directory. Canonicalize before inspecting the
    // final component so that check (and every caller's comparison) sees the
    // real resolved path rather than the unresolved spelling; a moved or
    // deleted repository falls back to the unresolved path rather than
    // failing discovery outright.
    let common_dir = std::fs::canonicalize(common_dir).unwrap_or_else(|_| common_dir.to_path_buf());
    // The resolved common dir is the shared `.git` directory (or, for a bare
    // repository, the repository directory itself). Its parent names the
    // conventional repository root when it is literally named `.git`; a bare
    // repository has no such parent to prefer.
    let common_root = if common_dir.file_name().and_then(|name| name.to_str()) == Some(".git") {
        common_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(common_dir)
    } else {
        common_dir
    };
    Some(RepositoryIdentity { common_root })
}

fn load_commits(repo: &gix::Repository) -> anyhow::Result<Vec<CommitInfo>> {
    let head = repo.head_commit()?;
    let mut commits = Vec::new();
    let mut pending: Vec<gix::ObjectId> = vec![head.id];
    let mut seen: std::collections::HashSet<gix::ObjectId> = std::collections::HashSet::new();
    while let Some(id) = pending.pop() {
        if commits.len() >= 50_000 || !seen.insert(id) {
            continue;
        }
        let commit = repo.find_object(id)?.into_commit();
        let timestamp = DateTime::from_timestamp(commit.time()?.seconds, 0)
            .ok_or_else(|| anyhow::anyhow!("commit timestamp out of range"))?;
        let message = String::from_utf8_lossy(commit.message_raw_sloppy());
        let reverts = message.find("This reverts commit ").and_then(|index| {
            message[index + 20..]
                .split(|ch: char| !ch.is_ascii_hexdigit())
                .next()
                .filter(|value| value.len() >= 7)
                .map(str::to_owned)
        });
        pending.extend(commit.parent_ids().map(|parent| parent.detach()));
        commits.push(CommitInfo {
            id: id.to_hex().to_string(),
            timestamp,
            reverts,
        });
    }
    commits.sort_by_key(|commit| commit.timestamp);
    Ok(commits)
}

pub fn evaluate<S: Borrow<Session>>(
    sessions: &[S],
    post_window_hours: i64,
) -> (Vec<GitOutcome>, Vec<ExternalEvent>) {
    let mut repo_cache: HashMap<PathBuf, Result<Vec<CommitInfo>, String>> = HashMap::new();
    let mut outcomes = Vec::new();
    for session in sessions {
        let session = session.borrow();
        let session_id = session.effective_storage_id();
        let Some(cwd) = session.working_directory.as_deref() else {
            outcomes.push(GitOutcome {
                session_id,
                repository_scope: None,
                kind: GitOutcomeKind::NotEvaluated,
                commit_ids: Vec::new(),
                evidence: "session has no working directory".into(),
            });
            continue;
        };
        let cwd_path = Path::new(cwd);
        if crate::paths::is_unc_or_device_path(cwd_path) {
            outcomes.push(GitOutcome {
                session_id,
                repository_scope: None,
                kind: GitOutcomeKind::NotEvaluated,
                commit_ids: Vec::new(),
                evidence: "remote or device working directory is not evaluated".into(),
            });
            continue;
        }
        let repo = match gix::discover(cwd_path) {
            Ok(repo) => repo,
            Err(_) => {
                outcomes.push(GitOutcome {
                    session_id,
                    repository_scope: None,
                    kind: GitOutcomeKind::NotEvaluated,
                    commit_ids: Vec::new(),
                    evidence: "no containing local repository".into(),
                });
                continue;
            }
        };
        let scope_path = repository_scope(&repo);
        let scope = scope_path.to_string_lossy().into_owned();
        let commits = repo_cache
            .entry(scope_path)
            .or_insert_with(|| load_commits(&repo).map_err(|error| error.to_string()));
        let Ok(commits) = commits else {
            outcomes.push(GitOutcome {
                session_id,
                repository_scope: Some(scope),
                kind: GitOutcomeKind::NotEvaluated,
                commit_ids: Vec::new(),
                evidence: "local commit graph could not be read".into(),
            });
            continue;
        };
        let window_end = session.last_event_at + Duration::hours(post_window_hours.max(0));
        let start = commits.partition_point(|commit| commit.timestamp < session.started_at);
        let end = commits.partition_point(|commit| commit.timestamp <= window_end);
        let matched = &commits[start.min(end)..end];
        let reverted = matched.iter().any(|candidate| {
            commits.iter().rev().any(|later| {
                later.timestamp >= candidate.timestamp
                    && later
                        .reverts
                        .as_deref()
                        .is_some_and(|id| candidate.id.starts_with(id))
            })
        });
        let kind = if matched.is_empty() {
            GitOutcomeKind::Abandoned
        } else if reverted {
            GitOutcomeKind::Reverted
        } else {
            GitOutcomeKind::Kept
        };
        outcomes.push(GitOutcome {
            session_id,
            repository_scope: Some(scope),
            kind,
            commit_ids: matched.iter().map(|commit| commit.id.clone()).collect(),
            evidence: if matched.is_empty() {
                format!(
                    "no reachable HEAD commit within {}h",
                    post_window_hours.max(0)
                )
            } else {
                format!(
                    "{} reachable HEAD commit(s) in the activity window",
                    matched.len()
                )
            },
        });
    }

    let mut commit_sessions: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, outcome) in outcomes.iter().enumerate() {
        for id in &outcome.commit_ids {
            commit_sessions.entry(id.clone()).or_default().push(index);
        }
    }
    for indices in commit_sessions.values().filter(|indices| indices.len() > 1) {
        for index in indices {
            outcomes[*index].kind = GitOutcomeKind::Ambiguous;
            outcomes[*index].evidence = "commit overlaps multiple session windows".into();
        }
    }

    let mut events = Vec::new();
    for outcome in &outcomes {
        if matches!(outcome.kind, GitOutcomeKind::NotEvaluated) {
            continue;
        }
        let timestamp = outcome
            .commit_ids
            .first()
            .and_then(|id| {
                repo_cache
                    .values()
                    .filter_map(|commits| commits.as_ref().ok())
                    .find_map(|commits| {
                        commits
                            .iter()
                            .find(|commit| &commit.id == id)
                            .map(|commit| commit.timestamp)
                    })
            })
            .or_else(|| {
                sessions
                    .iter()
                    .map(Borrow::borrow)
                    .find(|session| session.effective_storage_id() == outcome.session_id)
                    .map(|session| session.last_event_at)
            })
            .unwrap_or_else(Utc::now);
        let mut metadata = BTreeMap::new();
        metadata.insert("session_id".into(), outcome.session_id.clone());
        metadata.insert(
            "outcome".into(),
            format!("{:?}", outcome.kind).to_ascii_lowercase(),
        );
        metadata.insert("commit_count".into(), outcome.commit_ids.len().to_string());
        events.push(ExternalEvent {
            id: format!(
                "git:{}:{}",
                outcome.session_id,
                timestamp.timestamp_millis()
            ),
            timestamp,
            scope: outcome.repository_scope.clone(),
            source: "git".into(),
            kind: "session_outcome".into(),
            metadata,
        });
    }
    (outcomes, events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{TokenTotals, ToolMetrics};
    use crate::provider::{claude_code_provider_id, codex_provider_id};
    use std::process::Command;

    fn session(id: &str, cwd: Option<&Path>, started_at: &str, last_event_at: &str) -> Session {
        Session {
            id: id.into(),
            storage_id: format!("codex:thread:{id}"),
            harness: codex_provider_id(),
            thread_name: None,
            forked_from_id: None,
            parent_thread_id: None,
            agent_path: None,
            agent_nickname: None,
            file_path: String::new(),
            gemini_source: None,
            source_availability: Default::default(),
            lifecycle: crate::model::SessionLifecycle::Present,
            archived: false,
            started_at: started_at.parse().unwrap(),
            last_event_at: last_event_at.parse().unwrap(),
            working_directory: cwd.map(|path| path.to_string_lossy().into_owned()),
            originator: None,
            source: None,
            subagent_id_is_path_fallback: false,
            history_mode: None,
            memory_mode: None,
            cli_version: None,
            model_provider: None,
            model: None,
            service_tier: None,
            plan_type: None,
            credits_unlimited: None,
            credits_balance: None,
            context_window: None,
            latest_context_tokens: None,
            total_turns: 0,
            first_user_message: None,
            tokens_total: TokenTotals::default(),
            tokens_by_model: HashMap::new(),
            claude_worktree_history: None,
            legacy_token_deltas: Default::default(),
            codex_usage_lineage: None,
            tokens_history: Vec::new(),
            rate_limits_history: Vec::new(),
            turns: Vec::new(),
            tool_catalog: Default::default(),
            tool_observations: Vec::new(),
            tool_metrics: ToolMetrics::default(),
            tool_metrics_by_model: BTreeMap::new(),
            category_totals: BTreeMap::new(),
            optimization_findings: Vec::new(),
            project_key: None,
            project_label: None,
            project_provenance: None,
        }
    }

    /// Path to a permanently empty config file, used to blank out
    /// `GIT_CONFIG_GLOBAL` for every git invocation these tests make.
    ///
    /// These tests must not inherit the host's git configuration. A
    /// developer's global `~/.gitconfig` can set `commit.gpgsign = true`
    /// (this repo's own maintainer signs commits via a 1Password SSH
    /// agent), and a non-interactive signer refuses to sign, so `git
    /// commit` fails — even though the test has nothing to do with
    /// signing. The same leak path applies to `core.hooksPath`,
    /// `commit.template`, `gpg.format`, and any other global setting.
    ///
    /// Rather than chase each interfering key individually, every `git()`
    /// call below points `GIT_CONFIG_GLOBAL` at this empty file and sets
    /// `GIT_CONFIG_NOSYSTEM=1`, so the only configuration a test repo ever
    /// sees is what these helpers write into its own `.git/config`. The
    /// explicit `commit.gpgsign`/`tag.gpgsign` overrides in `repository()`
    /// are kept too, as defense in depth in case a future helper runs git
    /// against a repo without going through this `git()` function.
    fn empty_global_config() -> &'static Path {
        static PATH: std::sync::OnceLock<tempfile::TempPath> = std::sync::OnceLock::new();
        let path: &'static tempfile::TempPath = PATH.get_or_init(|| {
            let file = tempfile::NamedTempFile::new().unwrap();
            file.into_temp_path()
        });
        path.as_ref()
    }

    fn git(repo: &Path, args: &[&str], timestamp: Option<&str>) -> String {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", empty_global_config())
            .env("GIT_CONFIG_NOSYSTEM", "1");
        if let Some(timestamp) = timestamp {
            command
                .env("GIT_AUTHOR_DATE", timestamp)
                .env("GIT_COMMITTER_DATE", timestamp);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    fn commit(repo: &Path, content: &str, message_args: &[&str], timestamp: &str) -> String {
        std::fs::write(repo.join("fixture.txt"), content).unwrap();
        git(repo, &["add", "fixture.txt"], None);
        let mut args = vec!["commit", "--quiet"];
        args.extend_from_slice(message_args);
        git(repo, &args, Some(timestamp));
        git(repo, &["rev-parse", "HEAD"], None)
    }

    fn repository() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "--quiet"], None);
        git(
            directory.path(),
            &["config", "user.name", "Synthetic Test"],
            None,
        );
        git(
            directory.path(),
            &["config", "user.email", "synthetic@example.invalid"],
            None,
        );
        // Belt-and-suspenders: even with the global/system config blanked
        // out above, pin signing off explicitly so this repo's behavior
        // does not depend on git's compiled-in defaults either.
        git(
            directory.path(),
            &["config", "commit.gpgsign", "false"],
            None,
        );
        git(directory.path(), &["config", "tag.gpgsign", "false"], None);
        directory
    }

    #[test]
    fn outcome_names_are_stable_snake_case() {
        assert_eq!(
            serde_json::to_string(&GitOutcomeKind::NotEvaluated).unwrap(),
            "\"not_evaluated\""
        );
        assert_eq!(
            serde_json::to_string(&GitOutcomeKind::Ambiguous).unwrap(),
            "\"ambiguous\""
        );
    }

    #[test]
    fn missing_and_non_repository_working_directories_are_not_evaluated() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = vec![
            session(
                "missing",
                None,
                "2026-01-01T00:00:00Z",
                "2026-01-01T01:00:00Z",
            ),
            session(
                "not-repo",
                Some(directory.path()),
                "2026-01-01T00:00:00Z",
                "2026-01-01T01:00:00Z",
            ),
        ];

        let (outcomes, events) = evaluate(&sessions, 24);
        assert!(outcomes
            .iter()
            .all(|outcome| outcome.kind == GitOutcomeKind::NotEvaluated));
        assert_eq!(outcomes[0].evidence, "session has no working directory");
        assert_eq!(outcomes[1].evidence, "no containing local repository");
        assert!(events.is_empty());
    }

    #[test]
    fn classifies_kept_reverted_abandoned_and_ambiguous_sessions() {
        let directory = repository();
        let first = commit(
            directory.path(),
            "first",
            &["-m", "First"],
            "2026-01-02T00:00:00Z",
        );
        let second = commit(
            directory.path(),
            "second",
            &["-m", "Second"],
            "2026-01-03T00:00:00Z",
        );
        let revert_body = format!("This reverts commit {first}.");
        commit(
            directory.path(),
            "reverted",
            &["-m", "Revert first", "-m", &revert_body],
            "2026-01-04T00:00:00Z",
        );

        let sessions = vec![
            session(
                "reverted",
                Some(directory.path()),
                "2026-01-01T23:59:00Z",
                "2026-01-02T00:00:00Z",
            ),
            session(
                "kept",
                Some(directory.path()),
                "2026-01-02T23:59:00Z",
                "2026-01-03T00:00:00Z",
            ),
            session(
                "abandoned",
                Some(directory.path()),
                "2026-01-05T00:00:00Z",
                "2026-01-05T01:00:00Z",
            ),
        ];
        let (outcomes, events) = evaluate(&sessions, 1);
        assert_eq!(outcomes[0].kind, GitOutcomeKind::Reverted);
        assert_eq!(outcomes[1].kind, GitOutcomeKind::Kept);
        assert_eq!(outcomes[1].commit_ids, vec![second.clone()]);
        assert_eq!(outcomes[2].kind, GitOutcomeKind::Abandoned);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].source, "git");
        assert_eq!(events[0].metadata["outcome"], "reverted");

        let overlapping = vec![
            session(
                "overlap-a",
                Some(directory.path()),
                "2026-01-02T23:59:00Z",
                "2026-01-03T00:00:00Z",
            ),
            session(
                "overlap-b",
                Some(directory.path()),
                "2026-01-02T23:58:00Z",
                "2026-01-03T00:00:00Z",
            ),
        ];
        let (outcomes, events) = evaluate(&overlapping, 1);
        assert!(outcomes
            .iter()
            .all(|outcome| outcome.kind == GitOutcomeKind::Ambiguous));
        assert!(outcomes
            .iter()
            .all(|outcome| outcome.evidence == "commit overlaps multiple session windows"));
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn discovers_nested_directories_and_includes_clock_boundaries() {
        let directory = repository();
        let first = commit(
            directory.path(),
            "first",
            &["-m", "At session start"],
            "2026-02-01T00:00:00Z",
        );
        let last = commit(
            directory.path(),
            "last",
            &["-m", "At post-window end"],
            "2026-02-01T02:00:00Z",
        );
        let nested = directory.path().join("packages/app/src");
        std::fs::create_dir_all(&nested).unwrap();
        let sessions = [session(
            "bounded",
            Some(&nested),
            "2026-02-01T00:00:00Z",
            "2026-02-01T01:00:00Z",
        )];

        let (outcomes, _) = evaluate(&sessions, 1);
        assert_eq!(outcomes[0].kind, GitOutcomeKind::Kept);
        assert_eq!(outcomes[0].commit_ids, vec![first, last]);
        assert_eq!(
            Path::new(outcomes[0].repository_scope.as_deref().unwrap()),
            directory.path()
        );
    }

    #[test]
    fn colliding_provider_ids_keep_distinct_outcomes_and_events() {
        let directory = repository();
        commit(
            directory.path(),
            "base",
            &["-m", "Base"],
            "2026-04-01T00:00:00Z",
        );
        let codex = session(
            "shared",
            Some(directory.path()),
            "2026-04-02T00:00:00Z",
            "2026-04-02T01:00:00Z",
        );
        let mut claude = session(
            "shared",
            Some(directory.path()),
            "2026-04-03T00:00:00Z",
            "2026-04-03T02:00:00Z",
        );
        claude.harness = claude_code_provider_id();
        claude.storage_id = "claude_code:session:shared".into();

        let (outcomes, events) = evaluate(&[codex, claude], 0);

        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].session_id, "codex:thread:shared");
        assert_eq!(outcomes[1].session_id, "claude_code:session:shared");
        assert!(outcomes
            .iter()
            .all(|outcome| outcome.kind == GitOutcomeKind::Abandoned));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].metadata["session_id"], outcomes[0].session_id);
        assert_eq!(events[1].metadata["session_id"], outcomes[1].session_id);
        assert_ne!(events[0].id, events[1].id);
        assert_eq!(
            events[0].timestamp.to_rfc3339(),
            "2026-04-02T01:00:00+00:00"
        );
        assert_eq!(
            events[1].timestamp.to_rfc3339(),
            "2026-04-03T02:00:00+00:00"
        );
    }

    #[test]
    fn handles_detached_head_amends_and_linked_worktrees() {
        let directory = repository();
        let branch = git(directory.path(), &["branch", "--show-current"], None);
        commit(
            directory.path(),
            "base",
            &["-m", "Base"],
            "2026-03-01T00:00:00Z",
        );
        git(directory.path(), &["checkout", "--quiet", "--detach"], None);
        let old = commit(
            directory.path(),
            "detached",
            &["-m", "Detached"],
            "2026-03-02T00:00:00Z",
        );
        std::fs::write(directory.path().join("fixture.txt"), "amended").unwrap();
        git(directory.path(), &["add", "fixture.txt"], None);
        git(
            directory.path(),
            &["commit", "--quiet", "--amend", "-m", "Amended detached"],
            Some("2026-03-02T01:00:00Z"),
        );
        let amended = git(directory.path(), &["rev-parse", "HEAD"], None);
        assert_ne!(old, amended);

        let detached = [session(
            "detached",
            Some(directory.path()),
            "2026-03-02T00:30:00Z",
            "2026-03-02T01:00:00Z",
        )];
        let (outcomes, _) = evaluate(&detached, 0);
        assert_eq!(outcomes[0].kind, GitOutcomeKind::Kept);
        assert_eq!(outcomes[0].commit_ids, vec![amended]);

        let linked_parent = tempfile::tempdir().unwrap();
        let linked = linked_parent.path().join("linked-worktree");
        git(
            directory.path(),
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "synthetic-worktree",
                linked.to_str().unwrap(),
                &branch,
            ],
            None,
        );
        let linked_commit = commit(
            &linked,
            "linked",
            &["-m", "Linked worktree"],
            "2026-03-03T00:00:00Z",
        );
        let linked_nested = linked.join("crates/example");
        std::fs::create_dir_all(&linked_nested).unwrap();
        let linked_session = [session(
            "linked",
            Some(&linked_nested),
            "2026-03-02T23:59:00Z",
            "2026-03-03T00:00:00Z",
        )];
        let (outcomes, _) = evaluate(&linked_session, 0);
        assert_eq!(outcomes[0].kind, GitOutcomeKind::Kept);
        assert_eq!(outcomes[0].commit_ids, vec![linked_commit]);
        assert_eq!(
            Path::new(outcomes[0].repository_scope.as_deref().unwrap()),
            linked.as_path()
        );
    }
}
