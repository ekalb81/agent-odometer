use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::fs::{self, DirEntry, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
const MAX_DISCOVERY_DEPTH: usize = 32;

/// A single picker/search at a time. Cancellation uses the progress channel's
/// ID so a delayed request cannot stop a different search.
#[derive(Default)]
pub(crate) struct BackupSearch {
    active: Mutex<Option<u32>>,
    cancelled: AtomicBool,
}

#[cfg(test)]
pub(crate) struct ActiveBackupSearch<'a>(&'a BackupSearch);

pub(crate) struct OwnedBackupSearch(Arc<BackupSearch>);

impl BackupSearch {
    #[cfg(test)]
    pub(crate) fn start(&self, id: u32) -> Result<ActiveBackupSearch<'_>> {
        self.reserve(id)?;
        Ok(ActiveBackupSearch(self))
    }

    pub(crate) fn start_owned(self: Arc<Self>, id: u32) -> Result<OwnedBackupSearch> {
        self.reserve(id)?;
        Ok(OwnedBackupSearch(self))
    }

    fn reserve(&self, id: u32) -> Result<()> {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ensure!(active.is_none(), "A backup search is already open.");
        self.cancelled.store(false, Ordering::Release);
        *active = Some(id);
        Ok(())
    }

    pub(crate) fn cancel(&self, id: u32) {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *active == Some(id) {
            self.cancelled.store(true, Ordering::Release);
        }
    }

    fn release(&self) {
        *self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

#[cfg(test)]
impl ActiveBackupSearch<'_> {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }
}

#[cfg(test)]
impl Drop for ActiveBackupSearch<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl OwnedBackupSearch {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }
}

impl Drop for OwnedBackupSearch {
    fn drop(&mut self) {
        self.0.release();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum BackupRootKind {
    CodexSessions,
    CodexArchive,
    ClaudeCode,
    GeminiCli,
    Antigravity,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct BackupRoot {
    kind: BackupRootKind,
    path: PathBuf,
}

#[derive(Debug, Default, Serialize)]
pub struct BackupDiscovery {
    roots: Vec<BackupRoot>,
    incomplete: bool,
    cancelled: bool,
}

impl BackupDiscovery {
    pub(crate) fn cancelled_empty() -> Self {
        Self {
            roots: Vec::new(),
            incomplete: false,
            cancelled: true,
        }
    }
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct BackupDiscoveryProgress {
    entries_checked: usize,
    roots_found: usize,
}

/// Returns `(entries, requires_sanity_check)` for a provider home directory.
/// Dot-prefixed homes (`.codex`, `.claude`, `.gemini`) match by name; non-dot
/// backup folders (`codex`, `claude`, `gemini`, e.g. `G:\rebuild\agent-state\codex`)
/// are also supported but gated by a fast, bounded structural check so unrelated
/// source repositories with those names never produce false positives.
fn layout(home: &Path) -> (&'static [(&'static str, BackupRootKind)], bool) {
    use BackupRootKind::*;
    let Some(name) = home.file_name().and_then(|name| name.to_str()) else {
        return (&[], false);
    };
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        ".codex" => (
            &[
                ("sessions", CodexSessions),
                ("archived_sessions", CodexArchive),
            ],
            false,
        ),
        "codex" => (
            &[
                ("sessions", CodexSessions),
                ("archived_sessions", CodexArchive),
            ],
            true,
        ),
        ".claude" => (&[("projects", ClaudeCode)], false),
        "claude" => (&[("projects", ClaudeCode)], true),
        ".gemini" => (
            &[
                ("tmp", GeminiCli),
                ("antigravity", Antigravity),
                ("antigravity-cli", Antigravity),
            ],
            false,
        ),
        "gemini" => (
            &[
                ("tmp", GeminiCli),
                ("antigravity", Antigravity),
                ("antigravity-cli", Antigravity),
            ],
            true,
        ),
        _ => (&[], false),
    }
}

fn dir_contains_matching(dir: &Path, max_entries: usize, pred: impl Fn(&DirEntry) -> bool) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.take(max_entries).flatten() {
        if pred(&entry) {
            return true;
        }
    }
    false
}

fn looks_like_provider_root(home: &Path, child: &Path, kind: BackupRootKind) -> bool {
    match kind {
        BackupRootKind::CodexSessions | BackupRootKind::CodexArchive => {
            if home.join("session_index.jsonl").is_file()
                || home.join("config.toml").is_file()
                || home.join("archived_sessions").is_dir() && home.join("sessions").is_dir()
            {
                return true;
            }
            dir_contains_matching(child, 64, |entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let lower = name.to_ascii_lowercase();
                (lower.ends_with(".jsonl") || lower.ends_with(".jsonl.zst"))
                    || (entry.file_type().is_ok_and(|ft| ft.is_dir())
                        && name.len() == 4
                        && name.starts_with("202")
                        && name.bytes().all(|b| b.is_ascii_digit()))
            })
        }
        BackupRootKind::ClaudeCode => {
            if home.join("settings.json").is_file()
                || home.join("history.jsonl").is_file()
                || home.join("agents").is_dir()
            {
                return true;
            }
            dir_contains_matching(child, 64, |entry| {
                entry.file_type().is_ok_and(|ft| ft.is_dir())
                    && dir_contains_matching(&entry.path(), 32, |sub| {
                        sub.file_name()
                            .to_string_lossy()
                            .to_ascii_lowercase()
                            .ends_with(".jsonl")
                    })
            })
        }
        BackupRootKind::Antigravity => {
            child.join("brain").is_dir() || child.join("conversations").is_dir()
        }
        BackupRootKind::GeminiCli => dir_contains_matching(child, 64, |entry| {
            entry.file_type().is_ok_and(|ft| ft.is_dir()) && entry.path().join("chats").is_dir()
        }),
    }
}

fn should_skip_directory(path: &Path) -> bool {
    #[cfg(unix)]
    if matches!(
        path.to_str(),
        Some("/proc" | "/sys" | "/dev" | "/run" | "/System/Volumes/Data")
    ) {
        return true;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "node_modules"
            | ".git"
            | "target"
            | "winsxs"
            | "$recycle.bin"
            | "system volume information"
            | "recovery"
    )
}

#[cfg(windows)]
fn is_link_reparse_point(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        // Drive roots (e.g. `C:\`) or unreadable paths: treat drive roots as
        // plain and fail closed on unknown reparse points.
        return path.parent().is_some();
    }
    unsafe { FindClose(handle) };
    let tag = data.dwReserved0;
    // Reject symlinks and junctions; allow cloud-file placeholder tags (OneDrive, etc.).
    matches!(tag, IO_REPARSE_TAG_MOUNT_POINT | IO_REPARSE_TAG_SYMLINK)
}

fn is_plain_directory(path: &Path, metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        let attrs = metadata.file_attributes();
        if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return false;
        }
        if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return !is_link_reparse_point(path);
        }
        true
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        metadata.file_type().is_dir()
    }
}

fn is_plain_directory_entry(entry: &DirEntry) -> io::Result<bool> {
    #[cfg(windows)]
    {
        let metadata = entry.metadata()?;
        Ok(is_plain_directory(&entry.path(), &metadata))
    }
    #[cfg(not(windows))]
    {
        Ok(entry.file_type()?.is_dir())
    }
}

impl BackupDiscovery {
    fn add(&mut self, kind: BackupRootKind, path: PathBuf) {
        if path.to_str().is_some() {
            self.roots.push(BackupRoot { kind, path });
        } else {
            self.incomplete = true;
        }
    }

    fn collect_provider_home(&mut self, home: &Path) -> bool {
        let (provider_layout, needs_sanity) = layout(home);
        let mut matched_any = false;
        for &(name, kind) in provider_layout {
            let path = home.join(name);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if is_plain_directory(&path, &metadata) => {
                    if !needs_sanity || looks_like_provider_root(home, &path, kind) {
                        self.add(kind, path);
                        matched_any = true;
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => self.incomplete = true,
            }
        }
        // Only prune dot-prefixed homes unconditionally; non-dot folders that
        // did not match any real provider layout should still be descended into.
        matched_any || (!provider_layout.is_empty() && !needs_sanity)
    }
}

/// Finds standard provider layouts by directory name. The preview reads only
/// filesystem metadata, prunes matched provider homes, and keeps at most one
/// directory handle open at a time to avoid file-descriptor exhaustion.
pub fn discover(
    root: &Path,
    is_cancelled: impl Fn() -> bool,
    mut on_progress: impl FnMut(BackupDiscoveryProgress),
) -> Result<BackupDiscovery> {
    let mut result = BackupDiscovery::default();
    on_progress(BackupDiscoveryProgress::default());
    if is_cancelled() {
        result.cancelled = true;
        return Ok(result);
    }

    let metadata = fs::symlink_metadata(root).context("Could not open the selected folder")?;
    ensure!(
        is_plain_directory(root, &metadata),
        "Choose a regular backup folder instead of a directory link."
    );
    // Report an unreadable selection as an error. Unreadable descendants are
    // reported as incomplete results so any usable roots are still available.
    let root_entries = fs::read_dir(root).context("Could not list the selected folder")?;

    if let Some((_, kind)) = root.parent().and_then(|parent| {
        let (entries, _) = layout(parent);
        entries.iter().find(|(name, _)| {
            root.file_name()
                .is_some_and(|filename| filename.eq_ignore_ascii_case(name))
        })
    }) {
        result.add(*kind, root.to_path_buf());
        return Ok(result);
    }
    if result.collect_provider_home(root) {
        return Ok(result);
    }

    #[cfg(unix)]
    let mut visited: std::collections::HashSet<(u64, u64)> = {
        use std::os::unix::fs::MetadataExt;
        let mut set = std::collections::HashSet::new();
        set.insert((metadata.dev(), metadata.ino()));
        set
    };

    // Keep at most one `ReadDir` open at a time by collecting immediate child
    // directories into a bounded-depth `Vec<(PathBuf, usize)>`.
    let mut stack: Vec<(PathBuf, usize)> = Vec::new();
    let mut entries_checked = 0usize;
    let mut last_report = Instant::now();
    let mut enqueue_dir = |read_dir: fs::ReadDir,
                           depth: usize,
                           result: &mut BackupDiscovery,
                           stack: &mut Vec<(PathBuf, usize)>,
                           entries_checked: &mut usize,
                           last_report: &mut Instant| {
        let mut children = Vec::new();
        for entry in read_dir {
            if is_cancelled() {
                result.cancelled = true;
                return;
            }
            *entries_checked += 1;
            if last_report.elapsed() >= PROGRESS_INTERVAL {
                on_progress(BackupDiscoveryProgress {
                    entries_checked: *entries_checked,
                    roots_found: result.roots.len(),
                });
                *last_report = Instant::now();
            }
            let Ok(entry) = entry else {
                result.incomplete = true;
                continue;
            };
            match is_plain_directory_entry(&entry) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    result.incomplete = true;
                    continue;
                }
            }
            let path = entry.path();
            if should_skip_directory(&path) {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if let Ok(meta) = entry.metadata() {
                    if !visited.insert((meta.dev(), meta.ino())) {
                        continue;
                    }
                }
            }
            if result.collect_provider_home(&path) {
                continue;
            }
            if depth + 1 >= MAX_DISCOVERY_DEPTH {
                result.incomplete = true;
                continue;
            }
            children.push((path, depth + 1));
        }
        if is_cancelled() {
            result.cancelled = true;
            return;
        }
        // Push in reverse so DFS visits in directory order.
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    };

    enqueue_dir(
        root_entries,
        0,
        &mut result,
        &mut stack,
        &mut entries_checked,
        &mut last_report,
    );
    while let Some((dir, depth)) = stack.pop() {
        if result.cancelled || is_cancelled() {
            result.cancelled = true;
            break;
        }
        match fs::read_dir(&dir) {
            Ok(children) => enqueue_dir(
                children,
                depth,
                &mut result,
                &mut stack,
                &mut entries_checked,
                &mut last_report,
            ),
            Err(_) => result.incomplete = true,
        }
    }
    result.roots.sort_unstable();
    on_progress(BackupDiscoveryProgress {
        entries_checked,
        roots_found: result.roots.len(),
    });
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::history_store::HistoryStore;
    use crate::scanner;
    use std::cell::Cell;
    use std::sync::Mutex;

    fn search(root: &Path) -> Result<BackupDiscovery> {
        discover(root, || false, |_| {})
    }

    #[test]
    fn finds_standard_roots_in_multiple_backup_profiles() {
        use BackupRootKind::*;
        let dir = tempfile::tempdir().unwrap();
        let expected = [
            (CodexSessions, "Users/previous/.codex/sessions"),
            (CodexArchive, "Users/previous/.codex/archived_sessions"),
            (ClaudeCode, "Users/previous/.claude/projects"),
            (GeminiCli, "Snapshots/another/.gemini/tmp"),
            (Antigravity, "Snapshots/another/.gemini/antigravity"),
            (Antigravity, "Snapshots/another/.gemini/antigravity-cli"),
        ];
        for (_, path) in expected {
            fs::create_dir_all(dir.path().join(path)).unwrap();
        }
        fs::create_dir_all(dir.path().join("other/sessions")).unwrap();
        fs::create_dir_all(
            dir.path()
                .join("Users/previous/.claude/cache/.codex/sessions"),
        )
        .unwrap();
        let found = search(dir.path()).unwrap();
        assert!(!found.incomplete);
        assert_eq!(
            found.roots,
            expected.map(|(kind, path)| BackupRoot {
                kind,
                path: dir.path().join(path),
            })
        );

        let direct = dir.path().join(expected[1].1);
        assert_eq!(
            search(&direct).unwrap().roots,
            [BackupRoot {
                kind: CodexArchive,
                path: direct,
            }]
        );
    }

    #[test]
    fn searches_at_any_depth_and_reports_progress() {
        let dir = tempfile::tempdir().unwrap();
        let mut deep = dir.path().to_path_buf();
        for _ in 0..24 {
            deep.push("d");
        }
        let archived = deep.join(".codex/archived_sessions");
        fs::create_dir_all(&archived).unwrap();
        let mut updates = Vec::new();
        let found = discover(dir.path(), || false, |progress| updates.push(progress)).unwrap();
        assert_eq!(found.roots[0].path, archived);
        assert!(!found.incomplete);
        assert!(!found.cancelled);
        assert_eq!(updates[0].entries_checked, 0);
        assert_eq!(updates.last().unwrap().entries_checked, 25);
        assert_eq!(updates.last().unwrap().roots_found, 1);
    }

    #[test]
    fn cancelled_search_returns_folders_already_found() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join(".codex/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let checks = Cell::new(0);
        let found = discover(
            dir.path(),
            || {
                let checked = checks.get();
                checks.set(checked + 1);
                checked >= 2
            },
            |_| {},
        )
        .unwrap();
        assert!(found.cancelled);
        assert_eq!(found.roots[0].path, sessions);
    }

    #[test]
    fn cancellation_only_applies_to_the_matching_active_search() {
        let slot = BackupSearch::default();
        let first = slot.start(1).unwrap();
        assert!(slot.start(2).is_err());
        slot.cancel(2);
        assert!(!first.is_cancelled());
        slot.cancel(1);
        assert!(first.is_cancelled());
        drop(first);
        let second = slot.start(2).unwrap();
        slot.cancel(1);
        assert!(!second.is_cancelled());
    }

    #[test]
    fn distinguishes_an_empty_folder_from_an_unreadable_selection() {
        let dir = tempfile::tempdir().unwrap();
        let found = search(dir.path()).unwrap();
        assert!(found.roots.is_empty());
        assert!(!found.incomplete);
        assert!(!found.cancelled);
        assert!(search(&dir.path().join("missing")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_linked_homes_or_session_folders() {
        let selected = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(outside.path().join(".claude/projects")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join(".claude"),
            selected.path().join(".claude"),
        )
        .unwrap();
        let codex = selected.path().join(".codex");
        fs::create_dir(&codex).unwrap();
        std::os::unix::fs::symlink(outside.path(), codex.join("sessions")).unwrap();

        assert!(search(selected.path()).unwrap().roots.is_empty());
        assert!(search(&codex.join("sessions")).is_err());
    }

    #[test]
    fn scans_backups_alongside_live_sources_and_retains_one_copy_of_usage() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live");
        let backup = dir.path().join("backup");
        let copied = backup.join(".codex/sessions");
        let archived = backup.join(".codex/archived_sessions");
        for path in [&live, &copied, &archived] {
            fs::create_dir_all(path).unwrap();
        }
        let transcript = concat!(
            r#"{"timestamp":"2026-01-01T12:00:00Z","type":"session_meta","payload":{"id":"copied","timestamp":"2026-01-01T12:00:00Z"}}"#,
            "\n",
            r#"{"timestamp":"2026-01-01T12:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":8,"output_tokens":2,"total_tokens":10},"last_token_usage":{"input_tokens":8,"output_tokens":2,"total_tokens":10}}}}"#,
            "\n",
        );
        fs::write(live.join("live.jsonl"), transcript).unwrap();
        fs::write(copied.join("moved.jsonl"), transcript).unwrap();
        fs::write(
            archived.join("archived.jsonl"),
            transcript.replace("\"copied\"", "\"archived\""),
        )
        .unwrap();

        let mut config = Config {
            providers: crate::provider::ProviderRegistry::builtin()
                .descriptors()
                .map(|descriptor| (descriptor.id.clone(), Default::default()))
                .collect(),
            session_roots: vec![live.clone()],
            archive_roots: Vec::new(),
            claude_session_roots: Vec::new(),
            ..Config::default()
        };
        for root in search(&backup).unwrap().roots {
            match root.kind {
                BackupRootKind::CodexSessions => config.session_roots.push(root.path),
                BackupRootKind::CodexArchive => config.archive_roots.push(root.path),
                _ => panic!("unexpected provider in Codex backup"),
            }
        }

        let sources = config.provider_sources().unwrap();
        let history = HistoryStore::open(&dir.path().join("history.sqlite3")).unwrap();
        let generation = history.begin_scan().unwrap();
        let parsed = Mutex::new(Vec::new());
        let report = scanner::scan_all(
            &sources,
            None,
            |mut batch| parsed.lock().unwrap().append(&mut batch),
            |_, _| {},
        );
        assert_eq!(report.parsed_files, 3);
        for (path, session) in parsed.into_inner().unwrap() {
            history.observe(&path, &session, generation).unwrap();
        }
        history.finish_scan(generation).unwrap();
        let sessions = history.load_sessions().unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(history.stats().unwrap().token_events, 2);
        let archived = sessions
            .iter()
            .find(|row| row.session.id == "archived")
            .unwrap();
        assert!(archived.session.archived);
        assert_eq!(archived.session.tokens_total.total_tokens, 10);

        let removed = history
            .mark_path_missing(&live.join("live.jsonl"))
            .unwrap()
            .unwrap();
        assert!(removed.available);
        assert_eq!(removed.session.tokens_total.total_tokens, 10);
        assert_eq!(removed.locations.len(), 2);
    }

    #[test]
    fn detects_non_dot_backup_folders_without_false_positives_on_repos() {
        use BackupRootKind::*;
        let dir = tempfile::tempdir().unwrap();
        let codex_sessions = dir.path().join("rebuild/agent-state/codex/sessions");
        let codex_archived = dir
            .path()
            .join("rebuild/agent-state/codex/archived_sessions");
        let claude_projects = dir.path().join("rebuild/agent-state/claude/projects/proj1");
        fs::create_dir_all(&codex_sessions).unwrap();
        fs::create_dir_all(&codex_archived).unwrap();
        fs::create_dir_all(&claude_projects).unwrap();
        fs::write(claude_projects.join("s.jsonl"), "{}\n").unwrap();

        // Unrelated repo named `codex` with an empty `sessions` folder should not match.
        fs::create_dir_all(dir.path().join("repos/codex/sessions")).unwrap();
        // A real nested backup inside a non-dot `codex` folder should still be found.
        let nested = dir.path().join("repos/codex/backup/.codex/sessions");
        fs::create_dir_all(&nested).unwrap();

        let found = search(dir.path()).unwrap();
        assert_eq!(
            found.roots,
            vec![
                BackupRoot {
                    kind: CodexSessions,
                    path: codex_sessions,
                },
                BackupRoot {
                    kind: CodexSessions,
                    path: nested,
                },
                BackupRoot {
                    kind: CodexArchive,
                    path: codex_archived,
                },
                BackupRoot {
                    kind: ClaudeCode,
                    path: dir.path().join("rebuild/agent-state/claude/projects"),
                },
            ]
        );
    }
}
