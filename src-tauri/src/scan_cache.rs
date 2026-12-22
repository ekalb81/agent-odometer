//! Persistent scan cache backed by SQLite.
//!
//! Entries are validated by source-file size and mtime. A scan touches or
//! replaces individual rows, then removes rows not seen in that generation.
//! This avoids deserializing, cloning, and rewriting the entire cached corpus
//! whenever one rollout changes.
//!
//! The cache is versioned by `PARSE_VERSION`, not the app version: most
//! releases touch UI, packaging, or backend code that has nothing to do with
//! parsing, and must not force every transcript to be re-parsed. On a real
//! mismatch, invalidation drops and recreates the entries table instead of
//! deleting rows one at a time, so `cache_open_ms` stays cheap even for a
//! large cache. Read, decode, or database errors degrade to a cache miss; an
//! unreadable cache file is rebuilt from scratch once before caching is
//! disabled for the run.

use crate::model::Session;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const LEGACY_CACHE_NAME: &str = "scan-cache.json";

/// Bump ONLY when parser output or the cached `Session` shape changes.
/// An app release alone (packaging, UI, unrelated backend code) must not
/// invalidate the cache — that was the old `APP_VERSION`-keyed behavior,
/// and it turned every release into a full cold re-parse of every
/// transcript.
const PARSE_VERSION: u32 = 10;

#[derive(Serialize, Deserialize, Clone)]
pub struct CacheEntry {
    pub size: u64,
    pub mtime_ms: u64,
    pub session: Session,
}

/// One warm-cache hit, with enough shape to distinguish contention from
/// payload growth as an explanation for `cache_lookup_total_ms` (issue #140).
pub struct CacheHit {
    pub session: Session,
    /// Length in bytes of the stored `session_json` blob this hit fetched.
    pub raw_bytes: usize,
    /// Time spent acquiring [`ScanCache::connection`]'s lock and running the
    /// `UPDATE ... RETURNING` — the part that can queue behind other worker
    /// threads sharing one connection.
    pub sql_ns: u64,
    /// Time spent deserializing the fetched blob into a [`Session`] — unlocked
    /// and fully parallel, but proportional to the blob's size.
    pub deserialize_ns: u64,
}

fn elapsed_ns(started: Instant) -> u64 {
    started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

#[derive(Deserialize)]
struct LegacyScanCache {
    version: String,
    entries: HashMap<String, CacheEntry>,
}

/// Why this scan could not treat the cache as fully warm. Absent (`None`)
/// means the stored `parse_version` matched and entries were consulted
/// normally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ColdReason {
    /// Stored `parse_version` did not match the current one, including a
    /// legacy `app_version`-only cache being converted for the first time.
    ParseVersionChanged,
    /// No cache existed yet: first run, or the database file was just created.
    CacheMissing,
    /// The cache file was unreadable and had to be rebuilt from scratch.
    CacheCorrupt,
}

/// A failed cache open becomes a disabled cache. Scanning and parsing remain
/// fully functional because this layer is never a source of truth.
#[derive(Default)]
pub struct ScanCache {
    connection: Option<Mutex<Connection>>,
    generation: i64,
    cold_reason: Option<ColdReason>,
    /// Time spent dropping and recreating the entries table on a
    /// parse-version mismatch; 0 when no invalidation happened.
    invalidation_ms: f64,
    /// `PRAGMA cache_size`/`PRAGMA mmap_size`, captured once at open time.
    /// `None` when the cache is disabled (no connection ever opened) — see
    /// `HistoryStore::pragma_snapshot` for the same investigation on the
    /// history archive's connection.
    pragmas: Option<crate::memory::SqlitePragmaSnapshot>,
    /// Where this cache lives, retained only so its on-disk size and the
    /// holding volume's headroom can be sampled (issue #158). `None` when the
    /// cache is disabled, same as `pragmas`.
    path: Option<PathBuf>,
    /// Keys hit during parallel lookups; flushed in one transaction inside `finish_scan`.
    seen_keys: Mutex<Vec<String>>,
}

/// Default location for the scan cache, shared by every caller that opens
/// it: a normal scan (`commands::spawn_scan`) and, since issue #174, a
/// history rebuild writing its freshly re-parsed sessions into the same
/// cache a subsequent scan will read (`commands::spawn_history_rebuild`).
/// Keeping the path literal in one place means the two can never drift
/// apart and silently stop sharing a cache file.
pub fn default_path() -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("agent-odometer").join("scan-cache-v2.sqlite3"))
}

pub(crate) fn canonical_source_path(path: &Path) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(path).ok()?;
    Some(crate::paths::strip_verbatim_prefix(&resolved).into_owned())
}

/// (size, mtime in ms since epoch) for a file; None when it can't be stat'ed.
pub fn file_stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()?;
    Some((meta.len(), mtime_ms))
}

impl ScanCache {
    /// Opens the cache and starts a new scan generation. Any initialization
    /// error disables caching for this scan rather than blocking startup.
    pub fn load(path: &Path) -> Self {
        match Self::open(path) {
            Ok(cache) => cache,
            Err(error) => {
                tracing::warn!("scan cache unavailable at {:?}: {}", path, error);
                Self::default()
            }
        }
    }

    fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match Self::open_existing(path) {
            Ok(cache) => Ok(cache),
            Err(error) if is_corruption_error(&error) => {
                // A garbage or partially-written file (e.g. a crash mid-write,
                // or a foreign file at this path) must not permanently disable
                // caching. Rebuild from scratch exactly once; a second failure
                // is a real, unrecoverable error and disables the cache for
                // this run same as before.
                tracing::warn!("scan cache at {:?} is corrupt, rebuilding: {}", path, error);
                remove_sqlite_files(path);
                let mut cache = Self::open_existing(path)?;
                cache.cold_reason = Some(ColdReason::CacheCorrupt);
                Ok(cache)
            }
            // Everything else — a busy write lock held by another process,
            // permissions, transient I/O — must never delete a valid
            // database out from under its owner; degrade to a disabled
            // cache for this run exactly as before.
            Err(error) => Err(error),
        }
    }

    fn open_existing(path: &Path) -> anyhow::Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA journal_size_limit = 67108864;
             CREATE TABLE IF NOT EXISTS cache_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sessions (
                 path TEXT PRIMARY KEY,
                 size INTEGER NOT NULL,
                 mtime_ms INTEGER NOT NULL,
                 session_json BLOB NOT NULL,
                 seen_generation INTEGER NOT NULL
             );",
        )?;
        let pragmas = crate::memory::query_sqlite_pragmas(&connection);

        // Serialize version validation and generation allocation across all
        // processes/concurrent scans using SQLite's write lock. A read followed
        // by a later write can hand two scans the same generation.
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored_parse_version: Option<String> = transaction
            .query_row(
                "SELECT value FROM cache_meta WHERE key = 'parse_version'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let cold_reason = match &stored_parse_version {
            Some(value) if value.parse::<u32>().ok() == Some(PARSE_VERSION) => None,
            Some(_) => Some(ColdReason::ParseVersionChanged),
            None => {
                // No `parse_version` yet. A cache written before parser
                // versioning existed still has `app_version`: treat it as one
                // final mismatch, after which it converts to parse_version
                // keying below. No `app_version` either means this cache
                // never held anything.
                let had_legacy_app_version: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM cache_meta WHERE key = 'app_version')",
                    [],
                    |row| row.get(0),
                )?;
                if had_legacy_app_version {
                    Some(ColdReason::ParseVersionChanged)
                } else {
                    Some(ColdReason::CacheMissing)
                }
            }
        };

        let mut invalidation_ms = 0.0;
        if cold_reason == Some(ColdReason::ParseVersionChanged) {
            tracing::info!("scan cache parse version mismatch; invalidating entries");
            let invalidation_started = Instant::now();
            // Drop and recreate rather than deleting rows one at a time: a
            // row-wise DELETE over a large cache is what made every release
            // cost tens of seconds of cache_open_ms even though nothing about
            // the cached data actually needed to change.
            transaction.execute_batch(
                "DROP TABLE sessions;
                 CREATE TABLE sessions (
                     path TEXT PRIMARY KEY,
                     size INTEGER NOT NULL,
                     mtime_ms INTEGER NOT NULL,
                     session_json BLOB NOT NULL,
                     seen_generation INTEGER NOT NULL
                 );",
            )?;
            invalidation_ms = invalidation_started.elapsed().as_secs_f64() * 1_000.0;
        }
        let has_identity: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'source_identity')", [], |row| row.get(0))?;
        if !has_identity {
            transaction.execute_batch("ALTER TABLE sessions ADD COLUMN source_identity TEXT;")?;
        }
        transaction.execute(
            "INSERT INTO cache_meta(key, value) VALUES('app_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [APP_VERSION],
        )?;
        transaction.execute(
            "INSERT INTO cache_meta(key, value) VALUES('parse_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [PARSE_VERSION.to_string()],
        )?;
        let generation: i64 = transaction.query_row(
            "INSERT INTO cache_meta(key, value) VALUES('generation', '1')
             ON CONFLICT(key) DO UPDATE SET
                 value = CAST(cache_meta.value AS INTEGER) + 1
             RETURNING CAST(value AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        transaction.commit()?;

        migrate_legacy_cache(&mut connection, path)?;

        Ok(Self {
            connection: Some(Mutex::new(connection)),
            generation,
            cold_reason,
            invalidation_ms,
            pragmas: Some(pragmas),
            path: Some(path.to_path_buf()),
            seen_keys: Mutex::new(Vec::new()),
        })
    }

    /// Why this scan's cache could not be treated as fully warm; `None` when
    /// the stored parse version matched.
    pub fn cold_reason(&self) -> Option<ColdReason> {
        self.cold_reason
    }

    /// `PRAGMA cache_size`/`PRAGMA mmap_size` captured when this connection
    /// was opened; `None` if the cache never opened a connection (disabled).
    pub fn pragma_snapshot(&self) -> Option<crate::memory::SqlitePragmaSnapshot> {
        self.pragmas
    }

    /// On-disk size of this cache and the holding volume's headroom (issue
    /// #158); `None` when the cache is disabled. See
    /// `HistoryStore::database_footprint` for why this is sampled live.
    pub fn database_footprint(&self) -> Option<crate::memory::DatabaseFootprint> {
        self.path
            .as_deref()
            .map(crate::memory::sample_database_footprint)
    }

    /// Milliseconds spent invalidating entries on a parse-version mismatch;
    /// 0 when no invalidation was needed.
    pub fn invalidation_ms(&self) -> f64 {
        self.invalidation_ms
    }

    pub fn len(&self) -> usize {
        let Some(connection) = &self.connection else {
            return 0;
        };
        connection
            .lock()
            .ok()
            .and_then(|connection| {
                connection
                    .query_row("SELECT COUNT(*) FROM sessions", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .ok()
            })
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_enabled(&self) -> bool {
        self.connection.is_some()
    }

    /// Every currently-keyed path, for a caller that needs to reconcile the
    /// cache under a normalization this table has no index for (issue #174:
    /// [`crate::history_store::HistoryStore::rebuild_from_transcripts`]'s
    /// end-of-pass sweep for stale rows a case-mismatched provider root
    /// would otherwise leave behind). One `SELECT path FROM sessions`,
    /// materializing every key at once — intended for a single batched pass
    /// over the whole cache, not a hot-path or per-file lookup. Errors
    /// degrade to an empty result, same as every other read here: the cache
    /// is never a source of truth.
    pub fn keys(&self) -> Vec<String> {
        let Some(connection) = &self.connection else {
            return Vec::new();
        };
        let Ok(connection) = connection.lock() else {
            tracing::warn!("scan-cache lock poisoned while listing keys");
            return Vec::new();
        };
        let Ok(mut statement) = connection.prepare("SELECT path FROM sessions") else {
            return Vec::new();
        };
        let Ok(rows) = statement.query_map([], |row| row.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.filter_map(std::result::Result::ok).collect()
    }

    /// Returns an owned cached session when the stored stamp matches, and
    /// marks the row as seen in this scan generation.
    pub fn lookup(&self, key: &str, size: u64, mtime_ms: u64) -> Option<Session> {
        self.lookup_with_stats(key, size, mtime_ms)
            .map(|hit| hit.session)
    }

    /// Like [`Self::lookup`], but also reports the shape and cost of the hit
    /// (issue #140): `scanner::scan_all` times this whole call as
    /// `cache_lookup_total_ms`, and that total grew 21% between v0.8.7 and
    /// v0.8.8 on a corpus that grew only ~3%. This splits the SQL fetch
    /// (guarded by [`Self::connection`]'s lock, so it can queue behind other
    /// worker threads) from the JSON deserialize (unlocked, CPU-bound), and
    /// reports the fetched blob's byte length — so a recording can
    /// distinguish "more lock contention" from "the same number of hits
    /// each doing more work because cached `Session` snapshots got bigger".
    pub fn lookup_with_stats(&self, key: &str, size: u64, mtime_ms: u64) -> Option<CacheHit> {
        self.lookup_identity_with_stats(key, size, mtime_ms, None)
    }

    pub(crate) fn lookup_observed_with_stats(
        &self,
        key: &str,
        size: u64,
        mtime_ms: u64,
        identity: &str,
    ) -> Option<CacheHit> {
        self.lookup_identity_with_stats(key, size, mtime_ms, Some(identity))
    }

    fn lookup_identity_with_stats(
        &self,
        key: &str,
        size: u64,
        mtime_ms: u64,
        identity: Option<&str>,
    ) -> Option<CacheHit> {
        let size = i64::try_from(size).ok()?;
        let mtime_ms = i64::try_from(mtime_ms).ok()?;
        let connection = self.connection.as_ref()?;
        let sql_started = Instant::now();
        let raw: Vec<u8> = {
            let connection = connection.lock().ok()?;
            connection
                .query_row(
                    "SELECT session_json
                     FROM sessions
                     WHERE path = ?1 AND size = ?2 AND mtime_ms = ?3 AND (?4 IS NULL OR source_identity = ?4)",
                    params![key, size, mtime_ms, identity],
                    |row| row.get(0),
                )
                .optional()
                .ok()??
        };
        if let Ok(mut seen) = self.seen_keys.lock() {
            seen.push(key.to_owned());
        }
        let sql_ns = elapsed_ns(sql_started);
        let deserialize_started = Instant::now();
        match serde_json::from_slice(&raw) {
            Ok(session) => Some(CacheHit {
                session,
                raw_bytes: raw.len(),
                sql_ns,
                deserialize_ns: elapsed_ns(deserialize_started),
            }),
            Err(error) => {
                tracing::warn!("corrupt scan-cache entry {:?}: {}; discarding", key, error);
                self.invalidate(key);
                None
            }
        }
    }

    /// Removes one entry, if present. Used when a caller determined a row
    /// cannot be safely refreshed with fresh content — a corrupt blob (above),
    /// or, since issue #174,
    /// [`crate::history_store::HistoryStore::rebuild_from_transcripts`]
    /// re-parsing a transcript that declined or failed, or being unable to
    /// resolve the on-disk key/stat a fresh write would need. Leaving the
    /// previous row in place in any of those cases risks it being served as
    /// a stale hit by a later scan — the exact mechanism issue #174 reports
    /// — so it is deleted instead. A path with no existing row is a silent
    /// no-op.
    pub fn invalidate(&self, key: &str) {
        let Some(connection) = &self.connection else {
            return;
        };
        let Ok(connection) = connection.lock() else {
            tracing::warn!("scan-cache lock poisoned while invalidating {:?}", key);
            return;
        };
        if let Err(error) = connection.execute("DELETE FROM sessions WHERE path = ?1", [key]) {
            tracing::warn!("could not invalidate scan-cache entry {:?}: {}", key, error);
        }
    }

    /// Inserts or replaces one parsed session without materializing the rest
    /// of the cache in memory.
    pub fn store(&self, key: &str, size: u64, mtime_ms: u64, session: &Session) {
        self.store_observed(key, size, mtime_ms, session, None);
    }

    pub(crate) fn store_observed(
        &self,
        key: &str,
        size: u64,
        mtime_ms: u64,
        session: &Session,
        identity: Option<&str>,
    ) {
        let Some(connection) = &self.connection else {
            return;
        };
        let (Ok(size), Ok(mtime_ms), Ok(raw)) = (
            i64::try_from(size),
            i64::try_from(mtime_ms),
            serde_json::to_vec(session),
        ) else {
            tracing::warn!("could not encode scan-cache entry {:?}", key);
            return;
        };
        let Ok(connection) = connection.lock() else {
            tracing::warn!("scan-cache lock poisoned while storing {:?}", key);
            return;
        };
        if let Err(error) = connection.execute(
            "INSERT INTO sessions(path, size, mtime_ms, session_json, seen_generation, source_identity)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(path) DO UPDATE SET
                 size = excluded.size,
                 mtime_ms = excluded.mtime_ms,
                 session_json = excluded.session_json,
                 source_identity = excluded.source_identity,
                 seen_generation = MAX(sessions.seen_generation, excluded.seen_generation)",
            params![key, size, mtime_ms, raw, self.generation, identity],
        ) {
            tracing::warn!("could not store scan-cache entry {:?}: {}", key, error);
        }
    }

    /// Removes entries whose files were not observed in the completed scan.
    pub fn finish_scan(&self) {
        let Some(connection) = &self.connection else {
            return;
        };
        let Ok(mut connection) = connection.lock() else {
            tracing::warn!("scan-cache lock poisoned during cleanup");
            return;
        };
        let seen: Vec<String> = self
            .seen_keys
            .lock()
            .map(|mut keys| std::mem::take(&mut *keys))
            .unwrap_or_default();
        if !seen.is_empty() {
            match connection.transaction_with_behavior(TransactionBehavior::Immediate) {
                Ok(tx) => {
                    let mut ok = true;
                    if let Ok(mut stmt) = tx.prepare(
                        "UPDATE sessions SET seen_generation = MAX(seen_generation, ?1) WHERE path = ?2",
                    ) {
                        for key in &seen {
                            if let Err(error) = stmt.execute(params![self.generation, key]) {
                                tracing::warn!("could not touch scan-cache generation: {}", error);
                                ok = false;
                                break;
                            }
                        }
                    } else {
                        ok = false;
                    }
                    if ok {
                        let _ = tx.commit();
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        "could not open scan-cache transaction for cleanup: {}",
                        error
                    );
                }
            }
        }
        // Only the newest scan may prune. Older overlapping scans must not
        // delete rows touched by a newer generation, and generation touches
        // are monotonic for the same reason.
        if let Err(error) = connection.execute(
            "DELETE FROM sessions
             WHERE seen_generation < ?1
               AND ?1 = (
                   SELECT CAST(value AS INTEGER)
                   FROM cache_meta
                   WHERE key = 'generation'
               )",
            [self.generation],
        ) {
            tracing::warn!("could not prune stale scan-cache entries: {}", error);
        }
    }
}

fn migrate_legacy_cache(connection: &mut Connection, sqlite_path: &Path) -> anyhow::Result<()> {
    let legacy_path: PathBuf = sqlite_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(LEGACY_CACHE_NAME);
    let row_count: i64 =
        connection.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
    if row_count != 0 {
        remove_legacy_cache(&legacy_path);
        return Ok(());
    }
    let raw = match std::fs::read(&legacy_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            tracing::warn!(
                "legacy scan cache unreadable at {:?}: {}",
                legacy_path,
                error
            );
            return Ok(());
        }
    };
    let legacy = match serde_json::from_slice::<LegacyScanCache>(&raw) {
        Ok(cache) if cache.version == APP_VERSION => cache,
        Ok(_) => return Ok(()),
        Err(error) => {
            tracing::warn!("legacy scan cache corrupt at {:?}: {}", legacy_path, error);
            return Ok(());
        }
    };
    let transaction = connection.transaction()?;
    {
        let mut statement = transaction.prepare(
            "INSERT OR REPLACE INTO sessions
             (path, size, mtime_ms, session_json, seen_generation)
             VALUES(?1, ?2, ?3, ?4, 0)",
        )?;
        for (path, entry) in legacy.entries {
            let (Ok(size), Ok(mtime_ms), Ok(session_json)) = (
                i64::try_from(entry.size),
                i64::try_from(entry.mtime_ms),
                serde_json::to_vec(&entry.session),
            ) else {
                continue;
            };
            statement.execute(params![path, size, mtime_ms, session_json])?;
        }
    }
    transaction.commit()?;
    tracing::info!("migrated legacy scan cache from {:?}", legacy_path);
    remove_legacy_cache(&legacy_path);
    Ok(())
}

fn remove_legacy_cache(legacy_path: &Path) {
    if let Err(error) = std::fs::remove_file(legacy_path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                "legacy scan cache migrated but could not be removed at {:?}: {}",
                legacy_path,
                error
            );
        }
    }
}

/// Removes the SQLite main file and its WAL/SHM/journal siblings so a
/// corrupt or foreign file at this path can be rebuilt from scratch.
/// True only for confirmed database corruption (`SQLITE_CORRUPT` /
/// `SQLITE_NOTADB`). Lock contention from another process, permissions, and
/// transient I/O must never be classified as corruption — the corruption
/// path deletes the database file out from under its owner.
fn is_corruption_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(inner, _))
                if matches!(
                    inner.code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                )
        )
    })
}

fn remove_sqlite_files(path: &Path) {
    let base = path.as_os_str().to_os_string();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut candidate = base.clone();
        candidate.push(suffix);
        let candidate = PathBuf::from(candidate);
        if let Err(error) = std::fs::remove_file(&candidate) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("could not remove {:?}: {}", candidate, error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TokenTotals;
    use crate::provider::codex_provider_id;
    use std::collections::HashMap as StdHashMap;

    fn session(id: &str) -> Session {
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
            started_at: "2026-01-01T00:00:00Z".parse().unwrap(),
            last_event_at: "2026-01-01T00:00:00Z".parse().unwrap(),
            working_directory: None,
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
            tokens_by_model: StdHashMap::new(),
            claude_worktree_history: None,
            legacy_token_deltas: Default::default(),
            codex_usage_lineage: None,
            tokens_history: Vec::new(),
            rate_limits_history: Vec::new(),
            turns: Vec::new(),
            tool_catalog: Default::default(),
            tool_observations: Vec::new(),
            tool_metrics: Default::default(),
            tool_metrics_by_model: Default::default(),
            category_totals: Default::default(),
            optimization_findings: Vec::new(),
            project_key: None,
            project_label: None,
            project_provenance: None,
        }
    }

    #[test]
    fn roundtrip_stamp_matching_and_generation_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        let cache = ScanCache::load(&path);
        cache.store("a.jsonl", 100, 5_000, &session("s1"));
        cache.store("removed.jsonl", 10, 500, &session("removed"));
        cache.finish_scan();
        assert_eq!(cache.len(), 2);
        drop(cache);

        let cache = ScanCache::load(&path);
        assert_eq!(cache.lookup("a.jsonl", 100, 5_000).unwrap().id, "s1");
        assert!(cache.lookup("a.jsonl", 101, 5_000).is_none());
        assert!(cache.lookup("a.jsonl", 100, 5_001).is_none());
        cache.finish_scan();
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn unavailable_parent_disables_cache() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-directory");
        std::fs::write(&file, "x").unwrap();
        let cache = ScanCache::load(&file.join("cache.sqlite3"));
        assert!(cache.is_empty());
        assert!(!cache.is_enabled());
    }

    #[test]
    fn overlapping_generations_do_not_prune_newer_touches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        let older = ScanCache::load(&path);
        older.store("a.jsonl", 100, 5_000, &session("s1"));

        let newer = ScanCache::load(&path);
        assert_eq!(newer.lookup("a.jsonl", 100, 5_000).unwrap().id, "s1");

        // A late touch/cleanup from the older scan must neither lower the
        // generation nor remove a row already observed by the newer scan.
        assert_eq!(older.lookup("a.jsonl", 100, 5_000).unwrap().id, "s1");
        older.finish_scan();
        assert_eq!(newer.lookup("a.jsonl", 100, 5_000).unwrap().id, "s1");
        newer.finish_scan();
        assert_eq!(newer.len(), 1);
    }

    #[test]
    fn migrates_legacy_monolithic_cache() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = serde_json::json!({
            "version": APP_VERSION,
            "entries": {
                "a.jsonl": { "size": 100, "mtime_ms": 5000, "session": session("s1") }
            }
        });
        std::fs::write(
            dir.path().join(LEGACY_CACHE_NAME),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let cache = ScanCache::load(&dir.path().join("cache.sqlite3"));
        assert_eq!(cache.lookup("a.jsonl", 100, 5_000).unwrap().id, "s1");
        assert!(!dir.path().join(LEGACY_CACHE_NAME).exists());
    }

    #[test]
    fn matching_parse_version_across_opens_is_a_cache_hit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        let cache = ScanCache::load(&path);
        // First-ever open of a brand new file: cold, but not a mismatch.
        assert_eq!(cache.cold_reason(), Some(ColdReason::CacheMissing));
        cache.store("a.jsonl", 100, 5_000, &session("s1"));
        cache.finish_scan();
        drop(cache);

        let cache = ScanCache::load(&path);
        assert_eq!(cache.cold_reason(), None, "same parse version reopens warm");
        assert_eq!(cache.lookup("a.jsonl", 100, 5_000).unwrap().id, "s1");
    }

    #[test]
    fn parse_version_mismatch_invalidates_without_row_by_row_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        let cache = ScanCache::load(&path);
        cache.store("a.jsonl", 100, 5_000, &session("s1"));
        cache.finish_scan();
        assert_eq!(cache.len(), 1);
        drop(cache);

        // Simulate a parser change: bump the stored parse_version behind the
        // cache's back, as a future PARSE_VERSION bump would.
        {
            let raw = Connection::open(&path).unwrap();
            raw.execute(
                "UPDATE cache_meta SET value = '999' WHERE key = 'parse_version'",
                [],
            )
            .unwrap();
        }

        let cache = ScanCache::load(&path);
        assert_eq!(cache.cold_reason(), Some(ColdReason::ParseVersionChanged));
        assert_eq!(cache.len(), 0, "mismatch drops all entries");
        assert!(cache.lookup("a.jsonl", 100, 5_000).is_none());
        // The drop+recreate happens once, synchronously, inside open(); it
        // does not scale with the number of invalidated rows the way a
        // row-wise DELETE would.
        assert!(
            cache.invalidation_ms() < 2_000.0,
            "invalidation should be O(1), not proportional to cache size: {}ms",
            cache.invalidation_ms()
        );

        let raw = Connection::open(&path).unwrap();
        let stored_parse_version: String = raw
            .query_row(
                "SELECT value FROM cache_meta WHERE key = 'parse_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored_parse_version, PARSE_VERSION.to_string());
    }

    #[test]
    fn legacy_app_version_cache_converts_after_one_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        {
            // Hand-build a pre-parse-version cache: cache_meta has
            // 'app_version' but no 'parse_version', with an existing entry.
            let raw = Connection::open(&path).unwrap();
            raw.execute_batch(
                "CREATE TABLE cache_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE sessions (
                     path TEXT PRIMARY KEY,
                     size INTEGER NOT NULL,
                     mtime_ms INTEGER NOT NULL,
                     session_json BLOB NOT NULL,
                     seen_generation INTEGER NOT NULL
                 );
                 INSERT INTO cache_meta(key, value) VALUES ('app_version', '0.1.0');
                 INSERT INTO cache_meta(key, value) VALUES ('generation', '1');",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO sessions(path, size, mtime_ms, session_json, seen_generation)
                 VALUES ('a.jsonl', 100, 5000, ?1, 1)",
                params![serde_json::to_vec(&session("s1")).unwrap()],
            )
            .unwrap();
        }

        let cache = ScanCache::load(&path);
        assert_eq!(cache.cold_reason(), Some(ColdReason::ParseVersionChanged));
        assert_eq!(
            cache.len(),
            0,
            "legacy app_version-keyed cache is invalidated once"
        );
        drop(cache);

        let cache = ScanCache::load(&path);
        assert_eq!(
            cache.cold_reason(),
            None,
            "second open is warm under parse_version keying"
        );
    }

    #[test]
    fn corrupt_cache_file_recovers_to_a_working_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        std::fs::write(&path, b"not a sqlite database, just garbage bytes").unwrap();

        let cache = ScanCache::load(&path);
        assert!(
            cache.is_enabled(),
            "a corrupt file must be rebuilt, not just disable the cache"
        );
        assert_eq!(cache.cold_reason(), Some(ColdReason::CacheCorrupt));
        cache.store("a.jsonl", 100, 5_000, &session("s1"));
        cache.finish_scan();
        assert_eq!(cache.len(), 1);
        drop(cache);

        let cache = ScanCache::load(&path);
        assert_eq!(cache.lookup("a.jsonl", 100, 5_000).unwrap().id, "s1");
    }

    #[test]
    #[ignore = "performance probe; run with --release --ignored --nocapture"]
    fn performance_incremental_cache_1000_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        let cache = ScanCache::load(&path);
        let started = std::time::Instant::now();
        for index in 0..1_000 {
            let key = format!("{index}.jsonl");
            cache.store(&key, index, index, &session(&key));
        }
        cache.finish_scan();
        let write_elapsed = started.elapsed();
        drop(cache);

        let cache = ScanCache::load(&path);
        let started = std::time::Instant::now();
        for index in 0..1_000 {
            let key = format!("{index}.jsonl");
            assert!(cache.lookup(&key, index, index).is_some());
        }
        eprintln!(
            "1000 incremental writes: {:?}; 1000 warm reads: {:?}",
            write_elapsed,
            started.elapsed()
        );
    }

    #[test]
    #[ignore = "performance probe; run with --release --ignored --nocapture"]
    fn probe_cache_lookup_cost_scales_with_session_size() {
        // Issue #140: `cache_lookup_total_ms` rose 21% (132.7s -> 160.9s,
        // aggregate across worker threads) between v0.8.7 and v0.8.8 on a
        // corpus that grew only ~3%, and nobody had measured why.
        // `scanner::scan_all` times this whole call — the SQL fetch (guarded
        // by `ScanCache`'s shared connection mutex, so it can queue behind
        // other worker threads) plus the JSON deserialize (unlocked,
        // CPU-bound) — around every warm-cache hit. This isolates those two
        // components at a realistic corpus scale and compares a "thin"
        // session shape (no history, the smallest a `Session` can be)
        // against a "full" one shaped like real corpora — a minority of
        // "hot" sessions carrying most of the event volume alongside many
        // "cold" ones, the same shape
        // `history_store::tests::probe_hydration_and_post_scan_rehydrate_at_field_recording_scale`
        // uses to measure hydration — to show whether bigger cached
        // snapshots alone can account for the growth, independent of any
        // change in hit count or lock-contention pattern.
        use crate::model::{TokenHistoryPoint, ToolKind, ToolObservation, ToolOrigin, ToolOutcome};

        const SESSIONS: usize = 4_300;
        const HOT_SESSIONS: usize = 100;
        const HOT_TOKEN_EVENTS: i64 = 150;
        const HOT_TOOL_EVENTS: i64 = 300;
        const COLD_TOKEN_EVENTS: i64 = 20;
        const COLD_TOOL_EVENTS: i64 = 30;

        fn shaped_session(id: &str, token_events: i64, tool_events: i64) -> Session {
            let mut fixture = session(id);
            let base: chrono::DateTime<chrono::Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
            for n in 0..token_events {
                let input = 10 + n as u64;
                fixture.tokens_history.push(TokenHistoryPoint {
                    timestamp: base + chrono::Duration::minutes(n),
                    model: Some(if n % 2 == 0 { "gpt-a" } else { "gpt-b" }.into()),
                    service_tier: None,
                    request_input_tokens: Some(input),
                    total_tokens: 0,
                    delta: TokenTotals {
                        input_tokens: input,
                        cached_input_tokens: 0,
                        cache_creation_input_tokens: 0,
                        output_tokens: input,
                        reasoning_output_tokens: 0,
                        total_tokens: input * 2,
                        ..Default::default()
                    },
                });
            }
            for n in 0..tool_events {
                fixture.tool_observations.push(ToolObservation {
                    call_id: format!("call-probe-{n}"),
                    turn_id: Some("t1".into()),
                    harness: codex_provider_id(),
                    model: Some("gpt-a".into()),
                    timestamp: base + chrono::Duration::minutes(n),
                    kind: if n % 3 == 0 {
                        ToolKind::Mutation
                    } else {
                        ToolKind::Read
                    },
                    name: "tool".into(),
                    namespace: None,
                    providers: Vec::new(),
                    effective_tools: Vec::new(),
                    target: Some("target".into()),
                    resource_id: None,
                    origin: ToolOrigin::Core,
                    shell_family: None,
                    language: None,
                    outcome: ToolOutcome::Success,
                    duration_ms: Some(40),
                    output_bytes: 128,
                });
            }
            fixture
        }

        fn build(sizer: impl Fn(usize) -> (i64, i64)) -> Vec<Session> {
            (0..SESSIONS)
                .map(|index| {
                    let (token_events, tool_events) = sizer(index);
                    shaped_session(&format!("probe-{index}"), token_events, tool_events)
                })
                .collect()
        }

        let thin = build(|_| (0, 0));
        let full = build(|index| {
            if index < HOT_SESSIONS {
                (HOT_TOKEN_EVENTS, HOT_TOOL_EVENTS)
            } else {
                (COLD_TOKEN_EVENTS, COLD_TOOL_EVENTS)
            }
        });

        let run = |label: &str, sessions: &[Session]| -> (u64, u64, u64) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cache.sqlite3");
            let cache = ScanCache::load(&path);
            for (index, fixture) in sessions.iter().enumerate() {
                cache.store(
                    &format!("{index}.jsonl"),
                    index as u64,
                    index as u64,
                    fixture,
                );
            }
            cache.finish_scan();

            let mut sql_ns = 0u64;
            let mut deserialize_ns = 0u64;
            let mut bytes = 0u64;
            let started = std::time::Instant::now();
            for index in 0..sessions.len() {
                let hit = cache
                    .lookup_with_stats(&format!("{index}.jsonl"), index as u64, index as u64)
                    .unwrap();
                sql_ns += hit.sql_ns;
                deserialize_ns += hit.deserialize_ns;
                bytes += hit.raw_bytes as u64;
            }
            let elapsed = started.elapsed();
            eprintln!(
                "{label}: {} hits in {elapsed:?} (sql={:.1}ms deserialize={:.1}ms bytes={} \
                 avg_bytes/hit={:.1})",
                sessions.len(),
                sql_ns as f64 / 1_000_000.0,
                deserialize_ns as f64 / 1_000_000.0,
                bytes,
                bytes as f64 / sessions.len() as f64
            );
            (sql_ns, deserialize_ns, bytes)
        };

        let (thin_sql, thin_deserialize, thin_bytes) =
            run("thin session (no history/tools)", &thin);
        let (full_sql, full_deserialize, full_bytes) =
            run("full session (hot/cold mix, current shape)", &full);

        eprintln!(
            "growth thin->full: bytes={:.2}x sql={:.2}x deserialize={:.2}x",
            full_bytes as f64 / thin_bytes.max(1) as f64,
            full_sql as f64 / thin_sql.max(1) as f64,
            full_deserialize as f64 / thin_deserialize.max(1) as f64
        );
    }

    const EXPECTED_SESSION_WIRE_SHAPE: &str = r#"agent_nickname
agent_path
archived
category_totals.coding.buckets.[].model
category_totals.coding.buckets.[].service_tier
category_totals.coding.buckets.[].tokens.cache_creation_1h_input_tokens
category_totals.coding.buckets.[].tokens.cache_creation_5m_input_tokens
category_totals.coding.buckets.[].tokens.cache_creation_input_tokens
category_totals.coding.buckets.[].tokens.cached_input_tokens
category_totals.coding.buckets.[].tokens.input_tokens
category_totals.coding.buckets.[].tokens.output_tokens
category_totals.coding.buckets.[].tokens.reasoning_output_tokens
category_totals.coding.buckets.[].tokens.total_tokens
category_totals.coding.tokens.cache_creation_1h_input_tokens
category_totals.coding.tokens.cache_creation_5m_input_tokens
category_totals.coding.tokens.cache_creation_input_tokens
category_totals.coding.tokens.cached_input_tokens
category_totals.coding.tokens.input_tokens
category_totals.coding.tokens.output_tokens
category_totals.coding.tokens.reasoning_output_tokens
category_totals.coding.tokens.total_tokens
category_totals.coding.tool_calls
category_totals.coding.turns
claude_worktree_history.first_branch_at
claude_worktree_history.observed_events
claude_worktree_history.runs.[].event_index
claude_worktree_history.runs.[].worktree.branch
claude_worktree_history.runs.[].worktree.cwd
cli_version
codex_usage_lineage.checkpoint_events.[].delta.cache_creation_1h_input_tokens
codex_usage_lineage.checkpoint_events.[].delta.cache_creation_5m_input_tokens
codex_usage_lineage.checkpoint_events.[].delta.cache_creation_input_tokens
codex_usage_lineage.checkpoint_events.[].delta.cached_input_tokens
codex_usage_lineage.checkpoint_events.[].delta.input_tokens
codex_usage_lineage.checkpoint_events.[].delta.output_tokens
codex_usage_lineage.checkpoint_events.[].delta.reasoning_output_tokens
codex_usage_lineage.checkpoint_events.[].delta.total_tokens
codex_usage_lineage.checkpoint_events.[].model
codex_usage_lineage.checkpoint_events.[].request_input_tokens
codex_usage_lineage.checkpoint_events.[].service_tier
codex_usage_lineage.checkpoint_events.[].timestamp
codex_usage_lineage.checkpoint_events.[].total_tokens
codex_usage_lineage.response_ids.0
context_window
credits_balance
credits_unlimited
file_path
first_user_message
forked_from_id
gemini_source.bytes
gemini_source.first_legacy_event.delta.cache_creation_1h_input_tokens
gemini_source.first_legacy_event.delta.cache_creation_5m_input_tokens
gemini_source.first_legacy_event.delta.cache_creation_input_tokens
gemini_source.first_legacy_event.delta.cached_input_tokens
gemini_source.first_legacy_event.delta.input_tokens
gemini_source.first_legacy_event.delta.output_tokens
gemini_source.first_legacy_event.delta.reasoning_output_tokens
gemini_source.first_legacy_event.delta.total_tokens
gemini_source.first_legacy_event.model
gemini_source.first_legacy_event.request_input_tokens
gemini_source.first_legacy_event.service_tier
gemini_source.first_legacy_event.timestamp
gemini_source.first_legacy_event.total_tokens
gemini_source.sha256.[]
harness
history_mode
id
last_event_at
latest_context_tokens
legacy_token_deltas.0.delta.cache_creation_1h_input_tokens
legacy_token_deltas.0.delta.cache_creation_5m_input_tokens
legacy_token_deltas.0.delta.cache_creation_input_tokens
legacy_token_deltas.0.delta.cached_input_tokens
legacy_token_deltas.0.delta.input_tokens
legacy_token_deltas.0.delta.output_tokens
legacy_token_deltas.0.delta.reasoning_output_tokens
legacy_token_deltas.0.delta.total_tokens
legacy_token_deltas.0.model_was_missing
memory_mode
model
model_provider
optimization_findings.[].avoidable_calls
optimization_findings.[].confidence
optimization_findings.[].evidence
optimization_findings.[].model
optimization_findings.[].occurrences
optimization_findings.[].remediation
optimization_findings.[].rule_id
optimization_findings.[].severity
optimization_findings.[].timestamp
optimization_findings.[].turn_id
optimization_findings.[].version
originator
parent_thread_id
plan_type
project_key
project_label
project_provenance
rate_limits_history.[].limit_id
rate_limits_history.[].observation_count
rate_limits_history.[].primary.resets_at
rate_limits_history.[].primary.used_percent
rate_limits_history.[].primary.window_minutes
rate_limits_history.[].run_started_at
rate_limits_history.[].secondary
rate_limits_history.[].timestamp
rate_limits_history.[].turn_id
service_tier
source
source_availability
started_at
storage_id
subagent_id_is_path_fallback
thread_name
tokens_by_model.m.cache_creation_1h_input_tokens
tokens_by_model.m.cache_creation_5m_input_tokens
tokens_by_model.m.cache_creation_input_tokens
tokens_by_model.m.cached_input_tokens
tokens_by_model.m.input_tokens
tokens_by_model.m.output_tokens
tokens_by_model.m.reasoning_output_tokens
tokens_by_model.m.total_tokens
tokens_history.[].delta.cache_creation_1h_input_tokens
tokens_history.[].delta.cache_creation_5m_input_tokens
tokens_history.[].delta.cache_creation_input_tokens
tokens_history.[].delta.cached_input_tokens
tokens_history.[].delta.input_tokens
tokens_history.[].delta.output_tokens
tokens_history.[].delta.reasoning_output_tokens
tokens_history.[].delta.total_tokens
tokens_history.[].model
tokens_history.[].request_input_tokens
tokens_history.[].service_tier
tokens_history.[].timestamp
tokens_history.[].total_tokens
tokens_total.cache_creation_1h_input_tokens
tokens_total.cache_creation_5m_input_tokens
tokens_total.cache_creation_input_tokens
tokens_total.cached_input_tokens
tokens_total.input_tokens
tokens_total.output_tokens
tokens_total.reasoning_output_tokens
tokens_total.total_tokens
tool_catalog.limited
tool_catalog.offers.fixture/read
tool_catalog.sources.[]
tool_metrics.calls
tool_metrics.commands
tool_metrics.core_origin_calls
tool_metrics.duration_ms
tool_metrics.failures
tool_metrics.mcp_origin_calls
tool_metrics.mutation_targets
tool_metrics.mutations
tool_metrics.one_shot_mutations
tool_metrics.other
tool_metrics.output_bytes
tool_metrics.provider_origin_calls
tool_metrics.reads
tool_metrics.retry_count
tool_metrics.searches
tool_metrics.successes
tool_metrics.unknown
tool_metrics.unknown_origin_calls
tool_metrics_by_model.m.calls
tool_metrics_by_model.m.commands
tool_metrics_by_model.m.core_origin_calls
tool_metrics_by_model.m.duration_ms
tool_metrics_by_model.m.failures
tool_metrics_by_model.m.mcp_origin_calls
tool_metrics_by_model.m.mutation_targets
tool_metrics_by_model.m.mutations
tool_metrics_by_model.m.one_shot_mutations
tool_metrics_by_model.m.other
tool_metrics_by_model.m.output_bytes
tool_metrics_by_model.m.provider_origin_calls
tool_metrics_by_model.m.reads
tool_metrics_by_model.m.retry_count
tool_metrics_by_model.m.searches
tool_metrics_by_model.m.successes
tool_metrics_by_model.m.unknown
tool_metrics_by_model.m.unknown_origin_calls
tool_observations.[].call_id
tool_observations.[].duration_ms
tool_observations.[].effective_tools.[]
tool_observations.[].harness
tool_observations.[].kind
tool_observations.[].language
tool_observations.[].model
tool_observations.[].name
tool_observations.[].namespace
tool_observations.[].origin
tool_observations.[].outcome
tool_observations.[].output_bytes
tool_observations.[].providers.[]
tool_observations.[].resource_id
tool_observations.[].shell_family
tool_observations.[].target
tool_observations.[].timestamp
tool_observations.[].turn_id
total_turns
turns.[].abort_reason
turns.[].classification.category
turns.[].classification.confidence
turns.[].classification.signals.[]
turns.[].classification.version
turns.[].collaboration_mode
turns.[].completed_at
turns.[].duration_ms
turns.[].index
turns.[].last_agent_message
turns.[].model
turns.[].reasoning_effort
turns.[].service_tier
turns.[].started_at
turns.[].status
turns.[].time_to_first_token_ms
turns.[].tokens.cache_creation_1h_input_tokens
turns.[].tokens.cache_creation_5m_input_tokens
turns.[].tokens.cache_creation_input_tokens
turns.[].tokens.cached_input_tokens
turns.[].tokens.input_tokens
turns.[].tokens.output_tokens
turns.[].tokens.reasoning_output_tokens
turns.[].tokens.total_tokens
turns.[].tool_metrics.calls
turns.[].tool_metrics.commands
turns.[].tool_metrics.core_origin_calls
turns.[].tool_metrics.duration_ms
turns.[].tool_metrics.failures
turns.[].tool_metrics.mcp_origin_calls
turns.[].tool_metrics.mutation_targets
turns.[].tool_metrics.mutations
turns.[].tool_metrics.one_shot_mutations
turns.[].tool_metrics.other
turns.[].tool_metrics.output_bytes
turns.[].tool_metrics.provider_origin_calls
turns.[].tool_metrics.reads
turns.[].tool_metrics.retry_count
turns.[].tool_metrics.searches
turns.[].tool_metrics.successes
turns.[].tool_metrics.unknown
turns.[].tool_metrics.unknown_origin_calls
turns.[].turn_id
turns.[].user_message
working_directory"#;

    #[test]
    fn only_confirmed_corruption_is_classified_for_rebuild() {
        let corrupt = anyhow::Error::new(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
            None,
        ));
        assert!(is_corruption_error(&corrupt));
        let really_corrupt = anyhow::Error::new(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            None,
        ));
        assert!(is_corruption_error(&really_corrupt));
        // A write lock held by another Odometer process is not corruption.
        let busy = anyhow::Error::new(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ));
        assert!(!is_corruption_error(&busy));
        let io = anyhow::Error::new(std::io::Error::other("disk unplugged"));
        assert!(!is_corruption_error(&io));
    }

    /// Collects the JSON field paths of a value, descending into the first
    /// element of arrays and using fixture map keys verbatim.
    fn collect_paths(prefix: &str, value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, inner) in map {
                    collect_paths(&format!("{prefix}{key}."), inner, out);
                }
            }
            serde_json::Value::Array(items) => match items.first() {
                Some(first) => collect_paths(&format!("{prefix}[]."), first, out),
                None => out.push(format!("{prefix}[]")),
            },
            _ => out.push(prefix.trim_end_matches('.').to_string()),
        }
    }

    /// Every field populated, one element per collection, so the serialized
    /// shape covers each nested struct the cache persists.
    fn fully_populated_session() -> Session {
        use crate::model::{
            CategoryMetric, OptimizationFinding, RateLimitSnapshotPoint, RateLimitWindow,
            SourceAvailability, TaskCategory, TierBucket, TokenHistoryPoint, ToolKind,
            ToolObservation, ToolOrigin, ToolOutcome, TurnClassification, TurnInfo, TurnStatus,
        };
        let now: chrono::DateTime<chrono::Utc> = "2026-08-03T00:00:00Z".parse().unwrap();
        let totals = TokenTotals {
            input_tokens: 4,
            cached_input_tokens: 1,
            cache_creation_input_tokens: 3,
            cache_creation_5m_input_tokens: 1,
            cache_creation_1h_input_tokens: 2,
            output_tokens: 1,
            reasoning_output_tokens: 1,
            total_tokens: 5,
        };
        let bucket = TierBucket {
            model: "m".into(),
            service_tier: Some("fast".into()),
            tokens: totals.clone(),
        };
        let point = TokenHistoryPoint {
            timestamp: now,
            model: Some("m".into()),
            service_tier: Some("fast".into()),
            request_input_tokens: Some(1),
            total_tokens: 2,
            delta: totals.clone(),
        };
        let tool_metrics = crate::model::ToolMetrics::default();
        Session {
            id: "s".into(),
            storage_id: "codex:thread:s".into(),
            harness: crate::provider::codex_provider_id(),
            thread_name: Some("t".into()),
            forked_from_id: Some("f".into()),
            parent_thread_id: Some("p".into()),
            agent_path: Some("a".into()),
            agent_nickname: Some("n".into()),
            file_path: "s.jsonl".into(),
            gemini_source: Some(crate::model::GeminiSourceProof {
                bytes: 12,
                sha256: [0; 32],
                first_legacy_event: Some(point.clone()),
            }),
            source_availability: SourceAvailability::Present,
            lifecycle: crate::model::SessionLifecycle::Present,
            archived: false,
            started_at: now,
            last_event_at: now,
            working_directory: Some("w".into()),
            originator: Some("o".into()),
            source: Some("cli".into()),
            subagent_id_is_path_fallback: false,
            history_mode: Some("h".into()),
            memory_mode: Some("m".into()),
            cli_version: Some("1".into()),
            model_provider: Some("openai".into()),
            model: Some("m".into()),
            service_tier: Some("fast".into()),
            plan_type: Some("pro".into()),
            credits_unlimited: Some(false),
            credits_balance: Some(1.0),
            context_window: Some(1),
            latest_context_tokens: Some(1),
            total_turns: 1,
            first_user_message: Some("hi".into()),
            tokens_total: totals.clone(),
            tokens_by_model: std::collections::HashMap::from([("m".to_string(), totals.clone())]),
            codex_usage_lineage: Some(crate::model::CodexUsageLineage {
                checkpoint_events: vec![point.clone()],
                response_ids: [(0, "response".into())].into(),
            }),
            claude_worktree_history: Some(crate::model::ClaudeWorktreeHistory {
                observed_events: 1,
                first_branch_at: Some(0),
                runs: vec![crate::model::RecordedWorktreeRun {
                    event_index: 0,
                    worktree: crate::model::RecordedWorktree {
                        branch: Some("fixture".into()),
                        cwd: Some("w".into()),
                    },
                }],
            }),
            legacy_token_deltas: std::collections::BTreeMap::from([(
                0,
                Some(crate::model::LegacyTokenDelta {
                    model_was_missing: true,
                    delta: totals.clone(),
                }),
            )]),
            tokens_history: vec![point],
            rate_limits_history: vec![RateLimitSnapshotPoint {
                timestamp: now,
                turn_id: Some("t1".into()),
                limit_id: Some("l".into()),
                primary: Some(RateLimitWindow {
                    used_percent: 1.0,
                    window_minutes: Some(300),
                    resets_at: Some(now),
                }),
                secondary: None,
                run_started_at: Some(now),
                observation_count: 3,
            }],
            turns: vec![TurnInfo {
                turn_id: "t1".into(),
                index: 1,
                model: Some("m".into()),
                reasoning_effort: Some("high".into()),
                collaboration_mode: Some("c".into()),
                service_tier: Some("fast".into()),
                status: TurnStatus::Completed,
                abort_reason: Some("r".into()),
                started_at: Some(now),
                completed_at: Some(now),
                duration_ms: Some(1),
                time_to_first_token_ms: Some(1),
                user_message: Some("u".into()),
                last_agent_message: Some("a".into()),
                tokens: totals.clone(),
                tool_metrics: tool_metrics.clone(),
                classification: TurnClassification::default(),
            }],
            tool_catalog: crate::tool_catalog::ToolCatalog {
                sources: [crate::tool_catalog::CatalogSource::CodexAdditionalTools].into(),
                offers: [(
                    "fixture/read".into(),
                    crate::tool_catalog::ToolLoading::Eager,
                )]
                .into(),
                limited: false,
            },
            tool_observations: vec![ToolObservation {
                call_id: "c".into(),
                turn_id: Some("t1".into()),
                harness: crate::provider::codex_provider_id(),
                model: Some("m".into()),
                timestamp: now,
                kind: ToolKind::Read,
                name: "read".into(),
                namespace: Some("fixture".into()),
                providers: vec!["mcp".into()],
                effective_tools: vec!["read".into()],
                target: Some("h".into()),
                resource_id: Some("r".into()),
                origin: ToolOrigin::Mcp,
                shell_family: None,
                language: None,
                outcome: ToolOutcome::Success,
                duration_ms: Some(1),
                output_bytes: 1,
            }],
            tool_metrics: tool_metrics.clone(),
            tool_metrics_by_model: std::collections::BTreeMap::from([(
                "m".to_string(),
                tool_metrics,
            )]),
            category_totals: std::collections::BTreeMap::from([(
                TaskCategory::Coding,
                CategoryMetric {
                    turns: 1,
                    tokens: totals,
                    tool_calls: 1,
                    buckets: vec![bucket],
                },
            )]),
            optimization_findings: vec![OptimizationFinding {
                version: 1,
                rule_id: "rule".into(),
                severity: "warning".into(),
                confidence: "high".into(),
                turn_id: Some("t1".into()),
                model: Some("m".into()),
                timestamp: Some(now),
                evidence: "e".into(),
                remediation: "r".into(),
                occurrences: 1,
                avoidable_calls: 1,
            }],
            project_key: Some("repo:abc".into()),
            project_label: Some("odometer".into()),
            project_provenance: Some(crate::project_identity::ProjectProvenance::RepositoryRoot),
        }
    }

    /// The guard the PARSE_VERSION policy relies on: cached rows are reused
    /// across releases, so any change to the serialized `Session` shape MUST
    /// bump `PARSE_VERSION`. This fails when the wire shape drifts without a
    /// bump. (Value-level parser changes with an unchanged shape still need
    /// a human bump — this guard covers the structural hazard.)
    #[test]
    fn cached_session_wire_shape_is_pinned_to_parse_version() {
        let value = serde_json::to_value(fully_populated_session()).unwrap();
        let mut paths = Vec::new();
        collect_paths("", &value, &mut paths);
        paths.sort();
        let actual = paths.join("\n");
        assert_eq!(
            actual, EXPECTED_SESSION_WIRE_SHAPE,
            "\nThe serialized Session shape changed. If cached rows from the \
             previous shape must not be reused, bump PARSE_VERSION; then \
             update EXPECTED_SESSION_WIRE_SHAPE to the new shape.\n\nActual:\n{actual}\n"
        );
    }
}
